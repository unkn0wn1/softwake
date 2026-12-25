//! Canonical Phase-1 local voice model manifest.
//!
//! Single source of truth consumed by PR 5 (`softwaked setup`) and local voice
//! loaders for Smart Turn v3.2, Moonshine / Parakeet STT, Kokoro-82M TTS, and
//! consumer Vulkan/Metal/CPU GGUF LLMs (including Intel Arc laptops).

use std::path::{Path, PathBuf};

use crate::xdg::{asr_model_dir, llm_model_dir, tts_model_dir, turn_model_dir};

/// Pipeline stage that consumes a local model asset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModelKind {
    /// End-of-turn detector (Pipecat Smart Turn v3.2).
    TurnDetector,
    /// Speech-to-text model (Moonshine / Parakeet TDT).
    Stt,
    /// Local GGUF language model for `llama-server`.
    Llm,
    /// Local text-to-speech model (Kokoro-82M).
    Tts,
}

/// One expected file or directory inside a model's installation directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelFile {
    /// Relative path inside the model's subdirectory.
    pub relative_path: &'static str,
    /// Whether this asset must exist for the model to be considered installed.
    pub required: bool,
}

/// Metadata describing one downloadable Phase-1 local model pack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelSpec {
    /// Stable CLI/config identifier (e.g. `"moonshine-tiny-en"`).
    pub id: &'static str,
    /// Human-readable model name.
    pub display_name: &'static str,
    /// Pipeline component served by this model.
    pub kind: ModelKind,
    /// Subdirectory name under the corresponding XDG model directory.
    pub subdir: &'static str,
    /// Upstream artifact URL (archive or direct file).
    pub download_url: &'static str,
    /// Approximate download footprint in MiB.
    pub approx_size_mb: u32,
    /// Expected files relative to [`Self::target_dir`].
    pub files: &'static [ModelFile],
    /// Whether `softwaked setup` installs this model by default.
    pub recommended: bool,
    /// Concise hardware and runtime guidance.
    pub notes: &'static str,
}

impl ModelSpec {
    /// Default XDG base directory for this model's [`ModelKind`].
    #[must_use]
    pub fn kind_base_dir(&self) -> PathBuf {
        match self.kind {
            ModelKind::TurnDetector => turn_model_dir(),
            ModelKind::Stt => asr_model_dir(),
            ModelKind::Llm => llm_model_dir(),
            ModelKind::Tts => tts_model_dir(),
        }
    }

    /// Canonical installation directory for this model under XDG data paths.
    #[must_use]
    pub fn target_dir(&self) -> PathBuf {
        self.target_dir_under(&self.kind_base_dir())
    }

    /// Installation directory under a caller-supplied base directory.
    #[must_use]
    pub fn target_dir_under(&self, base_dir: &Path) -> PathBuf {
        if self.subdir.is_empty() {
            base_dir.to_path_buf()
        } else {
            base_dir.join(self.subdir)
        }
    }

    /// Return `true` when every required file exists inside `model_dir`.
    #[must_use]
    pub fn is_installed_in(&self, model_dir: &Path) -> bool {
        self.files
            .iter()
            .filter(|file| file.required)
            .all(|file| model_dir.join(file.relative_path).exists())
    }

    /// Return missing required relative paths inside `model_dir`.
    #[must_use]
    pub fn missing_required_files(&self, model_dir: &Path) -> Vec<&'static str> {
        self.files
            .iter()
            .filter(|file| file.required && !model_dir.join(file.relative_path).exists())
            .map(|file| file.relative_path)
            .collect()
    }
}

/// Pipecat Smart Turn v3.2 CPU ONNX end-of-turn detector.
pub const SMART_TURN_V3_2_CPU: ModelSpec = ModelSpec {
    id: "smart-turn-v3.2-cpu",
    display_name: "Pipecat Smart Turn v3.2 (CPU INT8)",
    kind: ModelKind::TurnDetector,
    subdir: "smart-turn-v3.2",
    download_url: "https://huggingface.co/pipecat-ai/smart-turn-v3/resolve/main/smart-turn-v3.2-cpu.onnx",
    approx_size_mb: 8,
    files: &[ModelFile {
        relative_path: "smart-turn-v3.2-cpu.onnx",
        required: true,
    }],
    recommended: true,
    notes: "80-bin Whisper log-mel [1, 80, 800] -> end-of-turn probability on CPU (intra_threads=1).",
};

/// Moonshine Tiny English int8 ONNX STT (fast CPU default).
pub const MOONSHINE_TINY_EN: ModelSpec = ModelSpec {
    id: "moonshine-tiny-en",
    display_name: "Moonshine Tiny EN (INT8)",
    kind: ModelKind::Stt,
    subdir: "sherpa-onnx-moonshine-tiny-en-int8",
    download_url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-moonshine-tiny-en-int8.tar.bz2",
    approx_size_mb: 120,
    files: &[
        ModelFile {
            relative_path: "preprocess.onnx",
            required: true,
        },
        ModelFile {
            relative_path: "encode.int8.onnx",
            required: true,
        },
        ModelFile {
            relative_path: "uncached_decode.int8.onnx",
            required: true,
        },
        ModelFile {
            relative_path: "cached_decode.int8.onnx",
            required: true,
        },
        ModelFile {
            relative_path: "tokens.txt",
            required: true,
        },
    ],
    recommended: true,
    notes: "Default low-latency (~100-200 ms) English CPU STT via sherpa-onnx.",
};

/// Moonshine Base English int8 ONNX STT (higher accuracy, slightly heavier than Tiny).
pub const MOONSHINE_BASE_EN: ModelSpec = ModelSpec {
    id: "moonshine-base-en",
    display_name: "Moonshine Base EN (INT8)",
    kind: ModelKind::Stt,
    subdir: "sherpa-onnx-moonshine-base-en-int8",
    download_url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-moonshine-base-en-int8.tar.bz2",
    approx_size_mb: 220,
    files: &[
        ModelFile {
            relative_path: "preprocess.onnx",
            required: true,
        },
        ModelFile {
            relative_path: "encode.int8.onnx",
            required: true,
        },
        ModelFile {
            relative_path: "uncached_decode.int8.onnx",
            required: true,
        },
        ModelFile {
            relative_path: "cached_decode.int8.onnx",
            required: true,
        },
        ModelFile {
            relative_path: "tokens.txt",
            required: true,
        },
    ],
    recommended: false,
    notes: "Higher-accuracy Moonshine English CPU STT via sherpa-onnx.",
};

/// NVIDIA Parakeet TDT 0.6B v2 int8 ONNX transducer (SOTA English CPU accuracy).
pub const PARAKEET_TDT_0_6B_INT8: ModelSpec = ModelSpec {
    id: "parakeet-tdt-0.6b-int8",
    display_name: "Parakeet TDT 0.6B v2 (INT8)",
    kind: ModelKind::Stt,
    subdir: "sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8",
    download_url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8.tar.bz2",
    approx_size_mb: 660,
    files: &[
        ModelFile {
            relative_path: "encoder.int8.onnx",
            required: true,
        },
        ModelFile {
            relative_path: "decoder.int8.onnx",
            required: true,
        },
        ModelFile {
            relative_path: "joiner.int8.onnx",
            required: true,
        },
        ModelFile {
            relative_path: "tokens.txt",
            required: true,
        },
    ],
    recommended: false,
    notes: "SOTA English transducer accuracy on CPU via sherpa-onnx (nemo_transducer).",
};

/// Kokoro-82M English TTS (`kokoro-en-v0_19`, 24 kHz resampled to 16 kHz).
pub const KOKORO_EN_V0_19: ModelSpec = ModelSpec {
    id: "kokoro-en-v0_19",
    display_name: "Kokoro-82M English (v0.19)",
    kind: ModelKind::Tts,
    subdir: "kokoro-en-v0_19",
    download_url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/tts-models/kokoro-en-v0_19.tar.bz2",
    approx_size_mb: 310,
    files: &[
        ModelFile {
            relative_path: "model.onnx",
            required: true,
        },
        ModelFile {
            relative_path: "voices.bin",
            required: true,
        },
        ModelFile {
            relative_path: "tokens.txt",
            required: true,
        },
        ModelFile {
            relative_path: "espeak-ng-data",
            required: true,
        },
    ],
    recommended: true,
    notes: "Recommended fast CPU streaming TTS (11 English voices, native 24 kHz resampled to 16 kHz).",
};

/// Kokoro-82M Multi-lingual TTS (`kokoro-multi-lang-v1_0`).
pub const KOKORO_MULTI_LANG_V1_0: ModelSpec = ModelSpec {
    id: "kokoro-multi-lang-v1_0",
    display_name: "Kokoro-82M Multi-Lang (v1.0)",
    kind: ModelKind::Tts,
    subdir: "kokoro-multi-lang-v1_0",
    download_url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/tts-models/kokoro-multi-lang-v1_0.tar.bz2",
    approx_size_mb: 340,
    files: &[
        ModelFile {
            relative_path: "model.onnx",
            required: true,
        },
        ModelFile {
            relative_path: "voices.bin",
            required: true,
        },
        ModelFile {
            relative_path: "tokens.txt",
            required: true,
        },
        ModelFile {
            relative_path: "espeak-ng-data",
            required: true,
        },
        ModelFile {
            relative_path: "dict",
            required: false,
        },
    ],
    recommended: false,
    notes: "Multi-language Kokoro-82M voice pack (53 speakers) via sherpa-onnx.",
};

/// Qwen2.5-3B-Instruct `Q4_K_M` GGUF (recommended low-latency Intel Arc / consumer Vulkan default).
pub const QWEN2_5_3B_INSTRUCT_Q4_K_M: ModelSpec = ModelSpec {
    id: "qwen2.5-3b-instruct-q4_k_m",
    display_name: "Qwen2.5-3B-Instruct (Q4_K_M GGUF)",
    kind: ModelKind::Llm,
    subdir: "",
    download_url: "https://huggingface.co/Qwen/Qwen2.5-3B-Instruct-GGUF/resolve/main/qwen2.5-3b-instruct-q4_k_m.gguf",
    approx_size_mb: 1_950,
    files: &[ModelFile {
        relative_path: "Qwen2.5-3B-Instruct-Q4_K_M.gguf",
        required: true,
    }],
    recommended: true,
    notes: "Fast, compact (~2 GiB) default for Intel Arc Vulkan, Apple Metal, and CPU fallback.",
};

/// Qwen3-4B `Q4_K_M` GGUF (higher-reasoning option for Intel Arc / 8+ GiB unified RAM).
pub const QWEN3_4B_Q4_K_M: ModelSpec = ModelSpec {
    id: "qwen3-4b-q4_k_m",
    display_name: "Qwen3-4B (Q4_K_M GGUF)",
    kind: ModelKind::Llm,
    subdir: "",
    download_url: "https://huggingface.co/Qwen/Qwen3-4B-GGUF/resolve/main/Qwen3-4B-Q4_K_M.gguf",
    approx_size_mb: 2_500,
    files: &[ModelFile {
        relative_path: "Qwen3-4B-Q4_K_M.gguf",
        required: true,
    }],
    recommended: false,
    notes: "Higher-quality 4B instruction model (~2.5 GiB) for Intel Arc Vulkan or Apple Metal.",
};

/// Full canonical Phase-1 local model manifest.
pub const PHASE1_MODELS: &[ModelSpec] = &[
    SMART_TURN_V3_2_CPU,
    MOONSHINE_TINY_EN,
    MOONSHINE_BASE_EN,
    PARAKEET_TDT_0_6B_INT8,
    KOKORO_EN_V0_19,
    KOKORO_MULTI_LANG_V1_0,
    QWEN2_5_3B_INSTRUCT_Q4_K_M,
    QWEN3_4B_Q4_K_M,
];

/// Return every Phase-1 model specification.
#[must_use]
pub const fn all_models() -> &'static [ModelSpec] {
    PHASE1_MODELS
}

/// Return the default recommended Phase-1 model set (one per pipeline stage).
#[must_use]
pub fn recommended_models() -> Vec<&'static ModelSpec> {
    PHASE1_MODELS
        .iter()
        .filter(|spec| spec.recommended)
        .collect()
}

/// Look up a model specification by its stable identifier.
#[must_use]
pub fn model_by_id(id: &str) -> Option<&'static ModelSpec> {
    PHASE1_MODELS.iter().find(|spec| spec.id == id)
}

/// Filter model specifications by pipeline stage.
#[must_use]
pub fn models_by_kind(kind: ModelKind) -> Vec<&'static ModelSpec> {
    PHASE1_MODELS
        .iter()
        .filter(|spec| spec.kind == kind)
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::{
        KOKORO_EN_V0_19, MOONSHINE_TINY_EN, ModelKind, PHASE1_MODELS, QWEN2_5_3B_INSTRUCT_Q4_K_M,
        SMART_TURN_V3_2_CPU, model_by_id, models_by_kind, recommended_models,
    };

    #[test]
    fn manifest_ids_are_unique_and_cover_all_four_stages() {
        let mut ids = HashSet::new();
        for spec in PHASE1_MODELS {
            assert!(ids.insert(spec.id), "duplicate model id {}", spec.id);
            assert!(!spec.files.is_empty(), "model {} missing files", spec.id);
            assert!(spec.download_url.starts_with("https://"));
        }

        let rec = recommended_models();
        assert_eq!(rec.len(), 4);
        assert!(rec.iter().any(|s| s.id == SMART_TURN_V3_2_CPU.id));
        assert!(rec.iter().any(|s| s.id == MOONSHINE_TINY_EN.id));
        assert!(rec.iter().any(|s| s.id == KOKORO_EN_V0_19.id));
        assert!(rec.iter().any(|s| s.id == QWEN2_5_3B_INSTRUCT_Q4_K_M.id));

        assert_eq!(models_by_kind(ModelKind::TurnDetector).len(), 1);
        assert!(models_by_kind(ModelKind::Stt).len() >= 3);
        assert!(models_by_kind(ModelKind::Tts).len() >= 2);
        assert!(models_by_kind(ModelKind::Llm).len() >= 2);
        assert_eq!(
            model_by_id("parakeet-tdt-0.6b-int8").map(|s| s.kind),
            Some(ModelKind::Stt)
        );
    }

    #[test]
    fn missing_required_files_reports_absent_assets() {
        let tmp =
            std::env::temp_dir().join(format!("softwake-voice-model-check-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).expect("create temp dir");

        assert!(!SMART_TURN_V3_2_CPU.is_installed_in(&tmp));
        assert_eq!(
            SMART_TURN_V3_2_CPU.missing_required_files(&tmp),
            vec!["smart-turn-v3.2-cpu.onnx"]
        );

        std::fs::write(tmp.join("smart-turn-v3.2-cpu.onnx"), b"stub").expect("write stub");
        assert!(SMART_TURN_V3_2_CPU.is_installed_in(&tmp));
        assert_eq!(
            SMART_TURN_V3_2_CPU.missing_required_files(&tmp),
            Vec::<&str>::new()
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
