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

impl HexView<'_> {
    /// 貼り付け用のテキストに落とす。
    ///
    /// 画面と違って色が使えないので、生死の境目は区切り線で示す。
    /// 同じ内容の行が続くところは `*` 1 行に畳む (`hexdump -C` と同じ作法)。
    /// ゼロが数千行続くだけで貼り付け先が溢れるため、これが無いと共有に使えない。
    pub fn to_text(&self, header: &str) -> String {
        let mut out = String::with_capacity(self.bytes.len() * 4);
        for line in header.lines() {
            out.push_str("# ");
            out.push_str(line);
            out.push('\n');
        }
        out.push_str("# '*' は直前の行と同じ内容が続くことを示す\n");

        let rows = self.bytes.len().div_ceil(COLS);
        let mut folded = false;
        let mut sp_marked = self.live_from.is_none();

        for row in 0..rows {
            let start = row * COLS;
            let end = (start + COLS).min(self.bytes.len());
            let addr = self.base + start as u64;

            // 生死の境目に線を入れる。ここより下 (アドレス大) が生きている側。
            let mut crosses_sp = false;
            if !sp_marked {
                if let Some(sp) = self.live_from {
                    if addr >= sp {
                        out.push_str(&format!(
                            "{:-<58} sp = {sp:#x} (これより下が生存)\n",
                            ""
                        ));
                        sp_marked = true;
                        crosses_sp = true;
                    }
                }
            }

            // 直前と同じ内容なら畳む。ただし次の 3 つは必ず出す:
            // 最初と最後の行 (両端が分からないと貼られた側が位置を復元できない)、
            // そして sp の行 (境界線だけあって中身が見えないのでは意味がない)。
            let same_as_prev = row > 0
                && end - start == COLS
                && self.bytes[start - COLS..start] == self.bytes[start..end];
            if same_as_prev && row + 1 < rows && !crosses_sp {
                if !folded {
                    out.push_str("*\n");
                    folded = true;
                }
                continue;
            }
            folded = false;

            out.push_str(&format!("{addr:010x}  "));
            for i in start..start + COLS {
                if i % 8 == 0 && i != start {
                    out.push(' ');
                }
                if i >= end {
                    out.push_str("   ");
                } else {
                    out.push_str(&format!("{:02x} ", self.bytes[i]));
                }
            }
            out.push(' ');
            for i in start..end {
                let b = self.bytes[i];
                out.push(if (0x20..0x7f).contains(&b) { b as char } else { '.' });
            }
            out.push('\n');
        }
        out
    }
}

fn lerp(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let f = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t) as u8;
    Color32::from_rgb(f(a.r(), b.r()), f(a.g(), b.g()), f(a.b(), b.b()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view<'a>(bytes: &'a [u8], live_from: Option<u64>) -> HexView<'a> {
        HexView {
            bytes,
            base: 0x1000,
            last_write: &[],
            fallback_write: 0,
            now: 0,
            live_from,
            bands: &[],
            scroll_to: None,
            palette: Palette::default(),
        }
    }

    /// 畳み込みが無いと、ゼロが数千行続くだけで貼り付け先が溢れる。
    /// これが機能しないとコピー機能の意味が無い。
    #[test]
    fn folds_long_runs_of_identical_rows() {
        let mut bytes = vec![0u8; 16 * 500];
        bytes[16 * 400] = 0xab; // 途中に 1 バイトだけ違う行を作る

        let text = view(&bytes, None).to_text("test");
        let body: Vec<&str> = text.lines().filter(|l| !l.starts_with('#')).collect();

        assert!(body.len() < 20, "500 rows should fold to a handful, got {}", body.len());
        assert!(body.iter().any(|l| *l == "*"), "no fold marker emitted");
        assert!(
            body.iter().any(|l| l.contains("ab")),
            "the one differing row must survive folding"
        );
    }

    /// 範囲の両端が分からないと、貼られた側がどこの話か復元できない。
    #[test]
    fn always_emits_the_first_and_last_row() {
        let bytes = vec![0u8; 16 * 100];
        let text = view(&bytes, None).to_text("test");
        let body: Vec<&str> = text.lines().filter(|l| !l.starts_with('#')).collect();

        assert!(body[0].starts_with("0000001000"), "first row missing: {:?}", body[0]);
        let last = body.last().unwrap();
        let last_addr = 0x1000 + 16 * 99;
        assert!(
            last.starts_with(&format!("{last_addr:010x}")),
            "last row missing: {last:?}"
        );
    }

    /// 色が使えないテキストでは、生死の境目を線で示すしかない。
    #[test]
    fn marks_where_the_live_region_starts() {
        let bytes = vec![0u8; 16 * 10];
        let sp = 0x1000 + 16 * 4;
        let text = view(&bytes, Some(sp)).to_text("test");

        let lines: Vec<&str> = text.lines().collect();
        let sep = lines.iter().position(|l| l.contains("sp = ")).expect("no sp separator");
        let row = lines
            .iter()
            .position(|l| l.starts_with(&format!("{sp:010x}")))
            .expect("sp row missing");
        assert_eq!(sep + 1, row, "the separator must sit directly above the sp row");
    }

    /// 畳んだ行を戻せば元のバイト列に一致すること。
    /// 「短いが嘘」では共有に使えない。
    #[test]
    fn folded_text_still_describes_every_byte() {
        let mut bytes = vec![0u8; 16 * 40];
        bytes[16 * 10..16 * 11].fill(0x11);
        bytes[16 * 30..16 * 31].fill(0x22);

        let text = view(&bytes, None).to_text("test");
        let mut rebuilt = vec![0u8; 0];
        let mut last_row: Option<Vec<u8>> = None;

        for line in text.lines().filter(|l| !l.starts_with('#')) {
            if line == "*" {
                // 次に出る行のアドレスまで、直前の行を繰り返す。
                continue;
            }
            let addr = usize::from_str_radix(line.split_whitespace().next().unwrap(), 16).unwrap();
            let at = addr - 0x1000;
            if rebuilt.len() < at {
                let fill = last_row.clone().expect("fold before any row");
                while rebuilt.len() < at {
                    rebuilt.extend_from_slice(&fill);
                }
            }
            let row: Vec<u8> = line[12..]
                .split_whitespace()
                .take_while(|t| t.len() == 2 && u8::from_str_radix(t, 16).is_ok())
                .map(|t| u8::from_str_radix(t, 16).unwrap())
                .collect();
            rebuilt.extend_from_slice(&row);
            last_row = Some(row);
        }

        assert_eq!(rebuilt, bytes, "folded text does not reconstruct the original bytes");
    }
}
