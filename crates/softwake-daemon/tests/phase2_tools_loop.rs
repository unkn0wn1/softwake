//! Deterministic Phase 2 end-to-end integration tests for `softwake-daemon`:
//!
//! 1. **Zero-tools-in-Sleep guarantee:** tool dispatch in `Sleep` and mid-confirmation
//!    `Awake -> Sleep` transitions fail closed immediately (`NotAwake`/`Cancelled`)
//!    and never execute the tool handler.
//! 2. **xAI S2S mock-socket E2E with Tier 1 + Tier 2 tools:**
//!    - `session.update` advertises tools and omits disabled `capture_screen`.
//!    - Tier 1 auto-executes once (deduplicating duplicate `call_id` events) and
//!      sends `function_call_output` + `response.create`.
//!    - Tier 2 (a) timeout (150 ms) fails closed without calling the handler.
//!    - Tier 2 (b) UI `RespondToolConfirm { approved: true }` executes and replies.
//!    - Tier 2 (c) spoken `InputTranscript("confirm")` resolves confirmation, sends
//!      `response.cancel` for the bare utterance, executes, and replies.
//!    - Tier 2 (d) typed `SendTextTurn("confirm")` resolves confirmation cleanly.
//! 3. **Local mode Tier 2 tool calling + spoken `"confirm"` E2E:**
//!    - Spoken utterance during `TurnPhase::Thinking` is captured via
//!      `SetAwaitingConfirmation(true)`, transcribed on the side-channel STT,
//!      resolves `ConfirmationHub`, runs the handler, synthesizes LLM reply, and
//!      speaks TTS PCM without deadlock.
//! 4. **`capture_screen` privacy + flash indicator + `config.json` preservation:**
//!    - Refused when `screen_capture_enabled == false` (0 captures, 0 flashes).
//!    - Enabled live via `SetToolsSettings` without wiping `allowed_apps` or MCP secrets,
//!      preserved across subsequent `SetBargeIn` / `SetPhrases` updates.
//!    - Emits `DaemonEvent::ScreenCaptureIndicator { active: true, .. }` (and `active: false`)
//!      when confirmed and executed.

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use image::{ImageFormat, Rgb, RgbImage};
use serde_json::{Value, json};
use softwake_audio::{
    AudioDuplex, AudioError, AudioPlayback, CapturedFrame, Earcon, FRAME_SAMPLES, MockAudioDuplex,
    PlaybackControl,
};
use softwake_daemon::{
    ActorDaemon, BargeInConfig, LocalEngineAdapter, PersistedCascadedConfig, PersistedOrcaConfig,
    PersistedToolsConfig, PersistedVisionConfig, ProviderKeyStoreConfig, S2sProvider,
    SupervisorConfig, ToolsBackends, load_config_from, serve_with_handle,
};
use softwake_ipc::{
    BargeInSettings, CallError, Client, Command, DaemonEvent, IpcError, Listener, ShellModeWire,
    ToolPolicyOverrideWire, ToolTierWire, ToolsSettings, TurnPhase, VoiceBackend, VoiceState,
    WakePhrasesSettings, connect_stream,
};
use softwake_soul::SoulDir;
use softwake_state::CooldownConfig;
use softwake_tools::{
    AllowedAppConfig, ClipboardBackend, ExecutionContext, LauncherBackend, McpServerConfig,
    McpTransport, MediaAction, OrcaCommandOutput, OrcaCommandRunner, SHELL_TOOL_NAME,
    ScreenCapturer, ShellMode, ToolError, ToolHandler, ToolOutput, ToolPolicyOverride, ToolSpec,
    ToolTier, VisionAnalyzer,
};
use softwake_voice::{
    CancelToken, MockLlm, MockLlmStep, MockStt, MockTts, S2sFrame, S2sSocket, ToolCall,
    VadSilenceConfig, VadSilenceTurnDetector, VoiceError, XAI_S2S_DEFAULT_SPEED,
    XAI_S2S_DEFAULT_VOICE, XAI_S2S_MODEL_DEFAULT, encode_pcm16_base64,
};
use softwake_wake::{
    DefaultPhrases, NullDetector, SleepGate, SleepGateConfig, VadDecision, VadEngine,
};

struct TempWorkspace {
    root: PathBuf,
    soul: PathBuf,
    data: PathBuf,
    socket: PathBuf,
    config_path: PathBuf,
}

impl TempWorkspace {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("softwake-p2-e2e-{tag}-{}-{n}", std::process::id()));
        let soul = root.join("soul");
        let data = root.join("data");
        fs::create_dir_all(&soul).expect("mkdir soul");
        fs::create_dir_all(&data).expect("mkdir data");
        fs::write(soul.join("soul.md"), "You are Softwake.\n").expect("soul.md");
        fs::write(soul.join("user.md"), "Name: Spencer.\n").expect("user.md");
        fs::write(soul.join("rules.md"), "Keep replies concise.\n").expect("rules.md");
        fs::write(soul.join("glossary.md"), "docs -> /tmp/docs\n").expect("glossary.md");
        let socket = root.join("softwaked.sock");
        let config_path = root.join("config.json");
        Self {
            root,
            soul,
            data,
            socket,
            config_path,
        }
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[derive(Clone)]
struct AudioSpy {
    inner: Arc<Mutex<MockAudioDuplex>>,
    captured_frames: Arc<AtomicUsize>,
    enqueued_tts_samples: Arc<AtomicUsize>,
}

impl AudioSpy {
    fn flush_playback(&self) {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .flush();
    }

    fn is_playing(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_playing()
    }

    fn inject_frame(&self, samples: &[f32; FRAME_SAMPLES]) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .inject_capture_frame(samples)
    }

    fn wait_captured_at_least(&self, target: usize) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while self.captured_frames.load(Ordering::Acquire) < target {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for captured_frames >= {target} (got {})",
                self.captured_frames.load(Ordering::Acquire)
            );
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn wait_tts_samples_at_least(&self, target: usize) {
        let deadline = Instant::now() + Duration::from_secs(4);
        while self.enqueued_tts_samples.load(Ordering::Acquire) < target {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for enqueued_tts_samples >= {target} (got {})",
                self.enqueued_tts_samples.load(Ordering::Acquire)
            );
            thread::sleep(Duration::from_millis(2));
        }
    }
}

struct BridgedMockDuplex {
    inner: Arc<Mutex<MockAudioDuplex>>,
    captured_frames: Arc<AtomicUsize>,
    enqueued_tts_samples: Arc<AtomicUsize>,
}

impl BridgedMockDuplex {
    fn new() -> (Self, PlaybackControl, AudioSpy) {
        let mock = MockAudioDuplex::new();
        let ctrl = mock.playback_control();
        let inner = Arc::new(Mutex::new(mock));
        let captured_frames = Arc::new(AtomicUsize::new(0));
        let enqueued_tts_samples = Arc::new(AtomicUsize::new(0));
        let spy = AudioSpy {
            inner: Arc::clone(&inner),
            captured_frames: Arc::clone(&captured_frames),
            enqueued_tts_samples: Arc::clone(&enqueued_tts_samples),
        };
        let duplex = Self {
            inner,
            captured_frames,
            enqueued_tts_samples,
        };
        (duplex, ctrl, spy)
    }
}

impl AudioPlayback for BridgedMockDuplex {
    type Error = AudioError;

    fn enqueue_16k(&mut self, samples: &[f32], generation: u64) -> Result<usize, Self::Error> {
        let n = self
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .enqueue_16k(samples, generation)?;
        self.enqueued_tts_samples.fetch_add(n, Ordering::AcqRel);
        Ok(n)
    }

    fn enqueue_pcm(
        &mut self,
        samples: &[f32],
        sample_rate_hz: u32,
        generation: u64,
    ) -> Result<usize, Self::Error> {
        let n = self
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .enqueue_pcm(samples, sample_rate_hz, generation)?;
        self.enqueued_tts_samples.fetch_add(n, Ordering::AcqRel);
        Ok(n)
    }

    fn flush(&mut self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .flush()
    }

    fn is_playing(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_playing()
    }

    fn generation(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .generation()
    }

    fn play_earcon(&mut self, earcon: Earcon) -> Result<usize, Self::Error> {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .play_earcon(earcon)
    }
}

impl AudioDuplex for BridgedMockDuplex {
    fn start(&mut self) -> Result<(), AudioError> {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .start()
    }

    fn stop(&mut self) -> Result<(), AudioError> {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .stop()
    }

    fn is_running(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_running()
    }

    fn poll_capture_frame(&mut self) -> Result<Option<CapturedFrame>, AudioError> {
        let frame = self
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .poll_capture_frame()?;
        if frame.is_some() {
            self.captured_frames.fetch_add(1, Ordering::AcqRel);
        }
        Ok(frame)
    }

    fn poll_render_reference(&mut self) -> Option<[f32; FRAME_SAMPLES]> {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .poll_render_reference()
    }

    fn dropped_capture_frames(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .dropped_capture_frames()
    }

    fn dropped_render_frames(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .dropped_render_frames()
    }
}

struct ThresholdVad;

impl VadEngine for ThresholdVad {
    fn process_frame(&mut self, samples_f32: &[f32; 160]) -> VadDecision {
        let peak = samples_f32.iter().fold(0.0_f32, |acc, &s| acc.max(s.abs()));
        let is_speech = peak >= 0.05;
        VadDecision {
            is_speech,
            probability: if is_speech { 0.95 } else { 0.02 },
        }
    }

    fn reset(&mut self) {}
}

struct CountingTool {
    name: String,
    tier: ToolTier,
    calls: Arc<AtomicUsize>,
    last_value: Arc<Mutex<Option<String>>>,
}

impl CountingTool {
    fn new(
        name: &str,
        tier: ToolTier,
    ) -> (Arc<Self>, Arc<AtomicUsize>, Arc<Mutex<Option<String>>>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let last_value = Arc::new(Mutex::new(None));
        let tool = Arc::new(Self {
            name: name.to_owned(),
            tier,
            calls: Arc::clone(&calls),
            last_value: Arc::clone(&last_value),
        });
        (tool, calls, last_value)
    }
}

impl ToolHandler for CountingTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.clone(),
            description: format!("Deterministic test tool {}", self.name),
            parameters: json!({
                "type": "object",
                "properties": {
                    "value": { "type": "string" }
                }
            }),
            tier: self.tier,
        }
    }

    fn validate_and_summarize(&self, args: &Value) -> Result<String, ToolError> {
        let val = args
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or("default");
        Ok(format!("Run {} with '{val}'", self.name))
    }

    fn execute(&self, args: &Value, _ctx: &ExecutionContext<'_>) -> Result<ToolOutput, ToolError> {
        let count = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        let val = args
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or("ok")
            .to_owned();
        *self
            .last_value
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(val.clone());
        Ok(ToolOutput::success(
            format!("{}:{val}:{count}", self.name),
            format!("Executed {} ({count})", self.name),
        ))
    }
}

#[derive(Default)]
struct MockS2sState {
    inbound: Mutex<VecDeque<S2sFrame>>,
    sent_frames: Mutex<Vec<String>>,
    connect_calls: AtomicUsize,
}

impl MockS2sState {
    fn push_json(&self, value: &Value) {
        self.inbound
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(S2sFrame::Text(value.to_string()));
    }

    fn sent_json_frames(&self) -> Vec<Value> {
        self.sent_frames
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter_map(|raw| serde_json::from_str::<Value>(raw).ok())
            .collect()
    }

    fn wait_for_sent<F>(&self, label: &str, timeout: Duration, predicate: F) -> Value
    where
        F: Fn(&Value) -> bool,
    {
        let deadline = Instant::now() + timeout;
        loop {
            for frame in self.sent_json_frames() {
                if predicate(&frame) {
                    return frame;
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for sent S2S frame ({label}); saw: {:?}",
                self.sent_json_frames()
            );
            thread::sleep(Duration::from_millis(5));
        }
    }
}

struct MockS2sSocket {
    state: Arc<MockS2sState>,
}

impl S2sSocket for MockS2sSocket {
    fn send_text(&mut self, payload: &str) -> Result<(), VoiceError> {
        self.state
            .sent_frames
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(payload.to_owned());
        Ok(())
    }

    fn try_read_frame(&mut self) -> Result<Option<S2sFrame>, VoiceError> {
        let next = self
            .state
            .inbound
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front();
        if next.is_none() {
            thread::sleep(Duration::from_millis(5));
        }
        Ok(next)
    }

    fn close(self: Box<Self>) {}
}

struct MockS2sProvider {
    state: Arc<MockS2sState>,
}

impl S2sProvider for MockS2sProvider {
    fn is_signed_in(&self) -> bool {
        true
    }

    fn resolve_bearer(&self) -> Result<String, VoiceError> {
        Ok("test-xai-bearer".to_owned())
    }

    fn connect(&self, _bearer: &str, _model: &str) -> Result<Box<dyn S2sSocket>, VoiceError> {
        self.state.connect_calls.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(MockS2sSocket {
            state: Arc::clone(&self.state),
        }))
    }
}

struct SyntheticScreenCapturer {
    png: Vec<u8>,
    calls: Arc<AtomicUsize>,
}

impl SyntheticScreenCapturer {
    fn new() -> (Arc<Self>, Arc<AtomicUsize>) {
        let mut img = RgbImage::new(64, 48);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = Rgb([
                u8::try_from((x * 4) % 256).unwrap_or(0),
                u8::try_from((y * 5) % 256).unwrap_or(0),
                128,
            ]);
        }
        let mut png = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
            .expect("encode synthetic png");
        let calls = Arc::new(AtomicUsize::new(0));
        (
            Arc::new(Self {
                png,
                calls: Arc::clone(&calls),
            }),
            calls,
        )
    }
}

impl ScreenCapturer for SyntheticScreenCapturer {
    fn capture_frame(&self) -> Result<Vec<u8>, ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.png.clone())
    }
}

type RecordedVisionCalls = Arc<Mutex<Vec<(String, String)>>>;

struct RecordingVisionAnalyzer {
    calls: RecordedVisionCalls,
}

impl RecordingVisionAnalyzer {
    fn new() -> (Arc<Self>, RecordedVisionCalls) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        (
            Arc::new(Self {
                calls: Arc::clone(&calls),
            }),
            calls,
        )
    }
}

impl VisionAnalyzer for RecordingVisionAnalyzer {
    fn analyze(&self, question: &str, jpeg_b64: &str, mime: &str) -> Result<String, ToolError> {
        assert!(!jpeg_b64.is_empty(), "vision analyzer received empty image");
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((question.to_owned(), mime.to_owned()));
        Ok(format!("Screen analysis for: {question}"))
    }
}

struct TestIpcServer {
    stop: Arc<AtomicBool>,
    socket: PathBuf,
    thread: Option<thread::JoinHandle<()>>,
}

impl TestIpcServer {
    fn start(socket: PathBuf, daemon: &ActorDaemon) -> Self {
        let listener = Listener::bind(&socket).expect("bind test socket");
        let handle = daemon.handle();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let thread = thread::spawn(move || {
            let _ = serve_with_handle(&listener, &handle, &stop_bg);
        });
        Self {
            stop,
            socket,
            thread: Some(thread),
        }
    }
}

impl Drop for TestIpcServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = connect_stream(&self.socket);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn wait_for_event<F>(
    sub: &mut Client,
    label: &str,
    timeout: Duration,
    seen: &mut Vec<DaemonEvent>,
    predicate: F,
) -> DaemonEvent
where
    F: Fn(&DaemonEvent) -> bool,
{
    let deadline = Instant::now() + timeout;
    sub.set_read_timeout(Some(Duration::from_millis(40)))
        .expect("set_read_timeout");
    while Instant::now() < deadline {
        if let Ok(ev) = sub.read_event() {
            let matched = predicate(&ev);
            seen.push(ev.clone());
            if matched {
                return ev;
            }
        }
    }
    panic!("timed out waiting for event ({label}); saw: {seen:?}");
}

#[test]
#[allow(clippy::too_many_lines)]
fn zero_tools_in_sleep_and_sleep_transition_cancels_pending_confirmation() {
    let ws = TempWorkspace::new("sleep-gate");
    let (duplex, playback_ctrl, _spy) = BridgedMockDuplex::new();
    let sleep_gate = SleepGate::with_config(
        ThresholdVad,
        NullDetector,
        SleepGateConfig {
            hangover_frames: 8,
            ..SleepGateConfig::default()
        },
    );
    let (t1, t1_calls, _) = CountingTool::new("test_read", ToolTier::ReadOnly);
    let (t2, t2_calls, _) = CountingTool::new("test_write", ToolTier::ConfirmRequired);

    let engine = LocalEngineAdapter::new(
        MockStt::with_fixed("noop"),
        MockLlm::with_fixed_deltas(["ok"]),
        MockTts::new(1, 160),
    );
    let sup_cfg = SupervisorConfig {
        soul_dir: SoulDir::new(ws.soul.clone()),
        data_dir: ws.data.clone(),
        llm_endpoint: "http://127.0.0.1:8080".to_owned(),
        cooldowns: CooldownConfig {
            post_wake: Duration::ZERO,
            post_sleep: Duration::ZERO,
        },
        backend: VoiceBackend::Local,
        xai_voice: XAI_S2S_DEFAULT_VOICE.to_owned(),
        xai_speed: XAI_S2S_DEFAULT_SPEED,
        xai_model: XAI_S2S_MODEL_DEFAULT.to_owned(),
        barge_in: BargeInConfig::for_unit_tests(),
        phrases: DefaultPhrases::default(),
        tools: PersistedToolsConfig::default(),
        cascaded: PersistedCascadedConfig::default(),
        key_store: ProviderKeyStoreConfig::default(),
        config_path: Some(ws.config_path.clone()),
    };

    let backends = ToolsBackends {
        extra_tools: vec![t1, t2],
        confirm_timeout_override: Some(Duration::from_secs(5)),
        ..ToolsBackends::default()
    };

    let daemon = ActorDaemon::spawn_with_tools(
        sup_cfg,
        duplex,
        playback_ctrl,
        sleep_gate,
        VadSilenceTurnDetector::new(VadSilenceConfig {
            silence_threshold_ms: 80,
            max_utterance_ms: 15_000,
            min_utterance_ms: 150,
        }),
        engine,
        None,
        Arc::new(MockS2sProvider {
            state: Arc::new(MockS2sState::default()),
        }),
        Arc::new(|_, _| Ok(None)),
        backends,
    );
    let _ipc = TestIpcServer::start(ws.socket.clone(), &daemon);

    let mut sub = Client::connect(&ws.socket).expect("sub connect");
    sub.subscribe_events().expect("subscribe");
    let mut ctl = Client::connect(&ws.socket).expect("ctl connect");
    let mut seen = Vec::new();

    // 1. In Sleep at boot: both Tier 1 and Tier 2 refuse immediately with NotAwake.
    let status = ctl.call(Command::GetStatus).expect("status");
    assert_eq!(status.state, VoiceState::Sleep);
    let rt = daemon.tools_runtime();
    assert!(!rt.is_awake());
    assert_eq!(rt.tool_specs(), Vec::new());

    let cancel = CancelToken::new();
    assert_eq!(
        rt.execute_checked("sleep-1", "test_read", "{}", &cancel),
        Err(ToolError::NotAwake)
    );
    assert_eq!(
        rt.execute_checked("sleep-2", "test_write", "{}", &cancel),
        Err(ToolError::NotAwake)
    );
    assert_eq!(t1_calls.load(Ordering::SeqCst), 0);
    assert_eq!(t2_calls.load(Ordering::SeqCst), 0);

    // 2. Wake -> start Tier 2 confirmation -> transition Awake -> Sleep mid-confirmation.
    let awake_status = ctl.call(Command::WakeFromUi).expect("wake");
    assert_eq!(awake_status.state, VoiceState::Awake);
    assert!(rt.is_awake());

    let rt_bg = Arc::clone(&rt);
    let tool_thread = thread::spawn(move || {
        let cancel = CancelToken::new();
        rt_bg.execute_checked(
            "mid-sleep-call",
            "test_write",
            r#"{"value":"nope"}"#,
            &cancel,
        )
    });

    wait_for_event(
        &mut sub,
        "ToolConfirmRequested",
        Duration::from_secs(2),
        &mut seen,
        |ev| matches!(ev, DaemonEvent::ToolConfirmRequested { call_id, .. } if call_id == "mid-sleep-call"),
    );

    let sleep_status = ctl.call(Command::Sleep).expect("sleep mid-confirm");
    assert_eq!(sleep_status.state, VoiceState::Sleep);
    assert!(sleep_status.pending_confirm.is_none());
    assert!(!rt.is_awake());

    let result = tool_thread.join().expect("join tool thread");
    assert!(
        matches!(result, Err(ToolError::NotAwake | ToolError::Cancelled)),
        "expected NotAwake/Cancelled on Sleep mid-confirmation, got {result:?}"
    );
    assert_eq!(t2_calls.load(Ordering::SeqCst), 0);

    wait_for_event(
        &mut sub,
        "ToolConfirmResolved(cancelled)",
        Duration::from_secs(2),
        &mut seen,
        |ev| {
            matches!(
                ev,
                DaemonEvent::ToolConfirmResolved {
                    call_id,
                    approved: false,
                    ..
                } if call_id == "mid-sleep-call"
            )
        },
    );

    // 3. Subsequent tool call in Sleep fails closed again.
    assert_eq!(
        rt.execute_checked("after-sleep", "test_read", "{}", &cancel),
        Err(ToolError::NotAwake)
    );
    assert_eq!(t1_calls.load(Ordering::SeqCst), 0);
    daemon.shutdown();
}

#[test]
#[allow(clippy::too_many_lines)]
fn xai_s2s_tier1_auto_dedup_and_tier2_ui_spoken_and_typed_confirmations() {
    let ws = TempWorkspace::new("s2s-tools");
    let (duplex, playback_ctrl, _spy) = BridgedMockDuplex::new();
    let sleep_gate = SleepGate::new(ThresholdVad, NullDetector);
    let (t1, t1_calls, _) = CountingTool::new("test_read", ToolTier::ReadOnly);
    let (t2, t2_calls, t2_last) = CountingTool::new("test_write", ToolTier::ConfirmRequired);
    let s2s_state = Arc::new(MockS2sState::default());

    let sup_cfg = SupervisorConfig {
        soul_dir: SoulDir::new(ws.soul.clone()),
        data_dir: ws.data.clone(),
        llm_endpoint: "http://127.0.0.1:8080".to_owned(),
        cooldowns: CooldownConfig {
            post_wake: Duration::ZERO,
            post_sleep: Duration::ZERO,
        },
        backend: VoiceBackend::XaiS2s,
        xai_voice: XAI_S2S_DEFAULT_VOICE.to_owned(),
        xai_speed: XAI_S2S_DEFAULT_SPEED,
        xai_model: XAI_S2S_MODEL_DEFAULT.to_owned(),
        barge_in: BargeInConfig::for_unit_tests(),
        phrases: DefaultPhrases::default(),
        tools: PersistedToolsConfig::default(),
        cascaded: PersistedCascadedConfig::default(),
        key_store: ProviderKeyStoreConfig::default(),
        config_path: Some(ws.config_path.clone()),
    };

    let daemon = ActorDaemon::spawn_with_tools(
        sup_cfg,
        duplex,
        playback_ctrl,
        sleep_gate,
        VadSilenceTurnDetector::default(),
        LocalEngineAdapter::new(
            MockStt::with_fixed("unused"),
            MockLlm::with_fixed_deltas(["unused"]),
            MockTts::new(1, 160),
        ),
        None,
        Arc::new(MockS2sProvider {
            state: Arc::clone(&s2s_state),
        }),
        Arc::new(|_, _| Ok(None)),
        ToolsBackends {
            extra_tools: vec![t1, t2],
            confirm_timeout_override: Some(Duration::from_secs(5)),
            ..ToolsBackends::default()
        },
    );
    let _ipc = TestIpcServer::start(ws.socket.clone(), &daemon);

    let mut sub = Client::connect(&ws.socket).expect("sub connect");
    sub.subscribe_events().expect("subscribe");
    let mut ctl = Client::connect(&ws.socket).expect("ctl connect");
    let mut seen = Vec::new();

    ctl.call(Command::WakeFromUi).expect("wake s2s");

    // Verify session.update includes tools & omits disabled capture_screen.
    let session_update = s2s_state.wait_for_sent("session.update", Duration::from_secs(2), |f| {
        f["type"] == "session.update"
    });
    let tools_arr = session_update["session"]["tools"]
        .as_array()
        .expect("session.update tools array");
    let names: Vec<&str> = tools_arr
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(names.contains(&"test_read"), "missing test_read: {names:?}");
    assert!(
        names.contains(&"test_write"),
        "missing test_write: {names:?}"
    );
    assert!(
        !names.contains(&"capture_screen"),
        "capture_screen must be omitted when screen_capture_enabled == false"
    );
    assert_eq!(session_update["session"]["tool_choice"], "auto");

    // 1. Tier 1 auto-executes ONCE even if xAI sends both function_call_arguments.done and output_item.done.
    s2s_state.push_json(&json!({
        "type": "response.function_call_arguments.done",
        "call_id": "call-t1",
        "name": "test_read",
        "arguments": "{\"value\":\"ping\"}"
    }));
    s2s_state.push_json(&json!({
        "type": "response.output_item.done",
        "item": {
            "type": "function_call",
            "status": "completed",
            "call_id": "call-t1",
            "name": "test_read",
            "arguments": "{\"value\":\"ping\"}"
        }
    }));

    let t1_out = s2s_state.wait_for_sent("t1 output", Duration::from_secs(2), |f| {
        f["type"] == "conversation.item.create"
            && f["item"]["type"] == "function_call_output"
            && f["item"]["call_id"] == "call-t1"
    });
    assert_eq!(t1_out["item"]["output"], "test_read:ping:1");
    assert_eq!(t1_calls.load(Ordering::SeqCst), 1);

    wait_for_event(
        &mut sub,
        "ToolExecutionStarted(t1)",
        Duration::from_secs(2),
        &mut seen,
        |ev| {
            matches!(
                ev,
                DaemonEvent::ToolExecutionStarted {
                    call_id,
                    tool_name,
                    tier: ToolTierWire::ReadOnly,
                    ..
                } if call_id == "call-t1" && tool_name == "test_read"
            )
        },
    );
    wait_for_event(
        &mut sub,
        "ToolExecutionFinished(t1)",
        Duration::from_secs(2),
        &mut seen,
        |ev| {
            matches!(
                ev,
                DaemonEvent::ToolExecutionFinished {
                    call_id,
                    ok: true,
                    ..
                } if call_id == "call-t1"
            )
        },
    );

    // 2. Tier 2 (b): UI RespondToolConfirm { approved: true }.
    s2s_state.push_json(&json!({
        "type": "response.function_call_arguments.done",
        "call_id": "call-t2-ui",
        "name": "test_write",
        "arguments": "{\"value\":\"from-ui\"}"
    }));

    wait_for_event(
        &mut sub,
        "ToolConfirmRequested(ui)",
        Duration::from_secs(2),
        &mut seen,
        |ev| matches!(ev, DaemonEvent::ToolConfirmRequested { call_id, tool_name, .. } if call_id == "call-t2-ui" && tool_name == "test_write"),
    );
    let pending_st = ctl.call(Command::GetStatus).expect("status during pending");
    assert_eq!(
        pending_st
            .pending_confirm
            .as_ref()
            .map(|p| p.call_id.as_str()),
        Some("call-t2-ui")
    );
    assert_eq!(t2_calls.load(Ordering::SeqCst), 0);

    ctl.respond_tool_confirm("call-t2-ui", true)
        .expect("approve via UI IPC");

    wait_for_event(
        &mut sub,
        "ToolConfirmResolved(ui)",
        Duration::from_secs(2),
        &mut seen,
        |ev| {
            matches!(
                ev,
                DaemonEvent::ToolConfirmResolved {
                    call_id,
                    approved: true,
                    reason
                } if call_id == "call-t2-ui" && reason == "approved"
            )
        },
    );
    let t2_ui_out = s2s_state.wait_for_sent("t2 ui output", Duration::from_secs(2), |f| {
        f["type"] == "conversation.item.create"
            && f["item"]["type"] == "function_call_output"
            && f["item"]["call_id"] == "call-t2-ui"
    });
    assert_eq!(t2_ui_out["item"]["output"], "test_write:from-ui:1");
    assert_eq!(t2_calls.load(Ordering::SeqCst), 1);

    // 3. Tier 2 (c): Spoken InputTranscript("confirm") -> resolves + sends response.cancel + executes + replies.
    let cancel_count_before = s2s_state
        .sent_json_frames()
        .iter()
        .filter(|f| f["type"] == "response.cancel")
        .count();

    s2s_state.push_json(&json!({
        "type": "response.function_call_arguments.done",
        "call_id": "call-t2-voice",
        "name": "test_write",
        "arguments": "{\"value\":\"from-voice\"}"
    }));
    wait_for_event(
        &mut sub,
        "ToolConfirmRequested(voice)",
        Duration::from_secs(2),
        &mut seen,
        |ev| matches!(ev, DaemonEvent::ToolConfirmRequested { call_id, .. } if call_id == "call-t2-voice"),
    );
    assert_eq!(t2_calls.load(Ordering::SeqCst), 1);

    // Simulate user speaking "confirm" over xAI realtime input transcription.
    s2s_state.push_json(&json!({
        "type": "conversation.item.input_audio_transcription.completed",
        "transcript": "confirm"
    }));

    wait_for_event(
        &mut sub,
        "ToolConfirmResolved(voice)",
        Duration::from_secs(2),
        &mut seen,
        |ev| {
            matches!(
                ev,
                DaemonEvent::ToolConfirmResolved {
                    call_id,
                    approved: true,
                    reason
                } if call_id == "call-t2-voice" && reason == "approved"
            )
        },
    );
    let t2_voice_out = s2s_state.wait_for_sent("t2 voice output", Duration::from_secs(2), |f| {
        f["type"] == "conversation.item.create"
            && f["item"]["type"] == "function_call_output"
            && f["item"]["call_id"] == "call-t2-voice"
    });
    assert_eq!(t2_voice_out["item"]["output"], "test_write:from-voice:2");
    assert_eq!(t2_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        t2_last
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_deref(),
        Some("from-voice")
    );

    let sent = s2s_state.sent_json_frames();
    let cancel_count_after = sent
        .iter()
        .filter(|f| f["type"] == "response.cancel")
        .count();
    assert!(
        cancel_count_after > cancel_count_before,
        "spoken confirmation in S2S mode must send response.cancel to suppress stray reply"
    );
    let response_create_count = sent
        .iter()
        .filter(|f| f["type"] == "response.create")
        .count();
    assert!(
        response_create_count >= 3,
        "expected response.create after each function_call_output, saw {response_create_count}"
    );

    // 4. Tier 2 (d): Typed SendTextTurn("confirm") resolves confirmation without starting a new text turn.
    s2s_state.push_json(&json!({
        "type": "response.function_call_arguments.done",
        "call_id": "call-t2-typed",
        "name": "test_write",
        "arguments": "{\"value\":\"from-typed\"}"
    }));
    wait_for_event(
        &mut sub,
        "ToolConfirmRequested(typed)",
        Duration::from_secs(2),
        &mut seen,
        |ev| matches!(ev, DaemonEvent::ToolConfirmRequested { call_id, .. } if call_id == "call-t2-typed"),
    );

    ctl.send_text_turn("confirm").expect("typed confirm");
    let t2_typed_out = s2s_state.wait_for_sent("t2 typed output", Duration::from_secs(2), |f| {
        f["type"] == "conversation.item.create"
            && f["item"]["type"] == "function_call_output"
            && f["item"]["call_id"] == "call-t2-typed"
    });
    assert_eq!(t2_typed_out["item"]["output"], "test_write:from-typed:3");
    // Ensure "confirm" was NOT forwarded as a user message item to Grok.
    assert!(
        !s2s_state.sent_json_frames().iter().any(|f| {
            f["type"] == "conversation.item.create"
                && f["item"]["type"] == "message"
                && f["item"]["content"][0]["text"] == "confirm"
        }),
        "typed confirmation must not be forwarded as a new user LLM turn"
    );

    daemon.shutdown();
}

#[test]
fn xai_s2s_tier2_timeout_fails_closed_and_returns_error_output() {
    let ws = TempWorkspace::new("s2s-timeout");
    let (duplex, playback_ctrl, _spy) = BridgedMockDuplex::new();
    let sleep_gate = SleepGate::new(ThresholdVad, NullDetector);
    let (t2, t2_calls, _) = CountingTool::new("test_write", ToolTier::ConfirmRequired);
    let s2s_state = Arc::new(MockS2sState::default());

    let sup_cfg = SupervisorConfig {
        soul_dir: SoulDir::new(ws.soul.clone()),
        data_dir: ws.data.clone(),
        llm_endpoint: "http://127.0.0.1:8080".to_owned(),
        cooldowns: CooldownConfig::default(),
        backend: VoiceBackend::XaiS2s,
        xai_voice: XAI_S2S_DEFAULT_VOICE.to_owned(),
        xai_speed: XAI_S2S_DEFAULT_SPEED,
        xai_model: XAI_S2S_MODEL_DEFAULT.to_owned(),
        barge_in: BargeInConfig::for_unit_tests(),
        phrases: DefaultPhrases::default(),
        tools: PersistedToolsConfig::default(),
        cascaded: PersistedCascadedConfig::default(),
        key_store: ProviderKeyStoreConfig::default(),
        config_path: None,
    };

    let daemon = ActorDaemon::spawn_with_tools(
        sup_cfg,
        duplex,
        playback_ctrl,
        sleep_gate,
        VadSilenceTurnDetector::default(),
        LocalEngineAdapter::new(
            MockStt::with_fixed("unused"),
            MockLlm::with_fixed_deltas(["unused"]),
            MockTts::new(1, 160),
        ),
        None,
        Arc::new(MockS2sProvider {
            state: Arc::clone(&s2s_state),
        }),
        Arc::new(|_, _| Ok(None)),
        ToolsBackends {
            extra_tools: vec![t2],
            confirm_timeout_override: Some(Duration::from_millis(150)),
            ..ToolsBackends::default()
        },
    );
    let _ipc = TestIpcServer::start(ws.socket.clone(), &daemon);

    let mut sub = Client::connect(&ws.socket).expect("sub connect");
    sub.subscribe_events().expect("subscribe");
    let mut ctl = Client::connect(&ws.socket).expect("ctl connect");
    let mut seen = Vec::new();

    ctl.call(Command::WakeFromUi).expect("wake");
    s2s_state.wait_for_sent("session.update", Duration::from_secs(2), |f| {
        f["type"] == "session.update"
    });

    s2s_state.push_json(&json!({
        "type": "response.function_call_arguments.done",
        "call_id": "call-timeout-150",
        "name": "test_write",
        "arguments": "{\"value\":\"never\"}"
    }));

    wait_for_event(
        &mut sub,
        "ToolConfirmRequested(timeout)",
        Duration::from_secs(2),
        &mut seen,
        |ev| matches!(ev, DaemonEvent::ToolConfirmRequested { call_id, .. } if call_id == "call-timeout-150"),
    );
    wait_for_event(
        &mut sub,
        "ToolConfirmResolved(timeout)",
        Duration::from_secs(2),
        &mut seen,
        |ev| {
            matches!(
                ev,
                DaemonEvent::ToolConfirmResolved {
                    call_id,
                    approved: false,
                    reason
                } if call_id == "call-timeout-150" && reason == "timed_out"
            )
        },
    );

    let out_frame = s2s_state.wait_for_sent("timeout output", Duration::from_secs(2), |f| {
        f["type"] == "conversation.item.create"
            && f["item"]["type"] == "function_call_output"
            && f["item"]["call_id"] == "call-timeout-150"
    });
    assert!(
        out_frame["item"]["output"]
            .as_str()
            .unwrap_or("")
            .contains("timed out"),
        "expected timeout error output, got {out_frame}"
    );
    assert_eq!(
        t2_calls.load(Ordering::SeqCst),
        0,
        "timed out Tier 2 handler must NEVER execute"
    );

    daemon.shutdown();
}

#[test]
#[allow(clippy::too_many_lines)]
fn local_mode_tier2_tool_calling_and_spoken_confirm_e2e() {
    let ws = TempWorkspace::new("local-spoken-confirm");
    let (duplex, playback_ctrl, spy) = BridgedMockDuplex::new();
    let sleep_gate = SleepGate::with_config(
        ThresholdVad,
        NullDetector,
        SleepGateConfig {
            hangover_frames: 8,
            ..SleepGateConfig::default()
        },
    );
    let (t2, t2_calls, t2_last) = CountingTool::new("test_write", ToolTier::ConfirmRequired);

    // Utterance 1 -> initial user request; Utterance 2 (during Thinking/confirmation) -> "confirm".
    let stt = MockStt::from_transcripts(["please run write tool", "confirm"]);
    let llm = MockLlm::from_steps(vec![
        MockLlmStep::tool_calls(
            Vec::<String>::new(),
            vec![ToolCall {
                id: "local-call-1".to_owned(),
                name: "test_write".to_owned(),
                arguments: r#"{"value":"spoken-ok"}"#.to_owned(),
            }],
        ),
        MockLlmStep::text(vec![
            "All done, ".to_owned(),
            "I ran the write tool.".to_owned(),
        ]),
    ]);
    let tts = MockTts::new(2, 160);
    let engine = LocalEngineAdapter::new(stt, llm, tts);

    let sup_cfg = SupervisorConfig {
        soul_dir: SoulDir::new(ws.soul.clone()),
        data_dir: ws.data.clone(),
        llm_endpoint: "http://127.0.0.1:8080".to_owned(),
        cooldowns: CooldownConfig::default(),
        backend: VoiceBackend::Local,
        xai_voice: XAI_S2S_DEFAULT_VOICE.to_owned(),
        xai_speed: XAI_S2S_DEFAULT_SPEED,
        xai_model: XAI_S2S_MODEL_DEFAULT.to_owned(),
        barge_in: BargeInConfig::for_unit_tests(),
        phrases: DefaultPhrases::default(),
        tools: PersistedToolsConfig::default(),
        cascaded: PersistedCascadedConfig::default(),
        key_store: ProviderKeyStoreConfig::default(),
        config_path: None,
    };

    let daemon = ActorDaemon::spawn_with_tools(
        sup_cfg,
        duplex,
        playback_ctrl,
        sleep_gate,
        VadSilenceTurnDetector::new(VadSilenceConfig {
            silence_threshold_ms: 80,
            max_utterance_ms: 15_000,
            min_utterance_ms: 150,
        }),
        engine,
        None,
        Arc::new(MockS2sProvider {
            state: Arc::new(MockS2sState::default()),
        }),
        Arc::new(|_, _| Ok(None)),
        ToolsBackends {
            extra_tools: vec![t2],
            confirm_timeout_override: Some(Duration::from_secs(5)),
            ..ToolsBackends::default()
        },
    );
    let _ipc = TestIpcServer::start(ws.socket.clone(), &daemon);

    let mut sub = Client::connect(&ws.socket).expect("sub connect");
    sub.subscribe_events().expect("subscribe");
    let mut ctl = Client::connect(&ws.socket).expect("ctl connect");
    let mut seen = Vec::new();

    ctl.call(Command::WakeFromUi).expect("wake");

    let mut speech_frame = [0.0_f32; FRAME_SAMPLES];
    for (i, sample) in speech_frame.iter_mut().enumerate() {
        #[allow(
            clippy::cast_precision_loss,
            reason = "small frame index for synthetic 440 Hz test tone"
        )]
        let t = i as f32 / 16_000.0;
        *sample = (2.0 * std::f32::consts::PI * 440.0 * t).sin() * 0.35;
    }
    let silence_frame = [0.0_f32; FRAME_SAMPLES];

    // Inject Utterance 1: 20 frames speech (200 ms) + 12 frames silence (120 ms).
    for _ in 0..20 {
        assert!(spy.inject_frame(&speech_frame));
    }
    for _ in 0..12 {
        assert!(spy.inject_frame(&silence_frame));
    }
    spy.wait_captured_at_least(32);

    // Wait for Tier 2 ToolConfirmRequested while worker is blocked in ConfirmationHub.
    wait_for_event(
        &mut sub,
        "ToolConfirmRequested(local)",
        Duration::from_secs(3),
        &mut seen,
        |ev| matches!(ev, DaemonEvent::ToolConfirmRequested { call_id, tool_name, .. } if call_id == "local-call-1" && tool_name == "test_write"),
    );
    assert_eq!(t2_calls.load(Ordering::SeqCst), 0);

    // Give audio_loop a tiny moment to process AudioControl::SetAwaitingConfirmation(true).
    thread::sleep(Duration::from_millis(25));

    // Inject Utterance 2 ("confirm"): 20 frames speech + 12 frames silence while TurnPhase::Thinking.
    for _ in 0..20 {
        assert!(spy.inject_frame(&speech_frame));
    }
    for _ in 0..12 {
        assert!(spy.inject_frame(&silence_frame));
    }
    spy.wait_captured_at_least(64);

    // Spoken "confirm" must resolve confirmation, execute tool, synthesize reply, and speak TTS PCM.
    wait_for_event(
        &mut sub,
        "ToolConfirmResolved(local)",
        Duration::from_secs(3),
        &mut seen,
        |ev| {
            matches!(
                ev,
                DaemonEvent::ToolConfirmResolved {
                    call_id,
                    approved: true,
                    reason
                } if call_id == "local-call-1" && reason == "approved"
            )
        },
    );
    wait_for_event(
        &mut sub,
        "ToolExecutionFinished(local)",
        Duration::from_secs(3),
        &mut seen,
        |ev| {
            matches!(
                ev,
                DaemonEvent::ToolExecutionFinished {
                    call_id,
                    ok: true,
                    ..
                } if call_id == "local-call-1"
            )
        },
    );
    let completed = wait_for_event(
        &mut sub,
        "TurnCompleted(local)",
        Duration::from_secs(3),
        &mut seen,
        |ev| matches!(ev, DaemonEvent::TurnCompleted { .. }),
    );
    assert_eq!(
        completed,
        DaemonEvent::TurnCompleted {
            reply: "All done, I ran the write tool.".to_owned(),
        }
    );

    assert_eq!(t2_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        t2_last
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_deref(),
        Some("spoken-ok")
    );
    spy.wait_tts_samples_at_least(160);

    daemon.shutdown();
}

#[test]
#[allow(clippy::too_many_lines)]
fn capture_screen_privacy_gate_flash_indicator_and_config_preservation() {
    let ws = TempWorkspace::new("screen-capture");
    let (duplex, playback_ctrl, _spy) = BridgedMockDuplex::new();
    let sleep_gate = SleepGate::new(ThresholdVad, NullDetector);
    let (capturer, capture_calls) = SyntheticScreenCapturer::new();
    let (analyzer, vision_calls) = RecordingVisionAnalyzer::new();

    // Seed tools config with allowed_apps and an MCP server containing secret env vars,
    // while screen_capture_enabled starts strictly false (privacy default).
    let initial_tools = PersistedToolsConfig {
        enabled: true,
        confirm_timeout_secs: 20,
        max_tool_steps: 4,
        screen_capture_enabled: false,
        orca: PersistedOrcaConfig {
            enabled: true,
            binary: Some("/custom/bin/orca".to_owned()),
            environment: Some("dev".to_owned()),
        },
        allowed_apps: vec![AllowedAppConfig {
            alias: "editor".to_owned(),
            binary: "/usr/bin/code".to_owned(),
            args: vec!["--reuse-window".to_owned()],
        }],
        mcp_servers: vec![McpServerConfig {
            id: "secret-mcp".to_owned(),
            enabled: false,
            transport: McpTransport::Stdio {
                command: "/usr/bin/mcp-secret".to_owned(),
                args: vec!["--serve".to_owned()],
                env: BTreeMap::from([("API_KEY".to_owned(), "super-secret-value".to_owned())]),
            },
            default_tier: ToolTier::ConfirmRequired,
            tool_tiers: BTreeMap::new(),
        }],
        vision: PersistedVisionConfig::default(),
        ..PersistedToolsConfig::default()
    };

    let sup_cfg = SupervisorConfig {
        soul_dir: SoulDir::new(ws.soul.clone()),
        data_dir: ws.data.clone(),
        llm_endpoint: "http://127.0.0.1:8080".to_owned(),
        cooldowns: CooldownConfig::default(),
        backend: VoiceBackend::Local,
        xai_voice: XAI_S2S_DEFAULT_VOICE.to_owned(),
        xai_speed: XAI_S2S_DEFAULT_SPEED,
        xai_model: XAI_S2S_MODEL_DEFAULT.to_owned(),
        barge_in: BargeInConfig::for_unit_tests(),
        phrases: DefaultPhrases::default(),
        tools: initial_tools.clone(),
        cascaded: PersistedCascadedConfig::default(),
        key_store: ProviderKeyStoreConfig::default(),
        config_path: Some(ws.config_path.clone()),
    };

    let daemon = ActorDaemon::spawn_with_tools(
        sup_cfg,
        duplex,
        playback_ctrl,
        sleep_gate,
        VadSilenceTurnDetector::default(),
        LocalEngineAdapter::new(
            MockStt::with_fixed("noop"),
            MockLlm::with_fixed_deltas(["ok"]),
            MockTts::new(1, 160),
        ),
        None,
        Arc::new(MockS2sProvider {
            state: Arc::new(MockS2sState::default()),
        }),
        Arc::new(|_, _| Ok(None)),
        ToolsBackends {
            screen_capturer: capturer,
            vision_analyzer_override: Some(analyzer),
            confirm_timeout_override: Some(Duration::from_secs(5)),
            ..ToolsBackends::default()
        },
    );
    let _ipc = TestIpcServer::start(ws.socket.clone(), &daemon);

    let mut sub = Client::connect(&ws.socket).expect("sub connect");
    sub.subscribe_events().expect("subscribe");
    let mut ctl = Client::connect(&ws.socket).expect("ctl connect");
    let mut seen = Vec::new();

    ctl.call(Command::WakeFromUi).expect("wake");

    // 1. When screen_capture_enabled == false: capture_screen fails cleanly without touching capturer or flashing.
    let rt = daemon.tools_runtime();
    let cancel = CancelToken::new();
    let disabled_err = rt
        .execute_checked(
            "cap-disabled",
            "capture_screen",
            r#"{"question":"What is on screen?"}"#,
            &cancel,
        )
        .expect_err("capture_screen must fail when disabled");
    assert!(matches!(disabled_err, ToolError::Disabled(_)));
    assert_eq!(capture_calls.load(Ordering::SeqCst), 0);
    assert!(
        vision_calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    );

    // 2. Enable screen_capture_enabled via SetToolsSettings and verify persistence preserves allowed_apps + MCP secrets.
    let mut next_tools: ToolsSettings = ctl
        .call(Command::GetStatus)
        .expect("status")
        .tools
        .expect("tools settings");
    assert!(!next_tools.screen_capture_enabled);
    next_tools.screen_capture_enabled = true;
    next_tools.confirm_timeout_secs = 25;

    let updated = ctl
        .set_tools_settings(next_tools.clone())
        .expect("set_tools_settings");
    assert!(updated.tools.expect("tools").screen_capture_enabled);
    wait_for_event(
        &mut sub,
        "ToolsSettingsChanged",
        Duration::from_secs(2),
        &mut seen,
        |ev| matches!(ev, DaemonEvent::ToolsSettingsChanged { tools } if tools.screen_capture_enabled),
    );

    // 3. Updating barge_in and phrases MUST NOT wipe tools config in config.json!
    ctl.set_barge_in(BargeInSettings {
        enabled: true,
        hold_ms: 260,
        min_rms: 0.02,
        vad_threshold: 0.7,
        aec_delay_ms: Some(30),
    })
    .expect("set_barge_in");
    ctl.set_phrases(WakePhrasesSettings {
        wake: vec!["hey nova".to_owned()],
        sleep: vec!["nova sleep".to_owned()],
        hibernate: vec![],
    })
    .expect("set_phrases");

    let on_disk = load_config_from(&ws.config_path).expect("load persisted config.json");
    assert!(on_disk.tools.screen_capture_enabled);
    assert_eq!(on_disk.tools.confirm_timeout_secs, 25);
    assert_eq!(
        on_disk.tools.orca.binary.as_deref(),
        Some("/custom/bin/orca")
    );
    assert_eq!(on_disk.tools.allowed_apps, initial_tools.allowed_apps);
    assert_eq!(on_disk.tools.mcp_servers, initial_tools.mcp_servers);

    // 4. Now execute capture_screen, confirm via UI IPC, and verify ScreenCaptureIndicator flash + vision analysis.
    let rt_bg = Arc::clone(&rt);
    let cap_thread = thread::spawn(move || {
        let cancel = CancelToken::new();
        rt_bg.execute_checked(
            "cap-live-1",
            "capture_screen",
            r#"{"question":"What error is shown?"}"#,
            &cancel,
        )
    });

    wait_for_event(
        &mut sub,
        "ToolConfirmRequested(capture)",
        Duration::from_secs(2),
        &mut seen,
        |ev| matches!(ev, DaemonEvent::ToolConfirmRequested { call_id, tool_name, .. } if call_id == "cap-live-1" && tool_name == "capture_screen"),
    );
    ctl.respond_tool_confirm("cap-live-1", true)
        .expect("approve capture_screen");

    let cap_out = cap_thread
        .join()
        .expect("join capture thread")
        .expect("capture_screen succeeds");
    assert!(cap_out.ok);
    assert_eq!(cap_out.content, "Screen analysis for: What error is shown?");
    assert_eq!(capture_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        *vision_calls.lock().unwrap_or_else(PoisonError::into_inner),
        vec![("What error is shown?".to_owned(), "image/jpeg".to_owned())]
    );

    wait_for_event(
        &mut sub,
        "ScreenCaptureIndicator(active=true)",
        Duration::from_secs(2),
        &mut seen,
        |ev| matches!(ev, DaemonEvent::ScreenCaptureIndicator { active: true, .. }),
    );
    wait_for_event(
        &mut sub,
        "ScreenCaptureIndicator(active=false)",
        Duration::from_secs(2),
        &mut seen,
        |ev| {
            matches!(
                ev,
                DaemonEvent::ScreenCaptureIndicator { active: false, .. }
            )
        },
    );

    daemon.shutdown();
}

struct MockClipboard {
    text: String,
    writes: Arc<AtomicUsize>,
}

impl MockClipboard {
    fn new(text: &str) -> (Arc<Self>, Arc<AtomicUsize>) {
        let writes = Arc::new(AtomicUsize::new(0));
        (
            Arc::new(Self {
                text: text.to_owned(),
                writes: Arc::clone(&writes),
            }),
            writes,
        )
    }
}

impl ClipboardBackend for MockClipboard {
    fn read(&self) -> Result<String, ToolError> {
        Ok(self.text.clone())
    }

    fn write(&self, _text: &str) -> Result<(), ToolError> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

struct MockOrcaRunner {
    calls: Arc<AtomicUsize>,
}

impl MockOrcaRunner {
    fn new() -> (Arc<Self>, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        (
            Arc::new(Self {
                calls: Arc::clone(&calls),
            }),
            calls,
        )
    }
}

impl OrcaCommandRunner for MockOrcaRunner {
    fn run(
        &self,
        _binary: &str,
        _args: &[String],
        _stdin_data: Option<&[u8]>,
        _timeout: Duration,
    ) -> Result<OrcaCommandOutput, ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(OrcaCommandOutput {
            exit_code: 0,
            stdout: "orca ok\n".to_owned(),
            stderr: String::new(),
        })
    }
}

struct MockLauncher {
    urls: Arc<Mutex<Vec<String>>>,
}

impl MockLauncher {
    fn new() -> (Arc<Self>, Arc<Mutex<Vec<String>>>) {
        let urls = Arc::new(Mutex::new(Vec::new()));
        (
            Arc::new(Self {
                urls: Arc::clone(&urls),
            }),
            urls,
        )
    }
}

impl LauncherBackend for MockLauncher {
    fn open_url(&self, url: &str) -> Result<(), ToolError> {
        self.urls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(url.to_owned());
        Ok(())
    }

    fn launch_app(&self, _binary: &str, _args: &[String]) -> Result<(), ToolError> {
        Ok(())
    }

    fn media_control(&self, action: MediaAction) -> Result<String, ToolError> {
        Ok(format!("media:{action:?}"))
    }
}

fn echo_shell_cmd(token: &str) -> String {
    format!("echo {token}")
}

fn sleep_30_shell_cmd() -> &'static str {
    #[cfg(windows)]
    {
        "Start-Sleep -Seconds 30"
    }
    #[cfg(not(windows))]
    {
        "sleep 30"
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn inline_always_allow_persists_override_auto_runs_second_call_and_rejects_run_shell() {
    let ws = TempWorkspace::new("always-allow");
    let (duplex, playback_ctrl, _spy) = BridgedMockDuplex::new();
    let sleep_gate = SleepGate::new(ThresholdVad, NullDetector);
    let (t2, t2_calls, _) = CountingTool::new("test_write", ToolTier::ConfirmRequired);
    let s2s_state = Arc::new(MockS2sState::default());

    let tools_cfg = PersistedToolsConfig {
        shell_enabled: true,
        shell_mode: ShellMode::Ask,
        ..PersistedToolsConfig::default()
    };

    let sup_cfg = SupervisorConfig {
        soul_dir: SoulDir::new(ws.soul.clone()),
        data_dir: ws.data.clone(),
        llm_endpoint: "http://127.0.0.1:8080".to_owned(),
        cooldowns: CooldownConfig {
            post_wake: Duration::ZERO,
            post_sleep: Duration::ZERO,
        },
        backend: VoiceBackend::XaiS2s,
        xai_voice: XAI_S2S_DEFAULT_VOICE.to_owned(),
        xai_speed: XAI_S2S_DEFAULT_SPEED,
        xai_model: XAI_S2S_MODEL_DEFAULT.to_owned(),
        barge_in: BargeInConfig::for_unit_tests(),
        phrases: DefaultPhrases::default(),
        tools: tools_cfg,
        cascaded: PersistedCascadedConfig::default(),
        key_store: ProviderKeyStoreConfig::default(),
        config_path: Some(ws.config_path.clone()),
    };

    let daemon = ActorDaemon::spawn_with_tools(
        sup_cfg,
        duplex,
        playback_ctrl,
        sleep_gate,
        VadSilenceTurnDetector::default(),
        LocalEngineAdapter::new(
            MockStt::with_fixed("unused"),
            MockLlm::with_fixed_deltas(["unused"]),
            MockTts::new(1, 160),
        ),
        None,
        Arc::new(MockS2sProvider {
            state: Arc::clone(&s2s_state),
        }),
        Arc::new(|_, _| Ok(None)),
        ToolsBackends {
            extra_tools: vec![t2],
            confirm_timeout_override: Some(Duration::from_secs(5)),
            ..ToolsBackends::default()
        },
    );
    let _ipc = TestIpcServer::start(ws.socket.clone(), &daemon);

    let mut sub = Client::connect(&ws.socket).expect("sub connect");
    sub.subscribe_events().expect("subscribe");
    let mut ctl = Client::connect(&ws.socket).expect("ctl connect");
    let mut seen = Vec::new();

    ctl.call(Command::WakeFromUi).expect("wake");
    s2s_state.wait_for_sent("session.update", Duration::from_secs(2), |f| {
        f["type"] == "session.update"
    });

    // 1. First Tier 2 call pauses with allow_always_allowed == true, taint_reason == None.
    s2s_state.push_json(&json!({
        "type": "response.function_call_arguments.done",
        "call_id": "aa-1",
        "name": "test_write",
        "arguments": "{\"value\":\"first\"}"
    }));
    let req_ev = wait_for_event(
        &mut sub,
        "ToolConfirmRequested(aa-1)",
        Duration::from_secs(2),
        &mut seen,
        |ev| matches!(ev, DaemonEvent::ToolConfirmRequested { call_id, .. } if call_id == "aa-1"),
    );
    assert!(matches!(
        req_ev,
        DaemonEvent::ToolConfirmRequested {
            allow_always_allowed: true,
            taint_reason: None,
            ..
        }
    ));

    // Approve with always_allow = true -> persists to config.json, broadcasts ToolsSettingsChanged, executes.
    let after_aa = ctl
        .respond_tool_confirm_with_options("aa-1", true, true)
        .expect("approve with always_allow");
    let tools_wire = after_aa.tools.expect("tools settings");
    assert_eq!(
        tools_wire
            .per_tool_overrides
            .as_ref()
            .and_then(|m| m.get("test_write")),
        Some(&ToolPolicyOverrideWire::ReadOnly)
    );

    wait_for_event(
        &mut sub,
        "ToolsSettingsChanged(always_allow)",
        Duration::from_secs(2),
        &mut seen,
        |ev| {
            matches!(
                ev,
                DaemonEvent::ToolsSettingsChanged { tools }
                    if tools
                        .per_tool_overrides
                        .as_ref()
                        .and_then(|m| m.get("test_write"))
                        == Some(&ToolPolicyOverrideWire::ReadOnly)
            )
        },
    );
    let out1 = s2s_state.wait_for_sent("aa-1 output", Duration::from_secs(2), |f| {
        f["type"] == "conversation.item.create" && f["item"]["call_id"] == "aa-1"
    });
    assert_eq!(out1["item"]["output"], "test_write:first:1");
    assert_eq!(t2_calls.load(Ordering::SeqCst), 1);

    let on_disk = load_config_from(&ws.config_path).expect("load config.json");
    assert_eq!(
        on_disk.tools.per_tool_overrides.get("test_write"),
        Some(&ToolPolicyOverride::ReadOnly)
    );

    // 2. Second call to test_write MUST auto-run without prompting.
    s2s_state.push_json(&json!({
        "type": "response.function_call_arguments.done",
        "call_id": "aa-2",
        "name": "test_write",
        "arguments": "{\"value\":\"second\"}"
    }));
    let out2 = s2s_state.wait_for_sent("aa-2 auto output", Duration::from_secs(2), |f| {
        f["type"] == "conversation.item.create" && f["item"]["call_id"] == "aa-2"
    });
    assert_eq!(out2["item"]["output"], "test_write:second:2");
    assert_eq!(t2_calls.load(Ordering::SeqCst), 2);
    assert!(
        !seen.iter().any(|ev| {
            matches!(ev, DaemonEvent::ToolConfirmRequested { call_id, .. } if call_id == "aa-2")
        }),
        "second call must auto-run without confirmation"
    );

    // 3. run_shell pauses with allow_always_allowed == false; always_allow == true is REJECTED.
    s2s_state.push_json(&json!({
        "type": "response.function_call_arguments.done",
        "call_id": "sh-aa",
        "name": SHELL_TOOL_NAME,
        "arguments": json!({"command": echo_shell_cmd("shell-guard")}).to_string()
    }));
    let sh_req = wait_for_event(
        &mut sub,
        "ToolConfirmRequested(sh-aa)",
        Duration::from_secs(2),
        &mut seen,
        |ev| matches!(ev, DaemonEvent::ToolConfirmRequested { call_id, .. } if call_id == "sh-aa"),
    );
    assert!(matches!(
        sh_req,
        DaemonEvent::ToolConfirmRequested {
            allow_always_allowed: false,
            ..
        }
    ));

    let err = ctl
        .respond_tool_confirm_with_options("sh-aa", true, true)
        .expect_err("always_allow on run_shell must be rejected");
    assert!(
        matches!(err, CallError::Rejected(IpcError::Protocol { .. })),
        "expected protocol rejection, got {err:?}"
    );
    let on_disk_after = load_config_from(&ws.config_path).expect("reload config.json");
    assert!(
        !on_disk_after
            .tools
            .per_tool_overrides
            .contains_key(SHELL_TOOL_NAME)
    );

    // Confirmation remains pending and succeeds on explicit one-shot approval.
    ctl.respond_tool_confirm("sh-aa", true)
        .expect("one-shot approve run_shell");
    let sh_out = s2s_state.wait_for_sent("sh-aa output", Duration::from_secs(2), |f| {
        f["type"] == "conversation.item.create" && f["item"]["call_id"] == "sh-aa"
    });
    assert!(
        sh_out["item"]["output"]
            .as_str()
            .unwrap_or("")
            .contains("shell-guard"),
        "expected echo output, got {sh_out}"
    );

    daemon.shutdown();
}

#[test]
#[allow(clippy::too_many_lines)]
fn allow_all_standard_tools_auto_runs_standard_tier2_while_run_shell_still_prompts() {
    let ws = TempWorkspace::new("allow-all-vs-shell");
    let (duplex, playback_ctrl, _spy) = BridgedMockDuplex::new();
    let sleep_gate = SleepGate::new(ThresholdVad, NullDetector);
    let (t2, t2_calls, _) = CountingTool::new("test_write", ToolTier::ConfirmRequired);
    let s2s_state = Arc::new(MockS2sState::default());

    let tools_cfg = PersistedToolsConfig {
        allow_all_standard_tools: true,
        shell_enabled: true,
        shell_mode: ShellMode::Ask,
        ..PersistedToolsConfig::default()
    };

    let sup_cfg = SupervisorConfig {
        soul_dir: SoulDir::new(ws.soul.clone()),
        data_dir: ws.data.clone(),
        llm_endpoint: "http://127.0.0.1:8080".to_owned(),
        cooldowns: CooldownConfig {
            post_wake: Duration::ZERO,
            post_sleep: Duration::ZERO,
        },
        backend: VoiceBackend::XaiS2s,
        xai_voice: XAI_S2S_DEFAULT_VOICE.to_owned(),
        xai_speed: XAI_S2S_DEFAULT_SPEED,
        xai_model: XAI_S2S_MODEL_DEFAULT.to_owned(),
        barge_in: BargeInConfig::for_unit_tests(),
        phrases: DefaultPhrases::default(),
        tools: tools_cfg,
        cascaded: PersistedCascadedConfig::default(),
        key_store: ProviderKeyStoreConfig::default(),
        config_path: Some(ws.config_path.clone()),
    };

    let daemon = ActorDaemon::spawn_with_tools(
        sup_cfg,
        duplex,
        playback_ctrl,
        sleep_gate,
        VadSilenceTurnDetector::default(),
        LocalEngineAdapter::new(
            MockStt::with_fixed("unused"),
            MockLlm::with_fixed_deltas(["unused"]),
            MockTts::new(1, 160),
        ),
        None,
        Arc::new(MockS2sProvider {
            state: Arc::clone(&s2s_state),
        }),
        Arc::new(|_, _| Ok(None)),
        ToolsBackends {
            extra_tools: vec![t2],
            confirm_timeout_override: Some(Duration::from_secs(5)),
            ..ToolsBackends::default()
        },
    );
    let _ipc = TestIpcServer::start(ws.socket.clone(), &daemon);

    let mut sub = Client::connect(&ws.socket).expect("sub connect");
    sub.subscribe_events().expect("subscribe");
    let mut ctl = Client::connect(&ws.socket).expect("ctl connect");
    let mut seen = Vec::new();

    ctl.call(Command::WakeFromUi).expect("wake");
    s2s_state.wait_for_sent("session.update", Duration::from_secs(2), |f| {
        f["type"] == "session.update"
    });

    // Standard Tier 2 tool auto-runs without confirmation under allow_all_standard_tools.
    s2s_state.push_json(&json!({
        "type": "response.function_call_arguments.done",
        "call_id": "std-1",
        "name": "test_write",
        "arguments": "{\"value\":\"auto\"}"
    }));
    let std_out = s2s_state.wait_for_sent("std-1 output", Duration::from_secs(2), |f| {
        f["type"] == "conversation.item.create" && f["item"]["call_id"] == "std-1"
    });
    assert_eq!(std_out["item"]["output"], "test_write:auto:1");
    assert_eq!(t2_calls.load(Ordering::SeqCst), 1);

    // run_shell STILL pauses for Tier 2 confirmation despite allow_all_standard_tools == true.
    s2s_state.push_json(&json!({
        "type": "response.function_call_arguments.done",
        "call_id": "sh-ask-1",
        "name": SHELL_TOOL_NAME,
        "arguments": json!({"command": echo_shell_cmd("must-confirm")}).to_string()
    }));
    let sh_req = wait_for_event(
        &mut sub,
        "ToolConfirmRequested(sh-ask-1)",
        Duration::from_secs(2),
        &mut seen,
        |ev| matches!(ev, DaemonEvent::ToolConfirmRequested { call_id, .. } if call_id == "sh-ask-1"),
    );
    assert!(matches!(
        sh_req,
        DaemonEvent::ToolConfirmRequested {
            allow_always_allowed: false,
            ..
        }
    ));

    ctl.respond_tool_confirm("sh-ask-1", true)
        .expect("approve shell");
    let sh_out = s2s_state.wait_for_sent("sh-ask-1 output", Duration::from_secs(2), |f| {
        f["type"] == "conversation.item.create" && f["item"]["call_id"] == "sh-ask-1"
    });
    assert!(
        sh_out["item"]["output"]
            .as_str()
            .unwrap_or("")
            .contains("must-confirm")
    );

    daemon.shutdown();
}

#[test]
#[allow(clippy::too_many_lines)]
fn taint_aware_yolo_sticky_session_taint_e2e_s2s_and_local() {
    // --- Part A: xAI S2S mode ---
    {
        let ws = TempWorkspace::new("taint-s2s");
        let (duplex, playback_ctrl, _spy) = BridgedMockDuplex::new();
        let sleep_gate = SleepGate::new(ThresholdVad, NullDetector);
        let (clipboard, _) = MockClipboard::new("untrusted clipboard note");
        let (orca_runner, orca_calls) = MockOrcaRunner::new();
        let (launcher, opened_urls) = MockLauncher::new();
        let s2s_state = Arc::new(MockS2sState::default());

        let tools_cfg = PersistedToolsConfig {
            allow_all_standard_tools: true,
            shell_enabled: true,
            shell_mode: ShellMode::TaintAwareYolo,
            ..PersistedToolsConfig::default()
        };

        let sup_cfg = SupervisorConfig {
            soul_dir: SoulDir::new(ws.soul.clone()),
            data_dir: ws.data.clone(),
            llm_endpoint: "http://127.0.0.1:8080".to_owned(),
            cooldowns: CooldownConfig {
                post_wake: Duration::ZERO,
                post_sleep: Duration::ZERO,
            },
            backend: VoiceBackend::XaiS2s,
            xai_voice: XAI_S2S_DEFAULT_VOICE.to_owned(),
            xai_speed: XAI_S2S_DEFAULT_SPEED,
            xai_model: XAI_S2S_MODEL_DEFAULT.to_owned(),
            barge_in: BargeInConfig::for_unit_tests(),
            phrases: DefaultPhrases::default(),
            tools: tools_cfg,
            cascaded: PersistedCascadedConfig::default(),
            key_store: ProviderKeyStoreConfig::default(),
            config_path: Some(ws.config_path.clone()),
        };

        let daemon = ActorDaemon::spawn_with_tools(
            sup_cfg,
            duplex,
            playback_ctrl,
            sleep_gate,
            VadSilenceTurnDetector::default(),
            LocalEngineAdapter::new(
                MockStt::with_fixed("unused"),
                MockLlm::with_fixed_deltas(["unused"]),
                MockTts::new(1, 160),
            ),
            None,
            Arc::new(MockS2sProvider {
                state: Arc::clone(&s2s_state),
            }),
            Arc::new(|_, _| Ok(None)),
            ToolsBackends {
                clipboard,
                orca_runner,
                launcher,
                confirm_timeout_override: Some(Duration::from_secs(5)),
                ..ToolsBackends::default()
            },
        );
        let _ipc = TestIpcServer::start(ws.socket.clone(), &daemon);

        let mut sub = Client::connect(&ws.socket).expect("sub connect");
        sub.subscribe_events().expect("subscribe");
        let mut ctl = Client::connect(&ws.socket).expect("ctl connect");
        let mut seen = Vec::new();

        ctl.call(Command::WakeFromUi).expect("wake s2s");
        s2s_state.wait_for_sent("session.update 1", Duration::from_secs(2), |f| {
            f["type"] == "session.update"
        });

        // 1. Clean awake session: first run_shell auto-runs without confirmation (and taints session).
        s2s_state.push_json(&json!({
            "type": "response.function_call_arguments.done",
            "call_id": "sh-clean-1",
            "name": SHELL_TOOL_NAME,
            "arguments": json!({"command": echo_shell_cmd("clean-ok")}).to_string()
        }));
        let out_clean = s2s_state.wait_for_sent("sh-clean-1", Duration::from_secs(2), |f| {
            f["type"] == "conversation.item.create" && f["item"]["call_id"] == "sh-clean-1"
        });
        assert!(
            out_clean["item"]["output"]
                .as_str()
                .unwrap_or("")
                .contains("clean-ok")
        );

        // 2. Second run_shell in same awake session MUST downgrade with taint_reason mentioning run_shell.
        s2s_state.push_json(&json!({
            "type": "response.function_call_arguments.done",
            "call_id": "sh-tainted-1",
            "name": SHELL_TOOL_NAME,
            "arguments": json!({"command": echo_shell_cmd("second-sh")}).to_string()
        }));
        let ev_sh2 = wait_for_event(
            &mut sub,
            "ToolConfirmRequested(sh-tainted-1)",
            Duration::from_secs(2),
            &mut seen,
            |ev| matches!(ev, DaemonEvent::ToolConfirmRequested { call_id, .. } if call_id == "sh-tainted-1"),
        );
        match ev_sh2 {
            DaemonEvent::ToolConfirmRequested {
                allow_always_allowed,
                taint_reason,
                ..
            } => {
                assert!(!allow_always_allowed);
                assert!(
                    taint_reason
                        .as_deref()
                        .is_some_and(|r| r.contains(SHELL_TOOL_NAME)),
                    "expected taint_reason mentioning run_shell, got {taint_reason:?}"
                );
            }
            other => panic!("unexpected event: {other:?}"),
        }
        ctl.respond_tool_confirm("sh-tainted-1", true)
            .expect("approve sh-tainted-1");
        s2s_state.wait_for_sent("sh-tainted-1 out", Duration::from_secs(2), |f| {
            f["type"] == "conversation.item.create" && f["item"]["call_id"] == "sh-tainted-1"
        });

        // 3. Sleep -> Awake resets session_taint cleanly.
        ctl.call(Command::Sleep).expect("sleep 1");
        ctl.call(Command::WakeFromUi).expect("wake 2");
        let deadline = Instant::now() + Duration::from_secs(2);
        while s2s_state.connect_calls.load(Ordering::SeqCst) < 2 {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for S2S reconnect"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!daemon.tools_runtime().session_taint().is_tainted());

        // 4. Fresh awake session: clipboard_read taints session -> run_shell, orca_send_message,
        //    and open_url (even with allow_all_standard_tools) ALL downgrade with allow_always_allowed == false.
        s2s_state.push_json(&json!({
            "type": "response.function_call_arguments.done",
            "call_id": "clip-1",
            "name": "clipboard_read",
            "arguments": "{}"
        }));
        s2s_state.wait_for_sent("clip-1 out", Duration::from_secs(2), |f| {
            f["type"] == "conversation.item.create" && f["item"]["call_id"] == "clip-1"
        });
        assert!(daemon.tools_runtime().session_taint().is_tainted());

        for (call_id, tool_name, args) in [
            (
                "taint-sh",
                SHELL_TOOL_NAME,
                json!({"command": echo_shell_cmd("after-clip")}),
            ),
            (
                "taint-orca",
                "orca_send_message",
                json!({"to": "bot:Architect", "subject": "Ping", "body": "hi"}),
            ),
            (
                "taint-url",
                "open_url",
                json!({"url": "https://example.com"}),
            ),
        ] {
            s2s_state.push_json(&json!({
                "type": "response.function_call_arguments.done",
                "call_id": call_id,
                "name": tool_name,
                "arguments": args.to_string()
            }));
            let req = wait_for_event(
                &mut sub,
                &format!("ToolConfirmRequested({call_id})"),
                Duration::from_secs(2),
                &mut seen,
                |ev| matches!(ev, DaemonEvent::ToolConfirmRequested { call_id: cid, .. } if cid == call_id),
            );
            match req {
                DaemonEvent::ToolConfirmRequested {
                    allow_always_allowed,
                    taint_reason,
                    ..
                } => {
                    assert!(
                        !allow_always_allowed,
                        "{tool_name} must disallow always_allow when tainted"
                    );
                    assert!(
                        taint_reason
                            .as_deref()
                            .is_some_and(|r| r.contains("clipboard_read")),
                        "expected clipboard_read in taint_reason for {tool_name}, got {taint_reason:?}"
                    );
                }
                other => panic!("unexpected event: {other:?}"),
            }
            // Tainted confirmation must reject always_allow == true even for standard tools like open_url.
            assert!(
                ctl.respond_tool_confirm_with_options(call_id, true, true)
                    .is_err(),
                "tainted {tool_name} must reject always_allow"
            );
            ctl.respond_tool_confirm(call_id, true)
                .expect("approve tainted tool");
            s2s_state.wait_for_sent(&format!("{call_id} out"), Duration::from_secs(2), |f| {
                f["type"] == "conversation.item.create" && f["item"]["call_id"] == call_id
            });
        }
        assert_eq!(orca_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            *opened_urls.lock().unwrap_or_else(PoisonError::into_inner),
            vec!["https://example.com".to_owned()]
        );

        // 5. Sleep -> Awake resets session_taint so fresh awake session auto-runs clean run_shell again.
        ctl.call(Command::Sleep).expect("sleep 2");
        ctl.call(Command::WakeFromUi).expect("wake 3");
        let deadline = Instant::now() + Duration::from_secs(2);
        while s2s_state.connect_calls.load(Ordering::SeqCst) < 3 {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for S2S reconnect 3"
            );
            thread::sleep(Duration::from_millis(5));
        }

        s2s_state.push_json(&json!({
            "type": "response.function_call_arguments.done",
            "call_id": "sh-clean-after-sleep",
            "name": SHELL_TOOL_NAME,
            "arguments": json!({"command": echo_shell_cmd("fresh-session")}).to_string()
        }));
        let fresh_out =
            s2s_state.wait_for_sent("sh-clean-after-sleep", Duration::from_secs(2), |f| {
                f["type"] == "conversation.item.create"
                    && f["item"]["call_id"] == "sh-clean-after-sleep"
            });
        assert!(
            fresh_out["item"]["output"]
                .as_str()
                .unwrap_or("")
                .contains("fresh-session")
        );

        daemon.shutdown();
    }

    // --- Part B: Local mode sticky multi-turn TurnTaint & Sleep reset ---
    {
        let ws = TempWorkspace::new("taint-local");
        let (duplex, playback_ctrl, _spy) = BridgedMockDuplex::new();
        let sleep_gate = SleepGate::new(ThresholdVad, NullDetector);
        let (clipboard, _) = MockClipboard::new("local untrusted clipboard");

        // Turn 1: clipboard_read -> reply.
        // Turn 2 (same awake session): run_shell -> MUST prompt because session taint persists across turns!
        // Sleep -> Wake -> Turn 3 (fresh awake session): run_shell -> auto-runs without prompt!
        let llm = MockLlm::from_steps(vec![
            MockLlmStep::tool_calls(
                Vec::<String>::new(),
                vec![ToolCall {
                    id: "loc-clip-1".to_owned(),
                    name: "clipboard_read".to_owned(),
                    arguments: "{}".to_owned(),
                }],
            ),
            MockLlmStep::text(vec!["Clipboard checked.".to_owned()]),
            MockLlmStep::tool_calls(
                Vec::<String>::new(),
                vec![ToolCall {
                    id: "loc-sh-tainted".to_owned(),
                    name: SHELL_TOOL_NAME.to_owned(),
                    arguments: json!({"command": echo_shell_cmd("local-tainted")}).to_string(),
                }],
            ),
            MockLlmStep::text(vec!["Ran tainted shell.".to_owned()]),
            MockLlmStep::tool_calls(
                Vec::<String>::new(),
                vec![ToolCall {
                    id: "loc-sh-clean".to_owned(),
                    name: SHELL_TOOL_NAME.to_owned(),
                    arguments: json!({"command": echo_shell_cmd("local-clean")}).to_string(),
                }],
            ),
            MockLlmStep::text(vec!["Ran clean shell.".to_owned()]),
        ]);
        let engine =
            LocalEngineAdapter::new(MockStt::with_fixed("unused"), llm, MockTts::new(1, 160));

        let tools_cfg = PersistedToolsConfig {
            shell_enabled: true,
            shell_mode: ShellMode::TaintAwareYolo,
            ..PersistedToolsConfig::default()
        };

        let sup_cfg = SupervisorConfig {
            soul_dir: SoulDir::new(ws.soul.clone()),
            data_dir: ws.data.clone(),
            llm_endpoint: "http://127.0.0.1:8080".to_owned(),
            cooldowns: CooldownConfig {
                post_wake: Duration::ZERO,
                post_sleep: Duration::ZERO,
            },
            backend: VoiceBackend::Local,
            xai_voice: XAI_S2S_DEFAULT_VOICE.to_owned(),
            xai_speed: XAI_S2S_DEFAULT_SPEED,
            xai_model: XAI_S2S_MODEL_DEFAULT.to_owned(),
            barge_in: BargeInConfig::for_unit_tests(),
            phrases: DefaultPhrases::default(),
            tools: tools_cfg,
            cascaded: PersistedCascadedConfig::default(),
            key_store: ProviderKeyStoreConfig::default(),
            config_path: Some(ws.config_path.clone()),
        };

        let daemon = ActorDaemon::spawn_with_tools(
            sup_cfg,
            duplex,
            playback_ctrl,
            sleep_gate,
            VadSilenceTurnDetector::default(),
            engine,
            None,
            Arc::new(MockS2sProvider {
                state: Arc::new(MockS2sState::default()),
            }),
            Arc::new(|_, _| Ok(None)),
            ToolsBackends {
                clipboard,
                confirm_timeout_override: Some(Duration::from_secs(5)),
                ..ToolsBackends::default()
            },
        );
        let _ipc = TestIpcServer::start(ws.socket.clone(), &daemon);

        let mut sub = Client::connect(&ws.socket).expect("sub connect");
        sub.subscribe_events().expect("subscribe");
        let mut ctl = Client::connect(&ws.socket).expect("ctl connect");
        let mut seen = Vec::new();

        ctl.call(Command::WakeFromUi).expect("wake local");

        // Turn 1: clipboard_read taints the awake session.
        ctl.send_text_turn("read clipboard").expect("turn 1");
        wait_for_event(
            &mut sub,
            "TurnCompleted(local turn 1)",
            Duration::from_secs(3),
            &mut seen,
            |ev| matches!(ev, DaemonEvent::TurnCompleted { reply } if reply == "Clipboard checked."),
        );

        // Turn 2 (brand-new turn in same awake session): run_shell MUST downgrade to confirmation!
        ctl.send_text_turn("run shell now").expect("turn 2");
        let req = wait_for_event(
            &mut sub,
            "ToolConfirmRequested(loc-sh-tainted)",
            Duration::from_secs(3),
            &mut seen,
            |ev| matches!(ev, DaemonEvent::ToolConfirmRequested { call_id, .. } if call_id == "loc-sh-tainted"),
        );
        match req {
            DaemonEvent::ToolConfirmRequested {
                allow_always_allowed,
                taint_reason,
                ..
            } => {
                assert!(!allow_always_allowed);
                assert!(
                    taint_reason
                        .as_deref()
                        .is_some_and(|r| r.contains("clipboard_read")),
                    "expected clipboard_read in local taint_reason, got {taint_reason:?}"
                );
            }
            other => panic!("unexpected event: {other:?}"),
        }
        ctl.respond_tool_confirm("loc-sh-tainted", true)
            .expect("approve loc-sh-tainted");
        wait_for_event(
            &mut sub,
            "TurnCompleted(local turn 2)",
            Duration::from_secs(3),
            &mut seen,
            |ev| matches!(ev, DaemonEvent::TurnCompleted { reply } if reply == "Ran tainted shell."),
        );

        // Sleep -> Wake resets sticky session taint.
        ctl.call(Command::Sleep).expect("sleep local");
        ctl.call(Command::WakeFromUi).expect("wake local 2");
        assert!(!daemon.tools_runtime().session_taint().is_tainted());

        // Turn 3 (fresh awake session): run_shell auto-runs cleanly without confirmation!
        ctl.send_text_turn("run clean shell").expect("turn 3");
        wait_for_event(
            &mut sub,
            "TurnCompleted(local turn 3)",
            Duration::from_secs(3),
            &mut seen,
            |ev| matches!(ev, DaemonEvent::TurnCompleted { reply } if reply == "Ran clean shell."),
        );
        assert!(
            !seen.iter().any(|ev| {
                matches!(ev, DaemonEvent::ToolConfirmRequested { call_id, .. } if call_id == "loc-sh-clean")
            }),
            "clean local awake session should auto-run run_shell without confirmation"
        );

        daemon.shutdown();
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn run_shell_killed_promptly_on_sleep_and_s2s_barge_in() {
    let ws = TempWorkspace::new("shell-teardown");
    let (duplex, playback_ctrl, spy) = BridgedMockDuplex::new();
    let sleep_gate = SleepGate::new(ThresholdVad, NullDetector);
    let s2s_state = Arc::new(MockS2sState::default());

    let tools_cfg = PersistedToolsConfig {
        shell_enabled: true,
        shell_mode: ShellMode::TaintAwareYolo,
        ..PersistedToolsConfig::default()
    };

    let sup_cfg = SupervisorConfig {
        soul_dir: SoulDir::new(ws.soul.clone()),
        data_dir: ws.data.clone(),
        llm_endpoint: "http://127.0.0.1:8080".to_owned(),
        cooldowns: CooldownConfig {
            post_wake: Duration::ZERO,
            post_sleep: Duration::ZERO,
        },
        backend: VoiceBackend::XaiS2s,
        xai_voice: XAI_S2S_DEFAULT_VOICE.to_owned(),
        xai_speed: XAI_S2S_DEFAULT_SPEED,
        xai_model: XAI_S2S_MODEL_DEFAULT.to_owned(),
        barge_in: BargeInConfig::for_unit_tests(),
        phrases: DefaultPhrases::default(),
        tools: tools_cfg,
        cascaded: PersistedCascadedConfig::default(),
        key_store: ProviderKeyStoreConfig::default(),
        config_path: Some(ws.config_path.clone()),
    };

    let daemon = ActorDaemon::spawn_with_tools(
        sup_cfg,
        duplex,
        playback_ctrl,
        sleep_gate,
        VadSilenceTurnDetector::default(),
        LocalEngineAdapter::new(
            MockStt::with_fixed("unused"),
            MockLlm::with_fixed_deltas(["unused"]),
            MockTts::new(1, 160),
        ),
        None,
        Arc::new(MockS2sProvider {
            state: Arc::clone(&s2s_state),
        }),
        Arc::new(|_, _| Ok(None)),
        ToolsBackends {
            confirm_timeout_override: Some(Duration::from_secs(5)),
            ..ToolsBackends::default()
        },
    );
    let _ipc = TestIpcServer::start(ws.socket.clone(), &daemon);

    let mut sub = Client::connect(&ws.socket).expect("sub connect");
    sub.subscribe_events().expect("subscribe");
    let mut ctl = Client::connect(&ws.socket).expect("ctl connect");
    let mut seen = Vec::new();

    // 1. Sleep transition kills in-flight `sleep 30` shell command promptly (< 1 s).
    ctl.call(Command::WakeFromUi).expect("wake 1");
    s2s_state.wait_for_sent("session.update 1", Duration::from_secs(2), |f| {
        f["type"] == "session.update"
    });

    s2s_state.push_json(&json!({
        "type": "response.function_call_arguments.done",
        "call_id": "sh-sleep-kill",
        "name": SHELL_TOOL_NAME,
        "arguments": json!({"command": sleep_30_shell_cmd()}).to_string()
    }));
    wait_for_event(
        &mut sub,
        "ToolExecutionStarted(sh-sleep-kill)",
        Duration::from_secs(2),
        &mut seen,
        |ev| matches!(ev, DaemonEvent::ToolExecutionStarted { call_id, .. } if call_id == "sh-sleep-kill"),
    );
    thread::sleep(Duration::from_millis(60));

    let sleep_start = Instant::now();
    let slept = ctl.call(Command::Sleep).expect("sleep during sleep 30");
    let sleep_elapsed = sleep_start.elapsed();
    assert_eq!(slept.state, VoiceState::Sleep);
    assert!(
        sleep_elapsed < Duration::from_secs(1),
        "Sleep teardown took {sleep_elapsed:?}, expected < 1s"
    );
    wait_for_event(
        &mut sub,
        "ToolExecutionFinished(sh-sleep-kill)",
        Duration::from_secs(1),
        &mut seen,
        |ev| matches!(ev, DaemonEvent::ToolExecutionFinished { call_id, ok: false, .. } if call_id == "sh-sleep-kill"),
    );

    // 2. Idle `SpeechStarted` (no playback active) MUST NOT kill an in-flight `run_shell` build;
    //    actual playback barge-in (`speaking` + `SpeechStarted`) MUST kill `sleep 30` promptly (< 1 s)
    //    and send a balanced `function_call_output` ("cancelled by user") WITHOUT `response.create`.
    ctl.call(Command::WakeFromUi).expect("wake 2");
    let deadline = Instant::now() + Duration::from_secs(2);
    while s2s_state.connect_calls.load(Ordering::SeqCst) < 2 {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for S2S reconnect"
        );
        thread::sleep(Duration::from_millis(5));
    }

    s2s_state.push_json(&json!({
        "type": "response.function_call_arguments.done",
        "call_id": "sh-barge-kill",
        "name": SHELL_TOOL_NAME,
        "arguments": json!({"command": sleep_30_shell_cmd()}).to_string()
    }));
    wait_for_event(
        &mut sub,
        "ToolExecutionStarted(sh-barge-kill)",
        Duration::from_secs(2),
        &mut seen,
        |ev| matches!(ev, DaemonEvent::ToolExecutionStarted { call_id, .. } if call_id == "sh-barge-kill"),
    );
    thread::sleep(Duration::from_millis(60));

    // Drain the simulated wake chime from the mock playback ring so playback is truly idle.
    thread::sleep(Duration::from_millis(20));
    spy.flush_playback();
    assert!(!spy.is_playing());

    // Ambient SpeechStarted while idle (not speaking) must NOT cancel the running shell command.
    s2s_state.push_json(&json!({
        "type": "input_audio_buffer.speech_started"
    }));
    thread::sleep(Duration::from_millis(80));
    sub.set_read_timeout(Some(Duration::from_millis(20)))
        .expect("set_read_timeout");
    while let Ok(ev) = sub.read_event() {
        seen.push(ev);
    }
    assert!(
        !seen.iter().any(|ev| {
            matches!(ev, DaemonEvent::ToolExecutionFinished { call_id, .. } if call_id == "sh-barge-kill")
        }),
        "idle SpeechStarted while not speaking must not kill in-flight run_shell"
    );

    // Start assistant playback so subsequent SpeechStarted is a true playback barge-in.
    let pcm_24k = vec![1200_i16; 960];
    s2s_state.push_json(&json!({
        "type": "response.output_audio.delta",
        "delta": encode_pcm16_base64(&pcm_24k)
    }));
    wait_for_event(
        &mut sub,
        "TurnPhaseChanged(Speaking)",
        Duration::from_secs(2),
        &mut seen,
        |ev| {
            matches!(
                ev,
                DaemonEvent::TurnPhaseChanged {
                    phase: TurnPhase::Speaking
                }
            )
        },
    );

    let response_create_before = s2s_state
        .sent_json_frames()
        .iter()
        .filter(|f| f["type"] == "response.create")
        .count();

    let barge_start = Instant::now();
    s2s_state.push_json(&json!({
        "type": "input_audio_buffer.speech_started"
    }));
    let fin = wait_for_event(
        &mut sub,
        "ToolExecutionFinished(sh-barge-kill)",
        Duration::from_secs(1),
        &mut seen,
        |ev| matches!(ev, DaemonEvent::ToolExecutionFinished { call_id, ok: false, .. } if call_id == "sh-barge-kill"),
    );
    let barge_elapsed = barge_start.elapsed();
    assert!(
        barge_elapsed < Duration::from_secs(1),
        "S2S barge-in shell cancellation took {barge_elapsed:?}, expected < 1s"
    );
    assert!(
        matches!(fin, DaemonEvent::ToolExecutionFinished { ref summary, .. } if summary.contains("cancelled")),
        "expected cancelled summary, got {fin:?}"
    );
    // Mid-session barge-in cancel must send a balanced function_call_output ("cancelled by user")
    // WITHOUT triggering an extra response.create.
    let cancel_item = s2s_state.wait_for_sent(
        "sh-barge-kill cancelled output",
        Duration::from_secs(1),
        |f| {
            f["type"] == "conversation.item.create"
                && f["item"]["type"] == "function_call_output"
                && f["item"]["call_id"] == "sh-barge-kill"
        },
    );
    assert!(
        cancel_item["item"]["output"]
            .as_str()
            .unwrap_or("")
            .contains("cancelled by user"),
        "expected balanced 'cancelled by user' output, got {cancel_item}"
    );
    let response_create_after = s2s_state
        .sent_json_frames()
        .iter()
        .filter(|f| f["type"] == "response.create")
        .count();
    assert_eq!(
        response_create_after, response_create_before,
        "mid-session cancelled function_call_output must not send an extra response.create"
    );

    daemon.shutdown();
}

#[test]
#[allow(clippy::too_many_lines)]
fn reset_yolo_on_sleep_disarms_full_yolo_and_broadcasts_tools_settings_changed() {
    let ws = TempWorkspace::new("reset-yolo");
    let (duplex, playback_ctrl, _spy) = BridgedMockDuplex::new();
    let sleep_gate = SleepGate::new(ThresholdVad, NullDetector);
    let (clipboard, _) = MockClipboard::new("taint source");
    let s2s_state = Arc::new(MockS2sState::default());

    let sup_cfg = SupervisorConfig {
        soul_dir: SoulDir::new(ws.soul.clone()),
        data_dir: ws.data.clone(),
        llm_endpoint: "http://127.0.0.1:8080".to_owned(),
        cooldowns: CooldownConfig {
            post_wake: Duration::ZERO,
            post_sleep: Duration::ZERO,
        },
        backend: VoiceBackend::XaiS2s,
        xai_voice: XAI_S2S_DEFAULT_VOICE.to_owned(),
        xai_speed: XAI_S2S_DEFAULT_SPEED,
        xai_model: XAI_S2S_MODEL_DEFAULT.to_owned(),
        barge_in: BargeInConfig::for_unit_tests(),
        phrases: DefaultPhrases::default(),
        tools: PersistedToolsConfig::default(),
        cascaded: PersistedCascadedConfig::default(),
        key_store: ProviderKeyStoreConfig::default(),
        config_path: Some(ws.config_path.clone()),
    };

    let daemon = ActorDaemon::spawn_with_tools(
        sup_cfg,
        duplex,
        playback_ctrl,
        sleep_gate,
        VadSilenceTurnDetector::default(),
        LocalEngineAdapter::new(
            MockStt::with_fixed("unused"),
            MockLlm::with_fixed_deltas(["unused"]),
            MockTts::new(1, 160),
        ),
        None,
        Arc::new(MockS2sProvider {
            state: Arc::clone(&s2s_state),
        }),
        Arc::new(|_, _| Ok(None)),
        ToolsBackends {
            clipboard,
            confirm_timeout_override: Some(Duration::from_secs(5)),
            ..ToolsBackends::default()
        },
    );
    let _ipc = TestIpcServer::start(ws.socket.clone(), &daemon);

    let mut sub = Client::connect(&ws.socket).expect("sub connect");
    sub.subscribe_events().expect("subscribe");
    let mut ctl = Client::connect(&ws.socket).expect("ctl connect");
    let mut seen = Vec::new();

    // Arm FullYolo with reset_yolo_on_sleep = true.
    let mut next_tools = ctl
        .call(Command::GetStatus)
        .expect("status")
        .tools
        .expect("tools");
    next_tools.shell_enabled = Some(true);
    next_tools.shell_mode = Some(ShellModeWire::FullYolo);
    next_tools.reset_yolo_on_sleep = Some(true);
    let armed = ctl.set_tools_settings(next_tools).expect("arm FullYolo");
    assert_eq!(
        armed.tools.expect("tools").shell_mode,
        Some(ShellModeWire::FullYolo)
    );

    ctl.call(Command::WakeFromUi).expect("wake");
    s2s_state.wait_for_sent("session.update", Duration::from_secs(2), |f| {
        f["type"] == "session.update"
    });

    // Taint the awake session via clipboard_read.
    s2s_state.push_json(&json!({
        "type": "response.function_call_arguments.done",
        "call_id": "yolo-clip",
        "name": "clipboard_read",
        "arguments": "{}"
    }));
    s2s_state.wait_for_sent("yolo-clip out", Duration::from_secs(2), |f| {
        f["type"] == "conversation.item.create" && f["item"]["call_id"] == "yolo-clip"
    });
    assert!(daemon.tools_runtime().session_taint().is_tainted());

    // Under FullYolo, run_shell STILL auto-runs without confirmation even on a tainted session.
    s2s_state.push_json(&json!({
        "type": "response.function_call_arguments.done",
        "call_id": "yolo-sh",
        "name": SHELL_TOOL_NAME,
        "arguments": json!({"command": echo_shell_cmd("yolo-ran")}).to_string()
    }));
    let yolo_out = s2s_state.wait_for_sent("yolo-sh out", Duration::from_secs(2), |f| {
        f["type"] == "conversation.item.create" && f["item"]["call_id"] == "yolo-sh"
    });
    assert!(
        yolo_out["item"]["output"]
            .as_str()
            .unwrap_or("")
            .contains("yolo-ran")
    );
    assert!(
        !seen.iter().any(|ev| {
            matches!(ev, DaemonEvent::ToolConfirmRequested { call_id, .. } if call_id == "yolo-sh")
        }),
        "FullYolo must auto-run run_shell without confirmation"
    );

    // Transition to Sleep -> shell_mode MUST reset to Ask, broadcast ToolsSettingsChanged, and persist.
    let slept = ctl.call(Command::Sleep).expect("sleep");
    assert_eq!(slept.state, VoiceState::Sleep);
    assert_eq!(
        slept.tools.expect("tools").shell_mode,
        Some(ShellModeWire::Ask)
    );

    wait_for_event(
        &mut sub,
        "ToolsSettingsChanged(reset_yolo_on_sleep)",
        Duration::from_secs(2),
        &mut seen,
        |ev| {
            matches!(
                ev,
                DaemonEvent::ToolsSettingsChanged { tools }
                    if tools.shell_mode == Some(ShellModeWire::Ask)
            )
        },
    );

    let persisted = load_config_from(&ws.config_path).expect("load persisted config.json");
    assert_eq!(persisted.tools.shell_mode, ShellMode::Ask);
    assert!(persisted.tools.shell_enabled);

    daemon.shutdown();
}

#[test]
#[allow(clippy::too_many_lines)]
fn live_s2s_session_update_syncs_policy_always_allow_taint_empty_tools_and_zero_io_in_sleep() {
    let ws = TempWorkspace::new("live-session-sync");
    let (duplex, playback_ctrl, _spy) = BridgedMockDuplex::new();
    let sleep_gate = SleepGate::new(ThresholdVad, NullDetector);
    let (clipboard, _) = MockClipboard::new("untrusted external note");
    let (t2, _t2_calls, _) = CountingTool::new("test_write", ToolTier::ConfirmRequired);
    let s2s_state = Arc::new(MockS2sState::default());

    let sup_cfg = SupervisorConfig {
        soul_dir: SoulDir::new(ws.soul.clone()),
        data_dir: ws.data.clone(),
        llm_endpoint: "http://127.0.0.1:8080".to_owned(),
        cooldowns: CooldownConfig {
            post_wake: Duration::ZERO,
            post_sleep: Duration::ZERO,
        },
        backend: VoiceBackend::XaiS2s,
        xai_voice: XAI_S2S_DEFAULT_VOICE.to_owned(),
        xai_speed: XAI_S2S_DEFAULT_SPEED,
        xai_model: XAI_S2S_MODEL_DEFAULT.to_owned(),
        barge_in: BargeInConfig::for_unit_tests(),
        phrases: DefaultPhrases::default(),
        tools: PersistedToolsConfig::default(),
        cascaded: PersistedCascadedConfig::default(),
        key_store: ProviderKeyStoreConfig::default(),
        config_path: Some(ws.config_path.clone()),
    };

    let daemon = ActorDaemon::spawn_with_tools(
        sup_cfg,
        duplex,
        playback_ctrl,
        sleep_gate,
        VadSilenceTurnDetector::default(),
        LocalEngineAdapter::new(
            MockStt::with_fixed("unused"),
            MockLlm::with_fixed_deltas(["unused"]),
            MockTts::new(1, 160),
        ),
        None,
        Arc::new(MockS2sProvider {
            state: Arc::clone(&s2s_state),
        }),
        Arc::new(|_, _| Ok(None)),
        ToolsBackends {
            clipboard,
            extra_tools: vec![t2],
            confirm_timeout_override: Some(Duration::from_secs(5)),
            ..ToolsBackends::default()
        },
    );
    let _ipc = TestIpcServer::start(ws.socket.clone(), &daemon);

    let mut sub = Client::connect(&ws.socket).expect("sub connect");
    sub.subscribe_events().expect("subscribe");
    let mut ctl = Client::connect(&ws.socket).expect("ctl connect");
    let mut seen = Vec::new();

    // 1. In Sleep: updating tools settings MUST trigger ZERO network I/O (zero connects, zero frames).
    let mut sleep_tools = ctl
        .call(Command::GetStatus)
        .expect("status in sleep")
        .tools
        .expect("tools");
    sleep_tools.allow_all_standard_tools = Some(false);
    sleep_tools.shell_enabled = Some(false);
    ctl.set_tools_settings(sleep_tools)
        .expect("set_tools_settings in sleep");
    assert_eq!(s2s_state.connect_calls.load(Ordering::SeqCst), 0);
    assert!(
        s2s_state.sent_json_frames().is_empty(),
        "no frames should be sent while asleep"
    );

    // 2. Wake -> initial session.update includes authoritative `# Live Tool Execution Policy`.
    ctl.call(Command::WakeFromUi).expect("wake");
    let init_update =
        s2s_state.wait_for_sent("initial session.update", Duration::from_secs(2), |f| {
            f["type"] == "session.update"
        });
    let init_instr = init_update["session"]["instructions"]
        .as_str()
        .expect("instructions str");
    assert!(init_instr.contains("# Live Tool Execution Policy"));
    assert!(init_instr.contains("`run_shell` is disabled"));
    assert!(init_instr.contains("NEVER verbally ask for permission"));

    // 3. Live `SetToolsSettings`: arm Taint-Aware YOLO -> sends live session.update with updated instructions & run_shell tool.
    let mut next_tools = ctl
        .call(Command::GetStatus)
        .expect("status awake")
        .tools
        .expect("tools");
    next_tools.shell_enabled = Some(true);
    next_tools.shell_mode = Some(ShellModeWire::TaintAwareYolo);
    ctl.set_tools_settings(next_tools.clone())
        .expect("enable TaintAwareYolo live");

    let yolo_update = s2s_state.wait_for_sent(
        "live TaintAwareYolo session.update",
        Duration::from_secs(2),
        |f| {
            f["type"] == "session.update"
                && f["session"]["instructions"]
                    .as_str()
                    .is_some_and(|s| s.contains("Taint-Aware YOLO (session clean)"))
        },
    );
    let yolo_tools = yolo_update["session"]["tools"]
        .as_array()
        .expect("tools array");
    assert!(
        yolo_tools.iter().any(|t| t["name"] == SHELL_TOOL_NAME),
        "run_shell must be advertised in live session.update"
    );

    // 4. Live `RespondToolConfirm` with always_allow = true -> sends live session.update with `test_write=Always`.
    s2s_state.push_json(&json!({
        "type": "response.function_call_arguments.done",
        "call_id": "sync-aa-1",
        "name": "test_write",
        "arguments": "{\"value\":\"ok\"}"
    }));
    wait_for_event(
        &mut sub,
        "ToolConfirmRequested(sync-aa-1)",
        Duration::from_secs(2),
        &mut seen,
        |ev| matches!(ev, DaemonEvent::ToolConfirmRequested { call_id, .. } if call_id == "sync-aa-1"),
    );
    ctl.respond_tool_confirm_with_options("sync-aa-1", true, true)
        .expect("approve with always_allow");

    s2s_state.wait_for_sent("always_allow session.update", Duration::from_secs(2), |f| {
        f["type"] == "session.update"
            && f["session"]["instructions"]
                .as_str()
                .is_some_and(|s| s.contains("test_write=Always"))
    });
    s2s_state.wait_for_sent("sync-aa-1 output", Duration::from_secs(2), |f| {
        f["type"] == "conversation.item.create" && f["item"]["call_id"] == "sync-aa-1"
    });

    // 5. Live `ToolExecutionFinished` taint change (clipboard_read) -> sends live session.update noting session tainted by clipboard_read.
    s2s_state.push_json(&json!({
        "type": "response.function_call_arguments.done",
        "call_id": "sync-clip-1",
        "name": "clipboard_read",
        "arguments": "{}"
    }));
    s2s_state.wait_for_sent("sync-clip-1 output", Duration::from_secs(2), |f| {
        f["type"] == "conversation.item.create" && f["item"]["call_id"] == "sync-clip-1"
    });
    s2s_state.wait_for_sent("taint-change session.update", Duration::from_secs(2), |f| {
        f["type"] == "session.update"
            && f["session"]["instructions"]
                .as_str()
                .is_some_and(|s| s.contains("clipboard_read") && s.contains("session tainted by"))
    });

    // 6. Live disable all tools (`enabled = false`) -> sends live session.update with explicit `"tools": []`!
    let mut disable_all = ctl
        .call(Command::GetStatus)
        .expect("status before disable")
        .tools
        .expect("tools");
    disable_all.enabled = false;
    ctl.set_tools_settings(disable_all)
        .expect("disable all tools mid-session");

    let empty_tools_update =
        s2s_state.wait_for_sent("empty tools session.update", Duration::from_secs(2), |f| {
            f["type"] == "session.update"
                && f["session"]["instructions"]
                    .as_str()
                    .is_some_and(|s| s.contains("no tools are currently enabled"))
        });
    assert_eq!(
        empty_tools_update["session"]["tools"],
        json!([]),
        "disabling tools mid-session must explicitly send \"tools\": [] to clear registered tools"
    );
    assert!(empty_tools_update["session"].get("tool_choice").is_none());

    daemon.shutdown();
}

#[test]
#[allow(clippy::too_many_lines)]
fn long_soul_pack_is_unclipped_for_local_llm_and_clipped_safely_for_xai_s2s() {
    use softwake_voice::{
        ChatMessage, LlmBackend, LlmStepOutput, ToolDefinition, XAI_S2S_INSTRUCTIONS_MAX_CHARS,
    };

    struct CapturingLlm {
        seen_system_prompts: Arc<Mutex<Vec<String>>>,
    }

    impl LlmBackend for CapturingLlm {
        fn stream_chat(
            &mut self,
            messages: &[ChatMessage],
            _cancel: &CancelToken,
            on_delta: &mut dyn FnMut(&str),
        ) -> Result<String, VoiceError> {
            if let Some(sys) = messages.first() {
                self.seen_system_prompts
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(sys.content.clone());
            }
            on_delta("ok");
            Ok("ok".to_owned())
        }

        fn stream_chat_with_tools(
            &mut self,
            messages: &[ChatMessage],
            _tools: &[ToolDefinition],
            cancel: &CancelToken,
            on_delta: &mut dyn FnMut(&str),
        ) -> Result<LlmStepOutput, VoiceError> {
            let content = self.stream_chat(messages, cancel, on_delta)?;
            Ok(LlmStepOutput {
                content,
                tool_calls: Vec::new(),
            })
        }
    }

    let ws = TempWorkspace::new("local-vs-s2s-clip");
    let tail_marker = "CUSTOM_LONG_SOUL_TAIL_MARKER";
    let long_soul = format!(
        "You are Softwake.\n{}\n{tail_marker}\n",
        "Detailed domain guidance line for local context.\n".repeat(250)
    );
    assert!(long_soul.chars().count() > XAI_S2S_INSTRUCTIONS_MAX_CHARS);
    fs::write(ws.soul.join("soul.md"), &long_soul).expect("write long soul.md");

    let (duplex, playback_ctrl, _spy) = BridgedMockDuplex::new();
    let sleep_gate = SleepGate::new(ThresholdVad, NullDetector);
    let s2s_state = Arc::new(MockS2sState::default());
    let captured_prompts = Arc::new(Mutex::new(Vec::new()));

    let sup_cfg = SupervisorConfig {
        soul_dir: SoulDir::new(ws.soul.clone()),
        data_dir: ws.data.clone(),
        llm_endpoint: "http://127.0.0.1:8080".to_owned(),
        cooldowns: CooldownConfig {
            post_wake: Duration::ZERO,
            post_sleep: Duration::ZERO,
        },
        backend: VoiceBackend::Local,
        xai_voice: XAI_S2S_DEFAULT_VOICE.to_owned(),
        xai_speed: XAI_S2S_DEFAULT_SPEED,
        xai_model: XAI_S2S_MODEL_DEFAULT.to_owned(),
        barge_in: BargeInConfig::for_unit_tests(),
        phrases: DefaultPhrases::default(),
        tools: PersistedToolsConfig::default(),
        cascaded: PersistedCascadedConfig::default(),
        key_store: ProviderKeyStoreConfig::default(),
        config_path: Some(ws.config_path.clone()),
    };

    let engine = LocalEngineAdapter::new(
        MockStt::with_fixed("unused"),
        CapturingLlm {
            seen_system_prompts: Arc::clone(&captured_prompts),
        },
        MockTts::new(1, 160),
    );

    let daemon = ActorDaemon::spawn_with_tools(
        sup_cfg,
        duplex,
        playback_ctrl,
        sleep_gate,
        VadSilenceTurnDetector::default(),
        engine,
        None,
        Arc::new(MockS2sProvider {
            state: Arc::clone(&s2s_state),
        }),
        Arc::new(|_, _| Ok(None)),
        ToolsBackends::default(),
    );
    let _ipc = TestIpcServer::start(ws.socket.clone(), &daemon);

    let mut sub = Client::connect(&ws.socket).expect("sub connect");
    sub.subscribe_events().expect("subscribe");
    let mut ctl = Client::connect(&ws.socket).expect("ctl connect");
    let mut seen = Vec::new();

    // 1. Local mode: receives FULL unclipped soul (including tail_marker) + `# Live Tool Execution Policy`.
    ctl.call(Command::WakeFromUi).expect("wake local");
    ctl.send_text_turn("hello").expect("local text turn");
    wait_for_event(
        &mut sub,
        "TurnCompleted(local long soul)",
        Duration::from_secs(3),
        &mut seen,
        |ev| matches!(ev, DaemonEvent::TurnCompleted { .. }),
    );
    let local_prompts = captured_prompts
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    assert_eq!(local_prompts.len(), 1);
    assert!(
        local_prompts[0].chars().count() > XAI_S2S_INSTRUCTIONS_MAX_CHARS,
        "Local backend should not clip soul instructions to xAI S2S 8000-char cap"
    );
    assert!(local_prompts[0].contains(tail_marker));
    assert!(local_prompts[0].contains("# Live Tool Execution Policy"));
    drop(local_prompts);

    // 2. Switch to xAI S2S while Awake: clips base soul to <= 8000 chars while keeping live policy intact.
    ctl.set_backend(VoiceBackend::XaiS2s, None)
        .expect("switch to xai-s2s");
    let s2s_update = s2s_state.wait_for_sent("s2s clipped update", Duration::from_secs(2), |f| {
        f["type"] == "session.update"
    });
    let s2s_instr = s2s_update["session"]["instructions"]
        .as_str()
        .expect("s2s instructions");
    assert!(s2s_instr.chars().count() <= XAI_S2S_INSTRUCTIONS_MAX_CHARS);
    assert!(!s2s_instr.contains(tail_marker));
    assert!(s2s_instr.contains("# Live Tool Execution Policy"));
    assert!(s2s_instr.contains("NEVER verbally ask for permission"));

    daemon.shutdown();
}
