//! `gitGraph` diagrams, drawn top to bottom with one column per branch,
//! one row per commit and commit labels on the right.

use crate::canvas::{Canvas, Stroke};
use crate::text::{self, label_text, width};
use crate::{keyword, syntax, Document, Error};

const MAX_COMMITS: usize = 500;
const MAX_BRANCHES: usize = 32;

struct Branch {
    name: String,
    order: Option<i64>,
    /// Commit the branch was created at.
    base: Option<usize>,
    tip: Option<usize>,
}

struct Commit {
    branch: usize,
    glyph: char,
    label: String,
    /// Tip of the branch merged in by this commit.
    merged: Option<usize>,
}

#[derive(Default)]
struct Attrs {
    id: Option<String>,
    msg: Option<String>,
    tag: Option<String>,
    kind: Option<String>,
    order: Option<i64>,
}

struct Repo {
    branches: Vec<Branch>,
    commits: Vec<Commit>,
    ids: Vec<Option<String>>,
    head: usize,
}

impl Repo {
    fn branch(&self, name: &str) -> Option<usize> {
        self.branches.iter().position(|b| b.name == name)
    }

    fn commit(&mut self, mut commit: Commit, id: Option<String>) -> Result<(), Error> {
        if self.commits.len() >= MAX_COMMITS {
            return Err(Error::TooLarge);
        }
        commit.branch = self.head;
        self.branches[self.head].tip = Some(self.commits.len());
        self.commits.push(commit);
        self.ids.push(id);
        Ok(())
    }
}

pub(crate) fn render(doc: &Document, max_width: usize) -> Result<String, Error> {
    let repo = parse(doc)?;
    draw(doc, &repo, max_width)
}

fn parse(doc: &Document) -> Result<Repo, Error> {
    let mut repo = Repo {
        branches: vec![Branch {
            name: "main".into(),
            order: None,
            base: None,
            tip: None,
        }],
        commits: Vec::new(),
        ids: Vec::new(),
        head: 0,
    };
    for line in &doc.lines {
        let line = line.trim_end_matches(';').trim();
        if line.is_empty() || keyword(line, "accTitle").is_some() || line.starts_with("accDescr") {
            continue;
        }
        if let Some(rest) = keyword(line, "commit") {
            let a = attrs(rest).ok_or_else(|| syntax(line))?;
            let label = label(&a, None);
            let commit = Commit {
                branch: 0,
                glyph: glyph(a.kind.as_deref(), '●'),
                label,
                merged: None,
            };
            repo.commit(commit, a.id)?;
        } else if let Some(rest) = keyword(line, "branch") {
            let (name, rest) = name(rest).ok_or_else(|| syntax(line))?;
            let a = attrs(rest).ok_or_else(|| syntax(line))?;
            if repo.branch(&name).is_some() {
                return Err(syntax(line));
            }
            if repo.branches.len() >= MAX_BRANCHES {
                return Err(Error::TooLarge);
            }
            repo.branches.push(Branch {
                name,
                order: a.order,
                base: repo.branches[repo.head].tip,
                tip: repo.branches[repo.head].tip,
            });
            repo.head = repo.branches.len() - 1;
        } else if let Some(rest) = keyword(line, "checkout").or_else(|| keyword(line, "switch")) {
            let (name, _) = name(rest).ok_or_else(|| syntax(line))?;
            repo.head = repo.branch(&name).ok_or_else(|| syntax(line))?;
        } else if let Some(rest) = keyword(line, "merge") {
            let (name, rest) = name(rest).ok_or_else(|| syntax(line))?;
            let a = attrs(rest).ok_or_else(|| syntax(line))?;
            let from = repo.branch(&name).filter(|&b| b != repo.head);
            let tip = from
                .and_then(|b| repo.branches[b].tip)
                .ok_or_else(|| syntax(line))?;
            let commit = Commit {
                branch: 0,
                glyph: glyph(a.kind.as_deref(), '◉'),
                label: label(&a, None),
                merged: Some(tip),
            };
            repo.commit(commit, a.id)?;
        } else if let Some(rest) = keyword(line, "cherry-pick") {
            let a = attrs(rest).ok_or_else(|| syntax(line))?;
            let source = a.id.clone().ok_or_else(|| syntax(line))?;
            let commit = Commit {
                branch: 0,
                glyph: '●',
                label: label(&Attrs { id: None, ..a }, Some(&source)),
                merged: None,
            };
            repo.commit(commit, None)?;
        } else {
            return Err(syntax(line));
        }
    }
    if repo.commits.is_empty() {
        return Err(Error::Syntax("git graph has no commits".into()));
    }
    Ok(repo)
}

fn glyph(kind: Option<&str>, normal: char) -> char {
    match kind {
        Some("HIGHLIGHT") => '■',
        Some("REVERSE") => '×',
        _ => normal,
    }
}

/// Text shown beside a commit: its id, message, cherry-picked source and
/// tag.
fn label(a: &Attrs, picked: Option<&str>) -> String {
    let mut parts: Vec<String> = Vec::new();
    parts.extend(a.id.iter().map(|s| label_text(s)));
    parts.extend(a.msg.iter().map(|s| label_text(s)));
    parts.extend(picked.map(|s| format!("cherry-pick {}", label_text(s))));
    parts.extend(a.tag.iter().map(|s| format!("[{}]", label_text(s))));
    parts.retain(|p| !p.is_empty());
    parts.join("  ")
}

/// A branch name, bare or quoted, and the text after it.
fn name(s: &str) -> Option<(String, &str)> {
    let s = s.trim();
    let (name, rest) = match s.strip_prefix('"') {
        Some(q) => q.split_once('"')?,
        None => s.split_at(s.find(char::is_whitespace).unwrap_or(s.len())),
    };
    let name = text::sanitize(name);
    (!name.is_empty()).then_some((name, rest))
}

/// `key: value` pairs, where values may be quoted.
fn attrs(s: &str) -> Option<Attrs> {
    let mut out = Attrs::default();
    let mut rest = s.trim();
    while !rest.is_empty() {
        let (key, after) = rest.split_once(':')?;
        let after = after.trim_start();
        let (value, tail) = match after.strip_prefix('"') {
            Some(q) => q.split_once('"')?,
            None => after.split_at(after.find(char::is_whitespace).unwrap_or(after.len())),
        };
        let value = Some(value.to_string());
        match key.trim() {
            "id" => out.id = value,
            "msg" => out.msg = value,
            "tag" => out.tag = value,
            "type" => out.kind = value,
            "order" => out.order = Some(value?.parse().ok()?),
            "parent" => {}
            _ => return None,
        }
        rest = tail.trim_start();
    }
    Some(out)
}

fn draw(doc: &Document, repo: &Repo, max_width: usize) -> Result<String, Error> {
    let mut lanes: Vec<usize> = (0..repo.branches.len()).collect();
    lanes.sort_by_key(|&b| (repo.branches[b].order.unwrap_or(b as i64), b));
    let mut x = vec![0usize; repo.branches.len()];
    let mut at = 0;
    for &b in &lanes {
        x[b] = at;
        at += width(&repo.branches[b].name).max(1) + 2;
    }
    let label_x = at;
    if label_x + 1 > max_width {
        return Err(Error::TooWide);
    }
    let bottom_up = doc.args.trim_end_matches(':').trim() == "BT";
    let rows = repo.commits.len();
    let y = |k: usize| 2 + if bottom_up { rows - 1 - k } else { k };
    // Rows each branch line covers: from its base or first commit to its
    // last commit or the last merge that takes it in.
    let mut span: Vec<Option<(usize, usize)>> = vec![None; repo.branches.len()];
    let cover = |span: &mut Option<(usize, usize)>, k: usize| {
        let s = span.get_or_insert((k, k));
        *s = (s.0.min(k), s.1.max(k));
    };
    for (k, c) in repo.commits.iter().enumerate() {
        cover(&mut span[c.branch], k);
        if let Some(m) = c.merged {
            cover(&mut span[repo.commits[m].branch], k);
        }
    }
    for (b, branch) in repo.branches.iter().enumerate() {
        if let (Some(base), Some(_)) = (branch.base, span[b]) {
            cover(&mut span[b], base);
        }
    }
    let mut canvas = Canvas::new(max_width, rows + 2);
    for &b in &lanes {
        canvas.text(x[b], 0, &repo.branches[b].name);
    }
    for (b, branch) in repo.branches.iter().enumerate() {
        let Some((lo, hi)) = span[b] else { continue };
        canvas.run((x[b], y(lo)), (x[b], y(hi)), Stroke::Solid);
        if let Some(base) = branch.base {
            let from = x[repo.commits[base].branch];
            canvas.run((from, y(base)), (x[b], y(base)), Stroke::Solid);
        }
    }
    for (k, c) in repo.commits.iter().enumerate() {
        if let Some(m) = c.merged {
            let from = x[repo.commits[m].branch];
            canvas.run((from, y(k)), (x[c.branch], y(k)), Stroke::Solid);
        }
    }
    let room = max_width - label_x;
    for (k, c) in repo.commits.iter().enumerate() {
        canvas.put(x[c.branch], y(k), c.glyph);
        canvas.text(label_x, y(k), &text::truncate(&c.label, room));
    }
    let body = canvas.render().to_string();
    Ok(match &doc.title {
        Some(title) => format!("{}\n\n{body}", text::wrap(title, max_width).join("\n")),
        None => body,
    })
}
