//! `classDef`, `class`, `style` and `linkStyle` statements, and the colors
//! they give nodes, edges and clusters.

use std::collections::HashMap;

use crate::graph::Graph;
use crate::{keyword, split_top, Paint, Rgb};

/// Colors and text attributes from Mermaid style properties such as
/// `fill:#dfd,stroke:#0a0,color:#030,font-weight:bold`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Look {
    pub fill: Option<Rgb>,
    pub stroke: Option<Rgb>,
    pub color: Option<Rgb>,
    pub bold: bool,
    pub italic: bool,
}

impl Look {
    /// Reads comma-separated `key:value` properties, ignoring the ones a
    /// terminal cannot show.
    fn parse(props: &str) -> Self {
        let mut look = Look::default();
        for prop in split_top(props.trim().trim_end_matches(';'), ',') {
            let Some((key, value)) = prop.split_once(':') else {
                continue;
            };
            let value = value.trim().trim_end_matches("!important").trim();
            match key.trim() {
                "fill" | "background" | "background-color" => look.fill = parse_color(value),
                "stroke" => look.stroke = parse_color(value),
                "color" => look.color = parse_color(value),
                "font-weight" => {
                    look.bold = value == "bold"
                        || value == "bolder"
                        || value.parse::<u16>().is_ok_and(|w| w >= 600);
                }
                "font-style" => look.italic = value == "italic" || value == "oblique",
                _ => {}
            }
        }
        look
    }

    /// `self` with every property `top` sets replaced by `top`'s.
    fn over(self, top: Look) -> Self {
        Look {
            fill: top.fill.or(self.fill),
            stroke: top.stroke.or(self.stroke),
            color: top.color.or(self.color),
            bold: self.bold || top.bold,
            italic: self.italic || top.italic,
        }
    }

    /// Border of a node or cluster, or the line and markers of an edge. A
    /// node's fill stays inside its border.
    pub(crate) fn stroke(&self) -> Paint {
        Paint {
            fg: self.stroke,
            ..Paint::default()
        }
    }

    /// Text inside a filled or plain shape. Without an explicit `color`, a
    /// filled shape gets black or white text, whichever reads on the fill.
    pub(crate) fn label(&self) -> Paint {
        Paint {
            fg: self.color.or_else(|| self.fill.map(contrast)),
            bg: self.fill,
            bold: self.bold,
            italic: self.italic,
        }
    }

    /// Edge label or cluster title drawn on the background.
    pub(crate) fn caption(&self) -> Paint {
        Paint {
            fg: self.color.or(self.stroke),
            bg: None,
            bold: self.bold,
            italic: self.italic,
        }
    }
}

/// Black or white, whichever contrasts more with `bg`.
fn contrast(bg: Rgb) -> Rgb {
    let luma = 299 * u32::from(bg.r) + 587 * u32::from(bg.g) + 114 * u32::from(bg.b);
    if luma >= 128_000 {
        Rgb::new(0, 0, 0)
    } else {
        Rgb::new(255, 255, 255)
    }
}

/// Parses `#rgb`, `#rrggbb`, `#rrggbbaa`, `rgb(r, g, b)` and the basic
/// CSS color names.
pub(crate) fn parse_color(value: &str) -> Option<Rgb> {
    let value = value.trim().to_ascii_lowercase();
    if let Some(hex) = value.strip_prefix('#') {
        let digit = |i: usize| u8::from_str_radix(hex.get(i..i + 1)?, 16).ok();
        let pair = |i: usize| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok();
        return match hex.len() {
            3 | 4 => Some(Rgb::new(digit(0)? * 17, digit(1)? * 17, digit(2)? * 17)),
            6 | 8 => Some(Rgb::new(pair(0)?, pair(2)?, pair(4)?)),
            _ => None,
        };
    }
    if let Some(args) = value
        .strip_prefix("rgba(")
        .or_else(|| value.strip_prefix("rgb("))
        .and_then(|rest| rest.strip_suffix(')'))
    {
        let mut channels = args.split(',').map(|c| c.trim().parse::<u8>().ok());
        return Some(Rgb::new(
            channels.next()??,
            channels.next()??,
            channels.next()??,
        ));
    }
    let (r, g, b) = match value.as_str() {
        "black" => (0, 0, 0),
        "white" => (255, 255, 255),
        "red" => (255, 0, 0),
        "green" => (0, 128, 0),
        "lime" => (0, 255, 0),
        "blue" => (0, 0, 255),
        "yellow" => (255, 255, 0),
        "orange" => (255, 165, 0),
        "purple" => (128, 0, 128),
        "magenta" | "fuchsia" => (255, 0, 255),
        "cyan" | "aqua" => (0, 255, 255),
        "gray" | "grey" => (128, 128, 128),
        "silver" => (192, 192, 192),
        "maroon" => (128, 0, 0),
        "olive" => (128, 128, 0),
        "navy" => (0, 0, 128),
        "teal" => (0, 128, 128),
        "pink" => (255, 192, 203),
        "brown" => (165, 42, 42),
        "gold" => (255, 215, 0),
        _ => return None,
    };
    Some(Rgb::new(r, g, b))
}

/// Style statements collected while parsing, applied once every node and
/// edge exists so that a `classDef` may follow its use.
#[derive(Default)]
pub(crate) struct Styles {
    defs: HashMap<String, Look>,
    /// Node or cluster id and class name, in statement order.
    classes: Vec<(String, String)>,
    /// `style` statements: node or cluster id and its properties.
    direct: Vec<(String, Look)>,
    /// `linkStyle` statements: edge index, or `None` for `default`.
    links: Vec<(Option<usize>, Look)>,
}

impl Styles {
    /// Consumes `stmt` when it is a style statement.
    pub(crate) fn statement(&mut self, stmt: &str) -> bool {
        if let Some(rest) = keyword(stmt, "classDef") {
            let (names, props) = split_head(rest);
            let look = Look::parse(props);
            for name in names.split(',').map(str::trim).filter(|n| !n.is_empty()) {
                self.defs.insert(name.to_string(), look);
            }
        } else if let Some(rest) = keyword(stmt, "class") {
            let (ids, names) = split_head(rest);
            for id in ids.split(',').map(str::trim).filter(|i| !i.is_empty()) {
                for name in names.split(',').map(str::trim).filter(|n| !n.is_empty()) {
                    self.assign(id, name);
                }
            }
        } else if let Some(rest) = keyword(stmt, "style") {
            let (id, props) = split_head(rest);
            self.direct.push((id.to_string(), Look::parse(props)));
        } else if let Some(rest) = keyword(stmt, "linkStyle") {
            let (targets, props) = split_head(rest);
            let look = Look::parse(props);
            if targets == "default" {
                self.links.push((None, look));
            } else {
                for target in targets.split(',') {
                    if let Ok(i) = target.trim().parse() {
                        self.links.push((Some(i), look));
                    }
                }
            }
        } else {
            return false;
        }
        true
    }

    /// Gives the node or cluster `id` the class `name`, as `id:::name` does.
    pub(crate) fn assign(&mut self, id: &str, name: &str) {
        self.classes.push((id.to_string(), name.to_string()));
    }

    pub(crate) fn apply(self, g: &mut Graph) {
        let default = self.defs.get("default").copied().unwrap_or_default();
        let look_of = |id: &str| {
            let classed = self
                .classes
                .iter()
                .filter(|(target, _)| target == id)
                .filter_map(|(_, name)| self.defs.get(name))
                .fold(default, |look, class| look.over(*class));
            self.direct
                .iter()
                .filter(|(target, _)| target == id)
                .fold(classed, |look, (_, direct)| look.over(*direct))
        };
        for node in &mut g.nodes {
            node.look = look_of(&node.id);
        }
        for cluster in &mut g.clusters {
            cluster.look = look_of(&cluster.id);
        }
        for (target, look) in &self.links {
            match target {
                None => g.edges.iter_mut().for_each(|e| e.look = e.look.over(*look)),
                Some(i) => {
                    if let Some(edge) = g.edges.get_mut(*i) {
                        edge.look = edge.look.over(*look);
                    }
                }
            }
        }
    }
}

/// Splits a statement into its first word and the rest.
fn split_head(s: &str) -> (&str, &str) {
    let s = s.trim().trim_end_matches(';');
    match s.split_once(char::is_whitespace) {
        Some((head, rest)) => (head, rest.trim()),
        None => (s, ""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_colors() {
        assert_eq!(parse_color("#0a0"), Some(Rgb::new(0, 170, 0)));
        assert_eq!(parse_color("#DFD"), Some(Rgb::new(221, 255, 221)));
        assert_eq!(parse_color("#12345678"), Some(Rgb::new(0x12, 0x34, 0x56)));
        assert_eq!(parse_color("rgb(1, 2, 3)"), Some(Rgb::new(1, 2, 3)));
        assert_eq!(parse_color("orange"), Some(Rgb::new(255, 165, 0)));
        assert_eq!(parse_color("#12"), None);
        assert_eq!(parse_color("var(--x)"), None);
    }

    #[test]
    fn parses_properties() {
        let look = Look::parse("fill:#fff,stroke:rgb(0,128,0) ,stroke-width:2px,font-weight:700");
        assert_eq!(look.fill, Some(Rgb::new(255, 255, 255)));
        assert_eq!(look.stroke, Some(Rgb::new(0, 128, 0)));
        assert!(look.bold);
        assert_eq!(look.label().fg, Some(Rgb::new(0, 0, 0)));
    }
}
