//! Tolerant pure-Rust publisher HTML fulltext normalizer.
//!
//! Strips script/style/nav/cookie/paywall chrome, preserves MathJax TeX
//! formulas, reads Highwire `<meta>` tags and JSON-LD `ScholarlyArticle`
//! metadata, and recognizes publisher article containers (Springer Nature,
//! Lancet/ScienceDirect, Wiley, BMJ, Oxford Academic, LWW, Bone & Joint).

use crate::text::{
    classify_heading_type, collapse_ws, decode_entities, extract_doi_from_text, finalize_document,
    is_paywall_or_nav_boilerplate, normalize_doi_candidate, render_markdown_table, CaptionItem,
};
use crate::{DocumentFormat, NormalizedDocument, NormalizedSection};
use std::collections::HashSet;
use std::fmt::Write as _;

/// Parse publisher HTML fulltext into a [`NormalizedDocument`].
pub fn normalize_html(html: &str) -> NormalizedDocument {
    let mut doc = NormalizedDocument::empty(DocumentFormat::PublisherHtml);
    let trimmed = html.trim_start_matches('\u{feff}');
    if trimmed.trim().is_empty() {
        return doc;
    }

    let root = parse_html_root(trimmed);
    let json_ld = extract_json_ld(&root);

    doc.doi = first_meta_content(
        &root,
        &[
            "citation_doi",
            "prism.doi",
            "dc.identifier",
            "DC.Identifier",
        ],
    )
    .and_then(|v| normalize_doi_candidate(&v))
    .or(json_ld.doi)
    .or_else(|| {
        first_meta_property(&root, &["og:url", "article:doi"])
            .and_then(|v| extract_doi_from_text(&v))
    });

    doc.title = first_meta_content(&root, &["citation_title", "dc.title", "DC.Title"])
        .or(json_ld.title)
        .or_else(|| find_first_title_heading(&root))
        .or_else(|| first_meta_property(&root, &["og:title"]))
        .or_else(|| find_first_tag_text(&root, "title"));

    let mut abstract_text = first_meta_content(
        &root,
        &["citation_abstract", "dc.description", "description"],
    )
    .filter(|s| s.len() >= 40)
    .or_else(|| json_ld.abstract_text.filter(|s| s.len() >= 40));

    let container = select_primary_container(&root).unwrap_or(&root);
    let title_norm = doc
        .title
        .as_deref()
        .map(|t| collapse_ws(t).to_ascii_lowercase())
        .unwrap_or_default();

    let mut state = HtmlWalkState::new(title_norm);
    walk_element(container, &mut state);
    state.flush_open_sections();

    if abstract_text.is_none() && !state.abstract_parts.is_empty() {
        abstract_text = Some(state.abstract_parts.join("\n\n"));
    }
    if abstract_text.is_none() {
        for el in find_all(&root, is_abstract_container) {
            if is_noise_element(el) {
                continue;
            }
            let ps: Vec<String> = find_all(el, |c| c.tag == "p")
                .into_iter()
                .map(collect_text_preserving_math)
                .filter(|s| !s.is_empty())
                .collect();
            if !ps.is_empty() {
                abstract_text = Some(ps.join("\n\n"));
                break;
            }
        }
    }

    if state.sections.is_empty() && !state.loose_paragraphs.is_empty() {
        state.sections.push(NormalizedSection {
            id: "sec_1".into(),
            level: 1,
            heading: "Full Text".into(),
            sec_type: None,
            paragraphs: std::mem::take(&mut state.loose_paragraphs),
            subsections: Vec::new(),
        });
    } else if !state.loose_paragraphs.is_empty() {
        state.sections.insert(
            0,
            NormalizedSection {
                id: "sec_0".into(),
                level: 1,
                heading: "Introduction".into(),
                sec_type: Some("intro".into()),
                paragraphs: std::mem::take(&mut state.loose_paragraphs),
                subsections: Vec::new(),
            },
        );
    }

    doc.abstract_text = abstract_text;
    doc.sections = state.sections;
    doc.references = state.references;
    finalize_document(&mut doc, &state.figures, &state.tables);
    doc
}

// ---------------------------------------------------------------------------
// Minimal tolerant HTML DOM parser (zero external dependencies)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum HtmlNode {
    Element(HtmlElement),
    Text(String),
}

#[derive(Debug, Clone)]
struct HtmlElement {
    tag: String,
    attrs: Vec<(String, String)>,
    children: Vec<HtmlNode>,
}

impl HtmlElement {
    fn attr(&self, key: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
    }

    fn has_class(&self, needle: &str) -> bool {
        self.attr("class").is_some_and(|c| {
            c.split_whitespace()
                .any(|tok| tok.eq_ignore_ascii_case(needle))
        })
    }

    fn text_plain(&self) -> String {
        let mut out = String::new();
        self.collect_plain_text(&mut out);
        collapse_ws(&out)
    }

    fn collect_plain_text(&self, out: &mut String) {
        for child in &self.children {
            match child {
                HtmlNode::Text(t) => out.push_str(t),
                HtmlNode::Element(el) => {
                    if matches!(el.tag.as_str(), "script" | "style" | "noscript") {
                        continue;
                    }
                    el.collect_plain_text(out);
                    if matches!(
                        el.tag.as_str(),
                        "p" | "br"
                            | "div"
                            | "li"
                            | "h1"
                            | "h2"
                            | "h3"
                            | "h4"
                            | "h5"
                            | "h6"
                            | "tr"
                            | "td"
                            | "th"
                            | "figcaption"
                            | "caption"
                    ) && !out.ends_with(char::is_whitespace)
                    {
                        out.push(' ');
                    }
                }
            }
        }
    }

    fn raw_text(&self) -> String {
        let mut out = String::new();
        for child in &self.children {
            match child {
                HtmlNode::Text(t) => out.push_str(t),
                HtmlNode::Element(el) => out.push_str(&el.raw_text()),
            }
        }
        out
    }

    fn iter_elements(&self, out: &mut Vec<*const HtmlElement>) {
        out.push(self as *const HtmlElement);
        for child in &self.children {
            if let HtmlNode::Element(el) = child {
                el.iter_elements(out);
            }
        }
    }
}

fn find_all(root: &HtmlElement, mut pred: impl FnMut(&HtmlElement) -> bool) -> Vec<&HtmlElement> {
    let mut ptrs = Vec::new();
    root.iter_elements(&mut ptrs);
    ptrs.into_iter()
        .filter_map(|p| {
            // SAFETY: all pointers borrow immutably from `root` for lifetime `'a`.
            let el = unsafe { &*p };
            pred(el).then_some(el)
        })
        .collect()
}

fn is_void_tag(tag: &str) -> bool {
    matches!(
        tag,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

fn is_raw_text_tag(tag: &str) -> bool {
    matches!(tag, "script" | "style" | "noscript" | "title" | "textarea")
}

fn parse_html_root(input: &str) -> HtmlElement {
    let mut pos = 0usize;
    let mut stack: Vec<HtmlElement> = vec![HtmlElement {
        tag: "#document".to_string(),
        attrs: Vec::new(),
        children: Vec::new(),
    }];

    while pos < input.len() {
        let Some(lt_rel) = input[pos..].find('<') else {
            let tail = &input[pos..];
            if !tail.is_empty() {
                stack
                    .last_mut()
                    .unwrap()
                    .children
                    .push(HtmlNode::Text(decode_entities(tail)));
            }
            break;
        };

        if lt_rel > 0 {
            let text_slice = &input[pos..pos + lt_rel];
            stack
                .last_mut()
                .unwrap()
                .children
                .push(HtmlNode::Text(decode_entities(text_slice)));
        }
        pos += lt_rel;

        // Comments
        if input[pos..].starts_with("<!--") {
            if let Some(end) = input[pos + 4..].find("-->") {
                pos += 4 + end + 3;
                continue;
            }
            break;
        }
        // Declarations (<!DOCTYPE ...>)
        if input[pos..].starts_with("<!") || input[pos..].starts_with("<?") {
            if let Some(gt) = input[pos..].find('>') {
                pos += gt + 1;
                continue;
            }
            break;
        }

        let Some(gt_rel) = find_html_tag_close(&input[pos..]) else {
            break;
        };
        let tag_inner = &input[pos + 1..pos + gt_rel];
        pos += gt_rel + 1;

        let trimmed = tag_inner.trim();
        if trimmed.is_empty() {
            continue;
        }

        if let Some(closing) = trimmed.strip_prefix('/') {
            let close_tag = closing
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            if let Some(match_idx) = stack
                .iter()
                .rposition(|e| e.tag == close_tag && e.tag != "#document")
            {
                while stack.len() > match_idx {
                    let finished = stack.pop().unwrap();
                    stack
                        .last_mut()
                        .unwrap()
                        .children
                        .push(HtmlNode::Element(finished));
                }
            }
            continue;
        }

        let (self_closing, content) = if let Some(stripped) = trimmed.strip_suffix('/') {
            (true, stripped.trim())
        } else {
            (false, trimmed)
        };
        let (raw_tag, attrs) = parse_html_tag_and_attrs(content);
        let tag = raw_tag.to_ascii_lowercase();
        if tag.is_empty() || !tag.bytes().next().is_some_and(|b| b.is_ascii_alphabetic()) {
            continue;
        }

        let mut el = HtmlElement {
            tag: tag.clone(),
            attrs,
            children: Vec::new(),
        };

        if self_closing || is_void_tag(&tag) {
            stack
                .last_mut()
                .unwrap()
                .children
                .push(HtmlNode::Element(el));
            continue;
        }

        if is_raw_text_tag(&tag) {
            let close_pat = format!("</{tag}");
            let rest = &input[pos..];
            let lower_rest = rest.to_ascii_lowercase();
            if let Some(found) = lower_rest.find(&close_pat) {
                let raw = &rest[..found];
                if !raw.is_empty() {
                    el.children.push(HtmlNode::Text(raw.to_string()));
                }
                let after_open = &rest[found + close_pat.len()..];
                if let Some(gt) = after_open.find('>') {
                    pos += found + close_pat.len() + gt + 1;
                } else {
                    pos = input.len();
                }
            } else {
                if !rest.is_empty() {
                    el.children.push(HtmlNode::Text(rest.to_string()));
                }
                pos = input.len();
            }
            stack
                .last_mut()
                .unwrap()
                .children
                .push(HtmlNode::Element(el));
            continue;
        }

        // Implicitly close sibling <p> when a block-level element opens
        if matches!(
            tag.as_str(),
            "p" | "h1"
                | "h2"
                | "h3"
                | "h4"
                | "h5"
                | "h6"
                | "div"
                | "section"
                | "article"
                | "table"
                | "figure"
                | "ul"
                | "ol"
                | "blockquote"
        ) && stack.last().is_some_and(|top| top.tag == "p")
        {
            let finished = stack.pop().unwrap();
            stack
                .last_mut()
                .unwrap()
                .children
                .push(HtmlNode::Element(finished));
        }

        stack.push(el);
    }

    while stack.len() > 1 {
        let finished = stack.pop().unwrap();
        stack
            .last_mut()
            .unwrap()
            .children
            .push(HtmlNode::Element(finished));
    }
    stack.pop().unwrap()
}

fn find_html_tag_close(s: &str) -> Option<usize> {
    let mut in_quote: Option<char> = None;
    for (idx, ch) in s.char_indices().skip(1) {
        if let Some(q) = in_quote {
            if ch == q {
                in_quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => in_quote = Some(ch),
            '>' => return Some(idx),
            _ => {}
        }
    }
    None
}

fn parse_html_tag_and_attrs(s: &str) -> (String, Vec<(String, String)>) {
    let name_end = s
        .char_indices()
        .find(|(_, ch)| ch.is_whitespace())
        .map(|(i, _)| i)
        .unwrap_or(s.len());
    let name = s[..name_end].to_string();
    let mut rest = s[name_end..].trim_start();
    let mut attrs = Vec::new();
    while !rest.is_empty() {
        let end_key = rest
            .find(|c: char| c.is_whitespace() || c == '=')
            .unwrap_or(rest.len());
        let key = rest[..end_key].trim().to_ascii_lowercase();
        rest = rest[end_key..].trim_start();
        if let Some(after_eq) = rest.strip_prefix('=') {
            rest = after_eq.trim_start();
            let (val, after) =
                if let Some(q) = rest.chars().next().filter(|&c| c == '"' || c == '\'') {
                    let inner = &rest[1..];
                    if let Some(end_q) = inner.find(q) {
                        (&inner[..end_q], inner[end_q + 1..].trim_start())
                    } else {
                        (inner, "")
                    }
                } else {
                    let end_v = rest.find(char::is_whitespace).unwrap_or(rest.len());
                    (&rest[..end_v], rest[end_v..].trim_start())
                };
            if !key.is_empty() {
                attrs.push((key, decode_entities(val)));
            }
            rest = after;
        } else if !key.is_empty() {
            attrs.push((key, String::new()));
        }
    }
    (name, attrs)
}

// ---------------------------------------------------------------------------
// Metadata & container selection
// ---------------------------------------------------------------------------

fn first_meta_content(root: &HtmlElement, names: &[&str]) -> Option<String> {
    let metas = find_all(root, |el| el.tag == "meta");
    for target in names {
        for el in &metas {
            if el
                .attr("name")
                .is_some_and(|n| n.eq_ignore_ascii_case(target))
            {
                if let Some(c) = el.attr("content") {
                    let clean = collapse_ws(c);
                    if !clean.is_empty() {
                        return Some(clean);
                    }
                }
            }
        }
    }
    None
}

fn first_meta_property(root: &HtmlElement, props: &[&str]) -> Option<String> {
    let metas = find_all(root, |el| el.tag == "meta");
    for target in props {
        for el in &metas {
            if el
                .attr("property")
                .is_some_and(|p| p.eq_ignore_ascii_case(target))
            {
                if let Some(c) = el.attr("content") {
                    let clean = collapse_ws(c);
                    if !clean.is_empty() {
                        return Some(clean);
                    }
                }
            }
        }
    }
    None
}

fn find_first_tag_text(root: &HtmlElement, tag: &str) -> Option<String> {
    let matches = find_all(root, |el| el.tag == tag);
    matches
        .into_iter()
        .map(|el| collapse_ws(&decode_entities(&el.raw_text())))
        .find(|s| !s.is_empty())
}

fn find_first_title_heading(root: &HtmlElement) -> Option<String> {
    let h1s = find_all(root, |el| el.tag == "h1");
    for class in [
        "c-article-title",
        "citation__title",
        "highwire-cite-title",
        "wi-article-title",
        "ejp-article-title",
        "article__title",
        "article-title",
        "Head",
    ] {
        if let Some(el) = h1s.iter().find(|el| el.has_class(class)) {
            let txt = el.text_plain();
            if !txt.is_empty() {
                return Some(txt);
            }
        }
    }
    h1s.into_iter()
        .map(|el| el.text_plain())
        .find(|s| !s.is_empty())
}

#[derive(Default)]
struct JsonLdMeta {
    title: Option<String>,
    doi: Option<String>,
    abstract_text: Option<String>,
}

fn extract_json_ld(root: &HtmlElement) -> JsonLdMeta {
    let mut out = JsonLdMeta::default();
    let scripts = find_all(root, |el| {
        el.tag == "script"
            && el
                .attr("type")
                .is_some_and(|t| t.eq_ignore_ascii_case("application/ld+json"))
    });
    for script in scripts {
        let raw = script.raw_text();
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
            continue;
        };
        let candidates = match &val {
            serde_json::Value::Array(arr) => arr.iter().collect::<Vec<_>>(),
            serde_json::Value::Object(map) => match map.get("@graph").and_then(|g| g.as_array()) {
                Some(graph) => graph.iter().collect::<Vec<_>>(),
                None => vec![&val],
            },
            _ => continue,
        };
        for item in candidates {
            let is_article = item.get("@type").and_then(|t| t.as_str()).is_some_and(|t| {
                let tl = t.to_ascii_lowercase();
                tl.contains("article") || tl.contains("scholarly")
            });
            if !is_article && item.get("headline").is_none() {
                continue;
            }
            if out.title.is_none() {
                out.title = item
                    .get("headline")
                    .or_else(|| item.get("name"))
                    .and_then(|v| v.as_str())
                    .map(collapse_ws)
                    .filter(|s| !s.is_empty());
            }
            if out.doi.is_none() {
                out.doi = item
                    .get("identifier")
                    .or_else(|| item.get("sameAs"))
                    .and_then(|v| v.as_str())
                    .and_then(normalize_doi_candidate);
            }
            if out.abstract_text.is_none() {
                out.abstract_text = item
                    .get("description")
                    .and_then(|v| v.as_str())
                    .map(collapse_ws)
                    .filter(|s| !s.is_empty());
            }
        }
    }
    out
}

fn select_primary_container(root: &HtmlElement) -> Option<&HtmlElement> {
    let elements = find_all(root, |_| true);
    for class in [
        "c-article-body",
        "article__body",
        "article-section__full",
        "fulltext-view",
        "hlFld-Fulltext",
        "article-full-text",
        "ejp-article-body",
        "widget-ArticleFulltext",
        "Body",
        "article-body",
    ] {
        if let Some(el) = elements.iter().copied().find(|e| e.has_class(class)) {
            return Some(el);
        }
    }
    for id in ["body", "article-body"] {
        if let Some(el) = elements
            .iter()
            .copied()
            .find(|e| e.attr("id").is_some_and(|i| i.eq_ignore_ascii_case(id)))
        {
            return Some(el);
        }
    }
    for tag in ["article", "main", "body"] {
        if let Some(el) = elements.iter().copied().find(|e| e.tag == tag) {
            return Some(el);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Content walker & noise stripping
// ---------------------------------------------------------------------------

struct HtmlWalkState {
    doc_title_norm: String,
    sections: Vec<NormalizedSection>,
    stack: Vec<NormalizedSection>,
    loose_paragraphs: Vec<String>,
    abstract_parts: Vec<String>,
    tables: Vec<CaptionItem>,
    figures: Vec<CaptionItem>,
    references: Vec<String>,
    seen_para_keys: HashSet<String>,
    sec_seq: usize,
}

impl HtmlWalkState {
    fn new(doc_title_norm: String) -> Self {
        Self {
            doc_title_norm,
            sections: Vec::new(),
            stack: Vec::new(),
            loose_paragraphs: Vec::new(),
            abstract_parts: Vec::new(),
            tables: Vec::new(),
            figures: Vec::new(),
            references: Vec::new(),
            seen_para_keys: HashSet::new(),
            sec_seq: 0,
        }
    }

    fn flush_to_level(&mut self, target_level: u8) {
        while let Some(top) = self.stack.last() {
            if top.level < target_level {
                break;
            }
            let popped = self.stack.pop().unwrap();
            if let Some(parent) = self.stack.last_mut() {
                parent.subsections.push(popped);
            } else {
                self.sections.push(popped);
            }
        }
    }

    fn flush_open_sections(&mut self) {
        self.flush_to_level(0);
    }

    fn push_heading(&mut self, level: u8, heading: String) {
        self.flush_to_level(level);
        self.sec_seq += 1;
        let sec_type = classify_heading_type(&heading);
        self.stack.push(NormalizedSection {
            id: format!("sec_{}", self.sec_seq),
            level,
            heading,
            sec_type,
            paragraphs: Vec::new(),
            subsections: Vec::new(),
        });
    }

    fn push_paragraph(&mut self, text: String) {
        let clean = collapse_ws(&text);
        if clean.len() < 3 {
            return;
        }
        let key = clean.to_ascii_lowercase();
        if is_paywall_or_nav_boilerplate(&key) {
            return;
        }
        if key == self.doc_title_norm || !self.seen_para_keys.insert(key) {
            return;
        }
        if let Some(top) = self.stack.last_mut() {
            top.paragraphs.push(clean);
        } else {
            self.loose_paragraphs.push(clean);
        }
    }
}

fn is_noise_element(el: &HtmlElement) -> bool {
    let tag = el.tag.as_str();
    if tag == "script" {
        return !el
            .attr("type")
            .is_some_and(|t| t.to_ascii_lowercase().contains("math/tex"));
    }
    if matches!(
        tag,
        "style" | "noscript" | "nav" | "footer" | "aside" | "svg" | "form" | "button" | "header"
    ) {
        return true;
    }
    if el.attr("aria-hidden") == Some("true")
        || matches!(
            el.attr("role"),
            Some("navigation") | Some("banner") | Some("dialog") | Some("menu") | Some("search")
        )
    {
        return true;
    }
    let class_id = format!(
        "{} {}",
        el.attr("class").unwrap_or(""),
        el.attr("id").unwrap_or("")
    )
    .to_ascii_lowercase();
    [
        "cookie",
        "advert",
        "banner",
        "sidebar",
        "breadcrumb",
        "share-links",
        "social",
        "metrics-widget",
        "elsevier-banner",
        "referencedby",
        "citing-articles",
        "related-articles",
        "c-article-metrics-bar",
        "c-article-share",
        "u-hide-print",
        "article-tools",
        "altmetric-embed",
        "copyright-statement",
        "toolbox",
        "paywall",
        "purchase",
        "access-options",
        "archive-browser",
        "newsletter",
        "recommender",
        "topbar",
        "dropdown",
        "modal",
        "login",
        "subscribe",
    ]
    .iter()
    .any(|kw| class_id.contains(kw))
}

fn collect_text_preserving_math(el: &HtmlElement) -> String {
    let mut out = String::new();
    fn walk(node: &HtmlElement, out: &mut String) {
        if node.tag == "script"
            && node
                .attr("type")
                .is_some_and(|t| t.to_ascii_lowercase().contains("math/tex"))
        {
            let tex = collapse_ws(&node.raw_text());
            if !tex.is_empty() {
                let is_display = node
                    .attr("type")
                    .is_some_and(|t| t.contains("mode=display"));
                if is_display {
                    let _ = write!(out, " $${tex}$$ ");
                } else {
                    let _ = write!(out, " ${tex}$ ");
                }
            }
            return;
        }
        if let Some(tex) = node.attr("data-tex") {
            let clean = collapse_ws(tex);
            if !clean.is_empty() {
                let _ = write!(out, " ${clean}$ ");
                return;
            }
        }
        if node.tag == "annotation"
            && node
                .attr("encoding")
                .is_some_and(|e| e.to_ascii_lowercase().contains("tex"))
        {
            let tex = collapse_ws(&node.raw_text());
            if !tex.is_empty() {
                let _ = write!(out, " ${tex}$ ");
            }
            return;
        }
        for child in &node.children {
            match child {
                HtmlNode::Text(t) => out.push_str(t),
                HtmlNode::Element(child_el) => {
                    if !is_noise_element(child_el) {
                        walk(child_el, out);
                    }
                }
            }
        }
    }
    walk(el, &mut out);
    collapse_ws(&out)
}

fn is_reference_container(el: &HtmlElement) -> bool {
    let class_id = format!(
        "{} {}",
        el.attr("class").unwrap_or(""),
        el.attr("id").unwrap_or("")
    )
    .to_ascii_lowercase();
    class_id.contains("reference")
        || class_id.contains("ref-list")
        || class_id.contains("bibliography")
}

fn is_abstract_container(el: &HtmlElement) -> bool {
    let class_id = format!(
        "{} {}",
        el.attr("class").unwrap_or(""),
        el.attr("id").unwrap_or("")
    )
    .to_ascii_lowercase();
    class_id.contains("abstract")
}

fn walk_element(el: &HtmlElement, state: &mut HtmlWalkState) {
    if is_noise_element(el) {
        return;
    }
    let tag = el.tag.as_str();

    if matches!(tag, "h1" | "h2" | "h3" | "h4" | "h5" | "h6") {
        let txt = el.text_plain();
        if txt.is_empty() {
            return;
        }
        if tag == "h1" && txt.to_ascii_lowercase() == state.doc_title_norm {
            return;
        }
        let raw_level = tag[1..].parse::<u8>().unwrap_or(2);
        let level = raw_level.saturating_sub(1).max(1);
        state.push_heading(level, txt);
        return;
    }

    if tag == "table" {
        if let Some(tbl) = extract_html_table(el, state.tables.len() + 1) {
            state.tables.push(tbl);
        }
        return;
    }

    if tag == "figure" {
        if let Some(fig) = extract_html_figure(el, state.figures.len() + 1) {
            state.figures.push(fig);
        }
        return;
    }

    if is_reference_container(el) && matches!(tag, "section" | "div" | "ol" | "ul") {
        extract_html_references(el, &mut state.references);
        if !state.references.is_empty() {
            return;
        }
    }

    if is_abstract_container(el) && state.abstract_parts.is_empty() {
        let ps = find_all(el, |c| c.tag == "p");
        let mut p_texts: Vec<String> = ps
            .into_iter()
            .map(collect_text_preserving_math)
            .filter(|s| !s.is_empty())
            .collect();
        if p_texts.is_empty() {
            let t = collect_text_preserving_math(el);
            let stripped = t
                .strip_prefix("Abstract")
                .or_else(|| t.strip_prefix("Summary"))
                .unwrap_or(&t)
                .trim()
                .to_string();
            if !stripped.is_empty() {
                p_texts.push(stripped);
            }
        }
        if !p_texts.is_empty() {
            state.abstract_parts = p_texts;
            return;
        }
    }

    if matches!(tag, "p" | "blockquote") {
        let txt = collect_text_preserving_math(el);
        state.push_paragraph(txt);
        return;
    }

    if tag == "li" {
        let txt = collect_text_preserving_math(el);
        if !txt.is_empty() {
            state.push_paragraph(format!("- {txt}"));
        }
        return;
    }

    for child in &el.children {
        if let HtmlNode::Element(child_el) = child {
            walk_element(child_el, state);
        }
    }
}

fn extract_html_table(el: &HtmlElement, seq: usize) -> Option<CaptionItem> {
    let caption = find_all(el, |c| c.tag == "caption")
        .into_iter()
        .map(|c| c.text_plain())
        .find(|s| !s.is_empty())
        .unwrap_or_default();

    let mut headers = Vec::new();
    let mut rows = Vec::new();
    for (idx, tr) in find_all(el, |c| c.tag == "tr").into_iter().enumerate() {
        let cells_el = tr
            .children
            .iter()
            .filter_map(|c| match c {
                HtmlNode::Element(e) if matches!(e.tag.as_str(), "th" | "td") => Some(e),
                _ => None,
            })
            .collect::<Vec<_>>();
        let cells: Vec<String> = cells_el.iter().map(|c| c.text_plain()).collect();
        if cells.is_empty() {
            continue;
        }
        let all_th = cells_el.iter().all(|c| c.tag == "th");
        if idx == 0 && all_th && headers.is_empty() {
            headers = cells;
        } else {
            rows.push(cells);
        }
    }
    if caption.is_empty() && headers.is_empty() && rows.is_empty() {
        return None;
    }
    let table_md =
        (!headers.is_empty() || !rows.is_empty()).then(|| render_markdown_table(&headers, &rows));
    Some(CaptionItem {
        role: "table_caption",
        label: Some(format!("Table {seq}")),
        caption,
        table_md,
    })
}

fn extract_html_figure(el: &HtmlElement, seq: usize) -> Option<CaptionItem> {
    let caption = find_all(el, |c| c.tag == "figcaption")
        .into_iter()
        .map(|c| c.text_plain())
        .find(|s| !s.is_empty())
        .unwrap_or_default();
    if caption.is_empty() {
        return None;
    }
    Some(CaptionItem {
        role: "figure_caption",
        label: Some(format!("Figure {seq}")),
        caption,
        table_md: None,
    })
}

fn extract_html_references(el: &HtmlElement, refs: &mut Vec<String>) {
    let items = find_all(el, |c| {
        c.tag == "li" || c.has_class("reference-item") || (c.tag == "p" && c.has_class("ref"))
    });
    for item in items {
        let text = item.text_plain();
        if text.len() >= 12 {
            refs.push(text);
        }
    }
}
