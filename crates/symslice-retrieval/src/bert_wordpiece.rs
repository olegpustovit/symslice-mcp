//! Token IDs for the bundled BERT WordPiece tokenizer.

use anyhow::{Context, Result};
use rustc_hash::FxHashMap;
use serde::Deserialize;

use crate::bert_unicode::{COMBINING_CLASS, CONTROL, DECOMPOSED, NONSPACING, PUNCTUATION};

#[derive(Debug, Deserialize)]
struct WordPiece {
    vocab: FxHashMap<String, u32>,
    unk_token: String,
    continuing_subword_prefix: String,
    max_input_chars_per_word: usize,
}

#[derive(Debug, Deserialize)]
struct AddedToken {
    content: String,
    id: u32,
    normalized: bool,
    single_word: bool,
}

#[derive(Debug, Deserialize)]
pub(super) struct BertWordPieceTokenizer {
    model: WordPiece,
    added_tokens: Vec<AddedToken>,
}

impl BertWordPieceTokenizer {
    pub(super) fn model_parameters(&self) -> Result<(usize, u32)> {
        let mut lengths: Vec<_> = self.model.vocab.keys().map(String::len).collect();
        let median = lengths.len() / 2;
        let unk = *self
            .model
            .vocab
            .get(&self.model.unk_token)
            .context("missing [UNK]")?;
        Ok((*lengths.select_nth_unstable(median).1, unk))
    }

    pub(super) fn encode(&self, mut text: &str, unk: u32) -> Vec<u32> {
        let mut ids = Vec::new();
        // Isolate literal specials (such as [UNK]) before BERT normalization.
        while let Some((start, token)) = self
            .added_tokens
            .iter()
            .filter(|token| !token.normalized)
            .filter_map(|token| text.find(&token.content).map(|start| (start, token)))
            .min_by_key(|(start, _)| *start)
        {
            self.encode_words(&text[..start], unk, &mut ids);
            ids.push(token.id);
            text = &text[start + token.content.len()..];
        }
        self.encode_words(text, unk, &mut ids);
        ids
    }

    fn encode_words(&self, text: &str, unk: u32, ids: &mut Vec<u32>) {
        let normalized = normalize(text);
        let mut rest = normalized.as_str();
        for token in self.added_tokens.iter().filter(|token| token.normalized) {
            let needle = "[pad]";
            let mut end = 0;
            for (at, _) in rest.match_indices(&needle) {
                let left = rest[..at].chars().next_back();
                let right = rest[at + needle.len()..].chars().next();
                let word = |ch: char| ch.is_alphanumeric() || ch == '_';
                if token.single_word && (left.is_some_and(word) || right.is_some_and(word)) {
                    continue;
                }
                self.encode_normalized(&rest[end..at], unk, ids);
                ids.push(token.id);
                end = at + needle.len();
            }
            rest = &rest[end..];
        }
        self.encode_normalized(rest, unk, ids);
    }

    fn encode_normalized(&self, normalized: &str, unk: u32, ids: &mut Vec<u32>) {
        let mut start = 0;
        let mut continuation = self.model.continuing_subword_prefix.clone();
        for (index, ch) in normalized.char_indices() {
            let punctuation = ch.is_ascii_punctuation() || in_ranges(ch, PUNCTUATION);
            if ch.is_whitespace() || punctuation {
                self.wordpiece(&normalized[start..index], unk, ids, &mut continuation);
                start = index + ch.len_utf8();
                if punctuation {
                    self.wordpiece(&normalized[index..start], unk, ids, &mut continuation);
                }
            }
        }
        self.wordpiece(&normalized[start..], unk, ids, &mut continuation);
    }

    fn wordpiece(&self, word: &str, unk: u32, ids: &mut Vec<u32>, continuation: &mut String) {
        if word.chars().count() > self.model.max_input_chars_per_word {
            ids.push(unk);
            return;
        }
        let initial_len = ids.len();
        let mut start = 0;
        while start < word.len() {
            let mut end = word.len();
            loop {
                if start == end {
                    // A word is either fully matched or represented by one unknown ID.
                    ids.truncate(initial_len);
                    ids.push(unk);
                    return;
                }
                let piece = &word[start..end];
                let key = if start == 0 {
                    piece
                } else {
                    continuation.truncate(self.model.continuing_subword_prefix.len());
                    continuation.push_str(piece);
                    continuation.as_str()
                };
                if let Some(&id) = self.model.vocab.get(key) {
                    ids.push(id);
                    start = end;
                    break;
                }
                end -= piece.chars().next_back().map_or(0, char::len_utf8);
            }
        }
    }
}

fn in_ranges(ch: char, ranges: &[(u32, u32)]) -> bool {
    let code = u32::from(ch);
    let index = ranges.partition_point(|&(_, end)| end < code);
    ranges.get(index).is_some_and(|&(start, _)| code >= start)
}

fn normalize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending = Vec::new();
    for ch in text.chars() {
        if ch == '\u{fffd}' || (in_ranges(ch, CONTROL) && !matches!(ch, '\t' | '\r' | '\n')) {
            continue;
        }
        if ch.is_whitespace() {
            push_decomposed(' ', &mut pending, &mut out);
        } else if is_chinese(ch) {
            push_decomposed(' ', &mut pending, &mut out);
            decompose(ch, &mut pending, &mut out);
            push_decomposed(' ', &mut pending, &mut out);
        } else {
            decompose(ch, &mut pending, &mut out);
        }
    }
    flush_marks(&mut pending, &mut out);
    out
}

fn is_chinese(ch: char) -> bool {
    matches!(u32::from(ch),
        0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0x20000..=0x2A6DF |
        0x2A700..=0x2B73F | 0x2B740..=0x2B81F | 0x2B920..=0x2CEAF |
        0xF900..=0xFAFF | 0x2F800..=0x2FA1F)
}

fn decompose(ch: char, pending: &mut Vec<(u8, char)>, out: &mut String) {
    if ch.is_ascii() {
        push_decomposed(ch, pending, out);
    } else if let Ok(index) = DECOMPOSED.binary_search_by_key(&ch, |&(c, _)| c) {
        for part in DECOMPOSED[index].1.chars() {
            push_decomposed(part, pending, out);
        }
    } else if matches!(ch, '\u{ac00}'..='\u{d7a3}') {
        // Unicode's algorithmic canonical decomposition of Hangul syllables.
        let syllable = u32::from(ch) - 0xAC00;
        let lead = 0x1100 + syllable / 588;
        let vowel = 0x1161 + syllable % 588 / 28;
        let trailing = (syllable % 28 != 0).then_some(0x11A7 + syllable % 28);
        for code in [lead, vowel].into_iter().chain(trailing) {
            if let Some(part) = char::from_u32(code) {
                push_decomposed(part, pending, out);
            }
        }
    } else {
        push_decomposed(ch, pending, out);
    }
}

fn push_decomposed(ch: char, pending: &mut Vec<(u8, char)>, out: &mut String) {
    if ch.is_ascii() {
        flush_marks(pending, out);
        out.push(ch.to_ascii_lowercase());
        return;
    }
    let class = COMBINING_CLASS
        .binary_search_by_key(&ch, |&(c, _)| c)
        .map_or(0, |index| COMBINING_CLASS[index].1);
    if class == 0 {
        flush_marks(pending, out);
    }
    if !in_ranges(ch, NONSPACING) {
        if class == 0 {
            out.extend(ch.to_lowercase());
        } else {
            pending.push((class, ch));
        }
    }
}

fn flush_marks(pending: &mut Vec<(u8, char)>, out: &mut String) {
    pending.sort_by_key(|&(class, _)| class);
    for (_, ch) in pending.drain(..) {
        out.extend(ch.to_lowercase());
    }
}
