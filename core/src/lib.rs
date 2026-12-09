//! BiVox core library: bus protocol, worker bus client, control socket,
//! worker supervisor. Session FSM itself lives in the core binary (UI thread).

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};

pub fn runtime_dir(sub: &str) -> PathBuf {
    // test/multi-instance isolation: BIVOX_RUNTIME overrides the whole dir
    if let Ok(v) = std::env::var("BIVOX_RUNTIME") {
        return PathBuf::from(v).join(sub);
    }
    let base = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into());
    PathBuf::from(base).join("bivox").join(sub)
}

// ---------------------------------------------------------------- bus msgs

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "t")]
pub enum WMsg {
    #[serde(rename = "asr.partial")]
    Partial { sid: String, ts: f64, text: String },
    #[serde(rename = "asr.final")]
    Final {
        sid: String,
        ts: f64,
        #[serde(default)]
        text: String,
        #[serde(default)]
        reason: Option<String>,
        #[serde(default)]
        cancelled: Option<bool>,
    },
    #[serde(rename = "vad.speech")]
    Vad { ts: f64, active: bool, prob: f64 },
    #[serde(rename = "sys.status")]
    Status {
        #[serde(default)]
        state: Option<String>,
        #[serde(default)]
        source: Option<String>,
    },
    #[serde(other)]
    Other,
}

pub enum InMsg {
    W(WMsg),
    Connected(bool),
}

#[derive(Clone)]
pub struct BusHandle {
    tx: Sender<Vec<u8>>,
    pub alive: Arc<AtomicBool>,
}

impl BusHandle {
    pub fn send(&self, v: Value) {
        let mut buf = v.to_string();
        buf.push('\n');
        let _ = self.tx.send(buf.into_bytes());
    }
}

/// Connect+reconnect loop to the worker bus socket; events flow through
/// `ev_tx`; outbound lines through `BusHandle.tx` (writer thread).
pub fn spawn_bus(ev_tx: Sender<InMsg>) -> BusHandle {
    let path = runtime_dir("bus.sock");
    let stream_slot: Arc<Mutex<Option<UnixStream>>> = Arc::new(Mutex::new(None));
    let alive = Arc::new(AtomicBool::new(false));
    let (tx, rx) = channel::<Vec<u8>>();

    {
        // reader thread
        let ev_tx = ev_tx.clone();
        let slot = stream_slot.clone();
        let alive = alive.clone();
        thread::spawn(move || {
            loop {
                match UnixStream::connect(&path) {
                    Ok(s) => {
                        let reader = BufReader::new(
                            s.try_clone().expect("clone stream"),
                        );
                        *slot.lock().unwrap() = Some(s);
                        alive.store(true, Ordering::Relaxed);
                        let _ = ev_tx.send(InMsg::Connected(true));
                        for line in reader.lines().map_while(Result::ok) {
                            if let Ok(m) = serde_json::from_str::<WMsg>(&line) {
                                let _ = ev_tx.send(InMsg::W(m));
                            }
                        }
                        alive.store(false, Ordering::Relaxed);
                        *slot.lock().unwrap() = None;
                        let _ = ev_tx.send(InMsg::Connected(false));
                    }
                    Err(_) => thread::sleep(Duration::from_millis(200)),
                }
                thread::sleep(Duration::from_millis(150));
            }
        });
    }
    {
        // writer thread (serializes sends, survives reconnects)
        let slot = stream_slot.clone();
        let alive = alive.clone();
        thread::spawn(move || {
            for buf in rx {
                if !alive.load(Ordering::Relaxed) {
                    continue;
                }
                if let Some(s) = slot.lock().unwrap().as_mut() {
                    let _ = s.write_all(&buf);
                }
            }
        });
    }
    BusHandle { tx, alive }
}

// ------------------------------------------------ capture bus (text-only client)

/// Text-only bus events consumed by both capture window variants.
/// Parsing uses `WMsg` above; the windows never send anything back.
#[derive(Debug)]
pub enum CaptureEv {
    Up,                // bus reader attached
    Partial(String),
    Final(String),
    BusGone,
}

/// Attach a capture window to the worker bus: retry briefly at startup to
/// survive the connect race after worker restarts, then stream text events.
/// EOF (worker restart/exit) or exhausted retries => `BusGone`, once.
pub fn spawn_capture_bus(tx: Sender<CaptureEv>) {
    thread::spawn(move || {
        let path = runtime_dir("bus.sock");
        for _ in 0..50 {
            if let Ok(stream) = UnixStream::connect(&path) {
                let _ = tx.send(CaptureEv::Up);
                let mut rd = BufReader::new(stream);
                let mut line = String::new();
                loop {
                    line.clear();
                    match rd.read_line(&mut line) {
                        Ok(0) | Err(_) => break, // worker restart / EOF
                        Ok(_) => {
                            if let Ok(m) = serde_json::from_str::<WMsg>(line.trim()) {
                                match m {
                                    WMsg::Partial { text, .. } => {
                                        if tx.send(CaptureEv::Partial(text)).is_err() {
                                            return;
                                        }
                                    }
                                    WMsg::Final { text, .. } => {
                                        if tx.send(CaptureEv::Final(text)).is_err() {
                                            return;
                                        }
                                    }
                                    _ => {} // vad/status — not capture text
                                }
                            }
                        }
                    }
                }
                let _ = tx.send(CaptureEv::BusGone);
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
        let _ = tx.send(CaptureEv::BusGone);
    });
}

// ------------------------------------------------------------- ctrl socket

#[derive(Debug, Clone, Deserialize)]
pub struct CtrlReq {
    pub op: String,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub ctx_ms: Option<u64>,
    #[serde(default)]
    pub head: Option<String>,
    #[serde(default)]
    pub endpoint_ms: Option<u64>,
    /// D-031: a plugin backend (e.g. the DSH composer plugin) claims THIS
    /// session — core drives the FSM/bus but suppresses the capture window,
    /// because the plugin inserts the text itself.
    /// Session-scoped: cleared when the session ends, never a global latch.
    #[serde(default)]
    pub claim: Option<bool>,
}

pub fn spawn_ctrl(ops_tx: Sender<CtrlReq>, snapshot: Arc<Mutex<Value>>) -> PathBuf {
    let path = runtime_dir("core.sock");
    std::fs::create_dir_all(path.parent().unwrap()).ok();
    if path.exists() {
        std::fs::remove_file(&path).ok();
    }
    let listener = UnixListener::bind(&path).expect("bind core.sock");
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            &path,
            std::fs::Permissions::from_mode(0o600),
        )
        .ok();
    }
    thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let peer = conn.try_clone().ok();
            let line = BufReader::new(conn)
                .lines()
                .next()
                .and_then(|r| r.ok());
            if let (Some(line), Some(mut peer)) = (line, peer) {
                if let Ok(req) = serde_json::from_str::<CtrlReq>(&line) {
                    let _ = ops_tx.send(req);
                    // v0.2.26: the main loop polls ops every 15 ms now —
                    // wait past one poll so the reply snapshot reflects THIS
                    // op (the old 10 ms raced it: `bivox-ctl start claim=true`
                    // sometimes answered claimed:false before processing)
                    thread::sleep(Duration::from_millis(25));
                    let snap = snapshot.lock().unwrap().clone();
                    let _ = writeln!(peer, "{}", json!({ "ok": true, "state": snap }));
                } else {
                    let _ = writeln!(peer, "{}", json!({"ok": false, "err": "bad json"}));
                }
            }
        }
    });
    path
}

// -------------------------------------------------------------- supervisor

pub struct Supervisor {
    pub child: Option<Child>,
    pub restarts: usize,
    pub failed: bool,
}

fn run_stamp() -> String {
    match std::process::Command::new("date").arg("+%F %T").output() {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        _ => format!("t{}", std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)),
    }
}

impl Supervisor {
    pub fn new() -> Self {
        Self { child: None, restarts: 0, failed: false }
    }

    pub fn start(&mut self, python: &str, repo: &str, extra: &[String], runs: &std::path::Path) {
        std::fs::create_dir_all(runs).ok();
        let mut out = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(runs.join("worker.out"))
            .expect("open runs/worker.out");
        {
            use std::io::Write;
            let _ = writeln!(out, "\n=== [{}] spawn python worker ===", run_stamp());
        }
        let err = out.try_clone().unwrap();
        match Command::new(python)
            .current_dir(repo)
            .env("PYTHONPATH", "asr")
            .args(["-m", "bivox_asr.worker"])
            .args(extra)
            .stdout(Stdio::from(out))
            .stderr(Stdio::from(err))
            .spawn()
        {
            Ok(child) => self.child = Some(child),
            Err(e) => {
                eprintln!("[supervisor] spawn failed: {e}");
                self.failed = true;
            }
        }
    }

    /// Spawn an arbitrary supervised command (worker/capture etc.) -> runs/<logname>.out
    pub fn start_cmd(&mut self, cmd: &str, args: &[String], runs: &std::path::Path, logname: &str) {
        std::fs::create_dir_all(runs).ok();
        let mut out = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(runs.join(format!("{logname}.out")))
            .expect("open runs log");
        {
            use std::io::Write;
            let _ = writeln!(out, "\n=== [{}] spawn {cmd} ===", run_stamp());
        }
        let err = out.try_clone().unwrap();
        match Command::new(cmd).args(args).stdout(Stdio::from(out)).stderr(Stdio::from(err)).spawn()
        {
            Ok(child) => self.child = Some(child),
            Err(e) => {
                eprintln!("[supervisor] spawn {cmd} failed: {e}");
                self.failed = true;
            }
        }
    }

    pub fn kill(&mut self) {
        if let Some(ch) = self.child.as_mut() {
            let _ = ch.kill();
        }
        self.child = None;
    }

    /// Poll child; returns Some(exit_code) exactly once per death.
    pub fn poll_death(&mut self) -> Option<Option<i32>> {
        if let Some(ch) = self.child.as_mut() {
            if let Ok(Some(st)) = ch.try_wait() {
                self.child = None;
                return Some(st.code());
            }
        }
        None
    }
}
