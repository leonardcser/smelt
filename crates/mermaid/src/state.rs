//! `stateDiagram` and `stateDiagram-v2`.
//!
//! Composite states become clusters with their own start and end markers.

use crate::graph::{Align, Dir, Edge, Graph, Section, Shape};
use crate::text::label_lines;
use crate::{keyword, syntax, Document, Error};

const IGNORED: &[&str] = &[
    "classDef", "class", "style", "hide", "scale", "accTitle", "accDescr",
];

pub(crate) fn parse(doc: &Document) -> Result<Graph, Error> {
    let mut g = Graph::new(Dir::TD);
    g.title = doc.title.clone();
    // Open composite states: id and cluster.
    let mut scopes: Vec<(String, usize)> = Vec::new();
    let mut in_note = false;
    for line in &doc.lines {
        let line = line.trim_end_matches(';').trim();
        if in_note {
            in_note = line != "end note";
            continue;
        }
        if line.is_empty() || line == "--" {
            continue;
        }
        if let Some(rest) = keyword(line, "note") {
            in_note = !rest.contains(':');
            continue;
        }
        if let Some(d) = keyword(line, "direction") {
            g.dir = Dir::parse(d).ok_or_else(|| syntax(line))?;
            continue;
        }
        if IGNORED.iter().any(|k| keyword(line, k).is_some()) || line.starts_with("accDescr") {
            continue;
        }
        if line == "}" {
            scopes.pop().ok_or_else(|| syntax(line))?;
            continue;
        }
        if let Some(rest) = keyword(line, "state") {
            declare(&mut g, &mut scopes, rest)?;
            continue;
        }
        if let Some((lhs, rhs)) = line.split_once("-->") {
            let (target, label) = match rhs.split_once(':') {
                Some((t, l)) => (t, label_lines(l)),
                None => (rhs, Vec::new()),
            };
            let scope = scopes.last().map(|(id, c)| (id.as_str(), *c));
            let from = endpoint(&mut g, lhs, scope, true)?;
            let to = endpoint(&mut g, target, scope, false)?;
            let mut edge = Edge::new(from, to);
            edge.label = label;
            g.add_edge(edge)?;
            continue;
        }
        let scope = scopes.last().map(|&(_, c)| c);
        if let Some((id, desc)) = line.split_once(':') {
            let i = state(&mut g, id, scope)?;
            describe(&mut g, i, desc);
            continue;
        }
        if valid_id(line) {
            state(&mut g, line, scope)?;
            continue;
        }
        return Err(syntax(line));
    }
    if !scopes.is_empty() {
        return Err(Error::Syntax("unclosed composite state".into()));
    }
    Ok(g)
}

fn valid_id(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '-' || c == '.')
}

fn clean_id(s: &str) -> &str {
    let s = s.trim();
    s.split(":::").next().unwrap_or(s).trim()
}

/// Resolves state `id`, creating it inside `scope` when it is new.
fn state(g: &mut Graph, id: &str, scope: Option<usize>) -> Result<usize, Error> {
    let id = clean_id(id);
    if !valid_id(id) {
        return Err(syntax(id));
    }
    let i = scoped(g, id, scope)?;
    if g.nodes[i].shape == Shape::Rect {
        g.nodes[i].shape = Shape::Round;
    }
    Ok(i)
}

fn describe(g: &mut Graph, i: usize, desc: &str) {
    let lines = label_lines(desc);
    let node = &mut g.nodes[i];
    match node.sections.get_mut(1) {
        Some(section) => section.lines.extend(lines),
        None => node.sections.push(Section {
            lines,
            align: Align::Left,
        }),
    }
}

/// Returns the node with `id`, creating it inside `scope` when it is new.
fn scoped(g: &mut Graph, id: &str, scope: Option<usize>) -> Result<usize, Error> {
    let fresh = g.find(id).is_none();
    let i = g.node(id)?;
    if fresh {
        g.nodes[i].cluster = scope;
    }
    Ok(i)
}

/// Resolves a transition endpoint. `[*]` is the scope's start when it is
/// the source and the scope's end when it is the target.
fn endpoint(
    g: &mut Graph,
    raw: &str,
    scope: Option<(&str, usize)>,
    source: bool,
) -> Result<usize, Error> {
    let raw = clean_id(raw);
    let cluster = scope.map(|(_, c)| c);
    if raw != "[*]" {
        return state(g, raw, cluster);
    }
    let (key, glyph) = if source {
        ("start", '●')
    } else {
        ("end", '◉')
    };
    let id = format!("\u{0}{key}:{}", scope.map_or("", |(id, _)| id));
    let i = scoped(g, &id, cluster)?;
    g.nodes[i].shape = Shape::Dot(glyph);
    Ok(i)
}

/// `state` statements: aliases, composites and pseudo-states.
fn declare(g: &mut Graph, scopes: &mut Vec<(String, usize)>, rest: &str) -> Result<(), Error> {
    let scope = scopes.last().map(|&(_, c)| c);
    let rest = rest.trim();
    let (rest, composite) = match rest.strip_suffix('{') {
        Some(r) => (r.trim(), true),
        None => (rest, false),
    };
    let id = if let Some(quoted) = rest.strip_prefix('"') {
        let (desc, after) = quoted.split_once('"').ok_or_else(|| syntax(rest))?;
        let id = keyword(after.trim(), "as").ok_or_else(|| syntax(rest))?;
        let i = state(g, id, scope)?;
        g.nodes[i].set_label(label_lines(desc));
        id.to_string()
    } else if let Some((id, kind)) = rest.split_once("<<") {
        let i = state(g, id, scope)?;
        let kind = kind.trim_end_matches(">>").trim();
        g.nodes[i].shape = match kind {
            "choice" => Shape::Dot('◇'),
            "fork" | "join" => Shape::Dot('▬'),
            _ => return Err(syntax(rest)),
        };
        id.trim().to_string()
    } else if let Some((id, desc)) = rest.split_once(':') {
        let i = state(g, id, scope)?;
        describe(g, i, desc);
        id.trim().to_string()
    } else if let Some((id, alias)) = rest.split_once(" as ") {
        let i = state(g, alias, scope)?;
        g.nodes[i].set_label(label_lines(id));
        alias.trim().to_string()
    } else {
        state(g, rest, scope)?;
        rest.to_string()
    };
    if composite {
        let id = clean_id(&id).to_string();
        let c = g.add_cluster(&id, None, scope)?;
        scopes.push((id, c));
    }
    Ok(())
}
