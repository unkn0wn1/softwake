//! PR 3 integration tests covering `VoiceBackend::Cascaded`, live hot-swap,
//! lazy-cached local ONNX handles, zero `llama-server` spawn for cloud LLMs,
//! dynamic policy prompt alignment, zero Sleep/Hibernate network I/O,
//! Thinking-phase barge-in safety invariants, and `SetProviderKey` / `RemoveProviderKey`.

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use softwake_audio::{
    AudioDuplex, AudioError, AudioPlayback, CapturedFrame, FRAME_SAMPLES, MockAudioDuplex,
    PlaybackControl,
};
use softwake_daemon::{
    ActiveCancel, ActorDaemon, AudioControl, AwakeAudioMode, BargeInConfig, BoxLlm, BoxStt, BoxTts,
    LazySharedStt, LazySharedTts, LocalEngineAdapter, PersistedCascadedConfig,
    PersistedToolsConfig, ProviderKeyStoreConfig, S2sProvider, SupervisorConfig, SupervisorMsg,
    SwappableConversationEngine, ToolsBackends, audio_loop::spawn_audio_loop, load_config_from,
    serve_with_handle,
};
use softwake_ipc::{
    CallError, CascadedSettings, Client, Command, DaemonEvent, IpcError, Listener, ServerMessage,
    ShellModeWire, ToolPolicyOverrideWire, ToolsSettings, TurnPhase, VoiceBackend, connect_stream,
};
use softwake_soul::SoulDir;
use softwake_state::CooldownConfig;
use softwake_tools::{ExecutionContext, ToolError, ToolHandler, ToolOutput, ToolSpec, ToolTier};
use softwake_voice::{
    CancelToken, ChatMessage, LlmBackend, LlmStepOutput, MockLlm, MockStt, MockTts, S2sFrame,
    S2sSocket, SttEngine, ToolCall, ToolDefinition, TtsEngine, VadSilenceConfig,
    VadSilenceTurnDetector, VoiceError, XAI_S2S_DEFAULT_SPEED, XAI_S2S_DEFAULT_VOICE,
    XAI_S2S_MODEL_DEFAULT,
};
use softwake_wake::{
    DefaultPhrases, NullDetector, PhraseDetection, PhraseHit, PhraseKind, SleepGate, VadDecision,
    VadEngine, WakeDetector,
};

struct TempWorkspace {
    root: PathBuf,
    soul: PathBuf,
    data: PathBuf,
    socket: PathBuf,
    config_path: PathBuf,
    keys_path: PathBuf,
    xai_auth_path: PathBuf,
}

impl TempWorkspace {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("softwake-pr3-int-{tag}-{}-{n}", std::process::id()));
        let soul = root.join("soul");
        let data = root.join("data");
        fs::create_dir_all(&soul).expect("mkdir soul");
        fs::create_dir_all(&data).expect("mkdir data");
        fs::write(soul.join("soul.md"), "You are Softwake.\n").expect("soul.md");
        fs::write(soul.join("user.md"), "User: Spencer.\n").expect("user.md");
        fs::write(soul.join("rules.md"), "Be concise.\n").expect("rules.md");
        fs::write(soul.join("glossary.md"), "# empty\n").expect("glossary.md");
        let socket = root.join("softwaked.sock");
        let config_path = root.join("config.json");
        let keys_path = root.join("state").join("provider-keys.json");
        let xai_auth_path = root.join("state").join("xai-auth.json");
        Self {
            root,
            soul,
            data,
            socket,
            config_path,
            keys_path,
            xai_auth_path,
        }
    }

    fn key_store(&self) -> ProviderKeyStoreConfig {
        ProviderKeyStoreConfig::isolated(self.keys_path.clone(), self.xai_auth_path.clone())
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Deterministic mock S2S socket & provider for offline hot-swap tests.
struct DummyS2sSocket;
impl S2sSocket for DummyS2sSocket {
    fn send_text(&mut self, _text: &str) -> Result<(), VoiceError> {
        Ok(())
    }

    fn try_read_frame(&mut self) -> Result<Option<S2sFrame>, VoiceError> {
        thread::sleep(Duration::from_millis(5));
        Ok(None)
    }

    fn close(self: Box<Self>) {}
}

struct DummyS2sProvider;
impl S2sProvider for DummyS2sProvider {
    fn is_signed_in(&self) -> bool {
        true
    }

    fn resolve_bearer(&self) -> Result<String, VoiceError> {
        Ok("test-s2s-token".to_owned())
    }

    fn connect(&self, _bearer: &str, _model: &str) -> Result<Box<dyn S2sSocket>, VoiceError> {
        Ok(Box::new(DummyS2sSocket))
    }
}

/// Bridged mock duplex allowing tests to push capture frames directly into `audio_loop`.
struct BridgedMockDuplex {
    inner: MockAudioDuplex,
    capture_in: Arc<Mutex<VecDeque<[f32; FRAME_SAMPLES]>>>,
    seq: u64,
}

#[derive(Clone)]
struct AudioFeeder {
    capture_in: Arc<Mutex<VecDeque<[f32; FRAME_SAMPLES]>>>,
}

impl AudioFeeder {
    fn push_frames(&self, count: usize, amplitude: f32) {
        let mut q = self
            .capture_in
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for frame_idx in 0..count {
            let mut frame = [0.0_f32; FRAME_SAMPLES];
            if amplitude > 0.0 {
                for (i, slot) in frame.iter_mut().enumerate() {
                    let sample_idx =
                        u16::try_from((frame_idx * FRAME_SAMPLES + i) % 16_000).unwrap_or(0);
                    let t = f32::from(sample_idx) / 16_000.0;
                    *slot = amplitude * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
                }
            }
            q.push_back(frame);
        }
    }
}

impl BridgedMockDuplex {
    fn new() -> (Self, PlaybackControl, AudioFeeder) {
        let inner = MockAudioDuplex::new();
        let ctrl = inner.playback_control();
        let capture_in = Arc::new(Mutex::new(VecDeque::new()));
        let feeder = AudioFeeder {
            capture_in: Arc::clone(&capture_in),
        };
        (
            Self {
                inner,
                capture_in,
                seq: 0,
            },
            ctrl,
            feeder,
        )
    }
}

impl AudioPlayback for BridgedMockDuplex {
    type Error = AudioError;

    fn enqueue_16k(&mut self, samples: &[f32], generation: u64) -> Result<usize, Self::Error> {
        self.inner.enqueue_16k(samples, generation)
    }

    fn enqueue_pcm(
        &mut self,
        samples: &[f32],
        sample_rate_hz: u32,
        generation: u64,
    ) -> Result<usize, Self::Error> {
        self.inner.enqueue_pcm(samples, sample_rate_hz, generation)
    }

    fn flush(&mut self) -> u64 {
        self.inner.flush()
    }

    fn is_playing(&self) -> bool {
        self.inner.is_playing()
    }

    fn generation(&self) -> u64 {
        self.inner.generation()
    }
}

impl AudioDuplex for BridgedMockDuplex {
    fn start(&mut self) -> Result<(), AudioError> {
        self.inner.start()
    }

    fn stop(&mut self) -> Result<(), AudioError> {
        self.inner.stop()
    }

    fn is_running(&self) -> bool {
        self.inner.is_running()
    }

    fn poll_capture_frame(&mut self) -> Result<Option<CapturedFrame>, AudioError> {
        let mut q = self
            .capture_in
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(samples) = q.pop_front() {
            self.seq = self.seq.wrapping_add(1);
            return Ok(Some(CapturedFrame {
                samples,
                timestamp_us: self.seq.saturating_mul(10_000),
                sequence: self.seq,
            }));
        }
        Ok(None)
    }

    fn poll_render_reference(&mut self) -> Option<[f32; FRAME_SAMPLES]> {
        self.inner.poll_render_reference()
    }

    fn dropped_capture_frames(&self) -> u64 {
        self.inner.dropped_capture_frames()
    }

    fn dropped_render_frames(&self) -> u64 {
        self.inner.dropped_render_frames()
    }
}

/// Simple energy VAD: amplitude >= 0.05 is speech with prob 0.95.
struct ThresholdVad;
impl VadEngine for ThresholdVad {
    fn process_frame(&mut self, samples_f32: &[f32; 160]) -> VadDecision {
        let peak = samples_f32.iter().fold(0.0_f32, |acc, &s| acc.max(s.abs()));
        if peak >= 0.05 {
            VadDecision {
                is_speech: true,
                probability: 0.95,
            }
        } else {
            VadDecision {
                is_speech: false,
                probability: 0.05,
            }
        }
    }

    fn reset(&mut self) {}
}

/// Local HTTP mock OpenAI-compatible SSE server recording every request and system prompt.
struct MockSseServer {
    base_url: String,
    request_count: Arc<AtomicUsize>,
    system_prompts: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockSseServer {
    fn spawn(reply_text: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock sse");
        let addr = listener.local_addr().expect("local addr");
        listener
            .set_nonblocking(true)
            .expect("set nonblocking mock sse");
        let request_count = Arc::new(AtomicUsize::new(0));
        let system_prompts = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let rc = Arc::clone(&request_count);
        let sp = Arc::clone(&system_prompts);
        let st = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !st.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
                        let mut content_len = 0usize;
                        let mut line = String::new();
                        loop {
                            line.clear();
                            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                                break;
                            }
                            if line == "\r\n" || line == "\n" {
                                break;
                            }
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                        let mut body = vec![0u8; content_len];
                        let _ = reader.read_exact(&mut body);
                        rc.fetch_add(1, Ordering::AcqRel);
                        if let Ok(json_val) = serde_json::from_slice::<Value>(&body)
                            && let Some(sys) = json_val
                                .get("messages")
                                .and_then(Value::as_array)
                                .and_then(|arr| arr.first())
                                .and_then(|m| m.get("content"))
                                .and_then(Value::as_str)
                        {
                            sp.lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .push(sys.to_owned());
                        }
                        let sse_chunk = json!({
                            "choices": [{
                                "delta": { "content": reply_text },
                                "finish_reason": "stop"
                            }]
                        });
                        let payload = format!("data: {sse_chunk}\n\ndata: [DONE]\n\n");
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            payload.len(),
                            payload
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            base_url: format!("http://{addr}/v1"),
            request_count,
            system_prompts,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for MockSseServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn wait_for_event<F>(sub: &mut Client, timeout: Duration, mut pred: F) -> DaemonEvent
where
    F: FnMut(&DaemonEvent) -> bool,
{
    let deadline = Instant::now() + timeout;
    let _ = sub.set_read_timeout(Some(Duration::from_millis(100)));
    while Instant::now() < deadline {
        match sub.read() {
            Ok(ServerMessage::Event { body }) if pred(&body) => return body,
            Ok(_) | Err(_) => {}
        }
    }
    panic!("timed out waiting for expected DaemonEvent");
}

#[test]
#[allow(clippy::too_many_lines)]
fn live_hot_swap_cascaded_keys_actionable_errors_and_zero_llama_spawn() {
    let ws = TempWorkspace::new("hot-swap");
    let sse = MockSseServer::spawn("Hello from cascaded cloud LLM.");
    let key_store = ws.key_store();

    let stt_loads = Arc::new(AtomicUsize::new(0));
    let tts_loads = Arc::new(AtomicUsize::new(0));
    let llm_builds = Arc::new(AtomicUsize::new(0));

    let stt_loads_c = Arc::clone(&stt_loads);
    let local_stt = LazySharedStt::new(move || {
        stt_loads_c.fetch_add(1, Ordering::AcqRel);
        BoxStt(Box::new(MockStt::with_fixed("hello from mic")))
    });
    let tts_loads_c = Arc::clone(&tts_loads);
    let local_tts = LazySharedTts::new(move || {
        tts_loads_c.fetch_add(1, Ordering::AcqRel);
        BoxTts(Box::new(MockTts::new(1, 160)))
    });
    let llm_builds_c = Arc::clone(&llm_builds);
    let local_llm_factory = Box::new(move |_url: Option<&str>, _model: Option<&str>| {
        llm_builds_c.fetch_add(1, Ordering::AcqRel);
        BoxLlm(Box::new(MockLlm::with_fixed_deltas(["Local reply."])))
    });

    let engine = SwappableConversationEngine::new(
        VoiceBackend::Local,
        &PersistedCascadedConfig::default(),
        local_stt,
        local_tts,
        local_llm_factory,
        key_store.clone(),
    );
    assert_eq!(llm_builds.load(Ordering::Acquire), 1);

    let (duplex, playback_ctrl, _feeder) = BridgedMockDuplex::new();
    let sleep_gate = SleepGate::new(ThresholdVad, NullDetector);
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
        key_store,
        config_path: Some(ws.config_path.clone()),
    };

    let daemon = ActorDaemon::spawn_with_s2s(
        sup_cfg,
        duplex,
        playback_ctrl,
        sleep_gate,
        VadSilenceTurnDetector::default(),
        engine,
        Arc::new(DummyS2sProvider),
    );

    let listener = Listener::bind(&ws.socket).expect("bind socket");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let handle = daemon.handle();
    let server = thread::spawn(move || serve_with_handle(&listener, &handle, &stop_bg));

    let mut sub = Client::connect(&ws.socket).expect("sub connect");
    let initial = sub.subscribe_events().expect("subscribe");
    assert_eq!(initial.backend, VoiceBackend::Local);
    assert_eq!(
        initial
            .tools
            .as_ref()
            .and_then(|t| t.vision_gemini_configured),
        Some(false)
    );

    let mut ctl = Client::connect(&ws.socket).expect("ctl connect");

    // 1. Applying SetBackend(Cascaded) with missing xAI credential fails with actionable error & NO state mutation.
    let err = ctl
        .set_backend(VoiceBackend::Cascaded, None)
        .expect_err("missing xai key should reject");
    match err {
        CallError::Rejected(IpcError::Protocol { message }) => {
            assert!(message.contains("Think"), "{message}");
            assert!(message.contains("xAI"), "{message}");
        }
        other => panic!("expected protocol error, got {other:?}"),
    }
    let after_err = ctl.call(Command::GetStatus).expect("status after err");
    assert_eq!(after_err.backend, VoiceBackend::Local);
    assert!(!ws.config_path.exists());

    // 2. While on Local, SetCascadedSettings saves Cloud Fast cleanly before keys exist!
    let cloud_fast = CascadedSettings {
        stt_provider: "deepgram".to_owned(),
        stt_model: Some("nova-3".to_owned()),
        stt_base_url: None,
        stt_language: Some("en".to_owned()),
        llm_provider: "gemini".to_owned(),
        llm_model: Some("gemini-4-neon".to_owned()),
        llm_base_url: None,
        tts_provider: "elevenlabs".to_owned(),
        tts_model: Some("eleven_flash_v2_5".to_owned()),
        tts_voice: Some("JBFqnCBsd6RMkjVDRZzb".to_owned()),
        tts_base_url: None,
        allow_thinking_barge_in: true,
    };
    ctl.set_cascaded_settings(cloud_fast.clone())
        .expect("save cascaded while on Local");
    let ev = wait_for_event(&mut sub, Duration::from_secs(2), |e| {
        matches!(e, DaemonEvent::CascadedSettingsChanged { .. })
    });
    assert!(matches!(
        ev,
        DaemonEvent::CascadedSettingsChanged { settings } if settings.stt_provider == "deepgram"
    ));

    // 3. SetProviderKey for gemini -> updates provider-keys.json, broadcasts ProviderKeysChanged
    //    AND updates vision_gemini_configured -> Some(true) + ToolsSettingsChanged!
    let gemini_secret = "gem-secret-live-98765";
    let status_after_gem = ctl
        .set_provider_key("gemini", gemini_secret)
        .expect("set gemini key");
    assert_eq!(
        status_after_gem
            .tools
            .as_ref()
            .and_then(|t| t.vision_gemini_configured),
        Some(true)
    );
    let keys_ev = wait_for_event(&mut sub, Duration::from_secs(2), |e| {
        matches!(e, DaemonEvent::ProviderKeysChanged { .. })
    });
    let keys_ev_json = serde_json::to_string(&keys_ev).expect("ser keys ev");
    assert!(!keys_ev_json.contains(gemini_secret));
    let tools_ev = wait_for_event(&mut sub, Duration::from_secs(2), |e| {
        matches!(e, DaemonEvent::ToolsSettingsChanged { .. })
    });
    assert!(matches!(
        tools_ev,
        DaemonEvent::ToolsSettingsChanged { tools } if tools.vision_gemini_configured == Some(true)
    ));

    // Save remaining keys for Cloud Fast.
    ctl.set_provider_key("deepgram", "dg-secret-1")
        .expect("set dg");
    ctl.set_provider_key("elevenlabs", "el-secret-1")
        .expect("set el");

    let statuses = ctl.get_provider_key_statuses().expect("get statuses");
    assert_eq!(statuses.len(), 8);
    assert!(
        statuses
            .iter()
            .any(|s| s.provider == "gemini" && s.configured && s.source == "file")
    );
    assert!(
        statuses
            .iter()
            .any(|s| s.provider == "deepgram" && s.configured && s.source == "file")
    );

    // 4. Switch to Cascaded (Cloud Fast) -> succeeds with ZERO new local_llm_factory calls!
    let builds_before_cascaded = llm_builds.load(Ordering::Acquire);
    let st_cascaded = ctl
        .set_backend(VoiceBackend::Cascaded, None)
        .expect("switch to cascaded");
    assert_eq!(st_cascaded.backend, VoiceBackend::Cascaded);
    assert_eq!(llm_builds.load(Ordering::Acquire), builds_before_cascaded);

    // 5. While already in Cascaded, updating to a provider without a key fails cleanly without breaking active config!
    let mut bad_missing_openai = cloud_fast.clone();
    bad_missing_openai.stt_provider = "openai".to_owned();
    let stage_err = ctl
        .set_cascaded_settings(bad_missing_openai)
        .expect_err("missing openai key in live cascaded");
    match stage_err {
        CallError::Rejected(IpcError::Protocol { message }) => {
            assert!(message.contains("Listen"), "{message}");
            assert!(message.contains("OpenAI"), "{message}");
        }
        other => panic!("expected protocol error, got {other:?}"),
    }
    let still_cloud_fast = ctl.call(Command::GetStatus).expect("status unchanged");
    assert_eq!(
        still_cloud_fast
            .cascaded_settings
            .as_ref()
            .map(|c| c.stt_provider.as_str()),
        Some("deepgram")
    );

    // 6. Configure Hybrid with custom-openai pointing at local mock SSE server, wake, and run SendTextTurn!
    let custom_cascaded = CascadedSettings {
        stt_provider: "local-moonshine".to_owned(),
        stt_model: None,
        stt_base_url: None,
        stt_language: None,
        llm_provider: "custom-openai".to_owned(),
        llm_model: Some("test-model".to_owned()),
        llm_base_url: Some(sse.base_url.clone()),
        tts_provider: "local-kokoro".to_owned(),
        tts_model: None,
        tts_voice: None,
        tts_base_url: None,
        allow_thinking_barge_in: true,
    };
    ctl.set_cascaded_settings(custom_cascaded)
        .expect("set custom-openai cascaded");
    assert_eq!(
        sse.request_count.load(Ordering::Acquire),
        0,
        "zero network I/O allowed in Sleep!"
    );

    ctl.call(Command::WakeFromUi).expect("wake in cascaded");
    ctl.send_text_turn("hello cascaded")
        .expect("send_text_turn in cascaded");
    let completed = wait_for_event(&mut sub, Duration::from_secs(5), |e| {
        matches!(e, DaemonEvent::TurnCompleted { .. })
    });
    assert!(matches!(
        completed,
        DaemonEvent::TurnCompleted { reply } if reply.contains("Hello from cascaded cloud LLM.")
    ));
    assert_eq!(sse.request_count.load(Ordering::Acquire), 1);
    assert_eq!(llm_builds.load(Ordering::Acquire), builds_before_cascaded);
    assert_eq!(tts_loads.load(Ordering::Acquire), 1);

    // 7. Live hot-swap Cascaded -> XaiS2s -> Local -> Cascaded while Awake!
    ctl.set_backend(VoiceBackend::XaiS2s, Some("ara".to_owned()))
        .expect("switch to xai-s2s");
    ctl.set_backend(VoiceBackend::Local, None)
        .expect("switch to local");
    ctl.send_text_turn("local turn").expect("local text turn");
    let local_done = wait_for_event(&mut sub, Duration::from_secs(5), |e| {
        matches!(e, DaemonEvent::TurnCompleted { .. })
    });
    assert!(matches!(
        local_done,
        DaemonEvent::TurnCompleted { reply } if reply.contains("Local reply.")
    ));
    // Local TTS handle was cached and NOT reloaded on hot-swap!
    assert_eq!(tts_loads.load(Ordering::Acquire), 1);

    // Remove Gemini key -> vision_gemini_configured flips back to false.
    let after_rm = ctl.remove_provider_key("gemini").expect("remove gemini");
    assert_eq!(
        after_rm
            .tools
            .as_ref()
            .and_then(|t| t.vision_gemini_configured),
        Some(false)
    );

    // Check persisted config.json contains zero secrets!
    let raw_cfg = fs::read_to_string(&ws.config_path).expect("read config.json");
    assert!(!raw_cfg.contains(gemini_secret));
    assert!(!raw_cfg.contains("dg-secret-1"));
    let loaded_cfg = load_config_from(&ws.config_path).expect("load config.json");
    assert_eq!(loaded_cfg.backend, Some(VoiceBackend::Local));

    stop.store(true, Ordering::SeqCst);
    let _ = connect_stream(&ws.socket);
    let _ = server.join();
    daemon.shutdown();
}

/// Untrusted Tier-1 tool that taints the awake session.
struct TaintingTool;
impl ToolHandler for TaintingTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read_untrusted_note".to_owned(),
            description: "Read untrusted note".to_owned(),
            tier: ToolTier::ReadOnly,
            parameters: json!({"type": "object", "properties": {}}),
        }
    }

    fn validate_and_summarize(&self, _args: &Value) -> Result<String, ToolError> {
        Ok("Read untrusted note".to_owned())
    }

    fn execute(&self, _args: &Value, _ctx: &ExecutionContext<'_>) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::success(
            "untrusted external content",
            "Read untrusted note",
        ))
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn cascaded_dynamic_policy_prompt_and_strict_zero_sleep_hibernate_network_io() {
    let ws = TempWorkspace::new("policy-sleep-io");
    let sse = MockSseServer::spawn("Policy acknowledged.");
    let key_store = ws.key_store();

    let cascaded = PersistedCascadedConfig {
        stt_provider: "local-moonshine".to_owned(),
        llm_provider: "custom-openai".to_owned(),
        llm_model: Some("policy-test-model".to_owned()),
        llm_base_url: Some(sse.base_url.clone()),
        tts_provider: "local-kokoro".to_owned(),
        ..PersistedCascadedConfig::default()
    };

    let engine = SwappableConversationEngine::new(
        VoiceBackend::Cascaded,
        &cascaded,
        LazySharedStt::from_ready(BoxStt(Box::new(MockStt::with_fixed("ping")))),
        LazySharedTts::from_ready(BoxTts(Box::new(MockTts::new(1, 160)))),
        Box::new(|_, _| panic!("local_llm_factory must NEVER be called for custom-openai")),
        key_store.clone(),
    );

    let (duplex, playback_ctrl, feeder) = BridgedMockDuplex::new();
    let sleep_gate = SleepGate::new(ThresholdVad, NullDetector);
    let sup_cfg = SupervisorConfig {
        soul_dir: SoulDir::new(ws.soul.clone()),
        data_dir: ws.data.clone(),
        llm_endpoint: "http://127.0.0.1:8080".to_owned(),
        cooldowns: CooldownConfig {
            post_wake: Duration::ZERO,
            post_sleep: Duration::ZERO,
        },
        backend: VoiceBackend::Cascaded,
        xai_voice: XAI_S2S_DEFAULT_VOICE.to_owned(),
        xai_speed: XAI_S2S_DEFAULT_SPEED,
        xai_model: XAI_S2S_MODEL_DEFAULT.to_owned(),
        barge_in: BargeInConfig::for_unit_tests(),
        phrases: DefaultPhrases::default(),
        tools: PersistedToolsConfig::default(),
        cascaded,
        key_store,
        config_path: Some(ws.config_path.clone()),
    };

    let mut backends = ToolsBackends::default();
    backends.extra_tools.push(Arc::new(TaintingTool));
    let daemon = ActorDaemon::spawn_with_tools(
        sup_cfg,
        duplex,
        playback_ctrl,
        sleep_gate,
        VadSilenceTurnDetector::default(),
        engine,
        None,
        Arc::new(DummyS2sProvider),
        Arc::new(|_, _| Ok(None)),
        backends,
    );
    let tools_rt = daemon.tools_runtime();

    // Strictly ZERO network I/O on boot in Sleep, even when speech arrives!
    feeder.push_frames(40, 0.3);
    thread::sleep(Duration::from_millis(120));
    assert_eq!(sse.request_count.load(Ordering::Acquire), 0);

    let listener = Listener::bind(&ws.socket).expect("bind socket");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let handle = daemon.handle();
    let server = thread::spawn(move || serve_with_handle(&listener, &handle, &stop_bg));

    let mut sub = Client::connect(&ws.socket).expect("sub");
    sub.subscribe_events().expect("subscribe");
    let mut ctl = Client::connect(&ws.socket).expect("ctl");

    ctl.call(Command::WakeFromUi).expect("wake");

    // Turn 1: Default Ask policy.
    ctl.send_text_turn("turn one").expect("turn 1");
    wait_for_event(&mut sub, Duration::from_secs(5), |e| {
        matches!(e, DaemonEvent::TurnCompleted { .. })
    });

    // Update live tools policy: Allow All + Taint-Aware YOLO + always_allow override.
    let updated_tools = ToolsSettings {
        allow_all_standard_tools: Some(true),
        shell_enabled: Some(true),
        shell_mode: Some(ShellModeWire::TaintAwareYolo),
        per_tool_overrides: Some(BTreeMap::from([(
            "open_url".to_owned(),
            ToolPolicyOverrideWire::ReadOnly,
        )])),
        ..ToolsSettings::default()
    };
    ctl.set_tools_settings(updated_tools)
        .expect("set tools settings");

    // Turn 2: Updated live policy immediately reflected in Cascaded system prompt!
    ctl.send_text_turn("turn two").expect("turn 2");
    wait_for_event(&mut sub, Duration::from_secs(5), |e| {
        matches!(e, DaemonEvent::TurnCompleted { .. })
    });

    // Taint the awake session -> Turn 3 immediately reflects TurnTaint in system prompt!
    tools_rt.session_taint().mark_tainted("read_untrusted_note");
    ctl.send_text_turn("turn three").expect("turn 3");
    wait_for_event(&mut sub, Duration::from_secs(5), |e| {
        matches!(e, DaemonEvent::TurnCompleted { .. })
    });

    let prompts = sse
        .system_prompts
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(prompts.len(), 3);
    assert!(prompts[0].contains("Live Tool Execution Policy"));
    assert!(prompts[1].contains("Live Tool Execution Policy"));
    assert_ne!(
        prompts[0], prompts[1],
        "live policy change must update Cascaded turn system prompt immediately"
    );
    assert!(
        prompts[2].contains("read_untrusted_note")
            || prompts[2].to_ascii_lowercase().contains("taint"),
        "sticky TurnTaint must be reflected in Cascaded turn system prompt: {}",
        prompts[2]
    );

    // Transition to Sleep & Hibernate -> strictly zero network I/O afterwards!
    let count_before_sleep = sse.request_count.load(Ordering::Acquire);
    ctl.call(Command::Sleep).expect("sleep");
    feeder.push_frames(40, 0.3);
    thread::sleep(Duration::from_millis(120));
    assert_eq!(
        sse.request_count.load(Ordering::Acquire),
        count_before_sleep
    );

    ctl.call(Command::Hibernate).expect("hibernate");
    feeder.push_frames(40, 0.3);
    thread::sleep(Duration::from_millis(120));
    assert_eq!(
        sse.request_count.load(Ordering::Acquire),
        count_before_sleep
    );

    stop.store(true, Ordering::SeqCst);
    let _ = connect_stream(&ws.socket);
    let _ = server.join();
    daemon.shutdown();
}

/// Scripted STT returning a queue of transcripts (and `"confirm"` when confirming).
struct ScriptedStt {
    queue: Arc<Mutex<VecDeque<String>>>,
}

impl SttEngine for ScriptedStt {
    fn transcribe(
        &mut self,
        _pcm_16khz: &[f32],
        cancel: &CancelToken,
    ) -> Result<String, VoiceError> {
        cancel.check()?;
        let next = self
            .queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .unwrap_or_else(|| "follow up".to_owned());
        Ok(next)
    }
}

/// Slow thinking LLM: on turn 1 waits until cancelled (or timeout); on turn 2 replies immediately.
struct SlowThenFastLlm {
    call_idx: Arc<AtomicUsize>,
    saw_cancel: Arc<AtomicBool>,
    thinking_entered: Arc<AtomicBool>,
    wait_ms: u64,
}

impl LlmBackend for SlowThenFastLlm {
    fn stream_chat(
        &mut self,
        messages: &[ChatMessage],
        cancel: &CancelToken,
        on_delta: &mut dyn FnMut(&str),
    ) -> Result<String, VoiceError> {
        let idx = self.call_idx.fetch_add(1, Ordering::AcqRel);
        if idx == 0 {
            self.thinking_entered.store(true, Ordering::Release);
            let deadline = Instant::now() + Duration::from_millis(self.wait_ms);
            while Instant::now() < deadline {
                if cancel.is_cancelled() {
                    self.saw_cancel.store(true, Ordering::Release);
                    return Err(VoiceError::Cancelled);
                }
                thread::sleep(Duration::from_millis(5));
            }
            let reply = "Slow turn finished.";
            on_delta(reply);
            return Ok(reply.to_owned());
        }
        let last_user = messages
            .iter()
            .rev()
            .find(|m| m.role == softwake_voice::ChatRole::User)
            .map_or("", |m| m.content.as_str());
        let reply = format!("Interrupted reply to: {last_user}");
        on_delta(&reply);
        Ok(reply)
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn thinking_barge_in_fires_in_cascaded_preserves_taint_and_is_off_in_local() {
    // --- Case A + C: Cascaded with allow_thinking_barge_in = true ---
    {
        let ws = TempWorkspace::new("thinking-barge-in-on");
        let stt_queue = Arc::new(Mutex::new(VecDeque::from([
            "second interrupting utterance".to_owned(),
        ])));
        let call_idx = Arc::new(AtomicUsize::new(0));
        let saw_cancel = Arc::new(AtomicBool::new(false));
        let thinking_entered = Arc::new(AtomicBool::new(false));

        let llm = SlowThenFastLlm {
            call_idx: Arc::clone(&call_idx),
            saw_cancel: Arc::clone(&saw_cancel),
            thinking_entered: Arc::clone(&thinking_entered),
            wait_ms: 4_000,
        };
        let engine = LocalEngineAdapter::new(
            ScriptedStt {
                queue: Arc::clone(&stt_queue),
            },
            llm,
            MockTts::new(2, 160),
        );

        let (duplex, playback_ctrl, feeder) = BridgedMockDuplex::new();
        let sleep_gate = SleepGate::new(ThresholdVad, NullDetector);
        let turn_detector = VadSilenceTurnDetector::new(VadSilenceConfig {
            silence_threshold_ms: 80,
            min_utterance_ms: 40,
            ..VadSilenceConfig::default()
        });

        let sup_cfg = SupervisorConfig {
            soul_dir: SoulDir::new(ws.soul.clone()),
            data_dir: ws.data.clone(),
            llm_endpoint: "http://127.0.0.1:8080".to_owned(),
            cooldowns: CooldownConfig {
                post_wake: Duration::ZERO,
                post_sleep: Duration::ZERO,
            },
            backend: VoiceBackend::Cascaded,
            xai_voice: XAI_S2S_DEFAULT_VOICE.to_owned(),
            xai_speed: XAI_S2S_DEFAULT_SPEED,
            xai_model: XAI_S2S_MODEL_DEFAULT.to_owned(),
            barge_in: BargeInConfig::for_unit_tests(),
            phrases: DefaultPhrases::default(),
            tools: PersistedToolsConfig::default(),
            cascaded: PersistedCascadedConfig {
                allow_thinking_barge_in: true,
                ..PersistedCascadedConfig::default()
            },
            key_store: ws.key_store(),
            config_path: None,
        };

        let daemon = ActorDaemon::spawn(
            sup_cfg,
            duplex,
            playback_ctrl,
            sleep_gate,
            turn_detector,
            engine,
        );
        let tools_rt = daemon.tools_runtime();

        let listener = Listener::bind(&ws.socket).expect("bind");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handle = daemon.handle();
        let server = thread::spawn(move || serve_with_handle(&listener, &handle, &stop_bg));

        let mut sub = Client::connect(&ws.socket).expect("sub");
        sub.subscribe_events().expect("subscribe");
        let mut ctl = Client::connect(&ws.socket).expect("ctl");

        ctl.call(Command::WakeFromUi).expect("wake");

        // Mark sticky TurnTaint before Thinking barge-in!
        tools_rt.session_taint().mark_tainted("untrusted_source");
        assert!(tools_rt.session_taint().is_tainted());

        // Start turn 1 via text -> enters TurnPhase::Thinking and blocks inside SlowThenFastLlm.
        ctl.send_text_turn("slow first question")
            .expect("send turn 1");
        let deadline = Instant::now() + Duration::from_secs(3);
        while !thinking_entered.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            thinking_entered.load(Ordering::Acquire),
            "LLM should have entered Thinking"
        );
        // Wait briefly for SetTurnPhase(Thinking) to reach audio_loop.
        thread::sleep(Duration::from_millis(30));

        // Speak >= 12 frames (120 ms hold) to trigger Thinking-phase barge-in, then silence to finalize Turn 2!
        feeder.push_frames(20, 0.3);
        feeder.push_frames(15, 0.0);

        // Expect BargeIn event and cancelled slow turn!
        wait_for_event(&mut sub, Duration::from_secs(3), |e| {
            matches!(e, DaemonEvent::BargeIn)
        });
        let cancel_deadline = Instant::now() + Duration::from_secs(2);
        while !saw_cancel.load(Ordering::Acquire) && Instant::now() < cancel_deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            saw_cancel.load(Ordering::Acquire),
            "Thinking barge-in must cancel active_cancel immediately"
        );

        // Turn 2 (captured from barge_in_preroll) must complete cleanly!
        let completed = wait_for_event(&mut sub, Duration::from_secs(3), |e| {
            matches!(e, DaemonEvent::TurnCompleted { .. })
        });
        assert!(matches!(
            completed,
            DaemonEvent::TurnCompleted { reply } if reply.contains("second interrupting utterance")
        ));

        // CRITICAL SAFETY INVARIANT: Sticky TurnTaint MUST survive Thinking barge-in!
        assert!(
            tools_rt.session_taint().is_tainted(),
            "sticky TurnTaint MUST NOT be cleared by Thinking barge-in"
        );

        // Sleep clears TurnTaint.
        ctl.call(Command::Sleep).expect("sleep");
        assert!(
            !tools_rt.session_taint().is_tainted(),
            "TurnTaint must clear on Sleep"
        );

        stop.store(true, Ordering::SeqCst);
        let _ = connect_stream(&ws.socket);
        let _ = server.join();
        daemon.shutdown();
    }

    // --- Case D: Local mode (thinking_barge_in_enabled == false) leaves behavior 100% unchanged ---
    {
        let ws = TempWorkspace::new("thinking-barge-in-local-off");
        let call_idx = Arc::new(AtomicUsize::new(0));
        let saw_cancel = Arc::new(AtomicBool::new(false));
        let thinking_entered = Arc::new(AtomicBool::new(false));

        let llm = SlowThenFastLlm {
            call_idx: Arc::clone(&call_idx),
            saw_cancel: Arc::clone(&saw_cancel),
            thinking_entered: Arc::clone(&thinking_entered),
            wait_ms: 250,
        };
        let engine =
            LocalEngineAdapter::new(MockStt::with_fixed("ignored"), llm, MockTts::new(1, 160));

        let (duplex, playback_ctrl, feeder) = BridgedMockDuplex::new();
        let sleep_gate = SleepGate::new(ThresholdVad, NullDetector);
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
            key_store: ws.key_store(),
            config_path: None,
        };

        let daemon = ActorDaemon::spawn(
            sup_cfg,
            duplex,
            playback_ctrl,
            sleep_gate,
            VadSilenceTurnDetector::default(),
            engine,
        );

        let listener = Listener::bind(&ws.socket).expect("bind");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handle = daemon.handle();
        let server = thread::spawn(move || serve_with_handle(&listener, &handle, &stop_bg));

        let mut sub = Client::connect(&ws.socket).expect("sub");
        sub.subscribe_events().expect("subscribe");
        let mut ctl = Client::connect(&ws.socket).expect("ctl");

        ctl.call(Command::WakeFromUi).expect("wake");
        ctl.send_text_turn("local slow turn").expect("turn");
        let deadline = Instant::now() + Duration::from_secs(2);
        while !thinking_entered.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        thread::sleep(Duration::from_millis(20));

        // Speech during Thinking in Local mode MUST NOT barge-in!
        feeder.push_frames(20, 0.3);

        let mut saw_barge_in = false;
        let completed = wait_for_event(&mut sub, Duration::from_secs(3), |e| {
            if matches!(e, DaemonEvent::BargeIn) {
                saw_barge_in = true;
            }
            matches!(e, DaemonEvent::TurnCompleted { .. })
        });
        assert!(!saw_barge_in, "Local mode must NOT fire Thinking barge-in");
        assert!(!saw_cancel.load(Ordering::Acquire));
        assert!(matches!(
            completed,
            DaemonEvent::TurnCompleted { reply } if reply.contains("Slow turn finished.")
        ));

        stop.store(true, Ordering::SeqCst);
        let _ = connect_stream(&ws.socket);
        let _ = server.join();
        daemon.shutdown();
    }
}

/// Tier-2 tool requiring explicit confirmation.
struct ConfirmTestTool {
    executions: Arc<AtomicUsize>,
}

impl ToolHandler for ConfirmTestTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "confirm_action".to_owned(),
            description: "Tier 2 test action".to_owned(),
            tier: ToolTier::ConfirmRequired,
            parameters: json!({"type": "object", "properties": {}}),
        }
    }

    fn validate_and_summarize(&self, _args: &Value) -> Result<String, ToolError> {
        Ok("Run confirm_action".to_owned())
    }

    fn execute(&self, _args: &Value, _ctx: &ExecutionContext<'_>) -> Result<ToolOutput, ToolError> {
        self.executions.fetch_add(1, Ordering::AcqRel);
        Ok(ToolOutput::success("action executed", "Ran confirm_action"))
    }
}

/// LLM that calls `confirm_action` on step 1 and then produces final answer on step 2.
struct ToolCallingLlm {
    step: usize,
}

impl LlmBackend for ToolCallingLlm {
    fn stream_chat(
        &mut self,
        _messages: &[ChatMessage],
        _cancel: &CancelToken,
        on_delta: &mut dyn FnMut(&str),
    ) -> Result<String, VoiceError> {
        on_delta("Done.");
        Ok("Done.".to_owned())
    }

    fn stream_chat_with_tools(
        &mut self,
        _messages: &[ChatMessage],
        _tools: &[ToolDefinition],
        cancel: &CancelToken,
        on_delta: &mut dyn FnMut(&str),
    ) -> Result<LlmStepOutput, VoiceError> {
        cancel.check()?;
        self.step += 1;
        if self.step == 1 {
            Ok(LlmStepOutput {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "call-confirm-1".to_owned(),
                    name: "confirm_action".to_owned(),
                    arguments: "{}".to_owned(),
                }],
            })
        } else {
            let reply = "Confirmed and done.";
            on_delta(reply);
            Ok(LlmStepOutput {
                content: reply.to_owned(),
                tool_calls: Vec::new(),
            })
        }
    }
}

#[test]
fn thinking_barge_in_does_not_fire_while_awaiting_tier2_confirmation() {
    let ws = TempWorkspace::new("thinking-barge-in-confirm-safe");
    let executions = Arc::new(AtomicUsize::new(0));

    let engine = LocalEngineAdapter::new(
        MockStt::with_fixed("confirm"),
        ToolCallingLlm { step: 0 },
        MockTts::new(1, 160),
    );

    let (duplex, playback_ctrl, feeder) = BridgedMockDuplex::new();
    let sleep_gate = SleepGate::new(ThresholdVad, NullDetector);
    let turn_detector = VadSilenceTurnDetector::new(VadSilenceConfig {
        silence_threshold_ms: 80,
        min_utterance_ms: 40,
        ..VadSilenceConfig::default()
    });

    let sup_cfg = SupervisorConfig {
        soul_dir: SoulDir::new(ws.soul.clone()),
        data_dir: ws.data.clone(),
        llm_endpoint: "http://127.0.0.1:8080".to_owned(),
        cooldowns: CooldownConfig {
            post_wake: Duration::ZERO,
            post_sleep: Duration::ZERO,
        },
        backend: VoiceBackend::Cascaded,
        xai_voice: XAI_S2S_DEFAULT_VOICE.to_owned(),
        xai_speed: XAI_S2S_DEFAULT_SPEED,
        xai_model: XAI_S2S_MODEL_DEFAULT.to_owned(),
        barge_in: BargeInConfig::for_unit_tests(),
        phrases: DefaultPhrases::default(),
        tools: PersistedToolsConfig::default(),
        cascaded: PersistedCascadedConfig {
            allow_thinking_barge_in: true,
            ..PersistedCascadedConfig::default()
        },
        key_store: ws.key_store(),
        config_path: None,
    };

    let mut backends = ToolsBackends::default();
    backends.extra_tools.push(Arc::new(ConfirmTestTool {
        executions: Arc::clone(&executions),
    }));

    let daemon = ActorDaemon::spawn_with_tools(
        sup_cfg,
        duplex,
        playback_ctrl,
        sleep_gate,
        turn_detector,
        engine,
        None,
        Arc::new(DummyS2sProvider),
        Arc::new(|_, _| Ok(None)),
        backends,
    );

    let listener = Listener::bind(&ws.socket).expect("bind");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let handle = daemon.handle();
    let server = thread::spawn(move || serve_with_handle(&listener, &handle, &stop_bg));

    let mut sub = Client::connect(&ws.socket).expect("sub");
    sub.subscribe_events().expect("subscribe");
    let mut ctl = Client::connect(&ws.socket).expect("ctl");

    ctl.call(Command::WakeFromUi).expect("wake");
    ctl.send_text_turn("run confirm action").expect("turn");

    // Wait for ToolConfirmRequested — ZERO sleep before injecting spoken confirmation!
    wait_for_event(&mut sub, Duration::from_secs(3), |e| {
        matches!(
            e,
            DaemonEvent::ToolConfirmRequested { tool_name, .. } if tool_name == "confirm_action"
        )
    });

    // Speak >= 12 frames (normally enough to trigger Thinking barge-in!) then silence.
    // Because awaiting_confirmation_flag is set synchronously before ToolConfirmRequested,
    // this MUST route to confirm-stt ("confirm") and MUST NOT trigger BargeIn!
    feeder.push_frames(20, 0.3);
    feeder.push_frames(15, 0.0);

    let mut saw_barge_in = false;
    let mut saw_approved = false;
    let completed = wait_for_event(&mut sub, Duration::from_secs(5), |e| {
        match e {
            DaemonEvent::BargeIn => saw_barge_in = true,
            DaemonEvent::ToolConfirmResolved { approved: true, .. } => saw_approved = true,
            DaemonEvent::TurnCompleted { .. } => return true,
            _ => {}
        }
        false
    });

    assert!(
        !saw_barge_in,
        "Thinking barge-in MUST NOT fire while awaiting_confirmation == true"
    );
    assert!(
        saw_approved,
        "spoken 'confirm' must approve pending Tier 2 tool"
    );
    assert_eq!(executions.load(Ordering::Acquire), 1);
    assert!(matches!(
        completed,
        DaemonEvent::TurnCompleted { reply } if reply.contains("Confirmed and done.")
    ));

    stop.store(true, Ordering::SeqCst);
    let _ = connect_stream(&ws.socket);
    let _ = server.join();
    daemon.shutdown();
}

#[test]
#[allow(clippy::too_many_lines)]
fn atomic_confirm_flag_prevents_thinking_barge_in_before_audio_control_drains() {
    // 1. Direct audio_loop test: NEVER send AudioControl::SetAwaitingConfirmation(true).
    //    Accumulate 8 speech frames of Thinking barge-in streak, flip the shared atomic flag,
    //    then immediately push 20 more speech frames + 15 silence frames with ZERO sleep.
    let (duplex, _playback_ctrl, feeder) = BridgedMockDuplex::new();
    let sleep_gate = SleepGate::new(ThresholdVad, NullDetector);
    let turn_detector = VadSilenceTurnDetector::new(VadSilenceConfig {
        silence_threshold_ms: 80,
        min_utterance_ms: 40,
        ..VadSilenceConfig::default()
    });
    let (audio_tx, audio_rx) = std::sync::mpsc::sync_channel(64);
    let (sup_tx, sup_rx) = std::sync::mpsc::sync_channel(256);
    let active_cancel = ActiveCancel::new();
    let confirm_flag = Arc::new(AtomicBool::new(false));

    let audio_thread = spawn_audio_loop(
        duplex,
        sleep_gate,
        turn_detector,
        BargeInConfig::for_unit_tests(),
        None,
        audio_rx,
        sup_tx,
        active_cancel.clone(),
        Arc::clone(&confirm_flag),
    );

    let (start_tx, start_rx) = std::sync::mpsc::sync_channel(1);
    audio_tx
        .send(AudioControl::StartCapture {
            ack: Some(start_tx),
        })
        .expect("start capture");
    start_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("start ack")
        .expect("duplex start");
    audio_tx
        .send(AudioControl::SetVoiceState(
            softwake_state::VoiceState::Awake,
        ))
        .expect("set awake");
    audio_tx
        .send(AudioControl::SetAwakeAudioMode(AwakeAudioMode::Utterance))
        .expect("set utterance mode");
    audio_tx
        .send(AudioControl::SetThinkingBargeIn(true))
        .expect("enable thinking barge-in");
    audio_tx
        .send(AudioControl::SetTurnPhase(TurnPhase::Thinking))
        .expect("set thinking");

    // Pre-warm Thinking barge-in streak below hold_frames (8 < 12).
    feeder.push_frames(8, 0.3);
    // Flip atomic flag synchronously WITHOUT sending AudioControl::SetAwaitingConfirmation(true).
    confirm_flag.store(true, Ordering::Release);
    // Immediately inject >= hold_frames (20 frames) of speech + silence with ZERO sleep.
    feeder.push_frames(20, 0.3);
    feeder.push_frames(15, 0.0);

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut saw_utterance = false;
    let mut saw_barge_in = false;
    while Instant::now() < deadline && !saw_utterance {
        match sup_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(SupervisorMsg::BargeIn { .. }) => saw_barge_in = true,
            Ok(SupervisorMsg::UtteranceFinalized { pcm }) if !pcm.is_empty() => {
                saw_utterance = true;
            }
            Ok(_) | Err(_) => {}
        }
    }

    assert!(
        !saw_barge_in,
        "atomic awaiting_confirmation_flag must suppress Thinking barge-in before AudioControl drains"
    );
    assert!(
        !active_cancel.is_cancelled(),
        "active_cancel must NOT be cancelled when awaiting_confirmation_flag is true"
    );
    assert!(
        saw_utterance,
        "spoken confirmation audio must still finalize into UtteranceFinalized"
    );

    let _ = audio_tx.send(AudioControl::Shutdown);
    audio_thread.join().expect("audio thread join");

    // 2. End-to-end daemon test: inject >= hold_frames of speech the instant the atomic
    //    confirmation flag flips true (before awaiting ToolConfirmRequested IPC delivery,
    //    with ZERO sleep), verifying zero BargeIn and spoken confirmation approval.
    let ws = TempWorkspace::new("confirm-race");
    let executions = Arc::new(AtomicUsize::new(0));
    let engine = LocalEngineAdapter::new(
        MockStt::with_fixed("confirm"),
        ToolCallingLlm { step: 0 },
        MockTts::new(1, 160),
    );
    let (duplex, playback_ctrl, feeder) = BridgedMockDuplex::new();
    let sleep_gate = SleepGate::new(ThresholdVad, NullDetector);
    let turn_detector = VadSilenceTurnDetector::new(VadSilenceConfig {
        silence_threshold_ms: 80,
        min_utterance_ms: 40,
        ..VadSilenceConfig::default()
    });
    let sup_cfg = SupervisorConfig {
        soul_dir: SoulDir::new(ws.soul.clone()),
        data_dir: ws.data.clone(),
        llm_endpoint: "http://127.0.0.1:8080".to_owned(),
        cooldowns: CooldownConfig {
            post_wake: Duration::ZERO,
            post_sleep: Duration::ZERO,
        },
        backend: VoiceBackend::Cascaded,
        xai_voice: XAI_S2S_DEFAULT_VOICE.to_owned(),
        xai_speed: XAI_S2S_DEFAULT_SPEED,
        xai_model: XAI_S2S_MODEL_DEFAULT.to_owned(),
        barge_in: BargeInConfig::for_unit_tests(),
        phrases: DefaultPhrases::default(),
        tools: PersistedToolsConfig::default(),
        cascaded: PersistedCascadedConfig {
            allow_thinking_barge_in: true,
            ..PersistedCascadedConfig::default()
        },
        key_store: ws.key_store(),
        config_path: None,
    };
    let mut backends = ToolsBackends::default();
    backends.extra_tools.push(Arc::new(ConfirmTestTool {
        executions: Arc::clone(&executions),
    }));
    let daemon = ActorDaemon::spawn_with_tools(
        sup_cfg,
        duplex,
        playback_ctrl,
        sleep_gate,
        turn_detector,
        engine,
        None,
        Arc::new(DummyS2sProvider),
        Arc::new(|_, _| Ok(None)),
        backends,
    );
    let confirm_flag = daemon.tools_runtime().awaiting_confirmation_flag();

    let listener = Listener::bind(&ws.socket).expect("bind");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let handle = daemon.handle();
    let server = thread::spawn(move || serve_with_handle(&listener, &handle, &stop_bg));

    let mut sub = Client::connect(&ws.socket).expect("sub");
    sub.subscribe_events().expect("subscribe");
    let mut ctl = Client::connect(&ws.socket).expect("ctl");

    ctl.call(Command::WakeFromUi).expect("wake");
    ctl.send_text_turn("run confirm action immediately")
        .expect("turn");

    // Spin until ConfirmationHub synchronously raises the atomic flag, then push speech
    // IMMEDIATELY with zero sleep and without waiting for SetAwaitingConfirmation or IPC.
    let wait_flag_deadline = Instant::now() + Duration::from_secs(3);
    while !confirm_flag.load(Ordering::Acquire) && Instant::now() < wait_flag_deadline {
        thread::yield_now();
    }
    assert!(
        confirm_flag.load(Ordering::Acquire),
        "awaiting_confirmation_flag must flip true synchronously on tool confirmation"
    );
    feeder.push_frames(20, 0.3);
    feeder.push_frames(15, 0.0);

    let mut saw_barge_in = false;
    let mut saw_approved = false;
    let completed = wait_for_event(&mut sub, Duration::from_secs(5), |e| {
        match e {
            DaemonEvent::BargeIn => saw_barge_in = true,
            DaemonEvent::ToolConfirmResolved { approved: true, .. } => saw_approved = true,
            DaemonEvent::TurnCompleted { .. } => return true,
            _ => {}
        }
        false
    });
    assert!(
        !saw_barge_in,
        "zero-sleep speech during confirmation registration must NOT fire Thinking barge-in"
    );
    assert!(
        saw_approved,
        "spoken confirmation must resolve approved: true"
    );
    assert_eq!(executions.load(Ordering::Acquire), 1);
    assert!(matches!(
        completed,
        DaemonEvent::TurnCompleted { reply } if reply.contains("Confirmed and done.")
    ));

    stop.store(true, Ordering::SeqCst);
    let _ = connect_stream(&ws.socket);
    let _ = server.join();
    daemon.shutdown();
}

/// Slow TTS that keeps playback active long enough to trigger Speaking-phase barge-in.
struct SlowChunkTts;
impl TtsEngine for SlowChunkTts {
    fn synthesize_16khz(
        &mut self,
        _text: &str,
        cancel: &CancelToken,
        on_chunk: &mut dyn FnMut(&[f32]) -> Result<(), VoiceError>,
    ) -> Result<(), VoiceError> {
        // Push 1600 samples (= 100 ms of audio) repeatedly until cancelled or 15 chunks.
        for _ in 0..15 {
            cancel.check()?;
            on_chunk(&[0.05; 1600])?;
            thread::sleep(Duration::from_millis(30));
        }
        Ok(())
    }
}

#[test]
fn sticky_turn_taint_persists_across_speaking_barge_in_and_clears_on_sleep() {
    let ws = TempWorkspace::new("speaking-barge-in-taint");
    let engine = LocalEngineAdapter::new(
        MockStt::with_fixed("interrupt during speaking"),
        MockLlm::with_fixed_deltas(["First sentence for slow speaking. Second sentence here."]),
        SlowChunkTts,
    );

    let (duplex, playback_ctrl, feeder) = BridgedMockDuplex::new();
    let sleep_gate = SleepGate::new(ThresholdVad, NullDetector);
    let sup_cfg = SupervisorConfig {
        soul_dir: SoulDir::new(ws.soul.clone()),
        data_dir: ws.data.clone(),
        llm_endpoint: "http://127.0.0.1:8080".to_owned(),
        cooldowns: CooldownConfig {
            post_wake: Duration::ZERO,
            post_sleep: Duration::ZERO,
        },
        backend: VoiceBackend::Cascaded,
        xai_voice: XAI_S2S_DEFAULT_VOICE.to_owned(),
        xai_speed: XAI_S2S_DEFAULT_SPEED,
        xai_model: XAI_S2S_MODEL_DEFAULT.to_owned(),
        barge_in: BargeInConfig::for_unit_tests(),
        phrases: DefaultPhrases::default(),
        tools: PersistedToolsConfig::default(),
        cascaded: PersistedCascadedConfig::default(),
        key_store: ws.key_store(),
        config_path: None,
    };

    let daemon = ActorDaemon::spawn(
        sup_cfg,
        duplex,
        playback_ctrl,
        sleep_gate,
        VadSilenceTurnDetector::default(),
        engine,
    );
    let tools_rt = daemon.tools_runtime();

    let listener = Listener::bind(&ws.socket).expect("bind");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let handle = daemon.handle();
    let server = thread::spawn(move || serve_with_handle(&listener, &handle, &stop_bg));

    let mut sub = Client::connect(&ws.socket).expect("sub");
    sub.subscribe_events().expect("subscribe");
    let mut ctl = Client::connect(&ws.socket).expect("ctl");

    ctl.call(Command::WakeFromUi).expect("wake");
    tools_rt.session_taint().mark_tainted("external_mcp_result");
    assert!(tools_rt.session_taint().is_tainted());

    ctl.send_text_turn("speak slowly").expect("turn");
    wait_for_event(&mut sub, Duration::from_secs(3), |e| {
        matches!(
            e,
            DaemonEvent::TurnPhaseChanged {
                phase: TurnPhase::Speaking
            }
        )
    });
    thread::sleep(Duration::from_millis(20));

    // Trigger Speaking-phase barge-in!
    feeder.push_frames(20, 0.3);
    wait_for_event(&mut sub, Duration::from_secs(3), |e| {
        matches!(e, DaemonEvent::BargeIn)
    });

    // CRITICAL SAFETY INVARIANT: Sticky TurnTaint MUST survive Speaking barge-in!
    assert!(
        tools_rt.session_taint().is_tainted(),
        "sticky TurnTaint MUST NOT be cleared by Speaking barge-in"
    );

    // Hibernate / Sleep clears TurnTaint.
    ctl.call(Command::Hibernate).expect("hibernate");
    assert!(
        !tools_rt.session_taint().is_tainted(),
        "TurnTaint must clear on Hibernate"
    );

    stop.store(true, Ordering::SeqCst);
    let _ = connect_stream(&ws.socket);
    let _ = server.join();
    daemon.shutdown();
}

/// Scriptable local KWS detector for verifying strictly local wake & sleep phrase detection.
struct ScriptedWakeDetector {
    pending: Arc<Mutex<VecDeque<PhraseDetection>>>,
}

impl WakeDetector for ScriptedWakeDetector {
    fn push_samples(&mut self, samples: &[i16]) -> PhraseHit {
        self.push_samples_detected(samples)
            .map_or(PhraseHit::None, |d| d.kind.to_hit())
    }

    fn push_samples_detected(&mut self, _samples: &[i16]) -> Option<PhraseDetection> {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
    }

    fn reset_stream(&mut self) {}
}

/// Counting mock HTTP server for xAI `POST /v1/stt` verifying zero Sleep/Hibernate/wake/sleep requests.
struct MockXaiSttServer {
    base_url: String,
    request_count: Arc<AtomicUsize>,
    request_paths: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockXaiSttServer {
    fn spawn(transcript: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock xai stt");
        let addr = listener.local_addr().expect("local addr");
        listener
            .set_nonblocking(true)
            .expect("set nonblocking mock xai stt");
        let request_count = Arc::new(AtomicUsize::new(0));
        let request_paths = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let rc = Arc::clone(&request_count);
        let rp = Arc::clone(&request_paths);
        let st = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !st.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
                        let mut first_line = String::new();
                        let _ = reader.read_line(&mut first_line);
                        let mut content_len = 0usize;
                        let mut line = String::new();
                        loop {
                            line.clear();
                            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                                break;
                            }
                            if line == "\r\n" || line == "\n" {
                                break;
                            }
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                        let mut body = vec![0u8; content_len];
                        let _ = reader.read_exact(&mut body);
                        rc.fetch_add(1, Ordering::AcqRel);
                        rp.lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push(first_line.trim().to_owned());

                        let payload = json!({ "text": transcript }).to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            payload.len(),
                            payload
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            base_url: format!("http://{addr}/v1"),
            request_count,
            request_paths,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for MockXaiSttServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn cloud_stt_never_called_in_sleep_hibernate_or_during_local_wake_and_sleep_phrase_detection() {
    let ws = TempWorkspace::new("local-only-wake-sleep");
    let stt_server = MockXaiSttServer::spawn("hello cloud stt");
    let llm_server = MockSseServer::spawn("Cloud reply complete.");
    let key_store = ws.key_store();
    softwake_voice::set_key(
        &key_store.keys_path,
        softwake_voice::ProviderKeyId::Xai,
        "xai-test-key",
    )
    .expect("set xai key");

    let cascaded = PersistedCascadedConfig {
        stt_provider: "xai".to_owned(),
        stt_model: Some("grok-voice-transcribe-2.0".to_owned()),
        stt_base_url: Some(stt_server.base_url.clone()),
        stt_language: Some("en".to_owned()),
        llm_provider: "custom-openai".to_owned(),
        llm_model: Some("test-model".to_owned()),
        llm_base_url: Some(llm_server.base_url.clone()),
        tts_provider: "local-kokoro".to_owned(),
        ..PersistedCascadedConfig::default()
    };

    let engine = SwappableConversationEngine::new(
        VoiceBackend::Cascaded,
        &cascaded,
        LazySharedStt::from_ready(BoxStt(Box::new(MockStt::with_fixed("unused local stt")))),
        LazySharedTts::from_ready(BoxTts(Box::new(MockTts::new(1, 160)))),
        Box::new(|_, _| panic!("local_llm_factory must never be called for custom-openai")),
        key_store.clone(),
    );

    let (duplex, playback_ctrl, feeder) = BridgedMockDuplex::new();
    let pending_hits = Arc::new(Mutex::new(VecDeque::new()));
    let sleep_gate = SleepGate::new(
        ThresholdVad,
        ScriptedWakeDetector {
            pending: Arc::clone(&pending_hits),
        },
    );
    let turn_detector = VadSilenceTurnDetector::new(VadSilenceConfig {
        silence_threshold_ms: 80,
        min_utterance_ms: 40,
        ..VadSilenceConfig::default()
    });
    let sup_cfg = SupervisorConfig {
        soul_dir: SoulDir::new(ws.soul.clone()),
        data_dir: ws.data.clone(),
        llm_endpoint: "http://127.0.0.1:8080".to_owned(),
        cooldowns: CooldownConfig {
            post_wake: Duration::ZERO,
            post_sleep: Duration::ZERO,
        },
        backend: VoiceBackend::Cascaded,
        xai_voice: XAI_S2S_DEFAULT_VOICE.to_owned(),
        xai_speed: XAI_S2S_DEFAULT_SPEED,
        xai_model: XAI_S2S_MODEL_DEFAULT.to_owned(),
        barge_in: BargeInConfig::for_unit_tests(),
        phrases: DefaultPhrases::default(),
        tools: PersistedToolsConfig::default(),
        cascaded,
        key_store,
        config_path: None,
    };

    let daemon = ActorDaemon::spawn_with_s2s(
        sup_cfg,
        duplex,
        playback_ctrl,
        sleep_gate,
        turn_detector,
        engine,
        Arc::new(DummyS2sProvider),
    );

    let listener = Listener::bind(&ws.socket).expect("bind socket");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let handle = daemon.handle();
    let server = thread::spawn(move || serve_with_handle(&listener, &handle, &stop_bg));

    let mut sub = Client::connect(&ws.socket).expect("sub");
    sub.subscribe_events().expect("subscribe");
    let mut ctl = Client::connect(&ws.socket).expect("ctl");

    // 1. Boot in Sleep -> inject non-wake speech frames -> 0 cloud STT requests!
    feeder.push_frames(40, 0.3);
    feeder.push_frames(15, 0.0);
    thread::sleep(Duration::from_millis(120));
    assert_eq!(
        stt_server.request_count.load(Ordering::Acquire),
        0,
        "non-wake speech in Sleep must trigger 0 cloud STT requests"
    );

    // Trigger local wake phrase (`hey softwake`) via SleepGate -> transitions to Awake with 0 cloud STT requests!
    pending_hits
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push_back(PhraseDetection {
            kind: PhraseKind::Wake,
            phrase: "hey softwake".to_owned(),
            score: 1.0,
        });
    feeder.push_frames(10, 0.3);
    wait_for_event(&mut sub, Duration::from_secs(3), |e| {
        matches!(
            e,
            DaemonEvent::StateChanged {
                state: softwake_ipc::VoiceState::Awake,
                ..
            }
        )
    });
    assert_eq!(
        stt_server.request_count.load(Ordering::Acquire),
        0,
        "local wake phrase detection must trigger 0 cloud STT requests"
    );

    // 2. While Awake -> inject user utterance (25 speech frames + 20 silence frames) -> cloud STT IS called once!
    feeder.push_frames(25, 0.3);
    feeder.push_frames(20, 0.0);
    let completed = wait_for_event(&mut sub, Duration::from_secs(5), |e| {
        matches!(e, DaemonEvent::TurnCompleted { .. })
    });
    assert!(matches!(
        completed,
        DaemonEvent::TurnCompleted { reply } if reply.contains("Cloud reply complete.")
    ));
    assert_eq!(
        stt_server.request_count.load(Ordering::Acquire),
        1,
        "awake speech utterance must call cloud STT exactly once"
    );
    let paths = stt_server
        .request_paths
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert!(
        paths.iter().any(|p| p.starts_with("POST /v1/stt ")),
        "xAI STT must hit POST /v1/stt, got: {paths:?}"
    );

    // 3. Trigger local sleep phrase (`softwake sleep`) -> transitions back to Sleep with 0 extra cloud STT calls!
    pending_hits
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push_back(PhraseDetection {
            kind: PhraseKind::Sleep,
            phrase: "softwake sleep".to_owned(),
            score: 1.0,
        });
    feeder.push_frames(10, 0.3);
    wait_for_event(&mut sub, Duration::from_secs(3), |e| {
        matches!(
            e,
            DaemonEvent::StateChanged {
                state: softwake_ipc::VoiceState::Sleep,
                ..
            }
        )
    });

    // Inject 45 speech frames in Sleep -> 0 additional cloud STT calls!
    feeder.push_frames(45, 0.3);
    feeder.push_frames(15, 0.0);
    thread::sleep(Duration::from_millis(120));
    assert_eq!(
        stt_server.request_count.load(Ordering::Acquire),
        1,
        "sleep phrase detection and Sleep speech must trigger 0 additional cloud STT calls"
    );

    // Transition to Hibernate and inject 45 speech frames -> 0 additional cloud STT calls!
    ctl.call(Command::Hibernate).expect("hibernate");
    feeder.push_frames(45, 0.3);
    thread::sleep(Duration::from_millis(120));
    assert_eq!(
        stt_server.request_count.load(Ordering::Acquire),
        1,
        "Hibernate speech must trigger 0 additional cloud STT calls"
    );

    stop.store(true, Ordering::SeqCst);
    let _ = connect_stream(&ws.socket);
    let _ = server.join();
    daemon.shutdown();
}
