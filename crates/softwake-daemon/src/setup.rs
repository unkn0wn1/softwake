//! Local asset readiness checks and one-command `softwaked setup` downloader.
//!
//! Uses the canonical manifests from `softwake-wake::models` and
//! `softwake-voice::models` so `softwaked setup`, `softwaked doctor`,
//! `GetSetupStatus`, and runtime loaders always agree on paths and filenames.

use std::fs;
use std::path::{Path, PathBuf};

use softwake_ipc::{ModelCheckStatus, SetupStatus};
use softwake_soul::{SoulDir, SoulStatus};
use softwake_voice::models::{
    KOKORO_EN_V0_19, KOKORO_MULTI_LANG_V1_0, MOONSHINE_BASE_EN, MOONSHINE_TINY_EN,
    ModelKind as VoiceModelKind, ModelSpec as VoiceModelSpec, PARAKEET_TDT_0_6B_INT8,
    QWEN2_5_3B_INSTRUCT_Q4_K_M, QWEN3_4B_Q4_K_M, SMART_TURN_V3_2_CPU,
};
use softwake_voice::{ORT_REQUIRED_VERSION, managed_ort_dylib_path};
use softwake_wake::{KWS_ZIPFORMER_MODEL, SILERO_VAD_MODEL, softwake_data_dir};

const DEFAULT_SOUL_MD: &str = include_str!("../../../soul/soul.md");
const DEFAULT_USER_MD: &str = include_str!("../../../soul/user.md");
const DEFAULT_RULES_MD: &str = include_str!("../../../soul/rules.md");
const DEFAULT_GLOSSARY_MD: &str = include_str!("../../../soul/glossary.md");

/// Default local OpenAI-compatible LLM base URL (`llama-server`).
pub const DEFAULT_LLM_URL: &str = "http://127.0.0.1:8080";

/// Local STT model choice for `softwaked setup`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SttChoice {
    /// Moonshine Tiny EN int8 (~120 MiB, fastest CPU default).
    #[default]
    MoonshineTiny,
    /// Moonshine Base EN int8 (~220 MiB, higher accuracy).
    MoonshineBase,
    /// NVIDIA Parakeet TDT 0.6B v2 int8 (~660 MiB, SOTA English accuracy).
    ParakeetTdt,
}

impl SttChoice {
    /// Resolve the canonical [`VoiceModelSpec`] for this choice.
    #[must_use]
    pub const fn model_spec(self) -> &'static VoiceModelSpec {
        match self {
            Self::MoonshineTiny => &MOONSHINE_TINY_EN,
            Self::MoonshineBase => &MOONSHINE_BASE_EN,
            Self::ParakeetTdt => &PARAKEET_TDT_0_6B_INT8,
        }
    }
}

/// Options controlling `softwaked setup`.
#[derive(Debug, Clone)]
pub struct SetupOptions {
    /// Root directory for local models (`<data_dir>/vad`, `kws`, `turn`, `asr`, `tts`, `llm`).
    pub data_dir: PathBuf,
    /// Soul pack directory (`soul.md`, `user.md`, `rules.md`, `glossary.md`).
    pub soul_dir: SoulDir,
    /// Configured local LLM endpoint URL.
    pub llm_endpoint: String,
    /// Preferred STT model to install.
    pub stt: SttChoice,
    /// Whether to also download the recommended ~1.95 GiB Qwen2.5-3B-Instruct GGUF.
    pub include_llm: bool,
    /// Print planned actions and manual download commands without touching network/files.
    pub dry_run: bool,
}

impl SetupOptions {
    /// Construct default options using XDG / `AppData` paths.
    #[must_use]
    pub fn with_defaults(soul_dir: SoulDir) -> Self {
        Self {
            data_dir: softwake_data_dir(),
            soul_dir,
            llm_endpoint: DEFAULT_LLM_URL.to_owned(),
            stt: SttChoice::default(),
            include_llm: false,
            dry_run: false,
        }
    }
}

/// Extraction strategy for a downloadable setup asset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssetArchiveFormat {
    /// Direct single-file download (no decompression).
    RawFile,
    /// `.tar.bz2` archive stripped of its single top-level directory.
    TarBz2StripTop,
    /// `.tgz` archive extracting a single shared library to `target_dir/<dest_filename>`.
    TgzSingleLib {
        /// Archive member suffix to match (e.g. `"lib/libonnxruntime.so.1.22.0"`).
        member_suffix: &'static str,
        /// Destination filename inside `target_dir` (e.g. `"libonnxruntime.so"`).
        dest_filename: &'static str,
    },
    /// `.zip` archive extracting a single shared library to `target_dir/<dest_filename>`.
    ZipSingleLib {
        /// Archive member suffix to match (e.g. `"lib/onnxruntime.dll"`).
        member_suffix: &'static str,
        /// Destination filename inside `target_dir` (e.g. `"onnxruntime.dll"`).
        dest_filename: &'static str,
    },
}

/// Platform-specific Microsoft ONNX Runtime v1.22.0 archive metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OrtArchiveSpec {
    /// Official Microsoft GitHub Release URL.
    pub url: &'static str,
    /// Archive filename.
    pub archive_filename: &'static str,
    /// Extraction strategy for the shared library.
    pub format: AssetArchiveFormat,
}

/// Resolve the official Microsoft ONNX Runtime v1.22.0 archive for `(os, arch)`.
#[must_use]
pub fn ort_archive_for_target(os: &str, arch: &str) -> Option<OrtArchiveSpec> {
    match (os, arch) {
        ("linux", "x86_64") => Some(OrtArchiveSpec {
            url: "https://github.com/microsoft/onnxruntime/releases/download/v1.22.0/onnxruntime-linux-x64-1.22.0.tgz",
            archive_filename: "onnxruntime-linux-x64-1.22.0.tgz",
            format: AssetArchiveFormat::TgzSingleLib {
                member_suffix: "lib/libonnxruntime.so.1.22.0",
                dest_filename: "libonnxruntime.so",
            },
        }),
        ("linux", "aarch64") => Some(OrtArchiveSpec {
            url: "https://github.com/microsoft/onnxruntime/releases/download/v1.22.0/onnxruntime-linux-aarch64-1.22.0.tgz",
            archive_filename: "onnxruntime-linux-aarch64-1.22.0.tgz",
            format: AssetArchiveFormat::TgzSingleLib {
                member_suffix: "lib/libonnxruntime.so.1.22.0",
                dest_filename: "libonnxruntime.so",
            },
        }),
        ("macos", "aarch64") => Some(OrtArchiveSpec {
            url: "https://github.com/microsoft/onnxruntime/releases/download/v1.22.0/onnxruntime-osx-arm64-1.22.0.tgz",
            archive_filename: "onnxruntime-osx-arm64-1.22.0.tgz",
            format: AssetArchiveFormat::TgzSingleLib {
                member_suffix: "lib/libonnxruntime.1.22.0.dylib",
                dest_filename: "libonnxruntime.dylib",
            },
        }),
        ("macos", "x86_64") => Some(OrtArchiveSpec {
            url: "https://github.com/microsoft/onnxruntime/releases/download/v1.22.0/onnxruntime-osx-x86_64-1.22.0.tgz",
            archive_filename: "onnxruntime-osx-x86_64-1.22.0.tgz",
            format: AssetArchiveFormat::TgzSingleLib {
                member_suffix: "lib/libonnxruntime.1.22.0.dylib",
                dest_filename: "libonnxruntime.dylib",
            },
        }),
        ("windows", "x86_64") => Some(OrtArchiveSpec {
            url: "https://github.com/microsoft/onnxruntime/releases/download/v1.22.0/onnxruntime-win-x64-1.22.0.zip",
            archive_filename: "onnxruntime-win-x64-1.22.0.zip",
            format: AssetArchiveFormat::ZipSingleLib {
                member_suffix: "lib/onnxruntime.dll",
                dest_filename: "onnxruntime.dll",
            },
        }),
        ("windows", "aarch64") => Some(OrtArchiveSpec {
            url: "https://github.com/microsoft/onnxruntime/releases/download/v1.22.0/onnxruntime-win-arm64-1.22.0.zip",
            archive_filename: "onnxruntime-win-arm64-1.22.0.zip",
            format: AssetArchiveFormat::ZipSingleLib {
                member_suffix: "lib/onnxruntime.dll",
                dest_filename: "onnxruntime.dll",
            },
        }),
        _ => None,
    }
}

/// Downloadable asset descriptor unifying `softwake-wake` and `softwake-voice` manifests.
#[derive(Debug, Clone)]
pub struct PlannedAsset {
    /// Stable model identifier.
    pub id: String,
    /// Human-readable display name.
    pub name: String,
    /// Pipeline stage label.
    pub stage: String,
    /// Target directory on disk.
    pub target_dir: PathBuf,
    /// Upstream HTTPS download URL.
    pub download_url: String,
    /// Filename of the downloaded archive or single model file.
    pub filename: String,
    /// Whether this asset is already installed on disk.
    pub installed: bool,
    /// Whether this asset is a `.tar.bz2` archive requiring extraction.
    pub is_tar_bz2: bool,
    /// Archive / extraction format for this asset.
    pub archive_format: AssetArchiveFormat,
}

/// Outcome returned by [`run_setup`].
#[derive(Debug, Clone)]
pub struct SetupReport {
    /// Newly created default soul files (empty if all 4 already existed or `--dry-run`).
    pub soul_files_created: Vec<PathBuf>,
    /// Models already present before setup ran.
    pub already_installed: Vec<String>,
    /// Models downloaded and installed during this run.
    pub downloaded: Vec<String>,
    /// Models still missing (e.g. `--dry-run` or built without `setup-download`).
    pub manual_assets: Vec<PlannedAsset>,
    /// Post-setup readiness snapshot.
    pub status: SetupStatus,
}

/// Errors produced by `softwaked setup`.
#[derive(Debug, thiserror::Error)]
pub enum SetupError {
    /// Filesystem I/O failure while creating directories, soul files, or weights.
    #[error("i/o error at {}: {source}", path.display())]
    Io {
        /// Offending path.
        path: PathBuf,
        /// Underlying OS error.
        #[source]
        source: std::io::Error,
    },
    /// HTTP download or archive extraction failure.
    #[error("failed to install {model}: {detail}")]
    Download {
        /// Model identifier.
        model: String,
        /// Failure detail.
        detail: String,
    },
}

/// Resolve the stage base directory under a root `data_dir`.
#[must_use]
pub fn voice_stage_dir(data_dir: &Path, kind: VoiceModelKind) -> PathBuf {
    let sub = match kind {
        VoiceModelKind::TurnDetector => "turn",
        VoiceModelKind::Stt => "asr",
        VoiceModelKind::Llm => "llm",
        VoiceModelKind::Tts => "tts",
    };
    data_dir.join(sub)
}

/// Resolve a `softwake-voice` model's target directory under `data_dir`.
#[must_use]
pub fn voice_model_target_dir(data_dir: &Path, spec: &VoiceModelSpec) -> PathBuf {
    let base = voice_stage_dir(data_dir, spec.kind);
    spec.target_dir_under(&base)
}

/// Find the first installed STT model under `data_dir`, preferring Moonshine Tiny,
/// then Moonshine Base, then Parakeet TDT.
#[must_use]
pub fn detect_installed_stt(data_dir: &Path) -> Option<(&'static VoiceModelSpec, PathBuf)> {
    for spec in [
        &MOONSHINE_TINY_EN,
        &MOONSHINE_BASE_EN,
        &PARAKEET_TDT_0_6B_INT8,
    ] {
        let dir = voice_model_target_dir(data_dir, spec);
        if spec.is_installed_in(&dir) {
            return Some((spec, dir));
        }
    }
    None
}

/// Find the first installed Kokoro TTS model under `data_dir`.
#[must_use]
pub fn detect_installed_tts(data_dir: &Path) -> Option<(&'static VoiceModelSpec, PathBuf)> {
    for spec in [&KOKORO_EN_V0_19, &KOKORO_MULTI_LANG_V1_0] {
        let dir = voice_model_target_dir(data_dir, spec);
        if spec.is_installed_in(&dir) {
            return Some((spec, dir));
        }
    }
    None
}

/// Find the first installed local GGUF model under `<data_dir>/llm`.
#[must_use]
pub fn detect_installed_gguf(data_dir: &Path) -> Option<PathBuf> {
    for spec in [&QWEN2_5_3B_INSTRUCT_Q4_K_M, &QWEN3_4B_Q4_K_M] {
        let dir = voice_model_target_dir(data_dir, spec);
        if let Some(first) = spec.files.first() {
            let candidate = dir.join(first.relative_path);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    // Also accept any user-placed `.gguf` file under `<data_dir>/llm/`.
    let llm_dir = voice_stage_dir(data_dir, VoiceModelKind::Llm);
    if let Ok(entries) = fs::read_dir(&llm_dir) {
        let mut found: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension()
                        .and_then(|ext| ext.to_str())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("gguf"))
            })
            .collect();
        found.sort();
        if let Some(path) = found.into_iter().next() {
            return Some(path);
        }
    }
    None
}

/// Inspect soul pack and local Phase-1 models without touching the network.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn check_setup_status(soul_dir: &SoulDir, data_dir: &Path, llm_endpoint: &str) -> SetupStatus {
    let soul_result = soul_dir.load();
    let soul_status = SoulStatus::from_result(&soul_result);

    let mut models = Vec::new();
    let mut missing_required = Vec::new();

    // 1. Silero VAD v5
    let vad_dir = SILERO_VAD_MODEL.install_dir(data_dir);
    let vad_missing: Vec<String> = SILERO_VAD_MODEL
        .missing_files(data_dir)
        .into_iter()
        .map(str::to_owned)
        .collect();
    let vad_ok = vad_missing.is_empty();
    if !vad_ok {
        missing_required.push(SILERO_VAD_MODEL.name.to_owned());
    }
    models.push(ModelCheckStatus {
        id: SILERO_VAD_MODEL.id.to_owned(),
        name: SILERO_VAD_MODEL.name.to_owned(),
        stage: "vad".to_owned(),
        installed: vad_ok,
        path: vad_dir.display().to_string(),
        missing_files: vad_missing,
    });

    // 2. Zipformer KWS
    let kws_dir = KWS_ZIPFORMER_MODEL.install_dir(data_dir);
    let kws_missing: Vec<String> = KWS_ZIPFORMER_MODEL
        .missing_files(data_dir)
        .into_iter()
        .map(str::to_owned)
        .collect();
    let kws_ok = kws_missing.is_empty();
    if !kws_ok {
        missing_required.push(KWS_ZIPFORMER_MODEL.name.to_owned());
    }
    models.push(ModelCheckStatus {
        id: KWS_ZIPFORMER_MODEL.id.to_owned(),
        name: KWS_ZIPFORMER_MODEL.name.to_owned(),
        stage: "kws".to_owned(),
        installed: kws_ok,
        path: kws_dir.display().to_string(),
        missing_files: kws_missing,
    });

    // 3. Smart Turn v3.2 (optional accelerator; VadSilenceTurnDetector works as fallback)
    let turn_dir = voice_model_target_dir(data_dir, &SMART_TURN_V3_2_CPU);
    let turn_missing: Vec<String> = SMART_TURN_V3_2_CPU
        .missing_required_files(&turn_dir)
        .into_iter()
        .map(str::to_owned)
        .collect();
    models.push(ModelCheckStatus {
        id: SMART_TURN_V3_2_CPU.id.to_owned(),
        name: SMART_TURN_V3_2_CPU.display_name.to_owned(),
        stage: "turn".to_owned(),
        installed: turn_missing.is_empty(),
        path: turn_dir.display().to_string(),
        missing_files: turn_missing,
    });

    // 4. Local STT (accept Moonshine Tiny, Moonshine Base, or Parakeet TDT)
    let stt_check = if let Some((spec, dir)) = detect_installed_stt(data_dir) {
        ModelCheckStatus {
            id: spec.id.to_owned(),
            name: spec.display_name.to_owned(),
            stage: "stt".to_owned(),
            installed: true,
            path: dir.display().to_string(),
            missing_files: Vec::new(),
        }
    } else {
        let dir = voice_model_target_dir(data_dir, &MOONSHINE_TINY_EN);
        missing_required.push(MOONSHINE_TINY_EN.display_name.to_owned());
        ModelCheckStatus {
            id: MOONSHINE_TINY_EN.id.to_owned(),
            name: MOONSHINE_TINY_EN.display_name.to_owned(),
            stage: "stt".to_owned(),
            installed: false,
            path: dir.display().to_string(),
            missing_files: MOONSHINE_TINY_EN
                .missing_required_files(&dir)
                .into_iter()
                .map(str::to_owned)
                .collect(),
        }
    };
    models.push(stt_check);

    // 5. Local TTS (accept Kokoro EN or Multi-Lang)
    let tts_check = if let Some((spec, dir)) = detect_installed_tts(data_dir) {
        ModelCheckStatus {
            id: spec.id.to_owned(),
            name: spec.display_name.to_owned(),
            stage: "tts".to_owned(),
            installed: true,
            path: dir.display().to_string(),
            missing_files: Vec::new(),
        }
    } else {
        let dir = voice_model_target_dir(data_dir, &KOKORO_EN_V0_19);
        missing_required.push(KOKORO_EN_V0_19.display_name.to_owned());
        ModelCheckStatus {
            id: KOKORO_EN_V0_19.id.to_owned(),
            name: KOKORO_EN_V0_19.display_name.to_owned(),
            stage: "tts".to_owned(),
            installed: false,
            path: dir.display().to_string(),
            missing_files: KOKORO_EN_V0_19
                .missing_required_files(&dir)
                .into_iter()
                .map(str::to_owned)
                .collect(),
        }
    };
    models.push(tts_check);

    // 6. Local GGUF LLM (optional when using external Ollama / OpenVINO / llama-server)
    let llm_dir = voice_model_target_dir(data_dir, &QWEN2_5_3B_INSTRUCT_Q4_K_M);
    let gguf = detect_installed_gguf(data_dir);
    models.push(ModelCheckStatus {
        id: QWEN2_5_3B_INSTRUCT_Q4_K_M.id.to_owned(),
        name: QWEN2_5_3B_INSTRUCT_Q4_K_M.display_name.to_owned(),
        stage: "llm".to_owned(),
        installed: gguf.is_some(),
        path: gguf.as_ref().map_or_else(
            || llm_dir.display().to_string(),
            |p| p.display().to_string(),
        ),
        missing_files: if gguf.is_some() {
            Vec::new()
        } else {
            QWEN2_5_3B_INSTRUCT_Q4_K_M
                .missing_required_files(&llm_dir)
                .into_iter()
                .map(str::to_owned)
                .collect()
        },
    });

    let ready = soul_status.is_valid() && missing_required.is_empty();
    SetupStatus {
        ready,
        soul_ready: soul_status.is_valid(),
        soul_reason: soul_status.reason().map(str::to_owned),
        data_dir: data_dir.display().to_string(),
        soul_dir: soul_dir.path().display().to_string(),
        models,
        missing_models: missing_required,
        llm_endpoint: llm_endpoint.to_owned(),
    }
}

/// Create any missing files of the default four-file soul pack without overwriting
/// existing user files.
///
/// # Errors
///
/// Returns [`SetupError::Io`] if the directory or files cannot be created.
pub fn ensure_default_soul_pack(soul_dir: &SoulDir) -> Result<Vec<PathBuf>, SetupError> {
    let dir = soul_dir.path();
    fs::create_dir_all(dir).map_err(|source| SetupError::Io {
        path: dir.to_path_buf(),
        source,
    })?;

    let paths = soul_dir.paths();
    let templates = [
        (paths.soul(), DEFAULT_SOUL_MD),
        (paths.user(), DEFAULT_USER_MD),
        (paths.rules(), DEFAULT_RULES_MD),
        (paths.glossary(), DEFAULT_GLOSSARY_MD),
    ];

    let mut created = Vec::new();
    for (path, content) in templates {
        if !path.exists() {
            fs::write(path, content).map_err(|source| SetupError::Io {
                path: path.to_path_buf(),
                source,
            })?;
            created.push(path.to_path_buf());
        }
    }
    Ok(created)
}

/// Build the ordered list of assets targeted by [`run_setup`].
#[must_use]
pub fn plan_assets(options: &SetupOptions) -> Vec<PlannedAsset> {
    let data = &options.data_dir;
    let mut assets = vec![
        PlannedAsset {
            id: SILERO_VAD_MODEL.id.to_owned(),
            name: SILERO_VAD_MODEL.name.to_owned(),
            stage: "vad".to_owned(),
            target_dir: SILERO_VAD_MODEL.install_dir(data),
            download_url: SILERO_VAD_MODEL.download_url.to_owned(),
            filename: SILERO_VAD_MODEL.archive_filename.to_owned(),
            installed: SILERO_VAD_MODEL.is_installed(data),
            is_tar_bz2: false,
            archive_format: AssetArchiveFormat::RawFile,
        },
        PlannedAsset {
            id: KWS_ZIPFORMER_MODEL.id.to_owned(),
            name: KWS_ZIPFORMER_MODEL.name.to_owned(),
            stage: "kws".to_owned(),
            target_dir: KWS_ZIPFORMER_MODEL.install_dir(data),
            download_url: KWS_ZIPFORMER_MODEL.download_url.to_owned(),
            filename: KWS_ZIPFORMER_MODEL.archive_filename.to_owned(),
            installed: KWS_ZIPFORMER_MODEL.is_installed(data),
            is_tar_bz2: true,
            archive_format: AssetArchiveFormat::TarBz2StripTop,
        },
        plan_voice_asset(data, &SMART_TURN_V3_2_CPU, "turn"),
    ];

    if let Some(ort_spec) = ort_archive_for_target(std::env::consts::OS, std::env::consts::ARCH) {
        let managed_path = managed_ort_dylib_path(data);
        assets.push(PlannedAsset {
            id: format!("onnxruntime-{ORT_REQUIRED_VERSION}"),
            name: format!("ONNX Runtime v{ORT_REQUIRED_VERSION} (Smart Turn)"),
            stage: "ort".to_owned(),
            target_dir: data.join("lib"),
            download_url: ort_spec.url.to_owned(),
            filename: ort_spec.archive_filename.to_owned(),
            installed: managed_path.is_file(),
            is_tar_bz2: false,
            archive_format: ort_spec.format,
        });
    }

    assets.push(plan_voice_asset(data, options.stt.model_spec(), "stt"));
    assets.push(plan_voice_asset(data, &KOKORO_EN_V0_19, "tts"));

    if options.include_llm {
        assets.push(plan_voice_asset(data, &QWEN2_5_3B_INSTRUCT_Q4_K_M, "llm"));
    }

    assets
}

fn plan_voice_asset(data_dir: &Path, spec: &VoiceModelSpec, stage: &str) -> PlannedAsset {
    let target_dir = voice_model_target_dir(data_dir, spec);
    let is_tar_bz2 = spec.download_url.ends_with(".tar.bz2");
    let filename = if is_tar_bz2 {
        spec.download_url
            .rsplit('/')
            .next()
            .unwrap_or("model.tar.bz2")
            .to_owned()
    } else {
        spec.files
            .first()
            .map_or_else(|| "model.bin".to_owned(), |f| f.relative_path.to_owned())
    };
    PlannedAsset {
        id: spec.id.to_owned(),
        name: spec.display_name.to_owned(),
        stage: stage.to_owned(),
        installed: spec.is_installed_in(&target_dir),
        target_dir,
        download_url: spec.download_url.to_owned(),
        filename,
        is_tar_bz2,
        archive_format: if is_tar_bz2 {
            AssetArchiveFormat::TarBz2StripTop
        } else {
            AssetArchiveFormat::RawFile
        },
    }
}

/// Run `softwaked setup`: seed missing soul files and download/print missing models.
///
/// # Errors
///
/// Returns [`SetupError`] if creating soul files or downloading/extracting a model fails.
pub fn run_setup(options: &SetupOptions) -> Result<SetupReport, SetupError> {
    let soul_files_created = if options.dry_run {
        Vec::new()
    } else {
        ensure_default_soul_pack(&options.soul_dir)?
    };

    let planned = plan_assets(options);
    let mut already_installed = Vec::new();
    #[cfg_attr(not(feature = "setup-download"), allow(unused_mut))]
    let mut downloaded = Vec::new();
    let mut manual_assets = Vec::new();

    for asset in planned {
        if asset.installed {
            already_installed.push(asset.id);
            continue;
        }
        if options.dry_run {
            manual_assets.push(asset);
            continue;
        }

        #[cfg(feature = "setup-download")]
        {
            download_and_install(&asset)?;
            downloaded.push(asset.id);
        }

        #[cfg(not(feature = "setup-download"))]
        {
            manual_assets.push(asset);
        }
    }

    let status = check_setup_status(&options.soul_dir, &options.data_dir, &options.llm_endpoint);
    Ok(SetupReport {
        soul_files_created,
        already_installed,
        downloaded,
        manual_assets,
        status,
    })
}

/// Format a human-readable summary of [`SetupReport`] including manual `curl` and
/// PowerShell download commands for any remaining assets.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn format_setup_report(report: &SetupReport, dry_run: bool) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let mode = if dry_run { " (dry-run)" } else { "" };
    let _ = writeln!(out, "Softwake Phase-1 Setup{mode}");
    let _ = writeln!(out, "  Data dir : {}", report.status.data_dir);
    let _ = writeln!(out, "  Soul dir : {}", report.status.soul_dir);

    if !report.soul_files_created.is_empty() {
        let _ = writeln!(out, "  Created default soul files:");
        for path in &report.soul_files_created {
            let _ = writeln!(out, "    + {}", path.display());
        }
    } else if report.status.soul_ready {
        let _ = writeln!(out, "  Soul pack: valid");
    } else {
        let _ = writeln!(
            out,
            "  Soul pack: missing ({})",
            report.status.soul_reason.as_deref().unwrap_or("incomplete")
        );
    }

    if !report.already_installed.is_empty() {
        let _ = writeln!(
            out,
            "  Already installed: {}",
            report.already_installed.join(", ")
        );
    }
    if !report.downloaded.is_empty() {
        let _ = writeln!(out, "  Downloaded now   : {}", report.downloaded.join(", "));
    }

    if !report.manual_assets.is_empty() {
        let _ = writeln!(out);
        if cfg!(not(feature = "setup-download")) && !dry_run {
            let _ = writeln!(
                out,
                "Note: this binary was built without `--features setup-download` (or `local-full`)."
            );
            let _ = writeln!(
                out,
                "Rebuild with `--features local-full` or fetch the missing assets manually:"
            );
        } else {
            let _ = writeln!(out, "Planned / manual download commands:");
        }
        for asset in &report.manual_assets {
            let _ = writeln!(
                out,
                "\n  [{}] {} -> {}",
                asset.stage,
                asset.name,
                asset.target_dir.display()
            );
            match asset.archive_format {
                AssetArchiveFormat::TarBz2StripTop => {
                    let _ = writeln!(
                        out,
                        "    # Linux/macOS:\n    mkdir -p \"{dir}\" && curl -fL \"{url}\" | tar -xjf - --strip-components=1 -C \"{dir}\"",
                        dir = asset.target_dir.display(),
                        url = asset.download_url,
                    );
                    let _ = writeln!(
                        out,
                        "    # Windows PowerShell:\n    New-Item -ItemType Directory -Force \"{dir}\" | Out-Null; Invoke-WebRequest -Uri \"{url}\" -OutFile \"$env:TEMP\\{file}\"; tar -xjf \"$env:TEMP\\{file}\" --strip-components=1 -C \"{dir}\"",
                        dir = asset.target_dir.display(),
                        url = asset.download_url,
                        file = asset.filename,
                    );
                }
                AssetArchiveFormat::TgzSingleLib {
                    member_suffix,
                    dest_filename,
                } => {
                    let target_file = asset.target_dir.join(dest_filename);
                    let _ = writeln!(
                        out,
                        "    # Linux/macOS:\n    mkdir -p \"{dir}\" && curl -fL \"{url}\" | tar -xzO --wildcards \"*/{member_suffix}\" > \"{dest}\"",
                        dir = asset.target_dir.display(),
                        url = asset.download_url,
                        dest = target_file.display(),
                    );
                }
                AssetArchiveFormat::ZipSingleLib {
                    member_suffix,
                    dest_filename,
                } => {
                    let target_file = asset.target_dir.join(dest_filename);
                    let _ = writeln!(
                        out,
                        "    # Windows PowerShell:\n    New-Item -ItemType Directory -Force \"{dir}\" | Out-Null; Invoke-WebRequest -Uri \"{url}\" -OutFile \"$env:TEMP\\{file}\"; Expand-Archive -Force \"$env:TEMP\\{file}\" \"$env:TEMP\\ort-extract\"; Copy-Item \"$env:TEMP\\ort-extract\\*\\{member}\" \"{dest}\"",
                        dir = asset.target_dir.display(),
                        url = asset.download_url,
                        file = asset.filename,
                        member = member_suffix.replace('/', "\\"),
                        dest = target_file.display(),
                    );
                }
                AssetArchiveFormat::RawFile => {
                    let target_file = asset.target_dir.join(&asset.filename);
                    let _ = writeln!(
                        out,
                        "    # Linux/macOS:\n    mkdir -p \"{dir}\" && curl -fL \"{url}\" -o \"{file}\"",
                        dir = asset.target_dir.display(),
                        url = asset.download_url,
                        file = target_file.display(),
                    );
                    let _ = writeln!(
                        out,
                        "    # Windows PowerShell:\n    New-Item -ItemType Directory -Force \"{dir}\" | Out-Null; Invoke-WebRequest -Uri \"{url}\" -OutFile \"{file}\"",
                        dir = asset.target_dir.display(),
                        url = asset.download_url,
                        file = target_file.display(),
                    );
                }
            }
        }
    }

    let _ = writeln!(out);
    if report.status.ready {
        let _ = writeln!(
            out,
            "Setup ready! Run `softwaked doctor` to check audio devices and llama-server."
        );
    } else {
        let _ = writeln!(
            out,
            "Remaining required items: {}",
            if report.status.missing_models.is_empty() {
                "soul pack".to_owned()
            } else {
                report.status.missing_models.join(", ")
            }
        );
    }
    out
}

#[cfg(feature = "setup-download")]
fn download_and_install(asset: &PlannedAsset) -> Result<(), SetupError> {
    use std::io::{self, Write};
    use std::time::Duration;

    fs::create_dir_all(&asset.target_dir).map_err(|source| SetupError::Io {
        path: asset.target_dir.clone(),
        source,
    })?;

    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(120))
        .build();

    eprintln!("softwaked setup: downloading {} ...", asset.name);
    let resp = agent
        .get(&asset.download_url)
        .call()
        .map_err(|err| SetupError::Download {
            model: asset.id.clone(),
            detail: err.to_string(),
        })?;

    let part_path = asset.target_dir.join(format!("{}.part", asset.filename));
    {
        let mut reader = resp.into_reader();
        let mut out = fs::File::create(&part_path).map_err(|source| SetupError::Io {
            path: part_path.clone(),
            source,
        })?;
        io::copy(&mut reader, &mut out).map_err(|source| SetupError::Io {
            path: part_path.clone(),
            source,
        })?;
        out.flush().map_err(|source| SetupError::Io {
            path: part_path.clone(),
            source,
        })?;
    }

    match asset.archive_format {
        AssetArchiveFormat::TarBz2StripTop => {
            let extract_res = extract_tar_bz2_strip_top(&part_path, &asset.target_dir);
            let _ = fs::remove_file(&part_path);
            extract_res.map_err(|detail| SetupError::Download {
                model: asset.id.clone(),
                detail,
            })?;
        }
        AssetArchiveFormat::TgzSingleLib {
            member_suffix,
            dest_filename,
        } => {
            let final_path = asset.target_dir.join(dest_filename);
            let extract_res = extract_tgz_single_file(&part_path, member_suffix, &final_path);
            let _ = fs::remove_file(&part_path);
            extract_res.map_err(|detail| SetupError::Download {
                model: asset.id.clone(),
                detail,
            })?;
        }
        AssetArchiveFormat::ZipSingleLib {
            member_suffix,
            dest_filename,
        } => {
            let final_path = asset.target_dir.join(dest_filename);
            let extract_res = extract_zip_single_file(&part_path, member_suffix, &final_path);
            let _ = fs::remove_file(&part_path);
            extract_res.map_err(|detail| SetupError::Download {
                model: asset.id.clone(),
                detail,
            })?;
        }
        AssetArchiveFormat::RawFile => {
            let final_path = asset.target_dir.join(&asset.filename);
            fs::rename(&part_path, &final_path).map_err(|source| SetupError::Io {
                path: final_path,
                source,
            })?;
        }
    }
    eprintln!(
        "softwaked setup: installed {} -> {}",
        asset.name,
        asset.target_dir.display()
    );
    Ok(())
}

#[cfg(feature = "setup-download")]
fn extract_tgz_single_file(
    archive_path: &Path,
    member_suffix: &str,
    dest_path: &Path,
) -> Result<(), String> {
    let file = fs::File::open(archive_path).map_err(|e| format!("open tgz archive: {e}"))?;
    let decoder = flate2::read::GzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);

    let entries = archive
        .entries()
        .map_err(|e| format!("read tgz entries: {e}"))?;
    for entry_res in entries {
        let mut entry = entry_res.map_err(|e| format!("tgz entry: {e}"))?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let rel = entry
            .path()
            .map_err(|e| format!("tgz entry path: {e}"))?
            .to_string_lossy()
            .replace('\\', "/");
        if rel.ends_with(member_suffix) {
            let tmp_path = dest_path.with_extension("tmp");
            if let Some(parent) = dest_path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
            }
            let _ = fs::remove_file(&tmp_path);
            entry
                .unpack(&tmp_path)
                .map_err(|e| format!("unpack {}: {e}", tmp_path.display()))?;
            fs::rename(&tmp_path, dest_path)
                .map_err(|e| format!("install {}: {e}", dest_path.display()))?;
            return Ok(());
        }
    }
    Err(format!(
        "expected member `*{member_suffix}` not found in {}",
        archive_path.display()
    ))
}

#[cfg(feature = "setup-download")]
fn extract_zip_single_file(
    archive_path: &Path,
    member_suffix: &str,
    dest_path: &Path,
) -> Result<(), String> {
    use std::io::{self, Write};

    let file = fs::File::open(archive_path).map_err(|e| format!("open zip archive: {e}"))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("read zip archive: {e}"))?;

    for idx in 0..archive.len() {
        let mut entry = archive
            .by_index(idx)
            .map_err(|e| format!("zip entry {idx}: {e}"))?;
        if entry.is_dir() {
            continue;
        }
        let normalized = entry.name().replace('\\', "/");
        if normalized.ends_with(member_suffix) {
            let tmp_path = dest_path.with_extension("tmp");
            if let Some(parent) = dest_path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
            }
            {
                let mut out = fs::File::create(&tmp_path)
                    .map_err(|e| format!("create {}: {e}", tmp_path.display()))?;
                io::copy(&mut entry, &mut out)
                    .map_err(|e| format!("extract {}: {e}", tmp_path.display()))?;
                out.flush()
                    .map_err(|e| format!("flush {}: {e}", tmp_path.display()))?;
            }
            fs::rename(&tmp_path, dest_path)
                .map_err(|e| format!("install {}: {e}", dest_path.display()))?;
            return Ok(());
        }
    }
    Err(format!(
        "expected member `*{member_suffix}` not found in {}",
        archive_path.display()
    ))
}

#[cfg(feature = "setup-download")]
fn extract_tar_bz2_strip_top(archive_path: &Path, dest_dir: &Path) -> Result<(), String> {
    use std::path::Component;

    let file = fs::File::open(archive_path).map_err(|e| format!("open archive: {e}"))?;
    let decoder = bzip2::read::BzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);

    let entries = archive
        .entries()
        .map_err(|e| format!("read tar entries: {e}"))?;
    for entry_res in entries {
        let mut entry = entry_res.map_err(|e| format!("tar entry: {e}"))?;
        let rel = entry
            .path()
            .map_err(|e| format!("tar entry path: {e}"))?
            .into_owned();

        // Strip single top-level archive folder and reject path traversal components.
        let mut components = rel.components();
        let _top = components.next();
        let mut stripped = PathBuf::new();
        for comp in components {
            match comp {
                Component::Normal(part) => stripped.push(part),
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(format!("unsafe archive path: {}", rel.display()));
                }
            }
        }
        if stripped.as_os_str().is_empty() {
            continue;
        }
        let target = dest_dir.join(&stripped);
        if entry.header().entry_type().is_dir() {
            fs::create_dir_all(&target).map_err(|e| format!("mkdir {}: {e}", target.display()))?;
        } else if entry.header().entry_type().is_file() {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
            }
            entry
                .unpack(&target)
                .map_err(|e| format!("unpack {}: {e}", target.display()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use softwake_soul::SoulDir;

    use super::{
        AssetArchiveFormat, DEFAULT_LLM_URL, SetupOptions, SttChoice, check_setup_status,
        ensure_default_soul_pack, format_setup_report, ort_archive_for_target, run_setup,
    };

    fn temp_dir(tag: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("softwake-setup-{tag}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    #[test]
    fn ensure_default_soul_pack_creates_valid_pack_without_clobbering_existing_files() {
        let root = temp_dir("soul");
        let soul_dir = SoulDir::new(root.join("soul"));
        fs::create_dir_all(soul_dir.path()).expect("dir");
        fs::write(soul_dir.paths().soul(), "Custom persona.\n").expect("custom soul");

        let created = ensure_default_soul_pack(&soul_dir).expect("seed soul");
        assert_eq!(created.len(), 3);
        let pack = soul_dir.load().expect("seeded pack must validate");
        assert_eq!(pack.identity(), "Custom persona.\n");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn ort_archive_selects_official_v1_22_0_release_per_target() {
        let linux_x64 = ort_archive_for_target("linux", "x86_64").expect("linux x64");
        assert_eq!(
            linux_x64.url,
            "https://github.com/microsoft/onnxruntime/releases/download/v1.22.0/onnxruntime-linux-x64-1.22.0.tgz"
        );
        assert_eq!(
            linux_x64.format,
            AssetArchiveFormat::TgzSingleLib {
                member_suffix: "lib/libonnxruntime.so.1.22.0",
                dest_filename: "libonnxruntime.so",
            }
        );

        let linux_arm = ort_archive_for_target("linux", "aarch64").expect("linux aarch64");
        assert!(
            linux_arm
                .url
                .ends_with("onnxruntime-linux-aarch64-1.22.0.tgz")
        );

        let mac_arm = ort_archive_for_target("macos", "aarch64").expect("macos arm64");
        assert!(mac_arm.url.ends_with("onnxruntime-osx-arm64-1.22.0.tgz"));
        assert_eq!(
            mac_arm.format,
            AssetArchiveFormat::TgzSingleLib {
                member_suffix: "lib/libonnxruntime.1.22.0.dylib",
                dest_filename: "libonnxruntime.dylib",
            }
        );

        let mac_x64 = ort_archive_for_target("macos", "x86_64").expect("macos x64");
        assert!(mac_x64.url.ends_with("onnxruntime-osx-x86_64-1.22.0.tgz"));

        let win_x64 = ort_archive_for_target("windows", "x86_64").expect("win x64");
        assert!(win_x64.url.ends_with("onnxruntime-win-x64-1.22.0.zip"));
        assert_eq!(
            win_x64.format,
            AssetArchiveFormat::ZipSingleLib {
                member_suffix: "lib/onnxruntime.dll",
                dest_filename: "onnxruntime.dll",
            }
        );

        let win_arm = ort_archive_for_target("windows", "aarch64").expect("win arm64");
        assert!(win_arm.url.ends_with("onnxruntime-win-arm64-1.22.0.zip"));

        assert!(ort_archive_for_target("freebsd", "riscv64").is_none());
    }

    #[test]
    fn dry_run_setup_reports_missing_models_and_manual_commands() {
        let root = temp_dir("dry");
        let opts = SetupOptions {
            data_dir: root.join("data"),
            soul_dir: SoulDir::new(root.join("soul")),
            llm_endpoint: DEFAULT_LLM_URL.to_owned(),
            stt: SttChoice::MoonshineTiny,
            include_llm: true,
            dry_run: true,
        };
        let report = run_setup(&opts).expect("dry run");
        assert!(!report.status.ready);
        let expected_assets =
            if ort_archive_for_target(std::env::consts::OS, std::env::consts::ARCH).is_some() {
                7
            } else {
                6
            };
        assert_eq!(report.manual_assets.len(), expected_assets);
        let text = format_setup_report(&report, true);
        assert!(text.contains("silero_vad.onnx"));
        assert!(text.contains("Invoke-WebRequest"));
        assert!(text.contains("Qwen2.5-3B-Instruct-Q4_K_M.gguf"));
        if ort_archive_for_target(std::env::consts::OS, std::env::consts::ARCH).is_some() {
            assert!(text.contains("ONNX Runtime v1.22.0"));
            assert!(text.contains("microsoft/onnxruntime/releases/download/v1.22.0/"));
        }

        let status = check_setup_status(&opts.soul_dir, &opts.data_dir, DEFAULT_LLM_URL);
        assert!(!status.ready);
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(feature = "setup-download")]
    #[test]
    fn extract_tgz_and_zip_single_lib_extracts_nested_ort_binary() {
        use std::io::Write;

        let root = temp_dir("ort-extract");

        // 1. Build a minimal .tgz matching Microsoft's Linux ORT archive layout.
        let tgz_path = root.join("ort.tgz");
        {
            let file = fs::File::create(&tgz_path).expect("create tgz");
            let enc = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
            let mut builder = tar::Builder::new(enc);
            let payload = b"ELF-mock-ort-1.22.0";
            let mut header = tar::Header::new_gnu();
            header.set_size(payload.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder
                .append_data(
                    &mut header,
                    "onnxruntime-linux-x64-1.22.0/lib/libonnxruntime.so.1.22.0",
                    &payload[..],
                )
                .expect("append tgz");
            builder
                .into_inner()
                .expect("finish tar")
                .finish()
                .expect("finish gz");
        }
        let so_dest = root.join("lib").join("libonnxruntime.so");
        super::extract_tgz_single_file(&tgz_path, "lib/libonnxruntime.so.1.22.0", &so_dest)
            .expect("extract tgz");
        assert_eq!(fs::read(&so_dest).expect("read so"), b"ELF-mock-ort-1.22.0");

        // 2. Build a minimal .zip matching Microsoft's Windows ORT archive layout.
        let zip_path = root.join("ort.zip");
        {
            let file = fs::File::create(&zip_path).expect("create zip");
            let mut writer = zip::ZipWriter::new(file);
            let options = zip::write::SimpleFileOptions::default();
            writer
                .start_file("onnxruntime-win-x64-1.22.0/lib/onnxruntime.dll", options)
                .expect("start zip file");
            writer.write_all(b"MZ-mock-ort-1.22.0").expect("write zip");
            writer.finish().expect("finish zip");
        }
        let dll_dest = root.join("lib").join("onnxruntime.dll");
        super::extract_zip_single_file(&zip_path, "lib/onnxruntime.dll", &dll_dest)
            .expect("extract zip");
        assert_eq!(
            fs::read(&dll_dest).expect("read dll"),
            b"MZ-mock-ort-1.22.0"
        );

        let _ = fs::remove_dir_all(&root);
    }
}
