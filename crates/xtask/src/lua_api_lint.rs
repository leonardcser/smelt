//! Checks the documented Lua API against the conventions in
//! `docs/lua-api-boundary.md`, so new functions read like the existing ones.

use smelt_core::lua::doc::LuaFnMeta;
use smelt_core::lua::lua_type::LuaClassDecl;
use smelt_lua_cats::Signature;
use std::collections::BTreeSet;

/// Names that break a rule on purpose: `(subject, reason)`. An entry that no
/// longer matches a problem is an error, so the list only shrinks.
const EXCEPTIONS: &[(&str, &str)] = &[
    (
        "smelt.cli.register_flag",
        "argv is parsed once, so a flag cannot be removed",
    ),
    (
        "smelt.cli.register_command",
        "argv is parsed once, so a subcommand cannot be removed",
    ),
];

/// Words the API spells another way.
const BANNED_WORDS: &[(&str, &str)] = &[
    ("desc", "description"),
    ("timeout", "timeout_ms"),
    ("delay", "delay_ms"),
    ("callback", "handler or an on_* option"),
];

/// Parameter names that hold an option table.
const OPTION_PARAMS: &[&str] = &["opts", "spec", "config", "options"];

struct Problem {
    subject: String,
    message: String,
}

/// All problems as one message, or nothing when the API follows the rules.
pub fn check<'a>(
    fns: impl Iterator<Item = &'a LuaFnMeta>,
    classes: &[LuaClassDecl],
) -> Result<(), String> {
    let mut problems = Vec::new();
    for f in fns {
        check_function(f, &mut problems);
    }
    for class in classes {
        check_class(class, &mut problems);
    }
    let subjects: BTreeSet<_> = problems.iter().map(|p| p.subject.as_str()).collect();
    let mut out: Vec<_> = EXCEPTIONS
        .iter()
        .filter(|(subject, _)| !subjects.contains(subject))
        .map(|(subject, _)| format!("{subject}: no longer needs its exception, remove it"))
        .collect();
    out.extend(
        problems
            .iter()
            .filter(|p| !EXCEPTIONS.iter().any(|(subject, _)| *subject == p.subject))
            .map(|p| format!("{}: {}", p.subject, p.message)),
    );
    if out.is_empty() {
        return Ok(());
    }
    Err(format!(
        "the Lua API breaks the rules in docs/lua-api-boundary.md:\n{}",
        out.join("\n")
    ))
}

fn check_function(f: &LuaFnMeta, problems: &mut Vec<Problem>) {
    let subject = format!("{}.{}", f.module, f.name);
    let mut report = |message: String| {
        problems.push(Problem {
            subject: subject.clone(),
            message,
        });
    };
    if f.doc.trim().is_empty() {
        report("needs a description".into());
    }
    for (suffix, instead) in [
        ("_async", "yielding is the default, drop the suffix"),
        ("_expensive", "say it in the description"),
    ] {
        if f.name.ends_with(suffix) {
            report(format!("ends in `{suffix}`: {instead}"));
        }
    }
    let Some(sig) = Signature::parse(&f.sig) else {
        return;
    };
    check_signature(&sig, &mut report);
    let registers =
        f.name.starts_with("register") || f.name.starts_with("extend") || f.name == "on";
    if registers && sig.returns != ["smelt.Reg"] {
        report(format!(
            "registers something, so it returns `smelt.Reg`, not `{}`",
            sig.returns.join(", ")
        ));
    }
}

fn check_class(class: &LuaClassDecl, problems: &mut Vec<Problem>) {
    let handle = class
        .fields
        .iter()
        .any(|field| field.ty.starts_with("fun(self"));
    for field in &class.fields {
        let mut report = |message: String| {
            problems.push(Problem {
                subject: format!("{}.{}", class.name, field.name),
                message,
            });
        };
        if field.doc.trim().is_empty() {
            report("needs a description".into());
        }
        check_word(field.name, &mut report);
        if field.name.starts_with('_') {
            report("is hidden: make it public, or pass it to an internal function".into());
        }
        let Some(sig) = Signature::parse(&field.ty) else {
            continue;
        };
        if handle && !field.optional && !field.ty.starts_with("fun(self") {
            report("a method takes `self` first".into());
        }
        if field.ty.starts_with("fun(self") {
            check_signature(&sig, &mut report);
        }
    }
}

fn check_word(name: &str, report: &mut impl FnMut(String)) {
    if let Some((_, instead)) = BANNED_WORDS.iter().find(|(word, _)| *word == name) {
        report(format!("`{name}` is called `{instead}` elsewhere"));
    }
}

fn check_signature(sig: &Signature, report: &mut impl FnMut(String)) {
    for (name, ty) in &sig.params {
        check_word(name, report);
        if OPTION_PARAMS.contains(name) && !ty.contains("smelt.") {
            report(format!(
                "`{name}` needs a documented class instead of `{ty}`"
            ));
        }
    }
    if let [first, "string?"] = sig.returns[..] {
        if matches!(first, "boolean" | "true" | "false") {
            report(format!(
                "returns `{first}, string?`: a failure is `nil, err`, never `false, err`"
            ));
        }
    }
}
