//! Incremental sentence chunker and markdown speech sanitizer for streaming TTS.
//!
//! Buffers streamed LLM token deltas and flushes natural speech phrases at
//! sentence boundaries (`.`, `!`, `?`, `\n`) or clause boundaries once enough
//! text has accumulated (`24` chars for the low-latency first chunk, `40` chars
//! thereafter), stripping markdown formatting so TTS never speaks `"asterisk"`.

/// Tuning parameters for [`SentenceChunker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SentenceChunkerConfig {
    /// Minimum sanitized characters before flushing the very first clause chunk (default `24`).
    pub first_chunk_min_chars: usize,
    /// Minimum sanitized characters before flushing subsequent clause chunks (default `40`).
    pub subsequent_min_chars: usize,
    /// Hard maximum characters buffered before splitting on whitespace (default `220`).
    pub max_chunk_chars: usize,
}

impl Default for SentenceChunkerConfig {
    fn default() -> Self {
        Self {
            first_chunk_min_chars: 24,
            subsequent_min_chars: 40,
            max_chunk_chars: 220,
        }
    }
}

/// Incrementally splits streamed LLM text deltas into natural TTS chunks.
#[derive(Debug, Clone, Default)]
pub struct SentenceChunker {
    config: SentenceChunkerConfig,
    buffer: String,
    emitted_count: usize,
}

impl SentenceChunker {
    /// Create a chunker with custom threshold settings.
    #[must_use]
    pub const fn new(config: SentenceChunkerConfig) -> Self {
        Self {
            config,
            buffer: String::new(),
            emitted_count: 0,
        }
    }

    /// Number of speech chunks emitted since construction or last [`Self::reset`].
    #[must_use]
    pub const fn emitted_count(&self) -> usize {
        self.emitted_count
    }

    /// Clear buffered text and reset chunk counters.
    pub fn reset(&mut self) {
        self.buffer.clear();
        self.emitted_count = 0;
    }

    /// Append one streamed LLM delta and return any ready sanitized speech chunks.
    pub fn push_delta(&mut self, delta: &str) -> Vec<String> {
        if delta.is_empty() {
            return Vec::new();
        }
        self.buffer.push_str(delta);

        let mut ready = Vec::new();
        while let Some(split_idx) = self.find_split_point() {
            let prefix = self.buffer[..split_idx].to_owned();
            let remainder = self.buffer[split_idx..].trim_start().to_owned();
            self.buffer = remainder;

            let cleaned = sanitize_for_speech(&prefix);
            if !cleaned.is_empty() {
                self.emitted_count += 1;
                ready.push(cleaned);
            }
        }
        ready
    }

    /// Flush any remaining buffered text at the end of the LLM stream.
    #[must_use]
    pub fn flush_remainder(&mut self) -> Option<String> {
        if self.buffer.is_empty() {
            return None;
        }
        let raw = std::mem::take(&mut self.buffer);
        let cleaned = sanitize_for_speech(&raw);
        if cleaned.is_empty() {
            None
        } else {
            self.emitted_count += 1;
            Some(cleaned)
        }
    }

    const fn active_clause_min_chars(&self) -> usize {
        if self.emitted_count == 0 {
            self.config.first_chunk_min_chars
        } else {
            self.config.subsequent_min_chars
        }
    }

    fn find_split_point(&self) -> Option<usize> {
        let min_clause_chars = self.active_clause_min_chars();
        let bytes = self.buffer.as_bytes();
        let mut iter = self.buffer.char_indices().peekable();
        let mut prev_char: Option<char> = None;

        while let Some((idx, ch)) = iter.next() {
            let end_idx = idx + ch.len_utf8();
            let next_char = iter.peek().map(|&(_, c)| c);

            // 1. Newline boundary.
            if ch == '\n' {
                return Some(end_idx);
            }

            // 2. Hard sentence-ending punctuation ('.', '!', '?').
            if matches!(ch, '.' | '!' | '?') {
                // Skip repeated punctuation inside ellipses or "?!", flushing at the final char.
                if matches!(next_char, Some('.' | '!' | '?')) {
                    prev_char = Some(ch);
                    continue;
                }

                // Avoid splitting decimal numbers like "3.14" or domain names mid-token.
                if ch == '.' {
                    let prev_is_digit = prev_char.is_some_and(|c| c.is_ascii_digit());
                    let next_is_alnum = next_char.is_some_and(char::is_alphanumeric);
                    if next_is_alnum || (prev_is_digit && next_char.is_none()) {
                        prev_char = Some(ch);
                        continue;
                    }
                }

                // Include trailing closing quote/bracket if immediately present.
                let mut split = end_idx;
                if matches!(next_char, Some('"' | '\'' | ')' | ']')) {
                    if let Some((q_idx, q_ch)) = iter.peek().copied() {
                        split = q_idx + q_ch.len_utf8();
                    }
                }

                let followed_by_ws_or_end = split >= bytes.len()
                    || self.buffer[split..]
                        .chars()
                        .next()
                        .is_some_and(char::is_whitespace);
                if followed_by_ws_or_end {
                    return Some(split);
                }
            }

            // 3. Clause boundaries once minimum low-latency threshold is met.
            if matches!(ch, ',' | ';' | ':' | '—' | '–') {
                let followed_by_ws = next_char.is_some_and(char::is_whitespace);
                if followed_by_ws {
                    let candidate = sanitize_for_speech(&self.buffer[..end_idx]);
                    if candidate.chars().count() >= min_clause_chars {
                        return Some(end_idx);
                    }
                }
            }

            prev_char = Some(ch);
        }

        // 4. Safety cap for long unpunctuated streams: split at the last whitespace within cap.
        if self.buffer.chars().count() >= self.config.max_chunk_chars {
            let mut last_ws_end = None;
            for (count, (idx, ch)) in self.buffer.char_indices().enumerate() {
                if count >= self.config.max_chunk_chars {
                    break;
                }
                if ch.is_whitespace() {
                    last_ws_end = Some(idx + ch.len_utf8());
                }
            }
            if let Some(split) = last_ws_end {
                return Some(split);
            }
        }

        None
    }
}

/// Strip markdown markup (`*`, `` ` ``, `~`, heading `#`, link URLs) and normalize
/// whitespace so TTS engines speak clean prose rather than punctuation names.
#[must_use]
pub fn sanitize_for_speech(raw: &str) -> String {
    let unlinked = strip_markdown_links(raw);

    let mut out = String::with_capacity(unlinked.len());
    let chars: Vec<char> = unlinked.chars().collect();
    let len = chars.len();
    let mut i = 0;

    while i < len {
        let ch = chars[i];
        match ch {
            // Strip asterisks, backticks, and strikethrough tildes unconditionally.
            '*' | '`' | '~' => {}
            // Strip markdown heading hashes (e.g. "#", "##", "### ") at line/token starts.
            '#' => {
                let prev_is_hash_or_ws =
                    i == 0 || chars[i - 1] == '#' || chars[i - 1].is_whitespace();
                let next_is_hash_or_ws =
                    i + 1 >= len || chars[i + 1] == '#' || chars[i + 1].is_whitespace();
                if !(prev_is_hash_or_ws && next_is_hash_or_ws) {
                    out.push(ch);
                }
            }
            // Strip markdown italic underscores around words, convert snake_case to space.
            '_' => {
                let prev_word = i > 0 && chars[i - 1].is_alphanumeric();
                let next_word = i + 1 < len && chars[i + 1].is_alphanumeric();
                if prev_word && next_word {
                    out.push(' ');
                }
            }
            // Collapse any whitespace (newlines, tabs, multiple spaces) into single ASCII space.
            c if c.is_whitespace() => {
                if !out.is_empty() && !out.ends_with(' ') {
                    out.push(' ');
                }
            }
            other => out.push(other),
        }
        i += 1;
    }

    let trimmed = out.trim();
    // Avoid emitting chunks containing only leftover punctuation/bullets.
    if trimmed.chars().any(char::is_alphanumeric) {
        trimmed.to_owned()
    } else {
        String::new()
    }
}

/// Replace inline markdown links `[label](https://...)` with `label`.
fn strip_markdown_links(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(open_bracket) = rest.find('[') {
        out.push_str(&rest[..open_bracket]);
        let after_open = &rest[open_bracket + 1..];
        if let Some(mid) = after_open.find("](") {
            let label = &after_open[..mid];
            let after_mid = &after_open[mid + 2..];
            if let Some(close_paren) = after_mid.find(')') {
                out.push_str(label);
                rest = &after_mid[close_paren + 1..];
                continue;
            }
        }
        out.push('[');
        rest = after_open;
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::{SentenceChunker, SentenceChunkerConfig, sanitize_for_speech};

    #[test]
    fn chunker_splits_streamed_sentences_and_flushes_remainder() {
        let mut chunker = SentenceChunker::default();
        let mut chunks = Vec::new();

        for delta in [
            "Hello ",
            "there! ",
            "The value is 3.",
            "14 right now. ",
            "Final part",
        ] {
            chunks.extend(chunker.push_delta(delta));
        }
        if let Some(rem) = chunker.flush_remainder() {
            chunks.push(rem);
        }

        assert_eq!(
            chunks,
            vec!["Hello there!", "The value is 3.14 right now.", "Final part",]
        );
    }

    #[test]
    fn chunker_uses_low_latency_clause_boundary_for_first_chunk_then_longer_threshold() {
        let mut chunker = SentenceChunker::new(SentenceChunkerConfig {
            first_chunk_min_chars: 24,
            subsequent_min_chars: 40,
            max_chunk_chars: 220,
        });

        let c1 = chunker.push_delta("Sure thing, here is a quick update, ");
        assert_eq!(c1, vec!["Sure thing, here is a quick update,"]);

        // Second chunk is shorter than 40 chars after comma -> should buffer until longer.
        let c2 = chunker.push_delta("short clause, ");
        assert_eq!(c2, Vec::<String>::new());

        let c3 = chunker.push_delta("and now we add plenty more words before pausing, ");
        assert_eq!(
            c3,
            vec!["short clause, and now we add plenty more words before pausing,"]
        );
    }

    #[test]
    fn sanitize_strips_markdown_asterisks_backticks_headings_and_links() {
        assert_eq!(
            sanitize_for_speech("## **Bold** reply with `cargo test` and *italics*"),
            "Bold reply with cargo test and italics"
        );
        assert_eq!(
            sanitize_for_speech("See [Softwake docs](https://example.com) and _emphasis_."),
            "See Softwake docs and emphasis."
        );
        assert_eq!(sanitize_for_speech("*** ```"), "");
    }
}
