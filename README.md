# Softwake

100% local, privacy-first voice daemon and desktop HUD in Rust: **Sleep -> Wake -> Full-Duplex Conversation (with AEC barge-in) -> Sleep**.

Softwake always boots strictly in **`Sleep`** with zero network calls. While asleep, only the local neural Sleep Gate (`Silero VAD v5` + tightened `sherpa-onnx` KWS) listens on CPU. Saying `"Hey Softwake"` plays a local chime and opens an awake conversation session; interrupting mid-sentence flushes playback in `<20 ms` via pure-Rust WebRTC AEC3; saying `"Softwake sleep"` synchronously tears down active streams and returns to `Sleep`.

## Phase-1 Architecture

| Crate | Responsibility |
|-------|----------------|
| `softwake-state` | Pure voice-state machine (`Sleep`, `Awake`, `Hibernate`), 800 ms phrase cooldowns, fail-closed transitions |
| `softwake-soul` | Four-file context pack (`soul.md`, `user.md`, `rules.md`, `glossary.md`) rendered into awake instructions |
| `softwake-audio` | Cross-platform full-duplex `cpal` I/O (WASAPI / CoreAudio / ALSA), lock-free `ringbuf`, pure-Rust WebRTC `aec3`, procedural earcons |
| `softwake-wake` | Always-on local Sleep Gate: `Silero VAD v5` + 300 ms pre-roll + tightened `sherpa-onnx` Zipformer KWS |
| `softwake-voice` | Local awake pipeline: Pipecat `Smart Turn v3.2` (or 550 ms VAD fallback) -> `Moonshine`/`Parakeet` STT -> managed `llama-server` / OpenAI-compatible SSE LLM -> streaming `Kokoro-82M` TTS |
| `softwake-ipc` | Newline-delimited JSON push-event IPC over Unix domain sockets (Linux/macOS) and localhost TCP port files (Windows) |
| `softwake-daemon` | Three-thread event-driven actor daemon (`audio_loop`, `supervisor`, `worker`) + `softwaked setup`, `doctor`, and `ctl` |
| `softwake-ui` | Slim Tauri 2 system tray and floating HUD driven entirely by `softwake://event` push notifications (zero polling) |

---

## Intel Arc Laptop Quickstart (Windows & Linux)

Softwake runs comfortably on consumer laptops without CUDA: ONNX speech models run on CPU (`sherpa-onnx` + `ort`), and the local LLM runs via `llama.cpp` Vulkan on Intel Arc integrated/discrete GPUs (or Metal on Apple Silicon, or CPU fallback).

### 1. Install or Build `softwaked` + `softwake-ui`

Download a release installer (Linux AppImage / tar.gz or Windows `setup.exe` / portable zip — built with `--features local-full`), or build from source:

```bash
# Linux (install dev libs first: libasound2-dev pkg-config cmake libwebkit2gtk-4.1-dev libayatana-appindicator3-dev librsvg2-dev libssl-dev)
cargo build --release -p softwake-daemon --features local-full
cargo build --release -p softwake-ui
```

```powershell
# Windows (MSVC toolchain + WebView2)
cargo build --release -p softwake-daemon --features local-full
cargo build --release -p softwake-ui
```

### 2. Provision Local ONNX Models & Default Soul Pack

Run one command to download Silero VAD v5, Zipformer KWS, Moonshine Tiny EN STT, Kokoro-82M TTS, Smart Turn v3.2, and create the default four-file soul pack (`soul.md`, `user.md`, `rules.md`, `glossary.md`):

```bash
softwaked setup
```

Useful options:
- `softwaked setup --dry-run` — print target paths and exact `curl` / PowerShell commands without downloading.
- `softwaked setup --with-llm` — also download `Qwen2.5-3B-Instruct-Q4_K_M.gguf` (~1.95 GiB) into `<data>/softwake/llm/`.
- `softwaked setup --stt base` (or `--stt parakeet`) — install Moonshine Base or Parakeet TDT 0.6B instead of Moonshine Tiny.

### 3. Set Up `llama-server` (Vulkan for Intel Arc) or an External Local LLM

1. Download the official **`llama-bXXXX-bin-win-vulkan-x64.zip`** (Windows) or **`llama-bXXXX-bin-ubuntu-vulkan-x64.tar.gz`** (Linux) release from [ggml-org/llama.cpp releases](https://github.com/ggml-org/llama.cpp/releases) and place `llama-server` on your `PATH`.
2. Ensure `Qwen2.5-3B-Instruct-Q4_K_M.gguf` is in your Softwake LLM folder (`~/.local/share/softwake/llm/` on Linux, `%LOCALAPPDATA%\softwake\llm\` on Windows) — via `softwaked setup --with-llm` or manual download.
3. Either let `softwaked serve` manage `llama-server` automatically (starts on `Awake`, stops synchronously on `Sleep` for zero idle VRAM), or run it manually on Intel Arc Vulkan:

```bash
llama-server --device Vulkan -ngl 99 \
  --model ~/.local/share/softwake/llm/Qwen2.5-3B-Instruct-Q4_K_M.gguf \
  --host 127.0.0.1 --port 8080 --ctx-size 4096
```

```powershell
llama-server.exe --device Vulkan -ngl 99 `
  --model "$env:LOCALAPPDATA\softwake\llm\Qwen2.5-3B-Instruct-Q4_K_M.gguf" `
  --host 127.0.0.1 --port 8080 --ctx-size 4096
```

To use an existing Ollama, OpenVINO, or custom OpenAI-compatible server instead:

```bash
softwaked serve --llm-url http://127.0.0.1:11434/v1/chat/completions --llm-model qwen2.5:3b
```

### 4. Verify Hardware, AEC3, Models, and Vulkan LLM with `doctor`

```bash
softwaked doctor
```

Confirm:
- Default input microphone and output speakers are detected.
- Pure-Rust WebRTC AEC3 self-check reports `OK`.
- Four-file soul pack and ONNX models report `OK`.
- `llama-server` is found on `PATH` (or your `--llm-url` endpoint is reachable).

### 5. Launch Softwake and Test the Voice Loop

Start the daemon (always boots in `Sleep`) and open the HUD:

```bash
# Terminal 1
softwaked serve

# Terminal 2
softwake-ui
```

Test the full loop:
1. Say **`"Hey Softwake"`** — hear the local wake chime, orb turns green (`awake` / `listening`).
2. Ask a question — see your live transcript and streamed reply while Kokoro-82M speaks.
3. **Interrupt mid-sentence** — AEC3 suppresses speaker echo, flushes playback in `<20 ms`, and listens to your new utterance immediately.
4. Say **`"Softwake sleep"`** — hear the sleep chime, active streams tear down synchronously, and Softwake returns to zero-network `Sleep`.

CLI controls work alongside voice and HUD:

```bash
softwaked ctl status
softwaked ctl setup-status
softwaked ctl wake
softwaked ctl say "Give me a one-sentence status update."
softwaked ctl sleep
softwaked ctl hibernate
softwaked ctl resume
```

---

## Development & Verification

Default workspace builds stay offline and mic-free (mock audio/VAD/KWS/STT/LLM/TTS):

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --workspace --all-targets
```

Check native local voice features:

```bash
cargo test -p softwake-audio --features cpal-native
cargo check -p softwake-wake --features sherpa-local
cargo check -p softwake-voice --features sherpa-local,smart-turn
cargo check -p softwake-daemon --features local-full
```

### Cargo Features (`softwake-daemon`)

| Feature | Includes | Purpose |
|---------|----------|---------|
| `default` | none | Offline CI/test build (pure-Rust AEC3, mocks, local IPC, `doctor`, dry-run `setup`) |
| `sherpa-local` | `softwake-wake/sherpa-local`, `softwake-voice/sherpa-local` | Local CPU ONNX Silero VAD v5, Zipformer KWS, Moonshine/Parakeet STT, Kokoro-82M TTS |
| `smart-turn` | `softwake-voice/smart-turn` | Dynamic `ort` ONNX Runtime loader for Pipecat Smart Turn v3.2 |
| `cpal-native` | `softwake-audio/cpal-native` | Native ALSA/cpal audio on Linux/BSD (Windows WASAPI and macOS CoreAudio are always enabled) |
| `setup-download` | `ureq/tls`, `bzip2`, `tar` | Built-in HTTPS model download & `.tar.bz2` extraction for `softwaked setup` |
| `local-full` | all of the above | Complete consumer build shipped in Linux and Windows releases |
