use crate::arb::compose;
use arbitrary::Unstructured;

const HTML: &[&str] = &[
    "<html>",
    "<head>",
    "<title>$t</title>",
    "<title>",
    "</title>",
    "<body>",
    "</body>",
    "<p>",
    "</p>",
    "<div>",
    "</div>",
    "<br>",
    "<br/>",
    "<hr>",
    "<a href=\"$u\">$t</a>",
    "<a href='$u'>",
    "<a href=$u>",
    "<A HREF=\"$u\">$t</A>",
    "<a>",
    "</a>",
    "<div class=\"result\"><a class=\"result__a\" href=\"$u\">$t</a><a class=\"result__snippet\" href=\"$u\">$t</a></div>",
    "<div class=\"result results_links web-result\"><h2><a rel=\"nofollow\" class=\"result__a\" href=\"$u\">$t</a></h2></div>",
    "<div class=\"result result--ad\"><a class=\"result__a\" href=\"$u\">$t</a></div>",
    "<img src=\"$u\" alt=\"$t\">",
    "<script>",
    "</script>",
    "<style>",
    "</style>",
    "<noscript>",
    "<template>",
    "<svg>",
    "<textarea>",
    "<pre>",
    "</pre>",
    "<code>",
    "</code>",
    "<b>",
    "</b>",
    "<em>",
    "</em>",
    "<ul>",
    "<ol>",
    "<li>",
    "</ul>",
    "<table>",
    "<tr>",
    "<th>",
    "<td>",
    "</table>",
    "<blockquote>",
    "</blockquote>",
    "<h1>",
    "</h1>",
    "<h7>",
    "<!-- ",
    " -->",
    "<!DOCTYPE html>",
    "<![CDATA[",
    "]]>",
    "<",
    "</",
    ">",
    "=",
    "\"",
    "'",
    "$t",
];

/// Pieces of `href` values: absolute, relative and fragment targets, script,
/// mail and phone schemes in any case, and DuckDuckGo redirect parts.
const HTML_URL: &[&str] = &[
    "https://example.com/a",
    "http://a.b",
    "/rel",
    "rel",
    "../up",
    "?q=1&r=2",
    "#frag",
    "#",
    "javascript:alert(1)",
    "JavaScript:void(0)",
    "java\tscript:x",
    " javascript:x",
    "&#106;avascript:x",
    "mailto:a@b.c",
    "MAILTO:x",
    "tel:123",
    "TEL:1",
    "data:text/html,x",
    "//host/p",
    "http://[::1]/",
    "http://ex ample.com",
    "https://",
    "%zz",
    "%E2%9C%93",
    "file:///etc/passwd",
    "//duckduckgo.com/l/?uddg=",
    "https%3A%2F%2Fexample.com%2Fa%3Fb%3D1",
    "javascript%3Aalert(1)",
    "&amp;rut=1",
    "&rut=1",
    "https://duckduckgo.com/y.js?ad=1",
    "uddg=",
    "=",
    "&amp;",
    " ",
    "\n",
    "\t",
    "é",
];

const HTML_TEXT: &[&str] = &[
    "Hello",
    "a  b",
    " ",
    "\n",
    "\r\n",
    "\r",
    "\t",
    "&amp;",
    "&nbsp;",
    "&#0;",
    "&#x110000;",
    "&copy",
    "\u{a0}",
    "\u{c}",
    "e\u{301}",
    " \u{301}",
    "\u{600}",
    "中文",
    "|",
    "**",
    "#",
    "`",
];

const BASE_URLS: &[&str] = &[
    "https://docs.rs/x/y",
    "http://a.b",
    "https://example.com/dir/page.html?x=1#f",
    "not a url",
    "file:///tmp/x",
    "data:text/plain,x",
    "mailto:a@b",
    "javascript:x",
    "http://[::1]:8080/",
];

/// Tags, attributes and text from [`HTML`], with `$u` holes filled with
/// [`HTML_URL`] pieces and `$t` holes with [`HTML_TEXT`] pieces.
pub(super) fn html_source(u: &mut Unstructured<'_>) -> arbitrary::Result<String> {
    let template = compose(u, HTML, 32)?;
    crate::arb::expand_template(&template, |hole, out| {
        match hole {
            'u' => out.push_str(&compose(u, HTML_URL, 3)?),
            't' => out.push_str(&compose(u, HTML_TEXT, 3)?),
            _ => out.extend(['$', hole]),
        }
        Ok(())
    })
}

pub(super) fn base_url(u: &mut Unstructured<'_>) -> arbitrary::Result<Option<String>> {
    Ok(if u.ratio(1, 4)? {
        None
    } else {
        Some(u.choose(BASE_URLS)?.to_string())
    })
}
