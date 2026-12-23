//! Walk every `LuaMod::fn_` registration and emit:
//!   - LuaCATS stubs to `runtime/lua/smelt/_meta/<module>.lua`
//!     (consumed by lua-language-server for IDE completion)
//!   - Markdown reference pages to `docs/docs/reference/api/<module>.md`
//!     plus an `index.md` overview (rendered by the docs site)
//!   - A menu block between `# >>> LUA API NAV` and
//!     `# <<< LUA API NAV` markers in `docs/nav.toml`, so adding
//!     a new module surfaces in the docs site without manual edits.
//!
//! Outputs combine `LuaFnMeta` entries pushed by `LuaMod::fn_` with LuaCATS
//! annotations in bundled Lua modules. Documentation stays next to each Rust
//! registration or Lua implementation and never drifts out of sync.
//!
//! Usage: `cargo xtask gen-lua-docs` from the repo root.

use smelt_core::lua::doc::{
    aliases_snapshot, classes_snapshot, modules_snapshot, snapshot, visibility_for_type,
    ApiVisibility, LuaFnMeta, Tier,
};
use smelt_core::lua::lua_type::{LuaAliasDecl, LuaClassDecl, LuaClassField};
use smelt_lua_cats::Directive;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use tui::lua::LuaRuntime;

/// Set of LuaCATS type names declared via `#[derive(LuaOpts)]` /
/// `#[derive(LuaAlias)]`, each with the page that documents it. Used by the
/// markdown emitter to turn typed references into links to that page.
struct TypeIndex {
    pages: BTreeMap<String, String>,
}

impl TypeIndex {
    fn new(classes: &[LuaClassDecl], aliases: &[LuaAliasDecl], modules: &BTreeSet<&str>) -> Self {
        let names = classes.iter().map(|c| c.name);
        let pages = names
            .chain(aliases.iter().map(|a| a.name))
            .map(|name| (name.to_string(), type_page(name, modules)))
            .collect();
        Self { pages }
    }

    fn url(&self, name: &str) -> String {
        let anchor = name.to_ascii_lowercase().replace('.', "");
        format!("{}.md#{anchor}", self.pages[name])
    }

    /// Find typed references in a signature and return them as
    /// markdown links (`[name](win.md#anchor)`), de-duplicated and
    /// in declaration order. Used to render a "Types: …" hint line
    /// under each function in the per-module markdown pages, since the
    /// signature itself sits in a code block where markdown links
    /// would not render.
    fn linkify_signature(&self, sig: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let bytes = sig.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let prev = if i == 0 { 0 } else { bytes[i - 1] };
            if prev.is_ascii_alphanumeric() || prev == b'_' || prev == b'.' {
                i += 1;
                continue;
            }
            let mut hit: Option<&str> = None;
            for name in self.pages.keys() {
                let n = name.as_bytes();
                if i + n.len() > bytes.len() {
                    continue;
                }
                if &bytes[i..i + n.len()] != n {
                    continue;
                }
                let next = bytes.get(i + n.len()).copied().unwrap_or(0);
                if next.is_ascii_alphanumeric() || next == b'_' || next == b'.' {
                    continue;
                }
                if hit.map(|h| h.len() < name.len()).unwrap_or(true) {
                    hit = Some(name.as_str());
                }
            }
            if let Some(name) = hit {
                let link = format!("[`{name}`]({})", self.url(name));
                if !out.contains(&link) {
                    out.push(link);
                }
                i += name.len();
            } else {
                i += 1;
            }
        }
        out
    }

    fn linkify_type(&self, ty: &str) -> String {
        // The Type column of a class table contains a single LuaCATS
        // type expression (e.g. `smelt.buf.VirtTextPos`, `integer`,
        // `smelt.buf.ExtmarkOpts?`). Strip the optional `?` suffix and
        // any trailing `[]` for matching.
        let stripped = ty.trim_end_matches('?').trim_end_matches("[]");
        if self.pages.contains_key(stripped) {
            format!("[{ty}]({})", self.url(stripped))
        } else {
            format!("`{}`", ty.replace('|', "\\|"))
        }
    }
}

pub fn run() {
    if let Err(e) = run_inner() {
        eprintln!("gen-lua-docs: {e}");
        std::process::exit(1);
    }
}

fn run_inner() -> std::io::Result<()> {
    // Register the full API surface and bundled bootstrap chunks without
    // spinning up the full runtime state. Registration populates the static
    // doc registry as a side effect.
    #[allow(clippy::io_other_error)]
    LuaRuntime::register_for_docs()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string()))?;
    let ui_only = LuaRuntime::ui_only_api().map_err(|e| std::io::Error::other(e.to_string()))?;
    let mut metas = snapshot();
    if metas.is_empty() {
        eprintln!("no Lua functions registered - has any module been migrated to LuaMod::fn_ yet?");
        std::process::exit(1);
    }

    // Bundled Lua chunks (every entry in `BOOTSTRAP_CHUNKS`) are part
    // of the public API surface. Each file can contribute three doc
    // artifacts in one pass:
    //   * functions (smelt.sleep, smelt.dialog.new, smelt.cmd.register_picker, …)
    //   * `---@class smelt.X.Y` opts records
    //   * `---@alias smelt.X.Y …` string-literal unions
    // Rust-registered items always take precedence on collision so a
    // Lua-side reassignment (e.g. the `smelt.tools.register` wrap)
    // never clobbers the canonical doc.
    let runtime_root = crate::repo_root().join("runtime/lua/smelt");
    let mut registered_fns: std::collections::HashSet<(&str, &str)> =
        metas.iter().map(|m| (m.module, m.name)).collect();
    let mut bundled_classes: Vec<LuaClassDecl> = Vec::new();
    let mut bundled_aliases: Vec<LuaAliasDecl> = Vec::new();
    for chunk in smelt_core::lua::runtime::BOOTSTRAP_CHUNKS {
        let rel = chunk.path;
        let path = runtime_root.join(rel);
        if !path.is_file() {
            continue;
        }
        let content = std::fs::read_to_string(&path)?;
        let items = parse_bundled_lua(&content, chunk.default_tier);
        validate_bundled_host_availability(chunk, &items)?;
        for w in items.warnings {
            eprintln!("warning: {rel}:{w}");
        }
        for parsed in items.fns {
            if registered_fns.contains(&(parsed.module, parsed.name)) {
                continue;
            }
            registered_fns.insert((parsed.module, parsed.name));
            metas.push(parsed);
        }
        bundled_classes.extend(items.classes);
        bundled_aliases.extend(items.aliases);
    }
    let mut by_mod: BTreeMap<&str, Vec<&LuaFnMeta>> = BTreeMap::new();
    for m in &metas {
        if m.name.starts_with("__") || !m.visibility.is_user_facing() {
            continue;
        }
        by_mod.entry(m.module).or_default().push(m);
    }
    for fns in by_mod.values_mut() {
        fns.sort_by_key(|m| m.name);
    }
    check_tiers(by_mod.values().flatten().copied(), &ui_only)?;

    let root = crate::repo_root();
    let stubs_dir = root.join("runtime/lua/smelt/_meta");
    let md_dir = root.join("docs/docs/reference/api");
    let nav = root.join("docs/nav.toml");
    std::fs::write(
        root.join("crates/core/src/lua/ui_only_api.txt"),
        ui_only.join("\n") + "\n",
    )?;
    std::fs::create_dir_all(&stubs_dir)?;
    std::fs::create_dir_all(&md_dir)?;

    // Merge bundled-Lua class/alias declarations with the Rust-registered
    // ones; Rust wins on collision (canonical type stays put).
    let mut classes = classes_snapshot();
    let registered_class_names: std::collections::HashSet<&str> =
        classes.iter().map(|c| c.name).collect();
    for c in bundled_classes {
        if !registered_class_names.contains(c.name) {
            classes.push(c);
        }
    }
    classes.retain(|class| class.visibility.is_user_facing());
    classes.sort_by(|a, b| a.name.cmp(b.name));

    crate::lua_api_lint::check(by_mod.values().flatten().copied(), &classes)
        .map_err(std::io::Error::other)?;

    let mut aliases = aliases_snapshot();
    let registered_alias_names: std::collections::HashSet<&str> =
        aliases.iter().map(|a| a.name).collect();
    for a in bundled_aliases {
        if !registered_alias_names.contains(a.name) {
            aliases.push(a);
        }
    }
    aliases.retain(|alias| alias.visibility.is_user_facing());
    aliases.sort_by(|a, b| a.name.cmp(b.name));

    let modules = modules_snapshot();
    let mod_docs: BTreeMap<&str, (&str, Option<Tier>)> = modules
        .iter()
        .filter(|module| module.visibility.is_user_facing())
        .map(|module| (module.module, (module.doc, module.tier)))
        .collect();

    let mut expected_stems: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    expected_stems.insert("_types".into());
    expected_stems.insert("index".into());
    expected_stems.insert("types".into());

    // Modules whose functions are all Internal still appear when the namespace
    // itself is user-facing and has documentation.
    let mut all_modules: BTreeSet<&str> = by_mod.keys().copied().collect();
    all_modules.extend(mod_docs.keys().copied());
    all_modules.retain(|module| {
        (module.starts_with("smelt.") || *module == "smelt")
            && (by_mod.get(module).is_some_and(|fns| !fns.is_empty())
                || mod_docs.get(module).is_some_and(|(doc, _)| !doc.is_empty()))
    });
    let type_index = TypeIndex::new(&classes, &aliases, &all_modules);
    for module in &all_modules {
        let fns = by_mod.get(module).map(Vec::as_slice).unwrap_or_default();
        let Some((mod_doc, declared_tier)) = mod_docs.get(module).copied() else {
            return Err(std::io::Error::other(format!(
                "Lua module `{module}` has functions but no public declaration"
            )));
        };
        if mod_doc.is_empty() {
            eprintln!("warning: module `{module}` has functions but no module doc; consider adding record_module_doc");
        }
        let tier = declared_tier
            .or_else(|| fns.first().map(|f| f.tier))
            .unwrap_or(Tier::Host);
        let file_stem = module_file_stem(module);
        expected_stems.insert(file_stem.clone());
        std::fs::write(
            stubs_dir.join(format!("{file_stem}.lua")),
            render_stub(module, fns, mod_doc, tier),
        )?;
        let mut page = render_markdown(module, fns, &type_index, mod_doc, tier);
        let types = render_types(&file_stem, &classes, &aliases, &type_index);
        if !types.is_empty() {
            page.push_str("## Types\n\n");
            page.push_str(&types);
        }
        std::fs::write(md_dir.join(format!("{file_stem}.md")), page)?;
    }

    clean_stale_files(&stubs_dir, "lua", &expected_stems)?;
    clean_stale_files(&md_dir, "md", &expected_stems)?;

    std::fs::write(
        stubs_dir.join("_types.lua"),
        render_types_stub(&classes, &aliases),
    )?;
    std::fs::write(
        md_dir.join("types.md"),
        render_shared_types(&classes, &aliases, &type_index),
    )?;

    std::fs::write(
        md_dir.join("index.md"),
        render_index(&all_modules, &by_mod, &mod_docs),
    )?;
    let nav_status = sync_nav(&nav, &all_modules)?;
    let public_status = sync_public_docs(&root)?;

    let total_fns: usize = by_mod.values().map(|v| v.len()).sum();
    println!(
        "wrote {} module(s) ({} function(s)), {} class(es), {} alias(es) to:",
        all_modules.len(),
        total_fns,
        classes.len(),
        aliases.len(),
    );
    println!("  {}", stubs_dir.display());
    println!("  {} (+ index.md, types.md)", md_dir.display());
    println!("nav.toml: {nav_status}");
    println!("public settings reference: {}", public_status.0);
    println!("public plugin inventory: {}", public_status.1);
    Ok(())
}

fn module_file_stem(module: &str) -> String {
    if module == "smelt" {
        "index_smelt".into()
    } else {
        module.trim_start_matches("smelt.").replace('.', "_")
    }
}

/// The page of the innermost namespace `name` belongs to, or the shared one.
fn type_page(name: &str, modules: &BTreeSet<&str>) -> String {
    let mut owner = name;
    while let Some((parent, _)) = owner.rsplit_once('.') {
        if parent != "smelt" && modules.contains(parent) {
            return module_file_stem(parent);
        }
        owner = parent;
    }
    "types".into()
}

fn local_name(module: &str) -> String {
    module
        .trim_start_matches("smelt.")
        .replace('.', "_")
        .to_string()
}

fn clean_sig(sig: &str) -> String {
    sig.replace("self: any, ", "").replace("self: any", "")
}

/// A signature as the reader calls it: `smelt.win.new(buf)` for a function,
/// `smelt.statusline: smelt.bar.Bar` for a value. A call too wide for the page
/// has one parameter per line.
fn call_sig(name: &str, sig: &str) -> String {
    let sig = clean_sig(sig);
    let Some(rest) = sig.strip_prefix("fun").filter(|rest| rest.starts_with('(')) else {
        return format!("{name}: {sig}");
    };
    if name.len() + rest.len() <= MAX_SIG_WIDTH {
        return format!("{name}{rest}");
    }
    let (params, returns) = split_params(rest);
    if params.is_empty() {
        return format!("{name}{rest}");
    }
    format!("{name}(\n  {}\n{returns}", params.join(",\n  "))
}

/// Split `(a: x, b: y): z` into its parameters and what follows them, `): z`.
fn split_params(call: &str) -> (Vec<&str>, &str) {
    let mut params = Vec::new();
    let mut depth = 0;
    let mut start = 1;
    for (i, c) in call.char_indices() {
        match c {
            '(' | '{' | '[' | '<' => depth += 1,
            ')' | '}' | ']' | '>' => depth -= 1,
            _ => {}
        }
        if depth == 0 || (depth == 1 && c == ',') {
            let param = call[start..i].trim();
            if !param.is_empty() {
                params.push(param);
            }
            start = i + 1;
        }
        if depth == 0 {
            return (params, &call[i..]);
        }
    }
    (Vec::new(), "")
}

fn strip_markdown_links(text: &str) -> String {
    // Turn `[foo](bar)` into `foo` for LuaCATS comments where links
    // are not clickable.
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('[') {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        if let Some(close_bracket) = rest.find("](") {
            let link_text = &rest[1..close_bracket];
            if let Some(close_paren) = rest.find(')') {
                out.push_str(link_text);
                rest = &rest[close_paren + 1..];
                continue;
            }
        }
        // Not a well-formed link; emit the '[' and continue.
        out.push('[');
        rest = &rest[1..];
    }
    out.push_str(rest);
    out
}

fn has_mixed_tiers(fns: &[&LuaFnMeta]) -> bool {
    fns.first()
        .is_some_and(|first| fns.iter().any(|f| f.tier != first.tier))
}

fn push_luacats_doc(out: &mut String, doc: &str) {
    for line in doc.lines() {
        out.push_str("---");
        if !line.is_empty() {
            out.push(' ');
            out.push_str(line);
        }
        out.push('\n');
    }
}

fn render_stub(module: &str, fns: &[&LuaFnMeta], mod_doc: &str, tier: Tier) -> String {
    let mut s = String::new();
    s.push_str("---@meta\n\n");
    s.push_str("-- Auto-generated by `cargo xtask gen-lua-docs`.\n");
    s.push_str("-- Do not edit by hand; update the `LuaMod::fn_` call in Rust instead.\n\n");
    if !mod_doc.is_empty() {
        push_luacats_doc(&mut s, mod_doc);
    }

    s.push_str(&format!("---@class {module}\n"));
    let local = if module == "smelt" {
        "smelt".into()
    } else {
        local_name(module)
    };
    s.push_str(&format!("local {local} = {{}}\n\n"));
    let mixed_tiers = has_mixed_tiers(fns);
    for f in fns {
        if f.name.starts_with("__") {
            continue; // skip metatable hooks
        }
        if mixed_tiers && f.tier != tier {
            s.push_str(&format!(
                "--- Tier: {} - {}\n",
                f.tier.label(),
                f.tier.description()
            ));
        }
        let plain_doc = strip_markdown_links(f.doc);
        push_luacats_doc(&mut s, &plain_doc);
        if f.live_only {
            push_luacats_doc(&mut s, &format!("Effect: {EFFECT_NOTE}"));
        }
        // Emit ---@see for cross-references that look like fully-qualified names.
        for line in plain_doc.lines() {
            if line.contains("smelt.") {
                for word in line.split_whitespace() {
                    let w = word.trim_matches(|c: char| c.is_ascii_punctuation());
                    if w.starts_with("smelt.")
                        && w.matches('.').count() >= 2
                        && w.chars()
                            .all(|c| c.is_alphanumeric() || c == '_' || c == '.')
                    {
                        s.push_str(&format!("---@see {w}\n"));
                    }
                }
            }
        }
        s.push_str(&format!("---@type {}\n", clean_sig(&f.sig)));
        s.push_str(&format!("{local}.{} = nil\n\n", f.name));
    }
    s.push_str(&format!("return {local}\n"));
    s
}

const EFFECT_NOTE: &str =
    "Call it from a hook or a callback. It raises in a module body, while the config loads.";

/// Columns of a code block at the width of the page.
const MAX_SIG_WIDTH: usize = 84;

const UI_ONLY_NOTE: &str = "**UI only:** It raises in headless mode.";

fn render_markdown(
    module: &str,
    fns: &[&LuaFnMeta],
    types: &TypeIndex,
    mod_doc: &str,
    tier: Tier,
) -> String {
    let mut s = String::new();
    let summary = first_sentence(mod_doc);
    let description = if summary.is_empty() {
        format!(
            "Lua API reference for {module} in smelt, the Lua-scriptable terminal coding agent."
        )
    } else {
        format!("{summary} Lua API reference for {module} in smelt, the Lua-scriptable terminal coding agent.")
    };
    s.push_str(&front_matter(
        &format!("{module}: Lua API reference"),
        &description,
    ));
    s.push_str(&format!("# `{module}`\n\n"));
    s.push_str(
        "<!-- Auto-generated by `cargo xtask gen-lua-docs`. \
Do not edit by hand. -->\n\n",
    );
    let mixed_tiers = has_mixed_tiers(fns);
    if !mixed_tiers && tier == Tier::UiHost {
        s.push_str("**UI only:** Everything here raises in headless mode.\n\n");
    }
    if !mod_doc.is_empty() {
        s.push_str(mod_doc);
        s.push_str("\n\n");
    }
    for f in fns {
        if f.name.starts_with("__") {
            continue; // skip metatable hooks
        }
        s.push_str(&format!("## `{module}.{}`\n\n", f.name));
        s.push_str("```lua\n");
        s.push_str(&call_sig(&format!("{module}.{}", f.name), &f.sig));
        s.push('\n');
        s.push_str("```\n\n");
        let referenced = types.linkify_signature(&clean_sig(&f.sig));
        s.push_str(f.doc);
        s.push_str("\n\n");
        if mixed_tiers && f.tier == Tier::UiHost {
            s.push_str(&format!("{UI_ONLY_NOTE}\n\n"));
        }
        if f.live_only {
            s.push_str(&format!("**Effect:** {EFFECT_NOTE}\n\n"));
        }
        if !referenced.is_empty() {
            s.push_str("Types: ");
            s.push_str(&referenced.join(", "));
            s.push_str("\n\n");
        }
    }
    s
}

fn render_index(
    all_modules: &BTreeSet<&str>,
    by_mod: &BTreeMap<&str, Vec<&LuaFnMeta>>,
    mod_docs: &BTreeMap<&str, (&str, Option<Tier>)>,
) -> String {
    let mut s = String::new();
    s.push_str(&front_matter(
        "Lua API reference",
        "Reference for every namespace of the smelt Lua API: commands, keymaps, events, tools, UI, providers and more, for scripting the terminal coding agent.",
    ));
    s.push_str("# Lua API\n\n");
    s.push_str(
        "<!-- Auto-generated by `cargo xtask gen-lua-docs`. \
Do not edit by hand. -->\n\n",
    );
    s.push_str(
        "Everything a config or plugin can call, under the global `smelt` table. New to it? \
Start with [Plugins](../../extend/index.md). For completions in your editor, see \
[Editor setup](../../extend/index.md#editor-setup).\n\n",
    );
    s.push_str("- **UI only** needs the terminal UI and raises in headless mode.\n");
    s.push_str("- **Effect** raises while the config loads: call it from a hook or a callback.\n");
    s.push_str("- **Types** are at the end of their namespace's page. [Shared types](types.md) belong to none.\n\n");

    for (group, modules) in api_groups(all_modules) {
        s.push_str(&format!("## {group}\n\n"));
        for module in modules {
            let fns = by_mod.get(module).map(Vec::as_slice).unwrap_or_default();
            let stem = module_file_stem(module);
            let (doc, declared_tier) = mod_docs.get(module).copied().unwrap_or(("", None));
            let ui_note = if has_mixed_tiers(fns) {
                " (some UI only)"
            } else if declared_tier
                .or_else(|| fns.first().map(|f| f.tier))
                .unwrap_or(Tier::Host)
                == Tier::UiHost
            {
                " (UI only)"
            } else {
                ""
            };
            let summary = first_sentence(doc);
            let summary = if summary.is_empty() {
                format!("{} function(s).", fns.len())
            } else {
                summary
            };
            s.push_str(&format!("- [`{module}`]({stem}.md){ui_note}: {summary}\n"));
        }
        s.push('\n');
    }
    s
}

fn render_types_stub(classes: &[LuaClassDecl], aliases: &[LuaAliasDecl]) -> String {
    let mut s = String::new();
    s.push_str("---@meta\n\n");
    s.push_str("-- Auto-generated by `cargo xtask gen-lua-docs`.\n");
    s.push_str("-- Do not edit by hand; update the `#[derive(LuaOpts)]` / `#[derive(LuaAlias)]` site in Rust, or the `---@class` / `---@alias` block in the matching bundled Lua module.\n\n");
    for c in classes {
        if !c.doc.is_empty() {
            push_luacats_doc(&mut s, c.doc);
        }

        s.push_str(&format!("---@class {}\n", c.name));
        for f in &c.fields {
            let field_doc = f.doc;
            // `[string]` marks an index signature (rest-key capture);
            // LuaCATS spells it `---@field [string] V` (no `?` suffix on
            // the name - the index is always optional by definition).
            if f.name == "[string]" {
                if field_doc.is_empty() {
                    s.push_str(&format!("---@field [string] {}\n", f.ty));
                } else {
                    s.push_str(&format!("---@field [string] {} {field_doc}\n", f.ty));
                }
                continue;
            }
            let opt = if f.optional { "?" } else { "" };
            if field_doc.is_empty() {
                s.push_str(&format!("---@field {}{opt} {}\n", f.name, f.ty));
            } else {
                s.push_str(&format!("---@field {}{opt} {} {field_doc}\n", f.name, f.ty));
            }
        }
        s.push('\n');
    }
    for a in aliases {
        if !a.doc.is_empty() {
            push_luacats_doc(&mut s, a.doc);
        }

        let mut parts: Vec<String> = a.variants.iter().map(|v| format!("\"{v}\"")).collect();
        if a.open {
            // Open aliases admit any string at runtime; the literal
            // list is just an autocomplete hint. LuaLS treats `string`
            // as a superset and still suggests the literals.
            parts.insert(0, "string".into());
        }
        s.push_str(&format!("---@alias {} {}\n\n", a.name, parts.join("|")));
    }
    s
}

/// The types documented on `page`: classes, then aliases.
fn render_types(
    page: &str,
    classes: &[LuaClassDecl],
    aliases: &[LuaAliasDecl],
    types: &TypeIndex,
) -> String {
    let mut s = String::new();
    for c in classes.iter().filter(|c| types.pages[c.name] == page) {
        s.push_str(&format!("### `{}`\n\n", c.name));

        if !c.doc.is_empty() {
            s.push_str(c.doc);
            s.push_str("\n\n");
        }
        s.push_str("| Field | Type | Required | Description |\n");
        s.push_str("| --- | --- | --- | --- |\n");
        for f in &c.fields {
            let req = if f.optional { "" } else { "yes" };
            s.push_str(&format!(
                "| `{}` | {} | {} | {} |\n",
                f.name,
                types.linkify_type(&f.ty),
                req,
                f.doc
            ));
        }
        s.push('\n');
    }
    for a in aliases.iter().filter(|a| types.pages[a.name] == page) {
        s.push_str(&format!("### `{}`\n\n", a.name));

        if !a.doc.is_empty() {
            s.push_str(a.doc);
            s.push_str("\n\n");
        }
        let names = a
            .variants
            .iter()
            .map(|v| format!("`\"{v}\"`"))
            .collect::<Vec<_>>()
            .join(", ");
        if a.open {
            s.push_str(&format!("Any string. Well-known names: {names}.\n\n"));
        } else {
            s.push_str(&format!("One of {names}.\n\n"));
        }
    }
    s
}

fn render_shared_types(
    classes: &[LuaClassDecl],
    aliases: &[LuaAliasDecl],
    types: &TypeIndex,
) -> String {
    let mut s = String::new();
    s.push_str(&front_matter(
        "Shared Lua API types",
        "Types that several namespaces of the smelt Lua API share, with their fields and allowed values.",
    ));
    s.push_str("# Shared types\n\n");
    s.push_str(
        "<!-- Auto-generated by `cargo xtask gen-lua-docs`. \
Do not edit by hand. -->\n\n",
    );
    s.push_str(
        "Types that several namespaces use. Every other type is at the end of its namespace's page.\n\n",
    );
    s.push_str(&render_types("types", classes, aliases, types).replace("### ", "## "));
    s
}

const NAV_BEGIN: &str = "# >>> LUA API NAV (auto-generated by gen-lua-docs)";
const NAV_END: &str = "# <<< LUA API NAV";

const PUBLIC_SETTINGS_BEGIN: &str = "<!-- SETTINGS_REFERENCE_BEGIN -->";
const PUBLIC_SETTINGS_END: &str = "<!-- SETTINGS_REFERENCE_END -->";
const PUBLIC_PLUGINS_BEGIN: &str = "<!-- BUNDLED_PLUGINS_BEGIN -->";
const PUBLIC_PLUGINS_END: &str = "<!-- BUNDLED_PLUGINS_END -->";

/// Sidebar and index grouping for Lua API namespaces. A namespace missing here
/// is listed under [`API_FALLBACK_GROUP`] so new modules always appear.
const API_GROUPS: &[(&str, &[&str])] = &[
    (
        "Core",
        &[
            "smelt",
            "smelt.builtins",
            "smelt.cli",
            "smelt.cmd",
            "smelt.events",
            "smelt.keymap",
            "smelt.reg",
            "smelt.settings",
            "smelt.signal",
            "smelt.state",
            "smelt.task",
            "smelt.timer",
            "smelt.work",
        ],
    ),
    (
        "Agent and session",
        &[
            "smelt.agent",
            "smelt.auth",
            "smelt.engine",
            "smelt.lsp",
            "smelt.mcp",
            "smelt.messages",
            "smelt.mode",
            "smelt.model",
            "smelt.peers",
            "smelt.permissions",
            "smelt.provider",
            "smelt.reasoning",
            "smelt.sandbox",
            "smelt.session",
            "smelt.sessions",
            "smelt.skills",
            "smelt.tips",
            "smelt.tools",
            "smelt.trust",
            "smelt.workspace",
            "smelt.worktree",
        ],
    ),
    (
        "User interface",
        &[
            "smelt.banner",
            "smelt.bar",
            "smelt.buf",
            "smelt.clipboard",
            "smelt.confirm",
            "smelt.dialog",
            "smelt.input",
            "smelt.layout",
            "smelt.notify",
            "smelt.overlay",
            "smelt.paint",
            "smelt.picker",
            "smelt.program",
            "smelt.prompt",
            "smelt.prompt.history",
            "smelt.style",
            "smelt.terminal",
            "smelt.theme",
            "smelt.ui",
            "smelt.vim",
            "smelt.win",
        ],
    ),
    (
        "Transcript and documents",
        &[
            "smelt.diff",
            "smelt.document",
            "smelt.transcript",
            "smelt.transcript.groups",
        ],
    ),
    (
        "Files and system",
        &[
            "smelt.files",
            "smelt.fs",
            "smelt.git",
            "smelt.http",
            "smelt.os",
            "smelt.path",
            "smelt.process",
            "smelt.rpc",
            "smelt.shell",
            "smelt.sqlite",
        ],
    ),
    (
        "Utilities",
        &[
            "smelt.build",
            "smelt.frontend",
            "smelt.fuzzy",
            "smelt.html",
            "smelt.image",
            "smelt.json",
            "smelt.list",
            "smelt.log",
            "smelt.perf",
            "smelt.text",
            "smelt.time",
        ],
    ),
];
const API_FALLBACK_GROUP: &str = "Other";

/// Partition `all_modules` into [`API_GROUPS`] order, each group sorted by name.
fn api_groups<'a>(all_modules: &BTreeSet<&'a str>) -> Vec<(&'static str, Vec<&'a str>)> {
    let mut groups: Vec<(&'static str, Vec<&'a str>)> = API_GROUPS
        .iter()
        .map(|(name, members)| {
            let modules = all_modules
                .iter()
                .copied()
                .filter(|module| members.contains(module))
                .collect();
            (*name, modules)
        })
        .collect();
    let other: Vec<&str> = all_modules
        .iter()
        .copied()
        .filter(|module| {
            !API_GROUPS
                .iter()
                .any(|(_, members)| members.contains(module))
        })
        .collect();
    for module in &other {
        eprintln!(
            "warning: `{module}` is not in API_GROUPS; listing it under {API_FALLBACK_GROUP}"
        );
    }
    groups.push((API_FALLBACK_GROUP, other));
    groups.retain(|(_, modules)| !modules.is_empty());
    groups
}

fn render_nav(all_modules: &BTreeSet<&str>) -> String {
    let mut block = String::new();
    block.push_str(NAV_BEGIN);
    block.push('\n');
    for (group, modules) in api_groups(all_modules) {
        block.push_str(&format!("    {{ \"{group}\" = [\n"));
        for module in modules {
            let stem = module_file_stem(module);
            block.push_str(&format!(
                "      {{ \"`{module}`\" = \"reference/api/{stem}.md\" }},\n"
            ));
        }
        block.push_str("    ]},\n");
    }
    block.push_str("    { \"Shared types\" = \"reference/api/types.md\" },\n");
    block.push_str("    ");
    block.push_str(NAV_END);
    block
}

fn sync_nav(nav: &Path, all_modules: &BTreeSet<&str>) -> std::io::Result<&'static str> {
    let Ok(existing) = std::fs::read_to_string(nav) else {
        return Ok("skipped (nav.toml not found)");
    };
    let Some(begin) = existing.find(NAV_BEGIN) else {
        return Ok("skipped (no `# >>> LUA API NAV` marker)");
    };
    let Some(end) = existing[begin..].find(NAV_END) else {
        return Ok("skipped (no `# <<< LUA API NAV` closing marker)");
    };
    let end_abs = begin + end + NAV_END.len();

    let block = render_nav(all_modules);

    let mut out = String::with_capacity(existing.len());
    out.push_str(&existing[..begin]);
    out.push_str(&block);
    out.push_str(&existing[end_abs..]);

    if out == existing {
        Ok("up-to-date")
    } else {
        std::fs::write(nav, out)?;
        Ok("updated")
    }
}

fn sync_public_docs(root: &Path) -> std::io::Result<(&'static str, &'static str)> {
    let settings = sync_generated_region(
        &root.join("docs/docs/customize/settings.md"),
        PUBLIC_SETTINGS_BEGIN,
        PUBLIC_SETTINGS_END,
        &render_settings(),
    )?;
    let plugins = sync_generated_region(
        &root.join("docs/docs/extend/bundled-plugins.md"),
        PUBLIC_PLUGINS_BEGIN,
        PUBLIC_PLUGINS_END,
        &render_plugins(root),
    )?;
    Ok((settings, plugins))
}

fn sync_generated_region(
    path: &Path,
    begin: &str,
    end: &str,
    body: &str,
) -> std::io::Result<&'static str> {
    let Ok(existing) = std::fs::read_to_string(path) else {
        return Ok("skipped (file not found)");
    };
    let Some(out) = replace_region(&existing, begin, end, body) else {
        return Ok("skipped (markers not found)");
    };
    if out == existing {
        Ok("up-to-date")
    } else {
        std::fs::write(path, out)?;
        Ok("updated")
    }
}

/// Replace the content between `begin` and `end` markers (both kept) with
/// `body`, prefixed with the "auto-generated, do not edit" banner. Returns
/// `None` if either marker is missing.
fn replace_region(src: &str, begin: &str, end: &str, body: &str) -> Option<String> {
    let begin_pos = src.find(begin)?;
    let end_rel = src[begin_pos..].find(end)?;
    let end_pos = begin_pos + end_rel + end.len();

    let mut block = String::new();
    block.push_str(begin);
    block.push_str("\n<!-- This region is auto-generated by `cargo xtask gen-lua-docs`. Do not edit by hand. -->\n\n");
    block.push_str(body);
    block.push_str(end);

    let mut out = String::with_capacity(src.len() + block.len());
    out.push_str(&src[..begin_pos]);
    out.push_str(&block);
    out.push_str(&src[end_pos..]);
    Some(out)
}

/// Render the Settings region: every `smelt.settings.<key>` slot with
/// type, default value, and a one-line description, all derived from the
/// canonical [`smelt_core::config::SETTINGS`] schema.
fn render_settings() -> String {
    use smelt_core::config::{ResolvedSettings, SettingKind, SettingValue, SETTINGS};

    let defaults = ResolvedSettings::default();

    let mut s = String::new();
    s.push_str("| Key | Type | Default | Description |\n");
    s.push_str("| --- | --- | --- | --- |\n");
    for decl in SETTINGS {
        let ty = match decl.kind {
            SettingKind::Bool => "boolean".to_string(),
            SettingKind::Number => "number".to_string(),
            SettingKind::String => match decl.choices {
                Some(cs) => cs
                    .iter()
                    .map(|c| format!("`\"{c}\"`"))
                    .collect::<Vec<_>>()
                    .join(" \\| "),
                None => "string".to_string(),
            },
        };
        let default = match (decl.read)(&defaults) {
            SettingValue::Bool(b) => format!("`{b}`"),
            SettingValue::Number(n) => format!("`{n}`"),
            SettingValue::String(s) => format!("`\"{s}\"`"),
        };
        let doc_md = decl.doc.split_whitespace().collect::<Vec<_>>().join(" ");
        let ty_cell = if matches!(decl.kind, SettingKind::String) {
            ty // already markdown (backticked choices joined with `\|`)
        } else {
            format!("`{ty}`")
        };
        s.push_str(&format!(
            "| `{key}` | {ty_cell} | {default} | {doc_md} |\n",
            key = decl.key
        ));
    }
    s.push('\n');
    s
}

/// Render the Bundled plugins region: two tables (autoloaded vs opt-in)
/// derived from a filesystem scan of `runtime/lua/smelt/plugins/` plus
/// the [`smelt_core::lua::OPTIONAL_PLUGINS`] const that gates which
/// modules are auto-required at startup. Each row's summary is the first
/// contiguous comment block at the top of the plugin file.
fn render_plugins(root: &Path) -> String {
    use smelt_core::lua::OPTIONAL_PLUGINS;

    let plugins_dir = root.join("runtime/lua/smelt/plugins");
    let opt_in: std::collections::HashSet<&str> = OPTIONAL_PLUGINS
        .iter()
        .map(|n| n.trim_start_matches("smelt.plugins."))
        .collect();

    let mut entries: Vec<(String, String)> = Vec::new();
    if let Ok(read) = std::fs::read_dir(&plugins_dir) {
        for ent in read.flatten() {
            let path = ent.path();
            if path.extension().and_then(|s| s.to_str()) != Some("lua") {
                continue;
            }
            let stem = match path.file_stem().and_then(|s| s.to_str()) {
                Some(s) => s.to_string(),
                None => continue,
            };
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            let summary = leading_comment_summary(&text);
            entries.push((stem, summary));
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let (auto, optional): (Vec<_>, Vec<_>) = entries
        .into_iter()
        .partition(|(stem, _)| !opt_in.contains(stem.as_str()));

    let mut s = String::new();
    s.push_str("## On by default\n\n");
    s.push_str("To turn one off, add `smelt.builtins.disable({ plugins = { \"<name>\" } })` to `early.lua`.\n\n");
    if auto.is_empty() {
        s.push_str("_(none)_\n\n");
    } else {
        s.push_str("| Plugin | Summary |\n| --- | --- |\n");
        for (stem, summary) in &auto {
            s.push_str(&format!("| `smelt.plugins.{stem}` | {summary} |\n"));
        }
        s.push('\n');
    }

    s.push_str("## Opt-in\n\n");
    s.push_str("To turn one on, add `require(\"smelt.plugins.<name>\")` to `init.lua`.\n\n");
    if optional.is_empty() {
        s.push_str("_(none)_\n\n");
    } else {
        s.push_str("| Plugin | Summary |\n| --- | --- |\n");
        for (stem, summary) in &optional {
            s.push_str(&format!("| `smelt.plugins.{stem}` | {summary} |\n"));
        }
        s.push('\n');
    }
    s
}

/// Return the first contiguous `--`-prefixed comment block at the top of
/// a Lua file, collapsed to a single line. Stops at the first blank or
/// non-comment line.
fn leading_comment_summary(text: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    for raw in text.lines() {
        let trimmed = raw.trim_start();
        if let Some(rest) = trimmed.strip_prefix("--") {
            let body = rest.strip_prefix(' ').unwrap_or(rest);
            if body.trim().is_empty() {
                break;
            }
            lines.push(body.trim().to_string());
        } else {
            break;
        }
    }
    let joined = lines.join(" ");
    first_sentence(&joined)
}

/// YAML front matter carrying the page `<title>` and meta description.
/// Values are emitted as double-quoted scalars so backticks and colons
/// in summaries stay literal.
fn front_matter(title: &str, description: &str) -> String {
    let quote = |v: &str| format!("\"{}\"", v.replace('\\', "\\\\").replace('"', "\\\""));
    format!(
        "---\ntitle: {}\ndescription: {}\n---\n\n",
        quote(title),
        quote(description)
    )
}

/// Compress a multi-line doc string down to a single short summary
/// suitable for a bullet point. Takes the first sentence (terminator
/// followed by space + uppercase, to avoid cutting mid-`e.g.`) of the
/// first non-empty paragraph and collapses internal whitespace.
fn first_sentence(doc: &str) -> String {
    let para = doc
        .split("\n\n")
        .map(str::trim)
        .find(|p| !p.is_empty())
        .unwrap_or("");
    let flat: String = para.split_whitespace().collect::<Vec<_>>().join(" ");
    let bytes = flat.as_bytes();
    let mut end = flat.len();
    let mut i = 0;
    while i + 2 < bytes.len() {
        let c = bytes[i];
        let next = bytes[i + 1];
        let after = bytes[i + 2];
        if (c == b'.' || c == b'!' || c == b'?')
            && next == b' '
            && (after.is_ascii_uppercase() || after == b'`')
        {
            end = i + 1;
            break;
        }
        i += 1;
    }
    flat[..end].to_string()
}

fn clean_stale_files(
    dir: &Path,
    ext: &str,
    expected: &std::collections::BTreeSet<String>,
) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some(ext) {
            continue;
        }
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        if !expected.contains(&stem) {
            eprintln!("removing stale file: {}", path.display());
            std::fs::remove_file(&path)?;
        }
    }
    Ok(())
}

/// Artifacts harvested from one bundled Lua chunk. Every doc surface
/// the renderer knows about - functions, opts classes, string-literal
/// aliases - is parsed in a single pass so adding a new bundled module
/// is "drop the file into a bootstrap chunk" with no Rust ceremony.
/// `warnings` carries human-readable diagnostics for malformed LuaCATS
/// blocks (bad fields, dangling `@field` outside a class, …) so the
/// caller can surface them at gen time instead of silently dropping
/// the bad annotation.
#[derive(Default)]
struct BundledItems {
    fns: Vec<LuaFnMeta>,
    classes: Vec<LuaClassDecl>,
    aliases: Vec<LuaAliasDecl>,
    warnings: Vec<String>,
}

/// A function documented as Host has to exist without a terminal UI. The other
/// way round is fine: a UiHost function may exist everywhere and raise.
fn check_tiers<'a>(
    fns: impl Iterator<Item = &'a LuaFnMeta>,
    ui_only: &[String],
) -> std::io::Result<()> {
    let wrong: Vec<_> = fns
        .filter(|f| f.tier == Tier::Host)
        .map(|f| format!("{}.{}", f.module, f.name))
        .filter(|path| {
            ui_only
                .iter()
                .any(|name| name.trim_end_matches("()") == path)
        })
        .map(|path| format!("{path} is documented Host, but headless runs lack it"))
        .collect();
    if wrong.is_empty() {
        return Ok(());
    }
    Err(std::io::Error::other(wrong.join("\n")))
}

fn validate_bundled_host_availability(
    chunk: &smelt_core::lua::runtime::BootstrapChunk,
    items: &BundledItems,
) -> std::io::Result<()> {
    if chunk.loads_in_host() {
        return Ok(());
    }
    let Some(function) = items
        .fns
        .iter()
        .find(|function| function.tier == Tier::Host)
    else {
        return Ok(());
    };
    Err(std::io::Error::other(format!(
        "bundled Host function `{}.{}` is declared in `{}`, which headless startup does not load",
        function.module, function.name, chunk.path
    )))
}

/// Parse a top-level Lua function declaration for documentation extraction.
/// The final value records whether the declaration belongs to the private
/// `__smelt_internal` capability tree.
fn parse_lua_fn_decl(line: &str) -> Option<(String, String, bool)> {
    fn canonical_name(name: &str) -> Option<(String, bool)> {
        if name.starts_with("smelt.") {
            Some((name.to_string(), false))
        } else {
            name.strip_prefix("__smelt_internal.")
                .map(|name| (format!("smelt.{name}"), true))
        }
    }

    let line = line.trim_start();
    if let Some(rest) = line.strip_prefix("function ") {
        let paren = rest.find('(')?;
        let (name, internal) = canonical_name(rest[..paren].trim())?;
        let close = rest.rfind(')')?;
        if close <= paren {
            return None;
        }
        return Some((name, rest[paren + 1..close].trim().to_string(), internal));
    }
    let eq = line.find('=')?;
    let (name, internal) = canonical_name(line[..eq].trim())?;
    let rhs = line[eq + 1..].trim_start();
    let after_fn = rhs.strip_prefix("function")?;
    if !after_fn.starts_with('(') {
        return None;
    }
    let close = after_fn.rfind(')')?;
    Some((name, after_fn[1..close].trim().to_string(), internal))
}

/// `smelt.X.Y = <expr>`: a documented value, such as a handle or an object,
/// when a `---@type` directive precedes it.
fn parse_lua_value_decl(line: &str) -> Option<String> {
    let (name, rhs) = line.trim_start().split_once('=')?;
    let name = name.trim();
    if !name.starts_with("smelt.") || rhs.starts_with('=') {
        return None;
    }
    name.chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
        .then(|| name.to_string())
}

/// Walk a bundled Lua file once and emit every doc-bearing surface in
/// it. Recognises four styles of annotation:
///
///   * `function smelt.X.Y(args)` / `smelt.X.Y = function(args)` →
///     [`LuaFnMeta`]. Doc lines are the contiguous `--` or `---` block
///     immediately above. A trailing `---@type fun(...): T` directive
///     overrides the inferred signature; otherwise we fall back to
///     `fun(<args>: any...): any`.
///   * `---@class smelt.X.Y` followed by zero or more `---@field …`
///     lines → [`LuaClassDecl`]. The preceding `---` doc lines become
///     the class doc.
///   * `---@alias smelt.X.Y T|"a"|"b"` → [`LuaAliasDecl`]. Bare
///     `string` as the first member marks an open alias; the remaining
///     `"literal"` members become the well-known names.
///   * `smelt.X.Y = <expr>` after a `---@type T` directive → a documented
///     value of type `T`, such as a window handle or a bar.
///
/// Names starting with `_` default to Internal and are excluded from user docs;
fn parse_bundled_lua(content: &str, tier: Tier) -> BundledItems {
    let mut out = BundledItems::default();
    let mut doc_buf: Vec<String> = Vec::new();
    let mut sig_override: Option<String> = None;
    let mut visibility: Option<ApiVisibility> = None;
    let mut tier_override: Option<Tier> = None;
    let mut active_class: Option<LuaClassDecl> = None;

    let flush_doc = |doc_buf: &[String]| -> String {
        doc_buf
            .iter()
            .map(|s| s.trim_end().to_string())
            .collect::<Vec<_>>()
            .join("\n")
    };

    for (lineno0, raw) in content.lines().enumerate() {
        let lineno = lineno0 + 1;
        let trimmed = raw.trim_start();

        // LuaCATS directives (`---@...`) must be checked before generic doc
        // lines so declaration metadata does not become literal prose.
        if let Some(directive) = Directive::parse(trimmed) {
            match directive {
                Directive::Class { name, .. } => {
                    if !name.starts_with("smelt.") {
                        out.warnings.push(format!(
                            "line {lineno}: `---@class {name}` ignored (must start with `smelt.`)"
                        ));
                    } else {
                        out.classes.extend(active_class.take());
                        active_class = Some(LuaClassDecl {
                            name: leak(name),
                            doc: leak(flush_doc(&doc_buf)),
                            visibility: visibility
                                .take()
                                .unwrap_or_else(|| visibility_for_type(name)),
                            fields: Vec::new(),
                        });
                        doc_buf.clear();
                        sig_override = None;
                        tier_override = None;
                    }
                }
                Directive::Field(Some(field)) => match &mut active_class {
                    Some(_) if field.private => {}
                    Some(class) => class.fields.push(LuaClassField {
                        name: leak(field.name),
                        ty: field.ty.to_owned(),
                        optional: field.optional,
                        doc: leak(field.doc),
                    }),
                    None => out.warnings.push(format!(
                        "line {lineno}: `---@field` outside any `---@class` block - dropped"
                    )),
                },
                Directive::Field(None) => {
                    out.warnings.push(format!(
                        "line {lineno}: malformed `---@field` (expected `name[?] type [description]`)"
                    ));
                }
                Directive::Alias { name, ty } if name.starts_with("smelt.") => {
                    out.classes.extend(active_class.take());
                    let members = smelt_lua_cats::union(ty);
                    out.aliases.push(LuaAliasDecl {
                        name: leak(name),
                        doc: leak(flush_doc(&doc_buf)),
                        visibility: visibility
                            .take()
                            .unwrap_or_else(|| visibility_for_type(name)),
                        variants: members
                            .iter()
                            .filter_map(|ty| smelt_lua_cats::literal(ty))
                            .map(leak)
                            .collect(),
                        open: members.contains(&"string"),
                    });
                    doc_buf.clear();
                    sig_override = None;
                    tier_override = None;
                }
                Directive::Alias { name, .. } => {
                    out.warnings.push(format!(
                        "line {lineno}: `---@alias {name}` ignored (must start with `smelt.`)"
                    ));
                }
                Directive::Type(sig) => sig_override = Some(sig.to_owned()),
                Directive::Other {
                    keyword: "internal",
                    ..
                } => visibility = Some(ApiVisibility::Internal),
                Directive::Other {
                    keyword: "tier",
                    body,
                } => {
                    tier_override = Tier::from_annotation(body);
                    if tier_override.is_none() {
                        out.warnings
                            .push(format!("line {lineno}: unknown `---@tier` value"));
                    }
                }
                Directive::Other { .. } => {}
            }
            continue;
        }
        if active_class.is_some() && !trimmed.is_empty() && !trimmed.starts_with("---@field") {
            out.classes.extend(active_class.take());
        }

        if let Some(rest) = trimmed.strip_prefix("---") {
            let text = rest.strip_prefix(' ').unwrap_or(rest);
            doc_buf.push(text.to_string());
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("--") {
            let text = rest.strip_prefix(' ').unwrap_or(rest);
            doc_buf.push(text.to_string());
            continue;
        }
        if let Some((full_name, args, internal)) = parse_lua_fn_decl(raw) {
            let Some((module, name)) = split_module_and_name(&full_name) else {
                doc_buf.clear();
                sig_override = None;
                visibility = None;
                tier_override = None;
                continue;
            };
            let declared_visibility = visibility.take();
            let item_visibility = if internal || name.starts_with('_') {
                ApiVisibility::Internal
            } else {
                declared_visibility.unwrap_or_else(|| visibility_for_type(&full_name))
            };
            let doc = flush_doc(&doc_buf);
            let sig = sig_override.clone().unwrap_or_else(|| default_sig(&args));
            out.fns.push(LuaFnMeta {
                module: leak(module),
                name: leak(name),
                doc: leak(doc),
                sig,
                tier: tier_override.take().unwrap_or(tier),
                visibility: item_visibility,
                live_only: false,
            });
            doc_buf.clear();
            sig_override = None;
            continue;
        }
        if let Some(full_name) = parse_lua_value_decl(raw).filter(|_| sig_override.is_some()) {
            let sig = sig_override.take().unwrap_or_default();
            if let Some((module, name)) = split_module_and_name(&full_name) {
                let item_visibility = visibility
                    .take()
                    .unwrap_or_else(|| visibility_for_type(&full_name));
                out.fns.push(LuaFnMeta {
                    module: leak(module),
                    name: leak(name),
                    doc: leak(flush_doc(&doc_buf)),
                    sig,
                    tier: tier_override.take().unwrap_or(tier),
                    visibility: item_visibility,
                    live_only: false,
                });
            }
            doc_buf.clear();
            continue;
        }
        if !trimmed.is_empty() {
            doc_buf.clear();
            sig_override = None;
            visibility = None;
            tier_override = None;
        }
    }

    out.classes.extend(active_class.take());

    out
}

/// Promote an owned `String` to `&'static str` for the doc registry's
/// borrow contract. The whole gen-lua-docs run is short-lived (≪1s),
/// so leaking the handful of bundled-Lua-derived names + docs is
/// cheaper than threading lifetimes through every render call.
fn leak(s: impl Into<String>) -> &'static str {
    Box::leak(s.into().into_boxed_str())
}

fn split_module_and_name(full: &str) -> Option<(String, String)> {
    let idx = full.rfind('.')?;
    let module = full[..idx].to_string();
    let name = full[idx + 1..].to_string();
    if name.is_empty() {
        return None;
    }
    Some((module, name))
}

fn default_sig(args: &str) -> String {
    let typed = args
        .split(',')
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .map(|p| format!("{p}: any"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("fun({typed}): any")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_function_tier_annotations_override_the_bootstrap_group() {
        let items = parse_bundled_lua(
            r#"
            ---@internal
            ---@tier ui_host
            function smelt.test.live_action() end

            ---@internal
            ---@tier host
            function smelt.test.declaration() end
            "#,
            Tier::Host,
        );

        assert!(items.warnings.is_empty(), "{:?}", items.warnings);
        assert_eq!(items.fns.len(), 2);
        assert_eq!(items.fns[0].tier, Tier::UiHost);
        assert_eq!(items.fns[1].tier, Tier::Host);
    }

    #[test]
    fn typed_assignments_document_values() {
        smelt_core::lua::doc::record_module_doc("smelt", "", ApiVisibility::Public);
        let items = parse_bundled_lua(
            r#"
            --- The bar at the bottom.
            ---@type smelt.bar.Bar
            smelt.statusline = bar.new({ name = "smelt.statusline" })

            smelt.untyped = {}
            "#,
            Tier::UiHost,
        );

        assert!(items.warnings.is_empty(), "{:?}", items.warnings);
        assert_eq!(items.fns.len(), 1);
        assert_eq!(items.fns[0].module, "smelt");
        assert_eq!(items.fns[0].name, "statusline");
        assert_eq!(items.fns[0].visibility, ApiVisibility::Public);
        assert_eq!(items.fns[0].sig, "smelt.bar.Bar");
        assert_eq!(items.fns[0].doc, "The bar at the bottom.");
    }

    #[test]
    fn luacats_doc_comments_do_not_add_trailing_whitespace() {
        let mut output = String::new();
        push_luacats_doc(&mut output, "first line\n\nlast line");
        assert_eq!(output, "--- first line\n---\n--- last line\n");
    }

    #[test]
    fn private_capability_functions_are_always_internal() {
        let items = parse_bundled_lua(
            r#"
            function __smelt_internal.picker.open_prompt(opts) end
            "#,
            Tier::UiHost,
        );

        assert!(items.warnings.is_empty(), "{:?}", items.warnings);
        assert_eq!(items.fns.len(), 1);
        assert_eq!(items.fns[0].module, "smelt.picker");
        assert_eq!(items.fns[0].name, "open_prompt");
        assert_eq!(items.fns[0].visibility, ApiVisibility::Internal);
    }

    #[test]
    fn bundled_host_functions_must_be_loaded_by_headless_startup() {
        let items = parse_bundled_lua(
            r#"
            ---@internal
            ---@tier host
            function smelt.test.declaration() end
            "#,
            Tier::UiHost,
        );

        let dialog = smelt_core::lua::runtime::BOOTSTRAP_CHUNKS
            .iter()
            .find(|chunk| chunk.path == "dialog.lua")
            .unwrap();
        let error = validate_bundled_host_availability(dialog, &items).unwrap_err();
        assert_eq!(
            error.to_string(),
            "bundled Host function `smelt.test.declaration` is declared in `dialog.lua`, which headless startup does not load"
        );
        let extend = smelt_core::lua::runtime::BOOTSTRAP_CHUNKS
            .iter()
            .find(|chunk| chunk.path == "bootstrap/extend.lua")
            .unwrap();
        validate_bundled_host_availability(extend, &items)
            .expect("Host bootstrap files are available headlessly");
    }

    #[test]
    fn types_live_on_the_page_of_their_innermost_namespace() {
        let modules = BTreeSet::from(["smelt", "smelt.transcript", "smelt.transcript.groups"]);
        assert_eq!(type_page("smelt.transcript.Block", &modules), "transcript");
        assert_eq!(
            type_page("smelt.transcript.groups.Spec", &modules),
            "transcript_groups"
        );
        assert_eq!(type_page("smelt.Reg", &modules), "types");
    }

    #[test]
    fn signatures_read_as_calls() {
        assert_eq!(
            call_sig("smelt.spawn", "fun(handler: fun()): smelt.Reg"),
            "smelt.spawn(handler: fun()): smelt.Reg"
        );
        assert_eq!(
            call_sig("smelt.statusline", "smelt.bar.Bar"),
            "smelt.statusline: smelt.bar.Bar"
        );
        assert_eq!(
            call_sig(
                "smelt.tools.wrap_everything",
                "fun(name: string, wrap: fun(next: function, call: table<string, any>): any, opts: table?): smelt.Reg"
            ),
            "smelt.tools.wrap_everything(\n  name: string,\n  wrap: fun(next: function, call: table<string, any>): any,\n  opts: table?\n): smelt.Reg"
        );
    }

    #[test]
    fn linkify_type_escapes_markdown_table_pipes() {
        let index = TypeIndex::new(&[], &[], &BTreeSet::new());
        assert_eq!(
            index.linkify_type("string|smelt.layout.Node|nil"),
            "`string\\|smelt.layout.Node\\|nil`"
        );
    }

    #[test]
    fn generated_region_replacement_preserves_surrounding_prose() {
        let source = "before\n<!-- START -->\nstale\n<!-- END -->\nafter\n";
        let replaced = replace_region(source, "<!-- START -->", "<!-- END -->", "fresh\n")
            .expect("markers should be replaced");

        assert!(replaced.starts_with("before\n<!-- START -->"));
        assert!(replaced.contains("fresh\n<!-- END -->"));
        assert!(replaced.ends_with("after\n"));
        assert!(!replaced.contains("stale"));
    }

    #[test]
    fn doc_only_module_appears_in_generated_indexes_and_navigation() {
        let all_modules = BTreeSet::from(["smelt.build"]);
        let by_mod: BTreeMap<&str, Vec<&LuaFnMeta>> = BTreeMap::new();
        let mod_docs = BTreeMap::from([(
            "smelt.build",
            ("Build metadata exposed to plugins.", Some(Tier::Host)),
        )]);

        let index = render_index(&all_modules, &by_mod, &mod_docs);
        assert!(index.contains("[`smelt.build`](build.md): Build metadata exposed to plugins."));

        let nav = render_nav(&all_modules);
        assert!(nav.contains("{ \"Utilities\" = ["));
        assert!(nav.contains("{ \"`smelt.build`\" = \"reference/api/build.md\" }"));
    }

    #[test]
    fn front_matter_quotes_values() {
        let fm = front_matter("a: b", "say \"hi\" with `code`");
        assert_eq!(
            fm,
            "---\ntitle: \"a: b\"\ndescription: \"say \\\"hi\\\" with `code`\"\n---\n\n"
        );
    }

    #[test]
    fn generated_settings_include_every_scalar_schema_key() {
        let rendered = render_settings();

        for declaration in smelt_core::config::SETTINGS {
            assert!(
                rendered.contains(&format!("| `{}` |", declaration.key)),
                "missing setting {}",
                declaration.key
            );
        }
    }
}
