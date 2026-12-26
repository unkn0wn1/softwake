//! Shared binary resolution and Linux graphical-session environment helpers.
//!
//! When `softwaked` is launched from a `.desktop` entry or `systemd --user`
//! unit, `PATH`, `DBUS_SESSION_BUS_ADDRESS`, and `WAYLAND_DISPLAY` are often
//! stripped or incomplete. This module resolves executables across `PATH` plus
//! standard OS fallback directories and recovers Linux user-session sockets
//! from `XDG_RUNTIME_DIR` without any `unsafe` code.

#[cfg(unix)]
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(unix)]
const STANDARD_UNIX_DIRS: &[&str] = &[
    "/usr/bin",
    "/usr/local/bin",
    "/bin",
    "/snap/bin",
    #[cfg(target_os = "macos")]
    "/opt/homebrew/bin",
];

/// Return `true` iff `path` exists as a regular file and is executable on Unix.
#[must_use]
pub fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Resolve `program` to an absolute or existing executable [`PathBuf`].
///
/// - If `program` contains a path separator (`MAIN_SEPARATOR` or `'/'`), checks
///   that path directly.
/// - Otherwise searches `PATH` first, then standard OS fallback directories
///   (`/usr/bin`, `/usr/local/bin`, `$HOME/.local/bin`, `/bin`, `/snap/bin`,
///   plus `/opt/homebrew/bin` on macOS).
/// - On Windows, appends `PATHEXT` extensions (`.exe`, `.cmd`, `.bat`, `.com`)
///   when `program` has no extension.
#[must_use]
pub fn resolve_binary(program: &str) -> Option<PathBuf> {
    if program.is_empty() {
        return None;
    }

    if program.contains(std::path::MAIN_SEPARATOR) || program.contains('/') {
        let path = Path::new(program);
        return is_executable_file(path).then(|| path.to_path_buf());
    }

    let mut search_dirs: Vec<PathBuf> = Vec::new();
    if let Some(path_var) = std::env::var_os("PATH") {
        search_dirs.extend(std::env::split_paths(&path_var));
    }

    #[cfg(unix)]
    {
        for dir in STANDARD_UNIX_DIRS {
            push_unique_dir(&mut search_dirs, PathBuf::from(dir));
        }
        if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
            push_unique_dir(&mut search_dirs, PathBuf::from(home).join(".local/bin"));
        }
    }

    resolve_binary_in_dirs(program, &search_dirs)
}

#[cfg(unix)]
fn push_unique_dir(dirs: &mut Vec<PathBuf>, candidate: PathBuf) {
    if !dirs.iter().any(|existing| existing == &candidate) {
        dirs.push(candidate);
    }
}

/// Search `dirs` in priority order for an executable matching `program`.
#[must_use]
pub fn resolve_binary_in_dirs(program: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    if program.is_empty() {
        return None;
    }

    if program.contains(std::path::MAIN_SEPARATOR) || program.contains('/') {
        let path = Path::new(program);
        return is_executable_file(path).then(|| path.to_path_buf());
    }

    #[cfg(windows)]
    let extensions = windows_pathext(program);

    for dir in dirs {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let direct = dir.join(program);
        if is_executable_file(&direct) {
            return Some(direct);
        }

        #[cfg(windows)]
        {
            for ext in &extensions {
                let candidate = dir.join(format!("{program}{ext}"));
                if is_executable_file(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }

    None
}

#[cfg(windows)]
fn windows_pathext(program: &str) -> Vec<String> {
    if Path::new(program).extension().is_some() {
        return Vec::new();
    }
    let raw = std::env::var("PATHEXT").unwrap_or_default();
    let mut exts: Vec<String> = raw
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            if s.starts_with('.') {
                s.to_owned()
            } else {
                format!(".{s}")
            }
        })
        .collect();
    if exts.is_empty() {
        exts = vec![
            ".exe".to_owned(),
            ".cmd".to_owned(),
            ".bat".to_owned(),
            ".com".to_owned(),
        ];
    }
    exts
}

/// Resolve the Linux session D-Bus address.
///
/// Returns `DBUS_SESSION_BUS_ADDRESS` if set and non-empty; otherwise on Linux
/// checks `<XDG_RUNTIME_DIR>/bus` and returns `Some("unix:path=<dir>/bus")`.
#[must_use]
pub fn resolve_linux_dbus_address() -> Option<String> {
    if let Ok(addr) = std::env::var("DBUS_SESSION_BUS_ADDRESS")
        && !addr.trim().is_empty()
    {
        return Some(addr);
    }

    #[cfg(target_os = "linux")]
    {
        if let Ok(runtime_dir) = std::env::var("XDG_RUNTIME_DIR") {
            let trimmed = runtime_dir.trim();
            if !trimmed.is_empty() {
                let bus_path = Path::new(trimmed).join("bus");
                if bus_path.exists() {
                    return Some(format!("unix:path={}", bus_path.display()));
                }
            }
        }
    }

    None
}

/// Resolve the active Linux Wayland display socket name.
///
/// Returns `WAYLAND_DISPLAY` if set and non-empty; otherwise on Linux probes
/// `<XDG_RUNTIME_DIR>/wayland-<N>` ONLY when `DISPLAY` is unset OR
/// `XDG_SESSION_TYPE` is `"wayland"` (so pure X11 sessions with a stale
/// `wayland-0` socket are not misclassified as Wayland).
#[must_use]
pub fn resolve_linux_wayland_display() -> Option<String> {
    let wayland_display = std::env::var("WAYLAND_DISPLAY").ok();
    let x11_display = std::env::var("DISPLAY").ok();
    let xdg_session_type = std::env::var("XDG_SESSION_TYPE").ok();

    #[cfg(target_os = "linux")]
    let runtime_dir = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    #[cfg(not(target_os = "linux"))]
    let runtime_dir: Option<PathBuf> = None;

    resolve_linux_wayland_display_from(
        wayland_display.as_deref(),
        x11_display.as_deref(),
        xdg_session_type.as_deref(),
        runtime_dir.as_deref(),
    )
}

/// Pure helper implementing [`resolve_linux_wayland_display`] for deterministic unit testing.
#[must_use]
pub fn resolve_linux_wayland_display_from(
    wayland_display: Option<&str>,
    x11_display: Option<&str>,
    xdg_session_type: Option<&str>,
    xdg_runtime_dir: Option<&Path>,
) -> Option<String> {
    if let Some(display) = wayland_display
        && !display.trim().is_empty()
    {
        return Some(display.to_owned());
    }

    let has_x11 = x11_display.is_some_and(|v| !v.trim().is_empty());
    let session_is_wayland =
        xdg_session_type.is_some_and(|v| v.trim().eq_ignore_ascii_case("wayland"));
    if has_x11 && !session_is_wayland {
        return None;
    }

    let dir = xdg_runtime_dir?;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return None;
    };

    let mut sockets: Vec<(u32, String)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let suffix = name.strip_prefix("wayland-")?;
            let index: u32 = suffix.parse().ok()?;
            Some((index, name))
        })
        .collect();
    sockets.sort_by_key(|(idx, _)| *idx);
    sockets.into_iter().next().map(|(_, name)| name)
}

/// Inject recovered Linux graphical session environment variables
/// (`DBUS_SESSION_BUS_ADDRESS`, `WAYLAND_DISPLAY`) onto `cmd` when unset in the
/// current process environment. No-op on non-Linux platforms.
pub fn apply_linux_session_env(cmd: &mut Command) {
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none_or(|v| v.is_empty())
            && let Some(addr) = resolve_linux_dbus_address()
        {
            cmd.env("DBUS_SESSION_BUS_ADDRESS", addr);
        }
        if std::env::var_os("WAYLAND_DISPLAY").is_none_or(|v| v.is_empty())
            && let Some(display) = resolve_linux_wayland_display()
        {
            cmd.env("WAYLAND_DISPLAY", display);
        }
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = cmd;
    }
}

/// Build an augmented Unix `PATH` value guaranteeing standard directories
/// (`/usr/bin`, `/usr/local/bin`, `$HOME/.local/bin`, `/bin`, `/snap/bin`)
/// are present even under stripped `.desktop` or `systemd --user` environments.
#[cfg(unix)]
#[must_use]
pub fn augmented_unix_path() -> OsString {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if !dir.as_os_str().is_empty() {
                push_unique_dir(&mut dirs, dir);
            }
        }
    }
    for dir in STANDARD_UNIX_DIRS {
        push_unique_dir(&mut dirs, PathBuf::from(dir));
    }
    if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        push_unique_dir(&mut dirs, PathBuf::from(home).join(".local/bin"));
    }
    std::env::join_paths(dirs).unwrap_or_else(|_| OsString::from("/usr/local/bin:/usr/bin:/bin"))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("{prefix}-{}-{seq}", std::process::id()));
            fs::create_dir_all(&dir).expect("create temp test dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn resolve_binary_finds_executables_and_rejects_missing_or_non_executable() {
        let temp = TempDirGuard::new("softwake-bin-resolve");
        let exec_path = temp.path().join("my-tool");
        let non_exec_path = temp.path().join("not-exec");
        fs::write(&exec_path, "#!/bin/sh\necho ok\n").expect("write exec");
        fs::write(&non_exec_path, "plain text").expect("write non-exec");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&exec_path, fs::Permissions::from_mode(0o755)).expect("chmod +x");
            fs::set_permissions(&non_exec_path, fs::Permissions::from_mode(0o644))
                .expect("chmod -x");
        }

        // Direct explicit path lookup
        let explicit = exec_path.to_string_lossy().into_owned();
        assert_eq!(resolve_binary(&explicit), Some(exec_path.clone()));

        // Directory search finds executable
        assert_eq!(
            resolve_binary_in_dirs("my-tool", &[temp.path().to_path_buf()]),
            Some(exec_path)
        );

        // Missing file rejected
        assert_eq!(
            resolve_binary_in_dirs("definitely-missing-tool", &[temp.path().to_path_buf()]),
            None
        );
        assert_eq!(resolve_binary(""), None);

        // On Unix, non-executable regular file is rejected both directly and via search dirs
        #[cfg(unix)]
        {
            let non_exec_str = non_exec_path.to_string_lossy().into_owned();
            assert_eq!(resolve_binary(&non_exec_str), None);
            assert_eq!(
                resolve_binary_in_dirs("not-exec", &[temp.path().to_path_buf()]),
                None
            );
        }
    }

    #[test]
    fn resolve_binary_respects_directory_priority() {
        let first = TempDirGuard::new("softwake-bin-first");
        let second = TempDirGuard::new("softwake-bin-second");
        let p1 = first.path().join("tool");
        let p2 = second.path().join("tool");
        fs::write(&p1, "1").expect("write 1");
        fs::write(&p2, "2").expect("write 2");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&p1, fs::Permissions::from_mode(0o755)).expect("chmod 1");
            fs::set_permissions(&p2, fs::Permissions::from_mode(0o755)).expect("chmod 2");
        }

        let resolved = resolve_binary_in_dirs(
            "tool",
            &[first.path().to_path_buf(), second.path().to_path_buf()],
        );
        assert_eq!(resolved, Some(p1));
    }

    #[test]
    fn resolve_linux_wayland_display_guards_pure_x11_from_stale_wayland_sockets() {
        let runtime = TempDirGuard::new("softwake-wayland-runtime");
        fs::write(runtime.path().join("wayland-0.lock"), "").expect("write lock");
        fs::write(runtime.path().join("wayland-1"), "").expect("write socket 1");

        // 1. Explicit WAYLAND_DISPLAY always wins
        assert_eq!(
            resolve_linux_wayland_display_from(
                Some("wayland-9"),
                Some(":0"),
                Some("x11"),
                Some(runtime.path()),
            ),
            Some("wayland-9".to_owned())
        );

        // 2. Pure X11 session (`DISPLAY` set, `XDG_SESSION_TYPE != wayland`) ignores stale socket
        assert_eq!(
            resolve_linux_wayland_display_from(None, Some(":0"), Some("x11"), Some(runtime.path()),),
            None
        );
        assert_eq!(
            resolve_linux_wayland_display_from(None, Some(":0"), None, Some(runtime.path())),
            None
        );

        // 3. Wayland session (`XDG_SESSION_TYPE=wayland`) probes runtime dir even with XWayland DISPLAY
        assert_eq!(
            resolve_linux_wayland_display_from(
                None,
                Some(":0"),
                Some("wayland"),
                Some(runtime.path()),
            ),
            Some("wayland-1".to_owned())
        );

        // 4. Stripped env (`DISPLAY` unset) probes runtime dir and picks lowest numeric index
        fs::write(runtime.path().join("wayland-0"), "").expect("write socket 0");
        assert_eq!(
            resolve_linux_wayland_display_from(None, None, None, Some(runtime.path())),
            Some("wayland-0".to_owned())
        );
    }
}
