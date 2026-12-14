//! HTML capability - pure parsing, no I/O. Exposes title, links, plain
//! text, and a markdown projection for LLM consumption.

mod dom;
mod entities;
mod markdown;
mod tokenizer;

use dom::{Document, NodeData, NodeId};
use smelt_text::{self as text, cell_width};
use std::collections::HashSet;
use url::Url;

pub use markdown::{to_markdown, Markdown};

/// Elements whose content is never shown as page text.
const SKIP_ELEMENTS: &[&str] = &[
    "script", "style", "noscript", "iframe", "object", "embed", "meta", "link", "svg", "template",
];

fn trim_owned(value: String) -> String {
    text::trim_whitespace(&value).to_owned()
}

pub fn title(html: &str) -> Option<String> {
    document_title(&Document::parse(html))
}

fn document_title(doc: &Document) -> Option<String> {
    doc.elements(doc.root())
        .find(|(_, el)| el.name() == "title")
        .map(|(id, _)| trim_owned(doc.text_content(id)))
        .filter(|s| !s.is_empty())
}

/// `href` values of `<a>` elements in document order.
fn anchor_hrefs(doc: &Document) -> impl Iterator<Item = &str> {
    doc.elements(doc.root())
        .filter(|(_, el)| el.name() == "a")
        .filter_map(|(_, el)| el.attr("href"))
}

/// Extract `<a href>` targets, resolved against `base_url`. Output preserves insertion order, deduplicated.
pub fn links(html: &str, base_url: Option<&str>) -> Vec<String> {
    let doc = Document::parse(html);
    let base = base_url.and_then(|s| Url::parse(s).ok());
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<String> = Vec::new();

    for href in anchor_hrefs(&doc) {
        let resolved = match &base {
            Some(b) => b.join(href).map(|u| u.to_string()).unwrap_or_default(),
            None => href.to_string(),
        };
        if resolved.is_empty() {
            continue;
        }
        if seen.insert(resolved.clone()) {
            out.push(resolved);
        }
    }
    out
}

#[derive(Debug, Clone)]
pub struct DdgResult {
    pub title: String,
    pub link: String,
    pub description: String,
}

/// Parse `html.duckduckgo.com/html/` results. Returns at most 20 entries;
/// ads and rows with empty title or unresolvable link are skipped.
pub fn parse_ddg_results(html: &str) -> Vec<DdgResult> {
    let doc = Document::parse(html);
    let rows = doc.elements(doc.root()).filter(|(_, el)| {
        el.name() == "div"
            && (el.has_class("result") || el.has_class("web-result"))
            && !el.has_class("result--ad")
    });
    let anchor = |row: NodeId, class: &str| {
        doc.elements(row)
            .find(|(_, el)| el.name() == "a" && el.has_class(class))
    };

    let mut results = Vec::new();
    for (row, _) in rows {
        if results.len() >= 20 {
            break;
        }
        let Some((title_id, title_el)) = anchor(row, "result__a") else {
            continue;
        };
        let title = trim_owned(doc.text_content(title_id));
        if title.is_empty() {
            continue;
        }
        let Some(link) = extract_ddg_url(title_el.attr("href").unwrap_or("")) else {
            continue;
        };
        if link.starts_with("https://duckduckgo.com/y.js") {
            continue;
        }
        let description = anchor(row, "result__snippet")
            .map(|(id, _)| trim_owned(doc.text_content(id)))
            .unwrap_or_default();
        results.push(DdgResult {
            title,
            link,
            description,
        });
    }
    results
}

/// The page a result links to: the `uddg` target of a DuckDuckGo redirect,
/// or the href itself, when it is an absolute http(s) URL. Returned without
/// the edge spaces and inner tabs and line breaks URL parsing ignores.
fn extract_ddg_url(ddg_url: &str) -> Option<String> {
    let target = match ddg_url.split_once("uddg=") {
        Some((_, after)) => {
            let encoded = after.split('&').next().unwrap_or(after);
            let (k, v) = url::form_urlencoded::parse(encoded.as_bytes()).next()?;
            if v.is_empty() {
                k.into_owned()
            } else {
                format!("{k}={v}")
            }
        }
        None => ddg_url.to_owned(),
    };
    let target: String = target
        .trim_matches(|c: char| c <= ' ')
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
        .collect();
    let url = Url::parse(&target).ok()?;
    matches!(url.scheme(), "http" | "https").then_some(target)
}

/// Plain-text DOM projection: skips script/style, collapses whitespace,
/// block elements introduce newlines. Not a faithful renderer.
pub fn to_text(html: &str) -> String {
    let doc = Document::parse(html);
    let mut out = String::new();
    push_visible_text(&doc, doc.root(), &mut out);
    collapse_whitespace(&out, true)
}

/// Visible text of `node` on a single line.
fn line_text(doc: &Document, node: NodeId) -> String {
    let mut out = String::new();
    push_visible_text(doc, node, &mut out);
    collapse_whitespace(&out, false)
}

/// Text under `node` minus skipped elements; block ends add a newline.
fn push_visible_text(doc: &Document, node: NodeId, out: &mut String) {
    match doc.data(node) {
        NodeData::Element(el) => {
            let name = el.name();
            if SKIP_ELEMENTS.contains(&name) {
                return;
            }
            let block = matches!(
                name,
                "p" | "div"
                    | "br"
                    | "li"
                    | "tr"
                    | "h1"
                    | "h2"
                    | "h3"
                    | "h4"
                    | "h5"
                    | "h6"
                    | "section"
                    | "article"
                    | "header"
                    | "footer"
                    | "blockquote"
            );
            for child in doc.children(node) {
                push_visible_text(doc, child, out);
            }
            if block {
                out.push('\n');
            }
        }
        NodeData::Text(text) => out.push_str(text),
        NodeData::Document => {
            for child in doc.children(node) {
                push_visible_text(doc, child, out);
            }
        }
    }
}

/// Collapse whitespace runs to one space, or to one newline when the run
/// has a line break and `keep_newlines` is set.
fn collapse_whitespace(s: &str, keep_newlines: bool) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_was_space = true;
    let mut last_was_newline = true;
    for grapheme in cell_width::graphemes(s) {
        if grapheme.chars().all(char::is_whitespace) {
            if keep_newlines && (grapheme.contains('\n') || grapheme.contains('\r')) {
                if !last_was_newline {
                    if last_was_space {
                        out.pop();
                    }
                    out.push('\n');
                }
                last_was_newline = true;
                last_was_space = true;
            } else if !last_was_space {
                out.push(' ');
                last_was_space = true;
            }
        } else {
            out.push_str(grapheme);
            last_was_space = false;
            last_was_newline = false;
        }
    }
    text::trim_whitespace(&out).to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_finds_document_title() {
        let html = "<html><head><title>  hello  </title></head><body></body></html>";
        assert_eq!(title(html), Some("hello".into()));
    }

    #[test]
    fn html_whitespace_normalization_keeps_graphemes_atomic() {
        let html = "<html><head><title> \u{301}title\u{600} </title></head><body></body></html>";
        assert_eq!(title(html).as_deref(), Some(" \u{301}title\u{600} "));
        assert_eq!(
            collapse_whitespace(" \u{301}x\u{600} ", true),
            " \u{301}x\u{600} "
        );
    }

    #[test]
    fn title_returns_none_when_missing() {
        assert!(title("<html><body>x</body></html>").is_none());
    }

    #[test]
    fn links_resolve_against_base() {
        let html =
            r#"<a href="/foo">A</a><a href="https://example.com/b">B</a><a href="/foo">A</a>"#;
        let l = links(html, Some("https://docs.rs/x/y"));
        assert_eq!(l.len(), 2);
        assert_eq!(l[0], "https://docs.rs/foo");
        assert_eq!(l[1], "https://example.com/b");
    }

    #[test]
    fn to_text_strips_tags_and_collapses_space() {
        let html =
            "<html><body><p>Hello   <b>world</b></p><script>x=1</script><p>Bye</p></body></html>";
        let t = to_text(html);
        assert!(t.contains("Hello world"));
        assert!(t.contains("Bye"));
        assert!(!t.contains("x=1"));
    }

    #[test]
    fn to_text_skips_styles() {
        let html = "<html><body><style>a{}</style><p>Hi</p></body></html>";
        assert_eq!(to_text(html).trim(), "Hi");
    }

    // ── title ──────────────────────────────────────────────────────

    #[test]
    fn title_preserves_literal_content_per_html_rcdata_rules() {
        // HTML5 parses <title> as RCDATA: nested tags are kept verbatim.
        let html = "<title>a <em>b</em> c</title>";
        assert_eq!(title(html), Some("a <em>b</em> c".into()));
    }

    #[test]
    fn title_returns_none_when_blank() {
        let html = "<title>   </title>";
        assert!(title(html).is_none());
    }

    #[test]
    fn title_decodes_character_references() {
        let html = "<title>Q&amp;A &mdash; Tips &#8211; &copy 2024</title>";
        assert_eq!(
            title(html).as_deref(),
            Some("Q&A \u{2014} Tips \u{2013} \u{A9} 2024")
        );
    }

    // ── links ──────────────────────────────────────────────────────

    #[test]
    fn links_without_base_returns_raw_hrefs() {
        let html = r#"<a href="/foo">A</a><a href="/bar">B</a>"#;
        let l = links(html, None);
        assert_eq!(l, vec!["/foo", "/bar"]);
    }

    #[test]
    fn links_dedupes_repeated_targets() {
        let html = r#"<a href="x">1</a><a href="x">2</a><a href="x">3</a>"#;
        let l = links(html, None);
        assert_eq!(l.len(), 1);
    }

    #[test]
    fn links_skips_missing_href() {
        let html = r#"<a>no href</a><a href="ok">yes</a>"#;
        let l = links(html, None);
        assert_eq!(l, vec!["ok"]);
    }

    #[test]
    fn links_invalid_base_falls_back_to_no_resolution() {
        let html = r#"<a href="/foo">a</a>"#;
        let l = links(html, Some("not-a-url"));
        // url::Url::parse fails on "not-a-url"; base becomes None, raw href returned.
        assert_eq!(l, vec!["/foo"]);
    }

    #[test]
    fn links_decode_attribute_references_and_keep_query_strings() {
        let html = r#"<A HREF='/s?q=a&amp;b&copy=1&lang=en'>x</A><a href=/plain>y</a>"#;
        let l = links(html, None);
        assert_eq!(l, vec!["/s?q=a&b&copy=1&lang=en", "/plain"]);
    }

    #[test]
    fn links_ignore_anchors_inside_comments_and_scripts() {
        let html =
            r#"<!-- <a href="/c">c</a> --><script>"<a href='/s'>"</script><a href="/ok">ok</a>"#;
        assert_eq!(links(html, None), vec!["/ok"]);
    }

    // ── DDG result parsing ─────────────────────────────────────────

    #[test]
    fn parse_ddg_results_extracts_basic_fields() {
        let html = r#"
            <div class="result">
                <a class="result__a" href="https://example.com">Example</a>
                <a class="result__snippet">A short description.</a>
            </div>
        "#;
        let r = parse_ddg_results(html);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].title, "Example");
        assert_eq!(r[0].link, "https://example.com");
        assert_eq!(r[0].description, "A short description.");
    }

    #[test]
    fn parse_ddg_results_extracts_url_from_uddg_param() {
        let html = r#"
            <div class="result">
                <a class="result__a" href="/l/?uddg=https%3A%2F%2Freal.example%2Fpage&rut=abc">Real</a>
            </div>
        "#;
        let r = parse_ddg_results(html);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].link, "https://real.example/page");
    }

    #[test]
    fn parse_ddg_results_skips_empty_title() {
        let html = r#"
            <div class="result">
                <a class="result__a" href="https://example.com"></a>
            </div>
        "#;
        let r = parse_ddg_results(html);
        assert!(r.is_empty());
    }

    #[test]
    fn parse_ddg_results_skips_when_link_extraction_fails() {
        let html = r#"
            <div class="result">
                <a class="result__a" href="ftp://nope">Title</a>
            </div>
        "#;
        // Only http(s) targets are pages to open, so the entry is dropped.
        let r = parse_ddg_results(html);
        assert!(r.is_empty());
    }

    #[test]
    fn parse_ddg_results_caps_at_twenty() {
        let mut html = String::new();
        for i in 0..25 {
            html.push_str(&format!(
                r#"<div class="result"><a class="result__a" href="https://e{i}.com">t{i}</a></div>"#
            ));
        }
        let r = parse_ddg_results(&html);
        assert_eq!(r.len(), 20);
    }

    #[test]
    fn parse_ddg_results_web_result_class_alternate_works() {
        let html = r#"
            <div class="web-result">
                <a class="result__a" href="https://x.com">X</a>
            </div>
        "#;
        let r = parse_ddg_results(html);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].link, "https://x.com");
    }

    #[test]
    fn parse_ddg_results_skips_ads() {
        let html = r#"
            <div class="result results_links result--ad">
                <a class="result__a" href="https://duckduckgo.com/y.js?ad_domain=ad.example">Ad</a>
            </div>
            <div class="result results_links">
                <a class="result__a" href="https://duckduckgo.com/y.js?ad_domain=other.example">Unmarked ad</a>
            </div>
            <div class="result results_links">
                <a class="result__a" href="https://organic.example">Organic</a>
            </div>
        "#;
        let r = parse_ddg_results(html);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].link, "https://organic.example");
    }

    // ── to_text ────────────────────────────────────────────────────

    #[test]
    fn to_text_inserts_newlines_between_blocks() {
        let html = "<p>one</p><p>two</p>";
        let t = to_text(html);
        assert!(t.contains("one"));
        assert!(t.contains("two"));
        // Block elements introduce a newline between them.
        let one = t.find("one").unwrap();
        let two = t.find("two").unwrap();
        assert!(t[one..two].contains('\n'));
    }

    #[test]
    fn to_text_collapses_space_before_a_line_break() {
        assert_eq!(
            to_text("<p>one </p>\t<p>two \n three</p>"),
            "one\ntwo\nthree"
        );
    }

    #[test]
    fn to_text_skips_iframes_and_svg() {
        let html = "<p>before</p><iframe>inside-frame</iframe><svg>vector</svg><p>after</p>";
        let t = to_text(html);
        assert!(!t.contains("inside-frame"));
        assert!(!t.contains("vector"));
        assert!(t.contains("before"));
        assert!(t.contains("after"));
    }

    #[test]
    fn to_text_reads_pages_with_doctype_and_leading_comments() {
        let html = "<!DOCTYPE html>\n<!-- generated --><html><body><p>Hello</p></body></html>";
        assert_eq!(to_text(html), "Hello");
    }

    #[test]
    fn to_text_keeps_script_markup_out_of_the_page() {
        let html = "<div>a<script>document.write('</div><p>leak</p>')</script>b</div><template><p>inert</p></template>";
        assert_eq!(to_text(html), "ab");
    }

    #[test]
    fn to_text_tolerates_unclosed_and_misnested_tags() {
        let html = "<p>one<p>two <b>bold <i>both</b> italic</i><ul><li>x<li>y</ul>";
        assert_eq!(to_text(html), "one\ntwo bold both italic\nx\ny");
    }

    #[test]
    fn arbitrary_input_never_panics() {
        const PIECES: &[&str] = &[
            "<",
            ">",
            "</",
            "/>",
            "<!--",
            "-->",
            "<!",
            "<?",
            "<![CDATA[",
            "]]>",
            "&",
            "&#",
            "&#x",
            ";",
            "amp",
            "\"",
            "'",
            "=",
            " ",
            "\n",
            "\r",
            "a",
            "div",
            "p",
            "li",
            "ul",
            "table",
            "tr",
            "td",
            "th",
            "b",
            "i",
            "a href=",
            "script",
            "style",
            "title",
            "textarea",
            "pre",
            "svg",
            "math",
            "foreignObject",
            "plaintext",
            "select",
            "option",
            "body",
            "html",
            "head",
            "é",
            "漢",
            "\u{1F600}",
            "\u{301}",
            "\0",
        ];
        let mut state = 0x2545_F491_4F6C_DD1D_u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..2000 {
            let len = (next() % 64) as usize;
            let html: String = (0..len)
                .map(|_| PIECES[(next() % PIECES.len() as u64) as usize])
                .collect();
            let _ = title(&html);
            let _ = links(&html, Some("https://example.com/"));
            let _ = to_text(&html);
            let _ = to_markdown(&html, Some("https://example.com/"));
            let _ = parse_ddg_results(&html);
        }
    }

    #[test]
    fn deeply_nested_input_parses() {
        let depth = 5_000;
        let html = "<div><span>".repeat(depth) + "x";
        assert_eq!(to_text(&html), "x");
        assert!(to_markdown(&html, None).content.contains('x'));
    }

    // ── extract_ddg_url ────────────────────────────────────────────

    #[test]
    fn extract_ddg_url_returns_direct_http_urls() {
        assert_eq!(
            extract_ddg_url("https://example.com/page").as_deref(),
            Some("https://example.com/page")
        );
        assert_eq!(
            extract_ddg_url(" http://x.\norg\t").as_deref(),
            Some("http://x.org")
        );
    }

    #[test]
    fn extract_ddg_url_rejects_targets_that_are_not_http_pages() {
        assert_eq!(extract_ddg_url("ftp://x"), None);
        assert_eq!(extract_ddg_url("/relative"), None);
        assert_eq!(extract_ddg_url("https://"), None);
        assert_eq!(extract_ddg_url("/l/?uddg=..%2Fup"), None);
        assert_eq!(extract_ddg_url("/l/?uddg=javascript%3Aalert(1)"), None);
    }

    #[test]
    fn extract_ddg_url_decodes_uddg_param() {
        let url = "/l/?uddg=https%3A%2F%2Fdest.example%2Fpath&rut=x";
        assert_eq!(
            extract_ddg_url(url).as_deref(),
            Some("https://dest.example/path")
        );
    }
}
