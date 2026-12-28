//! Text helpers that match the Python edition.
//!
//! Fingerprints are stored in the state database and compared across versions,
//! so whitespace handling has to agree with Python's `str.strip` and `re`.

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::{Regex, RegexBuilder};

/// `str.isspace`: Unicode White_Space plus the four ASCII separator controls.
fn is_space(character: char) -> bool {
    character.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&character)
}

pub fn strip(value: &str) -> &str {
    value.trim_matches(is_space)
}

pub fn rstrip(value: &str) -> &str {
    value.trim_end_matches(is_space)
}

pub fn normalize_newlines(value: &str) -> String {
    value.replace("\r\n", "\n").replace('\r', "\n")
}

/// Replace the characters that only Rust counts as part of a word.
///
/// Combining marks and emoji variation selectors are `\w` in Rust but not in
/// Python, so `\b` would miss "내일" right after "❤\u{fe0f}". Use this before
/// matching patterns that contain `\b` and consist of literals, `\d` and `\s`.
pub fn mask_extra_word_characters(value: &str) -> Cow<'_, str> {
    static EXTRA: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[\w--[\p{L}\p{N}_]]").expect("valid pattern"));
    EXTRA.replace_all(value, "\u{fffd}")
}

/// Compile a pattern whose `\s` and `\w` cover the same characters as Python's.
pub fn pattern(source: &str) -> Regex {
    build(source, false)
}

pub fn pattern_ignore_case(source: &str) -> Regex {
    build(source, true)
}

fn build(source: &str, ignore_case: bool) -> Regex {
    let source = source
        .replace(r"\s", r"[\s\x1c-\x1f]")
        .replace(r"\w", r"[\p{L}\p{N}_]");
    RegexBuilder::new(&source)
        .case_insensitive(ignore_case)
        .build()
        .expect("built-in pattern is valid")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_matches_python_whitespace() {
        assert_eq!(strip("\u{1c}\u{a0} 안녕 \u{3000}\u{1f}"), "안녕");
        assert_eq!(strip("\u{200b}안녕"), "\u{200b}안녕");
        assert!(pattern(r"^a\sb$").is_match("a\u{1d}b"));
    }
}
