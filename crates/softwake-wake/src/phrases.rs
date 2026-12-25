//! Tightened wake, sleep, and hibernate phrase validation and defaults.
//!
//! Short single words and common conversational stop-words (`hi`, `hey`,
//! `sleep`, `ok`, …) cause chronic false triggers in always-on KWS. Every
//! configured phrase must pass [`validate_phrase`]: either at least two words,
//! or one distinctive word with at least [`MIN_SINGLE_WORD_LETTERS`] ASCII
//! letters that is not in [`STOP_WORDS`].

use std::fmt;

use crate::{PhraseHit, PhraseKind};

/// Minimum ASCII letter count required for a single-word trigger phrase.
pub const MIN_SINGLE_WORD_LETTERS: usize = 6;

/// Common conversational words banned as standalone triggers.
pub const STOP_WORDS: &[&str] = &[
    "hi", "hey", "hello", "sleep", "stop", "yes", "no", "ok", "okay", "thanks", "bye",
];

/// Default Phase-1 wake phrases.
pub const DEFAULT_WAKE_PHRASES: &[&str] = &["hey softwake"];

/// Default Phase-1 sleep phrases.
pub const DEFAULT_SLEEP_PHRASES: &[&str] = &["softwake sleep", "go to sleep"];

/// Default Phase-1 hibernate phrases.
pub const DEFAULT_HIBERNATE_PHRASES: &[&str] = &["softwake hibernate"];

/// Phrase validation failure.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PhraseError {
    /// Input was empty or contained only whitespace.
    #[error("phrase must not be blank")]
    Blank,
    /// Input contained no ASCII letters.
    #[error("phrase '{0}' must contain ASCII letters")]
    NoLetters(String),
    /// Input matched a banned conversational stop-word.
    #[error("phrase '{0}' is a banned conversational stop-word")]
    StopWord(String),
    /// Single-word phrase was shorter than [`MIN_SINGLE_WORD_LETTERS`].
    #[error(
        "single-word phrase '{phrase}' has {letters} ASCII letters; require >= {min_letters} or >= 2 words"
    )]
    TooShort {
        /// Normalized offending phrase.
        phrase: String,
        /// Number of ASCII letters found.
        letters: usize,
        /// Minimum ASCII letters required.
        min_letters: usize,
    },
}

/// Validated, whitespace-normalized, ASCII-lowercase trigger phrase.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NormalizedPhrase(String);

impl NormalizedPhrase {
    /// Borrow the normalized phrase text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Consume and return the underlying `String`.
    #[must_use]
    pub fn into_inner(self) -> String {
        self.0
    }
}

impl AsRef<str> for NormalizedPhrase {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for NormalizedPhrase {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Validate and normalize one wake, sleep, or hibernate phrase.
///
/// Normalization trims leading/trailing whitespace, collapses internal
/// whitespace runs to single ASCII spaces, and folds to lowercase.
///
/// # Errors
///
/// Returns [`PhraseError`] when `phrase` is blank, contains no ASCII letters,
/// matches [`STOP_WORDS`], or is a single word with fewer than
/// [`MIN_SINGLE_WORD_LETTERS`] ASCII letters.
pub fn validate_phrase(phrase: &str) -> Result<NormalizedPhrase, PhraseError> {
    let words: Vec<String> = phrase
        .split_whitespace()
        .map(str::to_ascii_lowercase)
        .collect();
    if words.is_empty() {
        return Err(PhraseError::Blank);
    }

    let normalized = words.join(" ");
    let total_letters = count_ascii_letters(&normalized);
    if total_letters == 0 {
        return Err(PhraseError::NoLetters(normalized));
    }

    if STOP_WORDS.contains(&normalized.as_str()) {
        return Err(PhraseError::StopWord(normalized));
    }

    if words.len() == 1 && total_letters < MIN_SINGLE_WORD_LETTERS {
        return Err(PhraseError::TooShort {
            phrase: normalized,
            letters: total_letters,
            min_letters: MIN_SINGLE_WORD_LETTERS,
        });
    }

    Ok(NormalizedPhrase(normalized))
}

fn count_ascii_letters(text: &str) -> usize {
    text.bytes().filter(u8::is_ascii_alphabetic).count()
}

/// Validated wake, sleep, and hibernate phrase lists for Phase-1 KWS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultPhrases {
    /// Wake phrases (default: `["hey softwake"]`).
    pub wake: Vec<NormalizedPhrase>,
    /// Sleep phrases (default: `["softwake sleep", "go to sleep"]`).
    pub sleep: Vec<NormalizedPhrase>,
    /// Hibernate phrases (default: `["softwake hibernate"]`).
    pub hibernate: Vec<NormalizedPhrase>,
}

impl Default for DefaultPhrases {
    fn default() -> Self {
        Self::standard()
    }
}

impl DefaultPhrases {
    /// Built-in Phase-1 phrase set.
    ///
    /// # Panics
    ///
    /// Never panics: built-in constants are statically valid phrases.
    #[must_use]
    pub fn standard() -> Self {
        Self::from_raw(
            DEFAULT_WAKE_PHRASES,
            DEFAULT_SLEEP_PHRASES,
            DEFAULT_HIBERNATE_PHRASES,
        )
        .expect("built-in default phrases must be valid")
    }

    /// Standard Phase-1 phrases plus an additional custom wake phrase
    /// (e.g. `"hey nova"`), placed first in [`Self::wake`].
    ///
    /// # Errors
    ///
    /// Returns [`PhraseError`] if `custom_wake` fails [`validate_phrase`].
    pub fn with_custom_wake(custom_wake: &str) -> Result<Self, PhraseError> {
        let custom = validate_phrase(custom_wake)?;
        let mut phrases = Self::standard();
        if let Some(pos) = phrases.wake.iter().position(|existing| existing == &custom) {
            phrases.wake.remove(pos);
        }
        phrases.wake.insert(0, custom);
        Ok(phrases)
    }

    /// Validate and deduplicate explicit wake, sleep, and hibernate phrase lists.
    ///
    /// # Errors
    ///
    /// Returns [`PhraseError`] on the first phrase that fails [`validate_phrase`].
    pub fn from_raw<W, S, H, T, U, V>(wake: W, sleep: S, hibernate: H) -> Result<Self, PhraseError>
    where
        W: IntoIterator<Item = T>,
        S: IntoIterator<Item = U>,
        H: IntoIterator<Item = V>,
        T: AsRef<str>,
        U: AsRef<str>,
        V: AsRef<str>,
    {
        Ok(Self {
            wake: validate_unique(wake)?,
            sleep: validate_unique(sleep)?,
            hibernate: validate_unique(hibernate)?,
        })
    }

    /// Return `true` when all three phrase lists are empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.wake.is_empty() && self.sleep.is_empty() && self.hibernate.is_empty()
    }

    /// Map a decoded KWS keyword or `@tag` onto [`PhraseKind`], returning
    /// `(kind, matched_phrase)`.
    #[must_use]
    pub fn match_keyword(&self, keyword: &str) -> Option<(PhraseKind, String)> {
        let folded = fold_keyword_tag(keyword);
        if folded.is_empty() {
            return None;
        }
        let best = [
            (longest_contained(&self.wake, &folded), PhraseKind::Wake),
            (longest_contained(&self.sleep, &folded), PhraseKind::Sleep),
            (
                longest_contained(&self.hibernate, &folded),
                PhraseKind::Hibernate,
            ),
        ]
        .into_iter()
        .filter_map(|(matched, kind)| matched.map(|phrase| (phrase, kind)))
        .max_by(|left, right| {
            left.0
                .len()
                .cmp(&right.0.len())
                .then_with(|| kind_rank(left.1).cmp(&kind_rank(right.1)))
        });

        best.map(|(phrase, kind)| (kind, phrase.to_owned()))
    }
}

/// Map a decoded keyword (or `@tag`) onto [`PhraseHit`] against raw phrase lists.
///
/// Longest contained phrase wins. Equal-length ties prefer hibernate, then
/// sleep, then wake.
#[must_use]
pub fn hit_from_keyword<T: AsRef<str>>(
    keyword: &str,
    wake: &[T],
    sleep: &[T],
    hibernate: &[T],
) -> PhraseHit {
    let folded = fold_keyword_tag(keyword);
    if folded.is_empty() {
        return PhraseHit::None;
    }
    let best = [
        (longest_contained(wake, &folded), PhraseKind::Wake),
        (longest_contained(sleep, &folded), PhraseKind::Sleep),
        (longest_contained(hibernate, &folded), PhraseKind::Hibernate),
    ]
    .into_iter()
    .filter_map(|(matched, kind)| matched.map(|phrase| (phrase.len(), kind)))
    .max_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then_with(|| kind_rank(left.1).cmp(&kind_rank(right.1)))
    });
    best.map_or(PhraseHit::None, |(_, kind)| kind.to_hit())
}

fn validate_unique<I, S>(phrases: I) -> Result<Vec<NormalizedPhrase>, PhraseError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut out = Vec::new();
    for raw in phrases {
        let normalized = validate_phrase(raw.as_ref())?;
        if !out.contains(&normalized) {
            out.push(normalized);
        }
    }
    Ok(out)
}

fn fold_keyword_tag(keyword: &str) -> String {
    keyword
        .trim()
        .trim_start_matches('@')
        .replace('_', " ")
        .split_whitespace()
        .map(str::to_ascii_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

const fn kind_rank(kind: PhraseKind) -> u8 {
    match kind {
        PhraseKind::Hibernate => 3,
        PhraseKind::Sleep => 2,
        PhraseKind::Wake => 1,
    }
}

fn longest_contained<'a, T: AsRef<str>>(phrases: &'a [T], haystack: &str) -> Option<&'a str> {
    phrases
        .iter()
        .map(AsRef::as_ref)
        .filter(|phrase| !phrase.is_empty() && (haystack.contains(*phrase) || *phrase == haystack))
        .max_by_key(|phrase| phrase.len())
}

#[cfg(test)]
mod tests {
    use super::{
        DefaultPhrases, MIN_SINGLE_WORD_LETTERS, PhraseError, STOP_WORDS, hit_from_keyword,
        validate_phrase,
    };
    use crate::{PhraseHit, PhraseKind};

    #[test]
    fn validate_phrase_rejects_short_and_stop_words() {
        assert_eq!(validate_phrase(""), Err(PhraseError::Blank));
        assert_eq!(validate_phrase("   \t\n "), Err(PhraseError::Blank));
        assert_eq!(
            validate_phrase("123456"),
            Err(PhraseError::NoLetters("123456".to_owned()))
        );

        for word in [
            "hi", "sleep", "ok", "hey", "hello", "stop", "yes", "no", "okay", "thanks", "bye",
        ] {
            assert_eq!(
                validate_phrase(word),
                Err(PhraseError::StopWord(word.to_owned())),
                "expected stop-word rejection for {word}"
            );
            assert_eq!(
                validate_phrase(&word.to_ascii_uppercase()),
                Err(PhraseError::StopWord(word.to_owned())),
                "expected case-insensitive stop-word rejection for {word}"
            );
        }
        assert_eq!(STOP_WORDS.len(), 11);

        assert_eq!(
            validate_phrase("sally"),
            Err(PhraseError::TooShort {
                phrase: "sally".to_owned(),
                letters: 5,
                min_letters: MIN_SINGLE_WORD_LETTERS,
            })
        );
        assert_eq!(
            validate_phrase("ada"),
            Err(PhraseError::TooShort {
                phrase: "ada".to_owned(),
                letters: 3,
                min_letters: MIN_SINGLE_WORD_LETTERS,
            })
        );
    }

    #[test]
    fn validate_phrase_accepts_multi_word_and_long_distinctive_words() {
        assert_eq!(
            validate_phrase("  Hey   Softwake  ")
                .expect("valid")
                .as_str(),
            "hey softwake"
        );
        assert_eq!(
            validate_phrase("SOFTWAKE SLEEP").expect("valid").as_str(),
            "softwake sleep"
        );
        assert_eq!(
            validate_phrase("softwake hibernate")
                .expect("valid")
                .as_str(),
            "softwake hibernate"
        );
        assert_eq!(
            validate_phrase("go to sleep").expect("valid").as_str(),
            "go to sleep"
        );
        assert_eq!(
            validate_phrase("hey sally").expect("valid").as_str(),
            "hey sally"
        );
        assert_eq!(
            validate_phrase("Softwake").expect("valid").as_str(),
            "softwake"
        );
        assert_eq!(validate_phrase("Jarvis").expect("valid").as_str(), "jarvis");
    }

    #[test]
    fn default_phrases_match_phase1_spec_and_custom_wake() {
        let defaults = DefaultPhrases::default();
        assert_eq!(
            defaults.wake.iter().map(AsRef::as_ref).collect::<Vec<_>>(),
            vec!["hey softwake"]
        );
        assert_eq!(
            defaults.sleep.iter().map(AsRef::as_ref).collect::<Vec<_>>(),
            vec!["softwake sleep", "go to sleep"]
        );
        assert_eq!(
            defaults
                .hibernate
                .iter()
                .map(AsRef::as_ref)
                .collect::<Vec<_>>(),
            vec!["softwake hibernate"]
        );

        let custom = DefaultPhrases::with_custom_wake("Hey Nova").expect("valid custom wake");
        assert_eq!(
            custom.wake.iter().map(AsRef::as_ref).collect::<Vec<_>>(),
            vec!["hey nova", "hey softwake"]
        );

        assert!(DefaultPhrases::with_custom_wake("hi").is_err());
        assert!(DefaultPhrases::with_custom_wake("nova").is_err());
    }

    #[test]
    fn keyword_matching_handles_tags_and_longest_tie_breaks() {
        let defaults = DefaultPhrases::default();
        assert_eq!(
            defaults.match_keyword("@hey_softwake"),
            Some((PhraseKind::Wake, "hey softwake".to_owned()))
        );
        assert_eq!(
            defaults.match_keyword("softwake_sleep"),
            Some((PhraseKind::Sleep, "softwake sleep".to_owned()))
        );
        assert_eq!(
            defaults.match_keyword("@softwake_hibernate"),
            Some((PhraseKind::Hibernate, "softwake hibernate".to_owned()))
        );
        assert_eq!(defaults.match_keyword("hi"), None);
        assert_eq!(defaults.match_keyword("sleep"), None);

        assert_eq!(
            hit_from_keyword(
                "@go_to_sleep",
                &defaults.wake,
                &defaults.sleep,
                &defaults.hibernate
            ),
            PhraseHit::Sleep
        );
    }
}
