//! System tray: state-aware icon, left-click HUD toggle, and Mini-Bar / Controls / Quit menu.

use softwake_ipc::{Client, Command, VoiceBackend, VoiceState, resolve_socket_path};
use tauri::image::Image;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, Runtime};

use crate::HudMode;

const TRAY_ID: &str = "softwake";

pub(crate) struct TrayIcons {
    sleep: Image<'static>,
    awake: Image<'static>,
    hibernate: Image<'static>,
}

impl TrayIcons {
    pub(crate) fn load() -> tauri::Result<Self> {
        Ok(Self {
            sleep: Image::from_bytes(include_bytes!("../icons/tray-sleep.png"))?,
            awake: Image::from_bytes(include_bytes!("../icons/tray-awake.png"))?,
            hibernate: Image::from_bytes(include_bytes!("../icons/tray-hibernate.png"))?,
        })
    }

    pub(crate) fn for_state(&self, state: VoiceState) -> Image<'_> {
        match state {
            VoiceState::Sleep => self.sleep.clone(),
            VoiceState::Awake => self.awake.clone(),
            VoiceState::Hibernate => self.hibernate.clone(),
        }
    }
}

/// Build the tray icon and menu, returning the live status [`MenuItem`] updated
/// by [`crate::events::start_event_bridge`].
///
/// # Errors
///
/// Returns a Tauri error when the menu or tray icon cannot be created.
pub fn install<R: Runtime>(app: &AppHandle<R>) -> tauri::Result<MenuItem<R>> {
    let icons = TrayIcons::load()?;
    let status_item = MenuItem::with_id(app, "status", "Status: connecting…", false, None::<&str>)?;
    let show_mini_item = MenuItem::with_id(app, "show-mini", "Show Mini-Bar", true, None::<&str>)?;
    let show_full_item = MenuItem::with_id(app, "show-full", "Show Full HUD", true, None::<&str>)?;
    let hide_hud_item = MenuItem::with_id(app, "hide-hud", "Hide Bar", true, None::<&str>)?;
    let sep = PredefinedMenuItem::separator(app)?;
    let wake_item = MenuItem::with_id(app, "wake", "Wake", true, None::<&str>)?;
    let sleep_item = MenuItem::with_id(app, "sleep", "Sleep", true, None::<&str>)?;
    let settings_item = MenuItem::with_id(app, "settings", "Controls…", true, None::<&str>)?;
    let quit_item = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
    let menu = Menu::with_items(
        app,
        &[
            &status_item,
            &show_mini_item,
            &show_full_item,
            &hide_hud_item,
            &sep,
            &wake_item,
            &sleep_item,
            &settings_item,
            &quit_item,
        ],
    )?;

    TrayIconBuilder::with_id(TRAY_ID)
        .icon(icons.sleep.clone())
        .menu(&menu)
        .show_menu_on_left_click(false)
        .tooltip("Softwake")
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                crate::toggle_hud_from_tray(tray.app_handle());
            }
        })
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show-mini" => {
                let _ = crate::show_hud_window(app, Some(HudMode::Mini));
            }
            "show-full" => {
                let _ = crate::show_hud_window(app, Some(HudMode::Full));
            }
            "hide-hud" => {
                let _ = crate::hide_hud_window(app);
            }
            "wake" => send_daemon_command_async(Command::WakeFromUi),
            "sleep" => send_daemon_command_async(Command::Sleep),
            "settings" => show_settings(app),
            "quit" => app.exit(0),
            _ => {}
        })
        .build(app)?;

    Ok(status_item)
}

fn send_daemon_command_async(command: Command) {
    let _ = std::thread::Builder::new()
        .name("softwake-tray-ipc".into())
        .spawn(move || {
            let Ok(path) = resolve_socket_path(None) else {
                return;
            };
            if let Ok(mut client) = Client::connect(&path) {
                let _ = client.call(command);
            }
        });
}

pub(crate) fn update_tray_state<R: Runtime>(
    app: &AppHandle<R>,
    status_item: &MenuItem<R>,
    icons: Option<&TrayIcons>,
    last_state: &mut Option<VoiceState>,
    state: VoiceState,
    backend: VoiceBackend,
    mic_muted: bool,
) {
    let mute = if mic_muted { " · muted" } else { "" };
    let label = match state {
        VoiceState::Awake => format!("Status: awake · {backend}{mute}"),
        VoiceState::Sleep => format!("Status: sleep (listening) · {backend}{mute}"),
        VoiceState::Hibernate => format!("Status: hibernate (mic off) · {backend}{mute}"),
    };
    let _ = status_item.set_text(&label);

    if *last_state != Some(state) {
        *last_state = Some(state);
        if let (Some(icons), Some(tray)) = (icons, app.tray_by_id(TRAY_ID)) {
            let _ = tray.set_icon(Some(icons.for_state(state)));
        }
    }
}

pub(crate) fn show_settings<R: Runtime>(app: &AppHandle<R>) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
    crate::assert_hud_on_top_if_visible(app);
}
