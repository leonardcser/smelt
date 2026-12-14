//! Check page text normalization, Markdown links and search result extraction.

mod generate;

use arbitrary::Arbitrary;
use generate::{base_url, html_source};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use smelt_text::{cell_width, trim_whitespace};
use smelt_tools::html;
use std::collections::HashSet;

#[derive(Arbitrary, Debug, Serialize, Deserialize)]
pub struct Input {
    #[arbitrary(with = html_source)]
    html: String,
    #[arbitrary(with = base_url)]
    base: Option<String>,
}

pub fn run(input: Input) {
    let source = input.html.as_str();
    let base = input.base.as_deref();
    let text = html::to_text(source);
    assert_eq!(text, trim_whitespace(&text), "page text is not trimmed");
    let mut after_blank = false;
    for cluster in cell_width::graphemes(&text) {
        let blank = cluster.chars().all(char::is_whitespace);
        assert!(
            !blank || cluster == " " || cluster == "\n",
            "page text keeps whitespace {cluster:?}: {text:?}"
        );
        assert!(
            !(blank && after_blank),
            "page text keeps a whitespace run: {text:?}"
        );
        after_blank = blank;
    }

    let title = html::title(source);
    if let Some(title) = &title {
        assert!(
            !title.is_empty() && title == trim_whitespace(title),
            "page title is blank or untrimmed: {title:?}"
        );
    }

    let base_url = base.and_then(|base| Url::parse(base).ok());
    let links = html::links(source, base);
    assert_unique(&links, "links");
    for link in &links {
        assert!(!link.is_empty(), "empty link");
        if base_url.is_some() {
            assert!(
                Url::parse(link).is_ok(),
                "resolved link is not absolute: {link:?}"
            );
        }
    }

    let markdown = html::to_markdown(source, base);
    assert_eq!(
        markdown.title, title,
        "Markdown title differs from page title"
    );
    assert_eq!(
        markdown.content,
        trim_whitespace(&markdown.content),
        "Markdown content is not trimmed"
    );
    let mut blank_run = 0;
    for line in markdown.content.lines() {
        blank_run = if line.trim().is_empty() {
            blank_run + 1
        } else {
            0
        };
        assert!(
            blank_run <= 2,
            "Markdown content keeps {blank_run} blank lines: {:?}",
            markdown.content
        );
    }
    assert!(markdown.links.len() <= 50, "more than 50 outbound links");
    assert!(
        base_url.is_some() || markdown.links.is_empty(),
        "outbound links without a base URL"
    );
    assert_unique(&markdown.links, "outbound links");
    for link in &markdown.links {
        let url = Url::parse(link)
            .unwrap_or_else(|e| panic!("outbound link {link:?} is not absolute: {e}"));
        assert!(
            url.fragment().is_none(),
            "outbound link keeps a fragment: {link:?}"
        );
        assert!(
            !matches!(url.scheme(), "javascript" | "mailto" | "tel"),
            "outbound link to a non-page target: {link:?}"
        );
    }

    let results = html::parse_ddg_results(source);
    assert!(results.len() <= 20, "more than 20 search results");
    for result in &results {
        assert!(
            !result.title.is_empty() && result.title == trim_whitespace(&result.title),
            "search result title is blank or untrimmed: {:?}",
            result.title
        );
        assert_eq!(
            result.description,
            trim_whitespace(&result.description),
            "search result description is not trimmed"
        );
        let url = Url::parse(&result.link).unwrap_or_else(|e| {
            panic!("search result link {:?} is not absolute: {e}", result.link)
        });
        assert!(
            matches!(url.scheme(), "http" | "https"),
            "search result link is not http(s): {:?}",
            result.link
        );
        assert!(
            !result.link.starts_with("https://duckduckgo.com/y.js"),
            "search result is an ad: {:?}",
            result.link
        );
    }
}

fn assert_unique(items: &[String], what: &str) {
    let mut seen = HashSet::new();
    for item in items {
        assert!(seen.insert(item), "{what} repeat {item:?}");
    }
}
