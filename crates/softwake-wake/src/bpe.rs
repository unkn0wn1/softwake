//! Pure-Rust keyword BPE / `SentencePiece` Unigram encoder for `sherpa-onnx`
//! Zipformer KWS.
//!
//! Supports two encoding paths without linking `SentencePiece` (which would
//! duplicate protobuf symbols with `sherpa-onnx-sys`):
//! - [`UnigramModel`]: zero-dependency protobuf wire-format parser for
//!   `bpe.model` plus Viterbi max-log-prob segmentation matching `SentencePiece`
//!   Unigram tokenization.
//! - [`encode_keyword_tokens`] / [`build_keywords_buf`]: greedy longest-piece
//!   prefix fallback over `tokens.txt` when `bpe.model` is absent.
//!
//! Both paths return a structured [`KwsError::BpeEncodeFailed`] if any phrase
//! cannot be encoded, rather than silently dropping phrases.

use std::cmp::Ordering;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};

use crate::KwsError;
use crate::phrases::DefaultPhrases;

/// `SentencePiece` proto2 enum `ModelProto.SentencePiece.Type.NORMAL`.
const PIECE_TYPE_NORMAL: u64 = 1;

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

/// `SentencePiece` Unigram language model loaded directly from `bpe.model`
/// protobuf bytes and intersected with `tokens.txt`.
#[derive(Debug, Clone)]
pub struct UnigramModel {
    pieces: HashMap<String, f32>,
    max_piece_bytes: usize,
}

impl UnigramModel {
    /// Parse a `SentencePiece` `ModelProto` (`bpe.model`) and retain only
    /// `NORMAL` (`type == 1`) non-empty pieces with finite log-prob scores that
    /// also exist in `token_pieces`.
    ///
    /// Duplicate pieces keep the highest score.
    ///
    /// # Errors
    ///
    /// Returns [`KwsError::InvalidBpeModel`] if `bpe_model_bytes` is empty,
    /// truncated, malformed protobuf, contains invalid UTF-8 in a piece, or
    /// yields zero usable pieces matching `token_pieces`.
    pub fn from_bytes(bpe_model_bytes: &[u8], token_pieces: &[String]) -> Result<Self, KwsError> {
        if bpe_model_bytes.is_empty() {
            return Err(invalid_bpe("bpe.model is empty"));
        }

        let allowed: HashSet<&str> = token_pieces.iter().map(String::as_str).collect();
        let mut pieces: HashMap<String, f32> = HashMap::new();
        let mut max_piece_bytes = 0usize;

        let mut reader = ProtoReader::new(bpe_model_bytes);
        while !reader.is_eof() {
            let (field_number, wire_type) = reader.read_tag()?;
            if field_number == 1 {
                if wire_type != 2 {
                    return Err(invalid_bpe(format!(
                        "unexpected wire type {wire_type} for ModelProto.pieces"
                    )));
                }
                let sub_bytes = reader.read_bytes()?;
                let sp = parse_sentence_piece(sub_bytes)?;
                if sp.piece_type == PIECE_TYPE_NORMAL
                    && !sp.piece.is_empty()
                    && sp.score.is_finite()
                    && allowed.contains(sp.piece)
                {
                    max_piece_bytes = max_piece_bytes.max(sp.piece.len());
                    match pieces.entry(sp.piece.to_owned()) {
                        Entry::Vacant(slot) => {
                            slot.insert(sp.score);
                        }
                        Entry::Occupied(mut slot) => {
                            if sp.score > *slot.get() {
                                slot.insert(sp.score);
                            }
                        }
                    }
                }
            } else {
                reader.skip_field(wire_type)?;
            }
        }

        if pieces.is_empty() {
            return Err(invalid_bpe(
                "bpe.model contained no usable NORMAL pieces matching tokens.txt",
            ));
        }

        Ok(Self {
            pieces,
            max_piece_bytes,
        })
    }

    /// Number of active vocabulary pieces loaded into this model.
    #[must_use]
    pub fn len(&self) -> usize {
        self.pieces.len()
    }

    /// Returns `true` if no pieces are loaded (always `false` after [`Self::from_bytes`]).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pieces.is_empty()
    }

    /// Encode one normalized phrase via Unigram Viterbi max-log-prob DP into a
    /// `sherpa-onnx` keyword line (`"<BPE tokens> @<tag>"`).
    ///
    /// # Errors
    ///
    /// Returns [`KwsError::BpeEncodeFailed`] if `phrase` is blank or cannot be
    /// segmented completely by the loaded Unigram vocabulary.
    pub fn encode_keyword_tokens(&self, phrase: &str) -> Result<String, KwsError> {
        let Some(surface) = normalize_sentencepiece_surface(phrase) else {
            return Err(KwsError::BpeEncodeFailed {
                phrase: phrase.to_owned(),
            });
        };

        let n = surface.len();
        let mut best = vec![f64::NEG_INFINITY; n + 1];
        let mut prev: Vec<Option<usize>> = vec![None; n + 1];
        best[0] = 0.0;

        for (i, _) in surface.char_indices() {
            let base_score = best[i];
            if !base_score.is_finite() {
                continue;
            }
            let rest = &surface[i..];
            let max_end = rest.len().min(self.max_piece_bytes);
            for (rel_start, ch) in rest.char_indices() {
                let piece_len = rel_start + ch.len_utf8();
                if piece_len > max_end {
                    break;
                }
                let candidate = &rest[..piece_len];
                if let Some(&piece_score) = self.pieces.get(candidate) {
                    let next_idx = i + piece_len;
                    let next_score = base_score + f64::from(piece_score);
                    let is_better = match prev[next_idx] {
                        None => true,
                        Some(prev_start) => {
                            let prev_len = next_idx - prev_start;
                            match next_score.total_cmp(&best[next_idx]) {
                                Ordering::Greater => true,
                                Ordering::Equal => piece_len > prev_len,
                                Ordering::Less => false,
                            }
                        }
                    };
                    if is_better {
                        best[next_idx] = next_score;
                        prev[next_idx] = Some(i);
                    }
                }
            }
        }

        if !best[n].is_finite() {
            return Err(KwsError::BpeEncodeFailed {
                phrase: phrase.to_owned(),
            });
        }

        let mut encoded = Vec::new();
        let mut cur = n;
        while cur > 0 {
            let Some(start) = prev[cur] else {
                return Err(KwsError::BpeEncodeFailed {
                    phrase: phrase.to_owned(),
                });
            };
            encoded.push(&surface[start..cur]);
            cur = start;
        }
        encoded.reverse();

        let tag = keyword_tag(phrase);
        Ok(format!("{} @{tag}", encoded.join(" ")))
    }

    /// Encode every phrase in `phrases` into a newline-delimited `keywords_buf`
    /// using Unigram Viterbi segmentation.
    ///
    /// Does not attach loose per-keyword `#0.05` / `#0.10` overrides: all phrases
    /// respect the spotter's validated `KwsThresholds`.
    ///
    /// # Errors
    ///
    /// Returns [`KwsError::EmptyPhraseSet`] when `phrases` is empty, or
    /// [`KwsError::BpeEncodeFailed`] on the first phrase that cannot be encoded.
    pub fn build_keywords_buf(&self, phrases: &DefaultPhrases) -> Result<String, KwsError> {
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
            lines.push(self.encode_keyword_tokens(phrase.as_str())?);
        }
        Ok(lines.join("\n"))
    }
}

/// Encode one normalized phrase into a `sherpa-onnx` keyword line
/// (`"<BPE tokens> @<tag>"`) via greedy longest-piece matching over `pieces`.
///
/// # Errors
///
/// Returns [`KwsError::BpeEncodeFailed`] if `phrase` is blank or contains any
/// character sequence not representable by `pieces`.
pub fn encode_keyword_tokens(pieces: &[String], phrase: &str) -> Result<String, KwsError> {
    let Some(surface) = normalize_sentencepiece_surface(phrase) else {
        return Err(KwsError::BpeEncodeFailed {
            phrase: phrase.to_owned(),
        });
    };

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

    let tag = keyword_tag(phrase);
    Ok(format!("{} @{tag}", encoded.join(" ")))
}

/// Encode every phrase in `phrases` into a newline-delimited `keywords_buf`
/// via greedy longest-piece matching (fallback when `bpe.model` is absent).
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

fn normalize_sentencepiece_surface(phrase: &str) -> Option<String> {
    let upper = phrase.trim().to_ascii_uppercase();
    if upper.is_empty() {
        return None;
    }

    // SentencePiece surface form: leading `▁` and inter-word spaces as `▁`.
    let mut surface = String::with_capacity(upper.len() + 3);
    for word in upper.split_whitespace() {
        surface.push('▁');
        surface.push_str(word);
    }
    Some(surface)
}

fn keyword_tag(phrase: &str) -> String {
    phrase
        .split_whitespace()
        .map(str::to_ascii_lowercase)
        .collect::<Vec<_>>()
        .join("_")
}

fn invalid_bpe(detail: impl Into<String>) -> KwsError {
    KwsError::InvalidBpeModel {
        detail: detail.into(),
    }
}

struct ParsedSentencePiece<'a> {
    piece: &'a str,
    score: f32,
    piece_type: u64,
}

fn parse_sentence_piece(bytes: &[u8]) -> Result<ParsedSentencePiece<'_>, KwsError> {
    let mut reader = ProtoReader::new(bytes);
    let mut piece = "";
    let mut score = 0.0_f32;
    // SentencePiece proto2 schema defaults `type` to `NORMAL` (1).
    let mut piece_type = PIECE_TYPE_NORMAL;

    while !reader.is_eof() {
        let (field_number, wire_type) = reader.read_tag()?;
        match field_number {
            1 => {
                if wire_type != 2 {
                    return Err(invalid_bpe(format!(
                        "unexpected wire type {wire_type} for SentencePiece.piece"
                    )));
                }
                let raw = reader.read_bytes()?;
                piece = std::str::from_utf8(raw)
                    .map_err(|err| invalid_bpe(format!("invalid UTF-8 in SentencePiece: {err}")))?;
            }
            2 => {
                if wire_type != 5 {
                    return Err(invalid_bpe(format!(
                        "unexpected wire type {wire_type} for SentencePiece.score"
                    )));
                }
                score = f32::from_le_bytes(reader.read_fixed32()?);
            }
            3 => {
                if wire_type != 0 {
                    return Err(invalid_bpe(format!(
                        "unexpected wire type {wire_type} for SentencePiece.type"
                    )));
                }
                piece_type = reader.read_varint()?;
            }
            _ => reader.skip_field(wire_type)?,
        }
    }

    Ok(ParsedSentencePiece {
        piece,
        score,
        piece_type,
    })
}

struct ProtoReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> ProtoReader<'a> {
    const fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    const fn is_eof(&self) -> bool {
        self.pos >= self.buf.len()
    }

    fn read_varint(&mut self) -> Result<u64, KwsError> {
        let mut value = 0_u64;
        for index in 0..10_u32 {
            let Some(&byte) = self.buf.get(self.pos) else {
                return Err(invalid_bpe("truncated protobuf varint"));
            };
            self.pos += 1;
            if index == 9 && (byte & 0x80 != 0 || byte > 1) {
                return Err(invalid_bpe(
                    "protobuf varint exceeds 64-bit / 10-byte limit",
                ));
            }
            value |= u64::from(byte & 0x7f) << (7 * index);
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(invalid_bpe("protobuf varint exceeds 10 bytes"))
    }

    fn read_tag(&mut self) -> Result<(u64, u64), KwsError> {
        let tag = self.read_varint()?;
        let wire_type = tag & 0x07;
        let field_number = tag >> 3;
        if field_number == 0 {
            return Err(invalid_bpe("invalid protobuf field number 0"));
        }
        Ok((field_number, wire_type))
    }

    fn read_bytes(&mut self) -> Result<&'a [u8], KwsError> {
        let len_u64 = self.read_varint()?;
        let len = usize::try_from(len_u64)
            .map_err(|_| invalid_bpe("protobuf length exceeds platform usize"))?;
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| invalid_bpe("protobuf length overflow"))?;
        let slice = self
            .buf
            .get(self.pos..end)
            .ok_or_else(|| invalid_bpe("protobuf length-delimited field exceeds buffer"))?;
        self.pos = end;
        Ok(slice)
    }

    fn read_fixed32(&mut self) -> Result<[u8; 4], KwsError> {
        let end = self
            .pos
            .checked_add(4)
            .ok_or_else(|| invalid_bpe("protobuf fixed32 offset overflow"))?;
        let slice = self
            .buf
            .get(self.pos..end)
            .ok_or_else(|| invalid_bpe("truncated protobuf 32-bit field"))?;
        let bytes: [u8; 4] = slice
            .try_into()
            .map_err(|_| invalid_bpe("truncated protobuf 32-bit field"))?;
        self.pos = end;
        Ok(bytes)
    }

    fn skip_fixed64(&mut self) -> Result<(), KwsError> {
        let end = self
            .pos
            .checked_add(8)
            .ok_or_else(|| invalid_bpe("protobuf fixed64 offset overflow"))?;
        if self.buf.get(self.pos..end).is_none() {
            return Err(invalid_bpe("truncated protobuf 64-bit field"));
        }
        self.pos = end;
        Ok(())
    }

    fn skip_field(&mut self, wire_type: u64) -> Result<(), KwsError> {
        match wire_type {
            0 => {
                self.read_varint()?;
                Ok(())
            }
            1 => self.skip_fixed64(),
            2 => {
                self.read_bytes()?;
                Ok(())
            }
            5 => {
                self.read_fixed32()?;
                Ok(())
            }
            other => Err(invalid_bpe(format!(
                "unsupported protobuf wire type {other}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use super::{UnigramModel, build_keywords_buf, encode_keyword_tokens, parse_token_pieces};
    use crate::KwsError;
    use crate::phrases::DefaultPhrases;

    const GOLDEN_NORMAL_ENTRIES: &[(&str, f32)] = &[
        ("A", -4.7523),
        ("C", -4.6637),
        ("CE", -5.6551),
        ("CH", -5.5599),
        ("E", -4.1970),
        ("G", -5.0245),
        ("H", -6.1748),
        ("I", -5.1948),
        ("IC", -5.8672),
        ("IST", -6.8338),
        ("L", -5.0477),
        ("LE", -5.3425),
        ("LL", -5.5720),
        ("M", -4.5915),
        ("MA", -6.8396),
        ("N", -4.1642),
        ("O", -4.6626),
        ("P", -4.7732),
        ("PP", -7.2884),
        ("R", -4.7055),
        ("RI", -5.5328),
        ("RY", -6.3806),
        ("S", -2.9737),
        ("T", -3.5683),
        ("U", -4.8031),
        ("W", -5.4856),
        ("X", -6.7431),
        ("Y", -4.5183),
        ("▁", -4.6242),
        ("▁A", -3.9358),
        ("▁AND", -4.1423),
        ("▁C", -5.2458),
        ("▁G", -6.1070),
        ("▁GO", -6.4060),
        ("▁HA", -6.8021),
        ("▁HE", -5.3153),
        ("▁HI", -7.7755),
        ("▁HOME", -8.0447),
        ("▁LOVE", -7.7868),
        ("▁ME", -5.7542),
        ("▁MU", -7.2417),
        ("▁NEW", -7.2478),
        ("▁P", -5.8421),
        ("▁PLAY", -8.1964),
        ("▁S", -4.9738),
        ("▁W", -5.7251),
        ("▁WORLD", -7.7007),
        ("▁YEAR", -7.1877),
    ];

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

    fn push_varint(out: &mut Vec<u8>, mut value: u64) {
        loop {
            let mut byte = u8::try_from(value & 0x7f).expect("masked to 7 bits");
            value >>= 7;
            if value != 0 {
                byte |= 0x80;
            }
            out.push(byte);
            if value == 0 {
                break;
            }
        }
    }

    fn push_tag(out: &mut Vec<u8>, field_number: u64, wire_type: u64) {
        push_varint(out, (field_number << 3) | wire_type);
    }

    fn push_len_delimited(out: &mut Vec<u8>, field_number: u64, payload: &[u8]) {
        push_tag(out, field_number, 2);
        push_varint(out, u64::try_from(payload.len()).expect("len fits u64"));
        out.extend_from_slice(payload);
    }

    fn encode_sentence_piece_raw(piece: &[u8], score: f32, piece_type: Option<u64>) -> Vec<u8> {
        let mut sub = Vec::new();
        push_len_delimited(&mut sub, 1, piece);
        push_tag(&mut sub, 2, 5);
        sub.extend_from_slice(&score.to_le_bytes());
        if let Some(ty) = piece_type {
            push_tag(&mut sub, 3, 0);
            push_varint(&mut sub, ty);
        }
        sub
    }

    fn encode_model_proto(entries: &[(&str, f32, Option<u64>)]) -> Vec<u8> {
        let mut buf = Vec::new();
        for &(piece, score, piece_type) in entries {
            let sub = encode_sentence_piece_raw(piece.as_bytes(), score, piece_type);
            push_len_delimited(&mut buf, 1, &sub);
        }
        buf
    }

    fn tokens_txt_from_pieces(pieces: &[&str]) -> String {
        let mut text = String::from("<blk> 0\n<sos/eos> 1\n<unk> 2\n");
        for (idx, piece) in pieces.iter().enumerate() {
            let _ = writeln!(text, "{piece} {}", idx + 3);
        }
        text
    }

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

    #[test]
    fn hey_sally_unigram_viterbi_beats_greedy() {
        let vocab = ["▁HE", "Y", "▁SA", "LL", "▁S", "ALLY"];
        let tokens_txt = tokens_txt_from_pieces(&vocab);
        let pieces = parse_token_pieces(&tokens_txt);

        // Authentic GigaSpeech Unigram log-probs:
        // score(▁S) + score(ALLY) = -12.0050 > score(▁SA) + score(LL) + score(Y) = -17.0192.
        let model_bytes = encode_model_proto(&[
            ("▁HE", -5.3153, Some(1)),
            ("Y", -4.5183, Some(1)),
            ("▁SA", -6.9289, Some(1)),
            ("LL", -5.5720, Some(1)),
            ("▁S", -4.9738, Some(1)),
            ("ALLY", -7.0312, Some(1)),
        ]);

        let greedy = encode_keyword_tokens(&pieces, "hey sally").expect("greedy encode");
        assert_eq!(greedy, "▁HE Y ▁SA LL Y @hey_sally");

        let unigram = UnigramModel::from_bytes(&model_bytes, &pieces).expect("parse bpe.model");
        let viterbi = unigram
            .encode_keyword_tokens("hey sally")
            .expect("viterbi encode");
        assert_eq!(viterbi, "▁HE Y ▁S ALLY @hey_sally");
    }

    #[test]
    fn golden_sherpa_onnx_keyword_encodings() {
        let token_list: Vec<&str> = GOLDEN_NORMAL_ENTRIES.iter().map(|&(p, _)| p).collect();
        let tokens_txt = tokens_txt_from_pieces(&token_list);
        let pieces = parse_token_pieces(&tokens_txt);

        // Include non-NORMAL pieces (UNKNOWN=2, CONTROL=3, BYTE=6), pieces absent
        // from tokens.txt, and extra ModelProto fields (wire types 0, 1, 2, 5)
        // to verify strict filtering and wire-format skipping.
        let mut proto_entries: Vec<(&str, f32, Option<u64>)> = vec![
            ("<unk>", 0.0, Some(2)),
            ("<s>", 0.0, Some(3)),
            ("<0x41>", -0.01, Some(6)),
            // Higher score than NORMAL pieces, but non-NORMAL -> MUST be ignored.
            ("▁HELLO", -0.1, Some(2)),
            ("▁ALEXA", -0.1, Some(3)),
            ("▁CHRISTMAS", -0.1, Some(6)),
            // NORMAL piece absent from tokens.txt -> MUST be ignored.
            ("▁GOOGLE", -0.1, Some(1)),
            ("▁SIRI", -0.1, None),
        ];
        for &(piece, score) in GOLDEN_NORMAL_ENTRIES {
            // Mix explicit type=1 and omitted type (proto2 default = NORMAL).
            let ty = if piece.len() % 2 == 0 { Some(1) } else { None };
            proto_entries.push((piece, score, ty));
        }

        let mut model_bytes = encode_model_proto(&proto_entries);
        // Append non-piece fields in ModelProto of all 4 valid wire types:
        // field 2 (len-delimited trainer_spec), field 3 (varint), field 4 (fixed64), field 5 (fixed32).
        push_len_delimited(&mut model_bytes, 2, b"trainer_spec_blob");
        push_tag(&mut model_bytes, 3, 0);
        push_varint(&mut model_bytes, 42);
        push_tag(&mut model_bytes, 4, 1);
        model_bytes.extend_from_slice(&0x0102_0304_0506_0708_u64.to_le_bytes());
        push_tag(&mut model_bytes, 5, 5);
        model_bytes.extend_from_slice(&1.5_f32.to_le_bytes());

        let unigram = UnigramModel::from_bytes(&model_bytes, &pieces).expect("parse golden model");
        assert_eq!(unigram.len(), GOLDEN_NORMAL_ENTRIES.len());

        let golden = [
            ("HELLO WORLD", "▁HE LL O ▁WORLD @hello_world"),
            ("HI GOOGLE", "▁HI ▁GO O G LE @hi_google"),
            ("HEY SIRI", "▁HE Y ▁S I RI @hey_siri"),
            ("ALEXA", "▁A LE X A @alexa"),
            ("LOVE AND PEACE", "▁LOVE ▁AND ▁P E A CE @love_and_peace"),
            ("PLAY MUSIC", "▁PLAY ▁MU S IC @play_music"),
            ("GO HOME", "▁GO ▁HOME @go_home"),
            ("HAPPY NEW YEAR", "▁HA PP Y ▁NEW ▁YEAR @happy_new_year"),
            (
                "MERRY CHRISTMAS",
                "▁ME R RY ▁ CH R IST MA S @merry_christmas",
            ),
        ];

        for (phrase, expected) in golden {
            let encoded = unigram
                .encode_keyword_tokens(phrase)
                .unwrap_or_else(|err| panic!("failed to encode '{phrase}': {err}"));
            assert_eq!(encoded, expected, "mismatch for phrase '{phrase}'");
        }

        let phrases = DefaultPhrases::from_raw(
            ["hello world", "hey siri"],
            ["go home"],
            ["merry christmas"],
        )
        .expect("valid golden phrases");
        let buf = unigram
            .build_keywords_buf(&phrases)
            .expect("build golden keywords_buf");
        let lines: Vec<&str> = buf.lines().collect();
        assert_eq!(
            lines,
            vec![
                "▁HE LL O ▁WORLD @hello_world",
                "▁HE Y ▁S I RI @hey_siri",
                "▁GO ▁HOME @go_home",
                "▁ME R RY ▁ CH R IST MA S @merry_christmas",
            ]
        );
        assert!(
            !buf.contains('#'),
            "must not emit loose #threshold overrides"
        );
    }

    #[test]
    fn deduplication_non_finite_scores_and_equal_score_tie_break() {
        let vocab = ["▁AB", "▁A", "B"];
        let tokens_txt = tokens_txt_from_pieces(&vocab);
        let pieces = parse_token_pieces(&tokens_txt);

        // Duplicate `▁AB` with lower (-10.0) then higher (-4.0), plus NaN/Inf ignored.
        // Equal total score: score(▁AB) = -4.0 == score(▁A) (-2.0) + score(B) (-2.0).
        // Deterministic tie-break must prefer the longer piece `▁AB`.
        let model_bytes = encode_model_proto(&[
            ("▁AB", -10.0, Some(1)),
            ("▁AB", -4.0, None),
            ("▁AB", f32::NAN, Some(1)),
            ("▁AB", f32::INFINITY, Some(1)),
            ("▁A", -2.0, Some(1)),
            ("B", -2.0, Some(1)),
        ]);

        let unigram = UnigramModel::from_bytes(&model_bytes, &pieces).expect("parse model");
        assert_eq!(unigram.len(), 3);
        assert_eq!(
            unigram.encode_keyword_tokens("ab").expect("encode ab"),
            "▁AB @ab"
        );
    }

    #[test]
    fn malformed_and_truncated_bpe_model_errors_without_panicking() {
        let pieces = parse_token_pieces(SAMPLE_TOKENS);

        // 1. Empty bytes.
        assert!(matches!(
            UnigramModel::from_bytes(&[], &pieces),
            Err(KwsError::InvalidBpeModel { .. })
        ));

        // 2. Truncated varint (MSB set on final byte).
        assert!(matches!(
            UnigramModel::from_bytes(&[0x0a, 0x80], &pieces),
            Err(KwsError::InvalidBpeModel { .. })
        ));

        // 3. Varint > 10 bytes.
        let overlong_varint = [0x80_u8; 11];
        assert!(matches!(
            UnigramModel::from_bytes(&overlong_varint, &pieces),
            Err(KwsError::InvalidBpeModel { .. })
        ));

        // 4. Length-delimited length exceeding buffer.
        let mut truncated_len = Vec::new();
        push_tag(&mut truncated_len, 1, 2);
        push_varint(&mut truncated_len, 100);
        truncated_len.extend_from_slice(&[0x01, 0x02, 0x03]);
        assert!(matches!(
            UnigramModel::from_bytes(&truncated_len, &pieces),
            Err(KwsError::InvalidBpeModel { .. })
        ));

        // 5. Unsupported wire types (3 and 6).
        let mut wire_type_3 = Vec::new();
        push_tag(&mut wire_type_3, 2, 3);
        assert!(matches!(
            UnigramModel::from_bytes(&wire_type_3, &pieces),
            Err(KwsError::InvalidBpeModel { .. })
        ));

        let mut wire_type_6 = Vec::new();
        push_tag(&mut wire_type_6, 2, 6);
        assert!(matches!(
            UnigramModel::from_bytes(&wire_type_6, &pieces),
            Err(KwsError::InvalidBpeModel { .. })
        ));

        // 6. Invalid UTF-8 in SentencePiece.piece.
        let mut bad_utf8_model = Vec::new();
        let bad_sub = encode_sentence_piece_raw(&[0xff, 0xfe, 0xfd], -1.0, Some(1));
        push_len_delimited(&mut bad_utf8_model, 1, &bad_sub);
        assert!(matches!(
            UnigramModel::from_bytes(&bad_utf8_model, &pieces),
            Err(KwsError::InvalidBpeModel { .. })
        ));

        // 7. Valid protobuf containing only CONTROL / UNKNOWN pieces -> zero usable NORMAL pieces.
        let only_non_normal = encode_model_proto(&[
            ("<unk>", 0.0, Some(2)),
            ("<s>", 0.0, Some(3)),
            ("▁HE", -1.0, Some(3)),
        ]);
        assert!(matches!(
            UnigramModel::from_bytes(&only_non_normal, &pieces),
            Err(KwsError::InvalidBpeModel { .. })
        ));

        // 8. Unencodable word returns KwsError::BpeEncodeFailed.
        let small_model = encode_model_proto(&[("▁HE", -5.0, Some(1)), ("Y", -4.0, Some(1))]);
        let unigram = UnigramModel::from_bytes(&small_model, &pieces).expect("valid small model");
        assert_eq!(
            unigram.encode_keyword_tokens("hey zzz"),
            Err(KwsError::BpeEncodeFailed {
                phrase: "hey zzz".to_owned(),
            })
        );
        let custom = DefaultPhrases::with_custom_wake("hey zzz").expect("valid phrase");
        assert_eq!(
            unigram.build_keywords_buf(&custom),
            Err(KwsError::BpeEncodeFailed {
                phrase: "hey zzz".to_owned(),
            })
        );
    }
}
