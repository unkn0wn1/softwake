//! Local IPC server loop for `softwaked serve`.
//!
//! Accepts newline-delimited JSON connections over Unix domain sockets (Linux)
//! or localhost TCP port files (Windows) via [`softwake_ipc`].

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Instant;

use softwake_ipc::{
    ClientMessage, Listener, ResponseBody, ServerConnection, ServerMessage, SocketError,
    resolve_socket_path,
};
use softwake_soul::SoulDir;
use softwake_state::CooldownConfig;

use crate::runtime::DaemonRuntime;

/// Errors starting or running `softwaked serve`.
#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    /// Socket path resolution or bind failed.
    #[error(transparent)]
    Socket(#[from] SocketError),
}

struct SharedState {
    runtime: DaemonRuntime,
    last_tick: Instant,
}

impl SharedState {
    fn new(soul_dir: SoulDir) -> Self {
        Self {
            runtime: DaemonRuntime::new(soul_dir, CooldownConfig::default()),
            last_tick: Instant::now(),
        }
    }

    fn advance_clock(&mut self) {
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(self.last_tick);
        self.last_tick = now;
        self.runtime.advance(elapsed);
    }
}

/// Bind the IPC socket and serve clients until stopped.
///
/// # Errors
///
/// Returns [`ServeError`] if the socket path cannot be resolved or bound.
pub fn run(socket: Option<&Path>, soul_dir: SoulDir) -> Result<(), ServeError> {
    let path = resolve_socket_path(socket)?;
    let listener = Listener::bind(&path)?;
    let shared = Arc::new(Mutex::new(SharedState::new(soul_dir)));
    let stop = Arc::new(AtomicBool::new(false));
    serve_listener(&listener, &shared, &stop)
}

fn serve_listener(
    listener: &Listener,
    shared: &Arc<Mutex<SharedState>>,
    stop: &Arc<AtomicBool>,
) -> Result<(), ServeError> {
    while !stop.load(Ordering::Relaxed) {
        let stream = match listener.accept() {
            Ok(stream) => stream,
            Err(error) => {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                return Err(ServeError::Socket(error));
            }
        };
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let shared_ref = Arc::clone(shared);
        let _ = thread::Builder::new()
            .name("softwaked-ipc-client".to_owned())
            .spawn(move || handle_client(stream, &shared_ref));
    }
    Ok(())
}

fn handle_client(stream: softwake_ipc::IpcStream, shared: &Mutex<SharedState>) {
    let Ok(mut conn) = ServerConnection::handshake(stream) else {
        return;
    };

    while let Ok(message) = conn.read() {
        let response = match message {
            ClientMessage::Hello { .. } => continue,
            ClientMessage::Request { id, command } => {
                let mut guard = shared
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.advance_clock();
                let body = match guard.runtime.handle_command(command) {
                    Ok(outcome) => ResponseBody::ok(outcome.status),
                    Err(error) => ResponseBody::Err { error },
                };
                ServerMessage::Response { id, body }
            }
            ClientMessage::SetMicMute { id, muted } => {
                let mut guard = shared
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.advance_clock();
                let outcome = guard.runtime.set_mic_mute(muted);
                ServerMessage::Response {
                    id,
                    body: ResponseBody::ok(outcome.status),
                }
            }
        };

        if conn.write(&response).is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;

    use softwake_ipc::{Client, Command, Listener, VoiceState, connect_stream};
    use softwake_soul::SoulDir;

    use super::{SharedState, serve_listener};

    struct TempEnv {
        dir: PathBuf,
        socket: PathBuf,
        soul: PathBuf,
    }

    impl TempEnv {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(1);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("softwake-serve-{}-{n}", std::process::id()));
            let soul = dir.join("soul");
            fs::create_dir_all(&soul).expect("soul dir");
            fs::write(soul.join("soul.md"), "Softwake.\n").expect("soul");
            fs::write(soul.join("user.md"), "User.\n").expect("user");
            fs::write(soul.join("rules.md"), "Be brief.\n").expect("rules");
            fs::write(soul.join("glossary.md"), "# empty\n").expect("glossary");
            let socket = dir.join("softwaked.sock");
            Self { dir, socket, soul }
        }
    }

    impl Drop for TempEnv {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn ipc_round_trip_boots_sleep_and_transitions() {
        let env = TempEnv::new();
        let listener = Listener::bind(&env.socket).expect("bind");
        let shared = Arc::new(Mutex::new(SharedState::new(SoulDir::new(env.soul.clone()))));
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let shared_bg = Arc::clone(&shared);

        let server = thread::spawn(move || {
            let _ = serve_listener(&listener, &shared_bg, &stop_bg);
        });

        let mut client = Client::connect(&env.socket).expect("connect");
        let st = client.call(Command::GetStatus).expect("status");
        assert_eq!(st.state, VoiceState::Sleep);
        assert!(st.capture_running);

        let awake = client.call(Command::WakeFromUi).expect("wake");
        assert_eq!(awake.state, VoiceState::Awake);

        let muted = client.set_mic_mute(true).expect("mute");
        assert!(muted.mic_muted);

        let slept = client.call(Command::Sleep).expect("sleep");
        assert_eq!(slept.state, VoiceState::Sleep);

        let hib = client.call(Command::Hibernate).expect("hibernate");
        assert_eq!(hib.state, VoiceState::Hibernate);
        assert!(!hib.capture_running);

        let resumed = client.call(Command::UiResume).expect("resume");
        assert_eq!(resumed.state, VoiceState::Sleep);
        assert!(resumed.capture_running);

        let sub = client.subscribe_events().expect("subscribe");
        assert_eq!(sub.state, VoiceState::Sleep);

        drop(client);
        stop.store(true, Ordering::Relaxed);
        let _ = connect_stream(&env.socket);
        server.join().expect("server join");
    }
}
