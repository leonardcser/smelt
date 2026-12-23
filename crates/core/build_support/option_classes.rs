//! Turns the LuaCATS docs of bundled Lua into data: the schemas that
//! `__smelt_internal.options` checks option tables against, and the names that
//! `__smelt_internal.literals` lists. What is documented is what is accepted.

use smelt_lua_cats::{literal, union, Directive};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

/// How bundled Lua names the class or alias it reads.
const OPTIONS: &str = ".options(\"";
const LITERALS: &str = ".literals(\"";

/// Lua types a documented type can name, as error messages and values do.
const SCALARS: &[&str] = &[
    "string", "boolean", "integer", "number", "table", "false", "true",
];

/// The types that `runtime/lua` declares, the generated `_meta` ones of the
/// Rust bindings included.
#[derive(Default)]
struct Types<'a> {
    classes: BTreeMap<&'a str, Class<'a>>,
    aliases: BTreeMap<&'a str, &'a str>,
}

#[derive(Default)]
struct Class<'a> {
    parents: Vec<&'a str>,
    fields: Vec<Field<'a>>,
}

#[derive(Clone, Copy)]
struct Field<'a> {
    name: &'a str,
    optional: bool,
    ty: &'a str,
}

/// What a value may be. No types and no literals is anything.
#[derive(Default)]
struct Kinds<'a> {
    types: BTreeSet<&'static str>,
    literals: BTreeSet<&'a str>,
    nil: bool,
    any: bool,
}

/// Rust source of `OPTION_CLASSES` and `ALIAS_LITERALS`, for the classes and
/// aliases that `sources` read.
pub fn generate(sources: &[String]) -> String {
    let mut types = Types::default();
    for source in sources {
        types.read(source);
    }
    let mut out =
        String::from("pub(crate) static OPTION_CLASSES: &[(&str, &[OptionField])] = &[\n");
    for name in names(sources, OPTIONS) {
        assert!(
            types.classes.contains_key(name),
            "option class `{name}` has no `---@class` in runtime/lua"
        );
        writeln!(out, "    ({name:?}, &[").unwrap();
        for field in types.fields(name) {
            let mut kinds = Kinds::default();
            types.resolve(field.ty, &mut kinds);
            if kinds.any {
                kinds.types.clear();
                kinds.literals.clear();
            }
            writeln!(
                out,
                "        OptionField {{ name: {:?}, required: {}, ty: {:?}, kinds: &{:?}, literals: &{:?} }},",
                field.name,
                !field.optional && !kinds.nil && field.ty != "any",
                field.ty,
                Vec::from_iter(kinds.types),
                Vec::from_iter(kinds.literals),
            )
            .unwrap();
        }
        out.push_str("    ]),\n");
    }
    out.push_str("];\n\npub(crate) static ALIAS_LITERALS: &[(&str, &[&str])] = &[\n");
    for name in names(sources, LITERALS) {
        let alias = types
            .aliases
            .get(name)
            .unwrap_or_else(|| panic!("`{name}` has no `---@alias` in runtime/lua"));
        let literals = Vec::from_iter(union(alias).into_iter().filter_map(literal));
        writeln!(out, "    ({name:?}, &{literals:?}),").unwrap();
    }
    out.push_str("];\n");
    out
}

/// The names passed to `call` anywhere in `sources`, sorted.
fn names<'a>(sources: &'a [String], call: &'a str) -> BTreeSet<&'a str> {
    sources
        .iter()
        .flat_map(|source| {
            source
                .match_indices(call)
                .map(move |(at, _)| &source[at + call.len()..])
        })
        .map(|rest| &rest[..rest.find('"').unwrap()])
        .collect()
}

impl<'a> Types<'a> {
    fn read(&mut self, source: &'a str) {
        let mut current: Option<&mut Class> = None;
        for line in source.lines() {
            match Directive::parse(line) {
                Some(Directive::Class { name, parents }) => {
                    let class = self.classes.entry(name).or_default();
                    *class = Class {
                        parents,
                        fields: Vec::new(),
                    };
                    current = Some(class);
                }
                Some(Directive::Field(Some(field))) if !field.private => {
                    if let Some(class) = &mut current {
                        class.fields.push(Field {
                            name: field.name,
                            optional: field.optional,
                            ty: field.ty,
                        });
                    }
                }
                Some(Directive::Alias { name, ty }) => {
                    self.aliases.insert(name, ty);
                }
                None if !line.trim_start().starts_with("---") => current = None,
                _ => {}
            }
        }
    }

    /// The fields of a class, inherited ones first.
    fn fields(&self, name: &str) -> Vec<Field<'a>> {
        let Some(class) = self.classes.get(name) else {
            return Vec::new();
        };
        let mut out: Vec<_> = class
            .parents
            .iter()
            .flat_map(|parent| self.fields(parent))
            .collect();
        out.extend(&class.fields);
        out
    }

    /// Add what a value of type `ty` may be.
    fn resolve(&self, ty: &'a str, kinds: &mut Kinds<'a>) {
        for member in union(ty) {
            // A `?` after a function belongs to what it returns.
            if member.starts_with("fun(") {
                kinds.types.insert("function");
                continue;
            }
            let ty = member.strip_suffix('?').unwrap_or(member);
            kinds.nil |= ty != member || ty == "nil";
            if let Some(text) = literal(ty) {
                kinds.literals.insert(text);
            } else if let Some(scalar) = SCALARS.iter().find(|scalar| **scalar == ty) {
                kinds.types.insert(scalar);
            } else if ty.ends_with("[]") || ty.starts_with('{') || ty.starts_with("table<") {
                kinds.types.insert("table");
            } else if let Some(group) = ty.strip_prefix('(').and_then(|ty| ty.strip_suffix(')')) {
                self.resolve(group, kinds);
            } else if let Some(alias) = self.aliases.get(ty) {
                self.resolve(alias, kinds);
            } else if self.is_record(ty) {
                kinds.types.insert("table");
            } else if ty != "nil" {
                kinds.any = true;
            }
        }
    }

    /// Whether `name` is a plain table of fields. An object with methods or
    /// an opaque type may be userdata.
    fn is_record(&self, name: &str) -> bool {
        let fields = self.fields(name);
        !fields.is_empty() && !fields.iter().any(|field| field.ty.starts_with("fun(self"))
    }
}
