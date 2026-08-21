//! ヒープとスタックの動きを記録し、あとからアニメーションとして再生するための計装クレート。
//!
//! # 使い方
//!
//! ```ignore
//! #[global_allocator]
//! static ALLOC: dram::Alloc = dram::Alloc::system();
//!
//! #[dram::trace(vars)]
//! fn build() -> Vec<u32> {
//!     let mut v = Vec::new();
//!     v.extend(0..100);
//!     v
//! }
//!
//! fn main() -> std::io::Result<()> {
//!     let session = dram::init("trace.dram")?;
//!     build();
//!     session.finish()
//! }
//! ```
//!
//! # 注意
//!
//! リリースビルドではローカル変数がレジスタに載ったままメモリに現れないことがある。
//! スタックの絵を見たい場合は `opt-level = 0` で記録すること
//! (ワークスペースの `[profile.dev]` が既定でそうなっている)。

pub use dram_core::{Event, Record, Region, StrId, StringTable, Tick, Tid};
pub use dram_core::format::{Trace, TraceReader, TraceWriter};
pub use dram_macros::trace;
pub use dram_record::{
    Alloc, Config, Frame, Session, Slot, dropped_events, heap_overflows, init, init_with,
};

/// `#[dram::trace]` の展開先。直接呼ぶ必要はない。
#[doc(hidden)]
pub use dram_record::frame as __frame;

/// `#[dram::trace(vars)]` の展開先。直接呼ぶ必要はない。
#[doc(hidden)]
pub use dram_record::slot_of as __slot_of;

/// `mark!` の展開先。直接呼ぶ必要はない。
#[doc(hidden)]
pub use dram_record::mark_at as __mark_at;

#[doc(hidden)]
pub use dram_record::stack_pointer as __stack_pointer;

/// 呼び出し元の現在のスタックポインタ。
///
/// マクロなのは、関数呼び出しを挟むとそのフレームの sp になってしまうため
/// (中身は `#[inline(always)]` でインラインアセンブラから直接読む)。
#[macro_export]
macro_rules! sp {
    () => {
        $crate::__stack_pointer()
    };
}

/// タイムライン上に任意のラベルを打つ。
///
/// ```ignore
/// dram::mark!("読み込み完了");
/// ```
#[macro_export]
macro_rules! mark {
    ($label:literal) => {
        $crate::__mark_at($label, $crate::sp!())
    };
}

/// 任意の束縛を手動で変数スロットとして記録する。
///
/// `#[trace(vars)]` が拾わない場所 (ネストしたブロック、分割パターンの片側など) で使う。
/// 返り値のガードが生きている間がスロットの寿命。
#[macro_export]
macro_rules! watch {
    ($var:ident) => {
        $crate::__slot_of(stringify!($var), &$var, $crate::sp!())
    };
    ($name:literal, $expr:expr) => {
        $crate::__slot_of($name, &$expr, $crate::sp!())
    };
}
