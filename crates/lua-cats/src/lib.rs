//! Reads the LuaCATS annotations that document smelt's Lua API: the
//! `---@…` directives of bundled Lua and the type strings they share with
//! the Rust bindings.

/// One `---@…` line.
#[derive(Debug, PartialEq)]
pub enum Directive<'a> {
    Class {
        name: &'a str,
        parents: Vec<&'a str>,
    },
    /// `None` when the name or the type is missing.
    Field(Option<Field<'a>>),
    Alias {
        name: &'a str,
        ty: &'a str,
    },
    Type(&'a str),
    Other {
        keyword: &'a str,
        body: &'a str,
    },
}

/// `---@field [private] name[?] type [doc]`.
#[derive(Debug, PartialEq)]
pub struct Field<'a> {
    pub name: &'a str,
    pub optional: bool,
    /// Not for callers.
    pub private: bool,
    pub ty: &'a str,
    pub doc: &'a str,
}

impl<'a> Directive<'a> {
    pub fn parse(line: &'a str) -> Option<Self> {
        let (keyword, body) = split_word(line.trim().strip_prefix("---@")?);
        Some(match keyword {
            "class" => {
                let (name, parents) = body.split_once(':').unwrap_or((body, ""));
                Self::Class {
                    name: split_word(name).0,
                    parents: parents
                        .split(',')
                        .map(|parent| split_word(parent.trim_start()).0)
                        .filter(|parent| !parent.is_empty())
                        .collect(),
                }
            }
            "field" => Self::Field(Field::parse(body)),
            "alias" => {
                let (name, ty) = split_word(body);
                Self::Alias { name, ty }
            }
            "type" => Self::Type(body),
            _ => Self::Other { keyword, body },
        })
    }
}

impl<'a> Field<'a> {
    fn parse(body: &'a str) -> Option<Self> {
        let (body, private) = match body.strip_prefix("private ") {
            Some(body) => (body.trim_start(), true),
            None => (body, false),
        };
        let (name, rest) = split_word(body);
        let (ty, doc) = split_type(rest);
        let (name, optional) = match name.strip_suffix('?') {
            Some(name) => (name, true),
            None => (name, false),
        };
        (!name.is_empty() && !ty.is_empty()).then_some(Self {
            name,
            optional,
            private,
            ty,
            doc,
        })
    }
}

/// A parsed `fun(a: A, b?: B): R, S`.
#[derive(Debug, PartialEq)]
pub struct Signature<'a> {
    /// Names without `?`, and their types.
    pub params: Vec<(&'a str, &'a str)>,
    pub returns: Vec<&'a str>,
}

impl<'a> Signature<'a> {
    pub fn parse(ty: &'a str) -> Option<Self> {
        let rest = ty.strip_prefix("fun(")?;
        let (end, _) = top_level(rest).find(|(_, ch)| *ch == ')')?;
        let params = split(&rest[..end], ',')
            .into_iter()
            .filter(|param| !param.is_empty())
            .map(|param| {
                let (name, ty) = param.split_once(':').unwrap_or((param, "any"));
                (name.trim().trim_end_matches('?'), ty.trim())
            })
            .collect();
        let returns = match rest[end + 1..].strip_prefix(':') {
            Some(returns) => split(returns, ','),
            None => Vec::new(),
        };
        Some(Self { params, returns })
    }
}

/// Splits `type description`. Spaces inside brackets and quotes, after a
/// return colon or a comma, and around `|` belong to the type.
pub fn split_type(text: &str) -> (&str, &str) {
    let end = top_level(text).find(|(at, ch)| {
        ch.is_ascii_whitespace()
            && !text[..*at].trim_end().ends_with([':', ',', '|'])
            && !text[*at..].trim_start().starts_with('|')
    });
    let (ty, doc) = text.split_at(end.map_or(text.len(), |(at, _)| at));
    (ty.trim(), doc.trim())
}

/// The members of a union. A function's return type runs to the end, so
/// `fun(): A|B` is one member.
pub fn union(ty: &str) -> Vec<&str> {
    let mut members = split(ty, '|');
    let returning = members
        .iter()
        .position(|member| Signature::parse(member).is_some_and(|sig| !sig.returns.is_empty()));
    if let Some(at) = returning {
        let start = members[at].as_ptr() as usize - ty.as_ptr() as usize;
        members.truncate(at);
        members.push(ty[start..].trim());
    }
    members
}

/// The text of a string literal type such as `"left"`.
pub fn literal(ty: &str) -> Option<&str> {
    ty.strip_prefix('"')?.strip_suffix('"')
}

fn split_word(text: &str) -> (&str, &str) {
    let end = text
        .find(|c: char| c.is_ascii_whitespace())
        .unwrap_or(text.len());
    (&text[..end], text[end..].trim_start())
}

fn split(text: &str, separator: char) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    for (at, ch) in top_level(text) {
        if ch == separator {
            out.push(text[start..at].trim());
            start = at + ch.len_utf8();
        }
    }
    out.push(text[start..].trim());
    out
}

/// The characters outside brackets and string literals. A bracket that
/// closes one opened before `text` counts as outside.
fn top_level(text: &str) -> impl Iterator<Item = (usize, char)> + '_ {
    let (mut depth, mut quoted) = (0usize, false);
    text.char_indices().filter(move |(_, ch)| {
        let outside = depth == 0 && !quoted;
        match ch {
            '"' => quoted = !quoted,
            _ if quoted => {}
            '(' | '{' | '<' | '[' => depth += 1,
            ')' | '}' | '>' | ']' => depth = depth.saturating_sub(1),
            _ => {}
        }
        outside
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_type_ends_where_its_description_starts() {
        for (text, ty, doc) in [
            (
                "table<string, string> Optional map.",
                "table<string, string>",
                "Optional map.",
            ),
            (
                "fun(value: string, opts?: { strict: boolean }): nil Callback.",
                "fun(value: string, opts?: { strict: boolean }): nil",
                "Callback.",
            ),
            (
                "fun(data: string): boolean, string? Queue data.",
                "fun(data: string): boolean, string?",
                "Queue data.",
            ),
            (
                "fun(a: A): smelt.layout.Node | nil Optional renderer.",
                "fun(a: A): smelt.layout.Node | nil",
                "Optional renderer.",
            ),
            (
                "\"two words\"|\"a|b\" Say \"hi\".",
                "\"two words\"|\"a|b\"",
                "Say \"hi\".",
            ),
            ("string", "string", ""),
        ] {
            assert_eq!(split_type(text), (ty, doc));
        }
    }

    #[test]
    fn a_union_keeps_function_returns_together() {
        assert_eq!(union("string | { a: A|B }[]"), ["string", "{ a: A|B }[]"]);
        assert_eq!(union("nil|fun(a: A): B|C"), ["nil", "fun(a: A): B|C"]);
        assert_eq!(union("fun(a: A)|string"), ["fun(a: A)", "string"]);
        assert_eq!(union("(fun(): A)|false"), ["(fun(): A)", "false"]);
    }

    #[test]
    fn a_signature_has_parameters_and_returns() {
        let sig = Signature::parse("fun(self: A, on?: fun(x: B): C): D, string?").unwrap();
        assert_eq!(sig.params, [("self", "A"), ("on", "fun(x: B): C")]);
        assert_eq!(sig.returns, ["D", "string?"]);
        assert_eq!(Signature::parse("smelt.Reg"), None);
    }

    #[test]
    fn directives_name_what_they_declare() {
        assert_eq!(
            Directive::parse("---@class smelt.A: smelt.B, smelt.C"),
            Some(Directive::Class {
                name: "smelt.A",
                parents: vec!["smelt.B", "smelt.C"]
            })
        );
        assert_eq!(
            Directive::parse("  ---@field size? integer Rows."),
            Some(Directive::Field(Some(Field {
                name: "size",
                optional: true,
                private: false,
                ty: "integer",
                doc: "Rows."
            })))
        );
        assert_eq!(
            Directive::parse("---@field private win smelt.win.Win"),
            Some(Directive::Field(Some(Field {
                name: "win",
                optional: false,
                private: true,
                ty: "smelt.win.Win",
                doc: ""
            })))
        );
        assert_eq!(
            Directive::parse("---@field size"),
            Some(Directive::Field(None))
        );
        assert_eq!(
            Directive::parse("---@alias smelt.Side \"left\"|\"right\""),
            Some(Directive::Alias {
                name: "smelt.Side",
                ty: "\"left\"|\"right\""
            })
        );
        assert_eq!(Directive::parse("--- text"), None);
    }
}
