//! 記録側。対象プロセスの**内側**で動く。
//!
//! # なぜこの形なのか
//!
//! `GlobalAlloc::alloc` の内側から記録すると、記録コード自身のアロケーションが
//! 再びアロケータを呼んで無限再帰する。ここではそれを二段構えで塞いでいる:
//!
//! 1. **再入ガード** — `const` 初期化かつ `Drop` を持たない `Cell<bool>` の TLS。
//!    こう書くと遅延初期化も TLS デストラクタ登録も発生しないので、ガード自体が
//!    アロケーションを起こすことがない。
//! 2. **アロケーションフリーな書き出し経路** — レコードはスタック上の固定配列に
//!    エンコードし、容量固定の `BufWriter` に流すだけ。
//!
//! 2 があるので通常は 1 が発火しないが、文字列インターン (初出の関数名) だけは
//! 確保を伴う。そこは 1 が受け止め、内側の確保は「記録されない」だけで安全に通る。

use dram_core::{Event, Record, StringTable, TraceWriter, delta};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

// ---------------------------------------------------------------- 設定

/// 記録の粒度。既定値は「小〜中規模のプログラムを丸ごと撮る」想定。
#[derive(Clone, Copy, Debug)]
pub struct Config {
    /// 1 スレッドあたり撮るスタックの最大バイト数。
    ///
    /// 基準はフレームの**外側** (高位アドレス) に固定してあるので、これを超える
    /// 深さになると一番深いフレームから溢れる。既定 16 KiB でおよそ 100 段前後。
    pub max_stack_bytes: u32,
    /// 1 回のスナップショットで送るヒープ内容の上限バイト数。
    pub max_heap_bytes: u32,
    /// スタック系イベント何回ごとにスナップショットを撮るか。1 なら毎回。
    pub snapshot_every: u32,
    /// 生存ブロック表の事前確保容量。これを超えない限り記録経路で確保は起きない。
    pub heap_capacity: usize,
    /// 撮影範囲の上端に足す余裕バイト数。
    ///
    /// 観測できるのは「計装した関数のフレーム内のどこか」でしかなく、その関数の
    /// フレームがどこで終わるかは分からない。余裕を取らないと、最初に計装した
    /// 関数自身のローカル変数が範囲から外れることがある。
    pub stack_headroom: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            max_stack_bytes: 16 * 1024,
            max_heap_bytes: 64 * 1024,
            snapshot_every: 1,
            heap_capacity: 65536,
            stack_headroom: 512,
        }
    }
}

// ---------------------------------------------------------------- グローバル状態

/// 生存ヒープブロック 1 個の追跡情報。
///
/// 前回の**内容そのもの**ではなくハッシュだけを持つ。内容を持つとメモリ使用量が
/// 生存ヒープと同じだけ必要になるが、ハッシュなら 8 バイトで済み、
/// 「変わったブロックだけ送る」判定はこれで足りる。
struct Block {
    addr: u64,
    size: u32,
    hash: u64,
}

/// スレッドごとのスタック影。差分の基準になる。
#[derive(Default)]
struct ThreadShadow {
    /// 撮影範囲の**高位アドレス側**の端。ここを固定することで、スタックが
    /// 下方向に伸び縮みしてもバッファ位置とアドレスの対応がずれない。
    base: u64,
    /// `[base - N, base)` を表す**固定長**バッファ (N = `max_stack_bytes`)。
    ///
    /// 長さを固定するのが肝。見えている範囲だけを持つと、再帰で深さが変わるたびに
    /// 「長さが違う = 全体再送」になってトレースが肥大する。
    prev: Vec<u8>,
    /// 最後に送った sp。バイトが変わらなくても sp が動いたら送る必要がある。
    last_sp: u64,
}

struct Recorder {
    writer: TraceWriter,
    strings: StringTable,
    start: Instant,
    tick: u64,
    config: Config,
    /// 生存ブロックの密な配列。スナップショットのたびに全走査するので、
    /// `HashMap` を直接舐めてはいけない (あちらの走査は要素数ではなく**容量**に比例する)。
    blocks: Vec<Block>,
    /// アドレス → `blocks` 内の位置。
    index: HashMap<u64, u32>,
    shadows: Vec<ThreadShadow>,
    /// 読み出し用の一時バッファ。使い回して確保を避ける。
    scratch: Vec<u8>,
    /// 差分エンコード先。同上。
    blob: Vec<u8>,
    since_snapshot: u32,
    /// 表が溢れて追跡できなかったブロック数。
    heap_overflow: u64,
    /// `init` を呼んだスレッドと、そこで観測したスタックポインタ。
    ///
    /// `init` は普通 `main` の先頭で呼ばれるので、ここがそのスレッドの
    /// 一番外側に近い。窓の基準をここに置いておくと、以降に計装される関数は
    /// すべてこれより深くなり、基準を後から動かさずに済む。
    init_tid: u32,
    init_sp: u64,
}

static REC: OnceLock<Mutex<Option<Recorder>>> = OnceLock::new();
/// ロックを取らずに済ませるための高速判定。記録前後のイベントはここで弾く。
static ENABLED: AtomicBool = AtomicBool::new(false);
/// `init` 前 / `finish` 後に発生して捨てたイベント数 (主に pre-main の std ランタイム分)。
static DROPPED: AtomicU64 = AtomicU64::new(0);
static NEXT_TID: AtomicU64 = AtomicU64::new(0);

fn slot() -> &'static Mutex<Option<Recorder>> {
    REC.get_or_init(|| Mutex::new(None))
}

// ---------------------------------------------------------------- スタックポインタ

/// 呼び出し元の現在のスタックポインタ。
///
/// ローカル変数のアドレスで代用してはいけない。マーカーをフレームのどこに置くかは
/// コンパイラの自由で、追いたい変数より上に来ることがある。sp はメモリの生死を
/// 分ける境界線なので、そこがずれると死んだフレームが生きて見える。
///
/// `#[inline(always)]` が必須。インライン展開されなければ**この関数自身の**
/// フレームの sp を返してしまう。
#[doc(hidden)]
#[inline(always)]
pub fn stack_pointer() -> u64 {
    #[cfg(target_arch = "aarch64")]
    {
        let sp: u64;
        // Safety: sp を読むだけ。メモリにもフラグにも触れない。
        unsafe {
            std::arch::asm!("mov {}, sp", out(reg) sp, options(nomem, nostack, preserves_flags));
        }
        sp
    }
    #[cfg(target_arch = "x86_64")]
    {
        let sp: u64;
        // Safety: 同上。
        unsafe {
            std::arch::asm!("mov {}, rsp", out(reg) sp, options(nomem, nostack, preserves_flags));
        }
        sp
    }
    // それ以外のアーキテクチャでは近似で妥協する。生死の境界が多少ずれる。
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    {
        let marker = 0u8;
        std::ptr::addr_of!(marker) as u64
    }
}

// ---------------------------------------------------------------- 再入ガード

thread_local! {
    // const 初期化 + Drop なし = TLS の遅延確保もデストラクタ登録も起きない。
    // ここを普通の `RefCell<Vec<_>>` などにすると初回アクセスで確保が走り、
    // アロケータ内から触った瞬間に再帰する。
    static IN_RECORDER: Cell<bool> = const { Cell::new(false) };
    static TID: Cell<u32> = const { Cell::new(u32::MAX) };
}

struct Reentrancy;

impl Reentrancy {
    /// 既に記録中なら `None`。パニックで巻き戻ってもガードが立ちっぱなしにならないよう
    /// RAII にしてある。
    fn enter() -> Option<Self> {
        if IN_RECORDER.with(|g| g.replace(true)) { None } else { Some(Reentrancy) }
    }
}

impl Drop for Reentrancy {
    fn drop(&mut self) {
        IN_RECORDER.with(|g| g.set(false));
    }
}

fn tid() -> u32 {
    TID.with(|t| {
        let v = t.get();
        if v != u32::MAX {
            return v;
        }
        let n = NEXT_TID.fetch_add(1, Relaxed) as u32;
        t.set(n);
        n
    })
}

// ---------------------------------------------------------------- 発行

/// イベントを 1 件記録する (スナップショットなし)。
///
/// `make` に文字列表を渡すのは、関数名などを**ロックの内側で**インターンするため。
/// 呼び出し側が事前に ID を引こうとすると、そこで別途ロックが要るか、
/// アロケータ経路から表を触ることになる。
#[inline]
fn emit(make: impl FnOnce(&mut StringTable) -> Event) {
    emit_at(0, 0, make);
}

/// イベントを記録し、`sp` が非 0 ならその直後にメモリ内容のスナップショットを撮る。
///
/// `sp` を呼び出し側から受け取るのは、この関数自身のフレームを撮影範囲に
/// 含めないため。イベントが起きた場所のスタックポインタでなければ、
/// 「どこまでが生きているか」の線がずれる。
/// `top` は「撮影範囲に必ず含めたいアドレス」。変数の番地が分かっている場合に渡す。
fn emit_at(sp: u64, top: u64, make: impl FnOnce(&mut StringTable) -> Event) {
    if !ENABLED.load(Relaxed) {
        DROPPED.fetch_add(1, Relaxed);
        return;
    }
    let Some(_guard) = Reentrancy::enter() else { return };
    let tid = tid();

    let Ok(mut lock) = slot().lock() else { return };
    let Some(rec) = lock.as_mut() else { return };

    let event = make(&mut rec.strings);
    rec.track_heap(&event);
    rec.write(tid, event);

    if sp != 0 {
        rec.snapshot(tid, sp, top);
    }
}

// ---------------------------------------------------------------- スナップショット

/// マップ済みと分かっている領域のバイトを `out` に読み出す。
///
/// # Safety
///
/// `[addr, addr + len)` がマップ済みで、呼び出し中に解放されないこと。
///
/// この関数は**未初期化のバイトを読むことがある** — 確保直後のブロックや、
/// pop 済みで上書き待ちのスタックフレームがそれにあたる。まさにそれを見せるのが
/// このツールの目的なのだが、Rust の抽象機械の上では未定義動作に分類される
/// (Miri は当然咎める)。実機のメモリダンプツールと同じ割り切りをしている。
unsafe fn read_bytes(addr: u64, len: usize, out: &mut Vec<u8>) {
    out.clear();
    out.reserve(len);
    unsafe {
        std::ptr::copy_nonoverlapping(addr as *const u8, out.as_mut_ptr(), len);
        out.set_len(len);
    }
}

impl Recorder {
    fn write(&mut self, tid: u32, event: Event) {
        let tick = self.tick;
        self.tick += 1;
        let wall_ns = self.start.elapsed().as_nanos() as u64;
        // 書き出し失敗は記録の停止にはしない。対象プログラムの挙動を変えないのが最優先。
        let _ = self.writer.write_record(&Record { tick, wall_ns, tid, event });
    }

    /// 生存ブロック表を更新する。スナップショットで「どこを読んでよいか」を知るために要る。
    fn track_heap(&mut self, event: &Event) {
        match *event {
            Event::Alloc { addr, size, .. } => self.heap_insert(addr, size),
            Event::Dealloc { addr, .. } => self.heap_remove(addr),
            Event::Realloc { old_addr, new_addr, new_size, .. } => {
                self.heap_remove(old_addr);
                self.heap_insert(new_addr, new_size);
            }
            _ => {}
        }
    }

    fn heap_insert(&mut self, addr: u64, size: u64) {
        // ハッシュは 0 で始める。初回のスナップショットでほぼ確実に不一致となり、
        // 内容が 1 度は送られる。
        let block = Block { addr, size: size as u32, hash: 0 };

        if let Some(&pos) = self.index.get(&addr) {
            // 解放を取りこぼしたアドレスが再確保された場合。上書きしておく。
            self.blocks[pos as usize] = block;
            return;
        }
        // 事前確保した容量を超えるときは追跡をあきらめる。ここで表を伸ばすと
        // アロケータ経路から確保が走るため (再入ガードが受け止めるので安全ではあるが遅い)。
        if self.blocks.len() >= self.config.heap_capacity {
            self.heap_overflow += 1;
            return;
        }
        self.index.insert(addr, self.blocks.len() as u32);
        self.blocks.push(block);
    }

    fn heap_remove(&mut self, addr: u64) {
        let Some(pos) = self.index.remove(&addr) else { return };
        let pos = pos as usize;
        self.blocks.swap_remove(pos);
        // swap_remove で末尾が pos に移ったので、その分の索引を直す。
        if let Some(moved) = self.blocks.get(pos) {
            self.index.insert(moved.addr, pos as u32);
        }
    }

    fn snapshot(&mut self, tid: u32, sp: u64, top: u64) {
        self.since_snapshot += 1;
        if self.since_snapshot < self.config.snapshot_every {
            return;
        }
        self.since_snapshot = 0;
        self.snapshot_stack(tid, sp, top);
        self.snapshot_heap(tid);
    }

    fn snapshot_stack(&mut self, tid: u32, sp: u64, top: u64) {
        let n = self.config.max_stack_bytes as usize;
        let idx = tid as usize;
        if self.shadows.len() <= idx {
            self.shadows.resize_with(idx + 1, ThreadShadow::default);
        }
        if self.shadows[idx].prev.len() != n {
            self.shadows[idx].prev = vec![0u8; n];
        }

        // 基準は一度だけ決める。**後から引き上げてはいけない** —
        // 基準が動くとバッファとアドレスの対応が全部ずれ、影 (= 死んだフレームの
        // 幽霊) を捨てることになる。浅い位置から観測しても基準は動かさず、
        // 「窓より上に sp がある」という形で表現する。
        if self.shadows[idx].base == 0 {
            self.shadows[idx].base = if tid == self.init_tid {
                self.init_sp + self.config.stack_headroom as u64
            } else {
                // 別スレッドは init 地点と無関係なので、今の位置から取る。
                sp + self.config.stack_headroom as u64
            };
        }

        // 変数の番地が窓の外に出た場合だけは広げるしかない。影は失われる。
        if top > self.shadows[idx].base {
            self.shadows[idx].base = top;
            self.shadows[idx].prev.fill(0);
        }

        let base = self.shadows[idx].base;
        let visible = base.saturating_sub(sp).min(n as u64) as usize;

        if visible == 0 {
            // sp が窓より上 = 窓の中身は全部死んでいる。バイトは撮らないが、
            // 「境界がここまで上がった」ことは伝える必要がある。
            self.blob.clear();
        } else {
            // Safety: [base - visible, base) は今このスレッドが使っているスタックの内側。
            // pop 済みのフレームも含むが、マップされたままなので読める。
            unsafe { read_bytes(base - visible as u64, visible, &mut self.scratch) };

            // 影は常に長さ n。見えている範囲は末尾側 (高位アドレス側) に貼り付く。
            delta::encode_at(&mut self.shadows[idx].prev, n - visible, &self.scratch, &mut self.blob);
        }

        // sp も状態の一部。バイトが 1 つも変わらなくても、フレームが浅くなったなら
        // 「ここから上はもう死んでいる」を伝えないと、生死の境界が古いままになる。
        if self.blob.is_empty() && sp == self.shadows[idx].last_sp {
            return;
        }
        self.shadows[idx].last_sp = sp;

        let Ok(blob) = self.writer.write_blob(&self.blob) else { return };
        self.write(tid, Event::StackDelta { base, span: n as u32, sp, blob });
    }

    fn snapshot_heap(&mut self, tid: u32) {
        let mut budget = self.config.max_heap_bytes as usize;

        for i in 0..self.blocks.len() {
            let (addr, size) = (self.blocks[i].addr, self.blocks[i].size as usize);
            if size == 0 || size > budget {
                continue;
            }

            // Safety: このブロックは生存表にある = まだ解放されていない。
            unsafe { read_bytes(addr, size, &mut self.scratch) };
            let h = delta::hash(&self.scratch);
            if h == self.blocks[i].hash {
                continue;
            }
            self.blocks[i].hash = h;
            budget -= size;

            let Ok(blob) = self.writer.write_blob(&self.scratch) else { continue };
            self.write(tid, Event::BlockData { addr, len: size as u32, blob });
        }
    }
}

// ---------------------------------------------------------------- 公開 API

/// 記録を開始し、`Drop` で終了処理を行うセッションを返す。
///
/// `main` の先頭で `let _session = dram_record::init("trace.dram")?;` として使う。
/// これより前 (std ランタイムの初期化など) のアロケーションは記録されず、
/// [`dropped_events`] に数だけ残る。
/// `#[inline(always)]` なのは、`stack_pointer()` を**呼び出し元のフレーム**で
/// 評価させるため。`init` 自身のフレームは (Recorder を組み立てる都合で) 大きく、
/// そこで sp を取ると窓の基準が数百バイト沈んでしまう。
#[inline(always)]
pub fn init(path: impl AsRef<Path>) -> io::Result<Session> {
    init_impl(path, Config::default(), stack_pointer())
}

/// 粒度を指定して記録を開始する。量が多すぎるときは
/// [`Config::snapshot_every`] を上げるか [`Config::max_heap_bytes`] を下げる。
#[inline(always)]
pub fn init_with(path: impl AsRef<Path>, config: Config) -> io::Result<Session> {
    init_impl(path, config, stack_pointer())
}

fn init_impl(path: impl AsRef<Path>, config: Config, caller_sp: u64) -> io::Result<Session> {
    // この関数自身の確保が記録経路に入らないよう、まずガードを取る。
    let _guard = Reentrancy::enter();

    // **確保を伴う準備はロックの外で済ませる。**
    // ロックを持ったまま確保すると、既に別のセッションが走っている場合に
    // その確保が emit に入り、自分が持っているロックを取りに来て自滅する
    // (std の Mutex は再入不可)。ガードがあれば防げるが、そもそも
    // ロック区間を短くしておく方が確実。
    let recorder = Recorder {
        writer: TraceWriter::create(path)?,
        strings: StringTable::new(),
        start: Instant::now(),
        tick: 0,
        config,
        // ここで一度だけ確保しておく。以降、記録経路で表が伸びることはない。
        blocks: Vec::with_capacity(config.heap_capacity),
        index: HashMap::with_capacity(config.heap_capacity),
        shadows: Vec::new(),
        scratch: Vec::with_capacity(config.max_stack_bytes as usize),
        blob: Vec::with_capacity(config.max_stack_bytes as usize),
        since_snapshot: 0,
        heap_overflow: 0,
        init_tid: tid(),
        init_sp: caller_sp,
    };

    let mut lock = slot().lock().map_err(|_| io::Error::other("dram: recorder mutex poisoned"))?;
    if lock.is_some() {
        // 記録器はプロセスに 1 つしかない。黙って乗っ取ると、先に走っている
        // セッションのトレースが静かに壊れる。ここで断る。
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "dram: a recording session is already active in this process \
             (only one at a time; if this is a test, run with --test-threads=1)",
        ));
    }
    *lock = Some(recorder);
    drop(lock);

    ENABLED.store(true, Relaxed);
    Ok(Session { _private: () })
}

/// 記録セッション。これが drop されるとトレースが確定する。
///
/// `finish` を呼ばずにプロセスが終わるとファイル末尾のマジックが書かれず、
/// トレースは読み出せない。`Session` はそれを型で防ぐためにある。
pub struct Session {
    _private: (),
}

impl Session {
    /// 明示的に終了する。エラーを見たい場合はこちらを使う。
    pub fn finish(self) -> io::Result<()> {
        std::mem::forget(self);
        finish_inner()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = finish_inner();
    }
}

fn finish_inner() -> io::Result<()> {
    ENABLED.store(false, Relaxed);
    let _guard = Reentrancy::enter();
    let mut lock = slot().lock().map_err(|_| io::Error::other("dram: recorder mutex poisoned"))?;
    match lock.take() {
        Some(rec) => rec.writer.finish(&rec.strings),
        None => Ok(()),
    }
}

/// `init` 前 / `finish` 後に発生し、記録されなかったイベント数。
pub fn dropped_events() -> u64 {
    DROPPED.load(Relaxed)
}

/// 生存ブロック表が溢れて追跡できなかった確保の件数。
/// 0 でなければ [`Config::heap_capacity`] を上げる。
pub fn heap_overflows() -> u64 {
    let Ok(lock) = slot().lock() else { return 0 };
    lock.as_ref().map(|r| r.heap_overflow).unwrap_or(0)
}

/// タイムライン上に任意のラベルを打つ。
///
/// `sp` は**呼び出し側のフレーム内**で取ったアドレスを渡すこと。
/// 通常は `dram::mark!` マクロ経由で呼ぶ。
pub fn mark_at(label: &'static str, sp: u64) {
    emit_at(sp, 0, |s| Event::Mark { label: s.intern(label) });
}

// ---------------------------------------------------------------- スタックフレーム

/// スタックフレームの出入りを記録する RAII ガード。
///
/// 早期 return も `?` も panic も `Drop` が拾うので、`Leave` が漏れることはない。
pub struct Frame {
    name: &'static str,
    sp: u64,
}

/// 現在のフレームの記録を開始する。返り値を生かしている間がフレームの寿命。
///
/// `sp` はこの関数のローカル変数のアドレスから取った**近似**スタックポインタで、
/// 絶対値に意味はない。フレーム同士の大小 (= どちらが深いか) だけを見る。
///
/// `sp` は**呼び出し側 (計装対象の関数) のフレーム内**で取ったアドレスを渡すこと。
/// この関数の中で取ると、対象より深い位置になってしまう。
pub fn frame(name: &'static str, sp: u64) -> Frame {
    emit_at(sp, 0, |s| Event::Enter { func: s.intern(name), sp });
    Frame { name, sp }
}

impl Drop for Frame {
    fn drop(&mut self) {
        let (name, sp) = (self.name, self.sp);
        // 抜けた直後のスタックも撮る。フレームは論理的に死んでいるが、
        // バイトはまだ残っている — その「幽霊」が見えるのが狙い。
        emit_at(sp, 0, move |s| Event::Leave { func: s.intern(name), sp });
    }
}

/// 名前付き変数スロットの誕生を記録する (`Drop` でその消滅を記録する)。
pub struct Slot {
    addr: u64,
}

/// 変数がスタック上に生まれたことを記録する。
///
/// `value` の参照を取ること自体が、その変数を**アドレス可能**にする副作用を持つ。
/// つまり最適化でレジスタに留まりメモリに現れない、という事態を防げる。
/// `sp` は**呼び出し側のフレーム内**で取ったアドレスを渡すこと。
pub fn slot_of<T>(name: &'static str, value: &T, sp: u64) -> Slot {
    let addr = std::ptr::from_ref(value) as u64;
    let size = size_of::<T>() as u32;
    // 変数の番地は必ず撮影範囲に入れる。基準が足りなければここで押し上げられる。
    emit_at(sp, addr + size as u64, |s| Event::VarBirth { name: s.intern(name), addr, size });
    Slot { addr }
}

impl Drop for Slot {
    fn drop(&mut self) {
        // ここだけは呼び出し元の sp を取れない (Drop は暗黙に走る)。
        // 変数自身の番地を下端として使う — その変数が生きていた位置なので、
        // 生死の境界としては妥当な近似になる。
        let addr = self.addr;
        emit_at(addr, addr, move |_| Event::VarDeath { addr });
    }
}

// ---------------------------------------------------------------- アロケータ

/// 記録付きグローバルアロケータ。
///
/// ```ignore
/// #[global_allocator]
/// static ALLOC: dram::Alloc = dram::Alloc::system();
/// ```
pub struct Alloc<A = System> {
    inner: A,
}

impl Alloc<System> {
    pub const fn system() -> Self {
        Self { inner: System }
    }
}

impl<A> Alloc<A> {
    pub const fn new(inner: A) -> Self {
        Self { inner }
    }
}

// Safety: 実際の確保・解放はすべて内側のアロケータに委譲しており、
// 記録は返り値に触れない副作用のみ。
unsafe impl<A: GlobalAlloc> GlobalAlloc for Alloc<A> {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { self.inner.alloc(layout) };
        if !p.is_null() {
            emit(|_| Event::Alloc {
                addr: p as u64,
                size: layout.size() as u64,
                align: layout.align() as u32,
            });
        }
        p
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { self.inner.alloc_zeroed(layout) };
        if !p.is_null() {
            emit(|_| Event::Alloc {
                addr: p as u64,
                size: layout.size() as u64,
                align: layout.align() as u32,
            });
        }
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // 解放を**先に**記録する。後にすると、他スレッドが同じアドレスを再確保して
        // Alloc を記録した後で、こちらの Dealloc が届きうる (アドレス再利用の逆転)。
        emit(|_| Event::Dealloc { addr: ptr as u64, size: layout.size() as u64 });
        unsafe { self.inner.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let p = unsafe { self.inner.realloc(ptr, layout, new_size) };
        if !p.is_null() {
            emit(|_| Event::Realloc {
                old_addr: ptr as u64,
                new_addr: p as u64,
                old_size: layout.size() as u64,
                new_size: new_size as u64,
                align: layout.align() as u32,
            });
        }
        p
    }
}
