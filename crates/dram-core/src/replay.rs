//! イベント列からある時点のメモリ状態を復元する。
//!
//! ビューアの中核。ここが独立しているおかげで、GUI を立ち上げなくても
//! 「この tick でこの番地に何が入っていたか」をテストで確かめられる。
//!
//! # スクラブの仕組み
//!
//! 状態は先頭から順に適用しないと作れないので、素朴にやるとシークが O(n) になる。
//! [`Replay`] は一定間隔で状態のキーフレームを持ち、直近のキーフレームから
//! 差分だけ進めることで巻き戻しとスクラブを軽くしている。

use crate::{Event, Record, StrId, Tick, Tid, Trace, delta};
use std::collections::BTreeMap;

/// 1 スレッドぶんのスタック窓。`[base - span, base)` を表す。
#[derive(Clone, Debug, Default)]
pub struct StackWindow {
    /// 窓の高位アドレス側の端 (一番外側のフレーム側)。
    pub base: u64,
    pub span: u32,
    /// 撮影時点のスタックポインタ。**これより下は未使用**、
    /// これより上でフレームに属さない部分が「幽霊」。
    pub sp: u64,
    pub bytes: Vec<u8>,
    /// バイトごとの最終更新 tick。色を減衰させるのに使う。
    pub last_write: Vec<u32>,
}

impl StackWindow {
    pub fn start(&self) -> u64 {
        self.base.saturating_sub(self.span as u64)
    }

    pub fn addr_at(&self, i: usize) -> u64 {
        self.start() + i as u64
    }

    pub fn index_of(&self, addr: u64) -> Option<usize> {
        let start = self.start();
        (addr >= start && addr < self.base).then(|| (addr - start) as usize)
    }

    /// その番地が現在のフレーム群の内側にあるか (= まだ「生きて」いるか)。
    pub fn is_live(&self, addr: u64) -> bool {
        addr >= self.sp && addr < self.base
    }
}

#[derive(Clone, Debug)]
pub struct FrameInfo {
    pub func: StrId,
    pub sp: u64,
    pub entered: Tick,
}

#[derive(Clone, Debug)]
pub struct VarInfo {
    pub name: StrId,
    pub addr: u64,
    pub size: u32,
    pub born: Tick,
    /// `None` なら生存中。`Some` なら死んだ時刻 (バイトはまだ残っている)。
    pub died: Option<Tick>,
}

#[derive(Clone, Debug, Default)]
pub struct ThreadState {
    pub stack: StackWindow,
    pub frames: Vec<FrameInfo>,
    pub vars: Vec<VarInfo>,
}

#[derive(Clone, Debug)]
pub struct HeapBlock {
    pub size: u64,
    pub bytes: Vec<u8>,
    pub born: Tick,
    pub last_write: Tick,
    /// `None` なら生存中。`Some` なら解放された時刻。
    pub freed: Option<Tick>,
}

/// ある時点のメモリ状態。
#[derive(Clone, Debug, Default)]
pub struct State {
    pub tick: Tick,
    pub threads: BTreeMap<Tid, ThreadState>,
    /// 解放済みブロックも [`HeapBlock::freed`] 付きで一定期間残す
    /// (「消えた直後」を見せるため)。
    pub heap: BTreeMap<u64, HeapBlock>,
}

impl State {
    pub fn thread(&self, tid: Tid) -> Option<&ThreadState> {
        self.threads.get(&tid)
    }

    pub fn live_heap_bytes(&self) -> u64 {
        self.heap.values().filter(|b| b.freed.is_none()).map(|b| b.size).sum()
    }

    /// レコードを 1 件適用して状態を進める。
    pub fn apply(&mut self, rec: &Record, trace: &Trace) {
        self.tick = rec.tick;
        let t = self.threads.entry(rec.tid).or_default();

        match rec.event {
            Event::Enter { func, sp } => {
                t.frames.push(FrameInfo { func, sp, entered: rec.tick });
            }
            Event::Leave { sp, .. } => {
                t.frames.pop();
                // 抜けたフレームに属していた変数はここで死ぬ。VarDeath が
                // 出ていないもの (watch! を使わなかった束縛) の取りこぼしを拾う。
                for v in t.vars.iter_mut().filter(|v| v.died.is_none() && v.addr < sp) {
                    v.died = Some(rec.tick);
                }
            }
            Event::VarBirth { name, addr, size } => {
                t.vars.push(VarInfo { name, addr, size, born: rec.tick, died: None });
            }
            Event::VarDeath { addr } => {
                if let Some(v) = t.vars.iter_mut().rev().find(|v| v.addr == addr && v.died.is_none())
                {
                    v.died = Some(rec.tick);
                }
            }
            Event::StackDelta { base, span, sp, blob } => {
                let w = &mut t.stack;
                if w.base != base || w.span != span {
                    // 基準が動いた = 記録側が撮り直した。こちらも作り直す。
                    w.base = base;
                    w.span = span;
                    w.bytes = vec![0; span as usize];
                    w.last_write = vec![0; span as usize];
                }
                w.sp = sp;
                mark_writes(&mut w.bytes, &mut w.last_write, trace.blob(blob), rec.tick);
            }
            Event::Alloc { addr, size, .. } => {
                self.heap.insert(
                    addr,
                    HeapBlock {
                        size,
                        bytes: Vec::new(),
                        born: rec.tick,
                        last_write: rec.tick,
                        freed: None,
                    },
                );
            }
            Event::Dealloc { addr, .. } => {
                if let Some(b) = self.heap.get_mut(&addr) {
                    b.freed = Some(rec.tick);
                }
            }
            Event::Realloc { old_addr, new_addr, new_size, .. } => {
                let carried = self.heap.get_mut(&old_addr).map(|b| {
                    b.freed = Some(rec.tick);
                    (b.bytes.clone(), b.born)
                });
                let (mut bytes, born) = carried.unwrap_or_else(|| (Vec::new(), rec.tick));
                bytes.resize(new_size as usize, 0);
                self.heap.insert(
                    new_addr,
                    HeapBlock { size: new_size, bytes, born, last_write: rec.tick, freed: None },
                );
            }
            Event::BlockData { addr, len, blob } => {
                if let Some(b) = self.heap.get_mut(&addr) {
                    b.bytes.resize(len as usize, 0);
                    b.bytes.copy_from_slice(trace.blob(blob));
                    b.last_write = rec.tick;
                }
            }
            Event::Mark { .. } => {}
        }
    }

    /// 解放から `keep` tick 以上経ったブロックを捨てる。
    /// 長いトレースで解放済みブロックが際限なく溜まるのを防ぐ。
    pub fn prune(&mut self, keep: Tick) {
        let now = self.tick;
        self.heap.retain(|_, b| match b.freed {
            Some(f) => now.saturating_sub(f) < keep,
            None => true,
        });
    }
}

/// 差分を適用しつつ、書き換わったバイトに tick を刻む。
fn mark_writes(bytes: &mut Vec<u8>, last_write: &mut [u32], blob: &[u8], tick: Tick) {
    let before = bytes.len();
    if !delta::apply(bytes, blob, before) {
        return;
    }
    // どこが書き換わったかは blob の run 構造そのもの。もう一度読んで印を付ける。
    let mut p = 0usize;
    while p + 8 <= blob.len() {
        let offset = u32::from_le_bytes(blob[p..p + 4].try_into().unwrap()) as usize;
        let len = u32::from_le_bytes(blob[p + 4..p + 8].try_into().unwrap()) as usize;
        p += 8 + len;
        for w in last_write.iter_mut().skip(offset).take(len) {
            *w = tick as u32;
        }
    }
}

/// レコード `i` に続くスナップショットまで含めた位置を返す。
///
/// 記録側はイベントを書いた**後**に撮影結果 (`StackDelta` / `BlockData`) を書く。
/// 「このイベントの時点の状態」を見たいときは、撮影結果まで適用しないと
/// メモリの中身も生死の境界も 1 手前のままになる。
pub fn settled_index(trace: &Trace, i: usize) -> usize {
    let mut n = (i + 1).min(trace.records.len());
    while n < trace.records.len()
        && matches!(
            trace.records[n].event,
            Event::StackDelta { .. } | Event::BlockData { .. }
        )
    {
        n += 1;
    }
    n
}

/// キーフレーム付きの再生器。
pub struct Replay {
    keyframes: Vec<(usize, State)>,
    interval: usize,
}

impl Replay {
    /// `interval` レコードごとにキーフレームを作る。
    ///
    /// 小さくするとシークが速くなるがメモリを食う。既定 512 なら、
    /// 最悪でも 512 レコードぶんの再適用でどこへでも飛べる。
    pub fn build(trace: &Trace, interval: usize) -> Self {
        let interval = interval.max(1);
        let mut keyframes = vec![(0, State::default())];
        let mut state = State::default();
        for (i, rec) in trace.records.iter().enumerate() {
            state.apply(rec, trace);
            if (i + 1) % interval == 0 {
                keyframes.push((i + 1, state.clone()));
            }
        }
        Self { keyframes, interval }
    }

    /// 先頭から `n` 件のレコードを適用した状態を返す。
    pub fn state_after(&self, trace: &Trace, n: usize) -> State {
        let n = n.min(trace.records.len());
        let k = (n / self.interval).min(self.keyframes.len() - 1);
        let (from, ref base) = self.keyframes[k];
        let mut state = base.clone();
        for rec in &trace.records[from..n] {
            state.apply(rec, trace);
        }
        state
    }

    pub fn keyframe_count(&self) -> usize {
        self.keyframes.len()
    }
}
