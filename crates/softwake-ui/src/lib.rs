//! Softwake Phase-1 desktop shell: system tray, push-event HUD, and voice controls.
//!
//! All state transitions go through [`softwake_ipc`] to `softwaked`, and UI
//! updates arrive via [`events::start_event_bridge`] push notifications
//! (`softwake://event`) with zero status polling timers.

mod commands;
mod ensure_daemon;
mod events;
mod hud_pos;
mod tray;

use tauri::{
    AppHandle, LogicalPosition, LogicalSize, Manager, WebviewUrl, WebviewWindowBuilder, WindowEvent,
};

const HUD_MARGIN: f64 = 16.0;
const HUD_WIDTH: f64 = 360.0;
const HUD_HEIGHT: f64 = 460.0;

/// Open the Softwake tray, HUD capsule, and Settings window.
///
/// # Panics
///
/// Panics when the Tauri window runtime cannot start.
pub fn run() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![
            commands::status,
            commands::setup_status,
            commands::wake,
            commands::sleep,
            commands::hibernate,
            commands::resume,
            commands::set_mic_mute,
            commands::send_text_turn,
            commands::reload_soul,
            commands::show_settings,
            commands::app_build_info,
        ])
        .setup(|app| {
            ensure_daemon::ensure_daemon_running();
            let status_item = tray::install(app.handle())?;
            open_hud(app.handle())?;
            events::start_event_bridge(app.handle().clone(), status_item);
            Ok(())
        })
        .on_window_event(|window, event| match window.label() {
            "main" => match event {
                WindowEvent::CloseRequested { api, .. } => {
                    api.prevent_close();
                    let _ = window.hide();
                }
                WindowEvent::Focused(true) | WindowEvent::Moved(_) => {
                    reassert_hud_placement(window.app_handle());
                }
                _ => {}
            },
            "hud" => {
                if matches!(event, WindowEvent::Focused(true) | WindowEvent::Moved(_)) {
                    assert_hud_on_top(window.app_handle());
                }
            }
            _ => {}
        })
        .run(tauri::generate_context!())
        .expect("softwake-ui failed to start");
}

fn bottom_right_on(monitor: &tauri::Monitor, width: f64, height: f64) -> (f64, f64) {
    let scale = monitor.scale_factor();
    let area = monitor.work_area();
    let origin_x = f64::from(area.position.x) / scale;
    let origin_y = f64::from(area.position.y) / scale;
    let work_w = f64::from(area.size.width) / scale;
    let work_h = f64::from(area.size.height) / scale;
    (
        origin_x + work_w - width - HUD_MARGIN,
        origin_y + work_h - height - HUD_MARGIN,
    )
}

fn default_hud_position<R: tauri::Runtime>(
    app: &AppHandle<R>,
    width: f64,
    height: f64,
) -> (f64, f64) {
    if let Ok(Some(monitor)) = app.primary_monitor() {
        return bottom_right_on(&monitor, width, height);
    }
    if let Ok(monitors) = app.available_monitors() {
        if let Some(monitor) = monitors.first() {
            return bottom_right_on(monitor, width, height);
        }
    }
    (HUD_MARGIN * 4.0, HUD_MARGIN * 4.0)
}

pub(crate) fn assert_hud_on_top<R: tauri::Runtime>(app: &AppHandle<R>) {
    if let Some(window) = app.get_webview_window("hud") {
        let _ = window.set_always_on_top(true);
        let _ = window.unminimize();
        let _ = window.show();
    }
}

fn open_hud<R: tauri::Runtime>(app: &AppHandle<R>) -> tauri::Result<()> {
    let (x, y) = match hud_pos::load() {
        Some(pos) => (pos.x, pos.y),
        None => default_hud_position(app, HUD_WIDTH, HUD_HEIGHT),
    };
    let window = WebviewWindowBuilder::new(app, "hud", WebviewUrl::App("hud.html".into()))
        .title("Softwake")
        .inner_size(HUD_WIDTH, HUD_HEIGHT)
        .resizable(true)
        .decorations(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .transparent(true)
        .visible(true)
        .focused(false)
        .position(x, y)
        .build()?;
    let _ = window.set_size(LogicalSize::new(HUD_WIDTH, HUD_HEIGHT));
    let _ = window.set_position(LogicalPosition::new(x, y));
    let _ = window.set_always_on_top(true);
    let _ = window.show();
    Ok(())
}

pub(crate) fn reassert_hud_placement<R: tauri::Runtime>(app: &AppHandle<R>) {
    let Some(window) = app.get_webview_window("hud") else {
        return;
    };
    let (x, y) = match hud_pos::load() {
        Some(pos) => (pos.x, pos.y),
        None => default_hud_position(app, HUD_WIDTH, HUD_HEIGHT),
    };
    let _ = window.set_position(LogicalPosition::new(x, y));
    assert_hud_on_top(app);
}

#[cfg(test)]
mod tests {
    const COMMANDS: &[&str] = &[
        "status",
        "setup_status",
        "wake",
        "sleep",
        "hibernate",
        "resume",
        "set_mic_mute",
        "send_text_turn",
        "reload_soul",
        "show_settings",
        "app_build_info",
    ];

    const PERMISSIONS: &[&str] = &[
        "allow-status",
        "allow-setup-status",
        "allow-wake",
        "allow-sleep",
        "allow-hibernate",
        "allow-resume",
        "allow-set-mic-mute",
        "allow-send-text-turn",
        "allow-reload-soul",
        "allow-show-settings",
        "allow-app-build-info",
    ];

    #[test]
    fn capability_allows_phase1_commands() {
        let permissions = include_str!("../permissions/commands.toml");
        let capability = include_str!("../capabilities/default.json");
        for command in COMMANDS {
            let needle = format!("\"{command}\"");
            assert!(
                permissions.contains(needle.as_str()),
                "permissions missing {command}"
            );
        }
        for permission in PERMISSIONS {
            let needle = format!("\"{permission}\"");
            assert!(
                capability.contains(needle.as_str()),
                "capability missing {permission}"
            );
        }
        assert!(
            capability.contains("\"hud\""),
            "capability missing hud window"
        );
    }
}
