//! Turns fetched bytes into text for the model: HTML becomes Markdown, text stays text.

use dom_smoothie::Config as ReadabilityConfig;
use dom_smoothie::Readability;
use dom_smoothie::TextMode;
use dom_smoothie::dom_query::Document;

/// Below this many characters an extracted article is treated as a failed extraction
/// (cookie banners, "enable JavaScript" stubs) and the whole page is converted instead.
const MIN_ARTICLE_CHARS: usize = 300;

/// Elements that never carry readable content.
const SKIP_TAGS: &[&str] = &[
    "script", "style", "meta", "head", "noscript", "template", "svg", "canvas", "iframe", "object",
    "embed",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConvertedPage {
    pub(crate) title: Option<String>,
    pub(crate) text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContentKind {
    Html,
    Text,
    Pdf,
    Binary,
}

/// Classifies a response by its `Content-Type` and, if that is missing or vague, by sniffing.
pub(crate) fn content_kind(content_type: Option<&str>, body: &[u8]) -> ContentKind {
    let mime = content_type
        .and_then(|value| value.split(';').next())
        .map(|value| value.trim().to_ascii_lowercase())
        .unwrap_or_default();
    match mime.as_str() {
        "text/html" | "application/xhtml+xml" => return ContentKind::Html,
        "application/pdf" => return ContentKind::Pdf,
        _ => {}
    }
    if mime.starts_with("text/")
        || mime.ends_with("+json")
        || mime.ends_with("+xml")
        || matches!(
            mime.as_str(),
            "application/json"
                | "application/xml"
                | "application/javascript"
                | "application/x-javascript"
                | "application/ecmascript"
                | "application/toml"
                | "application/yaml"
                | "application/x-yaml"
                | "application/x-sh"
        )
    {
        return ContentKind::Text;
    }
    if mime.is_empty() || mime == "application/octet-stream" || mime == "binary/octet-stream" {
        let head = String::from_utf8_lossy(&body[..body.len().min(1024)]).to_ascii_lowercase();
        let head = head.trim_start_matches('\u{feff}').trim_start();
        if head.starts_with("<!doctype html") || head.starts_with("<html") {
            return ContentKind::Html;
        }
        if body.starts_with(b"%PDF-") {
            return ContentKind::Pdf;
        }
        if std::str::from_utf8(&body[..body.len().min(4096)]).is_ok() && !body.contains(&0) {
            return ContentKind::Text;
        }
    }
    ContentKind::Binary
}

/// Decodes `body` using the charset from the header or, for HTML, a `<meta charset>`.
pub(crate) fn decode(content_type: Option<&str>, body: &[u8], is_html: bool) -> String {
    let label = content_type
        .and_then(charset_param)
        .or_else(|| is_html.then(|| meta_charset(body)).flatten());
    let encoding = label
        .and_then(|label| encoding_rs::Encoding::for_label(label.as_bytes()))
        .unwrap_or(encoding_rs::UTF_8);
    let (text, _, _) = encoding.decode(body);
    text.into_owned()
}

fn charset_param(content_type: &str) -> Option<String> {
    content_type.split(';').skip(1).find_map(|param| {
        let (name, value) = param.split_once('=')?;
        name.trim()
            .eq_ignore_ascii_case("charset")
            .then(|| value.trim().trim_matches('"').to_string())
    })
}

fn meta_charset(body: &[u8]) -> Option<String> {
    let head = String::from_utf8_lossy(&body[..body.len().min(4096)]).to_ascii_lowercase();
    let start = head.find("charset=")? + "charset=".len();
    let value = head[start..]
        .trim_start_matches(['"', '\''])
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .next()?;
    (!value.is_empty()).then(|| value.to_string())
}

/// Converts an HTML document to Markdown.
///
/// Unless `full_page` is set, the main content is extracted first (Readability), which
/// drops navigation, sidebars and footers. If extraction fails or finds too little, the
/// whole page is converted.
pub(crate) fn html_to_markdown(html: &str, url: &str, full_page: bool) -> ConvertedPage {
    if !full_page && let Some(page) = extract_article(html, url) {
        return page;
    }
    let document = Document::from(html);
    let title = clean_title(&document.select("title").text());
    let body = document.select("body");
    let markdown = if body.exists() {
        body.nodes()
            .iter()
            .map(|node| node.md(Some(SKIP_TAGS)).to_string())
            .collect::<Vec<_>>()
            .join("\n\n")
    } else {
        document.md(Some(SKIP_TAGS)).to_string()
    };
    ConvertedPage {
        title,
        text: tidy_markdown(&markdown),
    }
}

fn extract_article(html: &str, url: &str) -> Option<ConvertedPage> {
    let config = ReadabilityConfig {
        text_mode: TextMode::Markdown,
        ..ReadabilityConfig::default()
    };
    let mut readability = Readability::new(html, Some(url), Some(config)).ok()?;
    let article = readability.parse().ok()?;
    let text = tidy_markdown(&article.text_content);
    if text.chars().count() < MIN_ARTICLE_CHARS {
        return None;
    }
    let mut header = Vec::new();
    if let Some(byline) = article
        .byline
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        header.push(format!("By: {byline}"));
    }
    if let Some(date) = article
        .published_time
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        header.push(format!("Published: {date}"));
    }
    let text = if header.is_empty() {
        text
    } else {
        format!("{}\n\n{text}", header.join("\n"))
    };
    Some(ConvertedPage {
        title: clean_title(&article.title),
        text,
    })
}

fn clean_title(title: &str) -> Option<String> {
    let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
    (!title.is_empty()).then_some(title)
}

/// Trims trailing whitespace, collapses runs of blank lines and unescapes `&amp;` in
/// link targets (the Markdown serializer keeps attribute escaping).
pub(crate) fn tidy_markdown(markdown: &str) -> String {
    let markdown = unescape_link_targets(markdown);
    let mut out = String::with_capacity(markdown.len());
    let mut blank_lines = 0;
    for line in markdown.lines() {
        let line = line.trim_end();
        if line.is_empty() {
            blank_lines += 1;
            if blank_lines > 1 {
                continue;
            }
        } else {
            blank_lines = 0;
        }
        out.push_str(line);
        out.push('\n');
    }
    out.trim().to_string()
}

fn unescape_link_targets(markdown: &str) -> String {
    if !markdown.contains("&amp;") {
        return markdown.to_string();
    }
    let mut out = String::with_capacity(markdown.len());
    let mut rest = markdown;
    while let Some(start) = rest.find("](") {
        let (before, after) = rest.split_at(start + 2);
        out.push_str(before);
        match after.find([')', '\n']) {
            Some(end) => {
                out.push_str(&after[..end].replace("&amp;", "&"));
                rest = &after[end..];
            }
            None => {
                rest = after;
                break;
            }
        }
    }
    out.push_str(rest);
    out
}

/// A window of `text` starting at character `offset`, at most `max_chars` characters and
/// `max_bytes` bytes long. Returns `(window, total_chars, next_offset)`.
pub(crate) fn window(
    text: &str,
    offset: usize,
    max_chars: usize,
    max_bytes: usize,
) -> (&str, usize, Option<usize>) {
    let total = text.chars().count();
    let start = text
        .char_indices()
        .nth(offset)
        .map_or(text.len(), |(index, _)| index);
    let rest = &text[start..];
    let mut end = 0;
    let mut taken = 0;
    for (index, ch) in rest.char_indices() {
        if taken == max_chars || index + ch.len_utf8() > max_bytes {
            break;
        }
        end = index + ch.len_utf8();
        taken += 1;
    }
    let next = (offset + taken < total).then_some(offset + taken);
    (&rest[..end], total, next)
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn classifies_content_types() {
        assert_eq!(
            content_kind(Some("text/html; charset=utf-8"), b""),
            ContentKind::Html
        );
        assert_eq!(
            content_kind(Some("application/json"), b"{}"),
            ContentKind::Text
        );
        assert_eq!(
            content_kind(Some("text/markdown"), b"# x"),
            ContentKind::Text
        );
        assert_eq!(content_kind(Some("application/pdf"), b""), ContentKind::Pdf);
        assert_eq!(content_kind(None, b"%PDF-1.7"), ContentKind::Pdf);
        assert_eq!(
            content_kind(None, b"  <!DOCTYPE html><html></html>"),
            ContentKind::Html
        );
        assert_eq!(
            content_kind(Some("image/png"), b"\x89PNG"),
            ContentKind::Binary
        );
        assert_eq!(content_kind(None, b"plain words"), ContentKind::Text);
    }

    #[test]
    fn decodes_header_and_meta_charsets() {
        assert_eq!(
            decode(Some("text/plain; charset=ISO-8859-1"), b"caf\xe9", false),
            "café"
        );
        assert_eq!(
            decode(
                Some("text/html"),
                b"<meta charset=\"windows-1252\"><p>caf\xe9</p>",
                true
            ),
            "<meta charset=\"windows-1252\"><p>caf\u{e9}</p>"
        );
        assert_eq!(decode(None, "naïve".as_bytes(), false), "naïve");
    }

    #[test]
    fn converts_full_page_without_scripts_or_styles() {
        let html = r#"<html><head><title> Example
            Page </title><style>p{}</style></head>
            <body><h1>Hello</h1><script>evil()</script>
            <p>Some <a href="https://example.com/a">link</a>.</p></body></html>"#;
        let page = html_to_markdown(html, "https://example.com/", true);
        assert_eq!(page.title.as_deref(), Some("Example Page"));
        assert!(page.text.contains("# Hello"), "{}", page.text);
        assert!(
            page.text.contains("[link](https://example.com/a)"),
            "{}",
            page.text
        );
        assert!(!page.text.contains("evil"), "{}", page.text);
        assert!(!page.text.contains("p{}"), "{}", page.text);
    }

    #[test]
    fn extracts_main_article() {
        let paragraph = "This paragraph is part of the article body and has enough words \
                         to look like real content, with commas, clauses, and sentences. ";
        let html = format!(
            "<html><head><title>Article</title></head><body>\
             <nav><a href='/'>Home</a> <a href='/x'>Navigation link</a></nav>\
             <article><h1>Article</h1><p>{paragraph}{paragraph}</p><p>{paragraph}{paragraph}</p><p>{paragraph}{paragraph}</p></article>\
             <footer>Footer junk</footer></body></html>"
        );
        let page = html_to_markdown(&html, "https://example.com/post", false);
        assert!(page.text.contains("article body"), "{}", page.text);
        assert!(!page.text.contains("Navigation link"), "{}", page.text);
        assert!(!page.text.contains("Footer junk"), "{}", page.text);
    }

    #[test]
    fn falls_back_to_full_page_for_short_pages() {
        let html = "<html><body><nav>Menu</nav><p>Short.</p></body></html>";
        let page = html_to_markdown(html, "https://example.com/", false);
        assert!(page.text.contains("Short."), "{}", page.text);
    }

    #[test]
    fn windows_by_characters() {
        let text = "äbcdé";
        assert_eq!(window(text, 0, 2, 100), ("äb", 5, Some(2)));
        assert_eq!(window(text, 2, 10, 100), ("cdé", 5, None));
        assert_eq!(window(text, 9, 2, 100), ("", 5, None));
        // "ä" takes two bytes, so a three-byte budget fits "äb".
        assert_eq!(window(text, 0, 10, 3), ("äb", 5, Some(2)));
    }

    #[test]
    fn tidies_blank_lines() {
        assert_eq!(tidy_markdown("\n\na  \n\n\n\nb\n\n"), "a\n\nb");
        assert_eq!(
            tidy_markdown("[x](https://a/?b=1&amp;c=2) and &amp; [y](z"),
            "[x](https://a/?b=1&c=2) and &amp; [y](z"
        );
    }
}
