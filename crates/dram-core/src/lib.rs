//! `dram` の記録側とビューア側が共有する唯一の契約。
//!
//! ここに含まれるのは (1) イベントスキーマ と (2) `.dram` ファイル形式 の二つだけ。
//! 記録手段 (自前計装 / 外部アタッチ) が将来変わっても、この層は据え置ける。

use serde::{Deserialize, Serialize};

pub mod format;
pub mod strings;

pub use format::{TraceReader, TraceWriter};
pub use strings::{StrId, StringTable};

/// 全スレッドを跨ぐ単調増加カウンタ。イベントの**全順序**を与える。
///
/// 壁時計 (`Record::wall_ns`) はスレッド間で逆転しうるので、順序付けには必ずこちらを使う。
pub type Tick = u64;

/// 記録側が割り当てる論理スレッド ID (`std::thread::ThreadId` ではない)。
pub type Tid = u32;

/// 一つの観測イベント。
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
pub struct Record {
    pub tick: Tick,
    /// 記録開始からの経過ナノ秒。再生ペース用であって、順序付け用ではない。
    pub wall_ns: u64,
    pub tid: Tid,
    pub event: Event,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
pub enum Event {
    // ---- ヒープ ----
    Alloc { addr: u64, size: u64, align: u32 },
    /// `new_addr == old_addr` なら in-place 拡張 (移動していない)。
    Realloc { old_addr: u64, new_addr: u64, old_size: u64, new_size: u64, align: u32 },
    Dealloc { addr: u64, size: u64 },

    // ---- スタック ----
    /// `sp` はフレーム内ローカルのアドレスから得た近似スタックポインタ。
    /// 絶対値ではなく**フレーム間の大小関係**にだけ意味がある。
    Enter { func: StrId, sp: u64 },
    Leave { func: StrId, sp: u64 },

    // ---- 変数スロット (P3) ----
    VarBirth { name: StrId, addr: u64, size: u32 },
    VarDeath { addr: u64 },

    // ---- 任意マーカ ----
    Mark { label: StrId },
}

impl Event {
    /// このイベントが指すメモリ領域の代表アドレス。可視化のレイアウトに使う。
    pub fn addr(&self) -> Option<u64> {
        match *self {
            Event::Alloc { addr, .. } | Event::Dealloc { addr, .. } => Some(addr),
            Event::Realloc { new_addr, .. } => Some(new_addr),
            Event::Enter { sp, .. } | Event::Leave { sp, .. } => Some(sp),
            Event::VarBirth { addr, .. } | Event::VarDeath { addr } => Some(addr),
            Event::Mark { .. } => None,
        }
    }

    pub fn region(&self) -> Region {
        match self {
            Event::Alloc { .. } | Event::Realloc { .. } | Event::Dealloc { .. } => Region::Heap,
            Event::Enter { .. } | Event::Leave { .. } | Event::VarBirth { .. } | Event::VarDeath { .. } => Region::Stack,
            Event::Mark { .. } => Region::Meta,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Region {
    Heap,
    Stack,
    Meta,
}
