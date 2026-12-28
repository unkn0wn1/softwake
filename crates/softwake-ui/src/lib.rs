//! Softwake desktop shell: system tray, glass Mini-Bar / Full HUD, and voice controls.
//!
//! All state transitions go through [`softwake_ipc`] to `softwaked`, and UI
//! updates arrive via [`events::start_event_bridge`] push notifications
//! (`softwake://event`) with zero status polling timers.

mod commands;
mod ensure_daemon;
mod events;
mod hud_pos;
mod tray;

use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use tauri::{
    AppHandle, Emitter, LogicalPosition, LogicalSize, Manager, PhysicalPosition, PhysicalSize,
    WebviewUrl, WebviewWindowBuilder, WindowEvent,
};

pub(crate) use hud_pos::HudMode;
use hud_pos::HudPosition;

const HUD_MARGIN: f64 = 16.0;
const MINI_WIDTH: f64 = 440.0;
const MINI_HEIGHT: f64 = 64.0;
const MINI_CONFIRM_HEIGHT: f64 = 156.0;
const MINI_CONFIRM_TALL_HEIGHT: f64 = 228.0;
const HUD_WIDTH: f64 = 360.0;
const HUD_HEIGHT: f64 = 460.0;
const HUD_MIN_WIDTH: f64 = 340.0;
const HUD_MIN_HEIGHT: f64 = 360.0;
const MOVE_SAVE_DEBOUNCE: Duration = Duration::from_millis(200);
const PROGRAMMATIC_MOVE_GUARD: Duration = Duration::from_millis(300);
const MINIMIZED_COORD_THRESHOLD: i32 = -10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ConfirmExpansion {
    #[default]
    Collapsed,
    Standard,
    Tall,
}

impl ConfirmExpansion {
    const fn from_flags(expanded: bool, tall: bool) -> Self {
        if !expanded {
            Self::Collapsed
        } else if tall {
            Self::Tall
        } else {
            Self::Standard
        }
    }

    const fn mini_height_delta(self) -> f64 {
        match self {
            Self::Collapsed => 0.0,
            Self::Standard => MINI_CONFIRM_HEIGHT - MINI_HEIGHT,
            Self::Tall => MINI_CONFIRM_TALL_HEIGHT - MINI_HEIGHT,
        }
    }
}

struct HudRuntimeState {
    mode: HudMode,
    confirm_expansion: ConfirmExpansion,
    position: Option<(i32, i32)>,
    full_size: Option<(f64, f64)>,
    visible: bool,
    suppress_move_until: Option<Instant>,
    last_move_save: Option<Instant>,
}

fn sanitize_full_size(width: Option<f64>, height: Option<f64>) -> Option<(f64, f64)> {
    let (w, h) = width.zip(height)?;
    if !w.is_finite() || !h.is_finite() || w <= 0.0 || h <= 0.0 {
        return None;
    }
    Some((w.max(HUD_MIN_WIDTH), h.max(HUD_MIN_HEIGHT)))
}

fn hud_state() -> &'static Mutex<HudRuntimeState> {
    static STATE: OnceLock<Mutex<HudRuntimeState>> = OnceLock::new();
    STATE.get_or_init(|| {
        let loaded = hud_pos::load().unwrap_or_default();
        Mutex::new(HudRuntimeState {
            mode: loaded.mode,
            confirm_expansion: ConfirmExpansion::Collapsed,
            position: loaded.x.zip(loaded.y),
            full_size: sanitize_full_size(loaded.full_width, loaded.full_height),
            visible: true,
            suppress_move_until: None,
            last_move_save: None,
        })
    })
}

const fn effective_hud_dimensions(mode: HudMode, confirm: ConfirmExpansion) -> (f64, f64) {
    match (mode, confirm) {
        (HudMode::Mini, ConfirmExpansion::Collapsed) => (MINI_WIDTH, MINI_HEIGHT),
        (HudMode::Mini, ConfirmExpansion::Standard) => (MINI_WIDTH, MINI_CONFIRM_HEIGHT),
        (HudMode::Mini, ConfirmExpansion::Tall) => (MINI_WIDTH, MINI_CONFIRM_TALL_HEIGHT),
        (HudMode::Full, _) => (HUD_WIDTH, HUD_HEIGHT),
    }
}

fn resolved_hud_dimensions(
    mode: HudMode,
    confirm: ConfirmExpansion,
    full_size: Option<(f64, f64)>,
) -> (f64, f64) {
    match mode {
        HudMode::Mini => effective_hud_dimensions(HudMode::Mini, confirm),
        HudMode::Full => match full_size {
            Some((w, h)) if w.is_finite() && h.is_finite() => {
                (w.max(HUD_MIN_WIDTH), h.max(HUD_MIN_HEIGHT))
            }
            _ => (HUD_WIDTH, HUD_HEIGHT),
        },
    }
}

#[allow(
    clippy::cast_possible_truncation,
    reason = "logical screen coordinates fit well within i32"
)]
fn f64_to_i32(value: f64) -> i32 {
    value
        .round()
        .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
}

/// Open the Softwake tray, floating Glass Mini-Bar / Full HUD, and Controls window.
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
            commands::get_hud_mode,
            commands::set_hud_mode,
            commands::hide_hud,
            commands::show_hud,
            commands::set_backend,
            commands::xai_auth_status,
            commands::xai_oauth_start,
            commands::xai_oauth_poll,
            commands::xai_oauth_sign_out,
            commands::open_xai_verification_url,
            commands::set_barge_in,
            commands::set_phrases,
            commands::open_soul_folder,
            commands::respond_tool_confirm,
            commands::set_tools_settings,
            commands::set_hud_confirm_expanded,
            commands::set_cascaded_settings,
            commands::get_provider_key_statuses,
            commands::set_provider_key,
            commands::remove_provider_key,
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
                    assert_hud_on_top_if_visible(window.app_handle());
                }
                _ => {}
            },
            "hud" => match event {
                WindowEvent::CloseRequested { api, .. } => {
                    api.prevent_close();
                    let _ = hide_hud_window(window.app_handle());
                }
                WindowEvent::Focused(true) => {
                    assert_hud_on_top_if_visible(window.app_handle());
                }
                WindowEvent::Focused(false) => {
                    flush_persisted_hud_state();
                }
                WindowEvent::Moved(pos) => {
                    handle_hud_moved(window, *pos);
                }
                WindowEvent::Resized(size) => {
                    handle_hud_resized(window, *size);
                }
                _ => {}
            },
            _ => {}
        })
        .run(tauri::generate_context!())
        .expect("softwake-ui failed to start");
}

fn monitor_work_area_logical(monitor: &tauri::Monitor) -> (f64, f64, f64, f64) {
    let scale = monitor.scale_factor().max(0.5);
    let area = monitor.work_area();
    (
        f64::from(area.position.x) / scale,
        f64::from(area.position.y) / scale,
        f64::from(area.size.width) / scale,
        f64::from(area.size.height) / scale,
    )
}

fn clamp_to_work_area(
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    area: (f64, f64, f64, f64),
) -> (f64, f64) {
    let (area_x, area_y, area_w, area_h) = area;
    let max_x = (area_x + area_w - width).max(area_x);
    let max_y = (area_y + area_h - height).max(area_y);
    (x.clamp(area_x, max_x), y.clamp(area_y, max_y))
}

fn bottom_right_on(monitor: &tauri::Monitor, width: f64, height: f64) -> (f64, f64) {
    let (origin_x, origin_y, work_w, work_h) = monitor_work_area_logical(monitor);
    clamp_to_work_area(
        origin_x + work_w - width - HUD_MARGIN,
        origin_y + work_h - height - HUD_MARGIN,
        width,
        height,
        (origin_x, origin_y, work_w, work_h),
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
    if let Some(monitor) = app
        .available_monitors()
        .ok()
        .and_then(|monitors| monitors.into_iter().next())
    {
        return bottom_right_on(&monitor, width, height);
    }
    (HUD_MARGIN * 4.0, HUD_MARGIN * 4.0)
}

fn clamp_position_to_monitors<R: tauri::Runtime>(
    app: &AppHandle<R>,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
) -> (f64, f64) {
    let center_x = x + width * 0.5;
    let center_y = y + height * 0.5;
    if let Ok(monitors) = app.available_monitors() {
        for monitor in &monitors {
            let area = monitor_work_area_logical(monitor);
            let (ax, ay, aw, ah) = area;
            if center_x >= ax && center_x <= ax + aw && center_y >= ay && center_y <= ay + ah {
                return clamp_to_work_area(x, y, width, height, area);
            }
        }
    }
    if let Ok(Some(monitor)) = app.primary_monitor() {
        return clamp_to_work_area(x, y, width, height, monitor_work_area_logical(&monitor));
    }
    if let Some(monitor) = app
        .available_monitors()
        .ok()
        .and_then(|monitors| monitors.into_iter().next())
    {
        return clamp_to_work_area(x, y, width, height, monitor_work_area_logical(&monitor));
    }
    (x.max(0.0), y.max(0.0))
}

pub(crate) fn current_hud_mode() -> HudMode {
    hud_state()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .mode
}

pub(crate) fn assert_hud_on_top_if_visible<R: tauri::Runtime>(app: &AppHandle<R>) {
    let visible = hud_state()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .visible;
    if !visible {
        return;
    }
    if let Some(window) = app.get_webview_window("hud") {
        let _ = window.set_always_on_top(true);
    }
}

fn persist_state(mode: HudMode, position: Option<(i32, i32)>, full_size: Option<(f64, f64)>) {
    let (x, y) = match position {
        Some((px, py)) => (Some(px), Some(py)),
        None => (None, None),
    };
    let (full_width, full_height) = match full_size {
        Some((w, h)) => (Some(w), Some(h)),
        None => (None, None),
    };
    let payload = HudPosition {
        x,
        y,
        mode,
        full_width,
        full_height,
    };
    if let Err(err) = hud_pos::save(&payload) {
        eprintln!("softwake-ui: unable to persist hud-position.json: {err}");
    }
}

fn flush_persisted_hud_state() {
    let (mode, position, full_size) = {
        let guard = hud_state().lock().unwrap_or_else(PoisonError::into_inner);
        (guard.mode, guard.position, guard.full_size)
    };
    persist_state(mode, position, full_size);
}

fn handle_hud_resized<R: tauri::Runtime>(window: &tauri::Window<R>, size: PhysicalSize<u32>) {
    if size.width == 0 || size.height == 0 {
        return;
    }
    if !window.is_visible().unwrap_or(false)
        || window.is_minimized().unwrap_or(false)
        || window.is_maximized().unwrap_or(false)
    {
        return;
    }

    let scale = window.scale_factor().unwrap_or(1.0).max(0.5);
    let lw = (f64::from(size.width) / scale).round().max(HUD_MIN_WIDTH);
    let lh = (f64::from(size.height) / scale).round().max(HUD_MIN_HEIGHT);

    let now = Instant::now();
    let to_save = {
        let mut guard = hud_state().lock().unwrap_or_else(PoisonError::into_inner);
        if !guard.visible || guard.mode != HudMode::Full {
            return;
        }
        if guard.suppress_move_until.is_some_and(|until| now < until) {
            return;
        }
        if guard.full_size == Some((lw, lh)) {
            return;
        }
        guard.full_size = Some((lw, lh));
        let should_save = guard
            .last_move_save
            .is_none_or(|last| now.duration_since(last) >= MOVE_SAVE_DEBOUNCE);
        if should_save {
            guard.last_move_save = Some(now);
            Some((guard.mode, guard.position, guard.full_size))
        } else {
            None
        }
    };

    if let Some((mode, position, full_size)) = to_save {
        persist_state(mode, position, full_size);
    }
}

fn handle_hud_moved<R: tauri::Runtime>(window: &tauri::Window<R>, pos: PhysicalPosition<i32>) {
    if hud_pos::is_wayland() {
        return;
    }
    if pos.x <= MINIMIZED_COORD_THRESHOLD || pos.y <= MINIMIZED_COORD_THRESHOLD {
        return;
    }
    if !window.is_visible().unwrap_or(false)
        || window.is_minimized().unwrap_or(false)
        || window.is_maximized().unwrap_or(false)
    {
        return;
    }

    let scale = window.scale_factor().unwrap_or(1.0).max(0.5);
    let lx = f64_to_i32(f64::from(pos.x) / scale);
    let ly = f64_to_i32(f64::from(pos.y) / scale);

    let now = Instant::now();
    let to_save = {
        let mut guard = hud_state().lock().unwrap_or_else(PoisonError::into_inner);
        if !guard.visible {
            return;
        }
        if guard.suppress_move_until.is_some_and(|until| now < until) {
            return;
        }
        if lx == 0
            && ly == 0
            && guard
                .position
                .is_some_and(|(px, py)| px.abs() > 80 || py.abs() > 80)
        {
            return;
        }
        let persisted_ly = if guard.mode == HudMode::Mini {
            ly.saturating_add(f64_to_i32(guard.confirm_expansion.mini_height_delta()))
        } else {
            ly
        };
        if guard.position == Some((lx, persisted_ly)) {
            return;
        }
        guard.position = Some((lx, persisted_ly));
        let should_save = guard
            .last_move_save
            .is_none_or(|last| now.duration_since(last) >= MOVE_SAVE_DEBOUNCE);
        if should_save {
            guard.last_move_save = Some(now);
            Some((guard.mode, guard.position, guard.full_size))
        } else {
            None
        }
    };

    if let Some((mode, position, full_size)) = to_save {
        persist_state(mode, position, full_size);
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct HudSizeConstraints {
    min: Option<(f64, f64)>,
    max: Option<(f64, f64)>,
}

fn hud_size_constraints(mode: HudMode, width: f64, height: f64) -> HudSizeConstraints {
    match mode {
        HudMode::Mini => HudSizeConstraints {
            min: Some((width, height)),
            max: Some((width, height)),
        },
        HudMode::Full => HudSizeConstraints {
            min: Some((HUD_MIN_WIDTH, HUD_MIN_HEIGHT)),
            max: None,
        },
    }
}

fn apply_hud_window_size_and_constraints<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
    mode: HudMode,
    width: f64,
    height: f64,
) {
    if mode == HudMode::Mini {
        let _ = window.unmaximize();
    }
    // Keep GTK3 resizable=true so programmatic set_size() is honored on X11 & Wayland;
    // lock Mini-Bar user resizing via matching min/max size bounds instead.
    let _ = window.set_resizable(true);
    let _ = window.set_min_size(None::<LogicalSize<f64>>);
    let _ = window.set_max_size(None::<LogicalSize<f64>>);
    let _ = window.set_size(LogicalSize::new(width, height));

    let bounds = hud_size_constraints(mode, width, height);
    let _ = window.set_min_size(bounds.min.map(|(w, h)| LogicalSize::new(w, h)));
    let _ = window.set_max_size(bounds.max.map(|(w, h)| LogicalSize::new(w, h)));
}

fn open_hud<R: tauri::Runtime>(app: &AppHandle<R>) -> tauri::Result<()> {
    let (mode, saved_pos, saved_full_size) = {
        let guard = hud_state().lock().unwrap_or_else(PoisonError::into_inner);
        (guard.mode, guard.position, guard.full_size)
    };
    let (width, height) =
        resolved_hud_dimensions(mode, ConfirmExpansion::Collapsed, saved_full_size);
    let wayland = hud_pos::is_wayland();

    let mut builder = WebviewWindowBuilder::new(app, "hud", WebviewUrl::App("hud.html".into()))
        .title("Softwake")
        .inner_size(width, height)
        .resizable(true)
        .decorations(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .transparent(true)
        .visible(true)
        .focused(false);

    if mode == HudMode::Full {
        builder = builder.min_inner_size(HUD_MIN_WIDTH, HUD_MIN_HEIGHT);
    }

    let initial_pos = if wayland {
        None
    } else {
        let (x, y) = match saved_pos {
            Some((sx, sy)) => {
                clamp_position_to_monitors(app, f64::from(sx), f64::from(sy), width, height)
            }
            None => default_hud_position(app, width, height),
        };
        builder = builder.position(x, y);
        Some((x, y))
    };

    {
        let mut guard = hud_state().lock().unwrap_or_else(PoisonError::into_inner);
        guard.visible = true;
        guard.suppress_move_until = Some(Instant::now() + PROGRAMMATIC_MOVE_GUARD);
        if let Some((x, y)) = initial_pos {
            guard.position = Some((f64_to_i32(x), f64_to_i32(y)));
        }
    }

    let window = builder.build()?;
    apply_hud_window_size_and_constraints(&window, mode, width, height);
    if let Some((x, y)) = initial_pos {
        let _ = window.set_position(LogicalPosition::new(x, y));
    }
    let _ = window.set_always_on_top(true);
    let _ = window.show();
    Ok(())
}

pub(crate) fn apply_hud_mode<R: tauri::Runtime>(
    app: &AppHandle<R>,
    new_mode: HudMode,
) -> Result<HudMode, String> {
    let window = app
        .get_webview_window("hud")
        .ok_or_else(|| "HUD window is not available".to_owned())?;
    let (old_mode, was_expansion, saved_pos, saved_full_size) = {
        let guard = hud_state().lock().unwrap_or_else(PoisonError::into_inner);
        (
            guard.mode,
            guard.confirm_expansion,
            guard.position,
            guard.full_size,
        )
    };
    let (old_w, old_h) = resolved_hud_dimensions(old_mode, was_expansion, saved_full_size);
    let (new_w, new_h) =
        resolved_hud_dimensions(new_mode, ConfirmExpansion::Collapsed, saved_full_size);
    let wayland = hud_pos::is_wayland();
    let was_maximized = window.is_maximized().unwrap_or(false);

    let next_pos = if wayland {
        saved_pos
    } else {
        let current_xy = if !was_maximized
            && window.is_visible().unwrap_or(false)
            && !window.is_minimized().unwrap_or(false)
        {
            window
                .outer_position()
                .ok()
                .filter(|p| p.x > MINIMIZED_COORD_THRESHOLD && p.y > MINIMIZED_COORD_THRESHOLD)
                .map(|p| {
                    let scale = window.scale_factor().unwrap_or(1.0).max(0.5);
                    (f64::from(p.x) / scale, f64::from(p.y) / scale)
                })
        } else {
            None
        };
        let (cur_x, cur_y, anchor_h) = current_xy.map_or_else(
            || {
                let base_h =
                    resolved_hud_dimensions(old_mode, ConfirmExpansion::Collapsed, saved_full_size)
                        .1;
                let (x, y) = saved_pos.map_or_else(
                    || default_hud_position(app, old_w, base_h),
                    |(sx, sy)| (f64::from(sx), f64::from(sy)),
                );
                (x, y, base_h)
            },
            |(x, y)| (x, y, old_h),
        );

        let right = cur_x + old_w;
        let bottom = cur_y + anchor_h;
        let (clamped_x, clamped_y) =
            clamp_position_to_monitors(app, right - new_w, bottom - new_h, new_w, new_h);
        Some((f64_to_i32(clamped_x), f64_to_i32(clamped_y)))
    };

    {
        let mut guard = hud_state().lock().unwrap_or_else(PoisonError::into_inner);
        guard.mode = new_mode;
        guard.confirm_expansion = ConfirmExpansion::Collapsed;
        guard.position = next_pos;
        guard.visible = true;
        guard.suppress_move_until = Some(Instant::now() + PROGRAMMATIC_MOVE_GUARD);
    }

    apply_hud_window_size_and_constraints(&window, new_mode, new_w, new_h);
    if let Some((nx, ny)) = next_pos.filter(|_| !wayland) {
        let _ = window.set_position(LogicalPosition::new(f64::from(nx), f64::from(ny)));
    }
    let _ = window.set_always_on_top(true);
    let _ = window.unminimize();
    let _ = window.show();

    persist_state(new_mode, next_pos, saved_full_size);
    let _ = app.emit("softwake://hud-mode", new_mode.as_str());
    Ok(new_mode)
}

pub(crate) fn set_hud_confirm_expanded<R: tauri::Runtime>(
    app: &AppHandle<R>,
    expanded: bool,
    tall: bool,
) -> Result<(), String> {
    let window = app
        .get_webview_window("hud")
        .ok_or_else(|| "HUD window is not available".to_owned())?;
    let target = ConfirmExpansion::from_flags(expanded, tall);
    let (mode, was_expansion, saved_pos) = {
        let mut guard = hud_state().lock().unwrap_or_else(PoisonError::into_inner);
        if guard.mode != HudMode::Mini {
            guard.confirm_expansion = ConfirmExpansion::Collapsed;
            return Ok(());
        }
        if guard.confirm_expansion == target {
            return Ok(());
        }
        (guard.mode, guard.confirm_expansion, guard.position)
    };

    let (old_w, old_h) = effective_hud_dimensions(mode, was_expansion);
    let (new_w, new_h) = effective_hud_dimensions(mode, target);
    let wayland = hud_pos::is_wayland();

    let next_pos = if wayland {
        None
    } else {
        let current_xy =
            if window.is_visible().unwrap_or(false) && !window.is_minimized().unwrap_or(false) {
                window
                    .outer_position()
                    .ok()
                    .filter(|p| p.x > MINIMIZED_COORD_THRESHOLD && p.y > MINIMIZED_COORD_THRESHOLD)
                    .map(|p| {
                        let scale = window.scale_factor().unwrap_or(1.0).max(0.5);
                        (f64::from(p.x) / scale, f64::from(p.y) / scale)
                    })
            } else {
                None
            };
        let (cur_x, cur_y, anchor_h) = current_xy.map_or_else(
            || {
                let (x, y) = saved_pos.map_or_else(
                    || default_hud_position(app, old_w, MINI_HEIGHT),
                    |(sx, sy)| (f64::from(sx), f64::from(sy)),
                );
                (x, y, MINI_HEIGHT)
            },
            |(x, y)| (x, y, old_h),
        );

        let right = cur_x + old_w;
        let bottom = cur_y + anchor_h;
        Some(clamp_position_to_monitors(
            app,
            right - new_w,
            bottom - new_h,
            new_w,
            new_h,
        ))
    };

    {
        let mut guard = hud_state().lock().unwrap_or_else(PoisonError::into_inner);
        if guard.mode != HudMode::Mini {
            guard.confirm_expansion = ConfirmExpansion::Collapsed;
            return Ok(());
        }
        guard.confirm_expansion = target;
        guard.suppress_move_until = Some(Instant::now() + PROGRAMMATIC_MOVE_GUARD);
    }

    apply_hud_window_size_and_constraints(&window, HudMode::Mini, new_w, new_h);
    if let Some((nx, ny)) = next_pos {
        let _ = window.set_position(LogicalPosition::new(nx, ny));
    }
    let _ = window.set_always_on_top(true);
    Ok(())
}

pub(crate) fn hide_hud_window<R: tauri::Runtime>(app: &AppHandle<R>) -> Result<(), String> {
    let window = app
        .get_webview_window("hud")
        .ok_or_else(|| "HUD window is not available".to_owned())?;
    let (mode, position, full_size) = {
        let mut guard = hud_state().lock().unwrap_or_else(PoisonError::into_inner);
        guard.visible = false;
        (guard.mode, guard.position, guard.full_size)
    };
    persist_state(mode, position, full_size);
    window.hide().map_err(|err| err.to_string())?;
    let _ = app.emit("softwake://hud-visibility", false);
    Ok(())
}

pub(crate) fn show_hud_window<R: tauri::Runtime>(
    app: &AppHandle<R>,
    requested_mode: Option<HudMode>,
) -> Result<(), String> {
    if let Some(mode) = requested_mode {
        apply_hud_mode(app, mode)?;
        let _ = app.emit("softwake://hud-visibility", true);
        return Ok(());
    }

    let window = app
        .get_webview_window("hud")
        .ok_or_else(|| "HUD window is not available".to_owned())?;
    let (mode, confirm_expansion, saved_pos, saved_full_size) = {
        let mut guard = hud_state().lock().unwrap_or_else(PoisonError::into_inner);
        guard.visible = true;
        guard.suppress_move_until = Some(Instant::now() + PROGRAMMATIC_MOVE_GUARD);
        (
            guard.mode,
            guard.confirm_expansion,
            guard.position,
            guard.full_size,
        )
    };
    let (width, height) = resolved_hud_dimensions(mode, confirm_expansion, saved_full_size);
    apply_hud_window_size_and_constraints(&window, mode, width, height);
    if !hud_pos::is_wayland() {
        let (x, y) = match saved_pos {
            Some((sx, sy)) => {
                let base_y = if mode == HudMode::Mini {
                    f64::from(sy) - confirm_expansion.mini_height_delta()
                } else {
                    f64::from(sy)
                };
                clamp_position_to_monitors(app, f64::from(sx), base_y, width, height)
            }
            None => default_hud_position(app, width, height),
        };
        let _ = window.set_position(LogicalPosition::new(x, y));
    }
    let _ = window.set_always_on_top(true);
    let _ = window.unminimize();
    window.show().map_err(|err| err.to_string())?;
    let _ = app.emit("softwake://hud-mode", mode.as_str());
    let _ = app.emit("softwake://hud-visibility", true);
    Ok(())
}

pub(crate) fn surface_hud_for_confirm<R: tauri::Runtime>(app: &AppHandle<R>) {
    let Some(window) = app.get_webview_window("hud") else {
        return;
    };
    let currently_visible = {
        let guard = hud_state().lock().unwrap_or_else(PoisonError::into_inner);
        guard.visible
    } && window.is_visible().unwrap_or(false)
        && !window.is_minimized().unwrap_or(false);

    if currently_visible {
        let _ = window.set_always_on_top(true);
    } else {
        let _ = show_hud_window(app, None);
    }
}

pub(crate) fn toggle_hud_from_tray<R: tauri::Runtime>(app: &AppHandle<R>) {
    let Some(window) = app.get_webview_window("hud") else {
        return;
    };
    let currently_visible = {
        let guard = hud_state().lock().unwrap_or_else(PoisonError::into_inner);
        guard.visible
    } && window.is_visible().unwrap_or(false)
        && !window.is_minimized().unwrap_or(false);

    if currently_visible {
        let _ = hide_hud_window(app);
    } else if show_hud_window(app, None).is_ok() {
        let _ = window.set_focus();
    }
}

#[cfg(test)]
mod tests {
    use super::{ConfirmExpansion, HudMode, clamp_to_work_area, effective_hud_dimensions};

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
        "get_hud_mode",
        "set_hud_mode",
        "hide_hud",
        "show_hud",
        "set_backend",
        "xai_auth_status",
        "xai_oauth_start",
        "xai_oauth_poll",
        "xai_oauth_sign_out",
        "open_xai_verification_url",
        "set_barge_in",
        "set_phrases",
        "open_soul_folder",
        "respond_tool_confirm",
        "set_tools_settings",
        "set_hud_confirm_expanded",
        "set_cascaded_settings",
        "get_provider_key_statuses",
        "set_provider_key",
        "remove_provider_key",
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
        "allow-get-hud-mode",
        "allow-set-hud-mode",
        "allow-hide-hud",
        "allow-show-hud",
        "allow-set-backend",
        "allow-xai-auth-status",
        "allow-xai-oauth-start",
        "allow-xai-oauth-poll",
        "allow-xai-oauth-sign-out",
        "allow-open-xai-verification-url",
        "allow-set-barge-in",
        "allow-set-phrases",
        "allow-open-soul-folder",
        "allow-respond-tool-confirm",
        "allow-set-tools-settings",
        "allow-set-hud-confirm-expanded",
        "allow-set-cascaded-settings",
        "allow-get-provider-key-statuses",
        "allow-set-provider-key",
        "allow-remove-provider-key",
    ];

    #[test]
    fn capability_allows_all_registered_commands_in_4_way_sync() {
        let lib_src = include_str!("lib.rs");
        let commands_src = include_str!("commands.rs");
        let permissions = include_str!("../permissions/commands.toml");
        let capability = include_str!("../capabilities/default.json");

        assert_eq!(COMMANDS.len(), 31);
        assert_eq!(PERMISSIONS.len(), 31);

        // Extract `commands::<name>` lines registered in tauri::generate_handler![...].
        let handler_start = lib_src
            .find("tauri::generate_handler![")
            .expect("generate_handler! present in lib.rs");
        let handler_tail = &lib_src[handler_start..];
        let handler_end = handler_tail
            .find("])")
            .expect("generate_handler! closing delimiter");
        let handler_block = &handler_tail[..handler_end];
        let registered_count = handler_block
            .lines()
            .filter(|line| line.trim().starts_with("commands::"))
            .count();
        assert_eq!(
            registered_count,
            COMMANDS.len(),
            "lib.rs generate_handler! command count mismatch"
        );

        let toml_permission_count = permissions
            .lines()
            .filter(|line| line.trim() == "[[permission]]")
            .count();
        assert_eq!(
            toml_permission_count,
            PERMISSIONS.len(),
            "permissions/commands.toml permission count mismatch"
        );

        let cap_json: serde_json::Value =
            serde_json::from_str(capability).expect("valid capabilities/default.json");
        let cap_perms: Vec<&str> = cap_json["permissions"]
            .as_array()
            .expect("permissions array")
            .iter()
            .filter_map(serde_json::Value::as_str)
            .filter(|perm| perm.starts_with("allow-"))
            .collect();
        assert_eq!(
            cap_perms.len(),
            PERMISSIONS.len(),
            "capabilities/default.json allow-* count mismatch"
        );

        for (command, permission) in COMMANDS.iter().zip(PERMISSIONS.iter()) {
            let expected_perm = format!("allow-{}", command.replace('_', "-"));
            assert_eq!(
                *permission, expected_perm,
                "permission naming mismatch for {command}"
            );

            let handler_entry = format!("commands::{command},");
            assert!(
                handler_block.contains(handler_entry.as_str()),
                "lib.rs generate_handler! missing {command}"
            );

            let sync_sig = format!("pub fn {command}(");
            let async_sig = format!("pub async fn {command}(");
            assert!(
                commands_src.contains(sync_sig.as_str())
                    || commands_src.contains(async_sig.as_str()),
                "commands.rs missing #[tauri::command] fn {command}"
            );

            let cmd_needle = format!("[\"{command}\"]");
            assert!(
                permissions.contains(cmd_needle.as_str()),
                "permissions/commands.toml missing command {command}"
            );

            let perm_id_needle = format!("identifier = \"{permission}\"");
            assert!(
                permissions.contains(perm_id_needle.as_str()),
                "permissions/commands.toml missing identifier {permission}"
            );

            assert!(
                cap_perms.contains(permission),
                "capabilities/default.json missing {permission}"
            );
        }
        assert!(
            capability.contains("\"hud\""),
            "capability missing hud window"
        );
        for window_perm in [
            "core:window:allow-start-dragging",
            "core:window:allow-start-resize-dragging",
            "core:window:allow-toggle-maximize",
            "core:window:allow-unmaximize",
            "core:window:allow-is-maximized",
        ] {
            assert!(
                capability.contains(window_perm),
                "capabilities/default.json missing {window_perm}"
            );
        }
    }

    #[test]
    fn effective_dimensions_expand_mini_only() {
        assert_eq!(
            effective_hud_dimensions(HudMode::Mini, ConfirmExpansion::Collapsed),
            (440.0, 64.0)
        );
        assert_eq!(
            effective_hud_dimensions(HudMode::Mini, ConfirmExpansion::Standard),
            (440.0, 156.0)
        );
        assert_eq!(
            effective_hud_dimensions(HudMode::Mini, ConfirmExpansion::Tall),
            (440.0, 228.0)
        );
        assert_eq!(
            effective_hud_dimensions(HudMode::Full, ConfirmExpansion::Collapsed),
            (360.0, 460.0)
        );
        assert_eq!(
            effective_hud_dimensions(HudMode::Full, ConfirmExpansion::Standard),
            (360.0, 460.0)
        );
        assert_eq!(
            effective_hud_dimensions(HudMode::Full, ConfirmExpansion::Tall),
            (360.0, 460.0)
        );
    }

    #[test]
    fn hud_size_constraints_lock_mini_and_allow_full_resize() {
        for expansion in [
            ConfirmExpansion::Collapsed,
            ConfirmExpansion::Standard,
            ConfirmExpansion::Tall,
        ] {
            let (w, h) = effective_hud_dimensions(HudMode::Mini, expansion);
            assert_eq!(
                super::hud_size_constraints(HudMode::Mini, w, h),
                super::HudSizeConstraints {
                    min: Some((w, h)),
                    max: Some((w, h)),
                },
                "Mini-Bar ({expansion:?}) must lock min == max == target"
            );
        }
        assert_eq!(
            super::hud_size_constraints(HudMode::Full, 360.0, 460.0),
            super::HudSizeConstraints {
                min: Some((340.0, 360.0)),
                max: None,
            },
            "Full HUD must enforce 340x360 min and unbounded max"
        );
        assert_eq!(
            super::hud_size_constraints(HudMode::Full, 640.0, 720.0),
            super::HudSizeConstraints {
                min: Some((340.0, 360.0)),
                max: None,
            },
            "Custom Full HUD size still keeps 340x360 min and unbounded max"
        );
    }

    #[test]
    fn clamps_hud_coordinates_inside_work_area() {
        let area = (0.0, 0.0, 1920.0, 1040.0);
        assert_eq!(
            clamp_to_work_area(-50.0, 2000.0, 440.0, 64.0, area),
            (0.0, 976.0)
        );
        assert_eq!(
            clamp_to_work_area(1800.0, -10.0, 440.0, 64.0, area),
            (1480.0, 0.0)
        );
    }

    #[test]
    fn controls_ui_dom_ids_xss_and_copy_invariants() {
        let html = include_str!("../ui/index.html");
        let js = include_str!("../ui/app.js");
        let css = include_str!("../ui/app.css");

        // Every getElementById("...") referenced in app.js must exist in index.html.
        let mut cursor = js;
        let mut checked_ids = 0usize;
        while let Some(pos) = cursor.find("getElementById(\"") {
            let after = &cursor[pos + "getElementById(\"".len()..];
            let end = after.find('"').expect("closing quote for getElementById");
            let id = &after[..end];
            let needle = format!("id=\"{id}\"");
            assert!(
                html.contains(needle.as_str()),
                "index.html missing DOM id referenced in app.js: {id}"
            );
            checked_ids += 1;
            cursor = &after[end + 1..];
        }
        assert!(
            checked_ids >= 100,
            "expected at least 100 DOM IDs in app.js, found {checked_ids}"
        );

        // Zero innerHTML usage in Controls UI JS (XSS-safe textContent / DOM builders only).
        assert!(
            !js.to_ascii_lowercase().contains("innerhtml"),
            "app.js must not use innerHTML"
        );

        // Zero banned copy words across Controls UI files.
        for (file_name, content) in [("index.html", html), ("app.js", js), ("app.css", css)] {
            let lower = content.to_ascii_lowercase();
            for banned in ["seamless", "powerful", "unlock"] {
                assert!(
                    !lower.contains(banned),
                    "{file_name} must not contain banned copy word `{banned}`"
                );
            }
        }
    }

    const HUD_CASCADED_SETUP_HARNESS: &str = r#"
const fs = require("fs");
const vm = require("vm");
const assert = require("assert");

const elements = new Map();
function makeEl(id) {
  const classes = new Set();
  const el = {
    id,
    hidden: false,
    disabled: false,
    textContent: "",
    innerHTML: "",
    title: "",
    value: "",
    placeholder: "",
    scrollTop: 0,
    scrollHeight: 0,
    clientHeight: 0,
    offsetWidth: 0,
    children: [],
    style: {},
    dataset: {},
    className: "",
    classList: {
      add(...xs) { xs.forEach((x) => classes.add(x)); },
      remove(...xs) { xs.forEach((x) => classes.delete(x)); },
      toggle(x, force) {
        if (force === undefined) {
          if (classes.has(x)) classes.delete(x); else classes.add(x);
        } else if (force) { classes.add(x); } else { classes.delete(x); }
      },
      contains(x) { return classes.has(x); },
    },
    setAttribute() {},
    addEventListener() {},
    appendChild(child) { this.children.push(child); },
    removeChild(child) {
      const i = this.children.indexOf(child);
      if (i >= 0) this.children.splice(i, 1);
    },
    focus() {},
  };
  return el;
}

const context = vm.createContext({
  window: { __TAURI__: null, addEventListener() {} },
  document: {
    body: { dataset: {} },
    getElementById(id) {
      if (!elements.has(id)) elements.set(id, makeEl(id));
      return elements.get(id);
    },
    createElement(tag) { return makeEl(tag); },
  },
  requestAnimationFrame(fn) { fn(); },
  setTimeout,
  clearTimeout,
  setInterval,
  clearInterval,
  Date,
  Math,
  Set,
  Map,
  Array,
  String,
  Number,
  Boolean,
  Object,
  console,
});

const src = fs.readFileSync(process.argv[1], "utf8");
vm.runInContext(src, context);

const banner = elements.get("hud-setup-banner");
const detail = elements.get("hud-setup-detail");

const setupMissingSttTtsLlm = {
  ready: false,
  soul_ready: true,
  models: [
    { id: "silero-vad-v5", name: "Silero VAD v5", stage: "vad", installed: true },
    { id: "kws-zipformer", name: "Zipformer KWS", stage: "kws", installed: true },
    { id: "moonshine-tiny", name: "Moonshine Tiny EN", stage: "stt", installed: false },
    { id: "kokoro-en", name: "Kokoro-82M EN", stage: "tts", installed: false },
    { id: "qwen2.5-3b", name: "Qwen2.5-3B", stage: "llm", installed: false },
  ],
  missing_models: ["Moonshine Tiny EN", "Kokoro-82M EN"],
};

// 1. Hybrid with missing Moonshine + Kokoro must show HUD setup banner.
context.applySetup(setupMissingSttTtsLlm);
context.applyStatus({
  state: "sleep",
  turn_phase: "idle",
  backend: "cascaded",
  capture_running: true,
  mic_muted: false,
  cascaded_settings: {
    stt_provider: "local-moonshine",
    llm_provider: "xai",
    tts_provider: "local-kokoro",
  },
});
assert.strictEqual(banner.hidden, false, "Hybrid with missing Moonshine/Kokoro must show banner");
assert.ok(detail.textContent.includes("Moonshine Tiny EN"), detail.textContent);
assert.ok(detail.textContent.includes("Kokoro-82M EN"), detail.textContent);
assert.ok(!detail.textContent.includes("Qwen2.5-3B"), detail.textContent);

// 2. Live cascaded_settings_changed -> Cloud fast with soul+VAD+KWS hides banner.
context.handleDaemonEvent({
  event: "cascaded_settings_changed",
  settings: {
    stt_provider: "deepgram",
    llm_provider: "xai",
    tts_provider: "elevenlabs",
  },
});
assert.strictEqual(banner.hidden, true, "Cloud fast with soul+VAD+KWS must hide banner");

// 3. Live cascaded_settings_changed -> Hybrid again re-shows banner.
context.handleDaemonEvent({
  event: "cascaded_settings_changed",
  settings: {
    stt_provider: "local-moonshine",
    llm_provider: "xai",
    tts_provider: "local-kokoro",
  },
});
assert.strictEqual(banner.hidden, false, "Switching back to Hybrid must show banner");

// 4. Hybrid with Moonshine + Kokoro installed (LLM missing) hides banner.
const setupReadyForHybrid = {
  ready: true,
  soul_ready: true,
  models: [
    { id: "silero-vad-v5", name: "Silero VAD v5", stage: "vad", installed: true },
    { id: "kws-zipformer", name: "Zipformer KWS", stage: "kws", installed: true },
    { id: "moonshine-tiny", name: "Moonshine Tiny EN", stage: "stt", installed: true },
    { id: "kokoro-en", name: "Kokoro-82M EN", stage: "tts", installed: true },
    { id: "qwen2.5-3b", name: "Qwen2.5-3B", stage: "llm", installed: false },
  ],
  missing_models: [],
};
context.applySetup(setupReadyForHybrid);
assert.strictEqual(banner.hidden, true, "Hybrid with VAD+KWS+Moonshine+Kokoro must hide banner");

// 5. local-llama with missing local LLM shows banner and mentions --with-llm.
context.handleDaemonEvent({
  event: "cascaded_settings_changed",
  settings: {
    stt_provider: "local-moonshine",
    llm_provider: "local-llama",
    tts_provider: "local-kokoro",
  },
});
assert.strictEqual(banner.hidden, false, "local-llama with missing local LLM must show banner");
assert.ok(detail.textContent.includes("Qwen2.5-3B"), detail.textContent);
assert.ok(detail.textContent.includes("--with-llm"), detail.textContent);

// 6. Cloud fast with missing VAD still shows banner.
context.applySetup({
  ready: false,
  soul_ready: true,
  models: [
    { id: "silero-vad-v5", name: "Silero VAD v5", stage: "vad", installed: false },
    { id: "kws-zipformer", name: "Zipformer KWS", stage: "kws", installed: true },
  ],
  missing_models: ["Silero VAD v5"],
});
context.handleDaemonEvent({
  event: "cascaded_settings_changed",
  settings: {
    stt_provider: "deepgram",
    llm_provider: "xai",
    tts_provider: "elevenlabs",
  },
});
assert.strictEqual(banner.hidden, false, "Cloud fast with missing VAD must show banner");
assert.ok(detail.textContent.includes("Silero VAD v5"), detail.textContent);
"#;

    #[test]
    fn hud_cascaded_setup_banner_tracks_stage_models() {
        let hud_js = include_str!("../ui/hud.js");
        assert!(
            hud_js.contains("function computeCascadedMissingSetup("),
            "hud.js missing computeCascadedMissingSetup"
        );
        assert!(
            hud_js.contains("status.cascaded_settings"),
            "hud.js must track status.cascaded_settings"
        );
        assert!(
            hud_js.contains("case \"cascaded_settings_changed\":"),
            "hud.js must update cascaded settings on cascaded_settings_changed events"
        );

        // Execute hud.js deterministically under Node with a minimal DOM harness
        // when Node is available (installed locally and on both Linux/Windows CI).
        let hud_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("ui")
            .join("hud.js");
        match std::process::Command::new("node")
            .arg("-e")
            .arg(HUD_CASCADED_SETUP_HARNESS)
            .arg(&hud_path)
            .output()
        {
            Ok(output) => {
                assert!(
                    output.status.success(),
                    "HUD cascaded setup banner Node test failed:\nstdout: {}\nstderr: {}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => panic!("failed to spawn node for HUD banner test: {err}"),
        }
    }

    const CONTROLS_LEFTNAV_HARNESS: &str = r#"
const fs = require("fs");
const vm = require("vm");
const assert = require("assert");

const htmlPath = process.argv[1];
const jsPath = process.argv[2];
const html = fs.readFileSync(htmlPath, "utf8");
const js = fs.readFileSync(jsPath, "utf8");

// Parse initial hidden/checked/value/options/dataset from index.html so selectors match real DOM.
const elements = new Map();
function makeEl(id, tag = "div") {
  const classes = new Set();
  const attrs = new Map();
  const listeners = new Map();
  const el = {
    id,
    tagName: tag.toUpperCase(),
    hidden: false,
    disabled: false,
    checked: false,
    required: false,
    tabIndex: 0,
    value: "",
    placeholder: "",
    type: "",
    autocomplete: "",
    spellcheck: false,
    scrollTop: 0,
    offsetWidth: 0,
    parentElement: null,
    children: [],
    dataset: {},
    style: {},
    focused: false,
    _text: "",
    get textContent() { return el._text; },
    set textContent(val) {
      el._text = String(val ?? "");
      if (el._text === "") el.children.length = 0;
    },
    get className() {
      return Array.from(classes).join(" ");
    },
    set className(val) {
      classes.clear();
      String(val || "").split(/\s+/).filter(Boolean).forEach((c) => classes.add(c));
    },
    classList: {
      add(...xs) { xs.forEach((x) => classes.add(x)); },
      remove(...xs) { xs.forEach((x) => classes.delete(x)); },
      toggle(x, force) {
        if (force === undefined) {
          if (classes.has(x)) classes.delete(x); else classes.add(x);
        } else if (force) { classes.add(x); } else { classes.delete(x); }
      },
      contains(x) { return classes.has(x); },
    },
    setAttribute(k, v) { attrs.set(k, String(v)); },
    getAttribute(k) { return attrs.get(k) ?? null; },
    addEventListener(type, fn) {
      if (!listeners.has(type)) listeners.set(type, []);
      listeners.get(type).push(fn);
    },
    dispatch(type, event = {}) {
      const evt = { preventDefault() {}, ...event, target: event.target || el };
      for (const fn of listeners.get(type) || []) fn(evt);
    },
    appendChild(child) {
      if (child.parentElement) {
        const idx = child.parentElement.children.indexOf(child);
        if (idx >= 0) child.parentElement.children.splice(idx, 1);
      }
      child.parentElement = el;
      el.children.push(child);
      return child;
    },
    focus() { el.focused = true; },
    scrollIntoView() {},
  };
  return el;
}

// Seed elements with id="..." from index.html
const tagRegex = /<([a-z0-9]+)\b([^>]*)>/gi;
let m;
while ((m = tagRegex.exec(html)) !== null) {
  const tag = m[1].toLowerCase();
  const attrStr = m[2];
  const idMatch = attrStr.match(/\bid="([^"]+)"/);
  if (!idMatch) continue;
  const id = idMatch[1];
  const el = makeEl(id, tag);
  if (/\bhidden\b/.test(attrStr)) el.hidden = true;
  if (/\bdisabled\b/.test(attrStr)) el.disabled = true;
  if (/\bchecked\b/.test(attrStr)) el.checked = true;
  const valMatch = attrStr.match(/\bvalue="([^"]*)"/);
  if (valMatch) el.value = valMatch[1];
  const dataSection = attrStr.match(/\bdata-section="([^"]*)"/);
  if (dataSection) el.dataset.section = dataSection[1];
  const dataShellMode = attrStr.match(/\bdata-shell-mode="([^"]*)"/);
  if (dataShellMode) el.dataset.shellMode = dataShellMode[1];
  elements.set(id, el);
}

// Verify Gemini/Groq/xAI options exist in index.html
assert.ok(html.includes('<option value="gemini">Google Gemini</option>'), "Gemini option present");
assert.ok(html.includes('<option value="groq">Groq</option>'), "Groq option present");
assert.ok(html.includes("Wake and sleep always run locally on this computer."), "local-only wake/sleep note present");

const storage = new Map();
const ipcCalls = [];
const tauriListeners = new Map();
let failNextVoice = false;

const initialStatus = {
  state: "sleep",
  turn_phase: "idle",
  backend: "cascaded",
  xai_voice: "eve",
  capture_running: true,
  mic_muted: false,
  soul: { ok: true },
  soul_dir: "/home/user/.config/softwake/soul",
  detail: "ready",
  barge_in: { enabled: true, hold_ms: 200, min_rms: 0.015, vad_threshold: 0.65 },
  phrases: { wake: ["hey softwake"], sleep: ["softwake sleep"], hibernate: ["softwake hibernate"] },
  tools: {
    enabled: true,
    confirm_timeout_secs: 20,
    screen_capture_enabled: false,
    vision_provider: "auto",
    vision_xai_model: "grok-2-vision-1212",
    vision_gemini_model: "gemini-4-neon",
    vision_gemini_configured: true,
    orca_enabled: true,
    mcp_servers: [],
    per_tool_overrides: {},
    allow_all_standard_tools: false,
    shell_enabled: false,
    shell_mode: "ask",
    reset_yolo_on_sleep: true,
    shell_timeout_secs: 30,
  },
  cascaded_settings: {
    stt_provider: "local-moonshine",
    llm_provider: "xai",
    tts_provider: "local-kokoro",
    allow_thinking_barge_in: true,
  },
  provider_keys: [
    { provider: "openai", configured: false, source: "none" },
    { provider: "anthropic", configured: false, source: "none" },
    { provider: "gemini", configured: true, source: "file" },
    { provider: "openrouter", configured: false, source: "none" },
    { provider: "xai", configured: true, source: "oauth" },
    { provider: "groq", configured: true, source: "file" },
    { provider: "deepgram", configured: false, source: "none" },
    { provider: "elevenlabs", configured: false, source: "none" },
  ],
};

let currentStatus = JSON.parse(JSON.stringify(initialStatus));

const windowListeners = new Map();
const winObj = {
  __TAURI__: {
    core: {
      async invoke(cmd, args) {
        ipcCalls.push({ cmd, args });
        if (cmd === "app_build_info") return { label: "0.1.0" };
        if (cmd === "get_hud_mode") return "mini";
        if (cmd === "xai_auth_status") return { source: "oauth", expires_at_ms: Date.now() + 3600000 };
        if (cmd === "status") return currentStatus;
        if (cmd === "setup_status") return { ready: true, soul_dir: currentStatus.soul_dir };
        if (cmd === "get_provider_key_statuses") return currentStatus.provider_keys;
        if (cmd === "set_tools_settings") {
          currentStatus = { ...currentStatus, tools: { ...currentStatus.tools, ...args.tools } };
          return currentStatus;
        }
        if (cmd === "set_cascaded_settings") {
          if (failNextVoice) {
            failNextVoice = false;
            throw new Error("Voice backend rejected");
          }
          currentStatus = { ...currentStatus, cascaded_settings: { ...args.settings } };
          return currentStatus;
        }
        if (cmd === "set_backend") {
          currentStatus = { ...currentStatus, backend: args.backend };
          return currentStatus;
        }
        if (cmd === "set_barge_in") {
          currentStatus = { ...currentStatus, barge_in: { ...args.bargeIn } };
          return currentStatus;
        }
        if (cmd === "set_phrases") {
          currentStatus = { ...currentStatus, phrases: { ...args.phrases } };
          return currentStatus;
        }
        return currentStatus;
      },
    },
    event: {
      async listen(name, cb) {
        tauriListeners.set(name, cb);
        return () => {};
      },
    },
  },
  localStorage: {
    getItem(k) { return storage.get(k) ?? null; },
    setItem(k, v) { storage.set(k, String(v)); },
  },
  addEventListener(type, fn) {
    if (!windowListeners.has(type)) windowListeners.set(type, []);
    windowListeners.get(type).push(fn);
  },
};

const context = vm.createContext({
  window: winObj,
  document: {
    getElementById(id) {
      if (!elements.has(id)) elements.set(id, makeEl(id));
      return elements.get(id);
    },
    createElement(tag) { return makeEl("", tag); },
    createTextNode(text) { return { nodeType: 3, textContent: String(text) }; },
  },
  requestAnimationFrame(fn) { fn(); },
  setTimeout(fn) { return 1; },
  clearTimeout() {},
  Date, Math, Set, Map, Array, String, Number, Boolean, Object, JSON, Error, console,
});

const flushMicrotasks = async () => {
  for (let i = 0; i < 6; i++) {
    await new Promise((r) => setImmediate(r));
  }
};

(async () => {
  vm.runInContext(js, context);
  await flushMicrotasks();

  const el = (id) => elements.get(id);

  // 1. Default active section is "status", persisted to localStorage.
  assert.strictEqual(el("panel-status").hidden, false);
  assert.strictEqual(el("panel-voice").hidden, true);
  assert.strictEqual(el("nav-tab-status").getAttribute("aria-selected"), "true");
  assert.strictEqual(el("nav-tab-status").tabIndex, 0);
  assert.strictEqual(el("nav-tab-voice").tabIndex, -1);
  assert.strictEqual(storage.get("softwake.controls.activeSection"), "status");

  // Header state-aware buttons (sleep -> Wake visible, Sleep/Resume hidden)
  assert.strictEqual(el("btn-wake").hidden, false);
  assert.strictEqual(el("btn-sleep").hidden, true);
  assert.strictEqual(el("btn-resume").hidden, true);
  assert.strictEqual(el("btn-hibernate").hidden, false);

  // 2. Vertical keyboard tab nav (ArrowDown -> voice, End -> accounts, Home -> status) + scrollTop preservation.
  el("panels-scroll").scrollTop = 120;
  el("nav-tablist").dispatch("keydown", { key: "ArrowDown" });
  assert.strictEqual(el("panel-voice").hidden, false);
  assert.strictEqual(el("panel-status").hidden, true);
  assert.strictEqual(el("nav-tab-voice").getAttribute("aria-selected"), "true");
  assert.strictEqual(el("nav-tab-voice").focused, true);
  assert.strictEqual(el("panels-scroll").scrollTop, 0);

  el("nav-tablist").dispatch("keydown", { key: "End" });
  assert.strictEqual(el("panel-accounts").hidden, false);
  assert.strictEqual(el("all-api-keys-list").children.length, 8, "all 8 API key rows rendered directly");

  el("nav-tablist").dispatch("keydown", { key: "Home" });
  assert.strictEqual(el("panel-status").hidden, false);
  assert.strictEqual(el("panels-scroll").scrollTop, 120, "per-panel scrollTop restored");

  // 3. Gemini, Groq, and xAI selectors & placeholders in Voice + unsaved edits preserved across switches.
  el("nav-tab-voice").dispatch("click");
  el("cascaded-stt-provider").value = "groq";
  el("cascaded-stt-provider").dispatch("change");
  assert.strictEqual(el("cascaded-stt-model").placeholder, "whisper-large-v3-turbo");

  el("cascaded-stt-provider").value = "xai";
  el("cascaded-stt-provider").dispatch("change");
  assert.strictEqual(el("cascaded-stt-model").placeholder, "grok-voice-transcribe-2.0");

  el("cascaded-stt-provider").value = "gemini";
  el("cascaded-stt-provider").dispatch("change");
  assert.strictEqual(el("cascaded-stt-model").placeholder, "gemini-4-neon");

  el("cascaded-tts-provider").value = "xai";
  el("cascaded-tts-provider").dispatch("change");
  assert.strictEqual(el("cascaded-tts-voice").placeholder, "eve");
  assert.strictEqual(el("cascaded-tts-model-field").hidden, true, "xAI TTS hides fake model field");

  el("cascaded-tts-provider").value = "gemini";
  el("cascaded-tts-provider").dispatch("change");
  assert.strictEqual(el("cascaded-tts-voice").placeholder, "Kore");
  assert.strictEqual(el("cascaded-tts-model").placeholder, "gemini-3.8-flash-tts");
  assert.strictEqual(el("cascaded-tts-model-field").hidden, false);

  // Switch away to Listening and back -> Voice unsaved changes & dirty dot preserved!
  el("nav-tab-listening").dispatch("click");
  assert.strictEqual(el("nav-dot-voice").hidden, false);
  assert.strictEqual(el("nav-dirty-sr-voice").textContent, ", unsaved changes");
  assert.strictEqual(el("apply-status").textContent, "Unsaved changes in Voice");
  assert.strictEqual(el("btn-apply-changes").disabled, false);
  assert.strictEqual(el("btn-discard-changes").disabled, false);

  // Edit Listening phrases too -> Apply bar names both in nav order.
  el("phrases-wake").value = "hey computer";
  el("phrases-wake").dispatch("input");
  assert.strictEqual(el("apply-status").textContent, "Unsaved changes in Voice and Listening");

  // 4. Discard changes reverts ALL dirty fields back to last applied values!
  el("btn-discard-changes").dispatch("click");
  assert.strictEqual(el("cascaded-stt-provider").value, "local-moonshine");
  assert.strictEqual(el("phrases-wake").value, "hey softwake");
  assert.strictEqual(el("nav-dot-voice").hidden, true);
  assert.strictEqual(el("nav-dot-listening").hidden, true);
  assert.strictEqual(el("apply-status").textContent, "All changes applied");
  assert.strictEqual(el("btn-apply-changes").disabled, true);

  // 5. Partial failure during sequential Apply: Voice fails, Listening succeeds!
  ipcCalls.length = 0;
  el("cascaded-stt-provider").value = "groq";
  el("cascaded-stt-provider").dispatch("change");
  el("phrases-wake").value = "hey aurora";
  el("phrases-wake").dispatch("input");
  failNextVoice = true;
  el("btn-apply-changes").dispatch("click");
  await flushMicrotasks();

  // Listening succeeded (dot cleared), Voice stayed dirty with inline error & jump button!
  assert.strictEqual(el("nav-dot-listening").hidden, true, "Listening succeeded so dot cleared");
  assert.strictEqual(el("nav-dot-voice").hidden, false, "Voice failed so dot stays");
  assert.strictEqual(el("backend-error").hidden, false);
  assert.ok(el("apply-status").textContent.startsWith("Voice didn't apply:"), el("apply-status").textContent);
  assert.strictEqual(el("btn-apply-jump").hidden, false);
  assert.strictEqual(el("btn-apply-jump").textContent, "Go to Voice");

  // Clicking [Go to Voice] switches directly to Voice panel!
  el("nav-tab-status").dispatch("click");
  el("btn-apply-jump").dispatch("click");
  assert.strictEqual(el("panel-voice").hidden, false);

  // Clean up dirty state via Discard, then test sequential order (Tools -> Voice -> Barge-in -> Phrases) + YOLO gate!
  el("btn-discard-changes").dispatch("click");
  ipcCalls.length = 0;

  // Arm Full YOLO + edit Voice + edit Barge-in + edit Phrases -> Cancel YOLO dialog aborts whole Apply!
  el("tools-shell-enabled").checked = true;
  el("tools-shell-enabled").dispatch("change");
  el("btn-shell-mode-full").dispatch("click");
  el("cascaded-stt-provider").value = "groq";
  el("cascaded-stt-provider").dispatch("change");
  el("barge-in-ms").value = "250";
  el("barge-in-ms").dispatch("input");
  el("phrases-wake").value = "hey atlas";
  el("phrases-wake").dispatch("input");

  el("btn-apply-changes").dispatch("click");
  assert.strictEqual(el("yolo-confirm-dialog").hidden, false, "YOLO dialog opens first");
  assert.strictEqual(ipcCalls.length, 0, "no IPC sent before YOLO confirm");

  el("btn-yolo-confirm-cancel").dispatch("click");
  assert.strictEqual(el("yolo-confirm-dialog").hidden, true);
  assert.strictEqual(ipcCalls.length, 0, "Cancel sends nothing");
  assert.strictEqual(el("nav-dot-shell").hidden, false, "everything stays dirty after YOLO cancel");
  assert.strictEqual(el("nav-dot-voice").hidden, false);

  // Now confirm YOLO -> exact sequential order!
  el("btn-apply-changes").dispatch("click");
  el("btn-yolo-confirm-arm").dispatch("click");
  await flushMicrotasks();

  const callOrder = ipcCalls.map((c) => c.cmd).filter((c) => c !== "get_provider_key_statuses");
  assert.deepStrictEqual(
    callOrder,
    ["set_tools_settings", "set_cascaded_settings", "set_backend", "set_barge_in", "set_phrases"],
    "exact sequential Apply order: " + JSON.stringify(callOrder),
  );
  assert.strictEqual(el("apply-status").textContent, "Applied");
  assert.strictEqual(el("nav-shell-yolo-badge").hidden, false);
  assert.strictEqual(el("nav-shell-yolo-badge").textContent, "YOLO");

  // 6. softwake://focus-section "shell" activates Shell, resets scrollTop, focuses heading, highlights card!
  el("panels-scroll").scrollTop = 90;
  el("nav-tab-status").dispatch("click");
  tauriListeners.get("softwake://focus-section")({ payload: "shell" });
  assert.strictEqual(el("panel-shell").hidden, false);
  assert.strictEqual(el("panels-scroll").scrollTop, 0);
  assert.strictEqual(el("heading-shell").focused, true);
  assert.ok(el("card-shell").classList.contains("section-focus-highlight"));
})().catch((err) => {
  console.error(err);
  process.exit(1);
});
"#;

    #[test]
    fn controls_ui_leftnav_apply_bar_and_providers_behavior() {
        let ui_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
        let html_path = ui_dir.join("index.html");
        let js_path = ui_dir.join("app.js");

        match std::process::Command::new("node")
            .arg("-e")
            .arg(CONTROLS_LEFTNAV_HARNESS)
            .arg(&html_path)
            .arg(&js_path)
            .output()
        {
            Ok(output) => {
                assert!(
                    output.status.success(),
                    "Controls UI Node behavior test failed:\nstdout: {}\nstderr: {}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => panic!("failed to spawn node for Controls UI test: {err}"),
        }
    }

    const HUD_PILLS_NARRATION_WINDOW_HARNESS: &str = r#"
const fs = require("fs");
const vm = require("vm");
const assert = require("assert");

const htmlPath = process.argv[1];
const jsPath = process.argv[2];
const html = fs.readFileSync(htmlPath, "utf8");
const js = fs.readFileSync(jsPath, "utf8");

// Verify header button order: #hud-controls -> #hud-minimize -> #hud-maximize -> #hud-hide
const idxControls = html.indexOf('id="hud-controls"');
const idxMinimize = html.indexOf('id="hud-minimize"');
const idxMaximize = html.indexOf('id="hud-maximize"');
const idxHide = html.indexOf('id="hud-hide"');
assert.ok(
  idxControls > 0 && idxControls < idxMinimize && idxMinimize < idxMaximize && idxMaximize < idxHide,
  "header actions order must be controls -> minimize -> maximize -> hide",
);
assert.ok(html.includes('id="hud-resize-grip"'), "missing #hud-resize-grip");
assert.ok(html.includes('id="hud-new-activity"'), "missing #hud-new-activity");
assert.ok(html.includes('id="hud-tool-live"'), "missing #hud-tool-live");

const elements = new Map();
const copiedTexts = [];
const timers = [];

function makeEl(tagOrId) {
  const classes = new Set();
  const attrs = new Map();
  const listeners = new Map();
  let innerHtmlWrites = 0;
  let innerHtmlVal = "";
  const el = {
    id: tagOrId,
    tagName: String(tagOrId).toUpperCase(),
    hidden: false,
    disabled: false,
    textContent: "",
    title: "",
    value: "",
    placeholder: "",
    type: "",
    scrollTop: 0,
    scrollHeight: 0,
    clientHeight: 0,
    offsetWidth: 0,
    children: [],
    parentElement: null,
    style: {},
    dataset: {},
    scrolledIntoView: false,
    get innerHTML() { return innerHtmlVal; },
    set innerHTML(v) { innerHtmlWrites += 1; innerHtmlVal = String(v); },
    get _innerHtmlWrites() { return innerHtmlWrites; },
    get className() { return Array.from(classes).join(" "); },
    set className(v) {
      classes.clear();
      String(v || "").split(/\s+/).filter(Boolean).forEach((c) => classes.add(c));
    },
    classList: {
      add(...xs) { xs.forEach((x) => classes.add(x)); },
      remove(...xs) { xs.forEach((x) => classes.delete(x)); },
      toggle(x, force) {
        if (force === undefined) {
          if (classes.has(x)) classes.delete(x); else classes.add(x);
        } else if (force) { classes.add(x); } else { classes.delete(x); }
      },
      contains(x) { return classes.has(x); },
    },
    setAttribute(k, v) {
      attrs.set(k, String(v));
      if (k === "class") el.className = v;
      if (k === "id") el.id = String(v);
    },
    getAttribute(k) { return attrs.has(k) ? attrs.get(k) : null; },
    addEventListener(type, fn) {
      if (!listeners.has(type)) listeners.set(type, []);
      listeners.get(type).push(fn);
    },
    dispatch(type, eventObj = {}) {
      const fns = listeners.get(type) || [];
      for (const fn of fns) fn(eventObj);
    },
    appendChild(child) {
      child.parentElement = this;
      this.children.push(child);
      return child;
    },
    removeChild(child) {
      const i = this.children.indexOf(child);
      if (i >= 0) {
        this.children.splice(i, 1);
        child.parentElement = null;
      }
      return child;
    },
    scrollIntoView() { this.scrolledIntoView = true; },
    focus() {},
    closest(selector) {
      const want = selector.split(",").map((s) => s.trim().toUpperCase());
      let cur = this;
      while (cur) {
        if (want.includes(cur.tagName)) return cur;
        cur = cur.parentElement;
      }
      return null;
    },
  };
  return el;
}

let mockMaximized = false;
let toggleMaximizeCalls = 0;
const resizeDragDirs = [];
const mockWindow = {
  async toggleMaximize() {
    toggleMaximizeCalls += 1;
    mockMaximized = !mockMaximized;
  },
  async isMaximized() {
    return mockMaximized;
  },
  async startResizeDragging(dir) {
    resizeDragDirs.push(dir);
  },
};

const windowListeners = new Map();
const context = vm.createContext({
  window: {
    __TAURI__: {
      core: null,
      event: null,
      window: { getCurrentWindow: () => mockWindow },
    },
    addEventListener(type, fn) {
      if (!windowListeners.has(type)) windowListeners.set(type, []);
      windowListeners.get(type).push(fn);
    },
  },
  navigator: {
    clipboard: {
      async writeText(t) { copiedTexts.push(t); },
    },
  },
  document: {
    body: { dataset: {} },
    getElementById(id) {
      if (!elements.has(id)) elements.set(id, makeEl(id));
      return elements.get(id);
    },
    createElement(tag) { return makeEl(tag); },
    createElementNS(_ns, tag) { return makeEl(tag); },
  },
  requestAnimationFrame(fn) { fn(); },
  setTimeout(fn, ms) {
    const id = timers.length + 1;
    timers.push({ id, fn, ms, cleared: false, kind: "timeout" });
    return id;
  },
  clearTimeout(id) {
    const t = timers.find((x) => x.id === id);
    if (t) t.cleared = true;
  },
  setInterval(fn, ms) {
    const id = timers.length + 1;
    timers.push({ id, fn, ms, cleared: false, kind: "interval" });
    return id;
  },
  clearInterval(id) {
    const t = timers.find((x) => x.id === id);
    if (t) t.cleared = true;
  },
  Date,
  Math,
  Set,
  Map,
  Array,
  String,
  Number,
  Boolean,
  Object,
  Promise,
  console,
});

vm.runInContext(js, context);

function flushMicrotasks() {
  return new Promise((resolve) => setImmediate(resolve));
}

function findByClass(node, cls) {
  if (node.classList && node.classList.contains(cls)) return node;
  for (const child of node.children || []) {
    const found = findByClass(child, cls);
    if (found) return found;
  }
  return null;
}

function findAllByClass(node, cls, out = []) {
  if (node.classList && node.classList.contains(cls)) out.push(node);
  for (const child of node.children || []) findAllByClass(child, cls, out);
  return out;
}

(async () => {
  const feed = elements.get("hud-feed");
  const newChip = elements.get("hud-new-activity");
  const toolLive = elements.get("hud-tool-live");
  const fullHud = elements.get("full-hud");
  const btnMax = elements.get("hud-maximize");
  const header = elements.get("hud-header");
  const grip = elements.get("hud-resize-grip");

  context.setMode("full");

  // 1. Interim narration bubble separation + single in-place tool pill update + XSS safety
  context.handleDaemonEvent({ event: "assistant_delta", text: "Checking repo status." });
  assert.strictEqual(feed.children.length, 1);
  const preToolBubble = feed.children[0];
  assert.strictEqual(preToolBubble.textContent, "Checking repo status.");

  const xssPayload = "<img src=x onerror=alert(1)>";
  context.handleDaemonEvent({
    event: "tool_execution_started",
    call_id: "call-shell-1",
    tool_name: "run_shell",
    tier: "read_only",
    command_preview: `echo ${xssPayload}`,
    args_detail: `echo ${xssPayload}\n(cwd: /tmp)`,
  });
  assert.strictEqual(feed.children.length, 2, "pill appended below pre-tool bubble");
  const pill = feed.children[1];
  assert.strictEqual(pill.dataset.state, "running");
  assert.strictEqual(pill.dataset.callId, "call-shell-1");
  const head = findByClass(pill, "tool-pill-head");
  const drawer = findByClass(pill, "tp-drawer");
  const preview = findByClass(pill, "tp-preview");
  const meta = findByClass(pill, "tp-meta");
  const labels = findAllByClass(pill, "tp-label");
  const cmdPre = findByClass(pill, "tp-cmd");
  const outPre = findByClass(pill, "tp-out");
  assert.strictEqual(head.getAttribute("aria-expanded"), "false");
  assert.strictEqual(head.getAttribute("aria-controls"), drawer.id);
  assert.strictEqual(drawer.hidden, true);
  assert.strictEqual(labels[0].textContent, "Command");
  assert.strictEqual(preview.hidden, false);
  assert.strictEqual(preview.textContent, `echo ${xssPayload}`);
  assert.strictEqual(meta.textContent, "running");
  assert.strictEqual(toolLive.textContent, "", "tool-live must not announce start or deltas");

  // Finish same call_id updates pill IN-PLACE (still 2 feed children, NOT 3!)
  context.handleDaemonEvent({
    event: "tool_execution_finished",
    call_id: "call-shell-1",
    tool_name: "run_shell",
    ok: true,
    summary: "Shell command exited with code 0",
    output_detail: `exit_code: 0\nstdout:\n${xssPayload}`,
    exit_code: 0,
    duration_ms: 42,
  });
  assert.strictEqual(feed.children.length, 2, "tool finish must update existing pill in place");
  assert.strictEqual(pill.dataset.state, "ok");
  assert.strictEqual(meta.textContent, "exit 0 · 42ms");
  assert.strictEqual(outPre.textContent, `exit_code: 0\nstdout:\n${xssPayload}`);
  assert.strictEqual(outPre.classList.contains("is-empty"), false);
  assert.ok(toolLive.textContent.includes("run_shell finished"), toolLive.textContent);
  // Assert zero innerHTML writes on pill or any descendant!
  function assertNoInnerHtml(node) {
    assert.strictEqual(node._innerHtmlWrites, 0, "tool pill must never use innerHTML");
    for (const c of node.children || []) assertNoInnerHtml(c);
  }
  assertNoInnerHtml(pill);

  // Expand drawer + copy button + never auto-scroll feed to bottom
  feed.scrollHeight = 800;
  feed.clientHeight = 300;
  feed.scrollTop = 100;
  feed.dispatch("scroll");
  head.dispatch("click");
  assert.strictEqual(drawer.hidden, false);
  assert.strictEqual(head.getAttribute("aria-expanded"), "true");
  assert.strictEqual(pill.scrolledIntoView, true);
  assert.strictEqual(feed.scrollTop, 100, "expanding pill must not jump scrollTop to bottom");

  const copyBtns = findAllByClass(pill, "tp-copy");
  assert.strictEqual(copyBtns.length, 2);
  copyBtns[0].dispatch("click");
  assert.strictEqual(copyBtns[0].textContent, "Copied");
  assert.strictEqual(copiedTexts[0], `echo ${xssPayload}\n(cwd: /tmp)`);

  // Collapse drawer
  head.dispatch("click");
  assert.strictEqual(drawer.hidden, true);
  assert.strictEqual(head.getAttribute("aria-expanded"), "false");

  // 2. Sticky scroll when unpinned: new assistant delta does NOT yank scrollTop & shows chip
  context.handleDaemonEvent({ event: "assistant_delta", text: "All green!" });
  assert.strictEqual(feed.children.length, 3, "post-tool reply renders in a fresh bubble below pill");
  assert.strictEqual(preToolBubble.textContent, "Checking repo status.", "pre-tool bubble preserved");
  assert.strictEqual(feed.children[2].textContent, "All green!");
  assert.strictEqual(feed.scrollTop, 100, "unpinned feed must not yank scrollTop");
  assert.strictEqual(newChip.hidden, false, "unpinned feed shows New activity chip");

  // Clicking New activity chip re-pins and hides chip
  newChip.dispatch("click");
  assert.strictEqual(feed.scrollTop, 800);
  assert.strictEqual(newChip.hidden, true);

  // turn_completed updates only the post-tool bubble, never overwriting pre-tool bubble
  context.handleDaemonEvent({ event: "turn_completed", reply: "All green!" });
  assert.strictEqual(preToolBubble.textContent, "Checking repo status.");
  assert.strictEqual(feed.children[2].textContent, "All green!");

  // 3. Unseen call_id finish with failure & empty output: creates finished error pill, stays collapsed
  context.handleDaemonEvent({
    event: "tool_execution_finished",
    call_id: "call-unseen-err",
    tool_name: "orca_status",
    ok: false,
    summary: "failed",
    duration_ms: 1250,
  });
  const errPill = feed.children[feed.children.length - 1];
  assert.strictEqual(errPill.dataset.state, "error");
  assert.strictEqual(findByClass(errPill, "tp-drawer").hidden, true, "failures never auto-expand");
  assert.strictEqual(findByClass(errPill, "tp-meta").textContent, "failed · 1.3s");
  assert.strictEqual(findAllByClass(errPill, "tp-label")[0].textContent, "Arguments");
  const errOut = findByClass(errPill, "tp-out");
  assert.strictEqual(errOut.textContent, "(no output)");
  assert.strictEqual(errOut.classList.contains("is-empty"), true);

  // 4. Maximize / Restore toggle + header double-click + Mini-Bar reset
  btnMax.dispatch("click");
  await flushMicrotasks();
  assert.strictEqual(toggleMaximizeCalls, 1);
  assert.strictEqual(fullHud.classList.contains("is-maximized"), true);
  assert.strictEqual(btnMax.getAttribute("aria-pressed"), "true");
  assert.strictEqual(btnMax.getAttribute("aria-label"), "Restore size");

  // Double-click on header (non-button target) toggles restore
  header.dispatch("dblclick", { target: makeEl("div") });
  await flushMicrotasks();
  assert.strictEqual(toggleMaximizeCalls, 2);
  assert.strictEqual(fullHud.classList.contains("is-maximized"), false);
  assert.strictEqual(btnMax.getAttribute("aria-pressed"), "false");

  // Double-click on button inside header does NOT toggle maximize
  header.dispatch("dblclick", { target: makeEl("button") });
  await flushMicrotasks();
  assert.strictEqual(toggleMaximizeCalls, 2);

  // Maximize then switch to mini mode -> clears .is-maximized
  btnMax.dispatch("click");
  await flushMicrotasks();
  assert.strictEqual(fullHud.classList.contains("is-maximized"), true);
  context.setMode("mini");
  assert.strictEqual(fullHud.classList.contains("is-maximized"), false);

  // 5. Corner resize grip mousedown -> startResizeDragging("SouthEast")
  let prevented = false;
  grip.dispatch("mousedown", { preventDefault() { prevented = true; } });
  assert.strictEqual(prevented, true);
  assert.deepStrictEqual(resizeDragDirs, ["SouthEast"]);
})().catch((err) => {
  console.error(err);
  process.exit(1);
});
"#;

    #[test]
    fn hud_tools_pills_narration_scroll_and_window_controls() {
        let ui_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
        let html_path = ui_dir.join("hud.html");
        let js_path = ui_dir.join("hud.js");

        match std::process::Command::new("node")
            .arg("-e")
            .arg(HUD_PILLS_NARRATION_WINDOW_HARNESS)
            .arg(&html_path)
            .arg(&js_path)
            .output()
        {
            Ok(output) => {
                assert!(
                    output.status.success(),
                    "HUD tool pills / narration / window controls Node test failed:\nstdout: {}\nstderr: {}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => panic!("failed to spawn node for HUD pills test: {err}"),
        }
    }
}
