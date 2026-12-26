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
    ActorDaemon, BargeInConfig, LocalEngineAdapter, PersistedOrcaConfig, PersistedToolsConfig,
    PersistedVisionConfig, S2sProvider, SupervisorConfig, ToolsBackends, load_config_from,
    serve_with_handle,
};
use softwake_ipc::{
    BargeInSettings, Client, Command, DaemonEvent, Listener, ToolTierWire, ToolsSettings,
    VoiceBackend, VoiceState, WakePhrasesSettings, connect_stream,
};
use softwake_soul::SoulDir;
use softwake_state::CooldownConfig;
use softwake_tools::{
    AllowedAppConfig, ExecutionContext, McpServerConfig, McpTransport, ScreenCapturer, ToolError,
    ToolHandler, ToolOutput, ToolSpec, ToolTier, VisionAnalyzer,
};
use softwake_voice::{
    CancelToken, MockLlm, MockLlmStep, MockStt, MockTts, S2sFrame, S2sSocket, ToolCall,
    VadSilenceConfig, VadSilenceTurnDetector, VoiceError, XAI_S2S_DEFAULT_SPEED,
    XAI_S2S_DEFAULT_VOICE, XAI_S2S_MODEL_DEFAULT,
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
                    tier: ToolTierWire::ReadOnly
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
