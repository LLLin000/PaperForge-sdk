//! Text folding, Unicode normalization, tokenization, and object ID parsing.
//!
//! Mirrors the normalization contract of `paperforge/services/pdf_grounding.py`
//! and `paperforge/retrieval/grounding.py` with zero external dependencies and
//! ASCII fast paths for microsecond latency.

use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// Parsed academic figure or table reference kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ObjectKind {
    Figure,
    Table,
}

impl ObjectKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Figure => "figure",
            Self::Table => "table",
        }
    }
}

/// Canonical normalized object identifier (e.g. `("figure", "2a")`, `("table", "s1")`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ParsedObjectId {
    pub kind: ObjectKind,
    /// Lowercase normalized suffix with leading zeros stripped before digits (e.g. `"1"`, `"2a"`, `"s1"`).
    pub number: String,
}

impl ParsedObjectId {
    pub fn canonical_string(&self) -> String {
        format!("{}_{}", self.kind.as_str(), self.number)
    }
}

/// Unwrap `$...$` inline LaTeX math delimiters while preserving their inner content.
pub fn unwrap_latex_math(input: &str) -> String {
    if !input.contains('$') {
        return input.to_owned();
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' {
            // Find matching closing '$' that is non-empty (matches \$([^$]+)\$).
            let rest = &input[i + 1..];
            if let Some(rel_end) = rest.find('$') {
                if rel_end > 0 {
                    out.push_str(&rest[..rel_end]);
                    i += rel_end + 2;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Fold a single Unicode character into lowercase alphanumeric output.
///
/// Strips soft hyphens (`\u{00ad}`) and zero-width characters (`\u{200b}`, `\u{200c}`,
/// `\u{200d}`, `\u{2060}`, `\u{feff}`), expands typographic ligatures
/// (`ﬁ`/`ﬂ`/`ﬃ`/`ﬄ`/`ﬀ`/`ﬅ`/`ﬆ`), normalizes Greek micro (`μ`/`µ` -> `'u'`),
/// folds common Latin accented characters to ASCII, and drops non-alphanumeric
/// punctuation (dashes, smart quotes, whitespace, symbols).
pub fn fold_char(ch: char, out: &mut String) {
    // Ultra-fast ASCII path covers >98% of biomedical PDF text.
    if ch.is_ascii() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        }
        return;
    }

    match ch {
        // Soft hyphen and zero-width / BOM chars
        '\u{00ad}' | '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{2060}' | '\u{feff}' => {}
        // Greek micro / mu sign
        'μ' | 'µ' | 'Μ' => out.push('u'),
        // Typographic ligatures
        'ﬀ' => out.push_str("ff"),
        'ﬁ' => out.push_str("fi"),
        'ﬂ' => out.push_str("fl"),
        'ﬃ' => out.push_str("ffi"),
        'ﬄ' => out.push_str("ffl"),
        'ﬅ' | 'ﬆ' => out.push_str("st"),
        // Dashes, minus, smart quotes, primes, non-breaking spaces (dropped in alnum fold)
        '−'
        | '–'
        | '—'
        | '‐'
        | '‑'
        | '‒'
        | '―'
        | '‘'
        | '’'
        | '‚'
        | '‛'
        | '“'
        | '”'
        | '„'
        | '‟'
        | '′'
        | '″'
        | '\u{00a0}'
        | '\u{2000}'..='\u{200a}'
        | '\u{202f}'
        | '\u{205f}'
        | '\u{3000}' => {}
        // Superscript/subscript digits (NFKC equivalents)
        '⁰' | '₀' => out.push('0'),
        '¹' | '₁' => out.push('1'),
        '²' | '₂' => out.push('2'),
        '³' | '₃' => out.push('3'),
        '⁴' | '₄' => out.push('4'),
        '⁵' | '₅' => out.push('5'),
        '⁶' | '₆' => out.push('6'),
        '⁷' | '₇' => out.push('7'),
        '⁸' | '₈' => out.push('8'),
        '⁹' | '₉' => out.push('9'),
        // Fullwidth ASCII letters/digits (NFKC equivalents)
        '\u{ff10}'..='\u{ff19}' => {
            if let Some(c) = char::from_u32((ch as u32) - 0xff10 + b'0' as u32) {
                out.push(c);
            }
        }
        '\u{ff21}'..='\u{ff3a}' => {
            if let Some(c) = char::from_u32((ch as u32) - 0xff21 + b'a' as u32) {
                out.push(c);
            }
        }
        '\u{ff41}'..='\u{ff5a}' => {
            if let Some(c) = char::from_u32((ch as u32) - 0xff41 + b'a' as u32) {
                out.push(c);
            }
        }
        // Common Latin-1 & Extended-A accented character folding
        _ => {
            if let Some(folded) = fold_latin_accent(ch) {
                out.push_str(folded);
            } else if ch.is_alphanumeric() {
                for lc in ch.to_lowercase() {
                    out.push(lc);
                }
            }
        }
    }
}

/// Normalize a character for tokenization (preserves word-separating punctuation as ASCII
/// equivalents, normalizes dashes/quotes/ligatures/micro/accents, strips invisible chars).
pub fn normalize_char_for_tokens(ch: char, out: &mut String) {
    if ch.is_ascii() {
        out.push(ch.to_ascii_lowercase());
        return;
    }

    match ch {
        '\u{00ad}' | '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{2060}' | '\u{feff}' => {}
        'μ' | 'µ' | 'Μ' => out.push('u'),
        'ﬀ' => out.push_str("ff"),
        'ﬁ' => out.push_str("fi"),
        'ﬂ' => out.push_str("fl"),
        'ﬃ' => out.push_str("ffi"),
        'ﬄ' => out.push_str("ffl"),
        'ﬅ' | 'ﬆ' => out.push_str("st"),
        '−' | '–' | '—' | '‐' | '‑' | '‒' | '―' => out.push('-'),
        '‘' | '’' | '‚' | '‛' | '′' => out.push('\''),
        '“' | '”' | '„' | '‟' | '″' => out.push('"'),
        '\u{00a0}' | '\u{2000}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}' => {
            out.push(' ')
        }
        '⁰' | '₀' => out.push('0'),
        '¹' | '₁' => out.push('1'),
        '²' | '₂' => out.push('2'),
        '³' | '₃' => out.push('3'),
        '⁴' | '₄' => out.push('4'),
        '⁵' | '₅' => out.push('5'),
        '⁶' | '₆' => out.push('6'),
        '⁷' | '₇' => out.push('7'),
        '⁸' | '₈' => out.push('8'),
        '⁹' | '₉' => out.push('9'),
        '\u{ff10}'..='\u{ff19}' => {
            if let Some(c) = char::from_u32((ch as u32) - 0xff10 + b'0' as u32) {
                out.push(c);
            }
        }
        '\u{ff21}'..='\u{ff3a}' => {
            if let Some(c) = char::from_u32((ch as u32) - 0xff21 + b'a' as u32) {
                out.push(c);
            }
        }
        '\u{ff41}'..='\u{ff5a}' => {
            if let Some(c) = char::from_u32((ch as u32) - 0xff41 + b'a' as u32) {
                out.push(c);
            }
        }
        _ => {
            if let Some(folded) = fold_latin_accent(ch) {
                out.push_str(folded);
            } else {
                for lc in ch.to_lowercase() {
                    out.push(lc);
                }
            }
        }
    }
}

fn fold_latin_accent(ch: char) -> Option<&'static str> {
    Some(match ch {
        'À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å' | 'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'Ā' | 'ā' | 'Ă'
        | 'ă' | 'Ą' | 'ą' => "a",
        'Æ' | 'æ' => "ae",
        'Ç' | 'ç' | 'Ć' | 'ć' | 'Ĉ' | 'ĉ' | 'Ċ' | 'ċ' | 'Č' | 'č' => "c",
        'Ď' | 'ď' | 'Đ' | 'đ' => "d",
        'È' | 'É' | 'Ê' | 'Ë' | 'è' | 'é' | 'ê' | 'ë' | 'Ē' | 'ē' | 'Ĕ' | 'ĕ' | 'Ė' | 'ė' | 'Ę'
        | 'ę' | 'Ě' | 'ě' => "e",
        'Ĝ' | 'ĝ' | 'Ğ' | 'ğ' | 'Ġ' | 'ġ' | 'Ģ' | 'ģ' => "g",
        'Ĥ' | 'ĥ' | 'Ħ' | 'ħ' => "h",
        'Ì' | 'Í' | 'Î' | 'Ï' | 'ì' | 'í' | 'î' | 'ï' | 'Ĩ' | 'ĩ' | 'Ī' | 'ī' | 'Ĭ' | 'ĭ' | 'Į'
        | 'į' | 'İ' | 'ı' => "i",
        'Ĳ' | 'ĳ' => "ij",
        'Ĵ' | 'ĵ' => "j",
        'Ķ' | 'ķ' => "k",
        'Ĺ' | 'ĺ' | 'Ļ' | 'ļ' | 'Ľ' | 'ľ' | 'Ŀ' | 'ŀ' | 'Ł' | 'ł' => "l",
        'Ñ' | 'ñ' | 'Ń' | 'ń' | 'Ņ' | 'ņ' | 'Ň' | 'ň' => "n",
        'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' | 'Ø' | 'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'Ō' | 'ō' | 'Ŏ'
        | 'ŏ' | 'Ő' | 'ő' => "o",
        'Œ' | 'œ' => "oe",
        'Ŕ' | 'ŕ' | 'Ŗ' | 'ŗ' | 'Ř' | 'ř' => "r",
        'Ś' | 'ś' | 'Ŝ' | 'ŝ' | 'Ş' | 'ş' | 'Š' | 'š' => "s",
        'ß' => "ss",
        'Ţ' | 'ţ' | 'Ť' | 'ť' | 'Ŧ' | 'ŧ' => "t",
        'Ù' | 'Ú' | 'Û' | 'Ü' | 'ù' | 'ú' | 'û' | 'ü' | 'Ũ' | 'ũ' | 'Ū' | 'ū' | 'Ŭ' | 'ŭ' | 'Ů'
        | 'ů' | 'Ű' | 'ű' | 'Ų' | 'ų' => "u",
        'Ŵ' | 'ŵ' => "w",
        'Ý' | 'ý' | 'ÿ' | 'Ŷ' | 'ŷ' | 'Ÿ' => "y",
        'Ź' | 'ź' | 'Ż' | 'ż' | 'Ž' | 'ž' => "z",
        _ => return None,
    })
}

/// Normalize text for display/matching comparisons (unwraps `$math$`, normalizes
/// ligatures/micro/dashes/smart-quotes/accents, lowercases, strips zero-width chars).
pub fn normalize_text(text: &str) -> String {
    let unwrapped = if text.contains('$') {
        unwrap_latex_math(text)
    } else {
        text.to_owned()
    };
    let mut out = String::with_capacity(unwrapped.len());
    for ch in unwrapped.chars() {
        normalize_char_for_tokens(ch, &mut out);
    }
    out
}

/// Fold text into a lowercase alphanumeric stream matching `_fold_text` in `pdf_grounding.py`.
pub fn fold_text(text: &str) -> String {
    if text.is_ascii() && !text.contains('$') {
        let mut out = String::with_capacity(text.len());
        for &b in text.as_bytes() {
            if b.is_ascii_alphanumeric() {
                out.push(b.to_ascii_lowercase() as char);
            }
        }
        return out;
    }
    let unwrapped = if text.contains('$') {
        unwrap_latex_math(text)
    } else {
        text.to_owned()
    };
    let mut out = String::with_capacity(unwrapped.len());
    for ch in unwrapped.chars() {
        fold_char(ch, &mut out);
    }
    out
}

/// Fold text while tracking each output character's source character offset in `text`.
///
/// The returned `raw_char_map` has length `folded.chars().count()`, where
/// `raw_char_map[i]` is the 0-based `char` index in the original `text` that
/// produced the `i`-th character of `folded`.
///
/// Note: LaTeX `$` delimiters are skipped in place so source offsets remain exact.
pub fn fold_text_with_map(text: &str) -> (String, Vec<u32>) {
    let mut folded = String::with_capacity(text.len());
    let mut raw_map = Vec::with_capacity(text.len());
    let mut buf = String::with_capacity(8);

    // Precompute matching '$' positions to skip only valid $...$ pairs (matching unwrap_latex_math).
    let skip_dollars: Vec<bool> = if text.contains('$') {
        let chars: Vec<(usize, char)> = text.char_indices().collect();
        let mut flags = vec![false; chars.len()];
        let mut i = 0;
        while i < chars.len() {
            if chars[i].1 == '$' {
                let mut found = None;
                for (j, &(_, c)) in chars.iter().enumerate().skip(i + 1) {
                    if c == '$' {
                        if j > i + 1 {
                            found = Some(j);
                        }
                        break;
                    }
                }
                if let Some(j) = found {
                    flags[i] = true;
                    flags[j] = true;
                    i = j + 1;
                    continue;
                }
            }
            i += 1;
        }
        flags
    } else {
        Vec::new()
    };

    for (raw_idx, ch) in text.chars().enumerate() {
        if !skip_dollars.is_empty() && skip_dollars[raw_idx] {
            continue;
        }
        if ch.is_ascii() {
            if ch.is_ascii_alphanumeric() {
                folded.push(ch.to_ascii_lowercase());
                raw_map.push(raw_idx as u32);
            }
            continue;
        }
        buf.clear();
        fold_char(ch, &mut buf);
        for fc in buf.chars() {
            folded.push(fc);
            raw_map.push(raw_idx as u32);
        }
    }

    (folded, raw_map)
}

#[inline]
pub fn is_cjk_ideograph(ch: char) -> bool {
    ('\u{4e00}'..='\u{9fff}').contains(&ch)
}

/// Extract unique word tokens (`[a-z0-9]{2,}`) and CJK bigrams (or single CJK char).
/// Matches `_text_tokens` in `pdf_grounding.py`.
pub fn tokenize(text: &str) -> HashSet<String> {
    tokenize_inner(text, false)
}

/// Extract unique word tokens (`[a-z0-9]{2,}|\d+`) and CJK bigrams (or single CJK char).
/// Matches `_text_tokens` in `retrieval/grounding.py`.
pub fn tokenize_with_digits(text: &str) -> HashSet<String> {
    tokenize_inner(text, true)
}

fn tokenize_inner(text: &str, include_single_digits: bool) -> HashSet<String> {
    let norm = normalize_text(text);
    let mut tokens = HashSet::new();
    let mut word_start: Option<usize> = None;
    let mut word_is_digit = true;
    let mut cjk: Vec<char> = Vec::new();

    for (idx, ch) in norm.char_indices() {
        if ch.is_ascii_alphanumeric() {
            if word_start.is_none() {
                word_start = Some(idx);
                word_is_digit = true;
            }
            if !ch.is_ascii_digit() {
                word_is_digit = false;
            }
        } else {
            if let Some(start) = word_start.take() {
                let slice = &norm[start..idx];
                if slice.len() >= 2 || (include_single_digits && word_is_digit) {
                    tokens.insert(slice.to_owned());
                }
            }
            if is_cjk_ideograph(ch) {
                cjk.push(ch);
            }
        }
    }
    if let Some(start) = word_start {
        let slice = &norm[start..];
        if slice.len() >= 2 || (include_single_digits && word_is_digit) {
            tokens.insert(slice.to_owned());
        }
    }

    if cjk.len() == 1 {
        tokens.insert(cjk[0].to_string());
    } else if cjk.len() >= 2 {
        let mut bigram = String::with_capacity(8);
        for win in cjk.windows(2) {
            bigram.clear();
            bigram.push(win[0]);
            bigram.push(win[1]);
            tokens.insert(bigram.clone());
        }
    }
    tokens
}

/// Tokenize into a sorted, deduplicated `Vec<String>` (cache-friendly for fast intersection).
pub fn tokenize_vec(text: &str) -> Vec<String> {
    let mut vec: Vec<String> = tokenize(text).into_iter().collect();
    vec.sort_unstable();
    vec
}

/// Parse a figure or table reference (`Fig. 2a`, `figure_2`, `Table S1`, `tbl-3`, `F01`, etc.).
///
/// Matches `_parse_object_id` in `pdf_grounding.py`, returning `None` if `raw` does not match
/// a recognized figure or table identifier.
pub fn parse_object_id(raw: &str) -> Option<ParsedObjectId> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();

    // Try longest prefixes first so "figure" matches before "fig" before "f".
    const FIG_PREFIXES: &[&str] = &["figure", "fig", "f"];
    const TBL_PREFIXES: &[&str] = &["table", "tbl", "tab", "t"];

    if let Some(suffix) = match_object_prefix(&lower, FIG_PREFIXES) {
        if let Some(num) = normalize_object_suffix(suffix) {
            return Some(ParsedObjectId {
                kind: ObjectKind::Figure,
                number: num,
            });
        }
    }
    if let Some(suffix) = match_object_prefix(&lower, TBL_PREFIXES) {
        if let Some(num) = normalize_object_suffix(suffix) {
            return Some(ParsedObjectId {
                kind: ObjectKind::Table,
                number: num,
            });
        }
    }
    None
}

/// Normalize a figure/table ID string into canonical `"figure_<num>"` or `"table_<num>"`.
pub fn normalize_object_id(raw: &str) -> Option<String> {
    parse_object_id(raw).map(|parsed| parsed.canonical_string())
}

fn match_object_prefix<'a>(lower: &'a str, prefixes: &[&str]) -> Option<&'a str> {
    for prefix in prefixes {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let trimmed = rest.trim_start_matches(['_', '-', '.', ' ', '\t']);
            if !trimmed.is_empty() {
                // Ensure the separator was explicit or the suffix starts with a digit
                // (prevents words like "findings" matching prefix "f").
                let had_sep = trimmed.len() < rest.len();
                let starts_digit = trimmed
                    .as_bytes()
                    .first()
                    .is_some_and(|b| b.is_ascii_digit());
                if had_sep || starts_digit {
                    return Some(trimmed);
                }
            }
        }
    }
    None
}

/// Validate and normalize suffix matching `[a-z]?\d+[a-z]?` with leading zeros stripped before digits.
fn normalize_object_suffix(suffix: &str) -> Option<String> {
    let bytes = suffix.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let mut i = 0;
    let lead_alpha = if bytes[i].is_ascii_alphabetic() {
        i += 1;
        true
    } else {
        false
    };
    let digit_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == digit_start {
        return None;
    }
    let digit_end = i;
    if i < bytes.len() && bytes[i].is_ascii_alphabetic() {
        i += 1;
    }
    if i != bytes.len() {
        return None;
    }

    let mut digits = &suffix[digit_start..digit_end];
    while digits.len() > 1 && digits.starts_with('0') {
        digits = &digits[1..];
    }

    let mut out = String::with_capacity(suffix.len());
    if lead_alpha {
        out.push(bytes[0] as char);
    }
    out.push_str(digits);
    if digit_end < bytes.len() {
        out.push(bytes[digit_end] as char);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folds_unicode_latex_ligatures_and_accents() {
        assert_eq!(
            fold_text("ﬁgure\u{00ad} ﬂow\u{200b} ﬃ ﬄ"),
            "figureflowffiffl"
        );
        assert_eq!(fold_text("50 μg/mL and 10 µM"), "50ugmland10um");
        assert_eq!(fold_text("$(p < 0.001)$ — “café”"), "p0001cafe");
        assert_eq!(
            fold_text("α-synuclein–induced\u{feff} effect"),
            "αsynucleininducedeffect"
        );
        assert_eq!(fold_text("A − B = 10²"), "ab102");
        assert_eq!(fold_text("résumé naïve"), "resumenaive");
    }

    #[test]
    fn fold_text_with_map_tracks_exact_source_offsets() {
        let src = "ﬁg. $a+b$ μm";
        let (folded, map) = fold_text_with_map(src);
        assert_eq!(folded, "figabum");
        assert_eq!(map.len(), folded.chars().count());
        let src_chars: Vec<char> = src.chars().collect();
        // 'f' and 'i' both came from index 0 ('ﬁ')
        assert_eq!(src_chars[map[0] as usize], 'ﬁ');
        assert_eq!(src_chars[map[1] as usize], 'ﬁ');
        assert_eq!(src_chars[map[2] as usize], 'g');
        assert_eq!(src_chars[map[3] as usize], 'a');
        assert_eq!(src_chars[map[4] as usize], 'b');
        assert_eq!(src_chars[map[5] as usize], 'μ');
        assert_eq!(src_chars[map[6] as usize], 'm');
    }

    #[test]
    fn tokenizes_english_digits_and_cjk_bigrams() {
        let toks = tokenize("Sensitivity was 94.2% for AI-assisted CT; 肺结节检测");
        assert!(toks.contains("sensitivity"));
        assert!(toks.contains("94"));
        assert!(toks.contains("ai"));
        assert!(toks.contains("ct"));
        assert!(toks.contains("肺结"));
        assert!(toks.contains("结节"));
        assert!(toks.contains("节检"));
        assert!(toks.contains("检测"));
        assert!(!toks.contains("2"));

        let toks_d = tokenize_with_digits("Grade 2 vs 3");
        assert!(toks_d.contains("2"));
        assert!(toks_d.contains("3"));

        let single_cjk = tokenize("癌");
        assert!(single_cjk.contains("癌"));
    }

    #[test]
    fn parses_and_normalizes_object_ids() {
        assert_eq!(
            parse_object_id("Fig. 2a"),
            Some(ParsedObjectId {
                kind: ObjectKind::Figure,
                number: "2a".into()
            })
        );
        assert_eq!(normalize_object_id("figure_002"), Some("figure_2".into()));
        assert_eq!(normalize_object_id("F-03b"), Some("figure_3b".into()));
        assert_eq!(normalize_object_id("Table S1"), Some("table_s1".into()));
        assert_eq!(normalize_object_id("tbl-03"), Some("table_3".into()));
        assert_eq!(normalize_object_id("tab. 1"), Some("table_1".into()));
        assert_eq!(normalize_object_id("findings"), None);
        assert_eq!(normalize_object_id("totally invalid"), None);
        assert_eq!(normalize_object_id("Table S02a"), Some("table_s2a".into()));
    }
}
