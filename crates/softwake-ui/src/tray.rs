//! System tray: state-aware icon and Controls / Quit menu driven by push events.

use softwake_ipc::VoiceState;
use tauri::image::Image;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Manager, Runtime};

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
    let settings_item = MenuItem::with_id(app, "settings", "Controls", true, None::<&str>)?;
    let quit_item = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
    let sep = PredefinedMenuItem::separator(app)?;
    let menu = Menu::with_items(app, &[&status_item, &sep, &settings_item, &quit_item])?;

    TrayIconBuilder::with_id(TRAY_ID)
        .icon(icons.sleep.clone())
        .menu(&menu)
        .tooltip("Softwake")
        .on_menu_event(|app, event| match event.id.as_ref() {
            "settings" => show_settings(app),
            "quit" => app.exit(0),
            _ => {}
        })
        .build(app)?;

    Ok(status_item)
}

pub(crate) fn update_tray_state<R: Runtime>(
    app: &AppHandle<R>,
    status_item: &MenuItem<R>,
    icons: Option<&TrayIcons>,
    last_state: &mut Option<VoiceState>,
    state: VoiceState,
    mic_muted: bool,
) {
    let mute = if mic_muted { " · muted" } else { "" };
    let label = match state {
        VoiceState::Awake => format!("Status: awake{mute}"),
        VoiceState::Sleep => format!("Status: sleep (listening){mute}"),
        VoiceState::Hibernate => format!("Status: hibernate (mic off){mute}"),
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
        let _ = window.show();
        let _ = window.set_focus();
    }
    crate::reassert_hud_placement(app);
}
