//! Phase 2b on-demand, single-frame `capture_screen` primitive.
//!
//! Hard privacy & safety invariants:
//! - Opt-in via [`ScreenCaptureConfig::screen_capture_enabled`] (default `false`).
//! - Strictly single-frame, on-demand only (zero background thread, zero recording).
//! - Defaults to Tier 2 (`ConfirmRequired`) and checks `ctx.is_awake()`.
//! - Fires the `on_screen_capture` hook immediately before OS capture so the UI
//!   can flash unmistakably.
//! - Uses [`TempFileGuard`] RAII cleanup so zero screenshot files ever remain on disk.
//! - Uses pure-Rust `image` 0.25 (zero Linux C display library dependencies).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::policy::{ToolError, ToolOutput, ToolSpec, ToolTier, sanitize_preview};
use crate::registry::{ExecutionContext, ToolHandler};

/// Default maximum width/height after aspect-preserving downscale.
pub const DEFAULT_MAX_DIMENSION: u32 = 1280;

/// Default JPEG quality (1..=100) for encoded screen captures.
pub const DEFAULT_JPEG_QUALITY: u8 = 80;

/// Default hard payload ceiling (`2 MiB`) for encoded JPEG bytes.
pub const DEFAULT_MAX_ENCODED_BYTES: usize = 2 * 1024 * 1024;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

const fn default_confirm_required() -> ToolTier {
    ToolTier::ConfirmRequired
}

const fn default_max_dimension() -> u32 {
    DEFAULT_MAX_DIMENSION
}

const fn default_jpeg_quality() -> u8 {
    DEFAULT_JPEG_QUALITY
}

const fn default_max_encoded_bytes() -> usize {
    DEFAULT_MAX_ENCODED_BYTES
}

/// Configuration for the on-demand `capture_screen` tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenCaptureConfig {
    /// Explicit opt-in switch (default `false`). When `false`, `capture_screen`
    /// immediately returns [`ToolError::Disabled`] without touching OS capture.
    #[serde(default)]
    pub screen_capture_enabled: bool,
    /// Safety tier for `capture_screen` (default: `confirm_required`).
    #[serde(default = "default_confirm_required")]
    pub tier: ToolTier,
    /// Maximum output width/height in pixels (default: `1280`).
    #[serde(default = "default_max_dimension")]
    pub max_dimension: u32,
    /// Initial JPEG quality 1..=100 (default: `80`).
    #[serde(default = "default_jpeg_quality")]
    pub jpeg_quality: u8,
    /// Maximum encoded JPEG byte budget (default: `2 MiB`).
    #[serde(default = "default_max_encoded_bytes")]
    pub max_encoded_bytes: usize,
}

impl Default for ScreenCaptureConfig {
    fn default() -> Self {
        Self {
            screen_capture_enabled: false,
            tier: default_confirm_required(),
            max_dimension: default_max_dimension(),
            jpeg_quality: default_jpeg_quality(),
            max_encoded_bytes: default_max_encoded_bytes(),
        }
    }
}

/// RAII guard that removes a temporary screenshot file when dropped, even on error.
#[derive(Debug)]
pub struct TempFileGuard {
    path: PathBuf,
}

impl TempFileGuard {
    /// Allocate a unique temporary file path inside `std::env::temp_dir()`.
    #[must_use]
    pub fn new_in_temp(prefix: &str, ext: &str) -> Self {
        let pid = std::process::id();
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let file_name = format!("{prefix}-{pid}-{nanos}-{seq}.{ext}");
        Self {
            path: std::env::temp_dir().join(file_name),
        }
    }

    /// Wrap an existing file path so it is unconditionally deleted on drop.
    #[must_use]
    pub const fn from_path(path: PathBuf) -> Self {
        Self { path }
    }

    /// Return the guarded file path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Mockable single-frame screen capture boundary returning raw PNG or JPEG bytes.
pub trait ScreenCapturer: Send + Sync {
    /// Capture one still frame of the current display as raw PNG or JPEG bytes.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::ExecutionFailed`] if capture fails.
    fn capture_frame(&self) -> Result<Vec<u8>, ToolError>;
}

/// Mockable multimodal vision analyzer boundary.
pub trait VisionAnalyzer: Send + Sync {
    /// Analyze a base64-encoded image (`mime`, e.g. `"image/jpeg"`) against `question`.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::ExecutionFailed`] if the vision model/service fails.
    fn analyze(&self, question: &str, jpeg_b64: &str, mime: &str) -> Result<String, ToolError>;
}

/// Production cross-platform single-frame screen capturer (zero C display libs, zero `sh -c`).
#[derive(Debug, Default, Clone, Copy)]
pub struct OsScreenCapturer;

#[cfg(any(target_os = "linux", target_os = "macos"))]
enum CaptureAttempt {
    Ok(Vec<u8>),
    NotFound,
    Failed(String),
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn run_capture_to_file(
    program: &str,
    args: &[&std::ffi::OsStr],
    out_path: &Path,
) -> CaptureAttempt {
    let output = match Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
    {
        Ok(o) => o,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return CaptureAttempt::NotFound,
        Err(err) => return CaptureAttempt::Failed(format!("failed to spawn '{program}': {err}")),
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return CaptureAttempt::Failed(format!(
            "'{program}' exited with {}: {}",
            output.status.code().unwrap_or(-1),
            sanitize_preview(&stderr, 160)
        ));
    }

    match fs::read(out_path) {
        Ok(bytes) if !bytes.is_empty() => CaptureAttempt::Ok(bytes),
        Ok(_) => CaptureAttempt::Failed(format!("'{program}' produced an empty screenshot file")),
        Err(err) => CaptureAttempt::Failed(format!(
            "'{program}' succeeded but screenshot file could not be read: {err}"
        )),
    }
}

#[cfg(target_os = "linux")]
fn try_wayland_portal_capture() -> CaptureAttempt {
    let output = match Command::new("gdbus")
        .args([
            "call",
            "--session",
            "--dest",
            "org.freedesktop.portal.Desktop",
            "--object-path",
            "/org/freedesktop/portal/desktop",
            "--method",
            "org.freedesktop.portal.Screenshot.Screenshot",
            "",
            "{}",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
    {
        Ok(o) => o,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return CaptureAttempt::NotFound,
        Err(err) => return CaptureAttempt::Failed(format!("failed to spawn 'gdbus': {err}")),
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return CaptureAttempt::Failed(format!(
            "xdg-desktop-portal Screenshot failed: {}",
            sanitize_preview(&stderr, 160)
        ));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    if let Some(file_path) = extract_file_uri_path(&stdout) {
        let guard = TempFileGuard::from_path(file_path);
        match fs::read(guard.path()) {
            Ok(bytes) if !bytes.is_empty() => return CaptureAttempt::Ok(bytes),
            Ok(_) => {
                return CaptureAttempt::Failed(
                    "xdg-desktop-portal produced an empty screenshot".to_owned(),
                );
            }
            Err(err) => {
                return CaptureAttempt::Failed(format!(
                    "failed reading portal screenshot file: {err}"
                ));
            }
        }
    }

    CaptureAttempt::Failed(
        "xdg-desktop-portal returned an asynchronous request handle without an immediate file URI; install grim, spectacle, or gnome-screenshot"
            .to_owned(),
    )
}

#[cfg(target_os = "linux")]
fn extract_file_uri_path(output: &str) -> Option<PathBuf> {
    let start = output.find("file://")?;
    let rest = &output[start + "file://".len()..];
    let end = rest
        .find(['\'', '"', ')', ',', ' ', '\n', '\r'])
        .unwrap_or(rest.len());
    let path_str = &rest[..end];
    if path_str.is_empty() {
        None
    } else {
        Some(PathBuf::from(path_str))
    }
}

#[cfg(target_os = "linux")]
fn capture_linux(path: &Path) -> Result<Vec<u8>, ToolError> {
    use std::ffi::OsStr;

    let path_os = path.as_os_str();
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    let x11 = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
    let mut errors = Vec::new();

    if wayland {
        let candidates: [(&str, Vec<&OsStr>); 3] = [
            ("grim", vec![path_os]),
            (
                "spectacle",
                vec![
                    OsStr::new("-b"),
                    OsStr::new("-n"),
                    OsStr::new("-f"),
                    OsStr::new("-o"),
                    path_os,
                ],
            ),
            ("gnome-screenshot", vec![OsStr::new("-f"), path_os]),
        ];
        for (prog, args) in &candidates {
            match run_capture_to_file(prog, args, path) {
                CaptureAttempt::Ok(bytes) => return Ok(bytes),
                CaptureAttempt::NotFound => errors.push(format!("{prog}: not found")),
                CaptureAttempt::Failed(msg) => errors.push(msg),
            }
        }
        match try_wayland_portal_capture() {
            CaptureAttempt::Ok(bytes) => return Ok(bytes),
            CaptureAttempt::NotFound => errors.push("gdbus: not found".to_owned()),
            CaptureAttempt::Failed(msg) => errors.push(msg),
        }
    }

    if x11 {
        let candidates: [(&str, Vec<&OsStr>); 3] = [
            ("scrot", vec![OsStr::new("-o"), path_os]),
            (
                "import",
                vec![OsStr::new("-window"), OsStr::new("root"), path_os],
            ),
            ("gnome-screenshot", vec![OsStr::new("-f"), path_os]),
        ];
        for (prog, args) in &candidates {
            match run_capture_to_file(prog, args, path) {
                CaptureAttempt::Ok(bytes) => return Ok(bytes),
                CaptureAttempt::NotFound => errors.push(format!("{prog}: not found")),
                CaptureAttempt::Failed(msg) => errors.push(msg),
            }
        }
    }

    if !wayland && !x11 {
        return Err(ToolError::ExecutionFailed(
            "no Linux display detected (neither WAYLAND_DISPLAY nor DISPLAY is set)".to_owned(),
        ));
    }

    Err(ToolError::ExecutionFailed(format!(
        "screen capture failed on Linux: {}",
        errors.join("; ")
    )))
}

#[cfg(target_os = "macos")]
fn capture_macos(path: &Path) -> Result<Vec<u8>, ToolError> {
    use std::ffi::OsStr;

    let args = [
        OsStr::new("-x"),
        OsStr::new("-t"),
        OsStr::new("png"),
        path.as_os_str(),
    ];
    match run_capture_to_file("screencapture", &args, path) {
        CaptureAttempt::Ok(bytes) => Ok(bytes),
        CaptureAttempt::NotFound => Err(ToolError::ExecutionFailed(
            "screencapture utility not found on macOS".to_owned(),
        )),
        CaptureAttempt::Failed(msg) => Err(ToolError::ExecutionFailed(msg)),
    }
}

#[cfg(target_os = "windows")]
const WINDOWS_SCREEN_CAPTURE_PS: &str = "Add-Type -AssemblyName System.Windows.Forms; Add-Type -AssemblyName System.Drawing; $b = [System.Windows.Forms.SystemInformation]::VirtualScreen; $bmp = New-Object System.Drawing.Bitmap($b.Width, $b.Height); $g = [System.Drawing.Graphics]::FromImage($bmp); $g.CopyFromScreen($b.Left, $b.Top, 0, 0, $bmp.Size); $bmp.Save($env:SOFTWAKE_CAPTURE_OUT, [System.Drawing.Imaging.ImageFormat]::Png); $g.Dispose(); $bmp.Dispose()";

#[cfg(target_os = "windows")]
fn capture_windows(path: &Path) -> Result<Vec<u8>, ToolError> {
    let output = Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            WINDOWS_SCREEN_CAPTURE_PS,
        ])
        .env("SOFTWAKE_CAPTURE_OUT", path.as_os_str())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|err| ToolError::ExecutionFailed(format!("failed to spawn powershell: {err}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(ToolError::ExecutionFailed(format!(
            "Windows screen capture failed: {}",
            sanitize_preview(&stderr, 200)
        )));
    }

    let bytes = fs::read(path).map_err(|err| {
        ToolError::ExecutionFailed(format!("failed reading Windows capture file: {err}"))
    })?;
    if bytes.is_empty() {
        return Err(ToolError::ExecutionFailed(
            "Windows screen capture produced an empty image".to_owned(),
        ));
    }
    Ok(bytes)
}

impl ScreenCapturer for OsScreenCapturer {
    fn capture_frame(&self) -> Result<Vec<u8>, ToolError> {
        let guard = TempFileGuard::new_in_temp("softwake-screen", "png");

        #[cfg(target_os = "linux")]
        {
            capture_linux(guard.path())
        }

        #[cfg(target_os = "macos")]
        {
            capture_macos(guard.path())
        }

        #[cfg(target_os = "windows")]
        {
            capture_windows(guard.path())
        }

        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        {
            let _ = guard.path();
            Err(ToolError::ExecutionFailed(
                "screen capture is not supported on this platform".to_owned(),
            ))
        }
    }
}

/// Pure-Rust decode, aspect-preserving downscale (`FilterType::Triangle`), and
/// size-bounded JPEG encode (`<= max_encoded_bytes`) using `image` 0.25.
///
/// Returns `(jpeg_bytes, final_width, final_height)`.
///
/// # Errors
///
/// Returns [`ToolError::ExecutionFailed`] if decoding or JPEG encoding fails,
/// or if the image cannot be reduced within `max_encoded_bytes`.
pub fn encode_capture_jpeg(
    raw_bytes: &[u8],
    max_dimension: u32,
    initial_quality: u8,
    max_encoded_bytes: usize,
) -> Result<(Vec<u8>, u32, u32), ToolError> {
    let max_dim = max_dimension.max(1);
    let mut img = image::load_from_memory(raw_bytes)
        .map_err(|err| ToolError::ExecutionFailed(format!("failed to decode screenshot: {err}")))?;

    if img.width().max(img.height()) > max_dim {
        img = img.resize(max_dim, max_dim, FilterType::Triangle);
    }

    let mut quality = initial_quality.clamp(10, 100);
    let mut current_img = img;

    for _scale_step in 0..4 {
        let rgb = current_img.to_rgb8();
        let (w, h) = (rgb.width(), rgb.height());
        let mut q = quality;
        loop {
            let mut buf = Vec::new();
            let mut encoder = JpegEncoder::new_with_quality(&mut buf, q);
            encoder.encode_image(&rgb).map_err(|err| {
                ToolError::ExecutionFailed(format!("failed to encode JPEG screenshot: {err}"))
            })?;

            if buf.len() <= max_encoded_bytes {
                return Ok((buf, w, h));
            }
            if q <= 20 {
                break;
            }
            q = q.saturating_sub(15).max(20);
        }

        // If still over the byte ceiling at quality 20, scale down by 75% and retry.
        let next_w = (current_img.width() * 3 / 4).max(1);
        let next_h = (current_img.height() * 3 / 4).max(1);
        current_img = current_img.resize(next_w, next_h, FilterType::Triangle);
        quality = 50;
    }

    Err(ToolError::ExecutionFailed(format!(
        "encoded screenshot could not be reduced below {max_encoded_bytes} bytes"
    )))
}

/// On-demand, single-frame `capture_screen` tool.
pub struct CaptureScreenTool {
    config: ScreenCaptureConfig,
    capturer: Arc<dyn ScreenCapturer>,
    analyzer: Arc<dyn VisionAnalyzer>,
    on_screen_capture: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl CaptureScreenTool {
    /// Construct [`CaptureScreenTool`] with configuration, capturer, and vision analyzer.
    #[must_use]
    pub fn new(
        config: ScreenCaptureConfig,
        capturer: Arc<dyn ScreenCapturer>,
        analyzer: Arc<dyn VisionAnalyzer>,
    ) -> Self {
        Self {
            config,
            capturer,
            analyzer,
            on_screen_capture: None,
        }
    }

    /// Attach a callback invoked right before OS capture so the UI can flash an indicator.
    #[must_use]
    pub fn with_on_screen_capture(mut self, hook: Arc<dyn Fn() + Send + Sync>) -> Self {
        self.on_screen_capture = Some(hook);
        self
    }

    fn parse_question(args: &Value) -> Result<String, ToolError> {
        let q = args
            .get("question")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ToolError::InvalidArguments(
                    "missing required non-empty 'question' string".to_owned(),
                )
            })?;
        Ok(q.to_owned())
    }
}

impl ToolHandler for CaptureScreenTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "capture_screen".to_owned(),
            description: "Capture a single on-demand screenshot and answer a question about what is on screen (opt-in, requires confirmation).".to_owned(),
            parameters: json!({
                "type": "object",
                "required": ["question"],
                "properties": {
                    "question": {
                        "type": "string",
                        "description": "What to inspect or answer about the current screen"
                    }
                }
            }),
            tier: self.config.tier,
        }
    }

    fn validate_and_summarize(&self, args: &Value) -> Result<String, ToolError> {
        if !self.config.screen_capture_enabled {
            return Err(ToolError::Disabled(
                "screen capture is disabled in configuration".to_owned(),
            ));
        }
        let question = Self::parse_question(args)?;
        Ok(format!(
            "Capture screen (single frame) to answer: \"{}\"",
            sanitize_preview(&question, 60)
        ))
    }

    fn execute(&self, args: &Value, ctx: &ExecutionContext<'_>) -> Result<ToolOutput, ToolError> {
        if !self.config.screen_capture_enabled {
            return Err(ToolError::Disabled(
                "screen capture is disabled in configuration".to_owned(),
            ));
        }
        if !ctx.is_awake() {
            return Err(ToolError::NotAwake);
        }
        if ctx.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let question = Self::parse_question(args)?;

        // Notify UI unmistakably BEFORE capturing the frame.
        ctx.notify_screen_capture();
        if let Some(hook) = &self.on_screen_capture {
            hook();
        }

        let raw_bytes = self.capturer.capture_frame()?;
        let (jpeg_bytes, width, height) = encode_capture_jpeg(
            &raw_bytes,
            self.config.max_dimension,
            self.config.jpeg_quality,
            self.config.max_encoded_bytes,
        )?;

        if !ctx.is_awake() {
            return Err(ToolError::NotAwake);
        }
        if ctx.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let jpeg_b64 = base64::engine::general_purpose::STANDARD.encode(&jpeg_bytes);
        let answer = self.analyzer.analyze(&question, &jpeg_b64, "image/jpeg")?;
        Ok(ToolOutput::success(
            answer,
            format!("Captured screen ({width}x{height}) and analyzed"),
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;
    use std::thread;
    use std::time::Duration;

    use image::{ImageFormat, Rgb, RgbImage};

    use crate::confirm::ConfirmationHub;
    use crate::registry::ToolRegistry;

    use super::*;

    fn synthetic_png(width: u32, height: u32) -> Vec<u8> {
        let mut img = RgbImage::new(width, height);
        for (x, y, pixel) in img.enumerate_pixels_mut() {
            let r = u8::try_from(x % 256).unwrap_or(0);
            let g = u8::try_from(y % 256).unwrap_or(0);
            let b = u8::try_from((x ^ y) % 256).unwrap_or(0);
            *pixel = Rgb([r, g, b]);
        }
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)
            .expect("encode synthetic PNG");
        bytes
    }

    struct MockCapturer {
        png: Vec<u8>,
        calls: AtomicUsize,
    }

    impl MockCapturer {
        fn new(png: Vec<u8>) -> Self {
            Self {
                png,
                calls: AtomicUsize::new(0),
            }
        }
    }

    impl ScreenCapturer for MockCapturer {
        fn capture_frame(&self) -> Result<Vec<u8>, ToolError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.png.clone())
        }
    }

    struct MockAnalyzer {
        received: Mutex<Vec<(String, String, String)>>,
    }

    impl MockAnalyzer {
        fn new() -> Self {
            Self {
                received: Mutex::new(Vec::new()),
            }
        }
    }

    impl VisionAnalyzer for MockAnalyzer {
        fn analyze(&self, question: &str, jpeg_b64: &str, mime: &str) -> Result<String, ToolError> {
            self.received.lock().expect("lock").push((
                question.to_owned(),
                jpeg_b64.to_owned(),
                mime.to_owned(),
            ));
            Ok("Detected a compiler error on line 42.".to_owned())
        }
    }

    #[test]
    fn capture_screen_refused_when_disabled_without_touching_capturer() {
        let capturer = Arc::new(MockCapturer::new(Vec::new()));
        let analyzer = Arc::new(MockAnalyzer::new());
        let flash_count = Arc::new(AtomicUsize::new(0));
        let flash_clone = Arc::clone(&flash_count);

        let tool = CaptureScreenTool::new(
            ScreenCaptureConfig::default(), // screen_capture_enabled == false
            capturer.clone(),
            analyzer.clone(),
        )
        .with_on_screen_capture(Arc::new(move || {
            flash_clone.fetch_add(1, Ordering::SeqCst);
        }));

        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(tool));

        let hub = ConfirmationHub::new();
        let ctx = ExecutionContext::new(&|| true, &|| false, &hub);

        let err = registry
            .execute(
                "cap-disabled",
                "capture_screen",
                r#"{"question":"What is on my screen?"}"#,
                &ctx,
            )
            .expect_err("disabled capture_screen must fail");
        assert!(matches!(err, ToolError::Disabled(_)));
        assert_eq!(capturer.calls.load(Ordering::SeqCst), 0);
        assert_eq!(flash_count.load(Ordering::SeqCst), 0);
        assert!(analyzer.received.lock().expect("lock").is_empty());
        assert!(!hub.has_pending());
    }

    #[test]
    fn capture_screen_downscales_2560x1440_png_flashes_and_analyzes() {
        let png_2560 = synthetic_png(2560, 1440);
        let capturer = Arc::new(MockCapturer::new(png_2560));
        let analyzer = Arc::new(MockAnalyzer::new());
        let tool_flash = Arc::new(AtomicUsize::new(0));
        let ctx_flash = Arc::new(AtomicUsize::new(0));

        let tool_flash_clone = Arc::clone(&tool_flash);
        let config = ScreenCaptureConfig {
            screen_capture_enabled: true,
            ..ScreenCaptureConfig::default()
        };
        let tool = CaptureScreenTool::new(config, capturer.clone(), analyzer.clone())
            .with_on_screen_capture(Arc::new(move || {
                tool_flash_clone.fetch_add(1, Ordering::SeqCst);
            }));

        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(tool));

        let hub = Arc::new(ConfirmationHub::new());
        let hub_bg = Arc::clone(&hub);
        let approve_t = thread::spawn(move || {
            while !hub_bg.has_pending() {
                thread::sleep(Duration::from_millis(5));
            }
            assert!(hub_bg.resolve("cap-ok", true));
        });

        let ctx_flash_clone = Arc::clone(&ctx_flash);
        let hook = move || {
            ctx_flash_clone.fetch_add(1, Ordering::SeqCst);
        };
        let ctx = ExecutionContext::new(&|| true, &|| false, &hub)
            .with_confirm_timeout(Duration::from_secs(2))
            .with_screen_capture_hook(&hook);

        let out = registry
            .execute(
                "cap-ok",
                "capture_screen",
                r#"{"question":"What is this error on my screen?"}"#,
                &ctx,
            )
            .expect("approved screen capture succeeds");
        approve_t.join().expect("join");

        assert!(out.ok);
        assert_eq!(out.content, "Detected a compiler error on line 42.");
        assert_eq!(capturer.calls.load(Ordering::SeqCst), 1);
        assert_eq!(tool_flash.load(Ordering::SeqCst), 1);
        assert_eq!(ctx_flash.load(Ordering::SeqCst), 1);

        let calls = analyzer.received.lock().expect("lock");
        assert_eq!(calls.len(), 1);
        let (question, jpeg_b64, mime) = &calls[0];
        assert_eq!(question, "What is this error on my screen?");
        assert_eq!(mime, "image/jpeg");

        let jpeg_bytes = base64::engine::general_purpose::STANDARD
            .decode(jpeg_b64)
            .expect("valid base64");
        assert!(jpeg_bytes.len() <= DEFAULT_MAX_ENCODED_BYTES);
        assert_eq!(&jpeg_bytes[..2], &[0xFF, 0xD8]); // JPEG SOI marker

        let decoded = image::load_from_memory(&jpeg_bytes).expect("decode JPEG");
        assert_eq!(decoded.width(), 1280);
        assert_eq!(decoded.height(), 720);
    }

    #[test]
    fn temp_file_guard_cleans_up_on_success_and_error() {
        // Success scope
        let path_ok = {
            let guard = TempFileGuard::new_in_temp("softwake-test-ok", "png");
            fs::write(guard.path(), b"fake-png").expect("write temp file");
            assert!(guard.path().exists());
            guard.path().to_path_buf()
        };
        assert!(!path_ok.exists());

        // Error scope (early return via Result)
        let captured_path;
        let res: Result<(), &'static str> = {
            let guard = TempFileGuard::new_in_temp("softwake-test-err", "png");
            fs::write(guard.path(), b"fake-png").expect("write temp file");
            captured_path = guard.path().to_path_buf();
            assert!(captured_path.exists());
            Err("simulated capture error")
        };
        assert!(res.is_err());
        assert!(!captured_path.exists());
    }
}
