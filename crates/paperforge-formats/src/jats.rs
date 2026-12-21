//! Tolerant pure-Rust JATS/PMC XML normalizer.

use crate::text::{
    classify_heading_type, collapse_ws, decode_entities, extract_doi_from_text, finalize_document,
    normalize_doi_candidate, render_markdown_table, CaptionItem,
};
use crate::{DocumentFormat, NormalizedDocument, NormalizedSection};
use std::collections::HashSet;

/// Parse a PMC / publisher JATS XML document into a [`NormalizedDocument`].
///
/// Tolerates XML declarations, namespaces (`jats:article`, `xlink:href`),
/// CDATA sections, HTML/XML entities, and minor unclosed formatting tags.
pub fn normalize_jats_xml(xml: &str) -> NormalizedDocument {
    let mut doc = NormalizedDocument::empty(DocumentFormat::JatsXml);
    let trimmed = xml.trim_start_matches('\u{feff}');
    let Some(root) = parse_xml_root(trimmed) else {
        return doc;
    };

    let article = find_descendant_ci(&root, &["article", "tei", "tei.2"]).unwrap_or(&root);

    doc.doi = find_article_id(article, "doi")
        .and_then(|d| normalize_doi_candidate(&d))
        .or_else(|| article.attr("doi").and_then(normalize_doi_candidate));

    doc.title = first_child_path_text(
        article,
        &["front", "article-meta", "title-group", "article-title"],
    )
    .or_else(|| first_descendant_text(article, "article-title"));

    doc.abstract_text = extract_jats_abstract(article);

    let mut tables = Vec::new();
    let mut figures = Vec::new();
    let mut sections = Vec::new();
    let mut sec_seq = 0usize;

    if let Some(body) = find_child_ci(article, "body") {
        let mut root_paras = Vec::new();
        for child in body.element_children() {
            match child.local_name().to_ascii_lowercase().as_str() {
                "sec" => {
                    sections.push(extract_jats_sec(
                        child,
                        1,
                        &mut sec_seq,
                        &mut tables,
                        &mut figures,
                    ));
                }
                "p" | "disp-formula" | "formula" => {
                    let txt = collapse_ws(&child.inner_text());
                    if !txt.is_empty() {
                        root_paras.push(txt);
                    }
                }
                "table-wrap" => {
                    if let Some(tbl) = extract_jats_table_wrap(child, tables.len() + 1) {
                        tables.push(tbl);
                    }
                }
                "fig" => {
                    if let Some(fig) = extract_jats_fig(child, figures.len() + 1) {
                        figures.push(fig);
                    }
                }
                _ => {}
            }
        }
        if !root_paras.is_empty() {
            sections.insert(
                0,
                NormalizedSection {
                    id: "sec_0".into(),
                    level: 1,
                    heading: "Body".into(),
                    sec_type: None,
                    paragraphs: root_paras,
                    subsections: Vec::new(),
                },
            );
        }
    }

    collect_jats_floats(article, &mut tables, &mut figures);
    doc.sections = sections;
    doc.references = extract_jats_references(article);

    let table_items: Vec<CaptionItem> = tables.into_iter().map(|(_, c)| c).collect();
    let fig_items: Vec<CaptionItem> = figures.into_iter().map(|(_, c)| c).collect();
    finalize_document(&mut doc, &fig_items, &table_items);
    doc
}

// ---------------------------------------------------------------------------
// Minimal tolerant XML tree parser (zero external dependencies)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum XmlNode {
    Element(XmlElement),
    Text(String),
}

#[derive(Debug, Clone)]
struct XmlElement {
    name: String,
    attrs: Vec<(String, String)>,
    children: Vec<XmlNode>,
}

impl XmlElement {
    fn local_name(&self) -> &str {
        self.name
            .rsplit_once(':')
            .map(|(_, local)| local)
            .unwrap_or(&self.name)
    }

    fn attr(&self, key: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| {
                let lk = k.rsplit_once(':').map(|(_, l)| l).unwrap_or(k);
                k.eq_ignore_ascii_case(key) || lk.eq_ignore_ascii_case(key)
            })
            .map(|(_, v)| v.as_str())
    }

    fn inner_text(&self) -> String {
        let mut out = String::new();
        self.collect_text(&mut out);
        out
    }

    fn collect_text(&self, out: &mut String) {
        for child in &self.children {
            match child {
                XmlNode::Text(t) => out.push_str(t),
                XmlNode::Element(el) => {
                    let lname = el.local_name().to_ascii_lowercase();
                    if lname == "break" {
                        out.push(' ');
                    } else {
                        el.collect_text(out);
                    }
                    if matches!(
                        lname.as_str(),
                        "surname" | "given-names" | "p" | "title" | "td" | "th" | "label"
                    ) && !out.ends_with(char::is_whitespace)
                    {
                        out.push(' ');
                    }
                }
            }
        }
    }

    fn element_children(&self) -> impl Iterator<Item = &XmlElement> {
        self.children.iter().filter_map(|n| match n {
            XmlNode::Element(e) => Some(e),
            XmlNode::Text(_) => None,
        })
    }
}

fn parse_xml_root(input: &str) -> Option<XmlElement> {
    let mut pos = 0usize;
    let mut stack: Vec<XmlElement> = Vec::new();
    let mut root: Option<XmlElement> = None;

    while pos < input.len() {
        if let Some(lt_rel) = input[pos..].find('<') {
            let text_slice = &input[pos..pos + lt_rel];
            if !text_slice.is_empty() {
                if let Some(top) = stack.last_mut() {
                    top.children
                        .push(XmlNode::Text(decode_entities(text_slice)));
                }
            }
            pos += lt_rel;

            if input[pos..].starts_with("<!--") {
                if let Some(end) = input[pos + 4..].find("-->") {
                    pos += 4 + end + 3;
                    continue;
                }
                break;
            }
            if input[pos..].starts_with("<![CDATA[") {
                if let Some(end) = input[pos + 9..].find("]]>") {
                    let cdata = &input[pos + 9..pos + 9 + end];
                    if let Some(top) = stack.last_mut() {
                        top.children.push(XmlNode::Text(cdata.to_string()));
                    }
                    pos += 9 + end + 3;
                    continue;
                }
                break;
            }
            if input[pos..].starts_with("<?") {
                if let Some(end) = input[pos + 2..].find("?>") {
                    pos += 2 + end + 2;
                    continue;
                }
                break;
            }
            if input[pos..].starts_with("<!") {
                pos = skip_xml_declaration(input, pos);
                continue;
            }

            let Some(gt_rel) = find_tag_close(&input[pos..]) else {
                break;
            };
            let tag_inner = &input[pos + 1..pos + gt_rel];
            pos += gt_rel + 1;

            let trimmed = tag_inner.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(closing) = trimmed.strip_prefix('/') {
                let close_name = closing.trim();
                let close_local = close_name
                    .rsplit_once(':')
                    .map(|(_, l)| l)
                    .unwrap_or(close_name);
                if let Some(match_idx) = stack.iter().rposition(|e| {
                    e.name.eq_ignore_ascii_case(close_name)
                        || e.local_name().eq_ignore_ascii_case(close_local)
                }) {
                    while stack.len() > match_idx {
                        let finished = stack.pop().unwrap();
                        if let Some(parent) = stack.last_mut() {
                            parent.children.push(XmlNode::Element(finished));
                        } else {
                            root = Some(finished);
                        }
                    }
                }
                continue;
            }

            let (self_closing, content) = if let Some(stripped) = trimmed.strip_suffix('/') {
                (true, stripped.trim())
            } else {
                (false, trimmed)
            };
            let (name, attrs) = parse_tag_name_and_attrs(content);
            if name.is_empty() {
                continue;
            }
            let el = XmlElement {
                name,
                attrs,
                children: Vec::new(),
            };
            if self_closing {
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(XmlNode::Element(el));
                } else if root.is_none() {
                    root = Some(el);
                }
            } else {
                stack.push(el);
            }
        } else {
            let tail = &input[pos..];
            if !tail.is_empty() {
                if let Some(top) = stack.last_mut() {
                    top.children.push(XmlNode::Text(decode_entities(tail)));
                }
            }
            break;
        }
    }

    while let Some(finished) = stack.pop() {
        if let Some(parent) = stack.last_mut() {
            parent.children.push(XmlNode::Element(finished));
        } else {
            root = Some(finished);
        }
    }
    root
}

fn skip_xml_declaration(input: &str, start: usize) -> usize {
    let mut depth = 0usize;
    let mut in_quote: Option<char> = None;
    for (off, ch) in input[start..].char_indices() {
        if let Some(q) = in_quote {
            if ch == q {
                in_quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => in_quote = Some(ch),
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            '>' if depth == 0 => return start + off + 1,
            _ => {}
        }
    }
    input.len()
}

fn find_tag_close(s: &str) -> Option<usize> {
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

fn parse_tag_name_and_attrs(s: &str) -> (String, Vec<(String, String)>) {
    let name_end = s
        .char_indices()
        .find(|(_, ch)| ch.is_whitespace())
        .map(|(i, _)| i)
        .unwrap_or(s.len());
    let name = s[..name_end].to_string();
    let mut rest = s[name_end..].trim_start();
    let mut attrs = Vec::new();
    while !rest.is_empty() {
        let Some(eq) = rest.find('=') else {
            break;
        };
        let key = rest[..eq].trim().to_string();
        rest = rest[eq + 1..].trim_start();
        let (val, after) = if let Some(q) = rest.chars().next().filter(|&c| c == '"' || c == '\'') {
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
    }
    (name, attrs)
}

// ---------------------------------------------------------------------------
// JATS extraction helpers
// ---------------------------------------------------------------------------

fn find_child_ci<'a>(el: &'a XmlElement, name: &str) -> Option<&'a XmlElement> {
    el.element_children()
        .find(|c| c.local_name().eq_ignore_ascii_case(name))
}

fn find_descendant_ci<'a>(el: &'a XmlElement, names: &[&str]) -> Option<&'a XmlElement> {
    if names
        .iter()
        .any(|n| el.local_name().eq_ignore_ascii_case(n))
    {
        return Some(el);
    }
    for c in el.element_children() {
        if let Some(found) = find_descendant_ci(c, names) {
            return Some(found);
        }
    }
    None
}

fn first_child_path_text(el: &XmlElement, path: &[&str]) -> Option<String> {
    let mut cur = el;
    for seg in path {
        cur = find_child_ci(cur, seg)?;
    }
    let txt = collapse_ws(&cur.inner_text());
    (!txt.is_empty()).then_some(txt)
}

fn first_descendant_text(el: &XmlElement, name: &str) -> Option<String> {
    let found = find_descendant_ci(el, &[name])?;
    let txt = collapse_ws(&found.inner_text());
    (!txt.is_empty()).then_some(txt)
}

fn find_article_id(article: &XmlElement, pub_id_type: &str) -> Option<String> {
    let meta = find_child_ci(article, "front")
        .and_then(|f| find_child_ci(f, "article-meta"))
        .unwrap_or(article);
    for child in meta.element_children() {
        if child.local_name().eq_ignore_ascii_case("article-id")
            && child
                .attr("pub-id-type")
                .is_some_and(|t| t.eq_ignore_ascii_case(pub_id_type))
        {
            let val = collapse_ws(&child.inner_text());
            if !val.is_empty() {
                return Some(val);
            }
        }
    }
    None
}

fn extract_jats_abstract(article: &XmlElement) -> Option<String> {
    let meta = find_child_ci(article, "front").and_then(|f| find_child_ci(f, "article-meta"))?;
    let abs = find_child_ci(meta, "abstract")?;
    let mut parts = Vec::new();
    for child in abs.element_children() {
        match child.local_name().to_ascii_lowercase().as_str() {
            "p" => {
                let txt = collapse_ws(&child.inner_text());
                if !txt.is_empty() {
                    parts.push(txt);
                }
            }
            "sec" => {
                let sub_title = find_child_ci(child, "title")
                    .map(|t| collapse_ws(&t.inner_text()))
                    .unwrap_or_default();
                let mut body = Vec::new();
                for p in child
                    .element_children()
                    .filter(|c| c.local_name().eq_ignore_ascii_case("p"))
                {
                    let txt = collapse_ws(&p.inner_text());
                    if !txt.is_empty() {
                        body.push(txt);
                    }
                }
                if !body.is_empty() {
                    if sub_title.is_empty() {
                        parts.push(body.join(" "));
                    } else {
                        parts.push(format!("{sub_title}: {}", body.join(" ")));
                    }
                }
            }
            _ => {}
        }
    }
    if parts.is_empty() {
        let txt = collapse_ws(&abs.inner_text());
        (!txt.is_empty()).then_some(txt)
    } else {
        Some(parts.join("\n\n"))
    }
}

fn extract_jats_sec(
    sec: &XmlElement,
    level: u8,
    sec_seq: &mut usize,
    tables: &mut Vec<(String, CaptionItem)>,
    figures: &mut Vec<(String, CaptionItem)>,
) -> NormalizedSection {
    *sec_seq += 1;
    let id = sec
        .attr("id")
        .map(String::from)
        .unwrap_or_else(|| format!("sec_{sec_seq}"));
    let heading = find_child_ci(sec, "title")
        .map(|t| collapse_ws(&t.inner_text()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("Section {sec_seq}"));
    let sec_type = sec
        .attr("sec-type")
        .map(String::from)
        .or_else(|| classify_heading_type(&heading));

    let mut paragraphs = Vec::new();
    let mut subsections = Vec::new();

    for child in sec.element_children() {
        match child.local_name().to_ascii_lowercase().as_str() {
            "p" | "disp-formula" | "formula" => {
                let txt = collapse_ws(&child.inner_text());
                if !txt.is_empty() {
                    paragraphs.push(txt);
                }
            }
            "list" => {
                let ordered = child.attr("list-type").is_some_and(|t| {
                    t.eq_ignore_ascii_case("order") || t.eq_ignore_ascii_case("ordered")
                });
                for (idx, item) in child
                    .element_children()
                    .filter(|e| e.local_name().eq_ignore_ascii_case("list-item"))
                    .enumerate()
                {
                    let txt = collapse_ws(&item.inner_text());
                    if !txt.is_empty() {
                        let prefix = if ordered {
                            format!("{}.", idx + 1)
                        } else {
                            "-".into()
                        };
                        paragraphs.push(format!("{prefix} {txt}"));
                    }
                }
            }
            "statement" | "boxed-text" => {
                for inner in child.element_children() {
                    match inner.local_name().to_ascii_lowercase().as_str() {
                        "p" | "disp-formula" | "formula" => {
                            let txt = collapse_ws(&inner.inner_text());
                            if !txt.is_empty() {
                                paragraphs.push(txt);
                            }
                        }
                        "table-wrap" => {
                            if let Some(tbl) = extract_jats_table_wrap(inner, tables.len() + 1) {
                                tables.push(tbl);
                            }
                        }
                        "fig" => {
                            if let Some(fig) = extract_jats_fig(inner, figures.len() + 1) {
                                figures.push(fig);
                            }
                        }
                        _ => {}
                    }
                }
            }
            "sec" => {
                subsections.push(extract_jats_sec(
                    child,
                    (level + 1).min(6),
                    sec_seq,
                    tables,
                    figures,
                ));
            }
            "table-wrap" => {
                if let Some(tbl) = extract_jats_table_wrap(child, tables.len() + 1) {
                    tables.push(tbl);
                }
            }
            "fig" => {
                if let Some(fig) = extract_jats_fig(child, figures.len() + 1) {
                    figures.push(fig);
                }
            }
            _ => {}
        }
    }

    NormalizedSection {
        id,
        level,
        heading,
        sec_type,
        paragraphs,
        subsections,
    }
}

fn extract_jats_table_wrap(tw: &XmlElement, seq: usize) -> Option<(String, CaptionItem)> {
    let id = tw
        .attr("id")
        .map(String::from)
        .unwrap_or_else(|| format!("tbl_{seq}"));
    let label = find_child_ci(tw, "label")
        .map(|l| collapse_ws(&l.inner_text()))
        .filter(|s| !s.is_empty());
    let caption = find_child_ci(tw, "caption")
        .map(|c| collapse_ws(&c.inner_text()))
        .unwrap_or_default();

    let mut headers = Vec::new();
    let mut rows = Vec::new();
    if let Some(tbl) = find_descendant_ci(tw, &["table"]) {
        if let Some(thead) = find_child_ci(tbl, "thead") {
            if let Some(tr) = find_child_ci(thead, "tr") {
                for cell in tr.element_children() {
                    if matches!(cell.local_name().to_ascii_lowercase().as_str(), "th" | "td") {
                        headers.push(collapse_ws(&cell.inner_text()));
                    }
                }
            }
        }
        let body_containers: Vec<&XmlElement> = tbl
            .element_children()
            .filter(|c| c.local_name().eq_ignore_ascii_case("tbody"))
            .collect();
        let row_parents = if body_containers.is_empty() {
            vec![tbl]
        } else {
            body_containers
        };
        for parent in row_parents {
            for tr in parent
                .element_children()
                .filter(|c| c.local_name().eq_ignore_ascii_case("tr"))
            {
                let cells: Vec<String> = tr
                    .element_children()
                    .filter(|c| matches!(c.local_name().to_ascii_lowercase().as_str(), "td" | "th"))
                    .map(|c| collapse_ws(&c.inner_text()))
                    .collect();
                if !cells.is_empty() {
                    if headers.is_empty()
                        && rows.is_empty()
                        && tr
                            .element_children()
                            .all(|c| c.local_name().eq_ignore_ascii_case("th"))
                    {
                        headers = cells;
                    } else {
                        rows.push(cells);
                    }
                }
            }
        }
    }

    if label.is_none() && caption.is_empty() && headers.is_empty() && rows.is_empty() {
        return None;
    }
    let table_md =
        (!headers.is_empty() || !rows.is_empty()).then(|| render_markdown_table(&headers, &rows));
    Some((
        id,
        CaptionItem {
            role: "table_caption",
            label,
            caption,
            table_md,
        },
    ))
}

fn extract_jats_fig(fig: &XmlElement, seq: usize) -> Option<(String, CaptionItem)> {
    let id = fig
        .attr("id")
        .map(String::from)
        .unwrap_or_else(|| format!("fig_{seq}"));
    let label = find_child_ci(fig, "label")
        .map(|l| collapse_ws(&l.inner_text()))
        .filter(|s| !s.is_empty());
    let caption = find_child_ci(fig, "caption")
        .map(|c| collapse_ws(&c.inner_text()))
        .unwrap_or_default();
    if label.is_none() && caption.is_empty() {
        return None;
    }
    Some((
        id,
        CaptionItem {
            role: "figure_caption",
            label,
            caption,
            table_md: None,
        },
    ))
}

fn collect_jats_floats(
    article: &XmlElement,
    tables: &mut Vec<(String, CaptionItem)>,
    figures: &mut Vec<(String, CaptionItem)>,
) {
    let mut existing_tbl_ids: HashSet<String> = tables.iter().map(|(id, _)| id.clone()).collect();
    let mut existing_fig_ids: HashSet<String> = figures.iter().map(|(id, _)| id.clone()).collect();
    for container_name in ["floats-group", "back"] {
        if let Some(container) = find_child_ci(article, container_name) {
            for child in container.element_children() {
                if child.local_name().eq_ignore_ascii_case("table-wrap") {
                    if let Some((id, item)) = extract_jats_table_wrap(child, tables.len() + 1) {
                        if existing_tbl_ids.insert(id.clone()) {
                            tables.push((id, item));
                        }
                    }
                } else if child.local_name().eq_ignore_ascii_case("fig") {
                    if let Some((id, item)) = extract_jats_fig(child, figures.len() + 1) {
                        if existing_fig_ids.insert(id.clone()) {
                            figures.push((id, item));
                        }
                    }
                }
            }
        }
    }
}

fn extract_jats_references(article: &XmlElement) -> Vec<String> {
    let Some(back) = find_child_ci(article, "back") else {
        return Vec::new();
    };
    let mut refs = Vec::new();
    for rl in back
        .element_children()
        .filter(|c| c.local_name().eq_ignore_ascii_case("ref-list"))
    {
        for r in rl
            .element_children()
            .filter(|c| c.local_name().eq_ignore_ascii_case("ref"))
        {
            let citation_el = find_child_ci(r, "mixed-citation")
                .or_else(|| find_child_ci(r, "element-citation"))
                .unwrap_or(r);
            let mut text = collapse_ws(&citation_el.inner_text());
            if text.is_empty() {
                continue;
            }
            if let Some(label) = find_child_ci(r, "label")
                .map(|l| collapse_ws(&l.inner_text()))
                .filter(|s| !s.is_empty())
            {
                if !text.starts_with(&label) {
                    let sep = if label.ends_with('.') || label.ends_with(']') {
                        " "
                    } else {
                        ". "
                    };
                    text = format!("{label}{sep}{text}");
                }
            }
            if extract_doi_from_text(&text).is_none() {
                if let Some(doi) = citation_el
                    .element_children()
                    .find(|c| {
                        c.local_name().eq_ignore_ascii_case("pub-id")
                            && c.attr("pub-id-type")
                                .is_some_and(|t| t.eq_ignore_ascii_case("doi"))
                    })
                    .map(|c| collapse_ws(&c.inner_text()))
                    .filter(|s| !s.is_empty())
                {
                    text = format!("{text} doi:{doi}");
                }
            }
            refs.push(text);
        }
    }
    refs
}
