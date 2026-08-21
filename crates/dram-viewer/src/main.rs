//! `.dram` トレースをメモリの絵として再生する。
//!
//! 状態の復元は `dram_core::replay` が持っているので、ここは描画と操作だけ。

mod hex;

use dram_core::replay::{Replay, State};
use dram_core::{Event, StrId, Tid, Trace, TraceReader, settled_index};
use egui::{Color32, RichText};
use hex::{Band, HexView, Palette};

/// キーフレーム間隔。小さいほどシークが速くメモリを食う。
const KEYFRAME_EVERY: usize = 256;

fn main() -> eframe::Result {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(path) = args.first().filter(|a| !a.starts_with('-')).cloned() else {
        eprintln!("usage: dram-viewer <trace.dram> [--at N]");
        std::process::exit(2);
    };
    // 特定の時点を直接開く。長いトレースで「あの瞬間」を人に見せるときに使う。
    let start_at = args
        .iter()
        .position(|a| a == "--at")
        .and_then(|i| args.get(i + 1))
        .and_then(|v| v.parse::<usize>().ok());

    let trace = match TraceReader::read(&path) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("{path}: {e}");
            std::process::exit(1);
        }
    };
    eprintln!(
        "{path}: {} events, {} blobs ({} KiB)",
        trace.records.len(),
        trace.blobs.len(),
        trace.blob_bytes() / 1024
    );

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1440.0, 900.0]),
        ..Default::default()
    };
    eframe::run_native(
        &format!("dram — {path}"),
        options,
        Box::new(|cc| {
            cc.egui_ctx.set_theme(egui::ThemePreference::Dark);
            let mut app = App::new(trace);
            if let Some(n) = start_at {
                app.seek(n);
            }
            Ok(Box::new(app))
        }),
    )
}

struct App {
    trace: Trace,
    replay: Replay,
    /// 適用済みレコード数。これがタイムライン上の位置。
    cursor: usize,
    state: State,
    playing: bool,
    /// 1 秒あたり何イベント進めるか。
    speed: f32,
    carry: f32,
    tid: Tid,
    selected_block: Option<u64>,
    follow_sp: bool,
}

impl App {
    fn new(trace: Trace) -> Self {
        let replay = Replay::build(&trace, KEYFRAME_EVERY);
        let state = replay.state_after(&trace, 0);
        Self {
            trace,
            replay,
            cursor: 0,
            state,
            playing: false,
            speed: 30.0,
            carry: 0.0,
            tid: 0,
            selected_block: None,
            follow_sp: true,
        }
    }

    fn seek(&mut self, n: usize) {
        let n = n.min(self.trace.records.len());
        if n == self.cursor {
            return;
        }
        // 少し先へ進むだけなら差分適用の方が安い。巻き戻しと大跳びはキーフレームから。
        if n > self.cursor && n - self.cursor <= KEYFRAME_EVERY {
            for rec in &self.trace.records[self.cursor..n] {
                self.state.apply(rec, &self.trace);
            }
        } else {
            self.state = self.replay.state_after(&self.trace, n);
        }
        self.cursor = n;
    }

    /// 「意味のあるイベント」1 つぶん進む。撮影結果は付随物なので飛ばす。
    fn step(&mut self, forward: bool) {
        if forward {
            let mut n = self.cursor;
            while n < self.trace.records.len() && is_snapshot(&self.trace.records[n].event) {
                n += 1;
            }
            self.seek(settled_index(&self.trace, n));
        } else {
            let mut n = self.cursor.saturating_sub(1);
            while n > 0 && is_snapshot(&self.trace.records[n - 1].event) {
                n -= 1;
            }
            self.seek(n.saturating_sub(1).max(0));
        }
    }

    fn name(&self, id: StrId) -> &str {
        self.trace.strings.resolve(id)
    }

    /// カーソル直前の「意味のあるイベント」の説明。
    fn current_label(&self) -> String {
        let Some(rec) = self.trace.records[..self.cursor]
            .iter()
            .rev()
            .find(|r| !is_snapshot(&r.event))
        else {
            return "—".into();
        };
        match rec.event {
            Event::Enter { func, .. } => format!("→ {}", self.name(func)),
            Event::Leave { func, .. } => format!("← {}", self.name(func)),
            Event::Alloc { addr, size, .. } => format!("alloc {size} B @ {addr:#x}"),
            Event::Dealloc { addr, size } => format!("free {size} B @ {addr:#x}"),
            Event::Realloc { old_addr, new_addr, new_size, .. } => {
                format!("realloc → {new_size} B  {old_addr:#x} → {new_addr:#x}")
            }
            Event::VarBirth { name, addr, size } => {
                format!("var {} : {size} B @ {addr:#x}", self.name(name))
            }
            Event::VarDeath { addr } => format!("var† @ {addr:#x}"),
            Event::Mark { label } => format!("── {} ──", self.name(label)),
            _ => "—".into(),
        }
    }
}

fn is_snapshot(e: &Event) -> bool {
    matches!(e, Event::StackDelta { .. } | Event::BlockData { .. })
}

const LIVE_BAND: Color32 = Color32::from_rgb(28, 52, 78);
const DEAD_BAND: Color32 = Color32::from_rgb(72, 32, 32);
const LIVE_TEXT: Color32 = Color32::from_rgb(126, 190, 255);
const DEAD_TEXT: Color32 = Color32::from_rgb(214, 120, 120);

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if self.playing {
            self.carry += ctx.input(|i| i.stable_dt) * self.speed;
            let steps = self.carry.floor().max(0.0) as usize;
            if steps > 0 {
                self.carry -= steps as f32;
                self.seek(self.cursor + steps);
            }
            if self.cursor >= self.trace.records.len() {
                self.playing = false;
            }
            ctx.request_repaint();
        }

        // パネルは追加した順に外側から内側へ積まれる。CentralPanel は必ず最後。
        self.transport(ui);
        self.stack_info(ui);
        self.heap_list(ui);
        self.heap_hex(ui);
        self.stack_hex(ui);
    }
}

impl App {
    fn transport(&mut self, ui: &mut egui::Ui) {
        egui::Panel::top("transport").show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if ui.button("⏮").on_hover_text("最初へ").clicked() {
                    self.playing = false;
                    self.seek(0);
                }
                if ui.button("◀").on_hover_text("1 イベント戻る").clicked() {
                    self.playing = false;
                    self.step(false);
                }
                let play = if self.playing { "⏸" } else { "▶" };
                if ui.button(play).clicked() {
                    if self.cursor >= self.trace.records.len() {
                        self.seek(0);
                    }
                    self.playing = !self.playing;
                }
                if ui.button("▶|").on_hover_text("1 イベント進む").clicked() {
                    self.playing = false;
                    self.step(true);
                }
                if ui.button("⏭").on_hover_text("最後へ").clicked() {
                    self.playing = false;
                    self.seek(self.trace.records.len());
                }

                ui.separator();
                ui.add(
                    egui::Slider::new(&mut self.speed, 1.0..=5000.0)
                        .logarithmic(true)
                        .text("ev/s"),
                );
                ui.checkbox(&mut self.follow_sp, "sp を追う");
            });

            ui.horizontal(|ui| {
                let last = self.trace.records.len();
                let mut pos = self.cursor;
                let slider = ui.add_sized(
                    [ui.available_width() - 260.0, 20.0],
                    egui::Slider::new(&mut pos, 0..=last).show_value(false),
                );
                if slider.changed() {
                    self.playing = false;
                    self.seek(pos);
                }
                ui.monospace(format!("{}/{}", self.cursor, last));
                let ms = self
                    .trace
                    .records
                    .get(self.cursor.saturating_sub(1))
                    .map(|r| r.wall_ns as f64 / 1e6)
                    .unwrap_or(0.0);
                ui.monospace(format!("{ms:8.3} ms"));
            });

            ui.horizontal(|ui| {
                ui.label(RichText::new(self.current_label()).monospace().strong());
            });
            ui.add_space(4.0);
        });
    }

    fn stack_info(&mut self, ui: &mut egui::Ui) {
        egui::Panel::left("stack_info").default_size(300.0).resizable(true).show(ui, |ui| {
            let tids: Vec<Tid> = self.state.threads.keys().copied().collect();
            if tids.len() > 1 {
                ui.horizontal(|ui| {
                    ui.label("thread");
                    for t in &tids {
                        ui.selectable_value(&mut self.tid, *t, format!("t{t}"));
                    }
                });
                ui.separator();
            }
            let tid = if tids.contains(&self.tid) {
                self.tid
            } else {
                tids.first().copied().unwrap_or(0)
            };

            let Some(th) = self.state.threads.get(&tid) else {
                ui.label("(まだイベントがありません)");
                return;
            };

            ui.heading("Call stack");
            egui::ScrollArea::vertical().id_salt("frames").max_height(220.0).show(ui, |ui| {
                if th.frames.is_empty() {
                    ui.label(RichText::new("(空)").weak());
                }
                for (d, f) in th.frames.iter().enumerate() {
                    ui.label(
                        RichText::new(format!(
                            "{}{}  sp={:#x}",
                            "  ".repeat(d),
                            self.trace.strings.resolve(f.func),
                            f.sp
                        ))
                        .monospace(),
                    );
                }
            });

            ui.separator();
            ui.heading("Variables");
            egui::ScrollArea::vertical().id_salt("vars").show(ui, |ui| {
                // 新しいものを上に。死んだものも少しの間は残して見せる。
                for v in th.vars.iter().rev().take(60) {
                    let (mark, color) = match v.died {
                        None => ("●", LIVE_TEXT),
                        Some(_) => ("✝", DEAD_TEXT),
                    };
                    let bytes = th
                        .stack
                        .index_of(v.addr)
                        .map(|i| preview(&th.stack.bytes, i, v.size as usize))
                        .unwrap_or_else(|| "(窓の外)".into());
                    ui.label(
                        RichText::new(format!(
                            "{mark} {:<12} {:>3}B @{:#x}  {bytes}",
                            self.trace.strings.resolve(v.name),
                            v.size,
                            v.addr
                        ))
                        .monospace()
                        .color(color),
                    );
                }
            });
        });
    }

    fn heap_list(&mut self, ui: &mut egui::Ui) {
        egui::Panel::right("heap_list").default_size(340.0).resizable(true).show(ui, |ui| {
            let live: u64 = self.state.live_heap_bytes();
            let n_live = self.state.heap.values().filter(|b| b.freed.is_none()).count();
            ui.heading("Heap");
            ui.label(RichText::new(format!("{n_live} blocks / {live} B live")).monospace());
            ui.separator();

            let now = self.state.tick;
            let mut pick = None;
            egui::ScrollArea::vertical().id_salt("blocks").show(ui, |ui| {
                for (addr, b) in &self.state.heap {
                    let dead = b.freed.is_some();
                    let color = if dead { DEAD_TEXT } else { LIVE_TEXT };
                    let mark = if dead { "✝" } else { "●" };
                    let age = now.saturating_sub(b.last_write);
                    let text = RichText::new(format!(
                        "{mark} {:#012x} {:>6} B  age {age:>5}",
                        addr, b.size
                    ))
                    .monospace()
                    .color(color);
                    if ui.selectable_label(self.selected_block == Some(*addr), text).clicked() {
                        pick = Some(*addr);
                    }
                }
            });
            if let Some(a) = pick {
                self.selected_block = Some(a);
            }

            // 未選択なら、直近で書き換わった生存ブロックを勝手に選ぶ。
            // 何も表示されない画面から始まるより、動いているものが見えた方がいい。
            if self.selected_block.is_none_or(|a| !self.state.heap.contains_key(&a)) {
                self.selected_block = self
                    .state
                    .heap
                    .iter()
                    .filter(|(_, b)| b.freed.is_none() && !b.bytes.is_empty())
                    .max_by_key(|(_, b)| b.last_write)
                    .map(|(a, _)| *a);
            }
        });
    }

    fn heap_hex(&mut self, ui: &mut egui::Ui) {
        egui::Panel::bottom("heap_hex")
            .default_size(240.0)
            .resizable(true)
            .show(ui, |ui| {
                let Some(addr) = self.selected_block else {
                    ui.label(RichText::new("ヒープブロックを選択してください").weak());
                    return;
                };
                let Some(b) = self.state.heap.get(&addr) else { return };
                let status = match b.freed {
                    None => "live".to_string(),
                    Some(t) => format!("freed @tick {t}"),
                };

                let view = HexView {
                    bytes: &b.bytes,
                    base: addr,
                    last_write: &[],
                    fallback_write: b.last_write,
                    now: self.state.tick,
                    // 解放済みブロックは全体が幽霊。
                    live_from: b.freed.map(|_| u64::MAX),
                    bands: &[],
                    scroll_to: None,
                    palette: Palette::default(),
                };

                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("heap {addr:#x}  {} B", b.size)).monospace().strong(),
                    );
                    let color = if b.freed.is_some() { DEAD_TEXT } else { LIVE_TEXT };
                    ui.label(RichText::new(&status).color(color));
                    if ui
                        .button("📋 コピー")
                        .on_hover_text("このブロックの内容をクリップボードへ")
                        .clicked()
                    {
                        let header = format!(
                            "dram — heap {addr:#x}  {} B  {status}\n{}",
                            b.size,
                            self.position_line()
                        );
                        ui.ctx().copy_text(view.to_text(&header));
                    }
                });

                view.show(ui);
            });
    }

    fn stack_hex(&mut self, ui: &mut egui::Ui) {
        egui::CentralPanel::default().show(ui, |ui| {
            let tid = if self.state.threads.contains_key(&self.tid) {
                self.tid
            } else {
                self.state.threads.keys().next().copied().unwrap_or(0)
            };
            let Some(th) = self.state.threads.get(&tid) else {
                ui.centered_and_justified(|ui| {
                    ui.label(RichText::new("▶ を押すと再生が始まります").weak());
                });
                return;
            };
            let w = &th.stack;
            if w.bytes.is_empty() {
                ui.centered_and_justified(|ui| {
                    ui.label(RichText::new("まだスタックが撮影されていません").weak());
                });
                return;
            }

            let bands: Vec<Band> = th
                .vars
                .iter()
                .rev()
                .take(64)
                .map(|v| Band {
                    addr: v.addr,
                    len: v.size,
                    color: if v.died.is_none() { LIVE_BAND } else { DEAD_BAND },
                })
                .collect();

            let view = HexView {
                bytes: &w.bytes,
                base: w.start(),
                last_write: &w.last_write,
                fallback_write: 0,
                now: self.state.tick,
                live_from: Some(w.sp),
                bands: &bands,
                scroll_to: (self.follow_sp && self.playing).then_some(w.sp),
                palette: Palette::default(),
            };

            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!("stack t{tid}  [{:#x}..{:#x})", w.start(), w.base))
                        .monospace()
                        .strong(),
                );
                ui.label(RichText::new(format!("sp={:#x}", w.sp)).monospace().color(LIVE_TEXT));
                ui.label(RichText::new("■ 生存").color(LIVE_TEXT));
                ui.label(RichText::new("■ 幽霊 (pop 済み・上書き待ち)").color(DEAD_TEXT));
                let head = |range: &str| {
                    format!(
                        "dram — stack t{tid} ({range})\n{}\nwindow [{:#x}..{:#x})  sp={:#x}",
                        self.position_line(),
                        w.start(),
                        w.base,
                        w.sp
                    )
                };

                if ui
                    .button("📋 全体")
                    .on_hover_text(
                        "撮影範囲すべてをクリップボードへ。同じ内容が続く行は \
                         * 1 行に畳むので、ゼロだらけでも短く収まる",
                    )
                    .clicked()
                {
                    ui.ctx().copy_text(view.to_text(&head("全体")));
                }

                if ui
                    .button("📋 sp 付近")
                    .on_hover_text(
                        "sp の上下 512 B だけをコピーする。全体は行数が多く、\
                         貼り付け先で切られることがある",
                    )
                    .clicked()
                {
                    let (lo, hi) = Self::near_sp_range(w);
                    let near = HexView {
                        bytes: &w.bytes[lo..hi],
                        base: w.start() + lo as u64,
                        last_write: &w.last_write[lo..hi],
                        fallback_write: 0,
                        now: self.state.tick,
                        live_from: Some(w.sp),
                        bands: &[],
                        scroll_to: None,
                        palette: Palette::default(),
                    };
                    ui.ctx().copy_text(near.to_text(&head("sp 付近")));
                }
            });

            view.show(ui);
        });
    }

    /// sp の上下 512 B の範囲。上 = より深い側 (幽霊)、下 = 生きている側。
///
/// 全体をコピーすると数百行になり、貼り付け先で切られることがある。
/// 見たいのはたいてい sp のまわりなので、そこだけ切り出せるようにしておく。
fn near_sp_range(w: &dram_core::StackWindow) -> (usize, usize) {
    const AROUND: usize = 512;
    let at = w.index_of(w.sp).unwrap_or(w.bytes.len());
    let lo = at.saturating_sub(AROUND) & !0xf;
    let hi = (at + AROUND).min(w.bytes.len());
    (lo, hi)
}

/// 貼り付けたテキストがどの時点のものか分かるようにする 1 行。
    fn position_line(&self) -> String {
        let ms = self
            .trace
            .records
            .get(self.cursor.saturating_sub(1))
            .map(|r| r.wall_ns as f64 / 1e6)
            .unwrap_or(0.0);
        format!(
            "event {}/{}  tick {}  {ms:.3} ms",
            self.cursor,
            self.trace.records.len(),
            self.state.tick
        )
    }
}

/// 変数の先頭数バイトを読みやすい形にする。
fn preview(bytes: &[u8], at: usize, size: usize) -> String {
    let end = (at + size).min(bytes.len());
    let slice = &bytes[at..end];
    match size {
        1 => format!("{:#04x}", slice[0]),
        2 | 4 | 8 if slice.len() == size => {
            let mut v = 0u64;
            for (i, b) in slice.iter().enumerate() {
                v |= (*b as u64) << (8 * i);
            }
            format!("{v}")
        }
        _ => slice.iter().take(8).map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[global_allocator]
    static ALLOC: dram::Alloc = dram::Alloc::system();

    #[dram::trace(vars)]
    fn recurse(n: u32, acc: &mut Vec<String>) -> u64 {
        let label = format!("depth-{n}");
        acc.push(label);
        if n == 0 { 0 } else { n as u64 + recurse(n - 1, acc) }
    }

    /// 記録器はプロセスに 1 つしかないので、記録するテストは直列に走らせる。
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn sample_trace() -> Trace {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let path = std::env::temp_dir().join("dram-viewer-ui.dram");
        let session = dram::init(&path).unwrap();
        dram::mark!("start");
        let mut acc = Vec::new();
        recurse(6, &mut acc);
        drop(acc);
        dram::mark!("end");
        session.finish().unwrap();
        TraceReader::read(&path).unwrap()
    }

    /// UI をヘッドレスで実際に走らせる。
    ///
    /// レイアウトまで通るので、hex ビューの範囲計算やスライダの範囲など、
    /// 「描いてみないと分からない」種類の破綻を捕まえられる。
    #[test]
    fn ui_survives_scrubbing_the_whole_trace() {
        let trace = sample_trace();
        let total = trace.records.len();
        assert!(total > 20, "sample trace is too small to be meaningful: {total}");

        let mut app = App::new(trace);
        // 端・境界・途中をひととおり。巻き戻しも混ぜる。
        let stops: Vec<usize> =
            vec![0, 1, 2, total / 4, total / 2, total, total / 3, 0, total - 1, total];

        for n in stops {
            app.seek(n);
            egui::__run_test_ui(|ui| {
                app.transport(ui);
                app.stack_info(ui);
                app.heap_list(ui);
                app.heap_hex(ui);
                app.stack_hex(ui);
            });
        }
    }

    /// 再生ボタンを押したときと同じ経路 — 1 イベントずつ進めながら描く。
    #[test]
    fn ui_survives_stepping_event_by_event() {
        let trace = sample_trace();
        let mut app = App::new(trace);
        for _ in 0..80 {
            app.step(true);
            egui::__run_test_ui(|ui| {
                app.stack_hex(ui);
                app.stack_info(ui);
            });
        }
        // 逆再生も同じだけ
        for _ in 0..80 {
            app.step(false);
            egui::__run_test_ui(|ui| {
                app.stack_hex(ui);
                app.stack_info(ui);
            });
        }
    }

    /// sp 付近の切り出しが、どんな sp の位置でも範囲外にならないこと。
    /// ここを踏み外すとボタンを押した瞬間に落ちる。
    #[test]
    fn near_sp_range_stays_in_bounds() {
        let trace = sample_trace();
        let total = trace.records.len();
        let mut app = App::new(trace);

        for n in [0, 1, total / 4, total / 2, total * 3 / 4, total] {
            app.seek(n);
            for th in app.state.threads.values() {
                let w = &th.stack;
                if w.bytes.is_empty() {
                    continue;
                }
                let (lo, hi) = App::near_sp_range(w);
                assert!(lo <= hi, "inverted range at n={n}: {lo}..{hi}");
                assert!(hi <= w.bytes.len(), "range past the end at n={n}: {hi}");
                assert!(hi <= w.last_write.len(), "last_write is shorter than bytes");
                // 実際にスライスしてみる。ここで落ちるならボタンでも落ちる。
                let _ = &w.bytes[lo..hi];
                let _ = &w.last_write[lo..hi];
                // sp が窓の中にあるなら、切り出しに必ず含まれること。
                if let Some(at) = w.index_of(w.sp) {
                    assert!(lo <= at && at <= hi, "sp fell outside its own excerpt at n={n}");
                }
            }
        }
    }

    /// 表示されている内容が「空でない」こと。
    /// 落ちないだけのテストは、真っ黒な画面でも通ってしまう。
    #[test]
    fn shows_actual_content_midway() {
        let trace = sample_trace();
        let total = trace.records.len();
        let mut app = App::new(trace);
        app.seek(total * 2 / 3);

        let th = app.state.threads.values().next().expect("no thread state");
        assert!(!th.stack.bytes.is_empty(), "stack window is empty");
        assert!(th.stack.bytes.iter().any(|&b| b != 0), "stack window is all zeros");
        assert!(th.stack.sp > 0 && th.stack.sp < th.stack.base, "sp is outside the window");
        assert!(!th.frames.is_empty(), "call stack is empty midway through a recursion");
        assert!(th.vars.iter().any(|v| v.died.is_none()), "no live variables midway");

        let with_bytes = app.state.heap.values().filter(|b| !b.bytes.is_empty()).count();
        assert!(with_bytes > 0, "no heap block has its contents recorded");
    }
}

