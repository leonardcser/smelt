//! Markdown projection of a fetched page for LLM consumption.

use super::dom::{Document, NodeData, NodeId};
use super::{document_title, line_text, SKIP_ELEMENTS};
use smelt_text as text;
use std::collections::HashSet;
use url::Url;

/// Markdown projection of a fetched page: title, body as markdown, and
/// outbound links (deduplicated, fragment-stripped, capped at 50; `javascript:` /
/// `mailto:` / `tel:` / fragment-only targets dropped).
#[derive(Debug, Clone)]
pub struct Markdown {
    pub title: Option<String>,
    pub content: String,
    pub links: Vec<String>,
}

pub fn to_markdown(html: &str, base_url: Option<&str>) -> Markdown {
    let doc = Document::parse(html);
    let links = base_url
        .and_then(|s| Url::parse(s).ok())
        .map(|base| outbound_links(&doc, &base))
        .unwrap_or_default();
    let mut out = String::new();
    html_to_md(&doc, doc.body(), &mut out);
    Markdown {
        title: document_title(&doc),
        content: collapse_blank_lines(&out),
        links,
    }
}

fn outbound_links(doc: &Document, base: &Url) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut links: Vec<String> = Vec::new();
    for href in super::anchor_hrefs(doc) {
        if links.len() >= 50 {
            break;
        }
        let href = text::trim_whitespace(href);
        if href.is_empty() || href.starts_with('#') {
            continue;
        }
        let Ok(mut resolved) = base.join(href) else {
            continue;
        };
        if matches!(resolved.scheme(), "javascript" | "mailto" | "tel") {
            continue;
        }
        resolved.set_fragment(None);
        let s = resolved.to_string();
        if seen.insert(s.clone()) {
            links.push(s);
        }
    }
    links
}

fn html_to_md(doc: &Document, node: NodeId, out: &mut String) {
    let Some(el) = doc.element(node) else {
        return;
    };
    let tag = el.name();
    if SKIP_ELEMENTS.contains(&tag) {
        return;
    }

    match tag {
        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
            let level = tag
                .strip_prefix('h')
                .and_then(|n| n.parse::<usize>().ok())
                .unwrap_or(1);
            out.push('\n');
            for _ in 0..level {
                out.push('#');
            }
            out.push(' ');
            collect_inline_text(doc, node, out);
            out.push_str("\n\n");
        }
        "p" | "div" | "section" | "article" | "main" | "header" | "footer" | "nav" | "aside" => {
            let is_block = matches!(tag, "p" | "div");
            if is_block {
                ensure_blank_line(out);
            }
            walk_children(doc, node, out);
            if is_block {
                out.push('\n');
            }
        }
        "br" => out.push('\n'),
        "hr" => out.push_str("\n---\n\n"),
        "a" => {
            let href = el.attr("href").unwrap_or("");
            let mut link_text = String::new();
            collect_inline_text(doc, node, &mut link_text);
            let trimmed_link_text = text::trim_whitespace(&link_text);
            if trimmed_link_text.is_empty() {
                out.push_str(href);
            } else if href.is_empty() || href.starts_with('#') || is_script(href) {
                out.push_str(&link_text);
            } else {
                out.push('[');
                out.push_str(trimmed_link_text);
                out.push_str("](");
                out.push_str(href);
                out.push(')');
            }
        }
        "img" => {
            let alt = el.attr("alt").unwrap_or("");
            let src = el.attr("src").unwrap_or("");
            if !src.is_empty() {
                out.push_str("![");
                out.push_str(alt);
                out.push_str("](");
                out.push_str(src);
                out.push(')');
            }
        }
        "strong" | "b" => {
            out.push_str("**");
            collect_inline_text(doc, node, out);
            out.push_str("**");
        }
        "em" | "i" => {
            out.push('*');
            collect_inline_text(doc, node, out);
            out.push('*');
        }
        "code" => {
            out.push('`');
            collect_inline_text(doc, node, out);
            out.push('`');
        }
        "pre" => {
            ensure_blank_line(out);
            out.push_str("```\n");
            out.push_str(&doc.text_content(node));
            if !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str("```\n\n");
        }
        "ul" | "ol" => {
            ensure_blank_line(out);
            let ordered = tag == "ol";
            let mut idx = 1u32;
            for li in doc.children(node) {
                if doc.element(li).is_some_and(|el| el.name() == "li") {
                    if ordered {
                        out.push_str(&format!("{idx}. "));
                        idx += 1;
                    } else {
                        out.push_str("- ");
                    }
                    collect_inline_text(doc, li, out);
                    out.push('\n');
                }
            }
            out.push('\n');
        }
        "blockquote" => {
            ensure_blank_line(out);
            let mut inner = String::new();
            walk_children(doc, node, &mut inner);
            for line in text::trim_whitespace(&inner).lines() {
                out.push_str("> ");
                out.push_str(line);
                out.push('\n');
            }
            out.push('\n');
        }
        "table" => {
            ensure_blank_line(out);
            render_table(doc, node, out);
            out.push('\n');
        }
        _ => walk_children(doc, node, out),
    }
}

/// Whether `href` runs script instead of naming a page, with its scheme
/// read as a browser does: in any case, around stray whitespace.
fn is_script(href: &str) -> bool {
    Url::parse(href).is_ok_and(|url| url.scheme() == "javascript")
}

fn walk_children(doc: &Document, node: NodeId, out: &mut String) {
    for child in doc.children(node) {
        match doc.data(child) {
            NodeData::Text(t) => out.push_str(t),
            NodeData::Element(_) => html_to_md(doc, child, out),
            NodeData::Document => {}
        }
    }
}

fn collect_inline_text(doc: &Document, node: NodeId, out: &mut String) {
    for child in doc.children(node) {
        let el = match doc.data(child) {
            NodeData::Text(t) => {
                out.push_str(t);
                continue;
            }
            NodeData::Element(el) => el,
            NodeData::Document => continue,
        };
        let tag = el.name();
        if SKIP_ELEMENTS.contains(&tag) {
            continue;
        }
        match tag {
            "strong" | "b" => {
                out.push_str("**");
                collect_inline_text(doc, child, out);
                out.push_str("**");
            }
            "em" | "i" => {
                out.push('*');
                collect_inline_text(doc, child, out);
                out.push('*');
            }
            "code" => {
                out.push('`');
                collect_inline_text(doc, child, out);
                out.push('`');
            }
            "a" => html_to_md(doc, child, out),
            "br" => out.push('\n'),
            _ => collect_inline_text(doc, child, out),
        }
    }
}

fn ensure_blank_line(out: &mut String) {
    if out.is_empty() {
        return;
    }
    if !out.ends_with('\n') {
        out.push('\n');
    }
    if !out.ends_with("\n\n") {
        out.push('\n');
    }
}

/// Render the rows of `table` itself, one line per row; a nested table
/// shows up as the text of the cell that holds it. A first row made only of
/// `th` cells becomes the header.
fn render_table(doc: &Document, table: NodeId, out: &mut String) {
    let mut row_ids = Vec::new();
    collect_rows(doc, table, &mut row_ids);

    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut has_header = false;
    for row in row_ids {
        let mut cells = Vec::new();
        let mut all_th = true;
        for cell in doc.children(row) {
            let Some(name) = doc.element(cell).map(|el| el.name()) else {
                continue;
            };
            if matches!(name, "th" | "td") {
                all_th &= name == "th";
                cells.push(line_text(doc, cell).replace('|', "\\|"));
            }
        }
        if cells.is_empty() {
            continue;
        }
        if rows.is_empty() {
            has_header = all_th;
        }
        rows.push(cells);
    }

    if rows.is_empty() {
        return;
    }

    let cols = rows.iter().map(|r| r.len()).max().unwrap_or(0);
    for (i, row) in rows.iter().enumerate() {
        out.push('|');
        for col in 0..cols {
            out.push(' ');
            out.push_str(row.get(col).map(|s| s.as_str()).unwrap_or(""));
            out.push_str(" |");
        }
        out.push('\n');
        if has_header && i == 0 {
            out.push('|');
            for _ in 0..cols {
                out.push_str(" --- |");
            }
            out.push('\n');
        }
    }
}

/// `tr` elements under `node`, not descending into nested tables.
fn collect_rows(doc: &Document, node: NodeId, rows: &mut Vec<NodeId>) {
    for child in doc.children(node) {
        match doc.element(child).map(|el| el.name()) {
            Some("tr") => rows.push(child),
            Some("table") | None => {}
            Some(_) => collect_rows(doc, child, rows),
        }
    }
}

fn collapse_blank_lines(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut blank_count = 0u32;
    for line in s.lines() {
        if line.trim().is_empty() {
            blank_count += 1;
            if blank_count <= 2 {
                out.push('\n');
            }
        } else {
            blank_count = 0;
            out.push_str(line);
            out.push('\n');
        }
    }
    text::trim_whitespace(&out).to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── headings + paragraphs ──────────────────────────────────────

    #[test]
    fn to_markdown_renders_headings() {
        let html = "<body><h1>Big</h1><h2>Small</h2></body>";
        let md = to_markdown(html, None);
        assert!(md.content.contains("# Big"));
        assert!(md.content.contains("## Small"));
    }

    #[test]
    fn to_markdown_renders_paragraphs() {
        let html = "<body><p>hello</p><p>world</p></body>";
        let md = to_markdown(html, None);
        assert!(md.content.contains("hello"));
        assert!(md.content.contains("world"));
    }

    #[test]
    fn to_markdown_extracts_title_from_head() {
        let html = "<html><head><title>Doc</title></head><body><p>x</p></body></html>";
        let md = to_markdown(html, None);
        assert_eq!(md.title.as_deref(), Some("Doc"));
    }

    // ── inline formatting ──────────────────────────────────────────

    #[test]
    fn to_markdown_emits_bold_for_strong_and_b() {
        let html = "<body><p>a <strong>x</strong> b <b>y</b></p></body>";
        let md = to_markdown(html, None);
        assert!(md.content.contains("**x**"));
        assert!(md.content.contains("**y**"));
    }

    #[test]
    fn to_markdown_emits_italic_for_em_and_i() {
        let html = "<body><p><em>e</em> <i>i</i></p></body>";
        let md = to_markdown(html, None);
        assert!(md.content.contains("*e*"));
        assert!(md.content.contains("*i*"));
    }

    #[test]
    fn to_markdown_emits_inline_code() {
        let html = "<body><p>see <code>fn x()</code></p></body>";
        let md = to_markdown(html, None);
        assert!(md.content.contains("`fn x()`"));
    }

    #[test]
    fn to_markdown_closes_misnested_inline_tags_per_element() {
        let html = "<p>a <b>bold <i>both</b> italic</i> plain</p>";
        let md = to_markdown(html, None);
        assert_eq!(md.content, "a **bold *both**** italic* plain");
    }

    // ── links + images ─────────────────────────────────────────────

    #[test]
    fn to_markdown_emits_markdown_link_syntax() {
        let html = r#"<body><p><a href="https://x.com">site</a></p></body>"#;
        let md = to_markdown(html, None);
        assert!(md.content.contains("[site](https://x.com)"));
    }

    #[test]
    fn to_markdown_unwraps_link_to_text_when_href_is_fragment_only() {
        let html = r##"<body><p><a href="#anchor">text</a></p></body>"##;
        let md = to_markdown(html, None);
        assert!(md.content.contains("text"));
        assert!(!md.content.contains("](#anchor"));
    }

    #[test]
    fn to_markdown_uses_href_alone_when_link_text_is_empty() {
        let html = r#"<body><a href="https://x.com"></a></body>"#;
        let md = to_markdown(html, None);
        assert!(md.content.contains("https://x.com"));
        assert!(!md.content.contains("[]"));
    }

    #[test]
    fn to_markdown_emits_image_syntax() {
        let html = r#"<body><img src="pic.png" alt="cap"></body>"#;
        let md = to_markdown(html, None);
        assert!(md.content.contains("![cap](pic.png)"));
    }

    #[test]
    fn to_markdown_skips_image_with_empty_src() {
        let html = r#"<body><img alt="x"></body>"#;
        let md = to_markdown(html, None);
        assert!(!md.content.contains("!["));
    }

    #[test]
    fn to_markdown_reads_attributes_containing_gt() {
        let html = r#"<p><a title="a > b" href="/x?y=1&amp;z=2">go</a></p>"#;
        let md = to_markdown(html, None);
        assert_eq!(md.content, "[go](/x?y=1&z=2)");
    }

    // ── pre / hr / br ──────────────────────────────────────────────

    #[test]
    fn to_markdown_wraps_pre_in_triple_backticks() {
        let html = "<body><pre>line1\nline2</pre></body>";
        let md = to_markdown(html, None);
        assert!(md.content.contains("```"));
        assert!(md.content.contains("line1"));
        assert!(md.content.contains("line2"));
    }

    #[test]
    fn to_markdown_keeps_pre_code_verbatim() {
        let html = "<pre><code>fn main() {\n    if a &lt; b { x(); }\n}\n</code></pre>";
        let md = to_markdown(html, None);
        assert_eq!(
            md.content,
            "```\nfn main() {\n    if a < b { x(); }\n}\n```"
        );
    }

    #[test]
    fn to_markdown_renders_hr() {
        let html = "<body><p>a</p><hr><p>b</p></body>";
        let md = to_markdown(html, None);
        assert!(md.content.contains("---"));
    }

    #[test]
    fn to_markdown_br_becomes_newline() {
        let html = "<body><p>a<br>b</p></body>";
        let md = to_markdown(html, None);
        let a = md.content.find('a').unwrap();
        let b = md.content.find('b').unwrap();
        assert!(md.content[a..b].contains('\n'));
    }

    // ── lists ──────────────────────────────────────────────────────

    #[test]
    fn to_markdown_renders_unordered_list_with_dashes() {
        let html = "<body><ul><li>one</li><li>two</li></ul></body>";
        let md = to_markdown(html, None);
        assert!(md.content.contains("- one"));
        assert!(md.content.contains("- two"));
    }

    #[test]
    fn to_markdown_renders_ordered_list_with_numbers() {
        let html = "<body><ol><li>first</li><li>second</li></ol></body>";
        let md = to_markdown(html, None);
        assert!(md.content.contains("1. first"));
        assert!(md.content.contains("2. second"));
    }

    #[test]
    fn to_markdown_keeps_unclosed_list_items_separate() {
        let html = "<ul><li>one<li>two<ul><li>inner</ul><li>three</ul>";
        let md = to_markdown(html, None);
        assert_eq!(md.content, "- one\n- twoinner\n- three");
    }

    // ── blockquote ─────────────────────────────────────────────────

    #[test]
    fn to_markdown_prefixes_blockquote_lines_with_gt() {
        let html = "<body><blockquote>quoted text</blockquote></body>";
        let md = to_markdown(html, None);
        assert!(md.content.contains("> quoted text"));
    }

    // ── tables ─────────────────────────────────────────────────────

    #[test]
    fn to_markdown_renders_table_with_header_separator() {
        let html = "<body><table>\
            <tr><th>name</th><th>val</th></tr>\
            <tr><td>a</td><td>1</td></tr>\
            </table></body>";
        let md = to_markdown(html, None);
        assert!(md.content.contains("| name | val |"));
        assert!(md.content.contains("| --- | --- |"));
        assert!(md.content.contains("| a | 1 |"));
    }

    #[test]
    fn to_markdown_handles_table_without_header() {
        let html = "<body><table><tr><td>x</td><td>y</td></tr></table></body>";
        let md = to_markdown(html, None);
        assert!(md.content.contains("| x | y |"));
        assert!(!md.content.contains("---"));
    }

    #[test]
    fn to_markdown_renders_tables_with_implied_end_tags() {
        let html =
            "<table><thead><tr><th>k<th>v<tbody><tr><td>a<td>1<tr><td>b<td>2</table><p>after";
        let md = to_markdown(html, None);
        assert_eq!(
            md.content,
            "| k | v |\n| --- | --- |\n| a | 1 |\n| b | 2 |\n\nafter"
        );
    }

    #[test]
    fn to_markdown_keeps_row_header_cells_with_their_values() {
        let html = "<table><tr><th colspan=2>Info</th></tr>\
            <tr><th>Developer</th><td>W3C</td></tr>\
            <tr><th>Type</th><td>Markup</td></tr></table>";
        let md = to_markdown(html, None);
        assert_eq!(
            md.content,
            "| Info |  |\n| --- | --- |\n| Developer | W3C |\n| Type | Markup |"
        );
    }

    #[test]
    fn to_markdown_puts_each_table_row_on_one_line() {
        let html =
            "<table><tr><td><style>.x{}</style><p>first</p>\n  <p>a | b</p></td></tr></table>";
        let md = to_markdown(html, None);
        assert_eq!(md.content, "| first a \\| b |");
    }

    #[test]
    fn to_markdown_renders_nested_tables_as_cell_text() {
        let html = "<table><tr><td>outer<table><tr><td>inner</td></tr></table></td><td>2</td></tr></table>";
        let md = to_markdown(html, None);
        assert_eq!(md.content, "| outerinner | 2 |");
    }

    #[test]
    fn to_markdown_keeps_stray_table_text_before_the_table() {
        let html = "<table>caption<tr><td>x</td></tr></table>";
        let md = to_markdown(html, None);
        assert_eq!(md.content, "caption\n\n| x |");
    }

    // ── links collection ───────────────────────────────────────────

    #[test]
    fn to_markdown_collects_outbound_links_when_base_url_given() {
        let html = r#"<body>
            <a href="/foo">a</a>
            <a href="https://other.com/x">b</a>
        </body>"#;
        let md = to_markdown(html, Some("https://example.com"));
        assert_eq!(md.links.len(), 2);
        assert!(md.links.contains(&"https://example.com/foo".to_string()));
        assert!(md.links.contains(&"https://other.com/x".to_string()));
    }

    #[test]
    fn to_markdown_drops_javascript_mailto_tel_fragment_links() {
        let html = r##"<body>
            <a href="javascript:void(0)">js</a>
            <a href="mailto:x@y.com">m</a>
            <a href="tel:+15551234">t</a>
            <a href="#anchor">a</a>
            <a href="https://keep.com">k</a>
        </body>"##;
        let md = to_markdown(html, Some("https://example.com"));
        assert_eq!(md.links, vec!["https://keep.com/"]);
    }

    #[test]
    fn to_markdown_reads_link_schemes_in_any_case() {
        let html = concat!(
            r#"<a href="JavaScript:void(0)">js</a> <a href="java&#9;script:x">tab</a> "#,
            r#"<a href="MAILTO:x@y.com">m</a> <a href=" Tel:+1">t</a>"#,
        );
        let md = to_markdown(html, Some("https://example.com"));
        assert!(md.links.is_empty(), "{:?}", md.links);
        assert_eq!(md.content, "js tab [m](MAILTO:x@y.com) [t]( Tel:+1)");
    }

    #[test]
    fn to_markdown_strips_fragments_from_collected_links() {
        let html = r##"<body><a href="/page#section">a</a></body>"##;
        let md = to_markdown(html, Some("https://example.com"));
        assert_eq!(md.links, vec!["https://example.com/page"]);
    }

    #[test]
    fn to_markdown_dedupes_collected_links() {
        let html = r#"<body>
            <a href="/a">first</a>
            <a href="/a">second</a>
        </body>"#;
        let md = to_markdown(html, Some("https://example.com"));
        assert_eq!(md.links.len(), 1);
    }

    #[test]
    fn to_markdown_caps_collected_links_at_fifty() {
        let mut html = String::from("<body>");
        for i in 0..70 {
            html.push_str(&format!(r#"<a href="/p{i}">x</a>"#));
        }
        html.push_str("</body>");
        let md = to_markdown(&html, Some("https://example.com"));
        assert_eq!(md.links.len(), 50);
    }

    #[test]
    fn to_markdown_skips_link_collection_when_no_base_url() {
        let html = r#"<body><a href="/a">x</a></body>"#;
        let md = to_markdown(html, None);
        assert!(md.links.is_empty());
    }

    // ── whole pages ────────────────────────────────────────────────

    #[test]
    fn to_markdown_renders_a_realistic_page() {
        let html = r#"<!DOCTYPE html>
<html lang=en>
<head>
  <meta charset="utf-8">
  <title>Guide &ndash; Docs</title>
  <script>window.x = "<body>";</script>
  <style>body > p { color: red }</style>
</head>
<body>
  <!-- nav -->
  <nav><a href="/">Home</a></nav>
  <main>
    <h1>Install</h1>
    <p>Run <code>cargo add x</code> &amp; rebuild.
    <p>See <a href="/more?a=1&b=2">more</a>.
  </main>
</body>
</html>"#;
        let md = to_markdown(html, Some("https://docs.example/guide/"));
        assert_eq!(md.title.as_deref(), Some("Guide \u{2013} Docs"));
        assert_eq!(
            md.content,
            "[Home](/)\n\n\n# Install\n\n\nRun `cargo add x` & rebuild.\n\n\nSee [more](/more?a=1&b=2)."
        );
        assert_eq!(
            md.links,
            vec!["https://docs.example/", "https://docs.example/more?a=1&b=2"]
        );
    }
}
