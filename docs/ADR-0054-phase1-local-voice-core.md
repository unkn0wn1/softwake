# ADR 0054 - Phase-1 Local Voice Core

- **Status:** Accepted
- **Date:** 2026-12-25
- **Supersedes (for Phase 1):** Multi-profile rooms, connectors, MCP, Telegram, cron/timers, remote companion nodes, and cloud-first S2S glue accumulated in ADRs 0017–0053

## Context

Over 53 ADRs, Softwake accumulated 16 workspace crates, a 6,240-line `softwake-daemon/src/runtime.rs` monolith, subprocess audio playback (`ffplay`/`mpv` + `kill -KILL`), energy-threshold utterance detection, cloud provider/vault plumbing, multi-profile rooms, Telegram/email connectors, MCP bridges, and companion node orchestration.

That breadth undermined the core product experience:
- Subprocess audio playback prevented true full-duplex barge-in and echo cancellation.
- Energy-only utterance gating produced false wakes, mid-sentence cutoffs, and fragile turn-taking.
- Startup and `Sleep` state became entangled with cloud providers, keyring prompts, vault unlock flows, and room/connector polling.
- A single monolithic runtime lock serialized IPC, audio, STT, LLM, and TTS, stalling HUD updates and state transitions.

Before expanding back into tools, connectors, memory, or multi-agent rooms, Softwake must deliver a fast, private, rock-solid local voice loop: **Wake → Conversation → Sleep**.

## Decision

Softwake pivots to a focused **8-crate Phase-1 workspace** strictly scoped to local **Wake → Conversation → Sleep**, delivered across 5 incremental PRs:

1. **8-crate workspace baseline (PR 1 — this ADR):**
   - `softwake-state` — Kept intact. Pure, deterministic `Machine`, `VoiceState` (`Sleep`, `Awake`, `Hibernate`), `Event`, `Effect`, and `CooldownConfig`.
   - `softwake-soul` — Single four-file context pack (`soul.md`, `user.md`, `rules.md`, `glossary.md`) with fail-closed validation and code-owned system prompt assembly. Multi-profile inheritance and room/team configs are removed.
   - `softwake-audio` — Canonical `16_000` Hz mono `i16`, 10 ms (`160` samples) `AudioFrame` boundary. Legacy PipeWire-only and WASAPI stubs are removed.
   - `softwake-wake` — Local wake/sleep/hibernate phrase detection boundary (`WakeDetector`, `PhraseHit`, `SpotDetail`, `KwsThresholds`, feature-gated `sherpa-kws`).
   - `softwake-voice` — Clean `SpeechToText`, `ConversationEngine`, and `TextToSpeech` trait boundaries with CI-safe mocks. Subprocess playback (`ffplay`/`mpv`), `EnergyUtterance`, `BargeDetector`, and cloud xAI glue are removed.
   - `softwake-ipc` — Slimmed newline-delimited JSON protocol over Unix domain sockets (Linux) and localhost TCP port files (Windows): `GetStatus`, `WakeFromUi`, `Sleep`, `Hibernate`, `UiResume`, `SetMicMute`, `ReloadSoul`, and `SubscribeEvents` placeholder.
   - `softwake-daemon` — Minimal `softwaked` skeleton anchored on `softwake-state`, `softwake-soul`, and `softwake-ipc` that **boots strictly into `VoiceState::Sleep` with zero network access**.
   - `softwake-ui` — Minimal Tauri 2 desktop shell (system tray + floating HUD + voice controls) wired exclusively to the slimmed `softwake-ipc` commands.

2. **In-process full-duplex audio & AEC (PR 2):**
   - Cross-platform capture and playback via `cpal` connected by lock-free `ringbuf` queues.
   - Pure-Rust WebRTC Acoustic Echo Cancellation (`aec3`) operating on canonical 10 ms (`160`-sample) 16 kHz mono frames so the assistant can hear wake/barge-in speech while speaking.
   - In-process synthesized earcons for state transitions (no external media-player subprocesses).

3. **Always-on local VAD + tightened KWS (PR 3):**
   - Always-on local Silero VAD gating frames before keyword spotting to cut CPU usage and eliminate idle false wakes.
   - Tightened `sherpa-onnx` keyword spotting for wake, sleep, and hibernate phrases, running strictly on-device with zero network traffic while in `Sleep`.

4. **Modular local `ConversationEngine` (PR 4):**
   - End-of-turn detection via Smart Turn replacing heuristic silence counters.
   - Local STT via Moonshine / Parakeet.
   - Local LLM inference via a managed `llama-server` (`llama.cpp` with Vulkan / Metal / CPU backends), started lazily or kept local-only with zero outbound cloud calls required.
   - Local streaming TTS via Kokoro-82M writing PCM directly into the `softwake-audio` playback ring buffer for low latency and instant barge-in cancellation.

5. **Event-driven actor daemon & push IPC (PR 5):**
   - Replace coarse polling and shared runtime mutexes with an event-driven actor topology (`audio`, `wake`, `conversation`, `state`, `ipc`) communicating over typed channels.
   - Activate `SubscribeEvents` push streaming on `softwake-ipc` so the HUD and tray react immediately to state changes, live transcripts, and assistant replies without polling.

### Deferred Crates

The following 8 platform/assistant crates are removed from the Phase-1 workspace and preserved in git history (`main` at `3719fa1`) for re-introduction once Phase 1 meets latency, reliability, and barge-in quality gates:

- `softwake-connectors`
- `softwake-memory`
- `softwake-node`
- `softwake-policy`
- `softwake-providers`
- `softwake-session`
- `softwake-skills`
- `softwake-tools`

Associated vault/keyring/crypto workspace dependencies (`argon2`, `chacha20poly1305`, `zeroize`, `keyring`) and HTTP/cloud features (`live-http`) are likewise deferred.

## Invariants

- **Zero network in `Sleep`:** Booting `softwaked` lands strictly in `VoiceState::Sleep` and opens no network sockets (aside from Windows localhost IPC loopback).
- **Fail-closed wake:** Entering `VoiceState::Awake` requires a valid four-file soul pack (`soul.md`, `user.md`, `rules.md`, `glossary.md`).
- **Safe hibernate exit:** `UiResume` transitions `Hibernate → Sleep`, never directly to `Awake`.
- **Workspace hygiene:** Rust 2024 edition, `rust-version = "1.85"`, `unsafe_code = "deny"`, and `clippy::pedantic = "warn"` enforced with `-D warnings` in CI across Linux (`ubuntu-latest`) and Windows (`windows-latest`).

## Consequences

- Build times, dependency surface, and cognitive overhead drop sharply, giving PRs 2–5 a clean, CI-green foundation.
- All Phase-1 audio, wake, and conversation modules share one canonical frame geometry (`16_000` Hz mono, 10 ms = `160` samples) and one authoritative state machine (`softwake-state`).
- Assistant capabilities (tools, email, Telegram, MCP, rooms, long-term memory, remote nodes) are intentionally absent during Phase 1 and will be re-architected cleanly on top of the actor daemon in Phase 2+.
