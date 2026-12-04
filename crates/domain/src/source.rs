//! Source feed parsing (pure, no network).
//!
//! Turns a sitemap, RSS/Atom document or a listing page's JSON-LD into the
//! normalized items the draft pipeline queues.

use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use scraper::{ElementRef, Html, Selector};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use crate::DomainError;
use crate::config::{SourceConfig, SourceType};

/// The JSON-LD `@type` values that describe a single post.
const POSTING_TYPES: [&str; 3] = ["blogposting", "article", "newsarticle"];

/// One item discovered in a source feed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Item {
    /// Stable dedupe id (the URL slug).
    pub id: String,
    /// The configured source name.
    pub source: String,
    /// The item URL.
    pub url: String,
    /// The item title.
    pub title: String,
    /// A short plain-text excerpt.
    pub excerpt: String,
    /// A cover image URL.
    pub image: String,
    /// The item's publication date, as it arrived.
    pub published: String,
}

impl Item {
    /// The decoded JSON shape.
    pub fn to_json_value(&self) -> Result<serde_json::Value, DomainError> {
        serde_json::to_value(self)
            .map_err(|exc| DomainError::InvalidInput(format!("cannot encode item: {exc}")))
    }

    /// Build from decoded JSON, ignoring unknown keys.
    pub fn from_json_value(value: serde_json::Value) -> Result<Self, DomainError> {
        serde_json::from_value(value)
            .map_err(|exc| DomainError::InvalidInput(format!("invalid item: {exc}")))
    }
}

/// The last path segment of a URL (the stable id we dedupe on).
#[must_use]
pub fn slug_of(url: &str) -> String {
    let path = url
        .split(['?', '#'])
        .next()
        .unwrap_or(url)
        .trim_end_matches('/');
    path.rsplit('/').next().unwrap_or(path).to_string()
}

/// Strip tags, unescape entities, collapse whitespace, optionally truncate.
#[must_use]
pub fn clean_text(text: Option<&str>, limit: usize) -> String {
    let Some(text) = text else {
        return String::new();
    };
    if text.is_empty() {
        return String::new();
    }
    let without_tags = strip_tags(text);
    let decoded = html_escape::decode_html_entities(&without_tags);
    let mut plain = collapse_whitespace(&decoded);
    if limit > 0 && plain.chars().count() > limit {
        let keep: String = plain.chars().take(limit - 1).collect();
        plain = format!("{}…", keep.trim_end());
    }
    plain
}

/// Replace every `<...>` run with a space, like the reference `_TAG_RE`.
fn strip_tags(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let Some(start) = rest.find('<') else {
            out.push_str(rest);
            return out;
        };
        let Some(offset) = rest[start + 1..].find('>') else {
            out.push_str(rest);
            return out;
        };
        if offset == 0 {
            // `<>` is not a tag: the reference pattern needs one character inside.
            out.push_str(&rest[..=start]);
            rest = &rest[start + 1..];
            continue;
        }
        out.push_str(&rest[..start]);
        out.push(' ');
        rest = &rest[start + offset + 2..];
    }
}

/// Collapse every whitespace run to one space and trim both ends.
fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for character in text.chars() {
        if character.is_whitespace() {
            pending_space = true;
        } else {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            out.push(character);
        }
    }
    out
}

/// A minimal XML element: local name, attributes, leading text and children.
///
/// `ElementTree` resolves a default namespace into `{uri}name`; matching on the
/// local name accepts that document and an un-namespaced one alike.
#[derive(Debug, Default)]
struct Element {
    name: String,
    attrs: Vec<(String, String)>,
    text: String,
    children: Vec<Element>,
}

impl Element {
    fn attr(&self, key: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    }

    fn child(&self, name: &str) -> Option<&Self> {
        self.children.iter().find(|child| child.name == name)
    }

    /// The trimmed text of the first direct child with this local name.
    fn child_text(&self, name: &str) -> String {
        self.child(name)
            .map_or_else(String::new, |child| child.text.trim().to_string())
    }
}

/// The local part of a possibly prefixed XML name.
fn local_name(name: &[u8]) -> String {
    let local = match name.iter().rposition(|byte| *byte == b':') {
        Some(index) => &name[index + 1..],
        None => name,
    };
    String::from_utf8_lossy(local).to_string()
}

fn attributes(start: &BytesStart<'_>) -> Result<Vec<(String, String)>, DomainError> {
    let mut attrs = Vec::new();
    for attribute in start.attributes() {
        let attribute = attribute
            .map_err(|exc| DomainError::InvalidInput(format!("invalid xml attribute: {exc}")))?;
        let key = String::from_utf8_lossy(attribute.key.as_ref()).to_string();
        let value = attribute
            .unescape_value()
            .map_err(|exc| DomainError::InvalidInput(format!("invalid xml attribute: {exc}")))?;
        attrs.push((key, value.to_string()));
    }
    Ok(attrs)
}

fn element_from(start: &BytesStart<'_>) -> Result<Element, DomainError> {
    let name = local_name(start.name().as_ref());
    let attrs = attributes(start)?;
    Ok(Element {
        name,
        attrs,
        text: String::new(),
        children: Vec::new(),
    })
}

fn attach(element: Element, stack: &mut [Element], root: &mut Option<Element>) {
    if let Some(parent) = stack.last_mut() {
        parent.children.push(element);
    } else if root.is_none() {
        *root = Some(element);
    }
}

/// Parse an XML document into the minimal element tree.
///
/// A document with no root element is an error, matching `ElementTree`.
fn parse_xml(xml_text: &str) -> Result<Element, DomainError> {
    let mut reader = Reader::from_str(xml_text);
    let mut stack: Vec<Element> = Vec::new();
    let mut root: Option<Element> = None;
    loop {
        let event = reader
            .read_event()
            .map_err(|exc| DomainError::InvalidInput(format!("invalid xml: {exc}")))?;
        match event {
            Event::Start(start) => stack.push(element_from(&start)?),
            Event::Empty(start) => {
                let element = element_from(&start)?;
                attach(element, &mut stack, &mut root);
            }
            Event::Text(text) => {
                if let Some(top) = stack.last_mut() {
                    if top.children.is_empty() {
                        let decoded = text.unescape().map_err(|exc| {
                            DomainError::InvalidInput(format!("invalid xml text: {exc}"))
                        })?;
                        top.text.push_str(&decoded);
                    }
                }
            }
            Event::CData(data) => {
                if let Some(top) = stack.last_mut() {
                    if top.children.is_empty() {
                        let decoded = data.decode().map_err(|exc| {
                            DomainError::InvalidInput(format!("invalid xml text: {exc}"))
                        })?;
                        top.text.push_str(&decoded);
                    }
                }
            }
            Event::End(_) => {
                if let Some(element) = stack.pop() {
                    attach(element, &mut stack, &mut root);
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    root.ok_or_else(|| DomainError::InvalidInput("invalid xml: no root element".to_string()))
}

fn collect_urls(element: &Element, path_prefix: &str, found: &mut Vec<(String, String)>) {
    if element.name == "url" {
        let loc = element.child_text("loc");
        if !loc.is_empty() && (path_prefix.is_empty() || loc.contains(path_prefix)) {
            found.push((element.child_text("lastmod"), loc));
        }
    }
    for child in &element.children {
        collect_urls(child, path_prefix, found);
    }
}

fn descendants<'a>(element: &'a Element, name: &str, out: &mut Vec<&'a Element>) {
    if element.name == name {
        out.push(element);
    }
    for child in &element.children {
        descendants(child, name, out);
    }
}

/// Parse a sitemap's `<loc>` entries whose URL contains `path_prefix`.
///
/// Items are ordered by `<lastmod>` descending; entries without one sort last,
/// in document order. `_excerpt_chars` is accepted for signature parity and
/// unused, exactly like the reference.
pub fn parse_sitemap(
    xml_text: &str,
    path_prefix: &str,
    source_name: &str,
    _excerpt_chars: usize,
) -> Result<Vec<Item>, DomainError> {
    let root = parse_xml(xml_text)?;
    let mut found = Vec::new();
    collect_urls(&root, path_prefix, &mut found);
    // Stable descending sort: ties keep their document order.
    found.sort_by(|left, right| right.0.cmp(&left.0));
    Ok(found
        .into_iter()
        .map(|(published, url)| Item {
            id: slug_of(&url),
            source: source_name.to_string(),
            url,
            published,
            ..Item::default()
        })
        .collect())
}

fn rss_items(root: &Element, source_name: &str, excerpt_chars: usize) -> Vec<Item> {
    let mut nodes = Vec::new();
    descendants(root, "item", &mut nodes);
    let mut items = Vec::new();
    for node in nodes {
        let link = node.child_text("link");
        let url = if link.is_empty() {
            node.child_text("guid")
        } else {
            link
        };
        if url.is_empty() {
            continue;
        }
        let image = node
            .child("enclosure")
            .filter(|enclosure| {
                enclosure
                    .attr("type")
                    .unwrap_or_default()
                    .starts_with("image")
            })
            .and_then(|enclosure| enclosure.attr("url"))
            .map(str::to_string)
            .unwrap_or_default();
        items.push(Item {
            id: slug_of(&url),
            source: source_name.to_string(),
            url,
            title: clean_text(Some(&node.child_text("title")), 0),
            excerpt: clean_text(Some(&node.child_text("description")), excerpt_chars),
            image,
            published: node.child_text("pubDate"),
        });
    }
    items
}

fn atom_items(root: &Element, source_name: &str, excerpt_chars: usize) -> Vec<Item> {
    let mut nodes = Vec::new();
    descendants(root, "entry", &mut nodes);
    let mut items = Vec::new();
    for node in nodes {
        let mut url = String::new();
        let mut image = String::new();
        for link in node.children.iter().filter(|child| child.name == "link") {
            let rel = link.attr("rel").unwrap_or("alternate");
            let href = link.attr("href").unwrap_or_default();
            if rel == "enclosure" && image.is_empty() {
                image = href.to_string();
            } else if (rel == "alternate" || rel.is_empty()) && url.is_empty() {
                url = href.to_string();
            }
        }
        if url.is_empty() {
            continue;
        }
        let summary = {
            let summary = node.child_text("summary");
            if summary.is_empty() {
                node.child_text("content")
            } else {
                summary
            }
        };
        let published = {
            let published = node.child_text("published");
            if published.is_empty() {
                node.child_text("updated")
            } else {
                published
            }
        };
        items.push(Item {
            id: slug_of(&url),
            source: source_name.to_string(),
            url,
            title: clean_text(Some(&node.child_text("title")), 0),
            excerpt: clean_text(Some(&summary), excerpt_chars),
            image,
            published,
        });
    }
    items
}

/// Parse an RSS 2.0 or Atom document into items (document order).
pub fn parse_rss(
    xml_text: &str,
    source_name: &str,
    excerpt_chars: usize,
) -> Result<Vec<Item>, DomainError> {
    let root = parse_xml(xml_text)?;
    let items = rss_items(&root, source_name, excerpt_chars);
    if !items.is_empty() {
        return Ok(items);
    }
    Ok(atom_items(&root, source_name, excerpt_chars))
}

/// Dispatch to the parser for the source's type.
pub fn parse_source(
    source: &SourceConfig,
    text: &str,
    excerpt_chars: usize,
) -> Result<Vec<Item>, DomainError> {
    match source.kind {
        SourceType::Rss => parse_rss(text, &source.name, excerpt_chars),
        SourceType::Index => Ok(parse_index(
            text,
            &source.url,
            &source.path_prefix,
            &source.name,
            excerpt_chars,
        )),
        SourceType::Sitemap => {
            parse_sitemap(text, &source.path_prefix, &source.name, excerpt_chars)
        }
    }
}

/// The bits of a post/listing page we enrich a draft from.
#[derive(Debug, Default)]
struct PostPage {
    /// Lowercased `property`/`name` to `content`, first one wins.
    meta: Vec<(String, String)>,
    /// Every `application/ld+json` block, in document order.
    jsonld: Vec<String>,
    /// Every `<a href>`, in document order.
    links: Vec<String>,
    /// The last `<link rel="canonical" href>` seen.
    canonical: String,
    /// The document title's text.
    title: String,
}

/// Every element matching `css`, in document order.
fn select<'a>(document: &'a Html, css: &str) -> Vec<ElementRef<'a>> {
    match Selector::parse(css) {
        Ok(selector) => document.select(&selector).collect(),
        Err(_) => Vec::new(),
    }
}

fn parse_page(html_text: &str) -> PostPage {
    let document = Html::parse_document(html_text);
    let mut page = PostPage::default();

    for element in select(&document, "meta") {
        let value = element.value();
        let key = value
            .attr("property")
            .filter(|key| !key.is_empty())
            .or_else(|| value.attr("name"));
        if let (Some(key), Some(content)) = (key, value.attr("content")) {
            let key = key.to_lowercase();
            if !key.is_empty() && !page.meta.iter().any(|(existing, _)| *existing == key) {
                page.meta.push((key, content.to_string()));
            }
        }
    }

    for element in select(&document, "script") {
        if element.value().attr("type") == Some("application/ld+json") {
            page.jsonld.push(element.text().collect());
        }
    }

    for element in select(&document, "link") {
        let value = element.value();
        if value.attr("rel") == Some("canonical") {
            page.canonical = value.attr("href").unwrap_or_default().to_string();
        }
    }

    for element in select(&document, "a") {
        if let Some(href) = element.value().attr("href") {
            if !href.is_empty() {
                page.links.push(href.to_string());
            }
        }
    }

    if let Some(element) = select(&document, "title").first() {
        page.title = element.text().collect();
    }

    page
}

/// A JSON scalar as Python's `str()` would render it, for the fields we read.
fn value_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        _ => String::new(),
    }
}

fn stringish(value: Option<&Value>) -> Option<String> {
    value.map(value_string).filter(|text| !text.is_empty())
}

fn json_blocks(page: &PostPage) -> Vec<Value> {
    page.jsonld
        .iter()
        .filter_map(|block| serde_json::from_str::<Value>(block).ok())
        .collect()
}

fn walk_jsonld<'a>(value: &'a Value, out: &mut Vec<&'a Value>) {
    match value {
        Value::Object(map) => {
            out.push(value);
            if let Some(Value::Array(entries)) = map.get("@graph") {
                for entry in entries {
                    walk_jsonld(entry, out);
                }
            }
        }
        Value::Array(entries) => {
            for entry in entries {
                walk_jsonld(entry, out);
            }
        }
        _ => {}
    }
}

fn first_posting(blocks: &[Value]) -> Option<&Value> {
    for block in blocks {
        let mut nodes = Vec::new();
        walk_jsonld(block, &mut nodes);
        for node in nodes {
            let Some(kind) = node.get("@type").and_then(Value::as_str) else {
                continue;
            };
            let kind = kind.to_lowercase();
            if POSTING_TYPES.contains(&kind.as_str()) {
                return Some(node);
            }
        }
    }
    None
}

fn first_image(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Object(map)) => map.get("url").map(value_string).unwrap_or_default(),
        Some(Value::Array(entries)) => {
            for entry in entries {
                let image = first_image(Some(entry));
                if !image.is_empty() {
                    return image;
                }
            }
            String::new()
        }
        _ => String::new(),
    }
}

/// Enrich a post from its page: JSON-LD `BlogPosting`, then og/meta fallback.
#[must_use]
pub fn parse_blog_posting(
    html_text: &str,
    url: &str,
    source_name: &str,
    excerpt_chars: usize,
) -> Item {
    let page = parse_page(html_text);
    let blocks = json_blocks(&page);
    let posting = first_posting(&blocks);
    let field = |key: &str| posting.and_then(|node| node.get(key));
    let meta = |key: &str| {
        page.meta
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.clone())
            .filter(|value| !value.is_empty())
    };

    let title = stringish(field("headline"))
        .or_else(|| stringish(field("name")))
        .or_else(|| meta("og:title"))
        .or_else(|| Some(page.title.clone()).filter(|title| !title.is_empty()));
    let excerpt = stringish(field("description"))
        .or_else(|| meta("og:description"))
        .or_else(|| meta("description"));
    let image = first_image(field("image"));
    let published = stringish(field("datePublished")).or_else(|| meta("article:published_time"));
    let final_url = if page.canonical.is_empty() {
        url
    } else {
        page.canonical.as_str()
    };

    Item {
        id: slug_of(url),
        source: source_name.to_string(),
        url: final_url.to_string(),
        title: clean_text(title.as_deref(), 0),
        excerpt: clean_text(excerpt.as_deref(), excerpt_chars),
        image: if image.is_empty() {
            meta("og:image").unwrap_or_default()
        } else {
            image
        },
        published: published.unwrap_or_default(),
    }
}

fn item_list_entries(node: &Value) -> &[Value] {
    let Some(map) = node.as_object() else {
        return &[];
    };
    if let Some(Value::Array(entries)) = map.get("itemListElement") {
        return entries;
    }
    if let Some(Value::Object(main)) = map.get("mainEntity") {
        if let Some(Value::Array(entries)) = main.get("itemListElement") {
            return entries;
        }
    }
    &[]
}

fn join_url(base_url: &str, href: &str) -> String {
    match Url::parse(base_url) {
        Ok(base) => base
            .join(href)
            .map_or_else(|_| href.to_string(), |joined| joined.to_string()),
        Err(_) => href.to_string(),
    }
}

fn add_index_item(
    items: &mut Vec<Item>,
    seen: &mut Vec<String>,
    url: &str,
    title: &str,
    path_prefix: &str,
    source_name: &str,
) {
    if url.is_empty() || (!path_prefix.is_empty() && !url.contains(path_prefix)) {
        return;
    }
    let slug = slug_of(url);
    if slug.is_empty() || seen.contains(&slug) {
        return;
    }
    seen.push(slug.clone());
    items.push(Item {
        id: slug,
        source: source_name.to_string(),
        url: url.to_string(),
        title: clean_text(Some(title), 0),
        ..Item::default()
    });
}

/// Detect posts from a listing page's JSON-LD `ItemList` (anchor fallback).
///
/// `_excerpt_chars` is accepted for signature parity and unused, exactly like
/// the reference.
#[must_use]
pub fn parse_index(
    html_text: &str,
    base_url: &str,
    path_prefix: &str,
    source_name: &str,
    _excerpt_chars: usize,
) -> Vec<Item> {
    let page = parse_page(html_text);
    let mut items = Vec::new();
    let mut seen = Vec::new();

    for block in json_blocks(&page) {
        let mut nodes = Vec::new();
        walk_jsonld(&block, &mut nodes);
        for node in nodes {
            for entry in item_list_entries(node) {
                let Some(entry) = entry.as_object() else {
                    continue;
                };
                let url = entry
                    .get("url")
                    .map(value_string)
                    .filter(|url| !url.is_empty())
                    .or_else(|| {
                        entry
                            .get("item")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                    .unwrap_or_default();
                let name = entry.get("name").map(value_string).unwrap_or_default();
                add_index_item(&mut items, &mut seen, &url, &name, path_prefix, source_name);
            }
        }
    }

    if items.is_empty() {
        for href in &page.links {
            let joined = join_url(base_url, href);
            add_index_item(&mut items, &mut seen, &joined, "", path_prefix, source_name);
        }
    }

    items
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    const SITEMAP: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
<url><loc>https://atento.vn</loc></url>
<url><loc>https://atento.vn/blog</loc></url>
<url><loc>https://atento.vn/blog/old-post</loc><lastmod>2026-07-01T00:00:00.000Z</lastmod></url>
<url><loc>https://atento.vn/blog/new-post</loc><lastmod>2026-08-18T10:18:01.169Z</lastmod></url>
<url><loc>https://atento.vn/event/foo</loc><lastmod>2026-09-07T00:00:00.000Z</lastmod></url>
</urlset>"#;

    const RSS: &str = r#"<?xml version="1.0"?>
<rss version="2.0"><channel>
<title>Example feed</title>
<item>
  <title>Post &amp; One</title>
  <link>https://example.com/blog/post-one</link>
  <description><![CDATA[<p>Hello <b>world</b>.</p>]]></description>
  <pubDate>Mon, 18 Aug 2026 10:18:01 GMT</pubDate>
  <enclosure url="https://example.com/img1.jpg" type="image/jpeg"/>
</item>
<item>
  <title>Post Two</title>
  <link>https://example.com/blog/post-two</link>
  <description>Plain text summary</description>
</item>
</channel></rss>"#;

    const ATOM: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Atom feed</title>
  <entry>
    <title>Atom One</title>
    <link rel="alternate" href="https://example.com/blog/atom-one"/>
    <link rel="enclosure" href="https://example.com/a.jpg"/>
    <summary>Summary one</summary>
    <published>2026-08-18T10:00:00Z</published>
  </entry>
</feed>"#;

    const POST_HTML: &str = r#"<html><head>
<link rel="canonical" href="https://atento.vn/blog/canon">
<meta property="og:title" content="OG title">
<meta property="og:description" content="OG desc">
<meta property="og:image" content="https://img/og.jpg">
<script type="application/ld+json">
{"@context":"https://schema.org","@graph":[
 {"@type":"BreadcrumbList"},
 {"@type":"BlogPosting","headline":"JSON-LD headline","description":"JSON-LD summary",
  "image":["https://img/cover.jpg"],"datePublished":"2026-08-18T10:00:00Z"}
]}
</script></head><body></body></html>"#;

    const OG_ONLY: &str = r#"<html><head>
<meta property="og:title" content="Only OG">
<meta property="og:description" content="Desc only">
<meta property="og:image" content="https://img/x.jpg">
<meta property="article:published_time" content="2026-08-18T10:00:00Z">
<title>Fallback title</title></head></html>"#;

    const INDEX_HTML: &str = r#"<html><head><script type="application/ld+json">
{"@type":"CollectionPage","name":"Blog Atento","mainEntity":{"@type":"ItemList","itemListElement":[
 {"@type":"ListItem","position":1,"name":"First","url":"https://atento.vn/blog/first"},
 {"@type":"ListItem","position":2,"name":"Second","url":"https://atento.vn/blog/second"}
]}}</script></head><body>
<a href="/blog/first">First</a><a href="/about">About</a>
</body></html>"#;

    const ANCHOR_ONLY: &str = r#"<html><body><a href="/blog/one">One</a><a href="/blog/two">Two</a><a href="/about">x</a></body></html>"#;

    #[test]
    fn a_slug_is_the_last_path_segment() {
        assert_eq!(slug_of("https://x.test/blog/a-post/?q=1"), "a-post");
        assert_eq!(slug_of("https://x.test/"), "x.test");
    }

    #[test]
    fn last_segment() {
        assert_eq!(slug_of("https://atento.vn/blog/code-gioi"), "code-gioi");
    }

    #[test]
    fn trailing_slash_and_query() {
        assert_eq!(slug_of("https://atento.vn/blog/post/?utm=1"), "post");
    }

    #[test]
    fn strips_tags_and_unescapes() {
        assert_eq!(
            clean_text(Some("<p>Hello <b>world</b> &amp; co</p>"), 0),
            "Hello world & co"
        );
    }

    #[test]
    fn truncates_with_ellipsis() {
        let out = clean_text(Some("abcdefghij"), 5);
        assert!(out.ends_with('…'));
        assert_eq!(out.chars().count(), 5);
    }

    #[test]
    fn filters_to_prefix_and_orders_by_lastmod() {
        let items = parse_sitemap(SITEMAP, "/blog/", "atento-blog", 0).unwrap();
        let ids: Vec<&str> = items.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, ["new-post", "old-post"]);
        assert_eq!(items[0].url, "https://atento.vn/blog/new-post");
        assert_eq!(items[0].published, "2026-08-18T10:18:01.169Z");
        assert_eq!(items[0].source, "atento-blog");
    }

    #[test]
    fn no_prefix_keeps_everything() {
        let items = parse_sitemap(SITEMAP, "", "", 0).unwrap();
        let urls: Vec<&str> = items.iter().map(|item| item.url.as_str()).collect();
        assert!(urls.contains(&"https://atento.vn/event/foo"));
        assert!(urls.contains(&"https://atento.vn/blog/new-post"));
    }

    #[test]
    fn rss_items() {
        let items = parse_rss(RSS, "feed", 0).unwrap();
        let ids: Vec<&str> = items.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, ["post-one", "post-two"]);
        let first = &items[0];
        assert_eq!(first.title, "Post & One");
        assert_eq!(first.excerpt, "Hello world .");
        assert_eq!(first.image, "https://example.com/img1.jpg");
        assert_eq!(first.published, "Mon, 18 Aug 2026 10:18:01 GMT");
        assert_eq!(items[1].image, "");
    }

    #[test]
    fn atom_entries() {
        let items = parse_rss(ATOM, "feed", 0).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "atom-one");
        assert_eq!(items[0].url, "https://example.com/blog/atom-one");
        assert_eq!(items[0].image, "https://example.com/a.jpg");
        assert_eq!(items[0].excerpt, "Summary one");
    }

    #[test]
    fn excerpt_truncation() {
        let items = parse_rss(RSS, "", 5).unwrap();
        assert!(items[1].excerpt.ends_with('…'));
    }

    #[test]
    fn dispatch_sitemap() {
        let source = SourceConfig {
            name: "s".to_string(),
            kind: SourceType::Sitemap,
            url: "u".to_string(),
            path_prefix: "/blog/".to_string(),
            lang: String::new(),
        };
        let items = parse_source(&source, SITEMAP, 0).unwrap();
        let ids: Vec<&str> = items.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, ["new-post", "old-post"]);
    }

    #[test]
    fn dispatch_rss() {
        let source = SourceConfig {
            name: "s".to_string(),
            kind: SourceType::Rss,
            url: "u".to_string(),
            ..SourceConfig::default()
        };
        let items = parse_source(&source, RSS, 0).unwrap();
        let ids: Vec<&str> = items.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, ["post-one", "post-two"]);
    }

    #[test]
    fn from_config_defaults() {
        let source: SourceConfig =
            serde_yaml::from_str("name: n\nurl: https://x\npath_prefix: /b/\n").unwrap();
        assert_eq!(source.kind, SourceType::Sitemap);
        assert_eq!(source.name, "n");
    }

    #[test]
    fn bad_xml_raises() {
        assert!(parse_sitemap("not xml", "/blog/", "", 0).is_err());
    }

    #[test]
    fn prefers_jsonld_and_canonical() {
        let item = parse_blog_posting(POST_HTML, "https://atento.vn/blog/post-x", "s", 0);
        assert_eq!(item.title, "JSON-LD headline");
        assert_eq!(item.excerpt, "JSON-LD summary");
        assert_eq!(item.image, "https://img/cover.jpg");
        assert_eq!(item.published, "2026-08-18T10:00:00Z");
        assert_eq!(item.url, "https://atento.vn/blog/canon");
        // The id follows the fetched url, not the canonical one.
        assert_eq!(item.id, "post-x");
    }

    #[test]
    fn og_fallback_without_jsonld() {
        let item = parse_blog_posting(OG_ONLY, "https://example.com/blog/p", "", 0);
        assert_eq!(item.title, "Only OG");
        assert_eq!(item.excerpt, "Desc only");
        assert_eq!(item.image, "https://img/x.jpg");
        assert_eq!(item.published, "2026-08-18T10:00:00Z");
    }

    #[test]
    fn blog_posting_excerpt_truncation() {
        let item = parse_blog_posting(POST_HTML, "https://x/p", "", 5);
        assert!(item.excerpt.ends_with('…'));
    }

    #[test]
    fn reads_item_list() {
        let items = parse_index(INDEX_HTML, "https://atento.vn/blog", "/blog/", "s", 0);
        let ids: Vec<&str> = items.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, ["first", "second"]);
        assert_eq!(items[0].title, "First");
    }

    #[test]
    fn anchor_fallback_is_absolute() {
        let items = parse_index(ANCHOR_ONLY, "https://atento.vn/blog", "/blog/", "s", 0);
        let ids: Vec<&str> = items.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids.len(), 2);
        assert!(ids.contains(&"one"));
        assert!(ids.contains(&"two"));
        assert_eq!(items[0].url, "https://atento.vn/blog/one");
    }

    #[test]
    fn filters_by_prefix() {
        let items = parse_index(INDEX_HTML, "https://atento.vn", "/blog/", "", 0);
        let ids: Vec<&str> = items.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, ["first", "second"]);
    }

    #[test]
    fn empty_when_nothing_matches() {
        assert_eq!(
            parse_index("<html></html>", "https://x", "/blog/", "", 0),
            Vec::<Item>::new()
        );
    }
}
