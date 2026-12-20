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
        // Greek final sigma normalization (matches darkline search.rs)
        'ς' => out.push('σ'),
        // Composed Hangul syllables preserved verbatim (never decomposed)
        '\u{ac00}'..='\u{d7a3}' => out.push(ch),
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
        'ς' => out.push('σ'),
        '\u{ac00}'..='\u{d7a3}' => out.push(ch),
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

/// Common prefixes that retain their hyphen across line breaks (e.g. `"self-\nreported"`).
const COMPOUND_HYPHEN_PREFIXES: &[&str] = &[
    "all", "age", "case", "co", "cost", "cross", "dose", "end", "ex", "first", "follow", "full",
    "half", "high", "line", "long", "low", "meta", "non", "off", "open", "real", "second", "self",
    "sex", "short", "third", "time", "well",
];

#[inline]
fn is_line_break_hyphen(ch: char) -> bool {
    matches!(ch, '-' | '\u{00ad}' | '‐' | '‑')
}

/// Join end-of-line hyphenations (e.g. `"hyper-\ntension"` -> `"hypertension"`).
///
/// Soft hyphens (`\u{00ad}`) across a line break are always stripped and joined.
/// Hard hyphens are retained for known compound prefixes (`"self-\nreported"` ->
/// `"self-reported"`), single-letter prefixes (`"T-\ncell"` -> `"T-cell"`), and
/// when the continuation starts with an uppercase letter or digit (`"SARS-\nCoV"`,
/// `"COVID-\n19"`).
pub fn join_line_break_hyphens(text: &str) -> String {
    if !text.contains('\n') && !text.contains('\r') {
        return text.to_owned();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;

    while i < chars.len() {
        let ch = chars[i];
        if is_line_break_hyphen(ch) && i > 0 && chars[i - 1].is_alphanumeric() {
            // Skip optional horizontal whitespace before line break.
            let mut j = i + 1;
            while j < chars.len() && matches!(chars[j], ' ' | '\t') {
                j += 1;
            }
            // Must hit an explicit line break (\r\n, \n, or \r).
            let lb_start = j;
            if j < chars.len() && chars[j] == '\r' {
                j += 1;
            }
            if j < chars.len() && chars[j] == '\n' {
                j += 1;
            }
            if j > lb_start {
                // Skip optional indentation on continuation line.
                while j < chars.len() && matches!(chars[j], ' ' | '\t') {
                    j += 1;
                }
                if j < chars.len() && chars[j].is_alphanumeric() {
                    let next = chars[j];
                    let keep_hyphen = ch != '\u{00ad}' && {
                        // Extract preceding contiguous word before the hyphen.
                        let mut p = i;
                        while p > 0 && chars[p - 1].is_alphanumeric() {
                            p -= 1;
                        }
                        let prefix_len = i - p;
                        let is_single_letter = prefix_len == 1 && chars[p].is_alphabetic();
                        let next_is_upper_or_digit = next.is_uppercase() || next.is_ascii_digit();
                        let is_known_compound = if (2..=8).contains(&prefix_len) {
                            let prefix: String =
                                chars[p..i].iter().flat_map(|c| c.to_lowercase()).collect();
                            COMPOUND_HYPHEN_PREFIXES.contains(&prefix.as_str())
                        } else {
                            false
                        };
                        is_single_letter || next_is_upper_or_digit || is_known_compound
                    };
                    if keep_hyphen {
                        out.push(ch);
                    }
                    i = j;
                    continue;
                }
            }
        }
        out.push(ch);
        i += 1;
    }

    out
}

/// Normalize text for display/matching comparisons (joins line-break hyphens,
/// unwraps `$math$`, normalizes ligatures/micro/final-sigma/dashes/smart-quotes/
/// accents, preserves composed Hangul, lowercases, strips zero-width chars).
pub fn normalize_text(text: &str) -> String {
    let joined = if text.contains('\n') || text.contains('\r') {
        join_line_break_hyphens(text)
    } else {
        text.to_owned()
    };
    let unwrapped = if joined.contains('$') {
        unwrap_latex_math(&joined)
    } else {
        joined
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

#[inline]
pub fn is_hangul_syllable(ch: char) -> bool {
    ('\u{ac00}'..='\u{d7a3}').contains(&ch)
}

/// Text selection granularity for consistent click/double-click/triple-click snapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SelectionGranularity {
    #[default]
    Char,
    Word,
    Line,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CharClass {
    Word,
    Whitespace,
    Punctuation,
}

#[inline]
fn char_class(ch: char) -> CharClass {
    if ch.is_alphanumeric() || ch == '_' {
        CharClass::Word
    } else if ch.is_whitespace() {
        CharClass::Whitespace
    } else {
        CharClass::Punctuation
    }
}

#[inline]
fn floor_char_boundary(text: &str, mut idx: usize) -> usize {
    idx = idx.min(text.len());
    while idx > 0 && !text.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

#[inline]
fn ceil_char_boundary(text: &str, mut idx: usize) -> usize {
    idx = idx.min(text.len());
    while idx < text.len() && !text.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

/// Snap a byte-offset selection range `[start, end)` in `text` to the requested
/// [`SelectionGranularity`], returning valid UTF-8 char-boundary byte offsets `(lo, hi)`.
pub fn snap_selection_span(
    text: &str,
    start: usize,
    end: usize,
    granularity: SelectionGranularity,
) -> (usize, usize) {
    let raw_lo = start.min(end).min(text.len());
    let raw_hi = start.max(end).min(text.len());
    let mut lo = floor_char_boundary(text, raw_lo);
    let mut hi = ceil_char_boundary(text, raw_hi);

    match granularity {
        SelectionGranularity::Char => (lo, hi),
        SelectionGranularity::Word => {
            if text.is_empty() {
                return (0, 0);
            }
            if lo == hi {
                let Some(seed) = text[lo..].chars().next() else {
                    return (lo, hi);
                };
                let cls = char_class(seed);
                hi = lo + seed.len_utf8();
                while lo > 0 {
                    let prev = text[..lo].chars().next_back().unwrap();
                    if char_class(prev) != cls {
                        break;
                    }
                    lo -= prev.len_utf8();
                }
                while hi < text.len() {
                    let next = text[hi..].chars().next().unwrap();
                    if char_class(next) != cls {
                        break;
                    }
                    hi += next.len_utf8();
                }
                (lo, hi)
            } else {
                let start_cls = text[lo..].chars().next().map(char_class);
                if let Some(cls) = start_cls {
                    while lo > 0 {
                        let prev = text[..lo].chars().next_back().unwrap();
                        if char_class(prev) != cls {
                            break;
                        }
                        lo -= prev.len_utf8();
                    }
                }
                let end_cls = text[..hi].chars().next_back().map(char_class);
                if let Some(cls) = end_cls {
                    while hi < text.len() {
                        let next = text[hi..].chars().next().unwrap();
                        if char_class(next) != cls {
                            break;
                        }
                        hi += next.len_utf8();
                    }
                }
                (lo, hi)
            }
        }
        SelectionGranularity::Line => {
            let bytes = text.as_bytes();
            while lo > 0 && bytes[lo - 1] != b'\n' {
                lo -= 1;
            }
            while hi < bytes.len() && bytes[hi] != b'\n' {
                hi += 1;
            }
            // Exclude trailing '\r' in CRLF line endings when it lies at the snapped end.
            if hi > lo && bytes[hi - 1] == b'\r' {
                hi -= 1;
            }
            (lo, hi)
        }
    }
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

    #[test]
    fn normalizes_greek_final_sigma_and_preserves_hangul() {
        // Greek final sigma (ς) folds/normalizes identically to medial sigma (σ)
        assert_eq!(fold_text("λόγος"), fold_text("λόγοσ"));
        assert_eq!(normalize_text("λόγος ΣΥΝ"), "λόγοσ συν");
        assert_eq!(fold_text("Σύστημα"), "σύστηuα"); // 'μ' intentionally folds to 'u' for μg/mL parity
        assert_eq!(fold_text("νόσος"), "νόσοσ");

        // Composed Hangul syllables stay composed (never decomposed to jamo)
        let hangul = "폐결절 진단";
        let folded = fold_text(hangul);
        assert_eq!(folded, "폐결절진단");
        assert!(folded.chars().all(is_hangul_syllable));
        assert_eq!(folded.chars().count(), 5);
        assert_eq!(normalize_text(hangul), hangul);
    }

    #[test]
    fn joins_cross_line_hyphens_and_preserves_compounds() {
        // Regular mid-word split joins cleanly
        assert_eq!(join_line_break_hyphens("hyper-\ntension"), "hypertension");
        assert_eq!(
            join_line_break_hyphens("hyper-\r\n  tension"),
            "hypertension"
        );
        // Soft hyphen always joins
        assert_eq!(
            join_line_break_hyphens("multi\u{00ad}\ncenter"),
            "multicenter"
        );
        // Compound prefixes retain hyphen
        assert_eq!(join_line_break_hyphens("self-\nreported"), "self-reported");
        assert_eq!(join_line_break_hyphens("non-\ninvasive"), "non-invasive");
        // Single-letter prefix and uppercase/digit continuations retain hyphen
        assert_eq!(join_line_break_hyphens("T-\ncell"), "T-cell");
        assert_eq!(join_line_break_hyphens("SARS-\nCoV-2"), "SARS-CoV-2");
        assert_eq!(join_line_break_hyphens("COVID-\n19"), "COVID-19");

        // normalize_text and tokenize inherit cross-line hyphen joining
        assert_eq!(
            normalize_text("hyper-\ntension study"),
            "hypertension study"
        );
        assert_eq!(
            normalize_text("self-\nreported outcome"),
            "self-reported outcome"
        );
        let toks = tokenize("hyper-\ntension and self-\nreported");
        assert!(toks.contains("hypertension"));
        assert!(toks.contains("self"));
        assert!(toks.contains("reported"));

        // Fold always strips hyphens so both match seamlessly
        assert_eq!(fold_text("self-\nreported"), "selfreported");
        assert_eq!(fold_text("hyper-\ntension"), "hypertension");
    }

    #[test]
    fn snaps_selection_by_char_word_and_line_granularity() {
        let text = "First line: café 94.2%\nSecond line: 폐결절 λόγος";
        // Char granularity clamps safely even on a mid-codepoint byte index
        let cafe_pos = text.find('é').unwrap();
        let (c_lo, c_hi) =
            snap_selection_span(text, cafe_pos, cafe_pos + 1, SelectionGranularity::Char);
        assert_eq!(&text[c_lo..c_hi], "é");

        // Word granularity expands single cursor position and multi-word drag
        let (w_lo, w_hi) = snap_selection_span(text, 2, 2, SelectionGranularity::Word);
        assert_eq!(&text[w_lo..w_hi], "First");

        let (ws_lo, ws_hi) = snap_selection_span(text, 2, 8, SelectionGranularity::Word);
        assert_eq!(&text[ws_lo..ws_hi], "First line");

        // Word snap handles accented, Hangul, and Greek final sigma words
        let (ac_lo, ac_hi) =
            snap_selection_span(text, cafe_pos, cafe_pos, SelectionGranularity::Word);
        assert_eq!(&text[ac_lo..ac_hi], "café");

        let kr_pos = text.find('결').unwrap();
        let (kr_lo, kr_hi) = snap_selection_span(text, kr_pos, kr_pos, SelectionGranularity::Word);
        assert_eq!(&text[kr_lo..kr_hi], "폐결절");

        let gr_pos = text.find('ς').unwrap();
        let (gr_lo, gr_hi) = snap_selection_span(text, gr_pos, gr_pos, SelectionGranularity::Word);
        assert_eq!(&text[gr_lo..gr_hi], "λόγος");

        // Line granularity snaps cleanly to line boundaries
        let (l1_lo, l1_hi) = snap_selection_span(text, 5, 5, SelectionGranularity::Line);
        assert_eq!(&text[l1_lo..l1_hi], "First line: café 94.2%");

        let (l2_lo, l2_hi) = snap_selection_span(text, kr_pos, kr_pos, SelectionGranularity::Line);
        assert_eq!(&text[l2_lo..l2_hi], "Second line: 폐결절 λόγος");

        // CRLF line ending excludes trailing '\r'
        let crlf = "alpha\r\nbeta";
        let (cl_lo, cl_hi) = snap_selection_span(crlf, 1, 1, SelectionGranularity::Line);
        assert_eq!(&crlf[cl_lo..cl_hi], "alpha");
    }
}
