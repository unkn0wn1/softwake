//! Deterministic end-to-end Phase-1 voice loop integration tests.
//!
//! Exercises the real three-thread `ActorDaemon` (`audio_loop`, `supervisor`,
//! `worker`) over a real `softwake-ipc` listener with push-event subscriptions
//! and deterministic mock audio, VAD, KWS, STT, LLM, and TTS backends.
//!
//! Proves all 7 Phase-1 invariants:
//! 1. Strict `Sleep` boot with 0 STT/LLM/TTS calls.
//! 2. Silent + non-wake speech in `Sleep` produce 0 STT/LLM/TTS calls.
//! 3. Wake phrase (`"hey softwake"`) -> `Awake`, local `Earcon::Wake`, push IPC
//!    `WakeDetected` + `StateChanged`.
//! 4. Awake speech utterance -> STT -> streaming LLM -> TTS into `AudioPlayback`
//!    + push IPC `Transcript`, `AssistantDelta`, `TurnCompleted`.
//! 5. Mid-TTS AEC-clean barge-in: flushes `AudioPlayback` in <20 ms, cancels
//!    active `CancelToken`, emits push IPC `BargeIn`, and seamlessly runs the
//!    interrupting utterance without blocking.
//! 6. Sleep phrase (`"softwake sleep"`) -> synchronously cancels, flushes,
//!    plays local `Earcon::Sleep`, calls `ConversationEngine::shutdown()`, and
//!    returns to `Sleep` with 0 subsequent voice/LLM calls.
//! 7. `Hibernate` stops capture completely and rejects wake phrases until
//!    `UiResume` returns to `Sleep`.

use std::collections::VecDeque;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use softwake_audio::{
    AudioDuplex, AudioError, AudioPlayback, CapturedFrame, Earcon, FRAME_SAMPLES, MockAudioDuplex,
    PlaybackControl,
};
use softwake_daemon::{
    ActorDaemon, LocalEngineAdapter, S2sProvider, SupervisorConfig, serve_with_handle,
};
use softwake_ipc::{
    CallError, Client, Command, DaemonEvent, IpcError, Listener, ServerMessage, TurnPhase,
    VoiceBackend, VoiceState, connect_stream,
};
use softwake_soul::SoulDir;
use softwake_state::CooldownConfig;
use softwake_voice::{
    CancelToken, ChatMessage, LlmBackend, MockStt, MockTts, S2sFrame, S2sSocket, SttEngine,
    TtsEngine, VadSilenceConfig, VadSilenceTurnDetector, VoiceError, XAI_S2S_DEFAULT_SPEED,
    XAI_S2S_DEFAULT_VOICE, XAI_S2S_MODEL_DEFAULT,
};
use softwake_wake::{
    PhraseDetection, PhraseHit, PhraseKind, SleepGate, SleepGateConfig, VadDecision, VadEngine,
    WakeDetector,
};

struct TempWorkspace {
    root: PathBuf,
    soul: PathBuf,
    data: PathBuf,
    socket: PathBuf,
}

impl TempWorkspace {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("softwake-e2e-{tag}-{}-{n}", std::process::id()));
        let soul = root.join("soul");
        let data = root.join("data");
        fs::create_dir_all(&soul).expect("mkdir soul");
        fs::create_dir_all(&data).expect("mkdir data");
        fs::write(soul.join("soul.md"), "You are Softwake.\n").expect("soul.md");
        fs::write(soul.join("user.md"), "Name: Spencer.\n").expect("user.md");
        fs::write(soul.join("rules.md"), "Keep replies concise.\n").expect("rules.md");
        fs::write(soul.join("glossary.md"), "docs → /tmp/docs\n").expect("glossary.md");
        let socket = root.join("softwaked.sock");
        Self {
            root,
            soul,
            data,
            socket,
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
    earcons_played: Arc<Mutex<Vec<Earcon>>>,
    flush_instants: Arc<Mutex<Vec<Instant>>>,
}

impl AudioSpy {
    fn inject_frame(&self, samples: &[f32; FRAME_SAMPLES]) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .inject_capture_frame(samples)
    }

    fn drain_playback(&self) -> Vec<f32> {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain_playback_to_vec()
    }

    fn is_running(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_running()
    }

    fn is_playing(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_playing()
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
        let deadline = Instant::now() + Duration::from_secs(3);
        while self.enqueued_tts_samples.load(Ordering::Acquire) < target {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for enqueued_tts_samples >= {target} (got {})",
                self.enqueued_tts_samples.load(Ordering::Acquire)
            );
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn wait_earcon(&self, expected: Earcon) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !self.earcons().contains(&expected) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for earcon {expected:?}; saw {:?}",
                self.earcons()
            );
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn earcons(&self) -> Vec<Earcon> {
        self.earcons_played
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn last_flush_instant(&self) -> Option<Instant> {
        self.flush_instants
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .last()
            .copied()
    }

    fn flush_count(&self) -> usize {
        self.flush_instants
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }
}

struct BridgedMockDuplex {
    inner: Arc<Mutex<MockAudioDuplex>>,
    captured_frames: Arc<AtomicUsize>,
    enqueued_tts_samples: Arc<AtomicUsize>,
    earcons_played: Arc<Mutex<Vec<Earcon>>>,
    flush_instants: Arc<Mutex<Vec<Instant>>>,
}

impl BridgedMockDuplex {
    fn new() -> (Self, PlaybackControl, AudioSpy) {
        let mock = MockAudioDuplex::new();
        let ctrl = mock.playback_control();
        let inner = Arc::new(Mutex::new(mock));
        let captured_frames = Arc::new(AtomicUsize::new(0));
        let enqueued_tts_samples = Arc::new(AtomicUsize::new(0));
        let earcons_played = Arc::new(Mutex::new(Vec::new()));
        let flush_instants = Arc::new(Mutex::new(Vec::new()));

        let spy = AudioSpy {
            inner: Arc::clone(&inner),
            captured_frames: Arc::clone(&captured_frames),
            enqueued_tts_samples: Arc::clone(&enqueued_tts_samples),
            earcons_played: Arc::clone(&earcons_played),
            flush_instants: Arc::clone(&flush_instants),
        };
        let duplex = Self {
            inner,
            captured_frames,
            enqueued_tts_samples,
            earcons_played,
            flush_instants,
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
        let next = self
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .flush();
        self.flush_instants
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Instant::now());
        next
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
        self.earcons_played
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(earcon);
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .play_earcon(earcon)
    }
}

impl AudioDuplex for BridgedMockDuplex {
    fn start(&mut self) -> Result<(), AudioError> {
        AudioDuplex::start(&mut *self.inner.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn stop(&mut self) -> Result<(), AudioError> {
        AudioDuplex::stop(&mut *self.inner.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn is_running(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_running()
    }

    fn poll_capture_frame(&mut self) -> Result<Option<CapturedFrame>, AudioError> {
        let frame = AudioDuplex::poll_capture_frame(
            &mut *self.inner.lock().unwrap_or_else(PoisonError::into_inner),
        )?;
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

#[derive(Clone, Default)]
struct ScriptedVad {
    flags: Arc<Mutex<VecDeque<bool>>>,
}

impl ScriptedVad {
    fn push_n(&self, is_speech: bool, count: usize) {
        let mut q = self.flags.lock().unwrap_or_else(PoisonError::into_inner);
        for _ in 0..count {
            q.push_back(is_speech);
        }
    }
}

impl VadEngine for ScriptedVad {
    fn process_frame(&mut self, _samples_f32: &[f32; 160]) -> VadDecision {
        let is_speech = self
            .flags
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .unwrap_or(false);
        VadDecision {
            is_speech,
            probability: if is_speech { 0.95 } else { 0.02 },
        }
    }

    fn reset(&mut self) {}
}

#[derive(Clone, Default)]
struct ScriptedWake {
    pending: Arc<Mutex<VecDeque<PhraseDetection>>>,
}

impl ScriptedWake {
    fn trigger_next(&self, kind: PhraseKind, phrase: &str, score: f32) {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(PhraseDetection {
                kind,
                phrase: phrase.to_owned(),
                score,
            });
    }
}

impl WakeDetector for ScriptedWake {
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

struct CountingStt {
    inner: MockStt,
    calls: Arc<AtomicUsize>,
}

impl SttEngine for CountingStt {
    fn transcribe(
        &mut self,
        pcm_16khz: &[f32],
        cancel: &CancelToken,
    ) -> Result<String, VoiceError> {
        self.calls.fetch_add(1, Ordering::AcqRel);
        self.inner.transcribe(pcm_16khz, cancel)
    }
}

struct ScriptedTurn {
    deltas_before_hold: Vec<String>,
    hold_for_cancel: bool,
    deltas_after_hold: Vec<String>,
}

struct ControllableLlm {
    turns: VecDeque<ScriptedTurn>,
    calls: Arc<AtomicUsize>,
    cancelled: Arc<AtomicUsize>,
    shutdowns: Arc<AtomicUsize>,
}

impl LlmBackend for ControllableLlm {
    fn stream_chat(
        &mut self,
        _messages: &[ChatMessage],
        cancel: &CancelToken,
        on_delta: &mut dyn FnMut(&str),
    ) -> Result<String, VoiceError> {
        self.calls.fetch_add(1, Ordering::AcqRel);
        let turn = self.turns.pop_front().unwrap_or(ScriptedTurn {
            deltas_before_hold: vec!["ok.".to_owned()],
            hold_for_cancel: false,
            deltas_after_hold: Vec::new(),
        });

        let mut full = String::new();
        for delta in &turn.deltas_before_hold {
            if cancel.is_cancelled() {
                self.cancelled.fetch_add(1, Ordering::AcqRel);
                return Err(VoiceError::Cancelled);
            }
            full.push_str(delta);
            on_delta(delta);
        }

        if turn.hold_for_cancel {
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if cancel.is_cancelled() {
                    self.cancelled.fetch_add(1, Ordering::AcqRel);
                    return Err(VoiceError::Cancelled);
                }
                thread::sleep(Duration::from_millis(1));
            }
        }

        for delta in &turn.deltas_after_hold {
            if cancel.is_cancelled() {
                self.cancelled.fetch_add(1, Ordering::AcqRel);
                return Err(VoiceError::Cancelled);
            }
            full.push_str(delta);
            on_delta(delta);
        }

        Ok(full)
    }

    fn shutdown(&mut self) {
        self.shutdowns.fetch_add(1, Ordering::AcqRel);
    }
}

struct CountingTts {
    inner: MockTts,
    calls: Arc<AtomicUsize>,
}

impl TtsEngine for CountingTts {
    fn synthesize_16khz(
        &mut self,
        text: &str,
        cancel: &CancelToken,
        on_chunk: &mut dyn FnMut(&[f32]) -> Result<(), VoiceError>,
    ) -> Result<(), VoiceError> {
        self.calls.fetch_add(1, Ordering::AcqRel);
        self.inner.synthesize_16khz(text, cancel, on_chunk)
    }
}

fn read_events_until<F>(
    client: &mut Client,
    timeout: Duration,
    mut stop_when: F,
) -> Vec<DaemonEvent>
where
    F: FnMut(&DaemonEvent) -> bool,
{
    let deadline = Instant::now() + timeout;
    let mut collected = Vec::new();
    client
        .set_read_timeout(Some(Duration::from_millis(200)))
        .expect("set timeout");
    while Instant::now() < deadline {
        if let Ok(ServerMessage::Event { body }) = client.read() {
            let done = stop_when(&body);
            collected.push(body);
            if done {
                return collected;
            }
        }
    }
    panic!("timed out waiting for expected IPC event; saw: {collected:?}");
}

#[test]
#[allow(clippy::too_many_lines)]
fn phase1_full_voice_loop_sleep_wake_duplex_barge_in_sleep_hibernate() {
    let ws = TempWorkspace::new("full-loop");
    let (duplex, playback_ctrl, audio_spy) = BridgedMockDuplex::new();

    let vad = ScriptedVad::default();
    let wake = ScriptedWake::default();
    let sleep_gate = SleepGate::with_config(
        vad.clone(),
        wake.clone(),
        SleepGateConfig {
            pre_roll_frames: 2,
            hangover_frames: 10,
        },
    );

    // Snappy deterministic turn detector (150 ms min utterance, 120 ms silence)
    // so the test exercises TurnDetector cleanly without waiting real seconds.
    let turn_detector = VadSilenceTurnDetector::new(VadSilenceConfig {
        silence_threshold_ms: 120,
        max_utterance_ms: 15_000,
        min_utterance_ms: 150,
    });

    let stt_calls = Arc::new(AtomicUsize::new(0));
    let llm_calls = Arc::new(AtomicUsize::new(0));
    let llm_cancelled = Arc::new(AtomicUsize::new(0));
    let llm_shutdowns = Arc::new(AtomicUsize::new(0));
    let tts_calls = Arc::new(AtomicUsize::new(0));

    let stt = CountingStt {
        inner: MockStt::from_transcripts([
            "What is the status?",
            "Tell me a long story",
            "Stop and check the weather",
        ]),
        calls: Arc::clone(&stt_calls),
    };
    let llm = ControllableLlm {
        turns: VecDeque::from([
            ScriptedTurn {
                deltas_before_hold: vec!["All systems ".to_owned(), "are green.".to_owned()],
                hold_for_cancel: false,
                deltas_after_hold: Vec::new(),
            },
            ScriptedTurn {
                deltas_before_hold: vec!["Once upon a time in a quiet valley. ".to_owned()],
                hold_for_cancel: true,
                deltas_after_hold: vec!["This second sentence must never finish.".to_owned()],
            },
            ScriptedTurn {
                deltas_before_hold: vec!["Sunny and 28 degrees.".to_owned()],
                hold_for_cancel: false,
                deltas_after_hold: Vec::new(),
            },
        ]),
        calls: Arc::clone(&llm_calls),
        cancelled: Arc::clone(&llm_cancelled),
        shutdowns: Arc::clone(&llm_shutdowns),
    };
    let tts = CountingTts {
        // 20 chunks * 160 samples = 320 ms of synthesized TTS audio per sentence.
        inner: MockTts::new(20, FRAME_SAMPLES),
        calls: Arc::clone(&tts_calls),
    };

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
    };

    let daemon = ActorDaemon::spawn(
        sup_cfg,
        duplex,
        playback_ctrl,
        sleep_gate,
        turn_detector,
        engine,
    );
    let handle = daemon.handle();

    let listener = Listener::bind(&ws.socket).expect("bind test socket");
    let stop_ipc = Arc::new(AtomicBool::new(false));
    let stop_ipc_bg = Arc::clone(&stop_ipc);
    let handle_bg = handle.clone();
    let ipc_thread = thread::spawn(move || {
        let _ = serve_with_handle(&listener, &handle_bg, &stop_ipc_bg);
    });

    // Connect two IPC clients: one control client and one push-event subscriber.
    let mut ctl = Client::connect(&ws.socket).expect("connect ctl");
    let mut sub = Client::connect(&ws.socket).expect("connect sub");
    let sub_status = sub.subscribe_events().expect("subscribe");

    // -------------------------------------------------------------------------
    // 1. Boot invariant: strictly VoiceState::Sleep with 0 STT/LLM/TTS calls.
    // -------------------------------------------------------------------------
    assert_eq!(sub_status.state, VoiceState::Sleep);
    assert_eq!(sub_status.turn_phase, TurnPhase::Idle);
    assert!(sub_status.capture_running);
    assert_eq!(stt_calls.load(Ordering::Acquire), 0);
    assert_eq!(llm_calls.load(Ordering::Acquire), 0);
    assert_eq!(tts_calls.load(Ordering::Acquire), 0);

    // -------------------------------------------------------------------------
    // 2. Silent + non-wake speech in Sleep -> 0 STT/LLM/TTS calls.
    // -------------------------------------------------------------------------
    vad.push_n(false, 10);
    vad.push_n(true, 15);
    vad.push_n(false, 15);
    for _ in 0..40 {
        assert!(audio_spy.inject_frame(&[0.05; FRAME_SAMPLES]));
    }
    audio_spy.wait_captured_at_least(40);
    assert_eq!(
        ctl.call(Command::GetStatus).expect("status").state,
        VoiceState::Sleep
    );
    assert_eq!(stt_calls.load(Ordering::Acquire), 0);
    assert_eq!(llm_calls.load(Ordering::Acquire), 0);
    assert_eq!(tts_calls.load(Ordering::Acquire), 0);

    // -------------------------------------------------------------------------
    // 3. Wake phrase ("hey softwake") -> Awake + Earcon::Wake + push IPC events.
    // -------------------------------------------------------------------------
    vad.push_n(true, 1);
    wake.trigger_next(PhraseKind::Wake, "hey softwake", 0.45);
    assert!(audio_spy.inject_frame(&[0.2; FRAME_SAMPLES]));

    let wake_events = read_events_until(&mut sub, Duration::from_secs(3), |ev| {
        matches!(
            ev,
            DaemonEvent::StateChanged {
                state: VoiceState::Awake,
                ..
            }
        )
    });
    assert!(wake_events.iter().any(|ev| matches!(
        ev,
        DaemonEvent::WakeDetected { phrase, .. } if phrase == "hey softwake"
    )));
    assert!(wake_events.iter().any(|ev| matches!(
        ev,
        DaemonEvent::StateChanged {
            state: VoiceState::Awake,
            turn_phase: TurnPhase::Listening,
            soul_ready: true,
            ..
        }
    )));
    audio_spy.wait_earcon(Earcon::Wake);
    let wake_chime_pcm = audio_spy.drain_playback();
    assert!(
        !wake_chime_pcm.is_empty(),
        "Earcon::Wake must push PCM into playback"
    );

    // -------------------------------------------------------------------------
    // 4. Awake speech -> STT -> streaming LLM -> TTS -> AudioPlayback + push IPC.
    // -------------------------------------------------------------------------
    vad.push_n(true, 20); // 200 ms speech (>= 150 ms min_utterance_ms)
    vad.push_n(false, 15); // 150 ms trailing silence (>= 120 ms silence_threshold_ms)
    for _ in 0..35 {
        assert!(audio_spy.inject_frame(&[0.18; FRAME_SAMPLES]));
    }

    let turn1_events = read_events_until(&mut sub, Duration::from_secs(3), |ev| {
        matches!(ev, DaemonEvent::TurnCompleted { .. })
    });
    assert!(turn1_events.iter().any(|ev| matches!(
        ev,
        DaemonEvent::Transcript { text } if text == "What is the status?"
    )));
    let deltas: String = turn1_events
        .iter()
        .filter_map(|ev| match ev {
            DaemonEvent::AssistantDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(deltas, "All systems are green.");
    assert!(turn1_events.iter().any(|ev| matches!(
        ev,
        DaemonEvent::TurnCompleted { reply } if reply == "All systems are green."
    )));
    audio_spy.wait_tts_samples_at_least(FRAME_SAMPLES);
    assert_eq!(stt_calls.load(Ordering::Acquire), 1);
    assert_eq!(llm_calls.load(Ordering::Acquire), 1);
    assert!(tts_calls.load(Ordering::Acquire) >= 1);

    // Drain Turn 1 speaker output so playback returns cleanly to Listening.
    let turn1_pcm = audio_spy.drain_playback();
    assert_ne!(turn1_pcm.len(), 0, "Turn 1 TTS must enqueue playback PCM");
    let wait_listening_deadline = Instant::now() + Duration::from_secs(2);
    while ctl.call(Command::GetStatus).expect("status").turn_phase != TurnPhase::Listening {
        assert!(
            Instant::now() < wait_listening_deadline,
            "did not return to Listening"
        );
        thread::sleep(Duration::from_millis(5));
    }

    // -------------------------------------------------------------------------
    // 5. Mid-TTS Barge-in: flush <20 ms, CancelToken cancelled, BargeIn event,
    //    and interrupting utterance completes cleanly without blocking.
    // -------------------------------------------------------------------------
    vad.push_n(true, 20);
    vad.push_n(false, 15);
    for _ in 0..35 {
        assert!(audio_spy.inject_frame(&[0.18; FRAME_SAMPLES]));
    }

    // Wait until Turn 2 enters Speaking and TTS audio is actively queued in AudioPlayback.
    let _speaking_events = read_events_until(&mut sub, Duration::from_secs(3), |ev| {
        matches!(
            ev,
            DaemonEvent::TurnPhaseChanged {
                phase: TurnPhase::Speaking
            }
        )
    });
    let wait_playing_deadline = Instant::now() + Duration::from_secs(2);
    while !audio_spy.is_playing() {
        assert!(
            Instant::now() < wait_playing_deadline,
            "TTS playback did not start"
        );
        thread::sleep(Duration::from_millis(2));
    }
    let flushes_before_barge = audio_spy.flush_count();

    // Inject 11 speech frames (110 ms < 120 ms threshold): must NOT barge-in yet.
    let cap_before_11 = audio_spy.captured_frames.load(Ordering::Acquire);
    vad.push_n(true, 11);
    for _ in 0..11 {
        assert!(audio_spy.inject_frame(&[0.25; FRAME_SAMPLES]));
    }
    audio_spy.wait_captured_at_least(cap_before_11 + 11);
    assert!(audio_spy.is_playing(), "should still be playing at 110 ms");

    // Inject the 12th consecutive speech frame (120 ms): triggers instant <20 ms barge-in!
    let cap_before_12th = audio_spy.captured_frames.load(Ordering::Acquire);
    vad.push_n(true, 1);
    let barge_started_at = Instant::now();
    assert!(audio_spy.inject_frame(&[0.25; FRAME_SAMPLES]));
    audio_spy.wait_captured_at_least(cap_before_12th + 1);

    let barge_events = read_events_until(&mut sub, Duration::from_secs(3), |ev| {
        matches!(ev, DaemonEvent::BargeIn)
    });
    assert!(barge_events.contains(&DaemonEvent::BargeIn));

    assert!(
        audio_spy.flush_count() > flushes_before_barge,
        "barge-in must flush AudioPlayback"
    );
    let flush_latency = audio_spy
        .last_flush_instant()
        .expect("flush timestamp")
        .saturating_duration_since(barge_started_at);
    assert!(
        flush_latency < Duration::from_millis(20),
        "barge-in AudioPlayback::flush exceeded 20 ms budget: {flush_latency:?}"
    );
    assert!(
        !audio_spy.is_playing(),
        "AudioPlayback must stop playing immediately on barge-in"
    );

    // Verify Turn 2's CancelToken actually aborted LLM streaming.
    let cancel_deadline = Instant::now() + Duration::from_secs(2);
    while llm_cancelled.load(Ordering::Acquire) < 1 {
        assert!(
            Instant::now() < cancel_deadline,
            "Turn 2 CancelToken was not cancelled"
        );
        thread::sleep(Duration::from_millis(2));
    }

    // Complete the interrupting utterance (Turn 3) seamlessly!
    // (12 frames already buffered from barge-in onset; add 8 more speech + 15 silence.)
    vad.push_n(true, 8);
    vad.push_n(false, 15);
    for _ in 0..23 {
        assert!(audio_spy.inject_frame(&[0.22; FRAME_SAMPLES]));
    }

    let turn3_events = read_events_until(&mut sub, Duration::from_secs(3), |ev| {
        matches!(ev, DaemonEvent::TurnCompleted { .. })
    });
    assert!(turn3_events.iter().any(|ev| matches!(
        ev,
        DaemonEvent::Transcript { text } if text == "Stop and check the weather"
    )));
    assert!(turn3_events.iter().any(|ev| matches!(
        ev,
        DaemonEvent::TurnCompleted { reply } if reply == "Sunny and 28 degrees."
    )));

    // -------------------------------------------------------------------------
    // 6. Sleep phrase ("softwake sleep") -> sync cancel + flush + Earcon::Sleep
    //    + ConversationEngine::shutdown() + 0 subsequent LLM/STT/TTS calls.
    // -------------------------------------------------------------------------
    handle.advance_clock(Duration::from_secs(1));
    vad.push_n(true, 1);
    wake.trigger_next(PhraseKind::Sleep, "softwake sleep", 0.41);
    assert!(audio_spy.inject_frame(&[0.2; FRAME_SAMPLES]));

    let sleep_events = read_events_until(&mut sub, Duration::from_secs(3), |ev| {
        matches!(
            ev,
            DaemonEvent::StateChanged {
                state: VoiceState::Sleep,
                ..
            }
        )
    });
    assert!(sleep_events.iter().any(|ev| matches!(
        ev,
        DaemonEvent::SleepDetected { phrase, .. } if phrase == "softwake sleep"
    )));
    audio_spy.wait_earcon(Earcon::Sleep);
    assert!(
        llm_shutdowns.load(Ordering::Acquire) >= 1,
        "ConversationEngine::shutdown() must run synchronously on Sleep"
    );

    let (stt_after_sleep, llm_after_sleep, tts_after_sleep) = (
        stt_calls.load(Ordering::Acquire),
        llm_calls.load(Ordering::Acquire),
        tts_calls.load(Ordering::Acquire),
    );
    // Feed more non-wake speech in Sleep -> zero additional voice/LLM calls!
    let cap_before_sleep_noise = audio_spy.captured_frames.load(Ordering::Acquire);
    vad.push_n(true, 20);
    vad.push_n(false, 15);
    for _ in 0..35 {
        assert!(audio_spy.inject_frame(&[0.15; FRAME_SAMPLES]));
    }
    audio_spy.wait_captured_at_least(cap_before_sleep_noise + 35);
    assert_eq!(stt_calls.load(Ordering::Acquire), stt_after_sleep);
    assert_eq!(llm_calls.load(Ordering::Acquire), llm_after_sleep);
    assert_eq!(tts_calls.load(Ordering::Acquire), tts_after_sleep);

    // -------------------------------------------------------------------------
    // 7. Hibernate stops capture completely and rejects wake phrases until
    //    UiResume returns to Sleep.
    // -------------------------------------------------------------------------
    let hib = ctl.call(Command::Hibernate).expect("hibernate");
    assert_eq!(hib.state, VoiceState::Hibernate);
    assert!(!hib.capture_running);
    assert!(!audio_spy.is_running());

    // Stopped capture rejects frames and wake transitions.
    assert!(!audio_spy.inject_frame(&[0.3; FRAME_SAMPLES]));
    let rejected = ctl
        .call(Command::WakeFromUi)
        .expect_err("cannot wake directly from hibernate");
    assert!(matches!(
        rejected,
        CallError::Rejected(IpcError::IllegalTransition {
            from: VoiceState::Hibernate,
            ..
        })
    ));

    // UiResume lands strictly in Sleep (never directly Awake) and restarts capture.
    let resumed = ctl.call(Command::UiResume).expect("ui resume");
    assert_eq!(resumed.state, VoiceState::Sleep);
    assert_eq!(resumed.turn_phase, TurnPhase::Idle);
    assert!(resumed.capture_running);
    assert!(audio_spy.is_running());

    // Clean teardown.
    drop(sub);
    drop(ctl);
    stop_ipc.store(true, Ordering::Relaxed);
    let _ = connect_stream(&ws.socket);
    ipc_thread.join().expect("ipc join");
    daemon.shutdown();
}

#[test]
fn ipc_text_turn_setup_status_and_fail_closed_soul() {
    let ws = TempWorkspace::new("text-setup");
    // Remove soul.md first to verify fail-closed wake refusal.
    fs::remove_file(ws.soul.join("soul.md")).expect("remove soul.md");

    let (duplex, playback_ctrl, _audio_spy) = BridgedMockDuplex::new();
    let sleep_gate = SleepGate::new(ScriptedVad::default(), ScriptedWake::default());
    let turn_detector = VadSilenceTurnDetector::default();
    let engine = LocalEngineAdapter::new(
        MockStt::with_fixed("unused"),
        softwake_voice::MockLlm::with_fixed_deltas(["Hello ", "Spencer!"]),
        MockTts::new(2, FRAME_SAMPLES),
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
    };
    let daemon = ActorDaemon::spawn(
        sup_cfg,
        duplex,
        playback_ctrl,
        sleep_gate,
        turn_detector,
        engine,
    );
    let handle = daemon.handle();
    let listener = Listener::bind(&ws.socket).expect("bind");
    let stop_ipc = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop_ipc);
    let handle_bg = handle.clone();
    let ipc_thread = thread::spawn(move || {
        let _ = serve_with_handle(&listener, &handle_bg, &stop_bg);
    });

    let mut ctl = Client::connect(&ws.socket).expect("connect ctl");
    let mut sub = Client::connect(&ws.socket).expect("connect sub");
    sub.subscribe_events().expect("subscribe");

    // GetSetupStatus reports invalid soul and missing models.
    let setup = ctl.get_setup_status().expect("setup status");
    assert!(!setup.ready);
    assert!(!setup.soul_ready);
    assert_ne!(setup.missing_models.len(), 0);

    // Fail-closed: cannot wake without valid soul pack.
    let err = ctl.call(Command::WakeFromUi).expect_err("must fail closed");
    assert!(matches!(
        err,
        CallError::Rejected(IpcError::SoulInvalid { .. })
    ));

    // Cannot send text turn while asleep.
    let err = ctl
        .send_text_turn("hello")
        .expect_err("must reject text turn in sleep");
    assert!(matches!(
        err,
        CallError::Rejected(IpcError::IllegalTransition { .. })
    ));

    // Restore soul.md, reload, wake, and send a typed text turn.
    fs::write(ws.soul.join("soul.md"), "You are Softwake.\n").expect("restore soul.md");
    let reloaded = ctl.call(Command::ReloadSoul).expect("reload");
    assert!(reloaded.soul.as_ref().is_some_and(|s| s.ok));

    let awake = ctl.call(Command::WakeFromUi).expect("wake");
    assert_eq!(awake.state, VoiceState::Awake);

    ctl.send_text_turn("Good morning").expect("send text turn");
    let events = read_events_until(&mut sub, Duration::from_secs(3), |ev| {
        matches!(ev, DaemonEvent::TurnCompleted { .. })
    });
    assert!(events.iter().any(|ev| matches!(
        ev,
        DaemonEvent::Transcript { text } if text == "Good morning"
    )));
    assert!(events.iter().any(|ev| matches!(
        ev,
        DaemonEvent::TurnCompleted { reply } if reply == "Hello Spencer!"
    )));

    drop(sub);
    drop(ctl);
    stop_ipc.store(true, Ordering::Relaxed);
    let _ = connect_stream(&ws.socket);
    ipc_thread.join().expect("ipc join");
    daemon.shutdown();
}

#[derive(Clone, Default)]
struct MockS2sHub {
    connect_count: Arc<AtomicUsize>,
    close_count: Arc<AtomicUsize>,
    sent_messages: Arc<Mutex<Vec<String>>>,
    inbound_queue: Arc<Mutex<VecDeque<S2sFrame>>>,
}

impl MockS2sHub {
    fn push_server_json(&self, json: &str) {
        self.inbound_queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(S2sFrame::Text(json.to_owned()));
    }

    fn push_server_pcm24k_delta(&self, samples_24k: &[i16]) {
        let payload = format!(
            r#"{{"type":"response.output_audio.delta","delta":"{}"}}"#,
            softwake_voice::encode_pcm16_base64(samples_24k)
        );
        self.push_server_json(&payload);
    }

    fn sent_snapshot(&self) -> Vec<String> {
        self.sent_messages
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn wait_sent_matching(&self, desc: &str, mut predicate: impl FnMut(&str) -> bool) -> String {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            let sent = self.sent_snapshot();
            if let Some(found) = sent.into_iter().find(|msg| predicate(msg)) {
                return found;
            }
            thread::sleep(Duration::from_millis(2));
        }
        panic!(
            "timed out waiting for S2S outbound frame ({desc}); sent: {:?}",
            self.sent_snapshot()
        );
    }

    fn wait_closed_at_least(&self, target: usize) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while self.close_count.load(Ordering::Acquire) < target {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for S2S close_count >= {target} (got {})",
                self.close_count.load(Ordering::Acquire)
            );
            thread::sleep(Duration::from_millis(2));
        }
    }
}

struct MockS2sSocket {
    hub: MockS2sHub,
}

impl S2sSocket for MockS2sSocket {
    fn send_text(&mut self, payload: &str) -> Result<(), VoiceError> {
        self.hub
            .sent_messages
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(payload.to_owned());
        Ok(())
    }

    fn try_read_frame(&mut self) -> Result<Option<S2sFrame>, VoiceError> {
        if let Some(frame) = self
            .hub
            .inbound_queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
        {
            return Ok(Some(frame));
        }
        thread::sleep(Duration::from_millis(3));
        Ok(None)
    }

    fn close(self: Box<Self>) {
        self.hub.close_count.fetch_add(1, Ordering::AcqRel);
    }
}

struct MockS2sProvider {
    hub: MockS2sHub,
}

impl S2sProvider for MockS2sProvider {
    fn is_signed_in(&self) -> bool {
        true
    }

    fn resolve_bearer(&self) -> Result<String, VoiceError> {
        Ok("test-xai-bearer".to_owned())
    }

    fn connect(&self, bearer: &str, model: &str) -> Result<Box<dyn S2sSocket>, VoiceError> {
        assert_eq!(bearer, "test-xai-bearer");
        assert_eq!(model, XAI_S2S_MODEL_DEFAULT);
        self.hub.connect_count.fetch_add(1, Ordering::AcqRel);
        Ok(Box::new(MockS2sSocket {
            hub: self.hub.clone(),
        }))
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn phase15_xai_s2s_e2e_sleep_gate_stream_resample_aec_barge_in_and_sync_close() {
    let ws = TempWorkspace::new("xai-s2s-e2e");
    let (duplex, playback_ctrl, audio_spy) = BridgedMockDuplex::new();

    let vad = ScriptedVad::default();
    let wake = ScriptedWake::default();
    let sleep_gate = SleepGate::with_config(
        vad.clone(),
        wake.clone(),
        SleepGateConfig {
            pre_roll_frames: 2,
            hangover_frames: 10,
        },
    );

    // Local engine must NEVER be called while in xAI S2S mode.
    let local_stt_calls = Arc::new(AtomicUsize::new(0));
    let local_engine = LocalEngineAdapter::new(
        CountingStt {
            inner: MockStt::with_fixed("should never run"),
            calls: Arc::clone(&local_stt_calls),
        },
        softwake_voice::MockLlm::with_fixed_deltas(["unused"]),
        MockTts::new(1, FRAME_SAMPLES),
    );

    let hub = MockS2sHub::default();
    let provider = Arc::new(MockS2sProvider { hub: hub.clone() });

    // Start in Local mode and switch via IPC to xai-s2s while asleep to prove
    // zero WS connections happen while in Sleep!
    let sup_cfg = SupervisorConfig {
        soul_dir: SoulDir::new(ws.soul.clone()),
        data_dir: ws.data.clone(),
        llm_endpoint: "http://127.0.0.1:8080".to_owned(),
        cooldowns: CooldownConfig::default(),
        backend: VoiceBackend::Local,
        xai_voice: XAI_S2S_DEFAULT_VOICE.to_owned(),
        xai_speed: XAI_S2S_DEFAULT_SPEED,
        xai_model: XAI_S2S_MODEL_DEFAULT.to_owned(),
    };

    let daemon = ActorDaemon::spawn_with_s2s(
        sup_cfg,
        duplex,
        playback_ctrl,
        sleep_gate,
        VadSilenceTurnDetector::default(),
        local_engine,
        provider,
    );
    let handle = daemon.handle();

    let listener = Listener::bind(&ws.socket).expect("bind test socket");
    let stop_ipc = Arc::new(AtomicBool::new(false));
    let stop_ipc_bg = Arc::clone(&stop_ipc);
    let handle_bg = handle.clone();
    let ipc_thread = thread::spawn(move || {
        let _ = serve_with_handle(&listener, &handle_bg, &stop_ipc_bg);
    });

    let mut ctl = Client::connect(&ws.socket).expect("connect ctl");
    let mut sub = Client::connect(&ws.socket).expect("connect sub");
    let initial = sub.subscribe_events().expect("subscribe");

    // -------------------------------------------------------------------------
    // 1. Boots strictly in Sleep with 0 WS connections.
    // -------------------------------------------------------------------------
    assert_eq!(initial.state, VoiceState::Sleep);
    assert_eq!(initial.backend, VoiceBackend::Local);
    assert!(initial.xai_signed_in);
    assert_eq!(hub.connect_count.load(Ordering::Acquire), 0);

    // Switch to xai-s2s while in Sleep -> STILL 0 WS connects!
    let switched = ctl
        .set_backend(VoiceBackend::XaiS2s, Some("ara".to_owned()))
        .expect("set_backend");
    assert_eq!(switched.state, VoiceState::Sleep);
    assert_eq!(switched.backend, VoiceBackend::XaiS2s);
    assert_eq!(switched.xai_voice, "ara");
    assert_eq!(hub.connect_count.load(Ordering::Acquire), 0);

    // Feed non-wake speech in Sleep -> STILL 0 WS connects!
    vad.push_n(true, 15);
    vad.push_n(false, 10);
    for _ in 0..25 {
        assert!(audio_spy.inject_frame(&[0.08; FRAME_SAMPLES]));
    }
    audio_spy.wait_captured_at_least(25);
    assert_eq!(hub.connect_count.load(Ordering::Acquire), 0);

    // -------------------------------------------------------------------------
    // 2. Wake phrase ("hey softwake") -> WS connects + session.update + Earcon::Wake.
    // -------------------------------------------------------------------------
    vad.push_n(true, 1);
    wake.trigger_next(PhraseKind::Wake, "hey softwake", 0.48);
    assert!(audio_spy.inject_frame(&[0.2; FRAME_SAMPLES]));

    let _wake_events = read_events_until(&mut sub, Duration::from_secs(3), |ev| {
        matches!(
            ev,
            DaemonEvent::StateChanged {
                state: VoiceState::Awake,
                backend: VoiceBackend::XaiS2s,
                ..
            }
        )
    });
    audio_spy.wait_earcon(Earcon::Wake);
    let _ = audio_spy.drain_playback();

    let session_update = hub.wait_sent_matching("session.update", |msg| {
        msg.contains(r#""type":"session.update""#)
    });
    let su_json: serde_json::Value = serde_json::from_str(&session_update).expect("valid json");
    assert_eq!(su_json["session"]["voice"], "ara");
    assert_eq!(su_json["session"]["turn_detection"]["type"], "server_vad");
    assert_eq!(
        su_json["session"]["audio"]["input"]["format"]["rate"],
        16_000
    );
    assert_eq!(
        su_json["session"]["audio"]["output"]["format"]["rate"],
        24_000
    );
    assert!(
        su_json["session"]["instructions"]
            .as_str()
            .is_some_and(|s| s.contains("You are Softwake."))
    );
    assert_eq!(hub.connect_count.load(Ordering::Acquire), 1);

    // -------------------------------------------------------------------------
    // 3. AEC-cleaned 16 kHz frames stream continuously as input_audio_buffer.append.
    // -------------------------------------------------------------------------
    let cap_before_stream = audio_spy.captured_frames.load(Ordering::Acquire);
    vad.push_n(true, 6);
    for _ in 0..6 {
        assert!(audio_spy.inject_frame(&[0.15; FRAME_SAMPLES]));
    }
    audio_spy.wait_captured_at_least(cap_before_stream + 6);
    let _append_frame = hub.wait_sent_matching("input_audio_buffer.append", |msg| {
        msg.contains(r#""type":"input_audio_buffer.append""#)
    });

    // -------------------------------------------------------------------------
    // 4. Server sends 24 kHz output_audio.delta + transcript -> resampled 16 kHz
    //    audio arrives in MockAudioDuplex playback (with AEC3 far-end ref) + IPC events.
    // -------------------------------------------------------------------------
    hub.push_server_json(
        r#"{"type":"conversation.item.input_audio_transcription.completed","transcript":"How is the weather?"}"#,
    );
    // 2400 samples @ 24 kHz = 100 ms -> resampled to ~1600 samples @ 16 kHz (10 frames).
    let tone_24k: Vec<i16> = (0..2_400)
        .map(|i| {
            #[allow(
                clippy::cast_precision_loss,
                clippy::cast_possible_truncation,
                reason = "synthetic test tone"
            )]
            let s = ((2.0 * std::f32::consts::PI * 440.0 * (i as f32) / 24_000.0).sin() * 12_000.0)
                as i16;
            s
        })
        .collect();
    hub.push_server_pcm24k_delta(&tone_24k);
    hub.push_server_json(
        r#"{"type":"response.output_audio_transcript.delta","delta":"Clear skies "}"#,
    );
    hub.push_server_json(r#"{"type":"response.output_audio_transcript.delta","delta":"today."}"#);
    hub.push_server_json(r#"{"type":"response.done"}"#);

    let turn_events = read_events_until(&mut sub, Duration::from_secs(3), |ev| {
        matches!(ev, DaemonEvent::TurnCompleted { .. })
    });
    assert!(turn_events.iter().any(|ev| matches!(
        ev,
        DaemonEvent::Transcript { text } if text == "How is the weather?"
    )));
    let assistant_text: String = turn_events
        .iter()
        .filter_map(|ev| match ev {
            DaemonEvent::AssistantDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(assistant_text, "Clear skies today.");
    assert!(turn_events.iter().any(|ev| matches!(
        ev,
        DaemonEvent::TurnCompleted { reply } if reply == "Clear skies today."
    )));

    audio_spy.wait_tts_samples_at_least(1_400);
    let playback_16k = audio_spy.drain_playback();
    // 2400 @ 24 kHz -> ~1600 @ 16 kHz (within polyphase filter latency tolerance).
    assert!(
        playback_16k.len() >= 1_500 && playback_16k.len() <= 1_700,
        "expected ~1600 resampled 16 kHz samples, got {}",
        playback_16k.len()
    );
    // Verify far-end AEC3 reference frames were mirrored into the duplex ref ring!
    assert!(
        audio_spy
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .poll_render_reference()
            .is_some(),
        "resampled S2S playback must populate WebRTC AEC3 far-end reference ring"
    );

    // Wait for audio_loop to notice playback drained and return to Listening.
    let wait_listen = Instant::now() + Duration::from_secs(2);
    while ctl.call(Command::GetStatus).expect("status").turn_phase != TurnPhase::Listening {
        assert!(Instant::now() < wait_listen, "did not return to Listening");
        thread::sleep(Duration::from_millis(5));
    }

    // -------------------------------------------------------------------------
    // 5. Local speech triggers AEC3 barge-in: <20 ms flush + response.cancel + BargeIn IPC!
    // -------------------------------------------------------------------------
    // Server starts streaming a long 24 kHz audio response (4800 samples = 200 ms).
    let long_24k = vec![8_000_i16; 4_800];
    hub.push_server_pcm24k_delta(&long_24k);

    let _speaking = read_events_until(&mut sub, Duration::from_secs(3), |ev| {
        matches!(
            ev,
            DaemonEvent::TurnPhaseChanged {
                phase: TurnPhase::Speaking
            }
        )
    });
    let wait_playing = Instant::now() + Duration::from_secs(2);
    while !audio_spy.is_playing() {
        assert!(Instant::now() < wait_playing, "S2S playback did not start");
        thread::sleep(Duration::from_millis(2));
    }
    let flushes_before = audio_spy.flush_count();

    // 11 speech frames (< 120 ms) -> no barge-in yet.
    let cap_before_11 = audio_spy.captured_frames.load(Ordering::Acquire);
    vad.push_n(true, 11);
    for _ in 0..11 {
        assert!(audio_spy.inject_frame(&[0.25; FRAME_SAMPLES]));
    }
    audio_spy.wait_captured_at_least(cap_before_11 + 11);
    assert!(audio_spy.is_playing(), "must still be playing at 110 ms");

    // 12th speech frame (120 ms) -> instant <20 ms flush + response.cancel + BargeIn!
    let cap_before_12 = audio_spy.captured_frames.load(Ordering::Acquire);
    vad.push_n(true, 1);
    let barge_t0 = Instant::now();
    assert!(audio_spy.inject_frame(&[0.25; FRAME_SAMPLES]));
    audio_spy.wait_captured_at_least(cap_before_12 + 1);

    let barge_events = read_events_until(&mut sub, Duration::from_secs(3), |ev| {
        matches!(ev, DaemonEvent::BargeIn)
    });
    assert!(barge_events.contains(&DaemonEvent::BargeIn));
    assert!(audio_spy.flush_count() > flushes_before);
    let flush_latency = audio_spy
        .last_flush_instant()
        .expect("flush timestamp")
        .saturating_duration_since(barge_t0);
    assert!(
        flush_latency < Duration::from_millis(20),
        "S2S barge-in flush exceeded 20 ms budget: {flush_latency:?}"
    );
    assert!(!audio_spy.is_playing());

    let _cancel = hub.wait_sent_matching("response.cancel", |msg| {
        msg.contains(r#""type":"response.cancel""#)
    });

    // Trailing output_audio.done + output_audio_transcript.done + response.done
    // from the cancelled response must remain suppressed (no stale TurnCompleted).
    hub.push_server_json(r#"{"type":"response.output_audio.done"}"#);
    hub.push_server_json(
        r#"{"type":"response.output_audio_transcript.done","transcript":"Stale cancelled reply"}"#,
    );
    hub.push_server_json(r#"{"type":"response.done"}"#);

    // Verify typed SendTextTurn mid-speech cancels the active response before sending
    // conversation.item.create + response.create.
    let mid_speech_24k = vec![6_000_i16; 4_800];
    hub.push_server_pcm24k_delta(&mid_speech_24k);
    let mid_events = read_events_until(&mut sub, Duration::from_secs(3), |ev| {
        matches!(
            ev,
            DaemonEvent::TurnPhaseChanged {
                phase: TurnPhase::Speaking
            }
        )
    });
    assert!(
        !mid_events.iter().any(|ev| matches!(
            ev,
            DaemonEvent::TurnCompleted { reply } if reply.contains("Stale cancelled reply")
        )),
        "trailing TranscriptDone after OutputAudioDone must not emit stale TurnCompleted"
    );

    let sent_before_text = hub.sent_snapshot().len();
    ctl.send_text_turn("Quick check").expect("text turn");
    let _item = hub.wait_sent_matching("conversation.item.create", |msg| {
        msg.contains(r#""type":"conversation.item.create""#) && msg.contains("Quick check")
    });
    let _create = hub.wait_sent_matching("response.create", |msg| {
        msg.contains(r#""type":"response.create""#)
    });
    let sent_tail = &hub.sent_snapshot()[sent_before_text..];
    let cancel_idx = sent_tail
        .iter()
        .position(|m| m.contains(r#""type":"response.cancel""#))
        .expect("SendTextTurn during active speech must emit response.cancel first");
    let item_idx = sent_tail
        .iter()
        .position(|m| m.contains(r#""type":"conversation.item.create""#))
        .expect("conversation.item.create present");
    assert!(
        cancel_idx < item_idx,
        "response.cancel ({cancel_idx}) must precede conversation.item.create ({item_idx})"
    );

    // -------------------------------------------------------------------------
    // 6. "softwake sleep" triggers synchronous WS close + Earcon::Sleep + zero-network Sleep!
    // -------------------------------------------------------------------------
    handle.advance_clock(Duration::from_secs(1));
    vad.push_n(true, 1);
    wake.trigger_next(PhraseKind::Sleep, "softwake sleep", 0.44);
    assert!(audio_spy.inject_frame(&[0.2; FRAME_SAMPLES]));

    let sleep_events = read_events_until(&mut sub, Duration::from_secs(3), |ev| {
        matches!(
            ev,
            DaemonEvent::StateChanged {
                state: VoiceState::Sleep,
                ..
            }
        )
    });
    assert!(sleep_events.iter().any(|ev| matches!(
        ev,
        DaemonEvent::SleepDetected { phrase, .. } if phrase == "softwake sleep"
    )));
    // Because Sleep teardown joins the S2S thread synchronously BEFORE emitting StateChanged,
    // close_count must already be >= 1!
    hub.wait_closed_at_least(1);
    audio_spy.wait_earcon(Earcon::Sleep);

    // Feed more speech in Sleep -> 0 additional WS connects and 0 outbound frames!
    let sent_after_sleep = hub.sent_snapshot().len();
    let cap_after_sleep = audio_spy.captured_frames.load(Ordering::Acquire);
    vad.push_n(true, 15);
    vad.push_n(false, 10);
    for _ in 0..25 {
        assert!(audio_spy.inject_frame(&[0.12; FRAME_SAMPLES]));
    }
    audio_spy.wait_captured_at_least(cap_after_sleep + 25);
    assert_eq!(hub.connect_count.load(Ordering::Acquire), 1);
    assert_eq!(hub.sent_snapshot().len(), sent_after_sleep);
    assert_eq!(local_stt_calls.load(Ordering::Acquire), 0);

    drop(sub);
    drop(ctl);
    stop_ipc.store(true, Ordering::Relaxed);
    let _ = connect_stream(&ws.socket);
    ipc_thread.join().expect("ipc join");
    daemon.shutdown();
}
