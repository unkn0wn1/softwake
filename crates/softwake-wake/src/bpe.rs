//! Pure BPE keyword encoder for `sherpa-onnx` Zipformer KWS `tokens.txt`.
//!
//! Longest-piece prefix matching over `tokens.txt` without linking
//! `SentencePiece` (which would duplicate protobuf symbols with
//! `sherpa-onnx-sys`). Returns a structured [`KwsError::BpeEncodeFailed`] if
//! any phrase cannot be encoded, rather than silently dropping phrases.

use crate::KwsError;
use crate::phrases::DefaultPhrases;

/// Parse token pieces from `tokens.txt` text, sorted longest-first for greedy
/// longest-piece matching.
#[must_use]
pub fn parse_token_pieces(tokens_txt: &str) -> Vec<String> {
    let mut pieces = Vec::new();
    for line in tokens_txt.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((token, _id)) = line.rsplit_once(' ') else {
            continue;
        };
        if token.starts_with('<') && token.ends_with('>') {
            continue;
        }
        pieces.push(token.to_owned());
    }
    pieces.sort_by_key(|piece| (std::cmp::Reverse(piece.len()), piece.clone()));
    pieces
}

/// Encode one normalized phrase into a `sherpa-onnx` keyword line
/// (`"<BPE tokens> @<tag>"`).
///
/// # Errors
///
/// Returns [`KwsError::BpeEncodeFailed`] if `phrase` is blank or contains any
/// character sequence not representable by `pieces`.
pub fn encode_keyword_tokens(pieces: &[String], phrase: &str) -> Result<String, KwsError> {
    let upper = phrase.trim().to_ascii_uppercase();
    if upper.is_empty() {
        return Err(KwsError::BpeEncodeFailed {
            phrase: phrase.to_owned(),
        });
    }

    // SentencePiece surface form: leading `▁` and inter-word spaces as `▁`.
    let mut surface = String::from("▁");
    for (index, word) in upper.split_whitespace().enumerate() {
        if index > 0 {
            surface.push('▁');
        }
        surface.push_str(word);
    }

    let chars: Vec<char> = surface.chars().collect();
    let mut encoded = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        let rest: String = chars[index..].iter().collect();
        let Some(piece) = pieces
            .iter()
            .find(|candidate| rest.starts_with(candidate.as_str()))
        else {
            return Err(KwsError::BpeEncodeFailed {
                phrase: phrase.to_owned(),
            });
        };
        encoded.push(piece.as_str());
        index += piece.chars().count();
    }

    let tag = phrase.trim().to_ascii_lowercase().replace(' ', "_");
    Ok(format!("{} @{tag}", encoded.join(" ")))
}

/// Encode every phrase in `phrases` into a newline-delimited `keywords_buf`.
///
/// Does not attach loose per-keyword `#0.05` / `#0.10` overrides: all phrases
/// respect the spotter's validated `KwsThresholds`.
///
/// # Errors
///
/// Returns [`KwsError::EmptyPhraseSet`] when `phrases` is empty, or
/// [`KwsError::BpeEncodeFailed`] on the first phrase that cannot be encoded.
pub fn build_keywords_buf(pieces: &[String], phrases: &DefaultPhrases) -> Result<String, KwsError> {
    if phrases.is_empty() {
        return Err(KwsError::EmptyPhraseSet);
    }

    let mut lines = Vec::new();
    for phrase in phrases
        .wake
        .iter()
        .chain(phrases.sleep.iter())
        .chain(phrases.hibernate.iter())
    {
        lines.push(encode_keyword_tokens(pieces, phrase.as_str())?);
    }
    Ok(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::{build_keywords_buf, encode_keyword_tokens, parse_token_pieces};
    use crate::KwsError;
    use crate::phrases::DefaultPhrases;

    const SAMPLE_TOKENS: &str = "\
<blk> 0
<sos/eos> 1
▁HE 2
Y 3
▁SO 4
F 5
T 6
W 7
A 8
KE 9
▁S 10
LE 11
E 12
P 13
▁GO 14
▁TO 15
▁HI 16
B 17
ER 18
N 19
AT 20
";

    #[test]
    fn encodes_default_phrases_strictly_without_loose_threshold_suffixes() {
        let pieces = parse_token_pieces(SAMPLE_TOKENS);
        let buf = build_keywords_buf(&pieces, &DefaultPhrases::default()).expect("encode all");
        let lines: Vec<&str> = buf.lines().collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0], "▁HE Y ▁SO F T W A KE @hey_softwake");
        assert_eq!(lines[1], "▁SO F T W A KE ▁S LE E P @softwake_sleep");
        assert_eq!(lines[2], "▁GO ▁TO ▁S LE E P @go_to_sleep");
        assert_eq!(
            lines[3],
            "▁SO F T W A KE ▁HI B ER N AT E @softwake_hibernate"
        );
        assert!(
            !buf.contains('#'),
            "must not emit loose #threshold overrides"
        );
    }

    #[test]
    fn unencodable_phrase_returns_error_instead_of_dropping() {
        let pieces = parse_token_pieces(SAMPLE_TOKENS);
        let err = encode_keyword_tokens(&pieces, "hey zzz").expect_err("Z not in token table");
        assert_eq!(
            err,
            KwsError::BpeEncodeFailed {
                phrase: "hey zzz".to_owned(),
            }
        );

        let custom = DefaultPhrases::with_custom_wake("hey zzz").expect("valid phrase");
        let buf_err = build_keywords_buf(&pieces, &custom).expect_err("must fail loudly");
        assert_eq!(
            buf_err,
            KwsError::BpeEncodeFailed {
                phrase: "hey zzz".to_owned(),
            }
        );
    }
}
