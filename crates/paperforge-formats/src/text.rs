//! Shared text normalization, entity decoding, DOI extraction, and Markdown/block emitters.

use crate::{NormalizedBlock, NormalizedDocument, NormalizedSection};
use std::fmt::Write as _;

pub(crate) fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_ws = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !prev_ws && !out.is_empty() {
                out.push(' ');
            }
            prev_ws = true;
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    out.trim().to_string()
}

pub(crate) fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after_amp = &rest[amp + 1..];
        if let Some(semi) = after_amp.find(';').filter(|&idx| idx <= 12) {
            let entity = &after_amp[..semi];
            let decoded = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some(' '),
                "ndash" => Some('\u{2013}'),
                "mdash" => Some('\u{2014}'),
                "minus" => Some('\u{2212}'),
                "plusmn" => Some('\u{00B1}'),
                "times" => Some('\u{00D7}'),
                "le" => Some('\u{2264}'),
                "ge" => Some('\u{2265}'),
                "alpha" => Some('\u{03B1}'),
                "beta" => Some('\u{03B2}'),
                "gamma" => Some('\u{03B3}'),
                "delta" => Some('\u{03B4}'),
                "mu" => Some('\u{03BC}'),
                "sigma" => Some('\u{03C3}'),
                "copy" => Some('\u{00A9}'),
                "reg" => Some('\u{00AE}'),
                "hellip" => Some('\u{2026}'),
                "lsquo" => Some('\u{2018}'),
                "rsquo" => Some('\u{2019}'),
                "ldquo" => Some('\u{201C}'),
                "rdquo" => Some('\u{201D}'),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                }
                _ if entity.starts_with('#') => {
                    entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                }
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = &after_amp[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after_amp;
    }
    out.push_str(rest);
    out
}

pub(crate) fn classify_heading_type(heading: &str) -> Option<String> {
    let lower = heading.to_ascii_lowercase();
    if lower.contains("abstract") {
        Some("abstract".into())
    } else if lower.contains("introduction") || lower.contains("background") {
        Some("intro".into())
    } else if lower.contains("method") || lower.contains("material") {
        Some("methods".into())
    } else if lower.contains("result") {
        Some("results".into())
    } else if lower.contains("discussion") {
        Some("discussion".into())
    } else if lower.contains("conclusion") {
        Some("conclusions".into())
    } else if lower.contains("reference") || lower.contains("bibliograph") {
        Some("references".into())
    } else {
        None
    }
}

pub(crate) fn normalize_doi_candidate(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("https://doi.org/")
        .or_else(|| trimmed.strip_prefix("http://doi.org/"))
        .or_else(|| trimmed.strip_prefix("https://dx.doi.org/"))
        .or_else(|| trimmed.strip_prefix("http://dx.doi.org/"))
        .or_else(|| trimmed.strip_prefix("doi:"))
        .or_else(|| trimmed.strip_prefix("DOI:"))
        .unwrap_or(trimmed)
        .trim()
        .trim_end_matches(['.', ',', ';', ')', ']']);
    if stripped.starts_with("10.") && stripped.contains('/') && stripped.len() >= 7 {
        Some(stripped.to_ascii_lowercase())
    } else {
        None
    }
}

pub(crate) fn extract_doi_from_text(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let mut offset = 0usize;
    while let Some(rel) = lower[offset..].find("10.") {
        let idx = offset + rel;
        let slice = &text[idx..];
        let candidate: String = slice
            .chars()
            .take_while(|c| !c.is_whitespace() && !matches!(c, '<' | '>' | '"' | '\''))
            .collect();
        let clean = candidate.trim_end_matches(['.', ',', ';', ')', ']']);
        if let Some(doi) = normalize_doi_candidate(clean) {
            if let Some((prefix, _)) = doi.split_once('/') {
                if prefix.len() >= 7 && prefix[3..].chars().all(|c| c.is_ascii_digit() || c == '.')
                {
                    return Some(doi);
                }
            }
        }
        offset = idx + 3;
    }
    None
}

pub(crate) fn split_leading_ref_number(line: &str) -> (Option<String>, String) {
    let trimmed = line.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        if let Some(close) = rest.find(']') {
            let num = rest[..close].trim();
            if !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()) {
                return (
                    Some(format!("[{num}]")),
                    rest[close + 1..].trim().to_string(),
                );
            }
        }
    }
    if let Some(dot) = trimmed.find(". ") {
        let num = &trimmed[..dot];
        if !num.is_empty() && num.len() <= 4 && num.chars().all(|c| c.is_ascii_digit()) {
            return (Some(num.to_string()), trimmed[dot + 2..].trim().to_string());
        }
    }
    (None, trimmed.to_string())
}

pub(crate) fn is_paywall_or_nav_boilerplate(lower: &str) -> bool {
    [
        "purchase the article",
        "purchase this article",
        "purchase options",
        "access this article for",
        "buy this article",
        "rent this article",
        "sign in to view full text",
        "institutional login required",
        "archive browser",
    ]
    .iter()
    .any(|m| lower.contains(m))
}

#[derive(Debug, Clone)]
pub(crate) struct CaptionItem {
    pub(crate) role: &'static str,
    pub(crate) label: Option<String>,
    pub(crate) caption: String,
    pub(crate) table_md: Option<String>,
}

pub(crate) fn render_markdown_table(headers: &[String], rows: &[Vec<String>]) -> String {
    let cols = headers
        .len()
        .max(rows.iter().map(|r| r.len()).max().unwrap_or(0));
    if cols == 0 {
        return String::new();
    }
    let mut out = String::new();
    let hdr: Vec<String> = if headers.is_empty() {
        (1..=cols).map(|i| format!("Col {i}")).collect()
    } else {
        let mut h = headers.to_vec();
        h.resize(cols, String::new());
        h.into_iter().map(|c| c.replace('|', "\\|")).collect()
    };
    let _ = writeln!(out, "| {} |", hdr.join(" | "));
    let sep = vec!["---"; cols];
    let _ = writeln!(out, "| {} |", sep.join(" | "));
    for row in rows {
        let mut r = row.to_vec();
        r.resize(cols, String::new());
        let escaped: Vec<String> = r.into_iter().map(|c| c.replace('|', "\\|")).collect();
        let _ = writeln!(out, "| {} |", escaped.join(" | "));
    }
    out.trim_end().to_string()
}

pub(crate) fn finalize_document(
    doc: &mut NormalizedDocument,
    figures: &[CaptionItem],
    tables: &[CaptionItem],
) {
    let mut blocks = Vec::new();
    let mut order = 0usize;

    let mut push_block = |role: &str, section_path: &str, text: &str| {
        let clean = text.trim();
        if clean.is_empty() {
            return;
        }
        order += 1;
        blocks.push(NormalizedBlock {
            block_id: format!("b_{order:04}"),
            role: role.to_string(),
            section_path: section_path.to_string(),
            text: clean.to_string(),
            order,
        });
    };

    if let Some(title) = &doc.title {
        push_block("title", "", title);
    }
    if let Some(abs) = &doc.abstract_text {
        push_block("abstract", "Abstract", abs);
    }

    fn walk_sec_blocks<F: FnMut(&str, &str, &str)>(
        sec: &NormalizedSection,
        parent_path: &str,
        emit: &mut F,
    ) {
        let path = if parent_path.is_empty() {
            sec.heading.clone()
        } else {
            format!("{parent_path} > {}", sec.heading)
        };
        emit("heading", &path, &sec.heading);
        for p in &sec.paragraphs {
            emit("paragraph", &path, p);
        }
        for sub in &sec.subsections {
            walk_sec_blocks(sub, &path, emit);
        }
    }

    for sec in &doc.sections {
        walk_sec_blocks(sec, "", &mut push_block);
    }

    for tbl in tables {
        let text = match &tbl.label {
            Some(lbl) if !tbl.caption.is_empty() => format!("{lbl}: {}", tbl.caption),
            Some(lbl) => lbl.clone(),
            None => tbl.caption.clone(),
        };
        push_block(tbl.role, "Tables", &text);
    }

    for fig in figures {
        let text = match &fig.label {
            Some(lbl) if !fig.caption.is_empty() => format!("{lbl}: {}", fig.caption),
            Some(lbl) => lbl.clone(),
            None => fig.caption.clone(),
        };
        push_block(fig.role, "Figures", &text);
    }

    for r in &doc.references {
        push_block("reference", "References", r);
    }

    doc.blocks = blocks;
    doc.fulltext_markdown = render_fulltext_markdown(doc, figures, tables);
}

fn render_fulltext_markdown(
    doc: &NormalizedDocument,
    figures: &[CaptionItem],
    tables: &[CaptionItem],
) -> String {
    let mut out = String::with_capacity(4096);
    if let Some(title) = &doc.title {
        let _ = writeln!(out, "# {}\n", title.trim());
    }
    if let Some(doi) = &doc.doi {
        let _ = writeln!(out, "- **DOI:** {doi}\n");
    }
    if let Some(abs) = &doc.abstract_text {
        let _ = writeln!(out, "## Abstract\n\n{}\n", abs.trim());
    }

    fn write_sec(out: &mut String, sec: &NormalizedSection) {
        let hashes = "#".repeat((sec.level as usize + 1).clamp(2, 6));
        let _ = writeln!(out, "{hashes} {}\n", sec.heading.trim());
        for p in &sec.paragraphs {
            let _ = writeln!(out, "{}\n", p.trim());
        }
        for sub in &sec.subsections {
            write_sec(out, sub);
        }
    }

    for sec in &doc.sections {
        write_sec(&mut out, sec);
    }

    if !tables.is_empty() {
        let _ = writeln!(out, "## Tables\n");
        for tbl in tables {
            let label = tbl.label.as_deref().unwrap_or("Table");
            if tbl.caption.is_empty() {
                let _ = writeln!(out, "### {label}\n");
            } else {
                let _ = writeln!(out, "### {label}: {}\n", tbl.caption);
            }
            if let Some(md_tbl) = &tbl.table_md {
                if !md_tbl.is_empty() {
                    let _ = writeln!(out, "{md_tbl}\n");
                }
            }
        }
    }

    if !figures.is_empty() {
        let _ = writeln!(out, "## Figures\n");
        for fig in figures {
            let label = fig.label.as_deref().unwrap_or("Figure");
            if fig.caption.is_empty() {
                let _ = writeln!(out, "- **{label}**");
            } else {
                let _ = writeln!(out, "- **{label}:** {}", fig.caption);
            }
        }
        out.push('\n');
    }

    if !doc.references.is_empty() {
        let _ = writeln!(out, "## References\n");
        for (idx, r) in doc.references.iter().enumerate() {
            let trimmed = r.trim();
            if trimmed.starts_with('[')
                || trimmed
                    .split_once(". ")
                    .is_some_and(|(n, _)| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
            {
                let _ = writeln!(out, "{trimmed}");
            } else {
                let _ = writeln!(out, "{}. {trimmed}", idx + 1);
            }
        }
        out.push('\n');
    }

    out.trim_end().to_string()
}
