//! Arena document tree and a tolerant tree builder. The builder follows the
//! HTML tree construction rules where they shape real pages (implied
//! `html`/`head`/`body`, auto-closed paragraphs, list items, table cells
//! and options, misnested inline tags, stray content in tables, SVG and
//! MathML islands) and skips the rest. Nesting is capped at `MAX_DEPTH`,
//! which keeps every stack walk bounded and recursive consumers safe.

use super::tokenizer::{is_space, RawText, Tag, Token, Tokenizer};

const MAX_DEPTH: usize = 256;

/// Inline elements reopened after a misnested end tag closes them.
const MAX_REOPENED: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct NodeId(usize);

pub(super) enum NodeData {
    Document,
    Element(Element),
    Text(String),
}

pub(super) struct Element {
    name: String,
    attrs: Vec<(String, String)>,
    /// Inside `svg` or `math`, where self-closing tags are honored.
    foreign: bool,
}

impl Element {
    pub(super) fn name(&self) -> &str {
        &self.name
    }

    pub(super) fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    pub(super) fn has_class(&self, class: &str) -> bool {
        self.attr("class").is_some_and(|classes| {
            classes
                .split(|c: char| c.is_ascii() && is_space(c as u8))
                .any(|c| c == class)
        })
    }
}

struct Node {
    parent: Option<NodeId>,
    prev_sibling: Option<NodeId>,
    next_sibling: Option<NodeId>,
    first_child: Option<NodeId>,
    last_child: Option<NodeId>,
    data: NodeData,
}

pub(super) struct Document {
    nodes: Vec<Node>,
    body: NodeId,
}

impl Document {
    pub(super) fn parse(html: &str) -> Self {
        let normalized;
        let src = if html.contains('\r') {
            normalized = html.replace("\r\n", "\n").replace('\r', "\n");
            &normalized
        } else {
            html
        };
        let mut builder = Builder::new();
        let mut tokenizer = Tokenizer::new(src);
        while let Some(token) = tokenizer.next() {
            builder.process(token);
            if let Some((tag, kind)) = builder.raw_text.take() {
                tokenizer.enter_raw_text(&tag, kind);
            }
        }
        builder.finish()
    }

    pub(super) fn root(&self) -> NodeId {
        NodeId(0)
    }

    /// The `body` element. Every parsed document has one.
    pub(super) fn body(&self) -> NodeId {
        self.body
    }

    pub(super) fn data(&self, id: NodeId) -> &NodeData {
        &self.node(id).data
    }

    pub(super) fn element(&self, id: NodeId) -> Option<&Element> {
        match self.data(id) {
            NodeData::Element(el) => Some(el),
            NodeData::Document | NodeData::Text(_) => None,
        }
    }

    pub(super) fn children(&self, id: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        std::iter::successors(self.node(id).first_child, |c| self.node(*c).next_sibling)
    }

    /// Nodes under `id` in document order, excluding `id` itself.
    pub(super) fn descendants(&self, id: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        std::iter::successors(self.node(id).first_child, move |current| {
            self.node(*current)
                .first_child
                .or_else(|| self.following(*current, id))
        })
    }

    /// Elements under `id` in document order.
    pub(super) fn elements(&self, id: NodeId) -> impl Iterator<Item = (NodeId, &Element)> + '_ {
        self.descendants(id)
            .filter_map(|n| self.element(n).map(|el| (n, el)))
    }

    /// Concatenated text under `id`.
    pub(super) fn text_content(&self, id: NodeId) -> String {
        let mut out = String::new();
        for n in self.descendants(id) {
            if let NodeData::Text(t) = self.data(n) {
                out.push_str(t);
            }
        }
        out
    }

    /// Next node after `id`'s subtree, staying inside `root`.
    fn following(&self, id: NodeId, root: NodeId) -> Option<NodeId> {
        let mut n = id;
        while n != root {
            let node = self.node(n);
            if node.next_sibling.is_some() {
                return node.next_sibling;
            }
            n = node.parent?;
        }
        None
    }

    fn node(&self, id: NodeId) -> &Node {
        &self.nodes[id.0]
    }

    fn node_mut(&mut self, id: NodeId) -> &mut Node {
        &mut self.nodes[id.0]
    }

    fn create(&mut self, data: NodeData) -> NodeId {
        self.nodes.push(Node {
            parent: None,
            prev_sibling: None,
            next_sibling: None,
            first_child: None,
            last_child: None,
            data,
        });
        NodeId(self.nodes.len() - 1)
    }

    fn append(&mut self, parent: NodeId, child: NodeId) {
        let last = self.node(parent).last_child;
        let node = self.node_mut(child);
        node.parent = Some(parent);
        node.prev_sibling = last;
        match last {
            Some(last) => self.node_mut(last).next_sibling = Some(child),
            None => self.node_mut(parent).first_child = Some(child),
        }
        self.node_mut(parent).last_child = Some(child);
    }

    fn insert_before(&mut self, sibling: NodeId, child: NodeId) {
        let Some(parent) = self.node(sibling).parent else {
            return;
        };
        let prev = self.node(sibling).prev_sibling;
        let node = self.node_mut(child);
        node.parent = Some(parent);
        node.prev_sibling = prev;
        node.next_sibling = Some(sibling);
        self.node_mut(sibling).prev_sibling = Some(child);
        match prev {
            Some(prev) => self.node_mut(prev).next_sibling = Some(child),
            None => self.node_mut(parent).first_child = Some(child),
        }
    }

    fn place(&mut self, child: NodeId, at: Point) {
        match at {
            Point::Append(parent) => self.append(parent, child),
            Point::Before(sibling) => self.insert_before(sibling, child),
        }
    }

    /// Append text at `at`, merging with an adjacent text node.
    fn insert_text(&mut self, at: Point, text: &str) {
        let neighbor = match at {
            Point::Append(parent) => self.node(parent).last_child,
            Point::Before(sibling) => self.node(sibling).prev_sibling,
        };
        if let Some(neighbor) = neighbor {
            if let NodeData::Text(existing) = &mut self.node_mut(neighbor).data {
                existing.push_str(text);
                return;
            }
        }
        let id = self.create(NodeData::Text(text.to_owned()));
        self.place(id, at);
    }
}

#[derive(Clone, Copy)]
enum Point {
    Append(NodeId),
    Before(NodeId),
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    BeforeHtml,
    BeforeHead,
    InHead,
    AfterHead,
    InBody,
}

#[derive(Clone, Copy)]
enum Scope {
    Default,
    ListItem,
    Button,
    Table,
}

/// Nearest table structure on the stack.
#[derive(Clone, Copy)]
enum TableContext {
    None,
    /// Inside `table`, a row group or a row, but not in a cell.
    Table,
    /// Inside a `td`, `th` or `caption` at this stack index.
    Cell(usize),
}

struct Builder {
    doc: Document,
    stack: Vec<NodeId>,
    mode: Mode,
    html: Option<NodeId>,
    head: Option<NodeId>,
    body: Option<NodeId>,
    /// Drop one newline right after `pre`, `listing` and `textarea`.
    skip_newline: bool,
    /// Raw text element just opened, for the tokenizer.
    raw_text: Option<(String, RawText)>,
}

impl Builder {
    fn new() -> Self {
        let mut doc = Document {
            nodes: Vec::new(),
            body: NodeId(0),
        };
        doc.create(NodeData::Document);
        Self {
            doc,
            stack: Vec::new(),
            mode: Mode::BeforeHtml,
            html: None,
            head: None,
            body: None,
            skip_newline: false,
            raw_text: None,
        }
    }

    fn finish(mut self) -> Document {
        let html = self.ensure_html();
        if self.head.is_none() {
            let head = self.new_element(Tag::new("head"), false);
            self.doc.append(html, head);
        }
        self.doc.body = match self.body {
            Some(body) => body,
            None => {
                let body = self.new_element(Tag::new("body"), false);
                self.doc.append(html, body);
                body
            }
        };
        self.doc
    }

    fn process(&mut self, token: Token) {
        match self.mode {
            Mode::BeforeHtml => self.before_html(token),
            Mode::BeforeHead => self.before_head(token),
            Mode::InHead => self.in_head(token),
            Mode::AfterHead => self.after_head(token),
            Mode::InBody => self.in_body(token),
        }
    }

    // ── Insertion modes ─────────────────────────────────────────────

    fn before_html(&mut self, token: Token) {
        match token {
            Token::Text(text) => {
                let rest = trim_leading_space(&text);
                if !rest.is_empty() {
                    self.ensure_html();
                    self.mode = Mode::BeforeHead;
                    self.process(Token::Text(rest.to_owned()));
                }
            }
            Token::StartTag(tag) if tag.name == "html" => {
                self.ensure_html();
                self.mode = Mode::BeforeHead;
            }
            Token::EndTag(_) | Token::Cdata(_) => {}
            token => {
                self.ensure_html();
                self.mode = Mode::BeforeHead;
                self.process(token);
            }
        }
    }

    fn before_head(&mut self, token: Token) {
        match token {
            Token::Text(text) => {
                let rest = trim_leading_space(&text);
                if !rest.is_empty() {
                    self.open_head();
                    self.process(Token::Text(rest.to_owned()));
                }
            }
            Token::StartTag(tag) if tag.name == "html" => {}
            Token::StartTag(tag) if tag.name == "head" => self.open_head(),
            Token::EndTag(_) | Token::Cdata(_) => {}
            token => {
                self.open_head();
                self.process(token);
            }
        }
    }

    fn in_head(&mut self, token: Token) {
        match token {
            Token::Text(text) if self.in_raw_text() => self.insert_text(&text),
            Token::Text(text) => {
                let rest = trim_leading_space(&text);
                let leading = text.len() - rest.len();
                self.insert_text(text.get(..leading).unwrap_or_default());
                if !rest.is_empty() {
                    self.close_head();
                    self.process(Token::Text(rest.to_owned()));
                }
            }
            Token::StartTag(tag) if matches!(tag.name.as_str(), "html" | "head") => {}
            Token::StartTag(tag) if is_head_content(&tag.name) => {
                self.insert_html(tag);
            }
            Token::EndTag(name) if name == "head" => self.close_head(),
            Token::EndTag(name) => self.close_current_named(&name),
            Token::Cdata(_) => {}
            token => {
                self.close_head();
                self.process(token);
            }
        }
    }

    fn after_head(&mut self, token: Token) {
        match token {
            Token::Text(text) if self.in_raw_text() => self.insert_text(&text),
            Token::Text(text) => {
                let rest = trim_leading_space(&text);
                let leading = text.len() - rest.len();
                self.insert_text(text.get(..leading).unwrap_or_default());
                if !rest.is_empty() {
                    self.open_body(Tag::new("body"));
                    self.process(Token::Text(rest.to_owned()));
                }
            }
            Token::StartTag(tag) if tag.name == "body" => self.open_body(tag),
            Token::StartTag(tag) if matches!(tag.name.as_str(), "html" | "head") => {}
            Token::StartTag(tag) if is_head_content(&tag.name) => {
                // Late head content still belongs in `head`.
                let parent = self.head.or(self.html).unwrap_or(self.doc.root());
                self.insert_element_at(tag, false, Point::Append(parent));
            }
            Token::EndTag(name) => self.close_current_named(&name),
            Token::Cdata(_) => {}
            token => {
                self.open_body(Tag::new("body"));
                self.process(token);
            }
        }
    }

    fn in_body(&mut self, token: Token) {
        let skip_newline = std::mem::take(&mut self.skip_newline);
        match token {
            Token::Text(text) => {
                let text = if skip_newline {
                    text.strip_prefix('\n').unwrap_or(&text)
                } else {
                    &text
                };
                if text.is_empty() {
                    return;
                }
                if self.fostering() && !trim_leading_space(text).is_empty() {
                    let at = self.foster_point();
                    self.doc.insert_text(at, text);
                } else {
                    self.insert_text(text);
                }
            }
            Token::Cdata(text) => {
                if self.in_foreign_content() {
                    self.insert_text(&text);
                }
            }
            Token::StartTag(tag) => {
                if !self.in_foreign_content() {
                    self.start_tag(tag);
                } else if breaks_out_of_foreign_content(&tag) {
                    while self.in_foreign_content() && self.stack.len() > 1 {
                        self.stack.pop();
                    }
                    self.start_tag(tag);
                } else {
                    self.insert_element(tag, true);
                }
            }
            Token::EndTag(name) => {
                if self.current_element().is_some_and(|el| el.foreign) {
                    self.foreign_end_tag(&name);
                } else {
                    self.end_tag(&name);
                }
            }
        }
    }

    // ── Body rules ──────────────────────────────────────────────────

    fn start_tag(&mut self, mut tag: Tag) {
        let name = tag.name.as_str();
        if is_table_structure(name) || name == "table" {
            self.table_start_tag(tag);
            return;
        }
        match name {
            "html" | "body" | "head" => {}
            "address" | "article" | "aside" | "blockquote" | "center" | "details" | "dialog"
            | "dir" | "div" | "dl" | "fieldset" | "figcaption" | "figure" | "footer" | "header"
            | "hgroup" | "main" | "menu" | "nav" | "ol" | "p" | "search" | "section"
            | "summary" | "ul" | "form" | "plaintext" | "xmp" => {
                self.close_p();
                self.insert_html(tag);
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                self.close_p();
                if self.current_name().is_some_and(is_heading) {
                    self.stack.pop();
                }
                self.insert_html(tag);
            }
            "pre" | "listing" => {
                self.close_p();
                self.insert_html(tag);
                self.skip_newline = true;
            }
            "textarea" => {
                self.insert_html(tag);
                self.skip_newline = true;
            }
            "li" => {
                self.close_list_item(&["li"]);
                self.close_p();
                self.insert_html(tag);
            }
            "dd" | "dt" => {
                self.close_list_item(&["dd", "dt"]);
                self.close_p();
                self.insert_html(tag);
            }
            "hr" => {
                self.close_p();
                self.insert_html(tag);
            }
            "button" => {
                if let Some(i) = self.find_in_scope(|n| n == "button", Scope::Default) {
                    self.stack.truncate(i);
                }
                self.insert_html(tag);
            }
            "a" => {
                if let Some(i) = self.open_anchor() {
                    self.stack.truncate(i);
                }
                self.insert_html(tag);
            }
            "option" => {
                self.pop_current_if(&["option"]);
                self.insert_html(tag);
            }
            "optgroup" => {
                self.pop_current_if(&["option"]);
                self.pop_current_if(&["optgroup"]);
                self.insert_html(tag);
            }
            "rp" | "rt" => {
                self.pop_current_if(&["rb", "rp", "rt"]);
                self.insert_html(tag);
            }
            "rb" | "rtc" => {
                self.pop_current_if(&["rb", "rp", "rt", "rtc"]);
                self.insert_html(tag);
            }
            "image" => {
                tag.name = "img".to_owned();
                self.insert_html(tag);
            }
            _ => {
                self.insert_html(tag);
            }
        }
    }

    fn table_start_tag(&mut self, tag: Tag) {
        let name = tag.name.as_str();
        let mut context = self.table_context();
        if let TableContext::Cell(i) = context {
            if name == "table" {
                self.close_p();
                self.insert_html(tag);
                return;
            }
            self.stack.truncate(i);
            context = self.table_context();
        }
        match context {
            TableContext::None => {
                // Table parts outside a table are dropped; their content stays.
                if name == "table" {
                    self.close_p();
                    self.insert_html(tag);
                }
            }
            TableContext::Cell(_) => {
                self.insert_html(tag);
            }
            TableContext::Table => match name {
                "table" => {
                    if let Some(i) = self.last_open("table") {
                        self.stack.truncate(i);
                    }
                    self.insert_html(tag);
                }
                "tr" => {
                    self.pop_until_current(&["tbody", "thead", "tfoot", "table"]);
                    self.insert_html(tag);
                }
                "td" | "th" => {
                    self.pop_until_current(&["tr", "tbody", "thead", "tfoot", "table"]);
                    if self.current_name() != Some("tr") {
                        self.insert_html(Tag::new("tr"));
                    }
                    self.insert_html(tag);
                }
                _ => {
                    if let Some(i) = self.last_open("table") {
                        self.stack.truncate(i + 1);
                    }
                    self.insert_html(tag);
                }
            },
        }
    }

    fn end_tag(&mut self, name: &str) {
        match name {
            "html" | "body" => {}
            "p" => self.close_p(),
            "li" => self.close_in_scope(name, Scope::ListItem),
            "br" => {
                self.insert_html(Tag::new("br"));
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                if let Some(i) = self.find_in_scope(is_heading, Scope::Default) {
                    self.stack.truncate(i);
                }
            }
            "table" | "caption" | "colgroup" | "tbody" | "tfoot" | "thead" | "tr" | "td" | "th" => {
                self.close_in_scope(name, Scope::Table)
            }
            "a" | "b" | "big" | "code" | "em" | "font" | "i" | "nobr" | "s" | "small"
            | "strike" | "strong" | "tt" | "u" => self.close_formatting(name),
            _ if is_special(name) => self.close_in_scope(name, Scope::Default),
            _ => self.close_inline(name),
        }
    }

    /// End tag inside SVG or MathML: close the matching foreign element, or
    /// hand the tag to the HTML rules once an HTML element is reached.
    fn foreign_end_tag(&mut self, name: &str) {
        for i in (1..self.stack.len()).rev() {
            let Some(el) = self.stack_element(i) else {
                continue;
            };
            if el.name == name {
                self.stack.truncate(i);
                return;
            }
            if !el.foreign {
                break;
            }
        }
        self.end_tag(name);
    }

    /// Close formatting element `name` and reopen the inline elements it
    /// cut through, so `<b><i>x</b>y</i>` keeps `y` italic.
    fn close_formatting(&mut self, name: &str) {
        let Some(i) = self.find_inline(name) else {
            return;
        };
        let reopen: Vec<Tag> = self.stack[i + 1..]
            .iter()
            .filter_map(|id| self.doc.element(*id))
            .filter(|el| is_formatting(&el.name))
            .take(MAX_REOPENED)
            .map(|el| Tag {
                name: el.name.clone(),
                attrs: el.attrs.clone(),
                self_closing: false,
            })
            .collect();
        self.stack.truncate(i);
        for tag in reopen {
            self.insert_html(tag);
        }
    }

    fn close_inline(&mut self, name: &str) {
        if let Some(i) = self.find_inline(name) {
            self.stack.truncate(i);
        }
    }

    /// Stack index of an open `name` that an end tag may close: inline end
    /// tags never close through a block.
    fn find_inline(&self, name: &str) -> Option<usize> {
        for i in (1..self.stack.len()).rev() {
            let el = self.stack_element(i)?;
            if el.name == name {
                return Some(i);
            }
            if is_special(&el.name) {
                return None;
            }
        }
        None
    }

    // ── Stack helpers ───────────────────────────────────────────────

    fn current(&self) -> NodeId {
        self.stack.last().copied().unwrap_or(self.doc.root())
    }

    fn current_element(&self) -> Option<&Element> {
        self.doc.element(self.current())
    }

    fn current_name(&self) -> Option<&str> {
        self.current_element().map(Element::name)
    }

    fn stack_element(&self, i: usize) -> Option<&Element> {
        self.stack.get(i).and_then(|id| self.doc.element(*id))
    }

    /// Inside a head element whose content the tokenizer reads as text.
    fn in_raw_text(&self) -> bool {
        self.current_element()
            .is_some_and(|el| !el.foreign && raw_text_kind(&el.name).is_some())
    }

    fn in_foreign_content(&self) -> bool {
        self.current_element()
            .is_some_and(|el| el.foreign && !is_integration_point(&el.name))
    }

    fn pop_current_if(&mut self, names: &[&str]) {
        if self.current_name().is_some_and(|n| names.contains(&n)) {
            self.stack.pop();
        }
    }

    fn pop_until_current(&mut self, names: &[&str]) {
        while self.stack.len() > 1 && !self.current_name().is_some_and(|n| names.contains(&n)) {
            self.stack.pop();
        }
    }

    /// Pop the current element if it is `name` (head content end tags).
    fn close_current_named(&mut self, name: &str) {
        if self.stack.len() > 1 && self.current_name() == Some(name) {
            self.stack.pop();
        }
    }

    fn last_open(&self, name: &str) -> Option<usize> {
        (0..self.stack.len())
            .rev()
            .find(|i| self.stack_element(*i).is_some_and(|el| el.name == name))
    }

    fn find_in_scope(&self, matches: impl Fn(&str) -> bool, scope: Scope) -> Option<usize> {
        for i in (0..self.stack.len()).rev() {
            let el = self.stack_element(i)?;
            if !el.foreign && matches(&el.name) {
                return Some(i);
            }
            if is_scope_boundary(el, scope) {
                return None;
            }
        }
        None
    }

    fn close_in_scope(&mut self, name: &str, scope: Scope) {
        if let Some(i) = self.find_in_scope(|n| n == name, scope) {
            self.stack.truncate(i);
        }
    }

    fn close_p(&mut self) {
        self.close_in_scope("p", Scope::Button);
    }

    /// Close an open `li` (or `dd`/`dt`) before a new one starts, without
    /// reaching past a nested list or other block.
    fn close_list_item(&mut self, names: &[&str]) {
        for i in (1..self.stack.len()).rev() {
            let Some(el) = self.stack_element(i) else {
                return;
            };
            if names.contains(&el.name.as_str()) {
                self.stack.truncate(i);
                return;
            }
            if is_special(&el.name) && !matches!(el.name.as_str(), "address" | "div" | "p") {
                return;
            }
        }
    }

    fn open_anchor(&self) -> Option<usize> {
        for i in (1..self.stack.len()).rev() {
            let el = self.stack_element(i)?;
            match el.name.as_str() {
                "a" => return Some(i),
                "td" | "th" | "caption" | "table" | "template" | "object" | "marquee"
                | "applet" => return None,
                _ => {}
            }
        }
        None
    }

    fn table_context(&self) -> TableContext {
        for i in (0..self.stack.len()).rev() {
            let Some(el) = self.stack_element(i) else {
                break;
            };
            match el.name.as_str() {
                "td" | "th" | "caption" => return TableContext::Cell(i),
                "table" | "tbody" | "thead" | "tfoot" | "tr" | "colgroup" => {
                    return TableContext::Table
                }
                "html" => break,
                _ => {}
            }
        }
        TableContext::None
    }

    /// Content may not sit directly in table structure; browsers move it
    /// in front of the table.
    fn fostering(&self) -> bool {
        self.current_element().is_some_and(|el| {
            !el.foreign
                && matches!(
                    el.name.as_str(),
                    "table" | "tbody" | "thead" | "tfoot" | "tr"
                )
        })
    }

    fn foster_point(&self) -> Point {
        match self.last_open("table") {
            Some(i) => Point::Before(self.stack[i]),
            None => Point::Append(self.current()),
        }
    }

    // ── Insertion ───────────────────────────────────────────────────

    fn ensure_html(&mut self) -> NodeId {
        if let Some(html) = self.html {
            return html;
        }
        let html = self.new_element(Tag::new("html"), false);
        self.doc.append(self.doc.root(), html);
        self.stack.push(html);
        self.html = Some(html);
        html
    }

    fn open_head(&mut self) {
        let head = self.insert_html(Tag::new("head"));
        self.head = Some(head);
        self.mode = Mode::InHead;
    }

    fn close_head(&mut self) {
        if let Some(i) = self
            .head
            .and_then(|head| self.stack.iter().position(|id| *id == head))
        {
            self.stack.truncate(i);
        }
        self.mode = Mode::AfterHead;
    }

    fn open_body(&mut self, tag: Tag) {
        self.stack.truncate(1);
        let body = self.insert_html(tag);
        self.body = Some(body);
        self.mode = Mode::InBody;
    }

    fn insert_text(&mut self, text: &str) {
        if !text.is_empty() {
            self.doc.insert_text(Point::Append(self.current()), text);
        }
    }

    fn insert_html(&mut self, tag: Tag) -> NodeId {
        let foreign = matches!(tag.name.as_str(), "svg" | "math");
        self.insert_element(tag, foreign)
    }

    fn insert_element(&mut self, tag: Tag, foreign: bool) -> NodeId {
        let in_place = is_table_structure(&tag.name)
            || matches!(tag.name.as_str(), "script" | "style" | "template" | "form");
        let at = if self.fostering() && !in_place {
            self.foster_point()
        } else {
            Point::Append(self.current())
        };
        self.insert_element_at(tag, foreign, at)
    }

    fn insert_element_at(&mut self, tag: Tag, foreign: bool, at: Point) -> NodeId {
        let void = if foreign {
            tag.self_closing
        } else {
            is_void(&tag.name) || (tag.name == "form" && self.fostering())
        };
        let raw = if foreign {
            None
        } else {
            raw_text_kind(&tag.name).map(|kind| (tag.name.clone(), kind))
        };
        let id = self.new_element(tag, foreign);
        self.doc.place(id, at);
        if !void && (self.stack.len() < MAX_DEPTH || raw.is_some()) {
            self.stack.push(id);
            self.raw_text = raw;
        }
        id
    }

    fn new_element(&mut self, tag: Tag, foreign: bool) -> NodeId {
        self.doc.create(NodeData::Element(Element {
            name: tag.name,
            attrs: tag.attrs,
            foreign,
        }))
    }
}

fn trim_leading_space(text: &str) -> &str {
    text.trim_start_matches(|c: char| c.is_ascii() && is_space(c as u8))
}

fn is_head_content(name: &str) -> bool {
    matches!(
        name,
        "base"
            | "basefont"
            | "bgsound"
            | "link"
            | "meta"
            | "noframes"
            | "noscript"
            | "script"
            | "style"
            | "template"
            | "title"
    )
}

fn raw_text_kind(name: &str) -> Option<RawText> {
    match name {
        "script" | "style" | "xmp" | "iframe" | "noembed" | "noframes" | "noscript" => {
            Some(RawText::Raw)
        }
        "title" | "textarea" => Some(RawText::Escapable),
        "plaintext" => Some(RawText::Plaintext),
        _ => None,
    }
}

fn is_void(name: &str) -> bool {
    matches!(
        name,
        "area"
            | "base"
            | "basefont"
            | "bgsound"
            | "br"
            | "col"
            | "embed"
            | "frame"
            | "hr"
            | "img"
            | "input"
            | "keygen"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

fn is_heading(name: &str) -> bool {
    matches!(name, "h1" | "h2" | "h3" | "h4" | "h5" | "h6")
}

fn is_table_structure(name: &str) -> bool {
    matches!(
        name,
        "caption" | "colgroup" | "col" | "tbody" | "thead" | "tfoot" | "tr" | "td" | "th"
    )
}

fn is_formatting(name: &str) -> bool {
    matches!(
        name,
        "a" | "b"
            | "big"
            | "code"
            | "em"
            | "font"
            | "i"
            | "nobr"
            | "s"
            | "small"
            | "strike"
            | "strong"
            | "tt"
            | "u"
    )
}

/// Elements that inline end tags cannot close through.
fn is_special(name: &str) -> bool {
    matches!(
        name,
        "address"
            | "applet"
            | "area"
            | "article"
            | "aside"
            | "base"
            | "basefont"
            | "bgsound"
            | "blockquote"
            | "body"
            | "br"
            | "button"
            | "caption"
            | "center"
            | "col"
            | "colgroup"
            | "dd"
            | "details"
            | "dir"
            | "div"
            | "dl"
            | "dt"
            | "embed"
            | "fieldset"
            | "figcaption"
            | "figure"
            | "footer"
            | "form"
            | "frame"
            | "frameset"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "head"
            | "header"
            | "hgroup"
            | "hr"
            | "html"
            | "iframe"
            | "img"
            | "input"
            | "keygen"
            | "li"
            | "link"
            | "listing"
            | "main"
            | "marquee"
            | "menu"
            | "meta"
            | "nav"
            | "noembed"
            | "noframes"
            | "noscript"
            | "object"
            | "ol"
            | "p"
            | "param"
            | "plaintext"
            | "pre"
            | "script"
            | "search"
            | "section"
            | "select"
            | "source"
            | "style"
            | "summary"
            | "table"
            | "tbody"
            | "td"
            | "template"
            | "textarea"
            | "tfoot"
            | "th"
            | "thead"
            | "title"
            | "tr"
            | "track"
            | "ul"
            | "wbr"
            | "xmp"
    )
}

/// Foreign elements whose content is parsed as HTML again.
fn is_integration_point(name: &str) -> bool {
    matches!(
        name,
        "foreignobject" | "desc" | "title" | "mi" | "mo" | "mn" | "ms" | "mtext" | "annotation-xml"
    )
}

fn is_scope_boundary(el: &Element, scope: Scope) -> bool {
    let name = el.name.as_str();
    if el.foreign {
        return !matches!(scope, Scope::Table) && is_integration_point(name);
    }
    match scope {
        Scope::Table => matches!(name, "html" | "table" | "template"),
        Scope::Default | Scope::ListItem | Scope::Button => {
            matches!(
                name,
                "applet"
                    | "caption"
                    | "html"
                    | "table"
                    | "td"
                    | "th"
                    | "marquee"
                    | "object"
                    | "template"
            ) || matches!(scope, Scope::ListItem if matches!(name, "ol" | "ul"))
                || matches!(scope, Scope::Button if name == "button")
        }
    }
}

/// HTML tags that end an unclosed SVG or MathML island.
fn breaks_out_of_foreign_content(tag: &Tag) -> bool {
    match tag.name.as_str() {
        "b" | "big" | "blockquote" | "body" | "br" | "center" | "code" | "dd" | "div" | "dl"
        | "dt" | "em" | "embed" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "head" | "hr" | "i"
        | "img" | "li" | "listing" | "menu" | "meta" | "nobr" | "ol" | "p" | "pre" | "ruby"
        | "s" | "small" | "span" | "strong" | "strike" | "sub" | "sup" | "table" | "tt" | "u"
        | "ul" | "var" => true,
        "font" => tag
            .attrs
            .iter()
            .any(|(n, _)| matches!(n.as_str(), "color" | "face" | "size")),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Compact markup for the tree under `body` (or the whole document).
    fn outline(doc: &Document, id: NodeId) -> String {
        let mut out = String::new();
        for child in doc.children(id) {
            match doc.data(child) {
                NodeData::Text(t) => out.push_str(t),
                NodeData::Element(el) => {
                    out.push('<');
                    out.push_str(el.name());
                    out.push('>');
                    out.push_str(&outline(doc, child));
                    if !is_void(el.name()) {
                        out.push_str("</");
                        out.push_str(el.name());
                        out.push('>');
                    }
                }
                NodeData::Document => {}
            }
        }
        out
    }

    fn body(html: &str) -> String {
        let doc = Document::parse(html);
        outline(&doc, doc.body())
    }

    fn document(html: &str) -> String {
        let doc = Document::parse(html);
        outline(&doc, doc.root())
    }

    #[test]
    fn implies_html_head_and_body() {
        assert_eq!(document(""), "<html><head></head><body></body></html>");
        assert_eq!(
            document("<!doctype html><title>t</title><p>x"),
            "<html><head><title>t</title></head><body><p>x</p></body></html>"
        );
        assert_eq!(
            document("<html><head><meta charset=utf-8></head>\n<body>a</body></html>\nb"),
            "<html><head><meta></head>\n<body>a\nb</body></html>"
        );
    }

    #[test]
    fn late_head_content_goes_to_head() {
        assert_eq!(
            document("<head></head><title>t</title><p>x"),
            "<html><head><title>t</title></head><body><p>x</p></body></html>"
        );
    }

    #[test]
    fn closes_unclosed_paragraphs_and_list_items() {
        assert_eq!(body("<p>a<p>b<div>c</div>"), "<p>a</p><p>b</p><div>c</div>");
        assert_eq!(
            body("<ul><li>a<li>b<ul><li>c<li>d</ul><li>e</ul>"),
            "<ul><li>a</li><li>b<ul><li>c</li><li>d</li></ul></li><li>e</li></ul>"
        );
        assert_eq!(
            body("<dl><dt>t<dd>d<dt>u</dl>"),
            "<dl><dt>t</dt><dd>d</dd><dt>u</dt></dl>"
        );
        assert_eq!(body("<li><p>a<li>b"), "<li><p>a</p></li><li>b</li>");
    }

    #[test]
    fn closes_options_and_headings() {
        assert_eq!(
            body("<select><option>a<option>b</select>"),
            "<select><option>a</option><option>b</option></select>"
        );
        assert_eq!(body("<h1>a<h2>b"), "<h1>a</h1><h2>b</h2>");
        assert_eq!(body("<h1>a</h2>b"), "<h1>a</h1>b");
    }

    #[test]
    fn reopens_misnested_inline_elements() {
        assert_eq!(body("<b><i>x</b>y</i>z"), "<b><i>x</i></b><i>y</i>z");
        assert_eq!(body("<p><b>x</p>y"), "<p><b>x</b></p>y");
        assert_eq!(
            body("<div><span>x</div>y</span>"),
            "<div><span>x</span></div>y"
        );
        assert_eq!(body("<a>1<a>2"), "<a>1</a><a>2</a>");
    }

    #[test]
    fn inline_end_tags_do_not_close_blocks() {
        assert_eq!(
            body("<span><div>x</span>y</div>"),
            "<span><div>xy</div></span>"
        );
        assert_eq!(body("</div></span>x</p>"), "x");
    }

    #[test]
    fn builds_tables_with_implied_rows_and_cells() {
        assert_eq!(
            body("<table><tr><th>a<th>b<tr><td>1<td>2</table>"),
            "<table><tr><th>a</th><th>b</th></tr><tr><td>1</td><td>2</td></tr></table>"
        );
        assert_eq!(
            body("<table><td>x</td></table>"),
            "<table><tr><td>x</td></tr></table>"
        );
        assert_eq!(
            body("<table><thead><tr><th>h<tbody><tr><td>v</table>"),
            "<table><thead><tr><th>h</th></tr></thead><tbody><tr><td>v</td></tr></tbody></table>"
        );
        assert_eq!(
            body("<table><tr><td><table><tr><td>in</table>out</table>"),
            "<table><tr><td><table><tr><td>in</td></tr></table>out</td></tr></table>"
        );
    }

    #[test]
    fn moves_stray_table_content_before_the_table() {
        assert_eq!(
            body("<table>lost<tr><td>x</td></tr><div>y</div></table>"),
            "lost<div>y</div><table><tr><td>x</td></tr></table>"
        );
        assert_eq!(
            body("<table>\n<tr>\n<td>x</td>\n</tr>\n</table>"),
            "<table>\n<tr>\n<td>x</td>\n</tr>\n</table>"
        );
    }

    #[test]
    fn drops_table_parts_outside_tables() {
        assert_eq!(body("<tr><td>x</td></tr>"), "x");
    }

    #[test]
    fn keeps_raw_text_verbatim() {
        assert_eq!(
            body("<p>a<script>if (a<b) document.write('</div>')</script><p>x"),
            "<p>a<script>if (a<b) document.write('</div>')</script></p><p>x</p>"
        );
        assert_eq!(
            document("<script>a<b</script><style>p{}</style>x"),
            "<html><head><script>a<b</script><style>p{}</style></head><body>x</body></html>"
        );
        assert_eq!(
            body("<textarea>\n<b>&amp;</b></textarea>"),
            "<textarea><b>&</b></textarea>"
        );
    }

    #[test]
    fn drops_the_newline_after_pre() {
        assert_eq!(body("<pre>\n\nx</pre>"), "<pre>\nx</pre>");
        assert_eq!(body("<pre>\r\nx\ry</pre>"), "<pre>x\ny</pre>");
    }

    #[test]
    fn honors_self_closing_tags_only_in_foreign_content() {
        assert_eq!(
            body("<svg><path/><rect/></svg>x"),
            "<svg><path></path><rect></rect></svg>x"
        );
        assert_eq!(body("<div/>x"), "<div>x</div>");
    }

    #[test]
    fn leaves_unclosed_svg_at_html_block_tags() {
        assert_eq!(body("<svg><g><p>x"), "<svg><g></g></svg><p>x</p>");
        assert_eq!(
            body("<svg><foreignObject><div>x</div></foreignObject></svg>"),
            "<svg><foreignobject><div>x</div></foreignobject></svg>"
        );
        assert_eq!(
            body("<svg><![CDATA[a<b]]></svg><![CDATA[c]]>"),
            "<svg>a<b</svg>"
        );
    }

    #[test]
    fn caps_nesting_depth() {
        let depth = MAX_DEPTH * 4;
        let html = "<div>".repeat(depth) + "x" + &"</div>".repeat(depth);
        let doc = Document::parse(&html);
        let mut deepest = 0;
        for id in doc.descendants(doc.root()) {
            let mut levels = 0;
            let mut n = Some(id);
            while let Some(id) = n {
                levels += 1;
                n = doc.node(id).parent;
            }
            deepest = deepest.max(levels);
        }
        assert!(deepest <= MAX_DEPTH + 2, "depth {deepest}");
        assert!(doc.text_content(doc.root()).contains('x'));
    }

    #[test]
    fn matches_classes_by_whole_token() {
        let doc = Document::parse("<div class=\" result\tresult--ad \">x</div>");
        let (_, el) = doc.elements(doc.body()).next().unwrap();
        assert!(el.has_class("result"));
        assert!(el.has_class("result--ad"));
        assert!(!el.has_class("res"));
    }
}
