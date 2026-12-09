<picture>
  <source media="(prefers-color-scheme: dark)" srcset="images/bivox-logo-dark.svg">
  <img src="images/bivox-logo-light.svg" width="160" alt="BiVox">
</picture>

# BiVox

**Live voice dictation for Ubuntu GNOME (Wayland): press Right-Alt, speak — the text streams live into the BiVox capture editor, ready to copy into any app. Automatic Russian ⇄ English switching, fully on your machine.**

**[English](README.md)** | [Русский](README.ru.md)

Speak a mixed sentence — BiVox writes both languages correctly. No cloud, no accounts, no telemetry: audio never leaves your PC. Recognition runs on [GigaAM-v4](https://huggingface.co/ai-sage/GigaAM) ONNX graphs, CPU-only, streaming: text grows live as you talk, ~50× faster than real time on a desktop CPU.

## How it works

- **Push-to-talk** on **Right-Alt**. Default *auto* mode: press, speak, pause ~0.6 s — the session ends and the final text is committed. Hold the key down and it behaves like a walkie-talkie (*hold* mode).
- **Capture editor is the only target.** Every session opens a semi-transparent window where your words stream in live. BiVox never types into other apps: review the text, press **Copy to clipboard** (or Enter when the field isn't focused), then paste with Ctrl+V where you want it. The draft accumulates across sessions, so you can continue a thought or prune duplicate attempts.
- **Tray colors** tell the state at a glance: 🔵 armed · 🟢 listening · 🟡 safe to release (auto mode, Telegram-style) · 🔴 error (tooltip + `doctor` name the exact cause).
- **Tray menus:** 🎯 Injection target (Capture editor — the only target), 🧠 Model (switch installed model packs) and 🎤 Input (pick the microphone).
- **Keyboard in the capture window:** Esc closes; Enter copies all and closes when the text field isn't focused; Ctrl+C and editing keys always belong to the field.

<div align="center">
<img src="images/screenshot.png" width="700" alt="BiVox capture window streaming dictation with Copy-to-clipboard button">
</div>

## Where the text goes

| Destination | Reliability |
| --- | --- |
| BiVox capture editor | ✅ every session — the only injection target |
| Any app (Text Editor, Chrome, Telegram, VS Code, Terminal) | via clipboard: copy from the editor, paste with Ctrl+V |

BiVox makes no per-app promises and reads no application's accessibility tree — the review-and-copy workflow is the product. A plugin backend (e.g. the DSH composer plugin) can claim a session and insert text itself; in that case no capture window opens.

## Running from source

Requires **Ubuntu 24.04+ (amd64), GNOME on Wayland, PipeWire**, Rust (stable), and an unpacked model pack (`/usr/share/bivox/models.d/*.toml`, or point `BIVOX_MODELS_DIR` at one).

```bash
cd bivox
cargo build --release --manifest-path core/Cargo.toml
cargo build --release --manifest-path asr-rs/Cargo.toml

# run from the repo: core finds asr-rs/target/release/asr-worker and
# core/target/release/bivox-capture relative to its own binary
core/target/release/bivox-core --config config.toml &
core/target/release/bivox-hotkey &
```

Press Right-Alt and speak — the capture editor opens. Useful tools: `scripts/mic_test.sh` (worker smoke) and `scripts/m6_export.py` (dev-only ONNX export). To run the core without the hotkey daemon, use `bivox-ctl start` / `bivox-ctl stop`.

**Nuances worth knowing:**

- **Hotkey permissions:** the `bivox-hotkey` daemon reads raw key events (`/dev/input/event*`); it needs an input `uaccess` rule (a udev rule is shipped with the deb). If Right-Alt does nothing, use `bivox-ctl start`/`stop` or fix the udev rule and log out/in once.
- **glibc floor:** binaries built on Ubuntu 26.04 need glibc ≥ 2.43. On 24.04 (glibc 2.39) build on 24.04.
- **Models are versioned separately** — code updates don't re-download the model payload; keep the unpacked pack that matches your manifests.

## Diagnostics

`bivox-ctl doctor` checks services, worker, model packs (with exact repair commands) and logs, then prints what to do. Other verbs: `status`, `toggle` (auto ⇄ hold), `cancel` (roll back the current dictation), `start`, `stop`, `quit`, `config ctx_ms=160|320|640 head=e2e|raw endpoint_ms=<ms>` (hot-switch recognizer context, output head and silence timeout: `e2e` = punctuated text, `raw` = plain).

Config: `config.toml` — PTT mode (`auto`/`hold`), release delay, endpoint timing, VAD thresholds, worker backend, microphone source (also switchable from the 🎤 tray menu). Restart the core after edits.

## License

MIT — see [LICENSE](LICENSE). Model weights: [GigaAM](https://huggingface.co/ai-sage/GigaAM), also MIT, free for commercial use.
