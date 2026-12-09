#!/usr/bin/env python3
"""Regression: the capture editor is the ONLY injection target (D-034/D-035).

Core wiring under test (no compositor, no models needed):
  ctl start (unclaimed) -> core spawns bivox-capture with --persistent ->
  status reports capture:"open"; the window survives across sessions.
  A claimed session (DSH plugin path) spawns NO capture window; a hotkey
  press during a claimed session takes the desktop over -> fresh unclaimed
  session -> capture opens. Plus: the real capture binary must parse the
  bus headlessly (--selftest), and endpoint_ms hot-config must reach the
  worker bus.

Isolation: BIVOX_RUNTIME=RT (sockets), fake capture sits next to a COPY
of bivox-core so exe_dir() resolves the fake (D-023: sibling lookup).
"""
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
BIN = ROOT / "core" / "target" / "release"
RT = Path(tempfile.mkdtemp(prefix="bivox-cap-"))
fails = 0
total = 0

# systemd units would respawn a competing core within 2s — stop and restore
UNITS = ["bivox-core", "bivox-hotkey"]
pre_active = {}
for u in UNITS:
    r = subprocess.run(["systemctl", "--user", "is-active", u],
                       capture_output=True, text=True)
    pre_active[u] = r.stdout.strip() == "active"
    if pre_active[u]:
        subprocess.run(["systemctl", "--user", "stop", u], capture_output=True)
subprocess.run(["pkill", "-x", "bivox-core"], capture_output=True)
time.sleep(0.5)

# ---------------------------------------------------------------- fakes
FAKE_WORKER = RT / "fake_worker.py"
FAKE_WORKER.write_text('''#!/usr/bin/env python3
"""binds bus.sock, streams partials on ctl.session start, final on stop."""
import json, os, socket, threading, time
p = os.path.join(os.environ["BIVOX_RUNTIME"], "bus.sock")
try: os.unlink(p)
except FileNotFoundError: pass
srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
srv.bind(p); srv.listen(8)
print("fake worker bound", flush=True)
conns = []
def serve(conn):
    buf = b""
    try:
        while True:
            d = conn.recv(4096)
            if not d: break
            buf += d
            while b"\\n" in buf:
                line, buf = buf.split(b"\\n", 1)
                try: m = json.loads(line)
                except ValueError: continue
                if m.get("t") == "ctl.config":
                    open(os.path.join(os.environ["BIVOX_RUNTIME"], "last_config.json"), "w").write(json.dumps(m))
                if m.get("t") == "ctl.session" and m.get("op") == "start":
                    for i in range(3, 20, 3):
                        conn.sendall((json.dumps({"t":"asr.partial","text":"тест "*i})+"\\n").encode())
                        time.sleep(0.05)
                if m.get("t") == "ctl.session" and m.get("op") == "stop":
                    conn.sendall((json.dumps({"t":"asr.final","text":"тест конец","reason":"endpoint"})+"\\n").encode())
    except OSError:
        pass
def acceptor():
    while True:
        c, _ = srv.accept()
        conns.append(c)
        threading.Thread(target=serve, args=(c,), daemon=True).start()
threading.Thread(target=acceptor, daemon=True).start()
time.sleep(120)
''')
FAKE_WORKER.chmod(0o755)

CAPTURE_MARKER = RT / "capture.spawned"
CAPTURE_SPAWNS = RT / "capture.spawns"
CAPTURE_ARGV = RT / "capture.argv"
FAKE_CAPTURE = RT / "bivox-capture"   # sibling of the copied core binary
FAKE_CAPTURE.write_text(f'''#!/usr/bin/env python3
import pathlib, sys, time
pathlib.Path({str(CAPTURE_MARKER)!r}).write_text("spawned")
with open({str(CAPTURE_SPAWNS)!r}, "a") as f: f.write("x\\n")
pathlib.Path({str(CAPTURE_ARGV)!r}).write_text(" ".join(sys.argv))
time.sleep(60)
''')
FAKE_CAPTURE.chmod(0o755)

CORE_COPY = RT / "bivox-core"
shutil.copy2(BIN / "bivox-core", CORE_COPY)

CONFIG = RT / "config.toml"
CONFIG.write_text(f'''[core]
ptt_mode = "auto"
worker_backend = "rust"
worker_binary = "{FAKE_WORKER}"
''')

# XDG_STATE_HOME isolated too: injection_target/endpoint_ms choices must not
# leak from (or into) the real user's state dir.
env = {**os.environ, "BIVOX_RUNTIME": str(RT), "XDG_STATE_HOME": str(RT)}


def check(cond, label, extra=""):
    global fails, total
    total += 1
    print(f"{'PASS' if cond else 'FAIL'}: {label}" + (f" — {extra}" if extra else ""))
    if not cond:
        fails += 1


def start_core(cfg=None, env_extra=None):
    """Start an isolated core (no worker spawn) + the fake bus worker."""
    (RT / "core.sock").unlink(missing_ok=True)
    p = subprocess.Popen(
        [str(CORE_COPY), "--no-spawn", "--config", str(cfg or CONFIG)],
        env={**env, **(env_extra or {})},
        stdout=subprocess.DEVNULL, stderr=subprocess.STDOUT)
    for _ in range(60):
        if (RT / "core.sock").exists():
            break
        time.sleep(0.1)
    w = subprocess.Popen(["/usr/bin/python3", str(FAKE_WORKER)], env=env,
                         stdout=subprocess.DEVNULL, stderr=subprocess.STDOUT)
    for _ in range(60):
        if (RT / "bus.sock").exists():
            break
        time.sleep(0.1)
    time.sleep(1.2)  # core's bus client connects (poll interval ~150ms)
    return p, w


def stop_core(p, w):
    for proc in (p, w):
        if proc:
            proc.kill()
            proc.wait()
    subprocess.run(["pkill", "-9", "-f", str(RT / "fake_worker")],
                   capture_output=True)
    subprocess.run(["pkill", "-9", "-f", str(RT / "bivox-capture")],
                   capture_output=True)


def reset_capture():
    for f in (CAPTURE_MARKER, CAPTURE_SPAWNS, CAPTURE_ARGV):
        f.unlink(missing_ok=True)


def wait_for(pred, seconds=8.0):
    deadline = time.time() + seconds
    while time.time() < deadline:
        if pred():
            return True
        time.sleep(0.1)
    return False


def ctl(*args):
    return subprocess.run([str(BIN / "bivox-ctl"), *args], env=env,
                          capture_output=True, text=True, timeout=10)


def ctl_sock(op, extra=None):
    sk = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    sk.connect(str(RT / "core.sock"))
    req = {"op": op}
    if extra:
        req.update(extra)
    sk.sendall((json.dumps(req) + "\n").encode())
    sk.settimeout(5)
    buf = b""
    while b"\n" not in buf:
        d = sk.recv(65536)
        if not d:
            break
        buf += d
    sk.close()
    return json.loads(buf.split(b"\n", 1)[0].decode())


try:
    # ------------------------------------------- 1) unclaimed -> capture
    reset_capture()
    core, worker = start_core()
    try:
        check((RT / "core.sock").exists() and (RT / "bus.sock").exists(),
              "core boot + fake worker bound bus.sock")
        r = ctl("start")
        opened = wait_for(CAPTURE_MARKER.exists)
        check(opened, "unclaimed ctl start opens capture editor",
              f"ctl rc={r.returncode} out={r.stdout.strip()[:60]}")
        argv = CAPTURE_ARGV.read_text() if CAPTURE_ARGV.exists() else ""
        check("--persistent" in argv, "capture opened with --persistent",
              argv.replace(str(RT), "RT"))
        check("--variant" not in argv, "default target keeps editor variant (no --variant)",
              argv.replace(str(RT), "RT"))
        st = json.loads(ctl("status").stdout).get("state", {})
        check(st.get("capture") == "open", "status reports capture:open",
              f"capture={st.get('capture')!r}")
        # a second session must not double-spawn the window
        ctl("stop")
        ctl("start")
        time.sleep(1.5)
        spawned = CAPTURE_SPAWNS.read_text().splitlines() if CAPTURE_SPAWNS.exists() else []
        check(len(spawned) == 1, "one window survives across sessions",
              f"spawns={len(spawned)}")
    finally:
        stop_core(core, worker)

    # ------------------------------------------- 2) selftest
    r = subprocess.run([str(BIN / "bivox-capture"), "--selftest"], env=env,
                       capture_output=True, text=True, timeout=30)
    # no bus bound now -> BusGone path; must exit cleanly-ish (rc 1, no panic)
    check("panic" not in (r.stderr + r.stdout).lower(),
          "capture --selftest survives missing bus (graceful)",
          f"rc={r.returncode}")

    # ------------------------------------------- 3) claim suppresses capture
    reset_capture()
    core, worker = start_core()
    try:
        reply = ctl_sock("start", {"claim": True})
        check(reply.get("ok") and reply.get("state", {}).get("claimed") is True,
              "claimed session reports claimed:true in status")
        time.sleep(2.0)  # capture would have spawned by now if unclaimed
        check(not CAPTURE_MARKER.exists(), "claim suppresses the capture window")
    finally:
        stop_core(core, worker)

    # ------------------------------------------- 4) watchdog + takeover
    reset_capture()
    core, worker = start_core(env_extra={"BIVOX_CLAIM_TIMEOUT_S": "3"})
    try:
        ctl_sock("start", {"claim": True})
        claimed_seen = wait_for(
            lambda: ctl_sock("status").get("state", {}).get("claimed") is True,
            2.0)
        check(claimed_seen, "watchdog: claimed started")
        time.sleep(3.6)  # env timeout 3 s + tick margin
        st = ctl_sock("status")
        check(st.get("state", {}).get("claimed") is False,
              "watchdog releases an idle claim (no speech)")
        check(st.get("state", {}).get("state") in ("idle", "worker down"),
              f"watchdog left FSM sane ({st['state']['state']})")
        # hotkey takeover: claim again, then press — must become UNCLAIMED
        # and open the capture pad (desktop path active)
        reset_capture()
        ctl_sock("start", {"claim": True})
        ctl_sock("hotkey_down")
        time.sleep(1.2)
        st = ctl_sock("status")
        check(st.get("state", {}).get("claimed") is False,
              "hotkey takes over the claimed session")
        check(CAPTURE_MARKER.exists(),
              "takeover opens capture (fresh unclaimed session)")
    finally:
        stop_core(core, worker)

    # ------------------------------------------- 5) endpoint_ms ctl config
    reset_capture()
    (RT / "last_config.json").unlink(missing_ok=True)
    core, worker = start_core()
    try:
        ctl("config", "endpoint_ms=1200")
        seen = None
        for _ in range(30):
            try:
                seen = json.loads((RT / "last_config.json").read_text())
            except Exception:
                pass
            if seen and seen.get("endpoint_ms") == 1200:
                break
            time.sleep(0.1)
        check(seen is not None and seen.get("endpoint_ms") == 1200,
              "ctl config endpoint_ms forwards live to worker")
    finally:
        stop_core(core, worker)

    # ------------------------------------------- 6) injection target -> viewer
    reset_capture()
    state_dir = RT / "bivox"
    state_dir.mkdir(exist_ok=True)
    (state_dir / "injection_target").write_text("paste")
    core, worker = start_core()
    try:
        ctl("start")
        opened = wait_for(CAPTURE_MARKER.exists)
        check(opened, "paste target still opens a capture window")
        argv = CAPTURE_ARGV.read_text() if CAPTURE_ARGV.exists() else ""
        check("--variant 2" in argv and "--persistent" not in argv,
              "paste target spawns capture with --variant 2",
              argv.replace(str(RT), "RT"))
    finally:
        stop_core(core, worker)
        (state_dir / "injection_target").unlink(missing_ok=True)
finally:
    for u, was in pre_active.items():
        if was:
            subprocess.run(["systemctl", "--user", "start", u], capture_output=True)

print(f"\n=== capture test: {total - fails}/{total} PASS ===")
shutil.rmtree(RT, ignore_errors=True)
sys.exit(0 if fails == 0 else 1)
