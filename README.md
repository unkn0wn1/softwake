# Softwake

Privacy-first voice daemon and frameless Glass Mini-Bar desktop HUD in Rust: **Sleep -> Wake -> Full-Duplex Conversation (with AEC barge-in) -> Sleep**.

Softwake always boots strictly in **`Sleep`** with zero network calls. While asleep, only the local neural Sleep Gate (`Silero VAD v5` + tightened `sherpa-onnx` KWS) listens on CPU. Saying `"Hey Softwake"` plays a local chime and opens an awake conversation session using any of three swappable awake engines: **Local** (100% on-device STT + Vulkan/Metal/CPU LLM + Kokoro TTS), **Cascaded** (mix and match local or cloud Listen/Think/Speak stages, defaulting to local Moonshine STT + cloud LLM + local Kokoro TTS), or **xAI Realtime** (`grok-voice-latest` S2S). Interrupting mid-sentence flushes playback in `<20 ms` via pure-Rust WebRTC AEC3; saying `"Softwake sleep"` synchronously tears down active streams and returns to zero-network `Sleep`.

## Architecture

| Crate | Responsibility |
|-------|----------------|
| `softwake-state` | Pure voice-state machine (`Sleep`, `Awake`, `Hibernate`), 800 ms phrase cooldowns, fail-closed transitions |
| `softwake-soul` | Four-file context pack (`soul.md`, `user.md`, `rules.md`, `glossary.md`) rendered into awake instructions |
| `softwake-audio` | Cross-platform full-duplex `cpal` I/O (WASAPI / CoreAudio / ALSA), lock-free `ringbuf`, pure-Rust WebRTC `aec3`, stateful streaming resampler, procedural earcons |
| `softwake-wake` | Always-on local Sleep Gate: `Silero VAD v5` + 300 ms pre-roll + tightened `sherpa-onnx` Zipformer KWS |
| `softwake-voice` | Three swappable awake engines: 100% local (`Smart Turn v3.2` + `Moonshine`/`Parakeet` STT + managed `llama-server` LLM + streaming `Kokoro-82M` TTS), Modular Cascaded (local/cloud STT, xAI/Gemini/Anthropic/OpenAI/OpenRouter/custom/local LLM, local/cloud streaming TTS, atomic `0600` `provider-keys.json`), and xAI SuperGrok Device-Code OAuth + `grok-voice-latest` realtime S2S WebSocket, plus multimodal Vision |
| `softwake-tools` | Guarded tool engine (`ReadOnly` / `ConfirmRequired`), per-tool policy & sticky awake-session taint guard, MCP client (`stdio` + Streamable HTTP), built-in tools (`orca_bridge`, `clipboard_helper`, `open_app_or_url`), opt-in on-demand `capture_screen`, and opt-in `run_shell` |
| `softwake-ipc` | Newline-delimited JSON push-event IPC over Unix domain sockets (Linux/macOS) and localhost TCP port files (Windows) |
| `softwake-daemon` | Three-thread event-driven actor daemon (`audio_loop`, `supervisor`, `worker`) + `softwaked setup`, `doctor`, `login`/`logout`/`auth`, `keys`, and `ctl` |
| `softwake-ui` | Tauri 2 system tray, frameless Glass Mini-Bar / Full HUD, and Controls window driven by `softwake://event` push notifications (zero polling) |

---

## Quickstart (Windows & Linux, Intel Arc Friendly)

Softwake runs comfortably on consumer laptops without CUDA: ONNX speech models run on CPU (`sherpa-onnx` + `ort`), and the local LLM runs via `llama.cpp` Vulkan on Intel Arc integrated/discrete GPUs (or Metal on Apple Silicon, or CPU fallback).

### 1. Install or Build `softwaked` + `softwake-ui`

Download a release installer (Linux AppImage / tar.gz or Windows `setup.exe` / portable zip — built with `--features local-full`), or build from source:

```bash
# Linux (dev libs: libasound2-dev pkg-config cmake libwebkit2gtk-4.1-dev libayatana-appindicator3-dev librsvg2-dev libssl-dev)
cargo build --release -p softwake-daemon --features local-full
cargo build --release -p softwake-ui
```

```powershell
# Windows (MSVC toolchain + WebView2)
cargo build --release -p softwake-daemon --features local-full
cargo build --release -p softwake-ui
```

### 2. Provision Local ONNX Models, ONNX Runtime v1.22.0, & Default Soul Pack

Run one command to download Silero VAD v5, Zipformer KWS, Moonshine Tiny EN STT, Kokoro-82M TTS, Smart Turn v3.2, the matching **ONNX Runtime v1.22.0** shared library (`libonnxruntime.so` / `onnxruntime.dll`) into `<data>/softwake/ort/`, and create the default four-file soul pack (`soul.md`, `user.md`, `rules.md`, `glossary.md`):

```bash
softwaked setup
```

Useful options:
- `softwaked setup --dry-run` — print target paths and exact `curl` / PowerShell commands without downloading.
- `softwaked setup --with-llm` — also download `Qwen2.5-3B-Instruct-Q4_K_M.gguf` (~1.95 GiB) into `<data>/softwake/llm/`.
- `softwaked setup --stt base` (or `--stt parakeet`) — install Moonshine Base or Parakeet TDT 0.6B instead of Moonshine Tiny.

### 3. Local `llama-server` (Intel Arc Vulkan Tuning)

1. Download the official **`llama-bXXXX-bin-win-vulkan-x64.zip`** (Windows) or **`llama-bXXXX-bin-ubuntu-vulkan-x64.tar.gz`** (Linux) release from [ggml-org/llama.cpp releases](https://github.com/ggml-org/llama.cpp/releases) and place `llama-server` on your `PATH`.
2. Ensure `Qwen2.5-3B-Instruct-Q4_K_M.gguf` is in `<data>/softwake/llm/` (`~/.local/share/softwake/llm/` on Linux, `%LOCALAPPDATA%\softwake\llm\` on Windows).
3. Managed `llama-server` defaults to Intel Arc-friendly settings:
   - `--parallel 1` (single voice slot to minimize unified-memory KV cache allocation)
   - `--flash-attn auto`
   - 90 s cold Vulkan shader-compilation health timeout
   - Auto-selects the Vulkan device by default; pass `--llama-device Vulkan0` (or another device name from `llama-server --list-devices`) to pin a specific GPU.
   - Starts on `Awake` and stops synchronously on `Sleep` for zero idle VRAM; pass `--keep-llm-warm` to keep `llama-server` loaded across Sleep/Awake cycles for instant follow-up wakes.

```bash
# Managed Vulkan llama-server with warm cache across turns
softwaked serve --keep-llm-warm --llama-device Vulkan0

# Or point at an external OpenAI-compatible endpoint (Ollama, OpenVINO, manual llama-server)
softwaked serve --llm-url http://127.0.0.1:11434/v1/chat/completions --llm-model qwen2.5:3b
```

### 4. Verify Hardware, ORT, AEC3, Models, and Backends with `doctor`

```bash
softwaked doctor
```

Checks default mic/speakers, pure-Rust WebRTC AEC3 self-check, four-file soul pack, ONNX models, managed ONNX Runtime v1.22.0 (`libonnxruntime`), `llama-server` / `--llm-url` reachability, xAI OAuth / `XAI_API_KEY` readiness, Cascaded stage settings & cloud provider key statuses, and `[Tool Backends (media_control & capture_screen)]` (display session, D-Bus, and resolved OS media/screenshot binaries).

---

## Modular Cascaded Voice Mode (`cascaded`)

Softwake supports three swappable awake engines while keeping the local Sleep Gate (`Silero VAD v5` + `sherpa-onnx` KWS) 100% offline in every mode:

| Engine | Wire ID | Summary |
|--------|---------|---------|
| **Local** | `local` | 100% on-device (`Moonshine`/`Parakeet` STT + `llama-server` LLM + `Kokoro-82M` TTS). Private; needs a GPU for fast local LLM inference. |
| **Cascaded** | `cascaded` | Modular 3-stage pipeline (**Listen -> Think -> Speak**) mixing local ONNX models and cloud frontier providers without spawning `llama-server` when a cloud LLM is chosen. |
| **xAI Realtime** | `xai-s2s` | Single xAI `grok-voice-latest` realtime Speech-to-Speech WebSocket connection. |

### Presets & Supported Modular Providers

- **Hybrid (default):** local `Moonshine` STT (`local-moonshine`) -> cloud frontier LLM (`xai`) -> local `Kokoro-82M` TTS (`local-kokoro`). Listens and speaks on this computer, thinks in the cloud.
- **Cloud fast:** cloud STT (`deepgram`) -> cloud LLM (`xai`) -> streaming cloud TTS (`elevenlabs`). Runs comfortably on laptops without a GPU.
- **Custom:** set each stage independently in **Controls -> Voice** or `config.json`.

| Stage | Provider ID | Endpoint & Auth | Default Model / Voice |
|-------|-------------|-----------------|-----------------------|
| **1 Listen (STT)** | `local-moonshine` | Local CPU ONNX (`sherpa-onnx`, zero network) | Moonshine Tiny/Base / Parakeet |
| | `openai` | `POST https://api.openai.com/v1/audio/transcriptions` (`Authorization: Bearer`, multipart text fields before `file`) | `gpt-4o-mini-transcribe` |
| | `xai` | `POST https://api.x.ai/v1/stt` (`Authorization: Bearer`, multipart `model` / `language` / `format=true` before `file`) | `grok-voice-transcribe-2.0` |
| | `gemini` | `POST https://generativelanguage.googleapis.com/v1beta/models/<model>:generateContent` (`x-goog-api-key`, inline WAV + `thought` filtering) | `gemini-4-neon` |
| | `groq` | `POST https://api.groq.com/openai/v1/audio/transcriptions` (`Authorization: Bearer`, multipart text fields before `file`) | `whisper-large-v3-turbo` |
| | `deepgram` | `POST https://api.deepgram.com/v1/listen?model=<model>&smart_format=true` (`Authorization: Token`, raw WAV) | `nova-3` |
| | `custom-openai` | `POST <stt_base_url>/audio/transcriptions` (multipart WAV) | `gpt-4o-mini-transcribe` |
| **2 Think (LLM)** | `xai`, `gemini`, `anthropic`, `openai`, `openrouter`, `custom-openai`, `local-llama` | Streaming SSE (`Authorization: Bearer`, `x-goog-api-key`, or `x-api-key`) | `grok-3-mini-fast`, `gemini-4-neon`, `claude-sonnet-4-5`, `gpt-4o-mini`, `openai/gpt-4o-mini` |
| **3 Speak (TTS)** | `local-kokoro` | Local CPU ONNX (`sherpa-onnx`, zero network) | Kokoro-82M |
| | `openai` | `POST https://api.openai.com/v1/audio/speech` (`Authorization: Bearer`, streaming `24 kHz` `pcm`) | `gpt-4o-mini-tts` / `alloy` |
| | `xai` | `POST https://api.x.ai/v1/tts` (`Authorization: Bearer`, streaming `16 kHz` `pcm`) | `eve` (`ara`, `rex`, `sal`, `leo`) |
| | `gemini` | `POST https://generativelanguage.googleapis.com/v1beta/models/<model>:streamGenerateContent?alt=sse` (`x-goog-api-key`, streaming `24 kHz` `audio/L16` PCM) | `gemini-3.8-flash-tts` / `Kore` (`Puck`, `Aoede`, `Fenrir`, `Orus`, `Charon`, `Leda`, `Zephyr`) |
| | `elevenlabs` | `POST https://api.elevenlabs.io/v1/text-to-speech/<voice_id>/stream?output_format=pcm_16000` (`xi-api-key`) | `eleven_flash_v2_5` / `JBFqnCBsd6RMkjVDRZzb` |
| | `custom-openai` | `POST <tts_base_url>/audio/speech` (`response_format: "pcm"`) | `gpt-4o-mini-tts` / `alloy` |

### CLI Usage (`cascaded` & Provider Keys)

```bash
# Start directly in Modular Cascaded mode (remember --features local-full when building softwake-daemon)
softwaked serve --backend cascaded

# Switch to Cascaded live (or back to local / xai-s2s) without restarting softwaked
softwaked ctl backend cascaded

# Manage local 0600 cloud provider API keys (never pass plaintext keys in CLI argv)
softwaked keys status
softwaked keys set deepgram                 # interactive prompt
printf '%s' "$DEEPGRAM_API_KEY" | softwaked keys set deepgram --stdin
softwaked keys remove deepgram

# Verify hardware, local models, cascaded stages, and key readiness (zero network I/O)
softwaked doctor
```

### Security Model & Thinking-Phase Barge-In

- **Atomic `0600` key store:** Saved provider keys live in `<state_dir>/softwake/provider-keys.json` (Linux: `$XDG_STATE_HOME/softwake/provider-keys.json` or `~/.local/state/softwake/provider-keys.json`; Windows: `%LOCALAPPDATA%\softwake\provider-keys.json`), written atomically inside a `0700` directory with `0600` permissions before writing secret bytes and rejecting symlink targets.
- **Credential precedence (8 providers):** **`xai-auth.json` OAuth** (for `xai`) **>** **`provider-keys.json`** **>** **environment variables** (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `GEMINI_API_KEY`, `OPENROUTER_API_KEY`, `XAI_API_KEY`, `GROQ_API_KEY`, `DEEPGRAM_API_KEY`, `ELEVENLABS_API_KEY`). A single **Google Gemini** key is shared across Gemini LLM, Gemini STT, Gemini TTS, and **Screen vision** (always sent via the `x-goog-api-key` header, never in URLs).
- **Zero secret exposure:** Secrets are never stored in `config.json`, never returned over IPC or to the UI webview, never refilled into password inputs, and never logged.
- **Strictly local wake & sleep / zero network I/O in `Sleep` & `Hibernate`:** The local CPU Sleep Gate (`Silero VAD v5` + `sherpa-onnx` Zipformer KWS) **always** handles wake (`"Hey Softwake"`), sleep (`"Softwake sleep"`), and hibernate phrases locally on this computer. Cloud STT, LLM, and TTS clients make strictly **zero** HTTP requests during `Sleep`, `Hibernate`, or wake/sleep phrase detection, and return synchronously to zero-network `Sleep` when you say `"Softwake sleep"`.
- **Thinking-phase barge-in (`allow_thinking_barge_in`, default `true`):** Speaking while a cloud STT/LLM turn is in flight cancels the active request cleanly so you can redirect mid-thought, while preserving Tier 2 tool confirmation safety and sticky awake-session `TurnTaint`.

---

## Verbose Console Logging

`softwaked` writes structured `tracing` logs to `stderr`. Use `-v` / `--verbose` or `-vv` (or `RUST_LOG`) to inspect audio capture, VAD/KWS wake triggers, Smart Turn scores, llama-server startup, and S2S session events:

```bash
softwaked serve -v        # debug logs across softwake_{daemon,audio,voice,wake}
softwaked serve -vv       # trace logs across Softwake crates
RUST_LOG=softwake_voice=trace,softwake_daemon=debug softwaked serve
```

---

## Swappable xAI SuperGrok S2S Backend (`grok-voice-latest`)

Softwake supports swapping the awake engine to xAI's realtime Speech-to-Speech WebSocket API (`grok-voice-latest`) while **preserving all Sleep-state privacy invariants**:

- **Zero network while asleep:** The local CPU Sleep Gate (`Silero VAD v5` + `sherpa-onnx` KWS) always runs locally. No WebSocket or token refresh occurs until Softwake transitions to `Awake`.
- **Full-duplex AEC3 barge-in:** Inbound 24 kHz S2S audio is resampled to 16 kHz and mirrored into WebRTC AEC3's far-end reference ring so interrupting mid-sentence flushes playback in `<20 ms` and sends `response.cancel`.
- **Synchronous Sleep teardown:** Saying `"Softwake sleep"` cancels any active response, closes the WebSocket, and joins the S2S thread before returning to `Sleep`.

### Authenticate with xAI (Device-Code OAuth or API Key)

```bash
# RFC 8628 SuperGrok Device-Code OAuth (saves 0600 credentials to <state>/softwake/xai-auth.json)
softwaked login xai
softwaked auth status
softwaked logout xai

# Or export XAI_API_KEY in the environment as a fallback
```

### Run or Switch Backends Live

```bash
# Start directly in xAI S2S mode with verbose logs and chosen voice (eve|ara|rex|sal|leo)
softwaked serve --verbose --backend xai-s2s --xai-voice eve

# Tune AEC3 / playback barge-in gating (defaults: --barge-in-rms 0.015 --barge-in-ms 200 --barge-in-threshold 0.65)
softwaked serve --backend xai-s2s --barge-in-rms 0.015 --barge-in-ms 200 --barge-in-threshold 0.65 --aec-delay-ms 40
softwaked serve --backend xai-s2s --no-barge-in   # or --barge-in to force-enable over config.json

# Override wake, sleep, and hibernate phrases on startup (repeatable flags)
softwaked serve --wake-phrase "hey softwake" --sleep-phrase "softwake sleep" --hibernate-phrase "softwake hibernate"

# Switch backends live via CLI (or from the Controls window)
softwaked ctl backend xai-s2s --voice ara
softwaked ctl backend local
```

---

## Persistent Configuration & Custom Phrases

Barge-in and phrase settings persist atomically in `$XDG_CONFIG_HOME/softwake/config.json` (Windows: `%APPDATA%\softwake\config.json`). Startup precedence is strictly **`defaults -> config.json -> CLI flags`**:

- **Barge-in defaults:** enabled (`--barge-in` / `--no-barge-in`), `--barge-in-rms 0.015`, `--barge-in-ms 200`, `--barge-in-threshold 0.65`, and optional `--aec-delay-ms`.
- **Configurable phrases:** Pass repeatable `--wake-phrase`, `--sleep-phrase`, and `--hibernate-phrase` flags or edit them live in the Controls window to validate, hot-reload the local KWS engine, and save to `config.json`.
- **Strict phrase validation (`validate_phrase`):** At least one wake phrase and one sleep phrase are required, cross-list duplicates are rejected, and single-word phrases must be ≥ 6 letters and cannot be stop-words (e.g., `hi`, `sleep`).

---

## Guarded Voice Tools, MCP, Screen Vision & Shell Commands (Phase 2a + 2b + 2.5)

While **`Awake`**, both the local LLM pipeline and xAI `grok-voice-latest` S2S support guarded voice tool calling, external MCP servers, opt-in on-demand screen vision, and opt-in shell commands — with **strictly zero tool execution, zero MCP child processes, and zero network or screen access in `Sleep`**.

### Two-Tier Safety Model & Configurable Confirmation UX (Fail-Closed)

- **Tier 1 (`read_only`)**: Executes automatically while `Awake` (defaults: `orca_status`, `clipboard_read`, `media_control`).
- **Tier 2 (`confirm_required`)**: Pauses and asks for explicit approval before running. Approve or cancel via the 2-row confirmation banner in the Glass Mini-Bar / Full HUD or by speaking **`"confirm"`** / **`"cancel"`**.
- **Per-tool `[Ask | Always | Off]` overrides (`per_tool_overrides`)**: **Controls -> Tools** lists all built-in tools (`open_url`, `launch_app`, `clipboard_read`, `clipboard_write`, `media_control`, `capture_screen`, `orca_status`, `orca_send_message`) plus any `mcp__*` tools that currently have an override, letting you set each to `confirm_required` (**Ask**), `read_only` (**Always**), or `disabled` (**Off**). Any `mcp__*` tool can be pinned via `config.json` (`tools.per_tool_overrides`) or via the inline **Always allow** confirmation button.
- **Inline `"Always allow"` button**: On clean (untainted) confirmation banners for standard and MCP tools, click **Always allow** to approve the call and save a `read_only` override for that tool. Never shown for `run_shell` or when a session is tainted.
- **Global `"Run tools without asking"` (`allow_all_standard_tools`)**: Auto-runs standard built-in and MCP tools unless a tool is explicitly pinned to **Ask** or **Off** in `per_tool_overrides`. **Never applies to `run_shell`**, which stays isolated under its own opt-in card and `shell_mode`.
- **Fail-closed teardown:** Tier 2 calls deny automatically on timeout (default `20 s`, configurable `5..=120 s`), user denial, barge-in cancellation, or transition to `Sleep` / `Hibernate`. Stdio MCP subprocesses lazy-start only while `Awake` and shut down cleanly on `Sleep`.

### Built-In Tools & Linux Backends

| Tool Group | Tools & Default Tier | Notes |
|------------|----------------------|-------|
| **`orca_bridge`** | `orca_status` (Tier 1), `orca_send_message` (Tier 2) | Runs `orca` CLI directly (no shell wrappers; message bodies piped via stdin). Supports local `orca` or a paired Orca server via `tools.orca.environment`. |
| **`clipboard_helper`** | `clipboard_read` (Tier 1), `clipboard_write` (Tier 2) | Cross-platform OS clipboard utilities (`wl-paste`/`wl-copy`, `xclip`/`xsel`, `pbpaste`/`pbcopy`, PowerShell on Windows), capped at 64 KiB. |
| **`open_app_or_url`** | `media_control` (Tier 1), `open_url` (Tier 2), `launch_app` (Tier 2) | `open_url` strictly allows `http://`/`https://` URLs; `launch_app` spawns only binaries explicitly allowlisted under `tools.allowed_apps` (zero shell execution). |
| **`capture_screen`** (Phase 2b) | `capture_screen` (Tier 2, opt-in) | **Disabled by default (`screen_capture_enabled: false`).** Captures a single frame on request only while `Awake`, never records continuously, cleans up temp files via RAII, and flashes the Mini-Bar/HUD with a cyan shutter border + `SCREEN` badge (minimum 1.4 s) on every capture. |
| **`run_shell`** (Phase 2.5) | `run_shell` (Tier 2, opt-in) | **Disabled by default (`shell_enabled: false`).** Runs bounded terminal commands with timeout (`shell_timeout_secs`, `1..=300 s`, default `30 s`) and barge-in/Sleep cancellation. Governed solely by `shell_mode` (never promoted by `allow_all_standard_tools` or `per_tool_overrides`). |

#### Linux Tool Backend Requirements (`softwaked doctor`)

Run `softwaked doctor` and inspect **`[Tool Backends (media_control & capture_screen)]`** to verify your Linux session environment (`WAYLAND_DISPLAY`, `DISPLAY`, `XDG_CURRENT_DESKTOP`, and D-Bus session bus) and detected binaries:

- **`media_control` (Linux):**
  - Playback (`play`, `pause`, `play_pause`, `next`, `previous`, `stop`): requires **`playerctl`** and a running MPRIS-compatible media player on the user D-Bus session.
  - Volume / mute (`volume_up`, `volume_down`, `mute`): uses PipeWire **`wpctl`** (`wireplumber`) or falls back to PulseAudio / PipeWire-Pulse **`pactl`**.
- **`capture_screen` (Linux):**
  - **GNOME / KDE Wayland:** prefers **`xdg-desktop-portal`** via **`gdbus`** (with fallbacks to **`spectacle`** on KDE or **`gnome-screenshot`** on GNOME). Note: `grim` alone does not work on GNOME or KDE Wayland because neither implements `wlr-screencopy`.
  - **wlroots Wayland (Sway, Hyprland, River, etc.):** uses **`grim`** (with portal fallback).
  - **X11:** uses **`scrot`**, **`maim`**, or ImageMagick **`import`**.

### Opt-In `run_shell` & Three-Way `shell_mode`

Enable shell execution in **Controls -> Shell commands** (`shell_enabled: true`) and choose one of three confirmation modes (`shell_mode`):

1. **`ask` (default):** Always asks before running any command. The Mini-Bar / Full HUD opens a red danger confirmation card (`"Run this command?"`), wraps the full command in monospace (never truncated with ellipsis), focuses **Cancel** by default, and runs only when you click **Run** or say `"confirm"`.
2. **`taint_aware_yolo` (`TAINT-YOLO`):** Runs shell commands without asking on clean awake sessions. As soon as any untrusted external data enters the active awake session — such as `capture_screen`, `clipboard_read`, `orca_status`, `orca_send_message`, `mcp__*`, or prior `run_shell` output — the session becomes **tainted** (sticky until Softwake returns to `Sleep` or `Hibernate`). Once tainted, `run_shell` and side-effect tools (`orca_send_message`, `open_url`, `launch_app`, `clipboard_write`, `mcp__*`) automatically downgrade to confirmation with an amber taint-reason note explaining which tool tainted the session. Displays a static amber **`TAINT-YOLO`** badge on the Mini-Bar and Full HUD (click to jump straight to **Shell commands**).
3. **`full_yolo` (`YOLO`):** Runs shell commands immediately without asking while `Awake` (requires a 2-step confirmation dialog in Controls before arming). Displays a static red **`YOLO`** badge on the Mini-Bar and Full HUD (click to jump straight to **Shell commands**).
   - **`reset_yolo_on_sleep` (default `true`):** Automatically disarms `full_yolo` back to `ask` whenever Softwake transitions to `Sleep` so unattended shell execution never stays armed across sessions unless you explicitly turn that safety off.

### Example `config.json` (Policy Overrides, Shell Commands, Orca Bridge, MCP & Screen Vision)

Place or edit `$XDG_CONFIG_HOME/softwake/config.json` (Linux/macOS: `~/.config/softwake/config.json`; Windows: `%APPDATA%\softwake\config.json`):

```json
{
  "version": 1,
  "tools": {
    "enabled": true,
    "confirm_timeout_secs": 20,
    "max_tool_steps": 4,
    "screen_capture_enabled": true,
    "allow_all_standard_tools": false,
    "per_tool_overrides": {
      "open_url": "read_only",
      "launch_app": "confirm_required",
      "clipboard_write": "confirm_required"
    },
    "shell_enabled": false,
    "shell_mode": "ask",
    "reset_yolo_on_sleep": true,
    "shell_timeout_secs": 30,
    "orca": {
      "enabled": true,
      "environment": "orca-bots"
    },
    "allowed_apps": [
      { "alias": "firefox", "binary": "firefox", "args": [] },
      { "alias": "terminal", "binary": "wt.exe", "args": [] }
    ],
    "mcp_servers": [
      {
        "id": "filesystem",
        "enabled": true,
        "transport": {
          "type": "stdio",
          "command": "npx",
          "args": ["-y", "@modelcontextprotocol/server-filesystem", "/path/to/workspace"],
          "env": {}
        },
        "default_tier": "confirm_required",
        "tool_tiers": {
          "read_file": "read_only"
        }
      },
      {
        "id": "skewstone",
        "enabled": true,
        "transport": {
          "type": "http",
          "url": "http://127.0.0.1:8787/mcp",
          "headers": {
            "Authorization": "Bearer YOUR_TOKEN"
          }
        },
        "default_tier": "confirm_required",
        "tool_tiers": {}
      }
    ],
    "vision": {
      "provider": "auto",
      "xai_model": "grok-2-vision-1212",
      "gemini_model": "gemini-4-neon",
      "local_endpoint": "http://127.0.0.1:8080/v1/chat/completions",
      "local_model": "qwen2.5-vl",
      "max_dimension": 1280,
      "jpeg_quality": 80
    }
  }
}
```

- **Local vs paired Orca:** Omit `"environment"` (or leave blank in Controls) to target your local `orca` instance; set `"environment": "orca-bots"` to route `orca_bridge` calls to a paired Orca server.
- **External MCP servers:** Add `stdio` or Streamable `http` servers (such as Skewstone's MCP server) under `tools.mcp_servers`. All discovered tools default to `confirm_required` unless overridden per-tool in `tool_tiers` or `per_tool_overrides`, and secrets/headers stay on disk in `config.json` (never sent to the UI webview).
- **Testing Screen Vision:** Enable `"Allow on-demand screen capture"` in **Controls -> Screen vision** (or set `"screen_capture_enabled": true` above), wake Softwake, and ask **`"What is this error on my screen?"`**. Confirm via the Mini-Bar banner or by saying `"confirm"`:
  - With `"provider": "xai"` (or `"auto"` when signed in to xAI), Softwake uses xAI Vision (`grok-2-vision-1212`).
  - With `"provider": "gemini"` (or `"auto"` when `GEMINI_API_KEY` is set without xAI credentials), Softwake calls the native Google Gemini API (`gemini-4-neon`) via the `x-goog-api-key` header (never in URL query parameters) and filters out `thought` parts before speaking.
  - With `"provider": "local"` (or `"auto"` when offline, e.g. on `spencenb`), Softwake sends the downscaled JPEG frame to `vision.local_endpoint` (`llama-server` / Ollama multimodal model such as `qwen2.5-vl`).

---

## Glass Mini-Bar UI (`softwake-ui`)

Launch `softwaked serve` and `softwake-ui`:

- **Two switchable modes:** Starts in a compact, frameless frosted-glass **Mini-Bar** pill (`440×64`, always-on-top, transparent) and expands on demand to the **Full HUD** drawer (`360×460`) with transcript feed, audio level meter, and setup banner.
- **2-row Tier 2 confirmation banner & `run_shell` danger card:** When a Tier 2 tool awaits approval, the Mini-Bar expands temporarily (`440×156` standard, or `440×228` for multi-line `run_shell` commands / tainted sessions — anchored bottom-right without overwriting `hud-position.json`, surfacing the HUD if hidden to the tray). Standard and MCP tools show an amber banner with an optional left-aligned **Always allow** ghost button and right-aligned **Cancel** / **Confirm** buttons; `run_shell` switches to a red danger card (`"Run this command?"`) with wrapped monospace command text (never truncated), **Cancel** focused by default, a scroll-to-review gate that disables **Run** until long commands are scrolled to the end, and a red **Run** button. The live countdown always tracks the remaining time until the daemon's authoritative fail-closed timeout expires.
- **Static `TAINT-YOLO` / `YOLO` badges & Screen Capture flash:** When `run_shell` is armed in `taint_aware_yolo` or `full_yolo`, a persistent static amber **`TAINT-YOLO`** or red **`YOLO`** badge stays visible on the Mini-Bar and Full HUD; clicking it opens Controls directly at the **Shell commands** card. Every `capture_screen` invocation flashes a high-contrast cyan shutter border + `SCREEN` badge for at least `1.4 s`.
- **Live speech-to-input bar + Enter:** Spoken transcripts stream directly into the Mini-Bar input field while you talk; click or focus the field to type any prompt and press `Enter` to submit immediately (waking from `Sleep` automatically if needed).
- **Status & quick actions:** Left status toggle switches `Sleep <-> Awake` (or `Resume` from `Hibernate`) with expressive state colors and animated pulse rings (`Listening`, `Thinking`, `Speaking`); right icons toggle mic mute, expand to Full HUD, or hide to the system tray.
- **Drag persistence (Windows/X11 vs Wayland):** Drag the pill or HUD header anywhere on screen. On Windows and Linux X11, coordinates and mode persist atomically to `$XDG_CONFIG_HOME/softwake/hud-position.json` (clamped to monitor bounds, bottom-right anchored across mode toggles). On Linux Wayland, compositor-managed placement is respected gracefully without errors while persisting your chosen mode (`mini` / `full`).
- **System tray:** Left-click the tray icon to hide/restore the bar in its current mode; right-click for `Show Mini-Bar`, `Show Full HUD`, `Hide Bar`, `Wake`, `Sleep`, `Controls…`, and `Quit`.
- **Controls window (`860×620` compact left-nav layout):**
  - **Pinned header:** Live `state` and `phase` pills plus state-aware quick actions (`Wake` / `Sleep` / `Resume`, `Hibernate`, and `Mute mic` / `Unmute mic`), with a full-width error banner directly underneath when needed.
  - **Six vertical-tab sections** (`ArrowUp`/`ArrowDown`/`Home`/`End` keyboard navigation, per-panel scroll persistence, `localStorage` active-section memory):
    1. **Status:** Live daemon telemetry, HUD view selector (`Mini-Bar`, `Full HUD`, `Hide to Tray`), and **Soul pack** path with `Open soul folder` and `Reload soul` (all immediate).
    2. **Voice:** Awake engine (`local` / `cascaded` / `xai-s2s`), xAI voice, Cascaded presets (**Hybrid**, **Cloud fast**, **Custom**), and **1 Listen / 2 Think / 3 Speak** stage pickers (including xAI `/v1/stt` + `/v1/tts`, Google Gemini STT/LLM/TTS, Groq STT, OpenAI, Deepgram, ElevenLabs, and custom OpenAI-compatible endpoints) with inline write-only key slots.
    3. **Listening:** **Wake, sleep & hibernate phrases** (explicitly noting wake and sleep always run locally) and **Barge-in** sliders (`min_rms`, `hold_ms`, `vad_threshold`) plus Cascaded thinking-phase barge-in toggle, each with `Restore defaults`.
    4. **Tools:** Guarded tools master switch, confirmation timeout, `"Run tools without asking"`, per-tool `[Ask | Always | Off]` rules, Orca bridge, MCP server toggles, and **Screen vision** opt-in & provider/model settings.
    5. **Shell:** Rose-accented nav item with live `TAINT-YOLO` / `YOLO` badge when armed, `run_shell` opt-in, 3-way `Ask` / `Taint-Aware YOLO` / `Full YOLO` selector with 2-step Full YOLO confirmation, `reset_yolo_on_sleep`, and command timeout.
    6. **Accounts:** All **8** API keys shown directly (live-synced with Voice inline slots, with the single Google Gemini key shared across LLM, STT, TTS, and Screen vision) plus xAI Device-Code OAuth sign-in / sign-out (all immediate).
  - **Pinned Apply bar:** Always visible at the bottom of the right pane with live unsaved section summary, amber nav dots, `Discard changes`, sequential `Apply changes` (`Ctrl+S` / `Cmd+S`), and `[Go to <Section>]` error jump links.

### CLI Controls

```bash
softwaked ctl status
softwaked ctl setup-status
softwaked ctl wake
softwaked ctl say "Give me a one-sentence status update."
softwaked ctl backend cascaded
softwaked ctl backend xai-s2s --voice eve
softwaked ctl backend local
softwaked ctl sleep
softwaked ctl hibernate
softwaked ctl resume
softwaked keys status
softwaked keys set openai --stdin
softwaked keys remove openai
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

Check native local voice and xAI S2S features:

```bash
cargo test -p softwake-audio --features cpal-native
cargo check -p softwake-wake --features sherpa-local
cargo check -p softwake-voice --features sherpa-local,smart-turn,xai-s2s
cargo check -p softwake-daemon --features local-full
```

### Cargo Features (`softwake-daemon`)

| Feature | Includes | Purpose |
|---------|----------|---------|
| `default` | none | Offline CI/test build (pure-Rust AEC3, mocks, local IPC, `doctor`, dry-run `setup`) |
| `sherpa-local` | `softwake-wake/sherpa-local`, `softwake-voice/sherpa-local` | Local CPU ONNX Silero VAD v5, Zipformer KWS, Moonshine/Parakeet STT, Kokoro-82M TTS |
| `smart-turn` | `softwake-voice/smart-turn` | Dynamic `ort` ONNX Runtime loader for Pipecat Smart Turn v3.2 |
| `cpal-native` | `softwake-audio/cpal-native` | Native ALSA/cpal audio on Linux/BSD (Windows WASAPI and macOS CoreAudio are always enabled) |
| `setup-download` | `ureq/tls`, `softwake-voice/https`, `bzip2`, `flate2`, `tar`, `zip` | Built-in HTTPS model & ORT v1.22.0 download + extraction for `softwaked setup` |
| `xai-s2s` | `softwake-voice/xai-s2s` | Swappable xAI SuperGrok OAuth + `grok-voice-latest` realtime S2S WebSocket backend |
| `local-full` | all of the above | Complete consumer build shipped in Linux and Windows releases |
