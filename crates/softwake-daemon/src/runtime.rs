//! Minimal Phase-1 daemon runtime anchored on [`softwake_state::Machine`].
//!
//! Boots strictly into [`VoiceState::Sleep`] with zero network I/O.
//! Validates the four-file soul pack locally via [`softwake_soul`] and maps
//! IPC commands to legal state transitions and side effects.

use std::time::Duration;

use softwake_audio::{AudioCapture, MockAudioCapture, rms_level};
use softwake_ipc::{
    Command, Event as IpcEvent, IpcError, SoulReport, Status, VoiceState as IpcVoiceState,
};
use softwake_soul::{SoulDir, SoulPack, SoulStatus};
use softwake_state::{
    CooldownConfig, Effect, Event as StateEvent, Machine, StateError, VoiceState,
};
use softwake_voice::{ConversationEngine, MockConversationEngine};
use softwake_wake::{NullDetector, PhraseHit, WakeDetector};

/// Compile-time daemon build stamp (`0.1.0 · abc1234 · stamp`).
#[must_use]
pub fn build_stamp() -> String {
    format!(
        "{} · {} · {}",
        env!("SOFTWAKE_DAEMON_VERSION"),
        env!("SOFTWAKE_DAEMON_GIT_SHA"),
        env!("SOFTWAKE_DAEMON_BUILT_AT"),
    )
}

/// Result of handling one client command or state mutation.
#[derive(Debug, Clone, PartialEq)]
pub struct TransitionOutcome {
    /// Updated daemon status snapshot.
    pub status: Status,
    /// Optional event to broadcast when the voice state changed.
    pub event: Option<IpcEvent>,
}

/// Phase-1 daemon state container.
///
/// Always starts in [`VoiceState::Sleep`] with microphone capture enabled on
/// the local mock boundary and zero network connections.
#[derive(Debug)]
pub struct DaemonRuntime {
    machine: Machine,
    soul_dir: SoulDir,
    soul_status: SoulStatus,
    loaded_pack: Option<SoulPack>,
    active_instructions: Option<String>,
    soul_reload_pending: bool,
    capture: MockAudioCapture,
    wake: NullDetector,
    conversation: MockConversationEngine,
    mic_muted: bool,
    last_capture_level: Option<f32>,
    last_detail: Option<String>,
}

impl DaemonRuntime {
    /// Boot the Phase-1 daemon strictly into [`VoiceState::Sleep`].
    ///
    /// Performs local-only soul validation and starts the passive audio
    /// capture boundary. Makes zero network calls.
    #[must_use]
    pub fn new(soul_dir: SoulDir, cooldowns: CooldownConfig) -> Self {
        let machine = Machine::new(cooldowns);
        debug_assert_eq!(machine.state(), VoiceState::Sleep);

        let mut capture = MockAudioCapture::default();
        if machine.state().allows_capture() {
            let _ = capture.start();
        }

        let initial_load = soul_dir.load();
        let soul_status = SoulStatus::from_result(&initial_load);
        let loaded_pack = initial_load.ok();

        Self {
            machine,
            soul_dir,
            soul_status,
            loaded_pack,
            active_instructions: None,
            soul_reload_pending: false,
            capture,
            wake: NullDetector,
            conversation: MockConversationEngine::default(),
            mic_muted: false,
            last_capture_level: None,
            last_detail: Some("booted in sleep".to_owned()),
        }
    }

    /// Current voice state from [`softwake_state::Machine`].
    #[must_use]
    pub const fn state(&self) -> VoiceState {
        self.machine.state()
    }

    /// Whether the local capture boundary is currently running.
    #[must_use]
    pub const fn capture_running(&self) -> bool {
        self.capture.is_running()
    }

    /// Whether microphone listening is muted by the operator.
    #[must_use]
    pub const fn mic_muted(&self) -> bool {
        self.mic_muted
    }

    /// Active rendered system prompt (present only while [`VoiceState::Awake`]).
    #[must_use]
    pub fn active_instructions(&self) -> Option<&str> {
        self.active_instructions.as_deref()
    }

    /// Advance the state machine's phrase-cooldown clock.
    pub const fn advance(&mut self, elapsed: Duration) {
        self.machine.advance(elapsed);
    }

    /// Build a wire [`Status`] snapshot without mutating state.
    #[must_use]
    pub fn status(&self) -> Status {
        let phase = match self.machine.state() {
            VoiceState::Awake => Some("listening".to_owned()),
            VoiceState::Sleep | VoiceState::Hibernate => None,
        };
        Status {
            state: to_ipc_state(self.machine.state()),
            capture_running: self.capture.is_running(),
            capture_level: if self.capture.is_running() {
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
            phase,
            detail: self.last_detail.clone(),
            build: Some(build_stamp()),
        }
    }

    /// Drain one pending mock audio frame through the wake detector boundary.
    ///
    /// Returns [`PhraseHit::None`] when capture is stopped, muted, or empty.
    #[must_use]
    pub fn poll_audio_once(&mut self) -> PhraseHit {
        if !self.capture.is_running() || self.mic_muted {
            return PhraseHit::None;
        }
        let Some(frame) = self.capture.poll_frame() else {
            return PhraseHit::None;
        };
        self.last_capture_level = Some(rms_level(frame.samples()));
        self.wake.push_samples(frame.samples())
    }

    /// Apply one Phase-1 [`Command`].
    ///
    /// # Errors
    ///
    /// Returns [`IpcError`] when the transition is illegal, cooling down, or
    /// blocked by an invalid soul pack. State is unchanged on error.
    pub fn handle_command(&mut self, command: Command) -> Result<TransitionOutcome, IpcError> {
        match command {
            Command::GetStatus => Ok(TransitionOutcome {
                status: self.status(),
                event: None,
            }),
            Command::WakeFromUi => self.wake_from_ui(),
            Command::Sleep => self.apply_transition(Command::Sleep, StateEvent::UiSleep),
            Command::Hibernate => {
                self.apply_transition(Command::Hibernate, StateEvent::UiHibernate)
            }
            Command::UiResume => self.apply_transition(Command::UiResume, StateEvent::UiResume),
            Command::ReloadSoul => Ok(self.reload_soul()),
            Command::SubscribeEvents => {
                self.last_detail =
                    Some("subscribed to events (push stream activates in PR 5)".to_owned());
                Ok(TransitionOutcome {
                    status: self.status(),
                    event: None,
                })
            }
        }
    }

    /// Toggle microphone mute without changing the voice state.
    pub fn set_mic_mute(&mut self, muted: bool) -> TransitionOutcome {
        self.mic_muted = muted;
        self.last_detail = Some(if muted {
            "mic muted".to_owned()
        } else {
            "mic unmuted".to_owned()
        });
        TransitionOutcome {
            status: self.status(),
            event: None,
        }
    }

    /// Apply a local wake-engine [`PhraseHit`].
    ///
    /// # Errors
    ///
    /// Returns [`IpcError`] when the hit is illegal or blocked by cooldown /
    /// invalid soul pack.
    pub fn handle_phrase_hit(
        &mut self,
        hit: PhraseHit,
    ) -> Result<Option<TransitionOutcome>, IpcError> {
        match hit {
            PhraseHit::None => Ok(None),
            PhraseHit::Wake => self.wake_from_ui().map(Some),
            PhraseHit::Sleep => self
                .apply_transition(Command::Sleep, StateEvent::SleepPhrase)
                .map(Some),
            PhraseHit::Hibernate => self
                .apply_transition(Command::Hibernate, StateEvent::HibernatePhrase)
                .map(Some),
        }
    }

    fn wake_from_ui(&mut self) -> Result<TransitionOutcome, IpcError> {
        if self.machine.state() != VoiceState::Sleep {
            return Err(IpcError::IllegalTransition {
                from: to_ipc_state(self.machine.state()),
                command: Command::WakeFromUi,
                reason: format!("cannot wake from {}", self.machine.state()),
            });
        }

        // Fail closed: re-validate or use the current soul pack before entering awake.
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
        self.apply_effects(applied.effects, Some(&pack));
        self.soul_reload_pending = false;

        let detail = format!("{} -> {}", applied.from, applied.to);
        tracing::info!(from = %applied.from, to = %applied.to, "daemon state transition");
        self.last_detail = Some(detail.clone());
        Ok(TransitionOutcome {
            status: self.status(),
            event: Some(IpcEvent::StateChanged {
                state: to_ipc_state(applied.to),
                previous: to_ipc_state(applied.from),
                capture_running: self.capture.is_running(),
                detail: Some(detail),
            }),
        })
    }

    fn apply_transition(
        &mut self,
        command: Command,
        event: StateEvent,
    ) -> Result<TransitionOutcome, IpcError> {
        let applied = self
            .machine
            .apply(event)
            .map_err(|error| map_state_error(command, error))?;
        self.apply_effects(applied.effects, None);

        let detail = format!("{} -> {}", applied.from, applied.to);
        self.last_detail = Some(detail.clone());
        Ok(TransitionOutcome {
            status: self.status(),
            event: Some(IpcEvent::StateChanged {
                state: to_ipc_state(applied.to),
                previous: to_ipc_state(applied.from),
                capture_running: self.capture.is_running(),
                detail: Some(detail),
            }),
        })
    }

    fn apply_effects(&mut self, effects: &[Effect], wake_pack: Option<&SoulPack>) {
        for effect in effects {
            match effect {
                Effect::OpenSession => {
                    self.conversation.reset();
                    self.active_instructions = wake_pack.map(SoulPack::render_instructions);
                }
                Effect::ReleaseActingResources => {
                    self.conversation.reset();
                    self.active_instructions = None;
                }
                Effect::StopCapture => {
                    let _ = self.capture.stop();
                    self.last_capture_level = None;
                }
                Effect::StartCapture => {
                    let _ = self.capture.start();
                }
            }
        }
    }

    fn reload_soul(&mut self) -> TransitionOutcome {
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
        TransitionOutcome {
            status: self.status(),
            event: None,
        }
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

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use softwake_ipc::{Command, Event as IpcEvent, IpcError, VoiceState as IpcVoiceState};
    use softwake_soul::SoulDir;
    use softwake_state::{CooldownConfig, VoiceState};
    use softwake_wake::PhraseHit;

    use super::DaemonRuntime;

    struct TempSoul {
        path: PathBuf,
    }

    impl TempSoul {
        fn valid() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(1);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("softwake-daemon-soul-{}-{n}", std::process::id()));
            fs::create_dir_all(&path).expect("temp dir");
            fs::write(path.join("soul.md"), "You are Softwake.\n").expect("soul");
            fs::write(path.join("user.md"), "Name: Ada.\n").expect("user");
            fs::write(path.join("rules.md"), "Keep replies brief.\n").expect("rules");
            fs::write(path.join("glossary.md"), "docs → /path/to/docs\n").expect("glossary");
            Self { path }
        }

        fn empty_dir() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(10_000);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("softwake-daemon-empty-{}-{n}", std::process::id()));
            fs::create_dir_all(&path).expect("temp dir");
            Self { path }
        }

        fn dir(&self) -> SoulDir {
            SoulDir::new(self.path.clone())
        }
    }

    impl Drop for TempSoul {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn zero_cooldown() -> CooldownConfig {
        CooldownConfig {
            post_wake: Duration::ZERO,
            post_sleep: Duration::ZERO,
        }
    }

    #[test]
    fn boots_strictly_into_sleep_with_capture_running() {
        let soul = TempSoul::valid();
        let runtime = DaemonRuntime::new(soul.dir(), CooldownConfig::default());
        assert_eq!(runtime.state(), VoiceState::Sleep);
        assert!(runtime.capture_running());
        assert!(!runtime.mic_muted());
        assert!(runtime.active_instructions().is_none());

        let status = runtime.status();
        assert_eq!(status.state, IpcVoiceState::Sleep);
        assert!(status.capture_running);
        assert!(status.soul.as_ref().is_some_and(|s| s.ok));
        assert!(status.build.is_some());
    }

    #[test]
    fn wake_fails_closed_when_soul_pack_is_invalid() {
        let soul = TempSoul::empty_dir();
        let mut runtime = DaemonRuntime::new(soul.dir(), zero_cooldown());
        assert_eq!(runtime.state(), VoiceState::Sleep);
        assert!(runtime.status().soul.as_ref().is_some_and(|s| !s.ok));

        let err = runtime
            .handle_command(Command::WakeFromUi)
            .expect_err("invalid soul must refuse wake");
        assert!(matches!(err, IpcError::SoulInvalid { .. }));
        assert_eq!(runtime.state(), VoiceState::Sleep);
        assert!(runtime.active_instructions().is_none());
    }

    #[test]
    fn full_phase1_state_cycle_sleep_awake_sleep_hibernate_resume() {
        let soul = TempSoul::valid();
        let mut runtime = DaemonRuntime::new(soul.dir(), zero_cooldown());

        // Sleep -> Awake
        let wake = runtime
            .handle_command(Command::WakeFromUi)
            .expect("wake from sleep");
        assert_eq!(wake.status.state, IpcVoiceState::Awake);
        assert!(wake.status.capture_running);
        assert!(runtime.active_instructions().is_some());
        assert!(matches!(
            wake.event,
            Some(IpcEvent::StateChanged {
                state: IpcVoiceState::Awake,
                previous: IpcVoiceState::Sleep,
                capture_running: true,
                ..
            })
        ));

        // Awake -> Sleep
        let sleep = runtime
            .handle_command(Command::Sleep)
            .expect("sleep from awake");
        assert_eq!(sleep.status.state, IpcVoiceState::Sleep);
        assert!(sleep.status.capture_running);
        assert!(runtime.active_instructions().is_none());

        // Sleep -> Hibernate
        let hib = runtime
            .handle_command(Command::Hibernate)
            .expect("hibernate from sleep");
        assert_eq!(hib.status.state, IpcVoiceState::Hibernate);
        assert!(!hib.status.capture_running);
        assert!(!runtime.capture_running());

        // Hibernate refuses wake and sleep
        assert!(matches!(
            runtime.handle_command(Command::WakeFromUi),
            Err(IpcError::IllegalTransition {
                from: IpcVoiceState::Hibernate,
                ..
            })
        ));
        assert!(matches!(
            runtime.handle_command(Command::Sleep),
            Err(IpcError::IllegalTransition {
                from: IpcVoiceState::Hibernate,
                ..
            })
        ));

        // Hibernate -> Sleep via UiResume (never directly Awake)
        let resumed = runtime
            .handle_command(Command::UiResume)
            .expect("resume to sleep");
        assert_eq!(resumed.status.state, IpcVoiceState::Sleep);
        assert!(resumed.status.capture_running);
        assert!(runtime.active_instructions().is_none());
    }

    #[test]
    fn resume_cooldown_guards_immediate_wake_until_clock_advances() {
        let soul = TempSoul::valid();
        let mut runtime = DaemonRuntime::new(soul.dir(), CooldownConfig::default());
        runtime
            .handle_command(Command::Hibernate)
            .expect("hibernate");
        runtime.handle_command(Command::UiResume).expect("resume");
        assert!(matches!(
            runtime.handle_command(Command::WakeFromUi),
            Err(IpcError::Cooldown { .. })
        ));
        runtime.advance(CooldownConfig::default().post_sleep);
        let wake = runtime
            .handle_command(Command::WakeFromUi)
            .expect("wake after cooldown");
        assert_eq!(wake.status.state, IpcVoiceState::Awake);
    }

    #[test]
    fn mic_mute_reload_soul_and_subscribe_events_preserve_voice_state() {
        let soul = TempSoul::valid();
        let mut runtime = DaemonRuntime::new(soul.dir(), zero_cooldown());

        let muted = runtime.set_mic_mute(true);
        assert!(muted.status.mic_muted);
        assert_eq!(muted.status.state, IpcVoiceState::Sleep);

        let sub = runtime
            .handle_command(Command::SubscribeEvents)
            .expect("subscribe placeholder");
        assert_eq!(sub.status.state, IpcVoiceState::Sleep);

        runtime
            .handle_command(Command::WakeFromUi)
            .expect("enter awake");
        fs::write(soul.path.join("soul.md"), "Updated persona.\n").expect("update soul");
        let reloaded = runtime
            .handle_command(Command::ReloadSoul)
            .expect("reload soul while awake");
        assert!(reloaded.status.soul_reload_pending);
        assert!(
            runtime
                .active_instructions()
                .expect("instructions")
                .contains("You are Softwake.")
        );

        runtime.handle_command(Command::Sleep).expect("sleep");
        runtime
            .handle_command(Command::WakeFromUi)
            .expect("re-wake");
        assert!(!runtime.status().soul_reload_pending);
        assert!(
            runtime
                .active_instructions()
                .expect("updated instructions")
                .contains("Updated persona.")
        );
    }

    #[test]
    fn phrase_hits_drive_state_transitions() {
        let soul = TempSoul::valid();
        let mut runtime = DaemonRuntime::new(soul.dir(), zero_cooldown());
        assert!(
            runtime
                .handle_phrase_hit(PhraseHit::None)
                .expect("none")
                .is_none()
        );
        let woken = runtime
            .handle_phrase_hit(PhraseHit::Wake)
            .expect("wake")
            .expect("outcome");
        assert_eq!(woken.status.state, IpcVoiceState::Awake);

        let hib = runtime
            .handle_phrase_hit(PhraseHit::Hibernate)
            .expect("deep sleep")
            .expect("outcome");
        assert_eq!(hib.status.state, IpcVoiceState::Hibernate);
        assert!(!runtime.capture_running());
    }
}
