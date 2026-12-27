//! Daemon and UI protocol.
//!
//! A client sends [`ClientMessage`] values and the daemon replies with
//! [`ServerMessage`] values. Subscribed clients receive push [`DaemonEvent`]
//! lines over the same newline-delimited JSON stream.
//!
//! On Linux/macOS the transport is a Unix domain socket ([ADR 0003] and
//! [ADR 0019](../../docs/ADR-0019-multiplatform-releases.md)). On Windows the
//! same framing rides TCP localhost with a port file at the resolved path.

mod framing;
mod socket;
mod types;

pub use framing::{MAX_MESSAGE_BYTES, TransportError, read_message, write_message};
pub use socket::{
    CallError, Client, DEFAULT_CLIENT_TIMEOUT, HandshakeError, IpcStream, Listener, PendingHello,
    ServerConnection, ServerReader, ServerWriter, SocketError, connect_stream, resolve_socket_path,
    resolve_socket_path_from,
};
pub use types::{
    BargeInSettings, CascadedSettings, ClientMessage, Command, DaemonEvent, Event, IpcError,
    McpServerSummary, ModelCheckStatus, PROTOCOL_VERSION, ProviderKeyStatusDto, ResponseBody,
    ServerMessage, SetupStatus, ShellModeWire, SoulReport, Status, ToolConfirmRequest,
    ToolPolicyOverrideWire, ToolTierWire, ToolsSettings, TurnPhase, VoiceBackend, VoiceState,
    WakePhrasesSettings,
};
