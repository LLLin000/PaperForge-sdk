//! Markdown and plain-text normalizers.

use crate::text::{
    classify_heading_type, collapse_ws, extract_doi_from_text, finalize_document,
    normalize_doi_candidate, split_leading_ref_number,
};
use crate::{DocumentFormat, NormalizedDocument, NormalizedSection};
use std::collections::HashMap;

/// Parse academic Markdown (optionally with YAML frontmatter) into a
/// [`NormalizedDocument`].
pub fn normalize_markdown(md: &str) -> NormalizedDocument {
    let mut doc = NormalizedDocument::empty(DocumentFormat::Markdown);
    let trimmed = md.trim_start_matches('\u{feff}');
    if trimmed.trim().is_empty() {
        return doc;
    }

    let (fm, body) = split_yaml_frontmatter(trimmed);
    let mut title = fm.get("title").cloned();
    let mut doi = fm.get("doi").and_then(|d| normalize_doi_candidate(d));

    let mut abstract_parts: Vec<String> = Vec::new();
    let mut sections: Vec<NormalizedSection> = Vec::new();
    let mut stack: Vec<NormalizedSection> = Vec::new();
    let mut references: Vec<String> = Vec::new();
    let mut sec_seq = 0usize;

    enum Mode {
        Normal,
        Abstract,
        References,
    }
    let mut mode = Mode::Normal;
    let mut para_buf: Vec<String> = Vec::new();

    let flush_to =
        |level: u8, stack: &mut Vec<NormalizedSection>, out: &mut Vec<NormalizedSection>| {
            while let Some(top) = stack.last() {
                if top.level < level {
                    break;
                }
                let popped = stack.pop().unwrap();
                if let Some(parent) = stack.last_mut() {
                    parent.subsections.push(popped);
                } else {
                    out.push(popped);
                }
            }
        };

    let flush_para = |buf: &mut Vec<String>,
                      mode: &Mode,
                      abstract_parts: &mut Vec<String>,
                      references: &mut Vec<String>,
                      stack: &mut Vec<NormalizedSection>,
                      sections: &mut Vec<NormalizedSection>| {
        if buf.is_empty() {
            return;
        }
        let text = collapse_ws(&buf.join(" "));
        buf.clear();
        if text.is_empty() {
            return;
        }
        match mode {
            Mode::Abstract => abstract_parts.push(text),
            Mode::References => {
                let clean = text
                    .trim_start_matches("- ")
                    .trim_start_matches("* ")
                    .trim();
                if !clean.is_empty() {
                    references.push(clean.to_string());
                }
            }
            Mode::Normal => {
                if let Some(top) = stack.last_mut() {
                    top.paragraphs.push(text);
                } else {
                    if sections.is_empty() {
                        sections.push(NormalizedSection {
                            id: "sec_0".into(),
                            level: 1,
                            heading: "Introduction".into(),
                            sec_type: Some("intro".into()),
                            paragraphs: Vec::new(),
                            subsections: Vec::new(),
                        });
                    }
                    sections.last_mut().unwrap().paragraphs.push(text);
                }
            }
        }
    };

    for raw_line in body.lines() {
        let tr = raw_line.trim();
        if tr.is_empty() {
            flush_para(
                &mut para_buf,
                &mode,
                &mut abstract_parts,
                &mut references,
                &mut stack,
                &mut sections,
            );
            continue;
        }

        // Heading (# .. ######)
        let hash_count = tr.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&hash_count) && tr.as_bytes().get(hash_count) == Some(&b' ') {
            flush_para(
                &mut para_buf,
                &mode,
                &mut abstract_parts,
                &mut references,
                &mut stack,
                &mut sections,
            );
            let heading = tr[hash_count + 1..].trim().to_string();
            if hash_count == 1 && !heading.is_empty() {
                if title.is_none() {
                    title = Some(heading);
                    mode = Mode::Normal;
                    continue;
                }
                if title
                    .as_deref()
                    .is_some_and(|t| collapse_ws(t).eq_ignore_ascii_case(&collapse_ws(&heading)))
                {
                    mode = Mode::Normal;
                    continue;
                }
            }
            let lower_h = heading.to_ascii_lowercase();
            if hash_count == 2 && lower_h == "abstract" {
                flush_to(0, &mut stack, &mut sections);
                mode = Mode::Abstract;
                continue;
            }
            if hash_count == 2 && (lower_h == "references" || lower_h == "bibliography") {
                flush_to(0, &mut stack, &mut sections);
                mode = Mode::References;
                continue;
            }
            mode = Mode::Normal;
            let level = (hash_count as u8).saturating_sub(1).max(1);
            flush_to(level, &mut stack, &mut sections);
            sec_seq += 1;
            let sec_type = classify_heading_type(&heading);
            stack.push(NormalizedSection {
                id: format!("sec_{sec_seq}"),
                level,
                heading,
                sec_type,
                paragraphs: Vec::new(),
                subsections: Vec::new(),
            });
            continue;
        }

        // Obsidian callout `> [!abstract]`
        if tr.to_ascii_lowercase().starts_with("> [!abstract]") {
            flush_para(
                &mut para_buf,
                &mode,
                &mut abstract_parts,
                &mut references,
                &mut stack,
                &mut sections,
            );
            mode = Mode::Abstract;
            continue;
        }
        if matches!(mode, Mode::Abstract) && tr.starts_with('>') {
            let content = tr.trim_start_matches('>').trim();
            if !content.is_empty() {
                para_buf.push(content.to_string());
            }
            continue;
        }

        // Inline DOI metadata bullet (`- **DOI:** 10.xxxx/...`)
        if doi.is_none() {
            if let Some(rest) = tr
                .strip_prefix("- **DOI:**")
                .or_else(|| tr.strip_prefix("**DOI:**"))
                .or_else(|| tr.strip_prefix("DOI:"))
            {
                doi = normalize_doi_candidate(rest).or_else(|| extract_doi_from_text(rest));
                if tr.starts_with("- **DOI:**") || tr.starts_with("**DOI:**") {
                    continue;
                }
            }
        }

        if matches!(mode, Mode::References) {
            let clean = tr.trim_start_matches("- ").trim_start_matches("* ").trim();
            let (num, text) = split_leading_ref_number(clean);
            if !text.is_empty() {
                let formatted = match num {
                    Some(n) if n.ends_with(']') => format!("{n} {text}"),
                    Some(n) => format!("{n}. {text}"),
                    None => text,
                };
                references.push(formatted);
            }
            continue;
        }

        para_buf.push(tr.to_string());
    }

    flush_para(
        &mut para_buf,
        &mode,
        &mut abstract_parts,
        &mut references,
        &mut stack,
        &mut sections,
    );
    flush_to(0, &mut stack, &mut sections);

    if doi.is_none() {
        doi = extract_doi_from_text(&body[..body.len().min(1024)]);
    }

    doc.title = title;
    doc.doi = doi;
    doc.abstract_text = (!abstract_parts.is_empty()).then(|| abstract_parts.join("\n\n"));
    doc.sections = sections;
    doc.references = references;
    finalize_document(&mut doc, &[], &[]);
    doc
}

/// Normalize unstructured plain text into a [`NormalizedDocument`] split into
/// blank-line-delimited paragraphs.
pub fn normalize_plain_text(text: &str) -> NormalizedDocument {
    let mut doc = NormalizedDocument::empty(DocumentFormat::PlainText);
    let trimmed = text.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return doc;
    }

    let mut paragraphs = Vec::new();
    let mut buf = Vec::new();
    for line in trimmed.lines() {
        let t = line.trim();
        if t.is_empty() {
            if !buf.is_empty() {
                paragraphs.push(collapse_ws(&buf.join(" ")));
                buf.clear();
            }
        } else {
            buf.push(t.to_string());
        }
    }
    if !buf.is_empty() {
        paragraphs.push(collapse_ws(&buf.join(" ")));
    }

    doc.doi = extract_doi_from_text(&trimmed[..trimmed.len().min(1024)]);
    if let Some(first) = paragraphs.first() {
        if first.len() <= 200 && paragraphs.len() > 1 {
            doc.title = Some(paragraphs.remove(0));
        }
    }
    if !paragraphs.is_empty() {
        doc.sections.push(NormalizedSection {
            id: "sec_1".into(),
            level: 1,
            heading: "Body".into(),
            sec_type: None,
            paragraphs,
            subsections: Vec::new(),
        });
    }
    finalize_document(&mut doc, &[], &[]);
    doc
}

fn split_yaml_frontmatter(input: &str) -> (HashMap<String, String>, &str) {
    let mut map = HashMap::new();
    let Some(after_open) = input
        .strip_prefix("---\r\n")
        .or_else(|| input.strip_prefix("---\n"))
    else {
        return (map, input);
    };
    let mut pos = 0usize;
    let mut found = None;
    for line in after_open.split_inclusive('\n') {
        let stripped = line.trim_end_matches(['\r', '\n']);
        if stripped == "---" {
            found = Some((pos, pos + line.len()));
            break;
        }
        pos += line.len();
    }
    let Some((fm_end, body_start)) = found else {
        return (map, input);
    };
    for line in after_open[..fm_end].lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') || t.starts_with("- ") {
            continue;
        }
        if let Some((k, v)) = t.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = yaml_unquote(v.trim());
            if !key.is_empty() && !val.is_empty() {
                map.insert(key, val);
            }
        }
    }
    (map, &after_open[body_start..])
}

fn yaml_unquote(s: &str) -> String {
    if (s.starts_with('"') && s.ends_with('"') && s.len() >= 2)
        || (s.starts_with('\'') && s.ends_with('\'') && s.len() >= 2)
    {
        s[1..s.len() - 1]
            .replace("\\\"", "\"")
            .replace("\\\\", "\\")
    } else {
        s.to_string()
    }
}
