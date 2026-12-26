//! Background push-event bridge connecting `softwaked`'s NDJSON event stream
//! (`SubscribeEvents`) directly to Tauri webview events (`softwake://event`)
//! and the system tray icon — zero status polling loops.

use std::time::Duration;

use softwake_ipc::{Client, DaemonEvent, ServerMessage, VoiceState, resolve_socket_path};
use tauri::menu::MenuItem;
use tauri::{AppHandle, Emitter, Runtime};

use crate::tray::{TrayIcons, update_tray_state};

const RECONNECT_BACKOFF: Duration = Duration::from_millis(1500);

/// Spawn the single background reader thread subscribing to `softwaked` push events.
pub fn start_event_bridge<R: Runtime>(app: AppHandle<R>, status_item: MenuItem<R>) {
    let _ = std::thread::Builder::new()
        .name("softwake-ui-events".into())
        .spawn(move || run_bridge(&app, &status_item));
}

fn run_bridge<R: Runtime>(app: &AppHandle<R>, status_item: &MenuItem<R>) {
    let icons = TrayIcons::load().ok();
    let mut last_state: Option<VoiceState> = None;

    loop {
        if let Err(err) = connect_and_stream(app, status_item, icons.as_ref(), &mut last_state) {
            eprintln!("softwake-ui: event stream disconnected ({err}); reconnecting");
        }

        last_state = None;
        let _ = status_item.set_text("Status: daemon unreachable");
        let _ = app.emit("softwake://disconnected", ());
        std::thread::sleep(RECONNECT_BACKOFF);
    }
}

fn connect_and_stream<R: Runtime>(
    app: &AppHandle<R>,
    status_item: &MenuItem<R>,
    icons: Option<&TrayIcons>,
    last_state: &mut Option<VoiceState>,
) -> Result<(), String> {
    let path = resolve_socket_path(None).map_err(|err| err.to_string())?;
    let mut client = Client::connect(&path).map_err(|err| err.to_string())?;

    // Fetch initial setup readiness and subscribe to push events before entering blocking reads.
    if let Ok(setup) = client.get_setup_status() {
        let _ = app.emit("softwake://setup", &setup);
    }
    let initial = client.subscribe_events().map_err(|err| err.to_string())?;
    update_tray_state(
        app,
        status_item,
        icons,
        last_state,
        initial.state,
        initial.backend,
        initial.mic_muted,
    );
    if initial.pending_confirm.is_some() {
        crate::surface_hud_for_confirm(app);
    }
    let _ = app.emit("softwake://status", &initial);

    // Block indefinitely waiting for daemon push frames (zero polling!).
    client
        .set_read_timeout(None)
        .map_err(|err| err.to_string())?;

    loop {
        match client.read() {
            Ok(ServerMessage::Event { body }) => {
                match &body {
                    DaemonEvent::StateChanged {
                        state,
                        backend,
                        mic_muted,
                        ..
                    } => {
                        update_tray_state(
                            app,
                            status_item,
                            icons,
                            last_state,
                            *state,
                            *backend,
                            *mic_muted,
                        );
                    }
                    DaemonEvent::ToolConfirmRequested { .. } => {
                        crate::surface_hud_for_confirm(app);
                    }
                    _ => {}
                }
                let _ = app.emit("softwake://event", &body);
            }
            Ok(_) => {}
            Err(err) => return Err(err.to_string()),
        }
    }
}
