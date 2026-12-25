//! JSON messages shared by the daemon and its clients (Phase-1 voice core).
//!
//! Voice states use the same spellings as `softwake-state`: `sleep`, `awake`,
//! and `hibernate`. Commands cover the core Phase-1 lifecycle (`get_status`,
//! `wake_from_ui`, `sleep`, `hibernate`, `ui_resume`, `reload_soul`,
//! `subscribe_events`, plus `set_mic_mute`).

use serde::de::Error as DeserializeError;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Protocol generation negotiated when a client connects.
///
/// The client and the daemon must send this exact value. There is no
/// compatibility range inside one generation.
pub const PROTOCOL_VERSION: u32 = 1;

/// Fixed voice-state vocabulary on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceState {
    /// Listening locally for a wake phrase. Conversation engine is idle.
    Sleep,
    /// Local voice conversation session is active.
    Awake,
    /// Capture and wake detection are off. Only `ui_resume` can leave.
    Hibernate,
}

impl VoiceState {
    /// Stable protocol spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sleep => "sleep",
            Self::Awake => "awake",
            Self::Hibernate => "hibernate",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "sleep" => Some(Self::Sleep),
            "awake" => Some(Self::Awake),
            "hibernate" => Some(Self::Hibernate),
            _ => None,
        }
    }
}

impl std::fmt::Display for VoiceState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl Serialize for VoiceState {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for VoiceState {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = <&str>::deserialize(deserializer)?;
        Self::parse(value).ok_or_else(|| {
            DeserializeError::unknown_variant(value, &["sleep", "awake", "hibernate"])
        })
    }
}

/// Phase-1 command request from a client to the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// Ask for the current voice state and status snapshot.
    GetStatus,
    /// Enter awake from sleep via the UI (requires a valid soul pack).
    WakeFromUi,
    /// Ask the daemon to return to sleep from awake.
    Sleep,
    /// Enter hibernate from sleep or awake, stopping capture.
    Hibernate,
    /// Leave hibernate and land in sleep (never directly in awake).
    UiResume,
    /// Re-read the four-file soul pack from disk.
    ReloadSoul,
    /// Placeholder command for push event stream subscription (wired in PR 5).
    SubscribeEvents,
}

impl Command {
    /// Stable protocol spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::GetStatus => "get_status",
            Self::WakeFromUi => "wake_from_ui",
            Self::Sleep => "sleep",
            Self::Hibernate => "hibernate",
            Self::UiResume => "ui_resume",
            Self::ReloadSoul => "reload_soul",
            Self::SubscribeEvents => "subscribe_events",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "get_status" => Some(Self::GetStatus),
            "wake_from_ui" => Some(Self::WakeFromUi),
            "sleep" => Some(Self::Sleep),
            "hibernate" => Some(Self::Hibernate),
            "ui_resume" => Some(Self::UiResume),
            "reload_soul" => Some(Self::ReloadSoul),
            "subscribe_events" => Some(Self::SubscribeEvents),
            _ => None,
        }
    }

    const VARIANTS: &'static [&'static str] = &[
        "get_status",
        "wake_from_ui",
        "sleep",
        "hibernate",
        "ui_resume",
        "reload_soul",
        "subscribe_events",
    ];
}

impl std::fmt::Display for Command {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl Serialize for Command {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Command {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = <&str>::deserialize(deserializer)?;
        Self::parse(value).ok_or_else(|| DeserializeError::unknown_variant(value, Self::VARIANTS))
    }
}

/// Failure a client can show.
///
/// Command failures travel in a [`ResponseBody::Err`]. [`Event::Error`] is
/// for a failure that is not the reply to one request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IpcError {
    /// The command is not legal from the current voice state.
    #[error("cannot apply {command} from {from}: {reason}")]
    IllegalTransition {
        /// State the daemon was in.
        from: VoiceState,
        /// Command that was rejected.
        command: Command,
        /// Why that pair is rejected.
        reason: String,
    },

    /// A phrase command arrived inside its cooldown.
    #[error("cannot apply {command} during cooldown ({remaining_ms} ms remaining)")]
    Cooldown {
        /// Command that was rejected.
        command: Command,
        /// Time left before the command can apply, in milliseconds.
        remaining_ms: u64,
        /// Extra text when the daemon has it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },

    /// Entering awake was refused because the four-file soul pack is invalid.
    #[error("soul pack is invalid: {reason}")]
    SoulInvalid {
        /// Validation failure summary.
        reason: String,
    },

    /// A socket or file operation failed.
    #[error("io: {message}")]
    Io {
        /// What failed.
        message: String,
    },

    /// The peer did not follow this protocol generation.
    #[error("protocol: {message}")]
    Protocol {
        /// What the receiver objected to.
        message: String,
    },
}

impl IpcError {
    /// Protocol failure with a display message.
    #[must_use]
    pub fn protocol(message: impl Into<String>) -> Self {
        Self::Protocol {
            message: message.into(),
        }
    }

    /// I/O failure with a display message.
    #[must_use]
    pub fn io(message: impl Into<String>) -> Self {
        Self::Io {
            message: message.into(),
        }
    }
}

/// Last soul-pack read status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoulReport {
    /// The last read passed validation.
    pub ok: bool,
    /// Why `ok` is false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Daemon status snapshot returned by a successful command.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Status {
    /// Current voice state.
    pub state: VoiceState,
    /// Whether capture is running after the command.
    pub capture_running: bool,
    /// Peak-normalized RMS of the latest capture window, when PCM was scored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_level: Option<f32>,
    /// Operator muted the microphone (wake/conversation audio gated).
    #[serde(default, skip_serializing_if = "is_false")]
    pub mic_muted: bool,
    /// A `reload_soul` has not yet been applied on an awake entry.
    pub soul_reload_pending: bool,
    /// Last soul-pack validation summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soul: Option<SoulReport>,
    /// Live turn phase for HUD status (`listening`, `thinking`, `speaking`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    /// Short transition or status note.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Daemon build stamp (`0.1.0 · abc1234 · built_at`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
}

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires fn(&T) -> bool"
)]
fn is_false(value: &bool) -> bool {
    !*value
}

/// Successful status or a structured error.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ResponseBody {
    /// The command was applied, or status was read.
    Ok {
        /// Fields of [`Status`], inline so a client sees one object.
        #[serde(flatten)]
        snapshot: Status,
    },
    /// The command was rejected. The daemon's state is unchanged.
    Err {
        /// Why the command did not apply.
        error: IpcError,
    },
}

impl ResponseBody {
    /// Wrap a status snapshot.
    #[must_use]
    pub fn ok(snapshot: Status) -> Self {
        Self::Ok { snapshot }
    }

    /// Status when the command succeeded.
    #[must_use]
    pub fn status(&self) -> Option<&Status> {
        match self {
            Self::Ok { snapshot } => Some(snapshot),
            Self::Err { .. } => None,
        }
    }
}

/// Notification pushed from the daemon to subscribed clients.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// The voice state changed.
    StateChanged {
        /// State after the transition.
        state: VoiceState,
        /// State before the transition.
        previous: VoiceState,
        /// Capture flag after the transition's effects.
        capture_running: bool,
        /// Short note such as `sleep -> awake`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    /// Incremental STT transcript while awake.
    PartialTranscript {
        /// Transcript text received so far.
        text: String,
    },
    /// Final STT transcript for one utterance while awake.
    FinalTranscript {
        /// Completed transcript text.
        text: String,
    },
    /// Spoken assistant reply text while awake.
    AssistantReply {
        /// Reply text generated by the conversation engine.
        text: String,
    },
    /// A failure that is not the reply to a specific request.
    Error {
        /// What failed.
        error: IpcError,
    },
}

/// First and later messages from a client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    /// Must be the first message on a connection.
    Hello {
        /// [`PROTOCOL_VERSION`] the client speaks.
        protocol_version: u32,
    },
    /// One command. `id` is copied onto the response.
    Request {
        /// Client-chosen id. The daemon echoes it and does not interpret it.
        id: u64,
        /// Command to apply.
        command: Command,
    },
    /// Mute or unmute microphone listening.
    SetMicMute {
        /// Client-chosen id. The daemon echoes it and does not interpret it.
        id: u64,
        /// `true` mutes mic listening.
        muted: bool,
    },
}

/// Daemon messages after a client connects.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(
    clippy::large_enum_variant,
    reason = "Response carries Status inline on the wire"
)]
pub enum ServerMessage {
    /// The versions matched. Further messages may be requests.
    HelloOk {
        /// [`PROTOCOL_VERSION`] the daemon speaks.
        protocol_version: u32,
    },
    /// The versions differed, or the first message was not a hello.
    ///
    /// The daemon closes the connection after this message.
    HelloRejected {
        /// Version the client sent, when the first message was a hello.
        protocol_version: u32,
        /// Version the daemon speaks.
        expected: u32,
        /// Why the connection will close.
        message: String,
    },
    /// Reply to one client request.
    Response {
        /// Id copied from the request.
        id: u64,
        /// Status or error.
        body: ResponseBody,
    },
    /// Broadcast while the client is subscribed.
    Event {
        /// What happened.
        body: Event,
    },
}

#[cfg(test)]
mod tests {
    use super::{
        ClientMessage, Command, Event, IpcError, PROTOCOL_VERSION, ResponseBody, ServerMessage,
        SoulReport, Status, VoiceState,
    };

    fn assert_round_trip<T>(value: &T)
    where
        T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let json = serde_json::to_string(value).expect("encode");
        assert!(
            !json.contains('\n'),
            "one message must stay on one line: {json}"
        );
        let decoded: T = serde_json::from_str(&json).expect("decode");
        assert_eq!(&decoded, value);
    }

    fn status() -> Status {
        Status {
            state: VoiceState::Sleep,
            capture_running: true,
            capture_level: None,
            mic_muted: false,
            soul_reload_pending: false,
            soul: Some(SoulReport {
                ok: true,
                reason: None,
            }),
            phase: None,
            detail: Some("booted in sleep".to_owned()),
            build: None,
        }
    }

    #[test]
    fn commands_round_trip_as_snake_case_strings() {
        for command in [
            Command::GetStatus,
            Command::WakeFromUi,
            Command::Sleep,
            Command::Hibernate,
            Command::UiResume,
            Command::ReloadSoul,
            Command::SubscribeEvents,
        ] {
            let message = ClientMessage::Request { id: 7, command };
            assert_round_trip(&message);
            let json = serde_json::to_string(&message).expect("encode");
            assert!(json.contains(&format!("\"command\":\"{}\"", command.as_str())));
        }
        assert_round_trip(&ClientMessage::SetMicMute { id: 8, muted: true });
    }

    #[test]
    fn responses_and_state_changes_round_trip() {
        let ok = ServerMessage::Response {
            id: 3,
            body: ResponseBody::ok(status()),
        };
        assert_round_trip(&ok);
        assert_eq!(ok_status(&ok).expect("status").state, VoiceState::Sleep);

        let rejected = ServerMessage::Response {
            id: 4,
            body: ResponseBody::Err {
                error: IpcError::IllegalTransition {
                    from: VoiceState::Sleep,
                    command: Command::Sleep,
                    reason: "already asleep".to_owned(),
                },
            },
        };
        assert_round_trip(&rejected);
        assert!(rejected_error(&rejected).is_some());

        let changed = ServerMessage::Event {
            body: Event::StateChanged {
                state: VoiceState::Hibernate,
                previous: VoiceState::Awake,
                capture_running: false,
                detail: Some("awake -> hibernate".to_owned()),
            },
        };
        assert_round_trip(&changed);

        let cooldown = IpcError::Cooldown {
            command: Command::WakeFromUi,
            remaining_ms: 800,
            detail: Some("phrase gate".to_owned()),
        };
        assert_round_trip(&cooldown);
        assert_eq!(
            cooldown.to_string(),
            "cannot apply wake_from_ui during cooldown (800 ms remaining)"
        );

        let soul_err = IpcError::SoulInvalid {
            reason: "missing soul.md".to_owned(),
        };
        assert_round_trip(&soul_err);
        assert_eq!(
            soul_err.to_string(),
            "soul pack is invalid: missing soul.md"
        );
    }

    #[test]
    fn hello_and_events_round_trip() {
        assert_round_trip(&ClientMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
        });
        assert_round_trip(&ServerMessage::HelloOk {
            protocol_version: PROTOCOL_VERSION,
        });
        assert_round_trip(&ServerMessage::HelloRejected {
            protocol_version: 0,
            expected: PROTOCOL_VERSION,
            message: "protocol version 0 is not supported".to_owned(),
        });
        assert_round_trip(&Event::PartialTranscript {
            text: "hello\nsoftwake".to_owned(),
        });
        assert_round_trip(&Event::FinalTranscript {
            text: "hello world".to_owned(),
        });
        assert_round_trip(&Event::AssistantReply {
            text: "good morning".to_owned(),
        });
        assert_round_trip(&Event::Error {
            error: IpcError::io("read failed"),
        });
        assert_round_trip(&IpcError::protocol("expected hello"));
    }

    #[test]
    fn unknown_spellings_are_rejected() {
        let error = serde_json::from_str::<Command>("\"GetStatus\"").expect_err("capital");
        assert!(error.to_string().contains("unknown variant"));
        assert!(serde_json::from_str::<VoiceState>("\"Sleep\"").is_err());
        assert!(serde_json::from_str::<Command>("\"set_config\"").is_err());
    }

    #[test]
    fn omitted_optional_fields_decode_as_absent() {
        let status: Status = serde_json::from_str(
            r#"{"state":"awake","capture_running":true,"soul_reload_pending":true}"#,
        )
        .expect("status");
        assert_eq!(status.state, VoiceState::Awake);
        assert!(status.detail.is_none());
        assert!(status.soul.is_none());
        assert!(status.soul_reload_pending);
        assert!(status.capture_level.is_none());
        assert!(!status.mic_muted);
        assert!(status.phase.is_none());
        assert!(status.build.is_none());
    }

    #[test]
    fn capture_level_and_soul_report_round_trip() {
        let with_level = Status {
            state: VoiceState::Sleep,
            capture_running: true,
            capture_level: Some(0.42),
            mic_muted: false,
            soul_reload_pending: false,
            soul: Some(SoulReport {
                ok: true,
                reason: None,
            }),
            phase: Some("listening".to_owned()),
            detail: None,
            build: Some("0.1.0".to_owned()),
        };
        assert_round_trip(&with_level);
        let json = serde_json::to_string(&with_level).expect("encode");
        assert!(json.contains("capture_level"));
        assert!(json.contains("\"soul\":{\"ok\":true}"));
        assert!(!json.contains("mic_muted"));
    }

    fn ok_status(message: &ServerMessage) -> Option<&Status> {
        match message {
            ServerMessage::Response { body, .. } => body.status(),
            _ => None,
        }
    }

    fn rejected_error(message: &ServerMessage) -> Option<&IpcError> {
        match message {
            ServerMessage::Response {
                body: ResponseBody::Err { error },
                ..
            } => Some(error),
            _ => None,
        }
    }
}
