//! bivox-capture — the dictation target windows (D-026/D-034/D-035).
//!
//! One binary, two UI variants selected by `--variant`:
//!
//!   1 — **Capture editor** (default): streaming text field + header/buttons,
//!       draft survives across sessions.
//!   2 — **Capture window (with paste)**: a single read-only text field, no
//!       buttons, no labels, no keys. On recognition stop the whole buffer is
//!       copied to the clipboard and the window closes immediately (GNOME
//!       restores focus to the previous window: ready for Ctrl+V).
//!
//! Both variants share `CaptureImpl<T>` — every field and every common method
//! (bus drain, text replacement, clipboard) — and differ only in `draw()`,
//! selected through the `Editor` / `Viewer` marker types. Bus protocol and
//! reader live in the library (`CaptureEv`, `spawn_capture_bus`).

use std::io::Write;
use std::marker::PhantomData;
use std::process::{Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

use bivox::CaptureEv;

// ------------------------------------------------------------------ variants

struct Editor; // marker: full capture editor
struct Viewer; // marker: minimal paste window

type CaptureEditor = CaptureImpl<Editor>;
type CaptureViewer = CaptureImpl<Viewer>;

/// Shared `drain()` must react differently to bus EOF for the two windows.
/// The Editor keeps its draft open ("bus closed — text kept"); the Viewer
/// marks the session over so its next frame copies (if possible) and closes.
/// This hook also avoids closing the Viewer during the initial connecting
/// phase, where `connected` is false but no `BusGone` event has arrived.
trait Variant: Sized {
    fn on_bus_gone(ui: &mut CaptureImpl<Self>);
}

struct CaptureImpl<T> {
    // ALL original Capture fields, shared by both variants:
    rx: Receiver<CaptureEv>,
    text: String,
    // APPEND mode: a new dictation session continues the buffer — previous
    // sessions stay, the live session replaces only its own region starting
    // at `session_start` (byte offset, always a char boundary).
    session_start: usize,
    done: bool, // asr.final received; next partial starts a new session
    copied: bool,
    copied_at: Option<Instant>, // editor: toast then auto-close; viewer: copy guard
    connected: bool,  // bus reader attached (else: connecting badge, D-029)
    t0: std::time::Instant,
    sized: bool,
    status: String, // editor-only transient footer note
    persistent: bool, // capture-only target: copy toast must not close the draft
    _ui: PhantomData<T>,
}

impl<T: Variant> CaptureImpl<T> {
    fn new(rx: Receiver<CaptureEv>, persistent: bool) -> Self {
        Self {
            rx,
            text: String::new(),
            session_start: 0,
            done: false,
            copied: false,
            copied_at: None,
            connected: false,
            sized: false,
            t0: Instant::now(),
            status: String::new(),
            persistent,
            _ui: PhantomData,
        }
    }

    /// Replace the live-session region [from..] with `t`, clamping `from` to
    /// a char boundary first — a stale byte offset (mid-character) must never
    /// panic replace_range.
    fn replace_from(&mut self, from: usize, t: &str) {
        let mut f = from.min(self.text.len());
        while f > 0 && !self.text.is_char_boundary(f) {
            f -= 1;
        }
        self.session_start = f;
        self.text.replace_range(f.., t);
    }

    fn drain(&mut self) {
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                CaptureEv::Up => self.connected = true,
                CaptureEv::Partial(t) => {
                    if self.done {
                        // new session: keep everything written so far,
                        // continue after a single space separator
                        if !self.text.is_empty() && !self.text.ends_with(' ') {
                            self.text.push(' ');
                        }
                        self.session_start = self.text.len();
                        self.done = false;
                        self.status.clear();
                    }
                    self.replace_from(self.session_start, &t);
                }
                CaptureEv::Final(t) => {
                    if !t.is_empty() {
                        self.replace_from(self.session_start, &t);
                    }
                    self.done = true;
                }
                CaptureEv::BusGone => {
                    self.connected = false;
                    if self.status.is_empty() {
                        self.status = "bus closed — text kept".into();
                    }
                    T::on_bus_gone(self);
                }
            }
        }
    }

    fn copy_to_clipboard(&mut self) {
        let text = self.text.clone();
        if text.is_empty() {
            self.status = "nothing to copy".into();
            return;
        }
        // Wayland first, X11 fallback. wl-copy forks and retains ownership
        // after our exit (required for paste to work later).
        let res = Command::new("wl-copy")
            .stdin(Stdio::piped())
            .spawn()
            .and_then(|mut c| {
                c.stdin.as_mut().unwrap().write_all(text.as_bytes())?;
                c.wait()
            });
        let ok = match res {
            Ok(s) if s.success() => true,
            _ => Command::new("xclip")
                .args(["-selection", "clipboard", "-quiet"])
                .stdin(Stdio::piped())
                .spawn()
                .and_then(|mut c| {
                    c.stdin.as_mut().unwrap().write_all(text.as_bytes())?;
                    c.wait()
                })
                .map(|s| s.success())
                .unwrap_or(false),
        };
        self.copied = ok;
        if ok {
            self.copied_at = Some(Instant::now());
        }
        self.status = if ok {
            "copied — paste with Ctrl+V".into()
        } else {
            "CLIPBOARD FAILED — text is still here".into()
        };
    }

    fn panel_clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0] // transparent backdrop (0.31: trait method)
    }
}

// ------------------------------------------------------------- Capture editor

impl Variant for Editor {
    fn on_bus_gone(_ui: &mut CaptureImpl<Self>) {
        // The editor keeps the draft visible after bus EOF, as before.
    }
}

impl eframe::App for CaptureEditor {
    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        self.panel_clear_color(visuals)
    }
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.draw(ctx)
    }
}

impl CaptureEditor {
    /// the frame body, split from eframe::App so tests can drive it offscreen
    fn draw(&mut self, ctx: &egui::Context) {
        self.drain();

        // ~25% of the primary monitor (user spec 20-30%); mutter places it
        if !self.sized {
            self.sized = true;
            if let Some(m) = ctx.input(|i| i.viewport().monitor_size) {
                let w = (m.x * 0.40).max(540.0);
                let h = (m.y * 0.38).max(330.0);
                ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(
                    egui::vec2(w, h)));
            }
        }

        // keyboard: Esc = close; Enter = copy-all + close. Focus-independent:
        // Enter inside the field copies too (Ctrl+C remains native
        // copy-of-selection, v0.2.18's focus gate is gone).
        // CRITICAL: send_viewport_cmd/input_mut must NEVER be called inside
        // ctx.input() — nested read->write lock = deadlock (the v0.2.15
        // Esc-freeze: window mapped, process alive, event loop frozen).
        let mut want_esc = false;
        let mut want_enter = false;
        ctx.input(|i| {
            want_esc = i.key_pressed(egui::Key::Escape);
            want_enter = i.key_pressed(egui::Key::Enter);
        });
        if want_esc {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }

        let panel_fill = egui::Color32::from_rgba_premultiplied(16, 18, 32, 235);
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(panel_fill)
                    .corner_radius(18.0)
                    .inner_margin(18.0),
            )
            .show(ctx, |ui| {
                // header: state line
                let (dot, hint, col) = if self.done {
                    ("●", "Enter = copy & close · click field to edit",
                     egui::Color32::from_rgb(60, 200, 120))
                } else if !self.connected {
                    ("◌", "connecting to bivox…",
                     egui::Color32::from_rgb(76, 158, 250))
                } else if self.text.is_empty() {
                    ("○", "listening… speak now",
                     egui::Color32::from_rgb(76, 158, 250))
                } else {
                    ("◐", "live", egui::Color32::from_rgb(76, 158, 250))
                };
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new(dot).color(col).size(16.0));
                    ui.label(
                        egui::RichText::new(format!("BiVox capture — {hint}"))
                            .color(egui::Color32::from_rgb(150, 160, 190))
                            .size(13.0),
                    );
                    // status lives in the header (v0.2.23): the button row
                    // must stay one line, or the panel overflows the
                    // viewport and the bottom corners clip
                    if !self.status.is_empty() {
                        let w = ui.available_width();
                        ui.with_layout(
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                ui.allocate_ui_with_layout(
                                    egui::vec2(w, 16.0),
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            egui::RichText::new(&self.status)
                                                .size(12.5)
                                                .color(if self.copied
                                                    || self.status.starts_with("nothing")
                                                    || self.status.starts_with("bus")
                                                {
                                                    egui::Color32::from_rgb(60, 200, 120)
                                                } else {
                                                    egui::Color32::from_rgb(244, 198, 62)
                                                }),
                                        );
                                    },
                                );
                            },
                        );
                    }
                });
                ui.add_space(6.0);

                // the big field: editable (fix a word before pasting)
                let avail = ui.available_size();
                // v0.2.24: the field SURFACE is a fixed bordered container —
                // one frame around the whole control (text + scrollbar),
                // filling all space down to the buttons from the first frame.
                // TextEdit is frameless INSIDE a filling ScrollArea: the old
                // .frame(true) drew the border around the galley, which grew
                // with the text and scrolled with it — top border visible at
                // the start, bottom border visible at the end, never both.
                let field_h = (avail.y - 44.0).max(80.0);
                // v0.2.25: allocate_ui RESERVES the field region — a filling
                // ScrollArea alone swallows every remaining pixel and pushes
                // the button row below the viewport (v0.2.24 regression).
                ui.allocate_ui(egui::vec2(avail.x, field_h), |ui| {
                    egui::Frame::new()
                        .fill(egui::Color32::from_rgb(38, 43, 68))
                        .corner_radius(10.0)
                        .stroke(egui::Stroke::new(
                            1.0_f32, egui::Color32::from_rgb(66, 74, 108)))
                        .inner_margin(10.0)
                        .show(ui, |ui| {
                            egui::ScrollArea::vertical()
                                .auto_shrink([false, false]) // fill, never grow
                                .stick_to_bottom(true)       // follow the stream
                                .show(ui, |ui| {
                                    ui.add(
                                        egui::TextEdit::multiline(&mut self.text)
                                            .font(egui::FontId::proportional(21.0))
                                            // explicit: TextEdit's default
                                            // desired_width is 180px — without
                                            // this the galley wrapped at half
                                            // the container (v0.2.24 bug)
                                            .desired_width(ui.available_width())
                                            .frame(false),
                                    );
                                });
                        });
                });

                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    let copy = ui.add(
                        egui::Button::new(
                            egui::RichText::new("Copy to clipboard").size(15.0))
                            .min_size(egui::vec2(180.0, 34.0)),
                    );
                    if copy.clicked() {
                        self.copy_to_clipboard();
                    }
                    if ui.add(
                        egui::Button::new(egui::RichText::new("Close").size(15.0))
                            .min_size(egui::vec2(90.0, 34.0)),
                    ).clicked() {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                });
            });

        // D-029 feedback: while the bus reader has not attached, paint a
        // pulsing blue dot in the window's top-right corner
        if !self.connected {
            let pulse = 0.5 + 0.5
                * (self.t0.elapsed().as_secs_f32() * 3.0).sin();
            let r = 7.0 + 3.0 * pulse;
            let painter = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground, egui::Id::new("badge")));
            let corner = ctx.screen_rect().right_top()
                - egui::vec2(22.0, 20.0);
            painter.circle_filled(corner, r + 3.0,
                egui::Color32::from_rgba_premultiplied(76, 158, 250, 70));
            painter.circle_filled(corner, r,
                egui::Color32::from_rgb(76, 158, 250));
        }

        // Enter: copy the whole buffer + close. No focus check anymore.
        if want_enter && self.copied_at.is_none() {
            self.copy_to_clipboard();
        }

        // copy toast: ~1 s of confirmation, then the window closes itself
        // and GNOME restores focus to the previous window (ready Ctrl+V)
        if let Some(at) = self.copied_at {
            egui::Area::new(egui::Id::new("toast"))
                .anchor(egui::Align2::CENTER_CENTER, [0.0, -20.0])
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    egui::Frame::new()
                        .fill(egui::Color32::from_rgba_premultiplied(
                            24, 66, 46, 246))
                        .corner_radius(10.0)
                        .inner_margin(egui::Margin::symmetric(16, 11))
                        .show(ui, |ui| {
                            ui.label(
                                egui::RichText::new("✓ Copied to clipboard")
                                    .size(16.0)
                                    .color(egui::Color32::from_rgb(
                                        205, 255, 222)),
                            );
                        });
                });
            if at.elapsed() >= Duration::from_millis(1000) {
                if self.persistent {
                    self.copied_at = None;
                    self.copied = false;
                    self.status = "copied — draft stays open".into();
                } else {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    return;
                }
            } else {
                ctx.request_repaint_after(Duration::from_millis(80));
            }
        }

        // repaint while live; idle cheap once final
        if self.done {
            ctx.request_repaint_after(Duration::from_millis(400));
        } else {
            ctx.request_repaint_after(Duration::from_millis(120));
        }
    }
}

// ------------------------------------------------------------- Capture viewer

impl Variant for Viewer {
    fn on_bus_gone(ui: &mut CaptureImpl<Self>) {
        // Bus EOF (worker restart) with no final: the session is over, no
        // copy. Viewer's draw closes on `done` with `connected == false`.
        ui.done = true;
    }
}

impl eframe::App for CaptureViewer {
    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        self.panel_clear_color(visuals)
    }
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.draw(ctx)
    }
}

impl CaptureViewer {
    /// The only reason to touch the clipboard: recognition stopped, bus still
    /// alive, and there is something to copy. No keys, no focus checks.
    fn wants_copy(&self) -> bool {
        self.done
            && self.copied_at.is_none()
            && self.connected
            && !self.text.trim().is_empty()
    }

    /// the frame body, split from eframe::App so tests can drive it offscreen
    fn draw(&mut self, ctx: &egui::Context) {
        self.drain();

        if !self.sized {
            self.sized = true;
            if let Some(m) = ctx.input(|i| i.viewport().monitor_size) {
                let w = (m.x * 0.40).max(540.0);
                let h = (m.y * 0.38).max(330.0);
                ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(
                    egui::vec2(w, h)));
            }
        }

        // one control, read-only, filling the whole panel — no header, no
        // status, no badge, no buttons, no toast, no keyboard handling.
        let panel_fill = egui::Color32::from_rgba_premultiplied(16, 18, 32, 235);
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(panel_fill)
                    .corner_radius(18.0)
                    .inner_margin(18.0),
            )
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .stick_to_bottom(true) // follow the stream
                    .show(ui, |ui| {
                        ui.add(
                            egui::TextEdit::multiline(&mut self.text)
                                .font(egui::FontId::proportional(21.0))
                                .desired_width(ui.available_width())
                                .frame(false)
                                .interactive(false), // read-only: no edit/select
                        );
                    });
            });

        // Recognition stopped: copy (if any) and close immediately. No
        // Enter press needed; focus is irrelevant (the field can't take it).
        // If the bus died mid-session, `done` was set by the Variant hook and
        // `connected` is false → close without copying.
        if self.done {
            if self.wants_copy() {
                self.copy_to_clipboard();
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }

        ctx.request_repaint_after(Duration::from_millis(120));
    }
}

// ------------------------------------------------------------------ selftest

fn selftest() -> i32 {
    // connect to the bus, stream until asr.final (or 15s), report what the
    // capture view WOULD show. Verifies the reader/parse path headlessly.
    let (tx, rx) = channel::<CaptureEv>();
    bivox::spawn_capture_bus(tx);
    let mut last = String::new();
    let mut finals = 0;
    let t0 = Instant::now();
    loop {
        match rx.recv_timeout(Duration::from_millis(300)) {
            Ok(CaptureEv::Up) => {}
            Ok(CaptureEv::Partial(t)) => last = t,
            Ok(CaptureEv::Final(t)) => {
                if !t.is_empty() { last = t; }
                finals += 1;
                break;
            }
            Ok(CaptureEv::BusGone) => break,
            Err(_) if t0.elapsed().as_secs() > 15 => break,
            Err(_) => {}
        }
    }
    println!("SELFTEST partials→final={} text={:?}", finals, last);
    if finals >= 1 && !last.is_empty() { 0 } else { 1 }
}

fn main() -> eframe::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--selftest") {
        std::process::exit(selftest());
    }
    let persistent = args.iter().any(|a| a == "--persistent");
    let variant = args.iter()
        .position(|a| a == "--variant")
        .and_then(|i| args.get(i + 1))
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(1); // 1 = Capture editor (default), 2 = Viewer

    let (tx, rx) = channel::<CaptureEv>();
    bivox::spawn_capture_bus(tx);

    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_app_id("bivox-capture")
            .with_title("BiVox — capture")
            .with_transparent(true)
            .with_decorations(false)
            .with_always_on_top()
            .with_resizable(true)
            .with_inner_size([720.0, 420.0]), // resized to ~40/38% of
                                             // monitor on the first frame
        ..Default::default()
    };
    eframe::run_native(
        "BiVox — capture",
        opts,
        Box::new(move |cc| {
            // Cyrillic-capable font (egui default lacks full Cyrillic)
            let mut fonts = egui::FontDefinitions::default();
            for path in [
                "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
                "/usr/share/fonts/truetype/ubuntu/Ubuntu-R.ttf",
                "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
            ] {
                if let Ok(bytes) = std::fs::read(path) {
                    fonts.font_data.insert(
                        "ui".into(),
                        std::sync::Arc::new(egui::FontData::from_owned(bytes)),
                    );
                    fonts
                        .families
                        .entry(egui::FontFamily::Proportional)
                        .or_default()
                        .insert(0, "ui".into());
                    break;
                }
            }
            cc.egui_ctx.set_fonts(fonts);
            let app: Box<dyn eframe::App> = if variant == 2 {
                Box::new(CaptureViewer::new(rx, false))
            } else {
                Box::new(CaptureEditor::new(rx, persistent))
            };
            Ok(app)
        }),
    )
}

#[cfg(test)]
mod geom_tests {
    use super::*;

    /// Offscreen layout drive: does the panel fit the viewport at ANY text
    /// length (v0.2.23 bug: long text pushed the button row + bottom corners
    /// past the window edge), and does stick_to_bottom keep the live tail
    /// visible? ctx.run needs no compositor.
    fn drive(len: usize) -> (f32, bool, bool) {
        let (_tx, rx) = channel::<CaptureEv>();
        let mut c = CaptureEditor::new(rx, false);
        c.connected = true;
        c.sized = true; // skip the viewport-resize command in headless runs
        let text: String =
            "У Лукоморья дуб зелёный, златая цепь на дубе том. ".repeat(len / 52 + 1);
        c.text = text.clone();
        let ctx = egui::Context::default();
        ctx.set_pixels_per_point(1.0);
        let mut out = None;
        for _ in 0..3 {
            // several passes: scrollbars settle on the second
            out = Some(ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO, egui::vec2(720.0, 420.0))),
                    ..Default::default()
                },
                |ctx| c.draw(ctx),
            ));
        }
        let out = out.unwrap();
        // v0.2.25: measure the SHAPE bounding box — clip_rect is the scroll
        // viewport and always fits, hiding the very overflow v0.2.24 shipped.
        // The window-filling panel background is excluded: its rect may
        // overdraw the viewport edge by a couple of pixels (clipped by the
        // OS anyway); the regression signal is CONTENT (buttons, field).
        let max_y = out.shapes.iter()
            .filter(|cs| cs.shape.visual_bounding_rect().width() < 700.0)
            .map(|cs| cs.shape.visual_bounding_rect().max.y)
            .fold(0.0f32, f32::max);
        let fits = max_y <= 420.5;
        // every painted glyph, via Text shapes' galleys (what the user sees)
        let mut visible = String::new();
        let mut max_text_w = 0.0f32;
        for cs in &out.shapes {
            if let egui::epaint::Shape::Text(t) = &cs.shape {
                visible.push_str(&t.galley.text());
                max_text_w = max_text_w.max(t.galley.rect.width());
            }
        }
        let tail_word = text.split_whitespace().last()
            .unwrap_or("").trim_end_matches('.');
        let tail_ok = tail_word.is_empty() || visible.contains(tail_word);
        // width fill: the field must lay out near the container width, not
        // TextEdit's 180px default (v0.2.24 wrapped at ~40% of the window)
        let fills = len == 0 || max_text_w > 500.0;
        (max_y, fits && tail_ok && fills, tail_ok)
    }

    #[test]
    fn geom_dump() {
        if std::env::var("BIVOX_GEOM_DUMP").is_err() { return; }
        for len in [60usize, 6000] {
            let (_tx, rx) = channel::<CaptureEv>();
            let mut c = CaptureEditor::new(rx, false);
            c.connected = true; c.sized = true;
            c.text = "У Лукоморья дуб зелёный, златая цепь на дубе том. ".repeat(len / 52 + 1);
            let ctx = egui::Context::default();
            ctx.set_pixels_per_point(1.0);
            let mut out = None;
            for _ in 0..3 {
                out = Some(ctx.run(egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO,
                        egui::vec2(720.0, 420.0))),
                    ..Default::default() }, |ctx| c.draw(ctx)));
            }
            println!("--- len={len} ---");
            for cs in &out.unwrap().shapes {
                let r = cs.shape.visual_bounding_rect();
                let kind = match &cs.shape {
                    egui::epaint::Shape::Text(_) => "text",
                    egui::epaint::Shape::Rect(_) => "rect",
                    _ => "other",
                };
                if r.width() > 40.0 && r.height() > 8.0 {
                    println!("{kind:5} x=[{:.0}..{:.0}] y=[{:.0}..{:.0}]",
                        r.min.x, r.max.x, r.min.y, r.max.y);
                }
            }
        }
    }

    #[test]
    fn panel_fits_viewport_at_any_length() {
        for len in [0usize, 100, 1200, 6000] {
            let (max_y, fits, tail) = drive(len);
            assert!(fits, "len={len}: content max_y={max_y} exceeds viewport 420");
            assert!(tail || len == 0, "len={len}: live tail not visible (no stick_to_bottom?)");
        }
    }

    /// v0.2.24 regression: the field border must be a FIXED container rect —
    /// same size for a short and a overflowing text (the old frame(true) drew
    /// it around the galley, so it grew and scrolled with the content).
    fn field_border_rect(len: usize) -> Option<egui::Rect> {
        let (_tx, rx) = channel::<CaptureEv>();
        let mut c = CaptureEditor::new(rx, false);
        c.connected = true;
        c.sized = true;
        let text = "У Лукоморья дуб зелёный, златая цепь на дубе том. ".repeat(len / 52 + 1);
        c.text = text;
        let ctx = egui::Context::default();
        ctx.set_pixels_per_point(1.0);
        let mut out = None;
        for _ in 0..3 {
            out = Some(ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO, egui::vec2(720.0, 420.0))),
                    ..Default::default()
                },
                |ctx| c.draw(ctx),
            ));
        }
        // the field surface: stroked rounded rect taller than wide-of-button
        // row — the big bordered container between header and buttons
        out.unwrap().shapes.iter().filter_map(|cs| match &cs.shape {
            egui::epaint::Shape::Rect(r)
                if r.stroke.width > 0.5 && r.rect.height() > 100.0 =>
            {
                Some(r.rect)
            }
            _ => None,
        }).max_by_key(|r| (r.height() * 100.0) as i64)
    }

    #[test]
    fn field_border_is_a_fixed_container() {
        let short = field_border_rect(60).expect("no bordered field at len=60");
        let long = field_border_rect(6000).expect("no bordered field at len=6000");
        // identical placement at both lengths (fills the region, never grows)
        let same = (short.min - long.min).length() < 0.5
            && (short.max - long.max).length() < 0.5;
        assert!(same, "field border moved: short={short:?} long={long:?}");
        // and it fills most of the field region (not the galley's height)
        assert!(short.height() > 200.0, "border too short: {:?}", short);
    }

    /// The Viewer's only painted text is the recognized buffer — no header,
    /// button labels, status or toast.
    #[test]
    fn viewer_draw_is_text_only() {
        let (_tx, rx) = channel::<CaptureEv>();
        let mut c = CaptureViewer::new(rx, false);
        c.sized = true;
        c.text = "Привет мир".into();
        let ctx = egui::Context::default();
        ctx.set_pixels_per_point(1.0);
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO, egui::vec2(720.0, 420.0))),
                ..Default::default()
            },
            |ctx| c.draw(ctx),
        );
        let mut visible = String::new();
        for cs in &out.shapes {
            if let egui::epaint::Shape::Text(t) = &cs.shape {
                visible.push_str(&t.galley.text());
            }
        }
        assert!(visible.contains("Привет мир"), "viewer text missing");
        assert!(!visible.contains("Copy to clipboard"), "viewer has a button label");
        assert!(!visible.contains("BiVox capture"), "viewer has a header label");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_across_sessions() {
        let (tx, rx) = channel::<CaptureEv>();
        let mut c = CaptureEditor::new(rx, false);
        // session 1
        c.text = "привет мир".into(); // as a final would leave it
        c.done = true;
        // session 2 partial: must APPEND after a space, keep session 1
        let _ = tx.send(CaptureEv::Partial("как дела".into()));
        c.drain();
        assert_eq!(c.text, "привет мир как дела");
        // session 2 grows: only the live region updates
        let _ = tx.send(CaptureEv::Partial("как дела хорошо".into()));
        c.drain();
        assert_eq!(c.text, "привет мир как дела хорошо");
        // session 2 final
        let _ = tx.send(CaptureEv::Final("как дела отлично".into()));
        c.drain();
        assert_eq!(c.text, "привет мир как дела отлично");
        assert!(c.done);
    }

    #[test]
    fn boundary_guard_no_panic() {
        let (tx, rx) = channel::<CaptureEv>();
        let mut c = CaptureEditor::new(rx, false);
        // simulate a user typing mid-session so session_start lands on a
        // byte offset inside a multibyte char (the crash the guard prevents)
        c.text = "кот".into(); // 6 bytes
        c.session_start = 1; // mid-о — NOT a char boundary
        let _ = tx.send(CaptureEv::Partial("пёс".into()));
        c.drain(); // must not panic
        // clamped back to a boundary (0), live region replaced
        assert_eq!(c.text, "пёс");
    }

    #[test]
    fn no_trailing_space_double() {
        let (tx, rx) = channel::<CaptureEv>();
        let mut c = CaptureEditor::new(rx, false);
        c.text = "фраза ".into(); // already ends with space
        c.done = true;
        let _ = tx.send(CaptureEv::Partial("продолжение".into()));
        c.drain();
        assert_eq!(c.text, "фраза продолжение"); // single space
    }

    #[test]
    fn viewer_final_copies_if_any() {
        let (tx, rx) = channel::<CaptureEv>();
        let mut c = CaptureViewer::new(rx, false);
        c.connected = true;
        c.text = "привет".into();
        let _ = tx.send(CaptureEv::Final("привет".into()));
        c.drain();
        assert!(c.done);
        assert!(c.wants_copy(), "final with text must copy without a key press");
    }

    #[test]
    fn viewer_empty_final_closes_without_copy() {
        let (tx, rx) = channel::<CaptureEv>();
        let mut c = CaptureViewer::new(rx, false);
        c.connected = true;
        c.text = "фраза".into();
        let _ = tx.send(CaptureEv::Final(String::new())); // cancelled/misfire
        c.drain();
        assert!(c.done);
        assert!(c.wants_copy(), "earlier text is still copied on stop");
        let (tx2, rx2) = channel::<CaptureEv>();
        let mut c2 = CaptureViewer::new(rx2, false);
        c2.connected = true;
        let _ = tx2.send(CaptureEv::Final(String::new()));
        c2.drain();
        assert!(!c2.wants_copy(), "empty buffer must not copy");
    }

    #[test]
    fn viewer_bus_gone_closes_without_copy() {
        let (tx, rx) = channel::<CaptureEv>();
        let mut v = CaptureViewer::new(rx, false);
        v.connected = true;
        let _ = tx.send(CaptureEv::Partial("получилось".into()));
        v.drain();
        assert!(!v.done, "still live before bus dies");
        let _ = tx.send(CaptureEv::BusGone);
        v.drain();
        assert!(!v.connected);
        assert!(v.done, "Viewer hook marks the session over -> close");
        assert!(!v.wants_copy(), "bus death must NOT copy the partial text");
    }

    #[test]
    fn editor_bus_gone_keeps_its_draft_open() {
        let (tx, rx) = channel::<CaptureEv>();
        let mut e = CaptureEditor::new(rx, false);
        e.connected = true;
        e.text = "черновик".into();
        let _ = tx.send(CaptureEv::BusGone);
        e.drain();
        assert!(!e.connected);
        assert!(!e.done, "Editor keeps streaming state untouched on bus EOF");
        assert!(e.copied_at.is_none());
    }
}
