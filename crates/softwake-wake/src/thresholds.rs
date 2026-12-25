//! Strict KWS trigger threshold validation for `sherpa-onnx`.
//!
//! Enforces a hard floor ([`MIN_KWS_THRESHOLD`] = `0.25`, default `0.35`) so
//! noisy loose triggers (`#0.05` / `#0.10`) cannot re-enter the pipeline.

/// Lowest permitted KWS trigger threshold.
pub const MIN_KWS_THRESHOLD: f32 = 0.25;

/// Default Phase-1 KWS trigger threshold.
pub const DEFAULT_KWS_THRESHOLD: f32 = 0.35;

/// Highest permitted KWS trigger threshold.
pub const MAX_KWS_THRESHOLD: f32 = 0.95;

/// Lowest permitted `sherpa-onnx` keyword boosting score.
pub const MIN_KEYWORDS_SCORE: f32 = 1.0;

/// Default `sherpa-onnx` keyword boosting score.
pub const DEFAULT_KEYWORDS_SCORE: f32 = 1.5;

/// Highest permitted `sherpa-onnx` keyword boosting score.
pub const MAX_KEYWORDS_SCORE: f32 = 5.0;

/// Validation error for KWS thresholds or boosting score.
#[derive(Debug, Clone, Copy, PartialEq, thiserror::Error)]
pub enum ThresholdError {
    /// Value was `NaN` or infinite.
    #[error("{field} must be a finite number")]
    NonFinite {
        /// Name of the invalid parameter.
        field: &'static str,
    },
    /// Value fell below the enforced floor.
    #[error("{field} ({value:.3}) is below minimum floor ({floor:.3})")]
    BelowFloor {
        /// Name of the invalid parameter.
        field: &'static str,
        /// Rejected value.
        value: f32,
        /// Enforced minimum.
        floor: f32,
    },
    /// Value exceeded the enforced ceiling.
    #[error("{field} ({value:.3}) exceeds maximum ceiling ({ceiling:.3})")]
    AboveCeiling {
        /// Name of the invalid parameter.
        field: &'static str,
        /// Rejected value.
        value: f32,
        /// Enforced maximum.
        ceiling: f32,
    },
}

/// Validated `sherpa-onnx` keyword spotter trigger settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct KwsThresholds {
    /// Global `keywords_threshold` (`>= MIN_KWS_THRESHOLD`).
    pub threshold: f32,
    /// Global `keywords_score` boosting factor (`>= MIN_KEYWORDS_SCORE`).
    pub boosting_score: f32,
}

impl Default for KwsThresholds {
    fn default() -> Self {
        Self {
            threshold: DEFAULT_KWS_THRESHOLD,
            boosting_score: DEFAULT_KEYWORDS_SCORE,
        }
    }
}

impl KwsThresholds {
    /// Validate and construct [`KwsThresholds`].
    ///
    /// # Errors
    ///
    /// Returns [`ThresholdError`] when `threshold` is outside
    /// `[MIN_KWS_THRESHOLD, MAX_KWS_THRESHOLD]` or `boosting_score` is outside
    /// `[MIN_KEYWORDS_SCORE, MAX_KEYWORDS_SCORE]`.
    pub fn new(threshold: f32, boosting_score: f32) -> Result<Self, ThresholdError> {
        let threshold = validate_threshold(threshold)?;
        let boosting_score = validate_boosting_score(boosting_score)?;
        Ok(Self {
            threshold,
            boosting_score,
        })
    }

    /// Validate `threshold` and pair it with [`DEFAULT_KEYWORDS_SCORE`].
    ///
    /// # Errors
    ///
    /// Returns [`ThresholdError`] if `threshold` violates the strict floor or ceiling.
    pub fn with_threshold(threshold: f32) -> Result<Self, ThresholdError> {
        Self::new(threshold, DEFAULT_KEYWORDS_SCORE)
    }

    /// Re-validate an existing value (guards against direct field mutation).
    ///
    /// # Errors
    ///
    /// Returns [`ThresholdError`] when either field violates bounds.
    pub fn validate(self) -> Result<Self, ThresholdError> {
        Self::new(self.threshold, self.boosting_score)
    }

    /// Clamp raw values into the legal `[MIN, MAX]` bounds.
    ///
    /// Non-finite inputs fall back to defaults.
    #[must_use]
    pub fn clamped(threshold: f32, boosting_score: f32) -> Self {
        let threshold = if threshold.is_finite() {
            threshold.clamp(MIN_KWS_THRESHOLD, MAX_KWS_THRESHOLD)
        } else {
            DEFAULT_KWS_THRESHOLD
        };
        let boosting_score = if boosting_score.is_finite() {
            boosting_score.clamp(MIN_KEYWORDS_SCORE, MAX_KEYWORDS_SCORE)
        } else {
            DEFAULT_KEYWORDS_SCORE
        };
        Self {
            threshold,
            boosting_score,
        }
    }
}

/// Validate a standalone KWS trigger threshold against [`MIN_KWS_THRESHOLD`].
///
/// # Errors
///
/// Returns [`ThresholdError`] when `value` is non-finite, below
/// [`MIN_KWS_THRESHOLD`], or above [`MAX_KWS_THRESHOLD`].
pub fn validate_threshold(value: f32) -> Result<f32, ThresholdError> {
    if !value.is_finite() {
        return Err(ThresholdError::NonFinite { field: "threshold" });
    }
    if value < MIN_KWS_THRESHOLD {
        return Err(ThresholdError::BelowFloor {
            field: "threshold",
            value,
            floor: MIN_KWS_THRESHOLD,
        });
    }
    if value > MAX_KWS_THRESHOLD {
        return Err(ThresholdError::AboveCeiling {
            field: "threshold",
            value,
            ceiling: MAX_KWS_THRESHOLD,
        });
    }
    Ok(value)
}

fn validate_boosting_score(value: f32) -> Result<f32, ThresholdError> {
    if !value.is_finite() {
        return Err(ThresholdError::NonFinite {
            field: "boosting_score",
        });
    }
    if value < MIN_KEYWORDS_SCORE {
        return Err(ThresholdError::BelowFloor {
            field: "boosting_score",
            value,
            floor: MIN_KEYWORDS_SCORE,
        });
    }
    if value > MAX_KEYWORDS_SCORE {
        return Err(ThresholdError::AboveCeiling {
            field: "boosting_score",
            value,
            ceiling: MAX_KEYWORDS_SCORE,
        });
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_KEYWORDS_SCORE, DEFAULT_KWS_THRESHOLD, KwsThresholds, MAX_KEYWORDS_SCORE,
        MAX_KWS_THRESHOLD, MIN_KEYWORDS_SCORE, MIN_KWS_THRESHOLD, ThresholdError,
        validate_threshold,
    };

    #[test]
    fn defaults_respect_phase1_floor() {
        let t = KwsThresholds::default();
        assert!((t.threshold - DEFAULT_KWS_THRESHOLD).abs() < f32::EPSILON);
        assert!((t.boosting_score - DEFAULT_KEYWORDS_SCORE).abs() < f32::EPSILON);
        assert!(t.threshold >= MIN_KWS_THRESHOLD);
        assert!(t.validate().is_ok());
    }

    #[test]
    fn rejects_thresholds_below_min_floor() {
        for bad in [0.0, 0.05, 0.10, 0.15, 0.24, 0.249] {
            let err = validate_threshold(bad).expect_err("must reject below 0.25");
            assert_eq!(
                err,
                ThresholdError::BelowFloor {
                    field: "threshold",
                    value: bad,
                    floor: MIN_KWS_THRESHOLD,
                }
            );
            assert!(KwsThresholds::with_threshold(bad).is_err());
        }
        assert!(validate_threshold(MIN_KWS_THRESHOLD).is_ok());
        assert!(validate_threshold(0.35).is_ok());
        assert!(validate_threshold(MAX_KWS_THRESHOLD).is_ok());
    }

    #[test]
    fn rejects_non_finite_and_out_of_range_values() {
        assert_eq!(
            validate_threshold(f32::NAN),
            Err(ThresholdError::NonFinite { field: "threshold" })
        );
        assert_eq!(
            validate_threshold(f32::INFINITY),
            Err(ThresholdError::NonFinite { field: "threshold" })
        );
        assert!(matches!(
            validate_threshold(0.99),
            Err(ThresholdError::AboveCeiling { .. })
        ));
        assert!(matches!(
            KwsThresholds::new(0.35, 0.5),
            Err(ThresholdError::BelowFloor {
                field: "boosting_score",
                ..
            })
        ));
        assert!(matches!(
            KwsThresholds::new(0.35, 10.0),
            Err(ThresholdError::AboveCeiling {
                field: "boosting_score",
                ..
            })
        ));
    }

    #[test]
    fn clamped_never_drops_below_floor() {
        let low = KwsThresholds::clamped(0.05, 0.1);
        assert!((low.threshold - MIN_KWS_THRESHOLD).abs() < f32::EPSILON);
        assert!((low.boosting_score - MIN_KEYWORDS_SCORE).abs() < f32::EPSILON);

        let high = KwsThresholds::clamped(2.0, 20.0);
        assert!((high.threshold - MAX_KWS_THRESHOLD).abs() < f32::EPSILON);
        assert!((high.boosting_score - MAX_KEYWORDS_SCORE).abs() < f32::EPSILON);

        let nan = KwsThresholds::clamped(f32::NAN, f32::NEG_INFINITY);
        assert!((nan.threshold - DEFAULT_KWS_THRESHOLD).abs() < f32::EPSILON);
        assert!((nan.boosting_score - DEFAULT_KEYWORDS_SCORE).abs() < f32::EPSILON);
    }
}
