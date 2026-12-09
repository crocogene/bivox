//! bivox-ctl — talk to the running bivox-core (control socket).
//! `doctor` = standalone install health check (no core required) — paste its
//! output when reporting issues from another machine.
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use serde_json::json;
use std::process::Command;

fn doctor() {
    println!("== bivox doctor ==");
    // 1) processes
    let mut core_down = false;
    for pat in ["bivox-core", "bivox-hotkey"] {
        let out = Command::new("pgrep").args(["-x", pat]).output();
        let hit = out.ok().map(|o| o.status.success()).unwrap_or(false);
        if pat == "bivox-core" {
            core_down = !hit;
        }
        println!("process {pat}: {}", if hit { "running" } else { "NOT RUNNING" });
    }
    // NOTE: comm is truncated to 15 chars — "-x bivox-asr-worker" can NEVER
    // match; use -f on the full cmdline. Pattern is the worker's own name
    // ("asr-worke"), NOT the packaged path prefix: the dev checkout binary is
    // <repo>/asr-rs/target/release/asr-worker — "bivox-asr-worke" missed it
    // and doctor lied "NO WORKER" on a healthy dev box (v0.2.22).
    let rust_w = Command::new("pgrep").args(["-f", "[a]sr-worke"]).output()
        .ok().map(|o| o.status.success()).unwrap_or(false);
    let py_w = Command::new("pgrep").args(["-f", "bivox_asr[.]worker"]).output()
        .ok().map(|o| o.status.success()).unwrap_or(false);
    // bus socket presence separates "loading models" from "dead": the worker
    // binds it BEFORE publishing, models load ~3s, so a live process with no
    // socket yet = boot race, not failure
    let bus_exists = bivox::runtime_dir("bus.sock").exists();
    println!("worker: {}", match (rust_w, py_w, bus_exists) {
        (true, _, true) => "asr-worker (rust) running, bus bound",
        (true, _, false) => "asr-worker (rust) LOADING (models ~3s, bus not yet bound)",
        (_, true, _) => "worker (python dev) running",
        (false, false, _) => "NO WORKER RUNNING — core cannot transcribe",
    });
    // 2) model packs (BIVOX_MANIFEST_DIR honored for tests)
    let mdir = std::env::var("BIVOX_MANIFEST_DIR")
        .unwrap_or_else(|_| "/usr/share/bivox/models.d".into());
    let rd = std::fs::read_dir(&mdir);
    match rd {
        Ok(rd) => {
            let mans: Vec<_> = rd.flatten().filter(|e| e.path().extension().map(|x| x == "toml").unwrap_or(false)).collect();
            if mans.is_empty() { println!("model packs: NONE — install bivox-models-ru-en"); }
            for m in mans {
                // verify the dir the manifest POINTS TO is actually unpacked —
                // distinguishes "models installed, core boot-raced (v0.2.9
                // slow-retry heals)" from "models missing"
                // v0.2.13: distinguish THREE states — the nuc incident hid a
                // permission-denied manifest behind a "NOT UNPACKED" message
                let read = std::fs::read_to_string(m.path());
                let (dir, readable) = match &read {
                    Ok(text) => (
                        text.lines().find_map(|l| l.split_once('=')
                            .filter(|(k, _)| k.trim() == "dir")
                            .map(|(_, v)| v.trim().trim_matches('"').to_string()))
                            .unwrap_or_default(), true),
                    Err(_) => (String::new(), false),
                };
                let ok = readable && !dir.is_empty()
                    && std::path::Path::new(&dir).join("onnx/streaming").exists();
                if !readable {
                    println!("model pack: {} -> UNREADABLE ✗ ({})", m.path().display(),
                             read.err().map(|e| format!("{e}")).unwrap_or_default());
                    println!("  \u{26a0} manifest exists but this user cannot read it");
                    println!("     (v0.2.11/0.2.7 debs shipped it mode 600 — root-only)");
                    println!("     repair: sudo chmod 644 {}", m.path().display());
                    println!("     then:  systemctl --user restart bivox-core bivox-hotkey");
                    println!("     (or upgrade: bivox_0.2.13+ ships models-ru-en 0.2.8 with fixed modes)");
                } else if !ok {
                    println!("model pack: {} -> {} NOT UNPACKED ✗", m.path().display(), dir);
                    // manifest survived but its dir is gone: the models package
                    // is half-installed — usually a truncated 499 MB download or
                    // a full disk mid-extract. Diagnose space, then repair via
                    // dpkg (always re-extracts; apt solver may say "already
                    // newest" while files are missing).
                    let url_path = std::env::var("BIVOX_MODELS_URL_FILE").unwrap_or_else(
                        |_| "/usr/share/bivox/models.url".into());
                    let url = std::fs::read_to_string(&url_path)
                        .unwrap_or_default().trim().to_string();
                    println!("  \u{26a0} models pack half-installed — repair:");
                    let df = Command::new("df").args(["-h", "/usr/share"]).output();
                    if let Ok(o) = df {
                        let line = String::from_utf8_lossy(&o.stdout);
                        if let Some(avail) = line.lines().nth(1)
                            .and_then(|l| l.split_whitespace().nth(3)) {
                            println!("     disk free at /usr/share: {avail} (need ~1 GB)");
                        }
                    }
                    let name = url.rsplit('/').next().unwrap_or("");
                    if !name.is_empty() {
                        println!("     wget -c {url}");
                        // -c reads the data archive: a truncated 499 MB download fails here
                        println!("     dpkg-deb -c ./{name} >/dev/null || echo CORRUPT-DOWNLOAD");
                        // dpkg (not apt) ALWAYS re-extracts files; apt may report
                        // "already newest version" while the dir is missing
                        println!("     sudo dpkg -i ./{name}");
                        println!("     sudo apt install -f -y");
                        println!("     systemctl --user restart bivox-core bivox-hotkey");
                    } else {
                        println!("     sudo apt install --reinstall bivox-models-ru-en");
                        println!("     (no URL on disk — check the GitHub release that");
                        println!("      shipped bivox-models-ru-en_*.deb)");
                    }
                } else {
                    println!("model pack: {} -> {} ON DISK ✓", m.path().display(), dir);
                }
            }
        }
        Err(_) => println!("model packs: {mdir} absent"),
    }
    // 3) core status via socket if alive; v0.2.3+ status carries the
    // authoritative runs dir (where logs actually land) — trust it first
    let path = bivox::runtime_dir("core.sock");
    let mut status_runs: Option<std::path::PathBuf> = None;
    if let Ok(mut s) = UnixStream::connect(&path) {
        writeln!(s, "{}", json!({"op": "status"})).unwrap();
        if let Some(Ok(line)) = BufReader::new(s).lines().next() {
            println!("core status: {line}");
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) {
                if let Some(r) = v["state"]["runs"].as_str() {
                    status_runs = Some(std::path::PathBuf::from(r));
                }
                let st = &v["state"];
                if st["slow_retry"].as_bool() == Some(true) {
                    println!("  core: CRASH-LOOP degraded — slow retry every 30s;");
                    println!("  core: models_path = {} | last error: {}",
                        st["models_path"].as_str().unwrap_or("?"),
                        st["worker_error"].as_str().unwrap_or("(see worker.out)"));
                }
            }
        }
    } else {
        println!("core status: unreachable ({} not running)", path.display());
    }
    // 4) recent logs: status runs > runtime dir > dev candidates
    let mut cands: Vec<std::path::PathBuf> = Vec::new();
    if let Some(r) = status_runs {
        cands.push(r);
    }
    cands.push(bivox::runtime_dir(""));
    if let Ok(cwd) = std::env::current_dir() {
        cands.push(cwd.join("runs"));
    }
    let mut runs = bivox::runtime_dir("");
    for alt in cands {
        if alt.join("worker.out").exists() {
            runs = alt;
            break;
        }
    }
    for name in ["worker.out"] {
        let p = runs.join(name);
        match std::fs::read_to_string(&p) {
            Ok(all) => {
                // only the LAST supervised run — v0.2.5 writes
                // "=== [<stamp>] spawn … ===" separators; older files may
                // lack them, so fall back to whole content
                let last = match all.rfind("\n=== ") {
                    Some(i) => &all[i + 1..],
                    None => all.as_str(),
                };
                let lines: Vec<&str> = last.lines().filter(|l| !l.trim().is_empty()).collect();
                let shown = lines.iter().rev().take(3).rev()
                    .map(|s| s.trim())
                    .collect::<Vec<_>>()
                    .join(" | ");
                println!("log {name}: {shown}");
            }
            Err(_) => println!("log {name}: absent ({})", p.display()),
        }
    }
    // 5) timestamped systemd truth (journal) — immune to stale append logs
    for u in ["bivox-core", "bivox-hotkey"] {
        let out = Command::new("journalctl")
            .args(["--user", "-u", u, "--no-pager", "-n", "2", "-q"])
            .output();
        match out {
            Ok(o) if o.status.success() => {
                let t = String::from_utf8_lossy(&o.stdout).trim().to_string();
                if t.is_empty() {
                    println!("journal {u}: (no entries)");
                } else {
                    for line in t.lines().take(2) {
                        println!("journal {u}: {}", line.trim());
                    }
                }
            }
            _ => println!("journal {u}: unreadable"),
        }
    }
    // 6) actionable fix when nothing is running
    if core_down {
        println!("\n\u{26a0} bivox-core is NOT running. Activate services in your session:");
        println!("    systemctl --user enable --now bivox-core bivox-hotkey");
        println!("  (if 'permission denied' / not-user-session: log out & in once,");
        println!("   or run from YOUR desktop terminal, not a root shell)");
    }
}

fn main() {
    let mut it = std::env::args().skip(1);
    let op = it.next().unwrap_or_else(|| "status".into());
    let mode = it.next();
    if op == "doctor" {
        doctor();
        return;
    }
    if !matches!(
        op.as_str(),
        "start" | "stop" | "cancel" | "toggle" | "status" | "doctor" | "quit" | "config"
    ) {
        eprintln!("usage: bivox-ctl start|stop|cancel|toggle|status|doctor|quit [auto|hold]");
        eprintln!("       bivox-ctl config ctx_ms=160|320|640 head=e2e|raw");
        std::process::exit(2);
    }
    let path = bivox::runtime_dir("core.sock");
    let mut s = UnixStream::connect(&path).unwrap_or_else(|e| panic!(
        "cannot reach {} ({e})\n  -> bivox-core is not running. Start it:  scripts/mic_test.sh\n     (or core/target/debug/bivox-core &)",
        path.display()));
    let mut req = json!({"op": op, "mode": mode});
    if op == "config" {
        req = json!({"op": "config"});
        if let Some(m) = mode.as_ref().filter(|m| !m.is_empty()) {
            if let Some((k, v)) = m.split_once('=') {
                match k {
                    "ctx_ms" => req["ctx_ms"] = json!(v.parse::<u64>().unwrap_or(320)),
                    "head" => req["head"] = json!(v),
                    "endpoint_ms" => req["endpoint_ms"] = json!(v.parse::<u64>().unwrap_or(600)),
                    _ => {}
                }
            }
        }
        for kv in it {
            if let Some((k, v)) = kv.split_once('=') {
                match k {
                    "ctx_ms" => req["ctx_ms"] = json!(v.parse::<u64>().unwrap_or(320)),
                    "head" => req["head"] = json!(v),
                    "endpoint_ms" => req["endpoint_ms"] = json!(v.parse::<u64>().unwrap_or(600)),
                    _ => {}
                }
            }
        }
    }
    writeln!(s, "{req}").unwrap();
    s.flush().unwrap();
    if let Some(Ok(line)) = BufReader::new(s).lines().next() {
        println!("{line}");
    }
}
