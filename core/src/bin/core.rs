//! bivox-core (M2.5): headless daemon — SNI tray with color states + session
//! FSM (D-009/D-011) + worker supervisor + bus/ctl. NO OSD window: egui HUD is
//! stashed in docs/OSD_DESIGN_NOTES.md (Wayland forbids topmost/positioned
//! client windows on GNOME; the real bubble comes via shell extension in M5).

use std::path::PathBuf;
use std::process::{Command, ExitCode};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

use bivox::{runtime_dir, spawn_bus, spawn_ctrl, BusHandle, CtrlReq, InMsg, Supervisor, WMsg};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Auto,
    Hold,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum St {
    WorkerDown,
    Idle,
    Listening,
    Speaking,
    Ended,
}

impl St {
    fn label(self) -> &'static str {
        match self {
            St::WorkerDown => "worker down",
            St::Idle => "idle",
            St::Listening => "listening",
            St::Speaking => "transcribing",
            St::Ended => "committed",
        }
    }
    fn active(self) -> bool {
        matches!(self, St::Listening | St::Speaking)
    }
}

fn mode_of(m: &Option<String>) -> Mode {
    if m.as_deref() == Some("hold") {
        Mode::Hold
    } else {
        Mode::Auto
    }
}

struct Args {
    spawn: bool,
    config_path: String,
    python: String,
    repo: String,
    worker_extra: Vec<String>,
    release_delay_ms: u64,
    config: Config,
}

/// Minimal flat TOML reader: key = "value" lines under [sections], # comments.
#[derive(Debug, Clone)]
struct Config {
    kv: std::collections::HashMap<String, String>,
}

impl Config {
    fn load(path: &str) -> Config {
        let mut kv = std::collections::HashMap::new();
        if let Ok(text) = std::fs::read_to_string(path) {
            let mut section = String::new();
            for raw in text.lines() {
                let l = raw.trim();
                if l.is_empty() || l.starts_with('#') {
                    continue;
                }
                if l.starts_with('[') && l.ends_with(']') {
                    section = l[1..l.len() - 1].trim().to_string();
                    continue;
                }
                if let Some((k, v)) = l.split_once('=') {
                    let v = v.split('#').next().unwrap_or("").trim();
                    let v = v.trim_matches('"').to_string();
                    let key = if section.is_empty() {
                        k.trim().to_string()
                    } else {
                        format!("{section}.{}", k.trim())
                    };
                    kv.insert(key, v);
                }
            }
        }
        Config { kv }
    }
    fn get(&self, key: &str) -> Option<&String> {
        self.kv.get(key)
    }
    fn str_or(&self, key: &str, def: &str) -> String {
        self.get(key).cloned().unwrap_or_else(|| def.to_string())
    }
    fn u64_or(&self, key: &str, def: u64) -> u64 {
        self.get(key).and_then(|v| v.parse().ok()).unwrap_or(def)
    }
}

/// /usr-layout detection: NO dev paths may exist in production binaries.
/// The repo root is derived from the EXECUTABLE location (or explicit env in
/// dev launchers), never from a hardcoded absolute path.
fn exe_dir() -> std::path::PathBuf {
    std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("/usr/bin"))
}

fn installed_layout() -> bool {
    // packaged unit lives under /usr; dev builds run from <repo>/core/target/*
    exe_dir().starts_with("/usr") || std::path::Path::new("/usr/share/bivox/config.toml").exists()
}

fn detect_repo() -> String {
    if let Ok(v) = std::env::var("BIVOX_REPO") {
        return v;
    }
    // D-032: a dev build is identified by ITS OWN location, never by what
    // else happens to be installed: the checkout walk runs BEFORE the
    // installed-layout heuristic. Ryzen (dev checkout + deb side by side)
    // crash-looped because the /usr config-existence check hijacked the repo
    // to /usr/share/bivox — the derived worker path did not exist there.
    // dev: walk up from the exe to the checkout root (dir holding
    // tools/no_dev_paths_test.py) — depth-independent, unlike nth(N)
    if let Ok(exe) = std::env::current_exe() {
        if !exe.starts_with("/usr") {
            for anc in exe.ancestors().take(6) {
                if anc.join("tools/no_dev_paths_test.py").exists() {
                    return anc.to_string_lossy().to_string();
                }
            }
        }
    }
    if installed_layout() {
        return "/usr/share/bivox".into();
    }
    std::env::current_dir().map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| ".".into())
}

fn parse_args() -> Args {
    let mut a = Args {
        spawn: true,
        // resolved after config load below: env BIVOX_PYTHON > --python >
        // config worker.python > /usr/bin/python3 (dev conda path lives in the
        // dev config.toml, NEVER baked into the binary)
        python: String::new(),
        repo: detect_repo(),
        worker_extra: vec![],
        release_delay_ms: 0,
        config_path: "/nonexistent".into(),
        config: Config::load("/nonexistent"),
    };
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < argv.len() {
        let take = |i: &mut usize| -> Option<String> {
            *i += 1;
            argv.get(*i).cloned()
        };
        match argv[i].as_str() {
            "--no-spawn" => a.spawn = false,
            "--python" => {
                if let Some(v) = take(&mut i) {
                    a.python = v
                }
            }
            "--repo" => {
                if let Some(v) = take(&mut i) {
                    a.repo = v
                }
            }
            "--config" => {
                if let Some(v) = take(&mut i) {
                    a.config_path = v.clone();
                    a.config = Config::load(&v)
                }
            }
            "--release-delay-ms" => {
                if let Some(v) = take(&mut i) {
                    a.release_delay_ms = v.parse().unwrap_or(0)
                }
            }
            "--worker-extra" => {
                a.worker_extra = argv[i + 1..].to_vec();
                break;
            }
            other => eprintln!("[core] ignoring arg {other}"),
        }
        i += 1;
    }
    // python resolution: env > CLI > config > system
    if a.python.is_empty() {
        if let Ok(v) = std::env::var("BIVOX_PYTHON") {
            a.python = v;
        }
    }
    if a.python.is_empty() {
        a.python = a.config.str_or("worker.python", "/usr/bin/python3");
    }
    if a.release_delay_ms == 0 {
        a.release_delay_ms = std::env::var("BIVOX_RELEASE_DELAY_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| a.config.u64_or("core.release_delay_ms", 1500));
    }
    // worker flags from config (CLI --worker-extra wins via later push)
    let mut extra: Vec<String> = vec![];
    if let Some(d) = a.config.get("worker.device") {
        if d == "cpu" {
            extra.push("--cpu".into());
        } else if d != "cuda:0" {
            extra.extend(["--device".into(), d.clone()]);
        }
    }
    if let Some(v) = a.config.get("worker.ctx_ms") {
        extra.extend(["--ctx".into(), v.clone()]);
    }
    if let Some(v) = a.config.get("worker.vad_thresh") {
        extra.extend(["--vad-thresh".into(), v.clone()]);
    }
    if let Some(v) = a.config.get("worker.vad_thresh_lo") {
        extra.extend(["--vad-thresh-lo".into(), v.clone()]);
    }
    if let Some(v) = a.config.get("worker.vad_win_s") {
        extra.extend(["--vad-win-s".into(), v.clone()]);
    }
    if let Some(v) = a.config.get("worker.input") {
        if !v.is_empty() {
            extra.extend(["--input".into(), v.clone()]);
        }
    }
    extra.extend(std::mem::take(&mut a.worker_extra));
    a.worker_extra = extra;
    a
}

fn endpoint_label(ep: u64) -> String {
    match ep {
        400 => "400 ms (fast)".into(),
        600 => "600 ms (default)".into(),
        800 => "800 ms (relaxed)".into(),
        1200 => "1200 ms (long pause)".into(),
        2000 => "2000 ms (dictation pad)".into(),
        other => format!("{other} ms"),
    }
}

// ---------------------------------------------------------------- tray icon

/// 32x32 mic glyph on a colored disc.
fn make_icon(color: (u8, u8, u8)) -> Icon {
    const S: usize = 32;
    let (br, bg, bb) = color;
    let mut rgba = vec![0u8; S * S * 4];
    for y in 0..S {
        for x in 0..S {
            let dx = x as f32 - 15.5;
            let dy = y as f32 - 15.5;
            let i = (y * S + x) * 4;
            if dx * dx + dy * dy <= 15.0f32.powi(2) {
                let mic = (x >= 13 && x <= 18 && y >= 7 && y <= 16)
                    || (x >= 10 && x <= 21 && y >= 14 && y <= 17)
                    || (x >= 14 && x <= 17 && y >= 18 && y <= 21)
                    || (x >= 12 && x <= 19 && y == 22);
                if mic {
                    rgba[i..i + 4].copy_from_slice(&[250, 250, 251, 255]);
                } else {
                    rgba[i..i + 4].copy_from_slice(&[br, bg, bb, 245]);
                }
            }
        }
    }
    Icon::from_rgba(rgba, S as u32, S as u32).expect("icon")
}

/// D-011 color FSM:
/// gray idle · blue armed · red transcribing · yellow release-OK (auto mode,
/// after `release_delay_ms` of speech — key may be released, like Telegram
/// voice-lock) · green committed · dark-red worker down.
/// D-019 palette: blue = standby (model loaded), green = listening/speaking,
/// yellow = release-OK (auto mode), red = error (worker down OR models missing),
/// committed = brief blue.
fn icon_color(st: St, release_ok: bool, ready: bool) -> (u8, u8, u8) {
    match st {
        St::WorkerDown => (195, 55, 55),
        St::Idle if !ready => (195, 55, 55),
        St::Idle | St::Ended => (76, 158, 250),
        St::Listening | St::Speaking if release_ok => (244, 198, 62),
        St::Listening | St::Speaking => (60, 200, 120),
    }
}

#[derive(Clone)]
struct ModelInfo {
    slug: String,
    name: String,
    dir: String,
}

fn manifest_dir() -> PathBuf {
    std::env::var("BIVOX_MANIFEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/usr/share/bivox/models.d"))
}

/// installed model packs: manifests dropped by bivox-models-* debs (no dpkg
/// queries — the manifest IS the contract); dev fallback = <repo>/models
fn scan_models(args: &Args) -> Vec<ModelInfo> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(manifest_dir()) {
        let mut files: Vec<_> = rd.flatten().map(|e| e.path()).collect();
        files.sort();
        for f in files {
            if f.extension().map(|x| x == "toml").unwrap_or(false) {
                if let Ok(text) = std::fs::read_to_string(&f) {
                    let mut mi = ModelInfo {
                        slug: String::new(),
                        name: String::new(),
                        dir: String::new(),
                    };
                    for line in text.lines() {
                        if let Some((k, v)) = line.split_once('=') {
                            let k = k.trim();
                            let v = v.trim().trim_matches('"').to_string();
                            match k {
                                "slug" => mi.slug = v,
                                "name" => mi.name = v,
                                "dir" => mi.dir = v,
                                _ => {}
                            }
                        }
                    }
                    if !mi.slug.is_empty() && !mi.dir.is_empty() {
                        if mi.name.is_empty() {
                            mi.name = mi.slug.clone();
                        }
                        out.push(mi);
                    }
                }
            }
        }
    }
    // keep only packs whose ONNX graphs are ACTUALLY unpacked: a half-installed
    // bivox-models deb leaves the manifest but not the dir — that must read as
    // "models missing" (red tray + apt hint), never fall through to a dev path
    out.retain(|m| std::path::Path::new(&m.dir).join("onnx/streaming").exists());
    if out.is_empty() && !std::path::Path::new("/usr/share/bivox/models.d").exists() {
        // dev-mode convenience ONLY on a machine with NO installed manifests
        // at all (repo checkout); NEVER when manifests exist but are
        // unreadable/unpacked — that must surface as an actionable error
        let dev = format!("{}/models", args.repo);
        if std::path::Path::new(&dev).join("onnx/streaming").exists() {
            out.push(ModelInfo {
                slug: "dev".into(),
                name: "GigaAM-v4 RU/EN (dev repo)".into(),
                dir: dev,
            });
        }
    }
    out
}

/// Human-readable reason WHY no pack resolved (v0.2.13): the nuc incident —
//  manifests present but mode-600 → core user cannot read them → the old code
//  treated that as "no models" and printed a WRONG apt hint.
fn models_absence_reason(_args: &Args) -> String {
    let dir = manifest_dir();
    match std::fs::read_dir(&dir) {
        Ok(rd) => {
            let tomls: Vec<_> = rd.flatten().map(|e| e.path())
                .filter(|p| p.extension().map(|x| x == "toml").unwrap_or(false))
                .collect();
            if tomls.is_empty() {
                format!("no model packs installed — sudo apt install bivox-models-ru-en ({} is empty)", dir.display())
            } else {
                let mut unreadable = 0;
                for f in &tomls {
                    if std::fs::read_to_string(f).is_err() {
                        unreadable += 1;
                    }
                }
                if unreadable > 0 {
                    format!("{} manifest(s) in {} UNREADABLE by this user (mode?) — repair: sudo chmod 644 {}/*.toml",
                            unreadable, dir.display(), dir.display())
                } else {
                    // readable but dirs missing
                    format!("manifests present but model dirs not unpacked — repair: {}",
                            "sudo apt install --reinstall ./bivox-models-ru-en_*_all.deb")
                }
            }
        }
        Err(_) => format!("no model packs installed — sudo apt install bivox-models-ru-en ({})", dir.display()),
    }
}

fn state_dir() -> PathBuf {
    let base = std::env::var("XDG_STATE_HOME").unwrap_or_else(|_| {
        format!("{}/.local/state", std::env::var("HOME").unwrap_or_else(|_| "/tmp".into()))
    });
    PathBuf::from(base).join("bivox")
}

/// 🎯 Injection target — which capture window the next session opens.
/// Saved next to the other UI choices (`active_model`, `endpoint_ms`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Target {
    Editor, // --variant 1 (default): full capture editor
    Paste,  // --variant 2: read-only viewer, copy + close on stop
}

impl Target {
    fn label(self) -> &'static str {
        match self {
            Target::Editor => "Capture editor",
            Target::Paste => "Capture window (with paste)",
        }
    }

    fn state_name(self) -> &'static str {
        match self {
            Target::Editor => "editor",
            Target::Paste => "paste",
        }
    }

    fn from_state() -> Self {
        match std::fs::read_to_string(state_dir().join("injection_target")) {
            Ok(v) if v.trim() == "paste" => Target::Paste,
            _ => Target::Editor,
        }
    }
}

fn active_endpoint_ms(args: &Args) -> u64 {
    if let Ok(v) = std::fs::read_to_string(state_dir().join("endpoint_ms")) {
        if let Ok(num) = v.trim().parse::<u64>() {
            if [400, 600, 800, 1200, 2000].contains(&num) {
                return num;
            }
        }
    }
    // config lives under [core] in both dev and packaged config.toml
    args.config.u64_or("core.endpoint_ms",
        args.config.u64_or("worker.endpoint_ms", 600))
}

fn active_slug(args: &Args, packs: &[ModelInfo]) -> String {
    if let Ok(v) = std::fs::read_to_string(state_dir().join("active_model")) {
        let v = v.trim().to_string();
        if packs.iter().any(|m| m.slug == v) {
            return v;
        }
    }
    if let Some(md) = args.config.get("worker.models_dir") {
        if !md.is_empty() {
            return "config".into();
        }
    }
    packs.first().map(|m| m.slug.clone()).unwrap_or_default()
}

fn models_path(args: &Args) -> std::path::PathBuf {
    if let Some(md) = args.config.get("worker.models_dir") {
        if !md.is_empty() {
            return PathBuf::from(md);
        }
    }
    let packs = scan_models(args);
    if packs.is_empty() {
        return PathBuf::new(); // no valid packs — models_ready() false, red tray
    }
    let act = active_slug(args, &packs);
    match packs.iter().find(|m| m.slug == act) {
        Some(m) => PathBuf::from(&m.dir),
        None => PathBuf::from(&packs[0].dir),
    }
}

/// last Error-ish line from worker.out (after the newest spawn separator)
fn tail_worker_error(runs: &std::path::Path) -> Option<String> {
    let all = std::fs::read_to_string(runs.join("worker.out")).ok()?;
    let last = match all.rfind("\n=== ") {
        Some(i) => &all[i + 1..],
        None => all.as_str(),
    };
    last.lines().rev().find(|l| l.to_lowercase().contains("error")
        || l.to_lowercase().contains("panic")).map(|l| l.trim().chars().take(120).collect())
}

fn models_ready(args: &Args) -> bool {
    models_path(args).join("onnx/streaming").exists()
}

/// Worker args — ALWAYS explicit --models. v0.2.3 bug: the initial boot spawn
/// passed no --models while the restart path did, so the first worker looked
/// at the hardcoded dev path, died, and only recovered on respawn.
fn worker_extra_args(args: &Args) -> Vec<String> {
    let mut extra = args.worker_extra.clone();
    // UI/state endpoint_ms is the source of truth (survives restart); a CLI
    // --worker-extra --endpoint-ms still wins (explicit beats the default)
    if !extra.iter().any(|x| x == "--endpoint-ms") {
        extra.extend(["--endpoint-ms".into(), active_endpoint_ms(args).to_string()]);
    }
    let mp = models_path(args);
    if !mp.as_os_str().is_empty() {
        extra.push("--models".into());
        extra.push(mp.to_string_lossy().to_string());
    }
    extra
}

/// Parse `pactl list short sources` into (name, is_default).
///
/// PipeWire creates a `.monitor` source for EVERY sink (i.e. for outputs) —
/// they are recordable but are not microphones, and may be permanently silent
/// (`auto_null.monitor`). Drop them BEFORE the 10-item cap so they cannot hide
/// a real mic. Dedup + sort give a stable vector for change detection.
/// A default that itself names a monitor marks no real source as default.
fn parse_sources(out: &str, def: &str) -> Vec<(String, bool)> {
    let def_ok = !def.is_empty() && !def.ends_with(".monitor");
    let mut seen = std::collections::HashSet::new();
    let mut v: Vec<(String, bool)> = out.lines().filter_map(|l| {
        let mut it = l.split('\t');
        let _idx = it.next()?;
        let name = it.next()?;
        if name.is_empty() || name.ends_with(".monitor") {
            return None;
        }
        if !seen.insert(name.to_string()) {
            return None;
        }
        Some((name.to_string(), def_ok && name == def))
    }).take(10).collect();
    v.sort();
    v
}

/// pactl source list: real capture sources only, (name, is_default), capped at 10
fn list_sources() -> Vec<(String, bool)> {
    let def = Command::new("pactl").args(["get-default-source"])
        .output().ok().and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string()).unwrap_or_default();
    let out = match Command::new("pactl").args(["list", "short", "sources"]).output() {
        Ok(o) => String::from_utf8_lossy(&o.stdout).to_string(),
        Err(_) => return Vec::new(),
    };
    parse_sources(&out, &def)
}

fn set_default_source(name: &str) {
    let _ = Command::new("pactl").args(["set-default-source", name]).status();
}

/// Menu items for a source list; ✓ = default. Kept as a helper so boot and
/// runtime refresh build items identically.
fn input_menu_items(srcs: &[(String, bool)]) -> Vec<(MenuItem, String)> {
    srcs.iter().map(|(name, is_def)| {
        let it = MenuItem::new(
            format!("{}{}", if *is_def { "✓ " } else { "  " }, name), true, None);
        (it, name.clone())
    }).collect()
}

fn append_input_items(sub: &Submenu, items: &[(MenuItem, String)]) {
    if items.is_empty() {
        sub.append(&MenuItem::new("(no sources — pactl unavailable)", false, None)).unwrap();
    } else {
        for (it, _) in items {
            sub.append(it).unwrap();
        }
    }
}

// ------------------------------------------------------------------ daemon

struct Daemon {
    st: St,
    mode: Mode,
    text: String,
    committed: Option<(String, String)>,
    prob: f32,
    speech_at: Option<Instant>,
    release_ok: bool,
    claimed: bool,        // D-031: a plugin backend owns the current session
    claimed_at: Option<Instant>,
    ended_at: Option<Instant>,
    restart_pending: Option<Instant>,
    // v0.2.9: budget exhaustion is NOT terminal. Degrade to a slow retry
    // (every 30 s) that re-reads manifests + ready before each attempt, so
    // repairing bivox-models-ru-en after boot heals WITHOUT a manual restart.
    slow_retry_at: Option<Instant>,
    last_worker_error: Option<String>,
    started_at: Option<Instant>,
    ev_rx: Receiver<InMsg>,
    ops_rx: Receiver<CtrlReq>,
    bus: BusHandle,
    snap: Arc<Mutex<serde_json::Value>>,
    sup: Supervisor,
    cap_sup: Supervisor,
    args: Args,
    tray: TrayIcon,
    m_auto: MenuItem,
    m_hold: MenuItem,
    m_cancel: MenuItem,
    m_quit: MenuItem,
    icon_key: ((u8, u8, u8), String),
    ready: bool,
    input_items: Vec<(MenuItem, String)>, // (item, source name) — handles allow in-place ✓ updates
    input_sub: Submenu,                   // handle for runtime source refresh
    sources: Vec<(String, bool)>,         // cached list for change detection
    sources_next: Instant,                // earliest next pactl poll
    model_items: Vec<(MenuItem, String)>, // (item, slug)
    active: String,
    endpoint_ms: u64,
    endpoint_items: Vec<(MenuItem, u64)>,
    target: Target,                        // 🎯 Injection target (window variant)
    target_items: Vec<(MenuItem, Target)>, // clickable ✓ entries in its submenu
    m_releases: MenuItem,
}

impl Daemon {
    /// writable log/commits dir: repo/runs in dev, $XDG_RUNTIME_DIR/bivox when
    /// installed under /usr (read-only repo)
    fn runs_dir(&self) -> std::path::PathBuf {
        // installed mode: packaged unit passes /usr/share/bivox/config.toml
        if self.args.config_path.starts_with("/usr") || self.args.repo.starts_with("/usr") {
            runtime_dir("")
        } else {
            std::path::PathBuf::from(format!("{}/runs", self.args.repo))
        }
    }

    fn note(&self, s: &str) {
        println!("[core] {s}", );
    }

    fn send_session(&self, op: &str) {
        self.bus.send(json!({"t": "ctl.session", "op": op}));
    }

    fn start(&mut self, m: Mode) {
        self.start_claimed(m, false)
    }

    fn start_claimed(&mut self, m: Mode, claim: bool) {
        self.mode = m;
        self.text.clear();
        self.committed = None;
        self.speech_at = None;
        self.release_ok = false;
        self.claimed = claim;
        self.claimed_at = if claim { Some(Instant::now()) } else { None };
        if self.bus.alive.load(std::sync::atomic::Ordering::Relaxed) {
            self.send_session("start");
            self.st = St::Listening;
            self.note(&format!("session start mode={m:?}{}",
                               if claim { " [claimed: plugin backend]" } else { "" }));
            if !claim {
                // The selected capture window is the injection target: open
                // it immediately on every unclaimed session (D-034/D-035).
                self.note(&format!("{} target — opening", self.target.label()));
                self.spawn_capture();
            }
        } else {
            self.st = St::WorkerDown;
            self.note("cannot start: worker bus down");
        }
        self.refresh_tray();
    }

    fn spawn_capture(&mut self) {
        if self.cap_sup.child.is_some() {
            return; // one window at a time; it survives across sessions
        }
        let bin = exe_dir().join("bivox-capture");
        if !bin.exists() {
            self.note(&format!("capture window missing ({})", bin.display()));
            return;
        }
        // The editor keeps its draft across sessions (--persistent); the
        // viewer is ephemeral and selected with --variant 2.
        let (args, note) = match self.target {
            Target::Editor => (vec!["--persistent".into()], "capture editor opened"),
            Target::Paste => (
                vec!["--variant".into(), "2".into()],
                "capture window (with paste) opened",
            ),
        };
        self.cap_sup.start_cmd(&bin.to_string_lossy(), &args,
                               &self.runs_dir(), "capture");
        self.note(note);
    }

    fn toggle(&mut self, m: Mode) {
        if self.st.active() {
            self.send_session("stop");
            self.note("session stop requested");
        } else {
            self.start(m);
        }
    }

    fn commit(&mut self, text: String, reason: String) {
        if text.trim().is_empty() {
            return;
        }
        let line = json!({
            "ts": std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0),
            "text": &text,
            "reason": &reason,
        });
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.runs_dir().join("commits.jsonl"))
        {
            let _ = writeln!(f, "{line}");
        }
        self.note(&format!("commit [{reason}]: {text}"));
        self.committed = Some((text, reason));
    }

    /// Refresh the 🎤 Input submenu from pactl at most every 4 s.
    /// Called from tick() ONLY — event handlers fire every 15 ms and would
    /// spawn `pactl` continuously. A mic plugged in after boot (or pactl
    /// becoming available later) heals without a core restart.
    fn poll_sources(&mut self) {
        if Instant::now() < self.sources_next {
            return;
        }
        self.sources_next = Instant::now() + Duration::from_secs(4);
        let fresh = list_sources();
        if fresh == self.sources {
            return; // no change — keep all MenuIds stable
        }
        // Same names, different default: just move the ✓ in place, preserving
        // MenuIds so a click queued from the old menu cannot be misrouted.
        if fresh.iter().map(|(n, _)| n).eq(self.sources.iter().map(|(n, _)| n)) {
            for ((it, name), (_, is_def)) in self.input_items.iter().zip(fresh.iter()) {
                let mark = if *is_def { "✓ " } else { "  " };
                let _ = it.set_text(format!("{mark}{name}"));
            }
            self.sources = fresh;
            return;
        }
        // Name set changed: rebuild children in reverse with fresh MenuIds.
        // Fresh IDs are essential — a click event queued against an old ID
        // must never be applied to a different source.
        for i in (0..self.input_sub.items().len()).rev() {
            self.input_sub.remove_at(i);
        }
        self.input_items = input_menu_items(&fresh);
        append_input_items(&self.input_sub, &self.input_items);
        let old: Vec<&str> = self.sources.iter().map(|(n, _)| n.as_str()).collect();
        let new: Vec<&str> = fresh.iter().map(|(n, _)| n.as_str()).collect();
        self.note(&format!("input sources changed: {old:?} -> {new:?}"));
        self.sources = fresh;
    }

    fn refresh_tray(&mut self) {
        let color = icon_color(self.st, self.release_ok, self.ready);
        let tip = if !self.ready && matches!(self.st, St::Idle | St::WorkerDown) {
            let reason = models_absence_reason(&self.args);
            if reason.contains("UNREADABLE") {
                format!("BiVox — ⛔ manifests unreadable: {}",
                        reason.split("repair: ").nth(1).unwrap_or("chmod 644 /usr/share/bivox/models.d/*.toml"))
            } else {
                format!("BiVox — ⛔ {}", reason)
            }
        } else if self.st == St::WorkerDown && self.slow_retry_at.is_some() {
            let e = self.last_worker_error.as_deref().unwrap_or("see worker.out");
            format!("BiVox — ⛔ worker crashing ({}), retrying every 30s", e)
        } else {
            match (self.st, self.release_ok) {
                (St::Speaking, true) => "BiVox — recording · you can release now".into(),
                (St::Idle, _) => "BiVox — standby (model loaded)".into(),
                (St::Ended, _) => "BiVox — committed ✓".into(),
                (s, _) => format!("BiVox — {}", s.label()),
            }
        };
        if (color, tip.clone()) != self.icon_key {
            let _ = self.tray.set_icon(Some(make_icon(color)));
            let _ = self.tray.set_tooltip(Some(&tip));
            self.icon_key = (color, tip);
        }
    }

    fn status(&self) {
        use std::sync::atomic::Ordering::Relaxed;
        *self.snap.lock().unwrap() = json!({
            "state": self.st.label(),
            "mode": format!("{:?}", self.mode).to_lowercase(),
            "text": self.text,
            "committed": self.committed.as_ref().map(|c| c.0.clone()),
            "release_ok": self.release_ok,
            "bus_alive": self.bus.alive.load(Relaxed),
            "worker_restarts": self.sup.restarts,
            "capture": if self.cap_sup.child.is_some() { "open" } else { "closed" },
            "claimed": self.claimed,
            "endpoint_ms": self.endpoint_ms,
            "runs": self.runs_dir().to_string_lossy().to_string(),
            "models_path": models_path(&self.args).to_string_lossy().to_string(),
            "slow_retry": self.slow_retry_at.is_some(),
            "worker_error": self.last_worker_error,
        });
    }

    fn on_ev(&mut self, ev: InMsg) {
        match ev {
            InMsg::Connected(true) => {
                self.slow_retry_at = None;
                self.last_worker_error = None;
                self.sup.restarts = 0;
                if self.st == St::WorkerDown {
                    self.st = St::Idle;
                    self.note("worker bus connected");
                    self.refresh_tray();
                }
            }
            InMsg::Connected(false) => {
                if self.st.active() {
                    self.note("worker lost during session");
                }
                self.st = St::WorkerDown;
                self.text.clear();
                self.refresh_tray();
            }
            InMsg::W(WMsg::Partial { text, .. }) => {
                // adopt worker-initiated sessions even if we missed the
                // `listening` status (fast rust worker can beat our connect)
                if !self.st.active() && self.st != St::WorkerDown && self.st != St::Ended {
                    self.note("adopting worker-initiated session (partial)");
                    if !self.claimed {
                        self.spawn_capture();
                    }
                }
                if self.st == St::Listening {
                    self.st = St::Speaking;
                } else if self.st == St::Idle {
                    self.st = St::Speaking;
                }
                if self.speech_at.is_none() {
                    self.speech_at = Some(Instant::now());
                }
                self.text = text;
            }
            InMsg::W(WMsg::Final { text, reason, cancelled, .. }) => {
                if cancelled.unwrap_or(false) {
                    self.note(&format!("session cancelled ({})", reason.unwrap_or_default()));
                    self.text.clear();
                    self.st = St::Idle;
                } else {
                    self.commit(text, reason.unwrap_or_default());
                    self.st = St::Ended;
                    self.ended_at = Some(Instant::now());
                }
                self.speech_at = None;
                self.release_ok = false;
                self.claimed = false; // D-031: session over — injection re-enabled
                self.claimed_at = None;
                self.refresh_tray();
            }
            InMsg::W(WMsg::Vad { prob, active, .. }) => {
                self.prob = if active { 1.0 } else { (prob as f32 * 0.25).min(0.3) };
                if active && self.st == St::Listening {
                    self.st = St::Speaking;
                    if self.speech_at.is_none() {
                        self.speech_at = Some(Instant::now());
                    }
                }
            }
            InMsg::W(WMsg::Status { state, source }) => {
                self.note(&format!("worker status: {state:?} src={source:?}"));
                // worker-initiated session (e.g. --auto-ctl): adopt FSM so
                // capture + tray colors work without core.start()
                if state.as_deref() == Some("listening") && !self.st.active() {
                    self.st = St::Listening;
                    self.speech_at = None;
                    self.release_ok = false;
                    if !self.claimed {
                        self.spawn_capture();
                    }
                    self.refresh_tray();
                }
            }
            InMsg::W(WMsg::Other) => {}
        }
    }

    /// returns true on quit
    fn on_ctl(&mut self, req: CtrlReq) -> bool {
        match req.op.as_str() {
            "start" => self.start_claimed(mode_of(&req.mode),
                                          req.claim.unwrap_or(false)),
            "stop" => self.send_session("stop"),
            "cancel" => self.send_session("cancel"),
            "toggle" => self.toggle(mode_of(&req.mode)),
            // Right-Alt hotkey daemon (bivox-hotkey, D-010) — mode semantics D-009
            "hotkey_down" => match self.st {
                St::Listening | St::Speaking if self.claimed => {
                    // D-033: the desktop outranks the plugin — the user
                    // pressed Right-Alt in a normal app while a claimed
                    // (browser) session idled. Cancel it and start a fresh
                    // UNCLAIMED session now, so this very press dictates
                    // (previously it was swallowed as a mere stop).
                    self.note("hotkey: taking over claimed session");
                    self.send_session("cancel");
                    let m = std::env::var("BIVOX_PTT_MODE")
                        .map(|v| mode_of(&Some(v)))
                        .unwrap_or(Mode::Auto);
                    self.start(m);
                }
                St::Listening | St::Speaking => {
                    if self.mode == Mode::Auto {
                        self.send_session("stop"); // re-press = commit now
                        self.note("hotkey: commit now (auto re-press)");
                    }
                }
                _ => {
                    let m = std::env::var("BIVOX_PTT_MODE")
                        .map(|v| mode_of(&Some(v)))
                        .unwrap_or(Mode::Auto);
                    self.start(m);
                }
            },
            "hotkey_up" => {
                match self.st {
                    St::Listening => {
                        // released before any speech: hold-mode stop OR
                        // auto-mode misfire -> silent cancel via stop
                        self.send_session("stop");
                        self.note("hotkey up: stop/cancel (no speech yet)");
                    }
                    St::Speaking if self.mode == Mode::Hold => {
                        self.send_session("stop");
                        self.note("hotkey up: hold-mode flush");
                    }
                    St::Speaking => {} // auto: release-OK, endpoint rules
                    _ => {}
                }
            }
            "config" => {
                // hot-switch worker knobs via bus ctl.config (M5)
                let mut m = json!({"t": "ctl.config"});
                if let Some(v) = req.ctx_ms {
                    m["ctx_ms"] = json!(v);
                }
                if let Some(v) = req.head {
                    m["head"] = json!(v);
                }
                if let Some(v) = req.endpoint_ms {
                    m["endpoint_ms"] = json!(v);
                }
                self.note(&format!("ctl.config forwarded: {m}"));
                self.bus.send(m);
            }
            "status" => {}
            "quit" => {
                self.note("quit requested via ctl");
                return true;
            }
            other => self.note(&format!("unknown ctl op: {other}")),
        }
        false
    }

    /// returns true on quit
    fn on_menu(&mut self) -> bool {
        while let Ok(me) = MenuEvent::receiver().try_recv() {
            if me.id() == self.m_auto.id() {
                self.toggle(Mode::Auto);
            } else if me.id() == self.m_hold.id() {
                self.toggle(Mode::Hold);
            } else if me.id() == self.m_cancel.id() {
                self.send_session("cancel");
            } else if self.model_items.iter().any(|(it, _)| it.id() == me.id()) {
                let hit = self.model_items.iter().find(|(it, _)| it.id() == me.id())
                    .map(|(_, sl)| sl.clone());
                if let Some(slug) = hit {
                    if slug != self.active {
                        self.note(&format!("active model -> {slug}; restarting worker"));
                        let _ = std::fs::create_dir_all(state_dir());
                        let _ = std::fs::write(state_dir().join("active_model"), &slug);
                        self.active = slug.clone();
                        // relabel ✓ marks in place (Arc-backed items)
                        for (item, sl) in &self.model_items {
                            let name = scan_models(&self.args).into_iter()
                                .find(|m| m.slug == *sl).map(|m| m.name).unwrap_or_default();
                            let mark = if sl == &slug { "✓ " } else { "  " };
                            let _ = item.set_text(format!("{mark}{name}"));
                        }
                        self.ready = models_ready(&self.args);
                        self.sup.kill();
                        self.st = St::WorkerDown;
                        self.restart_pending = Some(Instant::now() + Duration::from_millis(600));
                    }
                }
            } else if self.input_items.iter().any(|(it, _)| it.id() == me.id()) {
                if let Some(name) = self.input_items.iter()
                    .find(|(it, _)| it.id() == me.id()).map(|(_, n)| n.clone())
                {
                    self.note(&format!("input device -> {name}; restarting worker"));
                    set_default_source(&name);
                    // immediate feedback: move the ✓ in place instead of
                    // waiting for the next source poll
                    for (it, n) in &self.input_items {
                        let mark = if n == &name { "✓ " } else { "  " };
                        let _ = it.set_text(format!("{mark}{n}"));
                    }
                    for (n, is_def) in &mut self.sources {
                        *is_def = n.as_str() == name.as_str();
                    }
                    self.sources_next = Instant::now() + Duration::from_secs(4);
                    self.sup.kill();
                    self.st = St::WorkerDown;
                    self.restart_pending = Some(Instant::now() + Duration::from_millis(600));
                }
            } else if self.endpoint_items.iter().any(|(it, _)| it.id() == me.id()) {
                if let Some(ep) = self.endpoint_items.iter()
                    .find(|(it, _)| it.id() == me.id()).map(|(_, e)| *e)
                {
                    if ep != self.endpoint_ms {
                        self.endpoint_ms = ep;
                        let _ = std::fs::create_dir_all(state_dir());
                        let _ = std::fs::write(state_dir().join("endpoint_ms"), ep.to_string());
                        self.note(&format!("silence timeout -> {ep} ms (live + saved)"));
                        self.bus.send(json!({"t": "ctl.config", "endpoint_ms": ep}));
                        for (it, e) in &self.endpoint_items {
                            let mark = if *e == ep { "✓ " } else { "  " };
                            let _ = it.set_text(format!("{mark}{}", endpoint_label(*e)));
                        }
                    }
                }
            } else if self.target_items.iter().any(|(it, _)| it.id() == me.id()) {
                if let Some(t) = self.target_items.iter()
                    .find(|(it, _)| it.id() == me.id()).map(|(_, t)| *t)
                {
                    if t != self.target {
                        self.note(&format!("injection target -> {}", t.label()));
                        let _ = std::fs::create_dir_all(state_dir());
                        let _ = std::fs::write(
                            state_dir().join("injection_target"), t.state_name());
                        self.target = t;
                        // relabel ✓ marks in place (Arc-backed items)
                        for (it, kind) in &self.target_items {
                            let mark = if *kind == t { "✓ " } else { "  " };
                            let _ = it.set_text(format!("{mark}{}", kind.label()));
                        }
                        // Close the open window: tick() reaps it, so the next
                        // session spawns the newly selected variant.
                        self.cap_sup.kill();
                    }
                }
            } else if me.id() == self.m_releases.id() {
                self.note("opening releases on GitHub");
                let _ = Command::new("xdg-open")
                    .arg("https://github.com/DirectX/bivox/releases")
                    .spawn();
            } else if me.id() == self.m_quit.id() {
                self.note("quit via tray");
                return true;
            }
        }
        false
    }

    fn worker_bin(&self) -> String {
        // "core.worker_binary" empty/unset => <repo>/asr-rs/target/release/asr-worker
        self.args.config.get("core.worker_binary")
            .filter(|v| !v.is_empty())
            .cloned()
            .unwrap_or_else(|| format!("{}/asr-rs/target/release/asr-worker", self.args.repo))
    }

    fn start_worker(&mut self) {
        let runs = self.runs_dir();
        let backend = self.args.config.str_or("core.worker_backend", "python");
        // no valid model packs => spawning is a guaranteed crash-loop; stay
        // red with the apt hint and let the 30s slow-retry re-check manifests
        if models_path(&self.args).as_os_str().is_empty() {
            self.ready = false;
            self.st = St::WorkerDown;
            self.last_worker_error = Some(models_absence_reason(&self.args));
            self.slow_retry_at = Some(Instant::now() + Duration::from_secs(30));
            self.note("models missing — worker NOT spawned (slow retry 30s)");
            self.refresh_tray();
            return;
        }
        self.ready = models_ready(&self.args);
        let extra = worker_extra_args(&self.args);
        if backend == "rust" {
            let bin = self.worker_bin();
            self.sup.start_cmd(&bin, &extra, &runs, "worker");
            self.note(&format!("worker spawned (rust: {bin})"));
        } else {
            self.sup
                .start(&self.args.python, &self.args.repo, &extra, &runs);
            self.note("worker spawned (python)");
        }
    }

    fn tick(&mut self) {
        // release-OK transition (D-011 yellow)
        if self.st == St::Speaking
            && self.mode == Mode::Auto
            && !self.release_ok
            && self
                .speech_at
                .map_or(false, |t| t.elapsed() >= Duration::from_millis(self.args.release_delay_ms))
        {
            self.release_ok = true;
            self.note("release-OK: key may be released, recording continues");
        }
        // D-033: a claimed session that never heard a word (browser tab
        // vanished after POST start, user clicked and walked away) must not
        // hold the desktop hostage: no partial within the timeout -> cancel.
        if self.claimed && self.speech_at.is_none() {
            let to = std::env::var("BIVOX_CLAIM_TIMEOUT_S").ok()
                .and_then(|v| v.parse::<u64>().ok()).unwrap_or(20);
            if self.claimed_at.map_or(false, |at| at.elapsed() >= Duration::from_secs(to))
                && matches!(self.st, St::Listening | St::Speaking)
            {
                self.note("claimed session idle — releasing claim (cancel)");
                self.send_session("cancel");
                self.claimed = false;
                self.claimed_at = None;
                self.st = St::Idle;
                self.text.clear();
                self.refresh_tray();
            }
        }
        // reap a closed capture window so the next session can re-open it
        let _ = self.cap_sup.poll_death();
        // ended -> idle
        if self.st == St::Ended
            && self.ended_at.map_or(false, |t| t.elapsed() > Duration::from_secs(3))
        {
            self.st = St::Idle;
            self.text.clear();
        }
        // supervisor
        if let Some(code) = self.sup.poll_death() {
            self.note(&format!("worker died (code={code:?})"));
            self.st = St::WorkerDown;
            self.text.clear();
            let graceful = code == Some(0);
            if graceful {
                self.sup.restarts = 0;
                self.restart_pending = Some(Instant::now() + Duration::from_millis(500));
            } else {
                let recent = self.started_at.map(|t| t.elapsed() < Duration::from_secs(60));
                if recent == Some(true) {
                    self.sup.restarts += 1;
                }
                if self.sup.restarts < 3 {
                    self.restart_pending = Some(Instant::now() + Duration::from_secs(1));
                } else {
                    self.last_worker_error = tail_worker_error(&self.runs_dir());
                    self.note("worker restart budget exhausted — slow retry every 30s");
                    self.slow_retry_at = Some(Instant::now() + Duration::from_secs(30));
                }
            }
            self.refresh_tray();
        }
        if let Some(at) = self.restart_pending {
            if Instant::now() >= at {
                self.restart_pending = None;
                self.start_worker();
                self.started_at = Some(Instant::now());
                self.note("worker restarted");
            }
        }
        if let Some(at) = self.slow_retry_at {
            if Instant::now() >= at {
                // re-read model packs: repair (apt install models) heals here
                let was_ready = self.ready;
                self.ready = models_ready(&self.args);
                if self.ready && !was_ready {
                    self.note("model packs appeared since boot — budget reset");
                    self.sup.restarts = 0;
                }
                self.slow_retry_at = Some(Instant::now() + Duration::from_secs(30));
                self.start_worker();
                self.started_at = Some(Instant::now());
                self.note("worker slow-retry spawned");
            }
        }
        self.poll_sources();
        self.refresh_tray();
    }

    fn shutdown(&mut self) {
        self.cap_sup.kill();
        if let Some(ch) = self.sup.child.as_mut() {
            let _ = ch.kill();
        }
        let _ = std::fs::remove_file(runtime_dir("core.sock"));
    }
}

fn main() -> ExitCode {
    let args = parse_args();
    // single-instance guard: refuse to start if another live core owns the socket
    {
        use std::io::{BufRead, BufReader, Write};
        let path = runtime_dir("core.sock");
        if let Ok(mut probe) = std::os::unix::net::UnixStream::connect(&path) {
            let _ = probe.set_read_timeout(Some(Duration::from_millis(500)));
            let _ = writeln!(probe, "{{\"op\":\"status\"}}");
            let mut line = String::new();
            let got = BufReader::new(&mut probe)
                .read_line(&mut line)
                .unwrap_or(0);
            if got > 0 && line.contains("\"ok\"") {
                eprintln!(
                    "[core] another bivox-core is already running ({}) — exiting. Stop it first: bivox-ctl quit or systemctl --user stop bivox-core",
                    path.display()
                );
                return ExitCode::FAILURE;
            }
        }
    }
    let (ev_tx, ev_rx) = channel();
    let bus = spawn_bus(ev_tx);
    let (ops_tx, ops_rx) = channel();
    let snap = Arc::new(Mutex::new(json!({"state": "boot"})));
    let ctrl_path = spawn_ctrl(ops_tx, snap.clone());
    println!("[core] boot (headless) ctrl_socket={}", ctrl_path.display());

    let mut sup = Supervisor::new();
    let started_at = if args.spawn {
        let runs0 = if args.config_path.starts_with("/usr") || args.repo.starts_with("/usr") {
            runtime_dir("")
        } else {
            std::path::PathBuf::from(format!("{}/runs", args.repo))
        };
        let backend = args.config.str_or("core.worker_backend", "python");
        let extra0 = worker_extra_args(&args);
        if backend == "rust" {
            let bin = args.config.get("core.worker_binary")
                .filter(|v| !v.is_empty()).cloned()
                .unwrap_or_else(|| format!("{}/asr-rs/target/release/asr-worker", args.repo));
            println!("[core] boot worker: {bin} args {extra0:?} (models: {})",
                     models_path(&args).display());
            sup.start_cmd(&bin, &extra0, &runs0, "worker");
            println!("[core] worker spawned (rust: {bin})");
        } else {
            sup.start(&args.python, &args.repo, &extra0, &runs0);
            println!("[core] worker spawned (python)");
        }
        Some(Instant::now())
    } else {
        None
    };

    let menu = Menu::new();
    let m_auto = MenuItem::new("▶/⏹  Session (auto mode)", true, None);
    let m_hold = MenuItem::new("▶/⏹  Session (hold mode)", true, None);
    let m_cancel = MenuItem::new("⏻  Cancel session", true, None);
    let m_quit = MenuItem::new("Quit BiVox", true, None);
    menu.append(&m_auto).unwrap();
    menu.append(&m_hold).unwrap();
    menu.append(&m_cancel).unwrap();
    menu.append(&PredefinedMenuItem::separator()).unwrap();
    // Model submenu (D-020): packs discovered from /usr/share/bivox/models.d
    let packs = scan_models(&args);
    let active = active_slug(&args, &packs);
    let mut model_items: Vec<(MenuItem, String)> = Vec::new();
    let model_sub = Submenu::new("🧠 Model", true);
    if packs.len() == 1 && packs[0].slug == "dev" {
        model_sub.append(&MenuItem::new("dev repo (no packs installed)", false, None)).unwrap();
    }
    for mi in &packs {
        let mark = if mi.slug == active { "✓ " } else { "  " };
        let item = MenuItem::new(format!("{mark}{}", mi.name), true, None);
        model_items.push((item.clone(), mi.slug.clone()));
        model_sub.append(&item).unwrap();
    }
    menu.append(&model_sub).unwrap();
    // Input submenu: real capture sources only (monitors are outputs), ✓ = default;
    // click switches + restarts worker. Refreshed from tick() every 4 s (D-002).
    let input_sub = Submenu::new("🎤 Input device", true);
    let srcs = list_sources();
    println!("[core] input sources at boot ({}): {:?}", srcs.len(), srcs);
    let input_items = input_menu_items(&srcs);
    append_input_items(&input_sub, &input_items);
    menu.append(&input_sub).unwrap();

    // Silence timeout (VAD endpoint) submenu — live hot-switch + persisted
    let cur_ep = active_endpoint_ms(&args);
    let ep_sub = Submenu::new("⏱  Silence timeout", true);
    let mut endpoint_items: Vec<(MenuItem, u64)> = Vec::new();
    for ep in [400u64, 600, 800, 1200, 2000] {
        let mark = if ep == cur_ep { "✓ " } else { "  " };
        let it = MenuItem::new(format!("{mark}{}", endpoint_label(ep)), true, None);
        endpoint_items.push((it.clone(), ep));
        ep_sub.append(&it).unwrap();
    }
    menu.append(&ep_sub).unwrap();

    // Injection target: switch between the full capture editor (default)
    // and the simplified paste window. Choice is saved in the state dir and
    // decides which --variant bivox-capture is spawned with.
    let cur_tgt = Target::from_state();
    let tgt_sub = Submenu::new("🎯  Injection target", true);
    let mut target_items: Vec<(MenuItem, Target)> = Vec::new();
    for t in [Target::Editor, Target::Paste] {
        let mark = if t == cur_tgt { "✓ " } else { "  " };
        let it = MenuItem::new(format!("{mark}{}", t.label()), true, None);
        target_items.push((it.clone(), t));
        tgt_sub.append(&it).unwrap();
    }
    menu.append(&tgt_sub).unwrap();

    // About submenu — version + releases link (no update check yet)
    let about_sub = Submenu::new("ℹ  About", true);
    about_sub.append(&MenuItem::new(
        format!("Version {}", env!("BIVOX_APP_VERSION")), false, None)).unwrap();
    let m_releases = MenuItem::new("Releases on GitHub ↗", true, None);
    about_sub.append(&m_releases).unwrap();
    menu.append(&about_sub).unwrap();

    menu.append(&PredefinedMenuItem::separator()).unwrap();
    menu.append(&m_quit).unwrap();
    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("BiVox — idle")
        .with_icon(make_icon(icon_color(St::WorkerDown, false, true)))
        .build()
        .expect("tray icon (SNI) — is the appindicator extension enabled?");

    let pre_ready = models_ready(&args);
    let mut d = Daemon {
        st: St::WorkerDown,
        mode: Mode::Auto,
        text: String::new(),
        committed: None,
        prob: 0.0,
        speech_at: None,
        release_ok: false,
        claimed: false,
        claimed_at: None,
        ended_at: None,
        restart_pending: None,
        slow_retry_at: None,
        last_worker_error: None,
        started_at,
        ev_rx,
        ops_rx,
        bus,
        snap,
        sup,
        cap_sup: Supervisor::new(),
        args,
        tray,
        m_auto,
        m_hold,
        m_cancel,
        m_quit,
        input_items,
        model_items,
        active,
        endpoint_ms: cur_ep,
        endpoint_items,
        target: cur_tgt,
        target_items,
        input_sub,
        sources: srcs,
        sources_next: Instant::now() + Duration::from_secs(4),
        m_releases,
        icon_key: ((0, 0, 0), String::new()),
        ready: pre_ready,
    };
    d.refresh_tray();
    d.status();

    let mut quit = false;
    while !quit {
        match d.ev_rx.recv_timeout(Duration::from_millis(15)) {
            Ok(ev) => {
                d.on_ev(ev);
                while let Ok(ev) = d.ev_rx.try_recv() {
                    d.on_ev(ev);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        while let Ok(req) = d.ops_rx.try_recv() {
            if d.on_ctl(req) {
                quit = true;
                break;
            }
        }
        if !quit && d.on_menu() {
            quit = true;
        }
        d.tick();
        d.status();
    }
    d.shutdown();
    ExitCode::SUCCESS
}

#[cfg(test)]
mod source_tests {
    use super::parse_sources;

    const SAMPLE: &str = concat!(
        "64\talsa_output.usb.monitor\tPipeWire\ts16le 2ch 48000Hz\tSUSPENDED\n",
        "65\talsa_input.usb.mic\tPipeWire\ts24le 1ch 48000Hz\tRUNNING\n",
        "66\talsa_output.pci.monitor\tPipeWire\ts32le 2ch 48000Hz\tSUSPENDED\n",
        "67\talsa_input.pci.line\tPipeWire\ts32le 2ch 48000Hz\tSUSPENDED\n",
    );

    #[test]
    fn monitors_are_dropped_and_default_marked() {
        assert_eq!(parse_sources(SAMPLE, "alsa_input.usb.mic"), vec![
            ("alsa_input.pci.line".into(), false),
            ("alsa_input.usb.mic".into(), true),
        ]);
    }

    #[test]
    fn dedup_sort_and_monitor_default_marks_nothing() {
        let raw = "1\tb\tX\tSUSPENDED\n2\ta\tX\tSUSPENDED\n3\ta\tX\tRUNNING\n\
                   4\tauto_null.monitor\tX\tRUNNING\n";
        assert_eq!(parse_sources(raw, "auto_null.monitor"), vec![
            ("a".into(), false),
            ("b".into(), false),
        ]);
    }

    #[test]
    fn cap_counts_real_sources_only() {
        let raw: String = (0..12)
            .map(|i| format!("{i}\tmonitor{i}.monitor\tX\tSUSPENDED\n"))
            .chain((0..12).map(|i| format!("{}\tmic{i:02}\tX\tRUNNING\n", 100 + i)))
            .collect();
        let v = parse_sources(&raw, "mic00");
        assert_eq!(v.len(), 10);
        assert!(v.iter().all(|(n, _)| !n.ends_with(".monitor")));
    }
}
