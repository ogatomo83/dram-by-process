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

use dram_core::{Event, Record, StringTable, TraceWriter};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

// ---------------------------------------------------------------- グローバル状態

struct Recorder {
    writer: TraceWriter,
    strings: StringTable,
    start: Instant,
    tick: u64,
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

/// イベントを 1 件記録する。
///
/// `make` に文字列表を渡すのは、関数名などを**ロックの内側で**インターンするため。
/// 呼び出し側が事前に ID を引こうとすると、そこで別途ロックが要るか、
/// アロケータ経路から表を触ることになる。
#[inline]
fn emit(make: impl FnOnce(&mut StringTable) -> Event) {
    if !ENABLED.load(Relaxed) {
        DROPPED.fetch_add(1, Relaxed);
        return;
    }
    let Some(_guard) = Reentrancy::enter() else { return };
    let tid = tid();

    let Ok(mut lock) = slot().lock() else { return };
    let Some(rec) = lock.as_mut() else { return };

    let event = make(&mut rec.strings);
    let tick = rec.tick;
    rec.tick += 1;
    let wall_ns = rec.start.elapsed().as_nanos() as u64;

    // 書き出し失敗は記録の停止にはしない。対象プログラムの挙動を変えないのが最優先。
    let _ = rec.writer.write_record(&Record { tick, wall_ns, tid, event });
}

// ---------------------------------------------------------------- 公開 API

/// 記録を開始し、`Drop` で終了処理を行うセッションを返す。
///
/// `main` の先頭で `let _session = dram_record::init("trace.dram")?;` として使う。
/// これより前 (std ランタイムの初期化など) のアロケーションは記録されず、
/// [`dropped_events`] に数だけ残る。
pub fn init(path: impl AsRef<Path>) -> io::Result<Session> {
    let writer = TraceWriter::create(path)?;
    let mut lock = slot().lock().expect("dram: recorder mutex poisoned");
    *lock = Some(Recorder { writer, strings: StringTable::new(), start: Instant::now(), tick: 0 });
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

/// タイムライン上に任意のラベルを打つ。
pub fn mark(label: &'static str) {
    emit(|s| Event::Mark { label: s.intern(label) });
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
#[inline(never)]
pub fn frame(name: &'static str) -> Frame {
    let marker = 0u8;
    let sp = std::ptr::addr_of!(marker) as u64;
    emit(|s| Event::Enter { func: s.intern(name), sp });
    Frame { name, sp }
}

impl Drop for Frame {
    fn drop(&mut self) {
        let (name, sp) = (self.name, self.sp);
        emit(move |s| Event::Leave { func: s.intern(name), sp });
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
pub fn slot_of<T>(name: &'static str, value: &T) -> Slot {
    let addr = std::ptr::from_ref(value) as u64;
    let size = size_of::<T>() as u32;
    emit(|s| Event::VarBirth { name: s.intern(name), addr, size });
    Slot { addr }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let addr = self.addr;
        emit(move |_| Event::VarDeath { addr });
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
