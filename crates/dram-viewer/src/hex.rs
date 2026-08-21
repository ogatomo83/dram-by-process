//! hex ダンプ表示。
//!
//! 1 行 = 1 つの `LayoutJob` にまとめている。バイトごとに `ui.label` を並べると
//! 16 KiB の窓で数万ウィジェットになるが、この形なら 1 行 1 ガレーで済む。
//! 行そのものも `show_rows` で仮想化してあるので、描くのは見えている数十行だけ。

use egui::text::LayoutJob;
use egui::{Color32, FontId, TextFormat, Ui};

/// 「最後に書き換わってから何 tick 経ったら通常色に戻るか」。
/// これがアニメーションの尾を引く長さになる。
const FADE: u64 = 120;

pub struct Palette {
    /// 生きている非ゼロバイト。
    pub live: Color32,
    /// 生きているゼロバイト。埋め尽くされると読みにくいので落とす。
    pub zero: Color32,
    /// sp より下 = 論理的に死んでいるが、まだ残っているバイト (幽霊)。
    pub ghost: Color32,
    /// 書き換わった直後の色。ここから `live` へ減衰する。
    pub hot: Color32,
    pub address: Color32,
}

impl Default for Palette {
    fn default() -> Self {
        Self {
            live: Color32::from_gray(214),
            zero: Color32::from_gray(96),
            ghost: Color32::from_rgb(120, 78, 78),
            hot: Color32::from_rgb(255, 176, 64),
            address: Color32::from_gray(128),
        }
    }
}

/// バイト列に重ねる帯 (変数スロットなど)。
pub struct Band {
    pub addr: u64,
    pub len: u32,
    pub color: Color32,
}

impl Band {
    fn contains(&self, addr: u64) -> bool {
        addr >= self.addr && addr < self.addr + self.len as u64
    }
}

pub struct HexView<'a> {
    pub bytes: &'a [u8],
    /// `bytes[0]` のアドレス。
    pub base: u64,
    /// バイトごとの最終更新 tick。空なら `fallback_write` を全体に使う。
    pub last_write: &'a [u32],
    pub fallback_write: u64,
    pub now: u64,
    /// このアドレス以上が「生きている」。`None` なら全部生きている扱い。
    pub live_from: Option<u64>,
    pub bands: &'a [Band],
    /// 指定するとその番地が見えるところまでスクロールする。
    pub scroll_to: Option<u64>,
    pub palette: Palette,
}

const COLS: usize = 16;

impl HexView<'_> {
    fn color_of(&self, i: usize, byte: u8, addr: u64) -> Color32 {
        let live = self.live_from.is_none_or(|sp| addr >= sp);
        let resting = if !live {
            self.palette.ghost
        } else if byte == 0 {
            self.palette.zero
        } else {
            self.palette.live
        };

        let written = if self.last_write.is_empty() {
            self.fallback_write
        } else {
            self.last_write.get(i).copied().unwrap_or(0) as u64
        };
        if written == 0 || written > self.now {
            return resting;
        }
        let age = self.now - written;
        if age >= FADE {
            return resting;
        }
        // 書かれた直後ほど hot 寄り。時間とともに通常色へ戻る。
        lerp(self.palette.hot, resting, age as f32 / FADE as f32)
    }

    fn band_at(&self, addr: u64) -> Option<Color32> {
        self.bands.iter().find(|b| b.contains(addr)).map(|b| b.color)
    }

    pub fn show(&self, ui: &mut Ui) {
        let font = FontId::monospace(12.0);
        let row_h = ui.fonts_mut(|f| f.row_height(&font)) + 2.0;
        let rows = self.bytes.len().div_ceil(COLS);

        let mut area = egui::ScrollArea::vertical().auto_shrink([false, false]);
        if let Some(addr) = self.scroll_to {
            if addr >= self.base {
                let row = ((addr - self.base) as usize / COLS).min(rows.saturating_sub(1));
                // 追いかける行を画面の 1/3 あたりに置く。真ん中だと上下が切れて
                // 「どこから来てどこへ行くのか」が見えにくい。
                let target = (row as f32 * row_h - ui.available_height() / 3.0).max(0.0);
                area = area.vertical_scroll_offset(target);
            }
        }

        area.show_rows(ui, row_h, rows, |ui, range| {
            ui.spacing_mut().item_spacing.y = 2.0;
            for row in range {
                let start = row * COLS;
                let end = (start + COLS).min(self.bytes.len());
                ui.label(self.row_job(&font, start, end));
            }
        });
    }

    fn row_job(&self, font: &FontId, start: usize, end: usize) -> LayoutJob {
        let mut job = LayoutJob::default();
        let plain = |c: Color32| TextFormat { font_id: font.clone(), color: c, ..Default::default() };

        job.append(&format!("{:010x}  ", self.base + start as u64), 0.0, plain(self.palette.address));

        for i in start..start + COLS {
            if i % 8 == 0 && i != start {
                job.append(" ", 0.0, plain(self.palette.address));
            }
            if i >= end {
                job.append("   ", 0.0, plain(self.palette.address));
                continue;
            }
            let addr = self.base + i as u64;
            let byte = self.bytes[i];
            let mut fmt = plain(self.color_of(i, byte, addr));
            if let Some(bg) = self.band_at(addr) {
                fmt.background = bg;
            }
            job.append(&format!("{byte:02x} "), 0.0, fmt);
        }

        job.append(" ", 0.0, plain(self.palette.address));
        for i in start..end {
            let addr = self.base + i as u64;
            let byte = self.bytes[i];
            let ch = if (0x20..0x7f).contains(&byte) { byte as char } else { '.' };
            let mut fmt = plain(self.color_of(i, byte, addr));
            if let Some(bg) = self.band_at(addr) {
                fmt.background = bg;
            }
            job.append(&ch.to_string(), 0.0, fmt);
        }
        job
    }
}

fn lerp(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let f = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t) as u8;
    Color32::from_rgb(f(a.r(), b.r()), f(a.g(), b.g()), f(a.b(), b.b()))
}
