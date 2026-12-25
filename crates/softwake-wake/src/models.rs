//! Versioned model manifest metadata and XDG/app-data path resolution.
//!
//! Defines the exact filenames, relative directories, and upstream artifact
//! identifiers expected by `softwake-wake` so `softwaked setup` (PR 5) installs
//! weights to the same paths without hardcoding duplicated strings.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Subdirectory under the OS data root holding Softwake local assets.
pub const SOFTWAKE_DATA_SUBDIR: &str = "softwake";

/// Relative subdirectory under [`softwake_data_dir`] for VAD weights.
pub const VAD_RELATIVE_DIR: &str = "vad";

/// Relative subdirectory under [`softwake_data_dir`] for KWS weights.
pub const KWS_RELATIVE_DIR: &str = "kws";

/// Expected ONNX filename for Silero VAD v5.
pub const SILERO_VAD_FILENAME: &str = "silero_vad.onnx";

/// Expected Zipformer `GigaSpeech` 3.3M int8 encoder filename.
pub const KWS_ENCODER_FILENAME: &str = "encoder-epoch-12-avg-2-chunk-16-left-64.int8.onnx";

/// Expected Zipformer `GigaSpeech` 3.3M int8 decoder filename.
pub const KWS_DECODER_FILENAME: &str = "decoder-epoch-12-avg-2-chunk-16-left-64.int8.onnx";

/// Expected Zipformer `GigaSpeech` 3.3M int8 joiner filename.
pub const KWS_JOINER_FILENAME: &str = "joiner-epoch-12-avg-2-chunk-16-left-64.int8.onnx";

/// Expected BPE token table filename for the Zipformer KWS model.
pub const KWS_TOKENS_FILENAME: &str = "tokens.txt";

/// Optional `SentencePiece` Unigram model filename shipped in the Zipformer KWS archive.
pub const KWS_BPE_MODEL_FILENAME: &str = "bpe.model";

/// Versioned metadata describing one local Sleep Gate model asset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelSpec {
    /// Stable machine identifier (e.g. `"silero-vad-v5"`).
    pub id: &'static str,
    /// Human-readable display name.
    pub name: &'static str,
    /// Release or model version tag.
    pub version: &'static str,
    /// Relative directory under [`softwake_data_dir`].
    pub relative_dir: &'static str,
    /// Upstream archive or single-file artifact filename.
    pub archive_filename: &'static str,
    /// Canonical download URL for offline setup.
    pub download_url: &'static str,
    /// Required files inside `relative_dir` once installed.
    pub expected_files: &'static [&'static str],
}

impl ModelSpec {
    /// Resolve this model's installation directory under `app_data_dir`.
    #[must_use]
    pub fn install_dir(&self, app_data_dir: &Path) -> PathBuf {
        app_data_dir.join(self.relative_dir)
    }

    /// Resolve this model's default installation directory under [`softwake_data_dir`].
    #[must_use]
    pub fn default_install_dir(&self) -> PathBuf {
        self.install_dir(&softwake_data_dir())
    }

    /// Resolve all expected file paths under `app_data_dir`.
    #[must_use]
    pub fn expected_paths(&self, app_data_dir: &Path) -> Vec<PathBuf> {
        let dir = self.install_dir(app_data_dir);
        self.expected_files
            .iter()
            .map(|name| dir.join(name))
            .collect()
    }

    /// List filenames from [`Self::expected_files`] that are not present on disk.
    #[must_use]
    pub fn missing_files(&self, app_data_dir: &Path) -> Vec<&'static str> {
        let dir = self.install_dir(app_data_dir);
        self.expected_files
            .iter()
            .copied()
            .filter(|name| !dir.join(name).is_file())
            .collect()
    }

    /// Return `true` when every file in [`Self::expected_files`] exists on disk.
    #[must_use]
    pub fn is_installed(&self, app_data_dir: &Path) -> bool {
        self.missing_files(app_data_dir).is_empty()
    }
}

/// Default Silero VAD v5 ONNX model manifest.
pub const SILERO_VAD_MODEL: ModelSpec = ModelSpec {
    id: "silero-vad-v5",
    name: "Silero VAD v5",
    version: "v5",
    relative_dir: VAD_RELATIVE_DIR,
    archive_filename: SILERO_VAD_FILENAME,
    download_url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/silero_vad.onnx",
    expected_files: &[SILERO_VAD_FILENAME],
};

/// Default Zipformer `GigaSpeech` 3.3M int8 KWS model manifest.
pub const KWS_ZIPFORMER_MODEL: ModelSpec = ModelSpec {
    id: "kws-zipformer-gigaspeech-3.3m",
    name: "Zipformer GigaSpeech 3.3M int8 KWS",
    version: "2024-01-01",
    relative_dir: KWS_RELATIVE_DIR,
    archive_filename: "sherpa-onnx-kws-zipformer-gigaspeech-3.3M-2024-01-01.tar.bz2",
    download_url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/kws-models/sherpa-onnx-kws-zipformer-gigaspeech-3.3M-2024-01-01.tar.bz2",
    expected_files: &[
        KWS_ENCODER_FILENAME,
        KWS_DECODER_FILENAME,
        KWS_JOINER_FILENAME,
        KWS_TOKENS_FILENAME,
    ],
};

/// Ordered list of all models required by the always-on Sleep Gate.
pub const SLEEP_GATE_MODELS: &[ModelSpec] = &[SILERO_VAD_MODEL, KWS_ZIPFORMER_MODEL];

/// Resolve Softwake's root local data directory.
///
/// Prefers `XDG_DATA_HOME`, then `LOCALAPPDATA` (Windows), then
/// `$HOME/.local/share`, appending `softwake`.
#[must_use]
pub fn softwake_data_dir() -> PathBuf {
    softwake_data_dir_from(
        std::env::var_os("XDG_DATA_HOME"),
        std::env::var_os("LOCALAPPDATA"),
        std::env::var_os("HOME"),
    )
}

/// Deterministic helper for [`softwake_data_dir`] testable without mutating env vars.
#[must_use]
pub fn softwake_data_dir_from(
    xdg_data_home: Option<OsString>,
    local_app_data: Option<OsString>,
    home: Option<OsString>,
) -> PathBuf {
    let base = if let Some(xdg) = xdg_data_home.filter(|v| !v.is_empty()) {
        PathBuf::from(xdg)
    } else if let Some(local) = local_app_data.filter(|v| !v.is_empty()) {
        PathBuf::from(local)
    } else if let Some(home) = home.filter(|v| !v.is_empty()) {
        PathBuf::from(home).join(".local").join("share")
    } else {
        PathBuf::from(".local").join("share")
    };
    base.join(SOFTWAKE_DATA_SUBDIR)
}

/// Default directory for Silero VAD weights (`<data>/softwake/vad`).
#[must_use]
pub fn silero_vad_model_dir() -> PathBuf {
    SILERO_VAD_MODEL.default_install_dir()
}

/// Default ONNX file path for Silero VAD v5 (`<data>/softwake/vad/silero_vad.onnx`).
#[must_use]
pub fn silero_vad_model_path() -> PathBuf {
    silero_vad_model_dir().join(SILERO_VAD_FILENAME)
}

/// Default directory for Zipformer KWS weights (`<data>/softwake/kws`).
#[must_use]
pub fn kws_model_dir() -> PathBuf {
    KWS_ZIPFORMER_MODEL.default_install_dir()
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};

    use super::{
        KWS_DECODER_FILENAME, KWS_ENCODER_FILENAME, KWS_JOINER_FILENAME, KWS_TOKENS_FILENAME,
        KWS_ZIPFORMER_MODEL, SILERO_VAD_FILENAME, SILERO_VAD_MODEL, SLEEP_GATE_MODELS,
        softwake_data_dir_from,
    };

    #[test]
    fn data_dir_resolution_follows_xdg_then_localappdata_then_home() {
        assert_eq!(
            softwake_data_dir_from(
                Some(OsString::from("/xdg")),
                Some(OsString::from("/local")),
                Some(OsString::from("/home/u")),
            ),
            PathBuf::from("/xdg/softwake")
        );
        assert_eq!(
            softwake_data_dir_from(
                Some(OsString::new()),
                Some(OsString::from("/local")),
                Some(OsString::from("/home/u")),
            ),
            PathBuf::from("/local/softwake")
        );
        assert_eq!(
            softwake_data_dir_from(None, None, Some(OsString::from("/home/u"))),
            PathBuf::from("/home/u/.local/share/softwake")
        );
        assert_eq!(
            softwake_data_dir_from(None, None, None),
            PathBuf::from(".local/share/softwake")
        );
    }

    #[test]
    fn manifest_entries_have_expected_paths_and_files() {
        assert_eq!(SLEEP_GATE_MODELS.len(), 2);
        let root = Path::new("/data/softwake");

        assert_eq!(SILERO_VAD_MODEL.id, "silero-vad-v5");
        assert_eq!(SILERO_VAD_MODEL.install_dir(root), root.join("vad"));
        assert_eq!(
            SILERO_VAD_MODEL.expected_paths(root),
            vec![root.join("vad").join(SILERO_VAD_FILENAME)]
        );

        assert_eq!(KWS_ZIPFORMER_MODEL.id, "kws-zipformer-gigaspeech-3.3m");
        assert_eq!(KWS_ZIPFORMER_MODEL.install_dir(root), root.join("kws"));
        assert_eq!(
            KWS_ZIPFORMER_MODEL.expected_paths(root),
            vec![
                root.join("kws").join(KWS_ENCODER_FILENAME),
                root.join("kws").join(KWS_DECODER_FILENAME),
                root.join("kws").join(KWS_JOINER_FILENAME),
                root.join("kws").join(KWS_TOKENS_FILENAME),
            ]
        );
        assert!(!KWS_ZIPFORMER_MODEL.is_installed(Path::new("/nonexistent/softwake")));
        assert_eq!(
            KWS_ZIPFORMER_MODEL
                .missing_files(Path::new("/nonexistent/softwake"))
                .len(),
            4
        );
    }
}
