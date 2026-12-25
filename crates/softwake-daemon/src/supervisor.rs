//! Supervisor / State Actor Thread (`supervisor`).
//!
//! Sole owner of [`softwake_state::Machine`], the validated four-file soul pack,
//! active [`TurnPhase`], and connected push-event IPC subscribers.
//!
//! Zero `Mutex<Runtime>`: IPC handlers, the real-time audio thread, and the
//! conversation worker thread communicate exclusively via bounded `mpsc` channels.
//!
//! Strict boot invariant: ALWAYS boots in [`VoiceState::Sleep`] with zero
//! network calls.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use softwake_audio::{AudioDuplex, Earcon, PlaybackControl};
use softwake_ipc::{
    Command, DaemonEvent, IpcError, ServerMessage, SetupStatus, SoulReport, Status, TurnPhase,
    VoiceState as IpcVoiceState,
};
use softwake_soul::{SoulDir, SoulPack, SoulStatus};
use softwake_state::{
    CooldownConfig, Effect, Event as StateEvent, Machine, StateError, VoiceState,
};
use softwake_voice::{TurnDetector, TurnEvent};
use softwake_wake::{SleepGate, VadEngine, WakeDetector};

use crate::audio_loop::spawn_audio_loop;
use crate::audio_sink::{ActiveCancel, AudioControl, PlaybackAudioSink};
use crate::build_stamp;
use crate::setup::{DEFAULT_LLM_URL, check_setup_status};
use crate::worker::{DaemonConversationEngine, WorkerCmd, spawn_worker};

const SUPERVISOR_CHANNEL_CAP: usize = 512;
const AUDIO_CHANNEL_CAP: usize = 256;
const WORKER_CHANNEL_CAP: usize = 64;
const SHUTDOWN_ACK_TIMEOUT: Duration = Duration::from_secs(5);
const CONTROL_ACK_TIMEOUT: Duration = Duration::from_secs(2);

/// Configuration for the Supervisor actor.
#[derive(Debug, Clone)]
pub struct SupervisorConfig {
    /// Four-file soul pack directory.
    pub soul_dir: SoulDir,
    /// Root model data directory inspected by `GetSetupStatus`.
    pub data_dir: PathBuf,
    /// Configured local LLM base URL reported by `GetSetupStatus`.
    pub llm_endpoint: String,
    /// Phrase cooldown durations (default 800 ms post-wake / post-sleep).
    pub cooldowns: CooldownConfig,
}

impl SupervisorConfig {
    /// Construct a default configuration using XDG / `AppData` model directories.
    #[must_use]
    pub fn with_defaults(soul_dir: SoulDir) -> Self {
        Self {
            soul_dir,
            data_dir: softwake_wake::softwake_data_dir(),
            llm_endpoint: DEFAULT_LLM_URL.to_owned(),
            cooldowns: CooldownConfig::default(),
        }
    }
}

/// Messages processed sequentially by the Supervisor actor thread.
pub enum SupervisorMsg {
    /// IPC client command (`GetStatus`, `WakeFromUi`, `Sleep`, `Hibernate`, etc.).
    ClientCommand {
        /// Command to apply.
        command: Command,
        /// One-shot reply channel.
        reply: SyncSender<Result<Status, IpcError>>,
    },
    /// IPC client mic mute toggle.
    SetMicMute {
        /// `true` mutes mic listening.
        muted: bool,
        /// One-shot reply channel.
        reply: SyncSender<Result<Status, IpcError>>,
    },
    /// IPC client typed text turn (`SendTextTurn`).
    SendTextTurn {
        /// User message text.
        text: String,
        /// One-shot reply channel.
        reply: SyncSender<Result<Status, IpcError>>,
    },
    /// Register an IPC client's push-event writer channel.
    Subscribe {
        /// Unique per-connection client ID.
        client_id: u64,
        /// Bounded writer channel for push [`ServerMessage::Event`] frames.
        tx: SyncSender<ServerMessage>,
        /// One-shot reply carrying the current [`Status`] snapshot.
        reply: SyncSender<Result<Status, IpcError>>,
    },
    /// Unregister an IPC client when its connection closes.
    Unsubscribe {
        /// Client ID to remove.
        client_id: u64,
    },
    /// Throttled (~18 Hz) RMS level + VAD flag from the audio thread.
    AudioLevel {
        /// Peak-normalized RMS amplitude.
        rms: f32,
        /// Whether Sleep Gate VAD currently sees speech.
        speech_active: bool,
    },
    /// Wake phrase detected by `SleepGate`.
    WakePhrase {
        /// Matched phrase text.
        phrase: String,
        /// Confidence / trigger score.
        score: f32,
    },
    /// Sleep phrase detected by `SleepGate`.
    SleepPhrase {
        /// Matched phrase text.
        phrase: String,
        /// Confidence / trigger score.
        score: f32,
    },
    /// Hibernate phrase detected by `SleepGate`.
    HibernatePhrase {
        /// Matched phrase text.
        phrase: String,
        /// Confidence / trigger score.
        score: f32,
    },
    /// AEC-clean barge-in detected and flushed by the audio thread.
    BargeIn {
        /// New playback generation counter after flush.
        generation: u64,
    },
    /// Finalized awake user utterance ready for STT -> LLM -> TTS.
    UtteranceFinalized {
        /// 16 kHz mono `f32` utterance audio.
        pcm: Vec<f32>,
    },
    /// Audio thread reports buffered TTS playback finished draining.
    PlaybackDrained,
    /// Non-fatal audio capture error reported by the audio thread.
    AudioError(String),
    /// Incremental turn event emitted by the conversation worker.
    WorkerEvent {
        /// Turn sequence ID for stale-event filtering.
        turn_id: u64,
        /// Event payload.
        event: TurnEvent,
    },
    /// Worker finished a turn whose STT transcript was empty.
    WorkerEmptyTranscript {
        /// Turn sequence ID.
        turn_id: u64,
    },
    /// Worker encountered a backend error during a turn.
    WorkerError {
        /// Turn sequence ID.
        turn_id: u64,
        /// Human-readable error detail.
        message: String,
    },
    /// Deterministic clock advance helper for unit/integration tests.
    AdvanceClock(Duration),
    /// Shut down supervisor, audio thread, and worker thread cleanly.
    Shutdown,
}

/// Cloneable, non-blocking handle for sending commands and subscribing to events
/// on a running [`ActorDaemon`].
#[derive(Debug, Clone)]
pub struct DaemonHandle {
    tx: SyncSender<SupervisorMsg>,
}

impl DaemonHandle {
    /// Apply one [`Command`] synchronously against the Supervisor actor.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError`] if the command is rejected or the daemon is stopped.
    pub fn command(&self, command: Command) -> Result<Status, IpcError> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx
            .send(SupervisorMsg::ClientCommand {
                command,
                reply: reply_tx,
            })
            .map_err(|_| IpcError::io("daemon supervisor stopped"))?;
        reply_rx
            .recv()
            .map_err(|_| IpcError::io("daemon supervisor closed reply channel"))?
    }

    /// Toggle microphone mute.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError`] if the supervisor is stopped.
    pub fn set_mic_mute(&self, muted: bool) -> Result<Status, IpcError> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx
            .send(SupervisorMsg::SetMicMute {
                muted,
                reply: reply_tx,
            })
            .map_err(|_| IpcError::io("daemon supervisor stopped"))?;
        reply_rx
            .recv()
            .map_err(|_| IpcError::io("daemon supervisor closed reply channel"))?
    }

    /// Submit a typed text turn while awake.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError`] if not awake, empty text, or daemon stopped.
    pub fn send_text_turn(&self, text: String) -> Result<Status, IpcError> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx
            .send(SupervisorMsg::SendTextTurn {
                text,
                reply: reply_tx,
            })
            .map_err(|_| IpcError::io("daemon supervisor stopped"))?;
        reply_rx
            .recv()
            .map_err(|_| IpcError::io("daemon supervisor closed reply channel"))?
    }

    /// Register a push-event subscriber channel for `client_id`.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError`] if the supervisor is stopped.
    pub fn subscribe(
        &self,
        client_id: u64,
        writer_tx: SyncSender<ServerMessage>,
    ) -> Result<Status, IpcError> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx
            .send(SupervisorMsg::Subscribe {
                client_id,
                tx: writer_tx,
                reply: reply_tx,
            })
            .map_err(|_| IpcError::io("daemon supervisor stopped"))?;
        reply_rx
            .recv()
            .map_err(|_| IpcError::io("daemon supervisor closed reply channel"))?
    }

    /// Remove a disconnected push-event subscriber.
    pub fn unsubscribe(&self, client_id: u64) {
        let _ = self.tx.try_send(SupervisorMsg::Unsubscribe { client_id });
    }

    /// Advance the state machine's phrase-cooldown clock (for deterministic tests).
    pub fn advance_clock(&self, elapsed: Duration) {
        let _ = self.tx.send(SupervisorMsg::AdvanceClock(elapsed));
    }

    /// Trigger a clean actor shutdown.
    pub fn request_shutdown(&self) {
        let _ = self.tx.send(SupervisorMsg::Shutdown);
    }
}

/// Running three-thread Phase-1 actor daemon (`audio_loop`, `supervisor`, `worker`).
pub struct ActorDaemon {
    handle: DaemonHandle,
    supervisor_thread: Option<JoinHandle<()>>,
    audio_thread: Option<JoinHandle<()>>,
    worker_thread: Option<JoinHandle<()>>,
}

impl ActorDaemon {
    /// Spawn all three decoupled actor threads strictly in [`VoiceState::Sleep`]
    /// with zero network activity on boot.
    ///
    /// # Panics
    ///
    /// Panics if the OS refuses to spawn a daemon thread.
    #[must_use]
    pub fn spawn<D, V, K, T, E>(
        config: SupervisorConfig,
        duplex: D,
        playback_ctrl: PlaybackControl,
        sleep_gate: SleepGate<V, K>,
        turn_detector: T,
        engine: E,
    ) -> Self
    where
        D: AudioDuplex + Send + 'static,
        V: VadEngine + Send + 'static,
        K: WakeDetector + Send + 'static,
        T: TurnDetector + Send + 'static,
        E: DaemonConversationEngine,
    {
        let (supervisor_tx, supervisor_rx) = mpsc::sync_channel(SUPERVISOR_CHANNEL_CAP);
        let (audio_tx, audio_rx) = mpsc::sync_channel(AUDIO_CHANNEL_CAP);
        let (worker_tx, worker_rx) = mpsc::sync_channel(WORKER_CHANNEL_CAP);
        let active_cancel = ActiveCancel::new();

        let audio_thread = spawn_audio_loop(
            duplex,
            sleep_gate,
            turn_detector,
            audio_rx,
            supervisor_tx.clone(),
            active_cancel.clone(),
        );

        let audio_sink = PlaybackAudioSink::new(playback_ctrl.clone(), audio_tx.clone());
        let worker_thread = spawn_worker(engine, worker_rx, supervisor_tx.clone(), audio_sink);

        let supervisor_thread = spawn_supervisor(
            config,
            supervisor_rx,
            audio_tx,
            worker_tx,
            playback_ctrl,
            active_cancel,
        );

        Self {
            handle: DaemonHandle { tx: supervisor_tx },
            supervisor_thread: Some(supervisor_thread),
            audio_thread: Some(audio_thread),
            worker_thread: Some(worker_thread),
        }
    }

    /// Obtain a cloneable handle for IPC clients and tests.
    #[must_use]
    pub fn handle(&self) -> DaemonHandle {
        self.handle.clone()
    }

    /// Gracefully stop and join all three actor threads.
    pub fn shutdown(mut self) {
        self.shutdown_inner();
    }

    fn shutdown_inner(&mut self) {
        self.handle.request_shutdown();
        if let Some(t) = self.supervisor_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.audio_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.worker_thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for ActorDaemon {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

fn spawn_supervisor(
    config: SupervisorConfig,
    rx: Receiver<SupervisorMsg>,
    audio_tx: SyncSender<AudioControl>,
    worker_tx: SyncSender<WorkerCmd>,
    playback_ctrl: PlaybackControl,
    active_cancel: ActiveCancel,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name("softwaked-supervisor".to_owned())
        .spawn(move || {
            let mut actor =
                SupervisorActor::new(config, audio_tx, worker_tx, playback_ctrl, active_cancel);
            actor.run(&rx);
        })
        .expect("spawn softwaked-supervisor thread")
}

struct SupervisorActor {
    machine: Machine,
    last_tick: Instant,
    soul_dir: SoulDir,
    data_dir: PathBuf,
    llm_endpoint: String,
    soul_status: SoulStatus,
    loaded_pack: Option<SoulPack>,
    active_instructions: Option<String>,
    soul_reload_pending: bool,
    turn_phase: TurnPhase,
    capture_running: bool,
    mic_muted: bool,
    last_capture_level: Option<f32>,
    last_detail: Option<String>,
    subscribers: HashMap<u64, SyncSender<ServerMessage>>,
    audio_tx: SyncSender<AudioControl>,
    worker_tx: SyncSender<WorkerCmd>,
    playback_ctrl: PlaybackControl,
    active_cancel: ActiveCancel,
    turn_seq: u64,
}

impl SupervisorActor {
    fn new(
        config: SupervisorConfig,
        audio_tx: SyncSender<AudioControl>,
        worker_tx: SyncSender<WorkerCmd>,
        playback_ctrl: PlaybackControl,
        active_cancel: ActiveCancel,
    ) -> Self {
        let machine = Machine::new(config.cooldowns);
        debug_assert_eq!(machine.state(), VoiceState::Sleep);

        // Strict boot invariant: local-only soul read, start local audio capture,
        // ZERO network calls, ZERO LLM/STT/TTS invocations.
        let initial_load = config.soul_dir.load();
        let soul_status = SoulStatus::from_result(&initial_load);
        let loaded_pack = initial_load.ok();

        let capture_running = start_capture_sync(&audio_tx);

        Self {
            machine,
            last_tick: Instant::now(),
            soul_dir: config.soul_dir,
            data_dir: config.data_dir,
            llm_endpoint: config.llm_endpoint,
            soul_status,
            loaded_pack,
            active_instructions: None,
            soul_reload_pending: false,
            turn_phase: TurnPhase::Idle,
            capture_running,
            mic_muted: false,
            last_capture_level: None,
            last_detail: Some("booted in sleep".to_owned()),
            subscribers: HashMap::new(),
            audio_tx,
            worker_tx,
            playback_ctrl,
            active_cancel,
            turn_seq: 0,
        }
    }

    fn run(&mut self, rx: &Receiver<SupervisorMsg>) {
        while let Ok(msg) = rx.recv() {
            if !self.handle_message(msg) {
                break;
            }
        }
        self.active_cancel.cancel_current();
        let _ = self.playback_ctrl.flush();
        let _ = self.worker_tx.send(WorkerCmd::Stop);
        let _ = self.audio_tx.send(AudioControl::Shutdown);
    }

    fn advance_wall_clock(&mut self) {
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(self.last_tick);
        self.last_tick = now;
        self.machine.advance(elapsed);
    }

    #[allow(clippy::too_many_lines)]
    fn handle_message(&mut self, msg: SupervisorMsg) -> bool {
        match msg {
            SupervisorMsg::ClientCommand { command, reply } => {
                self.advance_wall_clock();
                let result = self.handle_command(command);
                let _ = reply.send(result);
            }
            SupervisorMsg::SetMicMute { muted, reply } => {
                self.advance_wall_clock();
                let status = self.set_mic_mute(muted);
                let _ = reply.send(Ok(status));
            }
            SupervisorMsg::SendTextTurn { text, reply } => {
                self.advance_wall_clock();
                let result = self.handle_text_turn(&text);
                let _ = reply.send(result);
            }
            SupervisorMsg::Subscribe {
                client_id,
                tx,
                reply,
            } => {
                self.advance_wall_clock();
                self.subscribers.insert(client_id, tx);
                let _ = reply.send(Ok(self.status(None)));
            }
            SupervisorMsg::Unsubscribe { client_id } => {
                self.subscribers.remove(&client_id);
            }
            SupervisorMsg::AudioLevel { rms, speech_active } => {
                self.last_capture_level = Some(rms);
                self.broadcast(&DaemonEvent::AudioLevel { rms, speech_active });
            }
            SupervisorMsg::WakePhrase { phrase, score } => {
                self.advance_wall_clock();
                tracing::info!(
                    %phrase,
                    score = format_args!("{score:.3}"),
                    "KWS wake phrase detected"
                );
                match self.enter_awake(Some((phrase.clone(), score))) {
                    Ok(_) => {}
                    Err(err) => {
                        tracing::debug!(%phrase, %err, "wake phrase rejected");
                        self.broadcast(&DaemonEvent::Error {
                            message: err.to_string(),
                        });
                    }
                }
            }
            SupervisorMsg::SleepPhrase { phrase, score } => {
                self.advance_wall_clock();
                tracing::info!(
                    %phrase,
                    score = format_args!("{score:.3}"),
                    "KWS sleep phrase detected"
                );
                match self.apply_transition(
                    Command::Sleep,
                    StateEvent::SleepPhrase,
                    Some((phrase.clone(), score)),
                ) {
                    Ok(_) => {}
                    Err(err) => {
                        tracing::debug!(%phrase, %err, "sleep phrase rejected");
                    }
                }
            }
            SupervisorMsg::HibernatePhrase { phrase, score } => {
                self.advance_wall_clock();
                tracing::info!(
                    %phrase,
                    score = format_args!("{score:.3}"),
                    "KWS hibernate phrase detected"
                );
                match self.apply_transition(
                    Command::Hibernate,
                    StateEvent::HibernatePhrase,
                    Some((phrase.clone(), score)),
                ) {
                    Ok(_) => {}
                    Err(err) => {
                        tracing::debug!(%phrase, %err, "hibernate phrase rejected");
                    }
                }
            }
            SupervisorMsg::BargeIn { generation } => {
                if self.machine.state() == VoiceState::Awake {
                    tracing::info!(generation, "AEC-clean barge-in triggered");
                    self.active_cancel.cancel_current();
                    self.turn_seq = self.turn_seq.wrapping_add(1);
                    self.last_detail = Some("barge-in".to_owned());
                    self.broadcast(&DaemonEvent::BargeIn);
                    self.set_turn_phase(TurnPhase::Listening);
                }
            }
            SupervisorMsg::UtteranceFinalized { pcm } => {
                if self.machine.state() == VoiceState::Awake {
                    self.dispatch_audio_turn(pcm);
                }
            }
            SupervisorMsg::PlaybackDrained => {
                if self.machine.state() == VoiceState::Awake
                    && self.turn_phase == TurnPhase::Speaking
                {
                    self.set_turn_phase(TurnPhase::Listening);
                }
            }
            SupervisorMsg::AudioError(message) => {
                self.broadcast(&DaemonEvent::Error { message });
            }
            SupervisorMsg::WorkerEvent { turn_id, event } => {
                self.handle_worker_event(turn_id, event);
            }
            SupervisorMsg::WorkerEmptyTranscript { turn_id } => {
                if turn_id == self.turn_seq && self.machine.state() == VoiceState::Awake {
                    self.set_turn_phase(TurnPhase::Listening);
                }
            }
            SupervisorMsg::WorkerError { turn_id, message } => {
                if turn_id == self.turn_seq && self.machine.state() == VoiceState::Awake {
                    self.last_detail = Some(message.clone());
                    self.broadcast(&DaemonEvent::Error { message });
                    self.set_turn_phase(TurnPhase::Listening);
                }
            }
            SupervisorMsg::AdvanceClock(elapsed) => {
                self.machine.advance(elapsed);
            }
            SupervisorMsg::Shutdown => return false,
        }
        true
    }

    fn handle_command(&mut self, command: Command) -> Result<Status, IpcError> {
        match command {
            Command::GetStatus | Command::SubscribeEvents => Ok(self.status(None)),
            Command::GetSetupStatus => {
                let setup = check_setup_status(&self.soul_dir, &self.data_dir, &self.llm_endpoint);
                Ok(self.status(Some(setup)))
            }
            Command::WakeFromUi => self.enter_awake(None),
            Command::Sleep => self.apply_transition(Command::Sleep, StateEvent::UiSleep, None),
            Command::Hibernate => {
                self.apply_transition(Command::Hibernate, StateEvent::UiHibernate, None)
            }
            Command::UiResume => {
                self.apply_transition(Command::UiResume, StateEvent::UiResume, None)
            }
            Command::ReloadSoul => Ok(self.reload_soul()),
            Command::SendTextTurn => Err(IpcError::protocol(
                "send_text_turn requires ClientMessage::SendTextTurn with text payload",
            )),
        }
    }

    fn set_mic_mute(&mut self, muted: bool) -> Status {
        self.mic_muted = muted;
        let _ = self.audio_tx.send(AudioControl::SetMicMuted(muted));
        self.last_detail = Some(if muted {
            "mic muted".to_owned()
        } else {
            "mic unmuted".to_owned()
        });
        self.broadcast_state_changed();
        self.status(None)
    }

    fn handle_text_turn(&mut self, text: &str) -> Result<Status, IpcError> {
        if self.machine.state() != VoiceState::Awake {
            return Err(IpcError::IllegalTransition {
                from: to_ipc_state(self.machine.state()),
                command: Command::SendTextTurn,
                reason: "daemon must be awake to run a conversation turn".to_owned(),
            });
        }
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(IpcError::protocol("text turn cannot be empty"));
        }
        let system_prompt = self.active_instructions.clone().unwrap_or_default();

        // Cancel any in-flight turn and flush queued playback once before starting the new turn.
        let cancel = self.active_cancel.replace_fresh();
        let (flush_tx, flush_rx) = mpsc::sync_channel(1);
        let _ = self.audio_tx.send(AudioControl::Flush {
            ack: Some(flush_tx),
        });
        let _ = flush_rx.recv_timeout(CONTROL_ACK_TIMEOUT);

        self.turn_seq = self.turn_seq.wrapping_add(1);
        let turn_id = self.turn_seq;
        self.last_detail = Some("thinking".to_owned());
        self.set_turn_phase(TurnPhase::Thinking);

        self.worker_tx
            .send(WorkerCmd::RunTextTurn {
                turn_id,
                text: trimmed.to_owned(),
                system_prompt,
                cancel,
            })
            .map_err(|_| IpcError::io("conversation worker stopped"))?;

        Ok(self.status(None))
    }

    fn dispatch_audio_turn(&mut self, pcm: Vec<f32>) {
        let system_prompt = self.active_instructions.clone().unwrap_or_default();
        let cancel = self.active_cancel.replace_fresh();
        self.turn_seq = self.turn_seq.wrapping_add(1);
        let turn_id = self.turn_seq;
        self.last_detail = Some("thinking".to_owned());
        self.set_turn_phase(TurnPhase::Thinking);

        let _ = self.worker_tx.send(WorkerCmd::RunAudioTurn {
            turn_id,
            pcm,
            system_prompt,
            cancel,
        });
    }

    fn enter_awake(&mut self, wake_phrase: Option<(String, f32)>) -> Result<Status, IpcError> {
        if self.machine.state() != VoiceState::Sleep {
            return Err(IpcError::IllegalTransition {
                from: to_ipc_state(self.machine.state()),
                command: Command::WakeFromUi,
                reason: format!("cannot wake from {}", self.machine.state()),
            });
        }

        // Fail closed: re-validate the four-file soul pack before entering awake.
        let load_result = self.soul_dir.load();
        self.soul_status = SoulStatus::from_result(&load_result);
        let pack = match load_result {
            Ok(pack) => {
                self.loaded_pack = Some(pack.clone());
                pack
            }
            Err(error) => {
                self.loaded_pack = None;
                return Err(IpcError::SoulInvalid {
                    reason: error.to_string(),
                });
            }
        };

        let applied = self
            .machine
            .apply(StateEvent::WakePhrase)
            .map_err(|error| map_state_error(Command::WakeFromUi, error))?;

        if let Some((phrase, score)) = wake_phrase {
            self.broadcast(&DaemonEvent::WakeDetected { phrase, score });
        }

        self.apply_effects(applied.effects, applied.to, Some(&pack));
        self.soul_reload_pending = false;

        let detail = format!("{} -> {}", applied.from, applied.to);
        tracing::info!(from = %applied.from, to = %applied.to, "daemon state transition");
        self.last_detail = Some(detail);
        self.broadcast_state_changed();
        self.broadcast(&DaemonEvent::TurnPhaseChanged {
            phase: self.turn_phase,
        });
        Ok(self.status(None))
    }

    fn apply_transition(
        &mut self,
        command: Command,
        event: StateEvent,
        sleep_phrase: Option<(String, f32)>,
    ) -> Result<Status, IpcError> {
        let applied = self
            .machine
            .apply(event)
            .map_err(|error| map_state_error(command, error))?;

        if let Some((phrase, score)) = sleep_phrase {
            self.broadcast(&DaemonEvent::SleepDetected { phrase, score });
        }

        self.apply_effects(applied.effects, applied.to, None);

        let detail = format!("{} -> {}", applied.from, applied.to);
        tracing::info!(from = %applied.from, to = %applied.to, "daemon state transition");
        self.last_detail = Some(detail);
        self.broadcast_state_changed();
        self.broadcast(&DaemonEvent::TurnPhaseChanged {
            phase: self.turn_phase,
        });
        Ok(self.status(None))
    }

    fn apply_effects(
        &mut self,
        effects: &[Effect],
        target_state: VoiceState,
        wake_pack: Option<&SoulPack>,
    ) {
        for effect in effects {
            match effect {
                Effect::OpenSession => {
                    self.active_instructions = wake_pack.map(SoulPack::render_instructions);
                    self.turn_phase = TurnPhase::Listening;
                    let _ = self
                        .audio_tx
                        .send(AudioControl::SetVoiceState(VoiceState::Awake));
                    let _ = self
                        .audio_tx
                        .send(AudioControl::SetTurnPhase(TurnPhase::Listening));
                    let _ = self.audio_tx.send(AudioControl::PlayEarcon {
                        earcon: Earcon::Wake,
                    });
                    let _ = self.worker_tx.send(WorkerCmd::PrepareSession);
                }
                Effect::ReleaseActingResources => {
                    // Synchronous teardown: cancel active turn, flush speaker, play local chime,
                    // wait for ConversationEngine::shutdown() (including any managed llama-server).
                    let teardown_start = Instant::now();
                    self.active_cancel.cancel_current();
                    self.turn_seq = self.turn_seq.wrapping_add(1);
                    let (flush_tx, flush_rx) = mpsc::sync_channel(1);
                    let _ = self.audio_tx.send(AudioControl::Flush {
                        ack: Some(flush_tx),
                    });
                    let _ = flush_rx.recv_timeout(CONTROL_ACK_TIMEOUT);

                    let chime = if target_state == VoiceState::Hibernate {
                        Earcon::Hibernate
                    } else {
                        Earcon::Sleep
                    };
                    let _ = self
                        .audio_tx
                        .send(AudioControl::PlayEarcon { earcon: chime });

                    let (shutdown_tx, shutdown_rx) = mpsc::sync_channel(1);
                    if self
                        .worker_tx
                        .send(WorkerCmd::Shutdown { ack: shutdown_tx })
                        .is_ok()
                    {
                        let _ = shutdown_rx.recv_timeout(SHUTDOWN_ACK_TIMEOUT);
                    }

                    self.active_instructions = None;
                    self.turn_phase = TurnPhase::Idle;
                    let _ = self
                        .audio_tx
                        .send(AudioControl::SetVoiceState(target_state));
                    let _ = self
                        .audio_tx
                        .send(AudioControl::SetTurnPhase(TurnPhase::Idle));
                    tracing::info!(
                        target = %target_state,
                        teardown_ms = u64::try_from(teardown_start.elapsed().as_millis()).unwrap_or(u64::MAX),
                        "synchronous sleep teardown complete"
                    );
                }
                Effect::StopCapture => {
                    let (ack_tx, ack_rx) = mpsc::sync_channel(1);
                    let _ = self
                        .audio_tx
                        .send(AudioControl::SetVoiceState(VoiceState::Hibernate));
                    let _ = self
                        .audio_tx
                        .send(AudioControl::SetTurnPhase(TurnPhase::Idle));
                    let _ = self
                        .audio_tx
                        .send(AudioControl::StopCapture { ack: Some(ack_tx) });
                    let _ = ack_rx.recv_timeout(CONTROL_ACK_TIMEOUT);
                    self.capture_running = false;
                    self.last_capture_level = None;
                    self.turn_phase = TurnPhase::Idle;
                }
                Effect::StartCapture => {
                    self.capture_running = start_capture_sync(&self.audio_tx);
                    let _ = self
                        .audio_tx
                        .send(AudioControl::SetVoiceState(VoiceState::Sleep));
                    let _ = self
                        .audio_tx
                        .send(AudioControl::SetTurnPhase(TurnPhase::Idle));
                    self.turn_phase = TurnPhase::Idle;
                }
            }
        }
    }

    fn reload_soul(&mut self) -> Status {
        let result = self.soul_dir.load();
        self.soul_status = SoulStatus::from_result(&result);
        match result {
            Ok(pack) => {
                self.loaded_pack = Some(pack);
                if self.machine.state() == VoiceState::Awake {
                    self.soul_reload_pending = true;
                    self.last_detail =
                        Some("soul reloaded; applies on next transition to awake".to_owned());
                } else {
                    self.soul_reload_pending = false;
                    self.last_detail = Some("soul pack reloaded".to_owned());
                }
            }
            Err(error) => {
                self.loaded_pack = None;
                self.soul_reload_pending = true;
                self.last_detail = Some(format!("soul reload invalid: {error}"));
            }
        }
        self.broadcast_state_changed();
        self.status(None)
    }

    fn handle_worker_event(&mut self, turn_id: u64, event: TurnEvent) {
        if turn_id != self.turn_seq || self.machine.state() != VoiceState::Awake {
            return;
        }
        match event {
            TurnEvent::Transcript(text) => {
                self.broadcast(&DaemonEvent::Transcript { text });
            }
            TurnEvent::AssistantDelta(text) => {
                self.broadcast(&DaemonEvent::AssistantDelta { text });
            }
            TurnEvent::SpeakingStarted => {
                self.last_detail = Some("speaking".to_owned());
                self.set_turn_phase(TurnPhase::Speaking);
            }
            TurnEvent::TurnCompleted { full_reply } => {
                self.last_detail = Some("turn completed".to_owned());
                self.broadcast(&DaemonEvent::TurnCompleted { reply: full_reply });
                if self.turn_phase == TurnPhase::Speaking {
                    // FIFO barrier: audio_loop drains all queued EnqueuePcm16k chunks
                    // first, then reports PlaybackDrained once speaker playback finishes.
                    let _ = self.audio_tx.try_send(AudioControl::CheckPlaybackDrained);
                } else {
                    self.set_turn_phase(TurnPhase::Listening);
                }
            }
            TurnEvent::TurnCancelled => {
                if self.turn_phase != TurnPhase::Listening {
                    self.set_turn_phase(TurnPhase::Listening);
                }
            }
        }
    }

    fn set_turn_phase(&mut self, phase: TurnPhase) {
        if self.turn_phase != phase {
            self.turn_phase = phase;
            let _ = self.audio_tx.send(AudioControl::SetTurnPhase(phase));
            self.broadcast(&DaemonEvent::TurnPhaseChanged { phase });
        }
    }

    fn broadcast_state_changed(&mut self) {
        self.broadcast(&DaemonEvent::StateChanged {
            state: to_ipc_state(self.machine.state()),
            turn_phase: self.turn_phase,
            mic_muted: self.mic_muted,
            soul_ready: self.soul_status.is_valid(),
            capture_running: self.capture_running,
            detail: self.last_detail.clone(),
        });
    }

    fn broadcast(&mut self, event: &DaemonEvent) {
        if self.subscribers.is_empty() {
            return;
        }
        let is_level = matches!(event, DaemonEvent::AudioLevel { .. });
        let mut dead = Vec::new();
        for (&id, tx) in &self.subscribers {
            match tx.try_send(ServerMessage::Event {
                body: event.clone(),
            }) {
                Ok(()) => {}
                Err(TrySendError::Disconnected(_)) => dead.push(id),
                Err(TrySendError::Full(_)) => {
                    if !is_level {
                        tracing::debug!(client_id = id, "dropping IPC event for slow subscriber");
                    }
                }
            }
        }
        for id in dead {
            self.subscribers.remove(&id);
        }
    }

    fn status(&self, setup: Option<SetupStatus>) -> Status {
        Status {
            state: to_ipc_state(self.machine.state()),
            turn_phase: self.turn_phase,
            capture_running: self.capture_running,
            capture_level: if self.capture_running {
                self.last_capture_level
            } else {
                None
            },
            mic_muted: self.mic_muted,
            soul_reload_pending: self.soul_reload_pending,
            soul: Some(SoulReport {
                ok: self.soul_status.is_valid(),
                reason: self.soul_status.reason().map(str::to_owned),
            }),
            setup,
            detail: self.last_detail.clone(),
            build: Some(build_stamp()),
        }
    }
}

fn start_capture_sync(audio_tx: &SyncSender<AudioControl>) -> bool {
    let (ack_tx, ack_rx) = mpsc::sync_channel(1);
    if audio_tx
        .send(AudioControl::StartCapture { ack: Some(ack_tx) })
        .is_err()
    {
        return false;
    }
    match ack_rx.recv_timeout(CONTROL_ACK_TIMEOUT) {
        Ok(Ok(())) => true,
        Ok(Err(err)) => {
            tracing::warn!(error = %err, "failed to start audio capture");
            false
        }
        Err(_) => false,
    }
}

const fn to_ipc_state(state: VoiceState) -> IpcVoiceState {
    match state {
        VoiceState::Sleep => IpcVoiceState::Sleep,
        VoiceState::Awake => IpcVoiceState::Awake,
        VoiceState::Hibernate => IpcVoiceState::Hibernate,
    }
}

fn map_state_error(command: Command, error: StateError) -> IpcError {
    match error {
        StateError::IllegalTransition {
            from,
            event,
            reason,
        } => IpcError::IllegalTransition {
            from: to_ipc_state(from),
            command,
            reason: format!("{event} rejected: {reason}"),
        },
        StateError::Cooldown { remaining, .. } => IpcError::Cooldown {
            command,
            remaining_ms: u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX),
            detail: Some("phrase cooldown active".to_owned()),
        },
        StateError::ToolsForbidden { state } => IpcError::IllegalTransition {
            from: to_ipc_state(state),
            command,
            reason: format!("acting forbidden while {state}"),
        },
    }
}
