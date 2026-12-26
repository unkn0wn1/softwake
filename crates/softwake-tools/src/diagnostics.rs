//! Read-only diagnostic probes for OS tool backends (`media_control` and
//! `capture_screen`) surfaced in `softwaked doctor`.

use std::path::PathBuf;

use crate::bin_resolve::resolve_binary;
#[cfg(target_os = "linux")]
use crate::bin_resolve::{resolve_linux_dbus_address, resolve_linux_wayland_display};
#[cfg(any(target_os = "linux", test))]
use crate::screen::{LinuxCaptureBackend, select_linux_capture_backends};

/// Resolution result for a single external OS backend binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinaryProbe {
    /// Human-readable backend or binary label.
    pub label: String,
    /// Binary executable name probed.
    pub binary: &'static str,
    /// Resolved executable path if present.
    pub path: Option<PathBuf>,
}

/// Read-only snapshot of OS session environment and resolved backends for
/// `media_control` and `capture_screen`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolBackendsDiagnostic {
    /// Active Linux Wayland display socket name (if detected).
    pub wayland_display: Option<String>,
    /// Active Linux X11 `DISPLAY` value (if set).
    pub x11_display: Option<String>,
    /// Desktop environment identifier (`XDG_CURRENT_DESKTOP`, if set).
    pub desktop: Option<String>,
    /// Whether a Linux session D-Bus address is available.
    pub dbus_available: bool,
    /// Resolved `media_control` backend binaries in preference order.
    pub media_backends: Vec<BinaryProbe>,
    /// Resolved `capture_screen` backend binaries in desktop-aware priority order.
    pub capture_backends: Vec<BinaryProbe>,
    /// Actionable diagnostic warnings (e.g. `grim`-only on GNOME/KDE Wayland).
    pub warnings: Vec<String>,
}

/// Probe OS session metadata and resolved tool backend binaries without
/// spawning any subprocesses.
#[must_use]
pub fn probe_tool_backends() -> ToolBackendsDiagnostic {
    #[cfg(target_os = "linux")]
    {
        let wayland_display = resolve_linux_wayland_display();
        let x11_display = std::env::var("DISPLAY")
            .ok()
            .filter(|v| !v.trim().is_empty());
        let desktop = std::env::var("XDG_CURRENT_DESKTOP")
            .ok()
            .filter(|v| !v.trim().is_empty());
        let dbus_available = resolve_linux_dbus_address().is_some();

        build_linux_diagnostic(
            wayland_display,
            x11_display,
            desktop,
            dbus_available,
            resolve_binary,
        )
    }

    #[cfg(target_os = "macos")]
    {
        let media_backends = vec![BinaryProbe {
            label: "osascript".to_owned(),
            binary: "osascript",
            path: resolve_binary("osascript"),
        }];
        let capture_backends = vec![BinaryProbe {
            label: "screencapture".to_owned(),
            binary: "screencapture",
            path: resolve_binary("screencapture"),
        }];
        let mut warnings = Vec::new();
        if capture_backends.iter().all(|b| b.path.is_none()) {
            warnings.push("screencapture was not found; capture_screen will fail".to_owned());
        }
        ToolBackendsDiagnostic {
            wayland_display: None,
            x11_display: None,
            desktop: None,
            dbus_available: false,
            media_backends,
            capture_backends,
            warnings,
        }
    }

    #[cfg(target_os = "windows")]
    {
        let media_backends = vec![BinaryProbe {
            label: "powershell".to_owned(),
            binary: "powershell",
            path: resolve_binary("powershell"),
        }];
        let capture_backends = vec![
            BinaryProbe {
                label: "powershell".to_owned(),
                binary: "powershell",
                path: resolve_binary("powershell"),
            },
            BinaryProbe {
                label: "pwsh".to_owned(),
                binary: "pwsh",
                path: resolve_binary("pwsh"),
            },
        ];
        let mut warnings = Vec::new();
        if capture_backends.iter().all(|b| b.path.is_none()) {
            warnings.push(
                "neither powershell nor pwsh was found on PATH; capture_screen will fail"
                    .to_owned(),
            );
        }
        ToolBackendsDiagnostic {
            wayland_display: None,
            x11_display: None,
            desktop: None,
            dbus_available: false,
            media_backends,
            capture_backends,
            warnings,
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        ToolBackendsDiagnostic {
            wayland_display: None,
            x11_display: None,
            desktop: None,
            dbus_available: false,
            media_backends: Vec::new(),
            capture_backends: Vec::new(),
            warnings: vec!["tool backend diagnostics are not implemented for this OS".to_owned()],
        }
    }
}

#[cfg(any(target_os = "linux", test))]
fn build_linux_diagnostic<F>(
    wayland_display: Option<String>,
    x11_display: Option<String>,
    desktop: Option<String>,
    dbus_available: bool,
    resolver: F,
) -> ToolBackendsDiagnostic
where
    F: Fn(&str) -> Option<PathBuf>,
{
    let media_backends = ["playerctl", "wpctl", "pactl"]
        .into_iter()
        .map(|bin| BinaryProbe {
            label: bin.to_owned(),
            binary: bin,
            path: resolver(bin),
        })
        .collect::<Vec<_>>();

    let ordered_capture = select_linux_capture_backends(
        wayland_display.as_deref(),
        x11_display.as_deref(),
        desktop.as_deref(),
    );
    let capture_backends = ordered_capture
        .iter()
        .map(|backend| {
            let path = if *backend == LinuxCaptureBackend::Portal {
                dbus_available.then(|| PathBuf::from("session D-Bus"))
            } else {
                resolver(backend.binary_name())
            };
            BinaryProbe {
                label: backend.label().to_owned(),
                binary: backend.binary_name(),
                path,
            }
        })
        .collect::<Vec<_>>();

    let mut warnings = Vec::new();

    if media_backends
        .iter()
        .find(|b| b.binary == "playerctl")
        .is_some_and(|b| b.path.is_none())
    {
        warnings.push(
            "playerctl not found: media_control play/pause/next/previous/stop requires playerctl"
                .to_owned(),
        );
    }

    if !dbus_available {
        warnings.push(
            "D-Bus session bus not detected (DBUS_SESSION_BUS_ADDRESS unset and XDG_RUNTIME_DIR/bus missing); MPRIS media_control and xdg-desktop-portal screenshots require a user D-Bus session"
                .to_owned(),
        );
    }

    if ordered_capture.is_empty() {
        warnings.push(
            "no Linux display detected (WAYLAND_DISPLAY and DISPLAY are unset); capture_screen requires an active Wayland or X11 session"
                .to_owned(),
        );
    } else {
        let has_wayland = wayland_display.is_some();
        let desktop_lower = desktop.as_deref().unwrap_or("").to_ascii_lowercase();
        let is_gnome_or_kde = desktop_lower.contains("gnome")
            || desktop_lower.contains("kde")
            || desktop_lower.contains("plasma");

        let resolved_backends: Vec<LinuxCaptureBackend> = ordered_capture
            .iter()
            .zip(&capture_backends)
            .filter_map(|(backend, probe)| probe.path.as_ref().map(|_| *backend))
            .collect();

        if resolved_backends.is_empty() {
            let names = ordered_capture
                .iter()
                .map(|b| b.label())
                .collect::<Vec<_>>()
                .join(", ");
            warnings.push(format!(
                "no capture_screen backend available (checked: {names})"
            ));
        } else if has_wayland
            && is_gnome_or_kde
            && resolved_backends.as_slice() == [LinuxCaptureBackend::Grim]
        {
            warnings.push(
                "only 'grim' was found on GNOME/KDE Wayland, which does not implement wlr-screencopy; ensure a session D-Bus with xdg-desktop-portal (or 'spectacle' on KDE) is available"
                    .to_owned(),
            );
        }
    }

    ToolBackendsDiagnostic {
        wayland_display,
        x11_display,
        desktop,
        dbus_available,
        media_backends,
        capture_backends,
        warnings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_diagnostic_uses_native_dbus_for_gnome_portal_without_gdbus() {
        let diag = build_linux_diagnostic(
            Some("wayland-0".to_owned()),
            Some(":0".to_owned()),
            Some("ubuntu:GNOME".to_owned()),
            true,
            |bin| {
                // Intentionally omit `gdbus` on PATH: native zbus only needs session D-Bus.
                matches!(bin, "playerctl" | "wpctl")
                    .then(|| PathBuf::from(format!("/usr/bin/{bin}")))
            },
        );

        assert_eq!(diag.capture_backends.len(), 1);
        assert_eq!(
            diag.capture_backends[0].label,
            "xdg-desktop-portal (native D-Bus)"
        );
        assert_eq!(diag.capture_backends[0].binary, "xdg-desktop-portal");
        assert_eq!(
            diag.capture_backends[0].path,
            Some(PathBuf::from("session D-Bus"))
        );
        assert!(
            diag.warnings.is_empty(),
            "unexpected warnings when session D-Bus is available on GNOME Wayland: {:?}",
            diag.warnings
        );
    }

    #[test]
    fn linux_diagnostic_warns_when_dbus_unavailable_on_gnome_wayland() {
        let diag = build_linux_diagnostic(
            Some("wayland-0".to_owned()),
            Some(":0".to_owned()),
            Some("ubuntu:GNOME".to_owned()),
            false,
            |bin| {
                // Even if grim or gdbus existed, GNOME Wayland uses native D-Bus portal only.
                matches!(bin, "playerctl" | "grim" | "gdbus")
                    .then(|| PathBuf::from(format!("/usr/bin/{bin}")))
            },
        );

        assert_eq!(diag.capture_backends.len(), 1);
        assert_eq!(diag.capture_backends[0].path, None);
        assert!(
            diag.warnings
                .iter()
                .any(|w| w.contains("D-Bus session bus not detected")),
            "expected D-Bus warning, got: {:?}",
            diag.warnings
        );
        assert!(
            diag.warnings
                .iter()
                .any(|w| w.contains("no capture_screen backend available")),
            "expected unavailable capture backend warning, got: {:?}",
            diag.warnings
        );
    }
}
