//! `smelt.files` - warm workspace file search, and the rules and filters
//! that decide what it looks at.

use super::document::LuaDocument;
use crate::lua::doc::{record_class, Home, Tier};
use crate::lua::index::LuaIndex;
use crate::lua::lua_type::{LuaCallback, LuaClassDecl, LuaClassField, LuaType};
use crate::lua::module::LuaMod;
use crate::lua::reg::LuaReg;
use crate::lua::shared::lock;
use crate::lua::{LuaRuntime, LuaShared};
use crate::workspace_files::{
    AcceptRequest, Candidate, ItemKind, SearchRequest, SearchResponse, SearchScope, SearchSource,
};
use lua_doc_derive::{LuaAlias, LuaOpts};
use mlua::prelude::*;
use smelt_tools::file_rules::{FileRule, FileRules};
use smelt_transcript::code_search::{Pattern, Presentation, Search};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

/// What a file rule does: `"skip"` leaves a path out with everything beneath
/// it, `"show"` looks at it even where Git ignores it.
#[derive(Clone, Copy, Debug, LuaAlias)]
#[lua(name = "smelt.files.Rule")]
pub enum LuaFileRule {
    Skip,
    Show,
}

impl From<LuaFileRule> for FileRule {
    fn from(rule: LuaFileRule) -> Self {
        match rule {
            LuaFileRule::Skip => FileRule::Skip,
            LuaFileRule::Show => FileRule::Show,
        }
    }
}

impl From<FileRule> for LuaFileRule {
    fn from(rule: FileRule) -> Self {
        match rule {
            FileRule::Skip => LuaFileRule::Skip,
            FileRule::Show => LuaFileRule::Show,
        }
    }
}

/// A rule to set, or `false` to remove one.
struct LuaFileRuleEdit(Option<FileRule>);

impl LuaType for LuaFileRuleEdit {
    fn lua_type() -> String {
        format!("{}|false", LuaFileRule::lua_type())
    }
}

impl FromLua for LuaFileRuleEdit {
    fn from_lua(value: LuaValue, lua: &Lua) -> LuaResult<Self> {
        match value {
            LuaValue::Boolean(false) => Ok(Self(None)),
            value => LuaFileRule::from_lua(value, lua)
                .map(|rule| Self(Some(rule.into())))
                .map_err(|_| {
                    LuaError::runtime(
                        "smelt.files.rules: each rule must be \"skip\", \"show\" or false",
                    )
                }),
        }
    }
}

/// Options for `smelt.files.rules`.
#[derive(Debug, LuaOpts)]
#[lua(name = "smelt.files.RulesOpts")]
pub struct LuaRulesOpts {
    /// Set the rules of the agent's `grep` and `glob` tools instead. They can
    /// only skip.
    pub agent: Option<bool>,
}

/// An indexed path, as `smelt.files.filter` functions receive it.
#[allow(dead_code)]
#[derive(Debug, LuaOpts)]
#[lua(name = "smelt.files.File")]
pub struct LuaFile {
    /// Absolute path of the searched project or directory.
    pub root: String,
    /// Path relative to `root`, with `/` between names.
    pub path: String,
    /// `"file"` or `"dir"`.
    pub kind: String,
}

/// Set up the index for a search of `scope`, and run the filters on paths
/// they have not judged. Takes about as long as a search may block; the rest
/// is judged by later searches.
fn judge_files(lua: &Lua, shared: &LuaShared, scope: &SearchScope, source: SearchSource) {
    let budget = crate::host::try_with_core(|core| {
        shared.configure_file_search(&mut core.workspace_files);
        core.workspace_files.inline_budget()
    })
    .flatten();
    let filters = shared.hooks.file_filter.snapshot(lua);
    if filters.is_empty() || !shared.is_live() {
        return;
    }
    let started = Instant::now();
    let next_batch =
        || crate::host::try_with_core(|core| core.workspace_files.next_batch(scope, source));
    // A failed index is reported by the search itself.
    while let Some(Ok(Some(mut batch))) = next_batch() {
        batch.judge(|root, file| keeps(lua, &filters, root, file));
        let error = crate::host::try_with_core(|core| core.workspace_files.record_batch(batch));
        if let Some(error) = error.flatten() {
            let message = format!("smelt.files.filter: {error}");
            LuaRuntime::record_error_with(lua, shared, message);
        }
        if budget.is_some_and(|budget| started.elapsed() >= budget) {
            return;
        }
    }
}

/// Whether every filter keeps `file`.
fn keeps(lua: &Lua, filters: &[LuaFunction], root: &Path, file: &Candidate) -> LuaResult<bool> {
    for filter in filters {
        let table = lua.create_table_with_capacity(0, 3)?;
        table.raw_set("root", root.to_string_lossy().as_ref())?;
        table.raw_set("path", file.path.as_str())?;
        table.raw_set("kind", file.kind.as_str())?;
        if matches!(filter.call(table)?, LuaValue::Boolean(false)) {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let files = LuaMod::public(
        lua,
        smelt,
        "files",
        "Workspace file search. Owns background indexing, filesystem watching, and recent-selection ranking.",
        Tier::Host,
    )?;

    let search_context = Arc::clone(shared);
    files.at(Home::Search).fn_(
        "search",
        "Search workspace files by fuzzy path or by whitespace-separated words anywhere in the path, in any order. Returns `{ items, total_matched, total_files, total_dirs, scanned, scanning, searching, ready, status, message, root }`. `root` is nil for multiple roots. Items are `{ id, root, label, path, insert_text, kind, score }`. Use each item's root and relative path for file operations. While `searching`, `answers` may name the earlier query that the items match. A project label followed by `/` scopes the query to that project. With no `cwd`, searches all attached projects.",
        &["query", "opts"],
        move |lua, (query, opts): (String, Option<SearchOpts>)| -> LuaResult<mlua::Table> {
            let _perf = smelt_perf::perf::begin("files:search");
            let opts = opts.unwrap_or_default();
            let source = search_source(opts.source);
            let scope = search_scope(lua, &search_context, opts.cwd.as_deref(), source);
            let response = crate::host::try_with_core(|core| {
                core.workspace_files.search_interactive(SearchRequest {
                    query, scope: scope.unwrap_or_default(), limit: opts.limit.unwrap_or(200), offset: opts.offset.unwrap_or(0),
                    include_dirs: opts.include_dirs.unwrap_or(true), source,
                })
            });
            match response {
                Some(Ok(response)) => {
                    let _perf = smelt_perf::perf::begin("files:search:lua_response");
                    response_to_lua(lua, response)
                }
                Some(Err(err)) => error_response_to_lua(lua, err),
                None => error_response_to_lua(lua, "files.search: no app context".to_string()),
            }
        },
    )?;

    let grep_context = Arc::clone(shared);
    files.at(Home::Stays).fn_(
        "grep",
        "Search the contents of workspace files and stream matching lines. Returns a `smelt.files.Grep`, or `(nil, err)` for an invalid pattern. The query is literal unless `opts.regex`, and case-insensitive unless it has an uppercase letter. Files come from the same index as `files.search`; binary files are skipped. Files are searched in parallel and results arrive in path order.",
        &["query", "opts"],
        move |lua, (query, opts): (String, Option<GrepOpts>)| -> LuaResult<(Option<LuaGrep>, Option<String>)> {
            let opts = opts.unwrap_or_default();
            let presentation = Presentation {
                reverse: opts.reverse.unwrap_or(false),
                icons: opts.icons.map(|icons| {
                    smelt_transcript::content::file_icons::FileIconOptions::new(
                        true,
                        icons.colors.unwrap_or(true),
                        icons.light.unwrap_or(false),
                        None,
                    )
                }),
            };
            let source = search_source(opts.source);
            let pattern = match Pattern::new(&query, opts.regex.unwrap_or(false)) {
                Ok(pattern) => pattern,
                Err(err) => return Ok((None, Some(err))),
            };
            let scope = search_scope(lua, &grep_context, opts.cwd.as_deref(), source);
            let list = crate::host::try_with_core(|core| {
                core.workspace_files.project_files(&scope.unwrap_or_default(), source)
            });
            match list {
                Some(Ok((groups, indexing))) => Ok((
                    Some(LuaGrep {
                        search: Arc::new(Search::start(
                            groups,
                            pattern,
                            opts.limit.unwrap_or(10_000),
                            presentation,
                            Some(grep_context.waker().as_wake()),
                        )),
                        indexing,
                    }),
                    None,
                )),
                Some(Err(err)) => Ok((None, Some(err))),
                None => Ok((None, Some("files.grep: no app context".to_string()))),
            }
        },
    )?;
    record_class(LuaClassDecl {
        name: "smelt.files.Grep",
        visibility: crate::lua::doc::visibility_for_type("smelt.files.Grep"),
        doc: "A running content search from `smelt.files.grep`. Rows are 1-based. The search stops on `cancel` or when collected.",
        fields: vec![
            LuaClassField { name: "document", ty: "fun(self: smelt.files.Grep): smelt.document.Document".into(), optional: false, doc: "Row source for `win:document`: one `path:line:column: text` row per matching line, with syntax colours and highlighted matches. Grows while the search runs." },
            LuaClassField { name: "progress", ty: "fun(self: smelt.files.Grep): { rows: integer, total: integer, files_searched: integer, files_total: integer, done: boolean, indexing: boolean, version: integer }".into(), optional: false, doc: "Search progress. `rows` are kept lines, `total` all matching lines. `indexing` means the file index was still being built when the search started. `version` changes with any other field." },
            LuaClassField { name: "sync", ty: "fun(self: smelt.files.Grep): integer".into(), optional: false, doc: "Show every match found so far in the document. The document only changes on `sync` and `fill`, so a caller can keep its selection in step. Returns how many rows appeared above the existing ones: shift the cursor and scroll by that much to keep the same rows on screen. Always 0 unless reversed." },
            LuaClassField { name: "item", ty: "fun(self: smelt.files.Grep, row: integer): { index: integer, root: string, path: string, line: integer, column: integer, text: string }?".into(), optional: false, doc: "Match on a document row, or nil for a fill row. Each match has its own project root and relative path. Index, line and column are 1-based." },
            LuaClassField { name: "row", ty: "fun(self: smelt.files.Grep, index: integer): integer?".into(), optional: false, doc: "Document row of the 1-based match index, or nil if it is not shown yet." },
            LuaClassField { name: "fill", ty: "fun(self: smelt.files.Grep, rows: integer): integer".into(), optional: false, doc: "Keep at least `rows` rows in a reversed document, filling above the matches, so a short list sits at the bottom of a window that tall. Returns the rows added above, as `sync` does; negative when it removed some." },
            LuaClassField { name: "root", ty: "fun(self: smelt.files.Grep): string?".into(), optional: false, doc: "The search root when there is exactly one. Use `item.root` for workspace results." },
            LuaClassField { name: "cancel", ty: "fun(self: smelt.files.Grep)".into(), optional: false, doc: "Stop searching. Rows found so far stay available." },
        ],
    });

    let rules_context = Arc::clone(shared);
    files.fn_(
        "rules",
        "Set which files searches list, and return all rules. Each call adds to the rules already set.\n\
         \n\
         | Rule | Description |\n\
         | --- | --- |\n\
         | `\"skip\"` | Leave the file or folder out. |\n\
         | `\"show\"` | List it, even if Git ignores it. |\n\
         | `false` | Remove a rule. |\n\
         \n\
         `*.snap` matches a name in any folder, `docs/site` a path from the project, and `**/docs/site` a path in any folder. A `/` at the end matches folders only, and `*` and `?` stay within one name. The rule for the closest folder wins, then the longer pattern. Inside a skipped folder, only a path from the project can show something.\n\
         \n\
         The rules apply to `smelt.files.search` and `smelt.files.grep`, and so to `/files`, `/search` and `@`. They do not limit what may be read: see `smelt.permissions.paths`.",
        &["rules?", "opts?"],
        move |_, (edits, opts): (Option<BTreeMap<String, LuaFileRuleEdit>>, Option<LuaRulesOpts>)| -> LuaResult<BTreeMap<String, LuaFileRule>> {
            let agent = opts.and_then(|opts| opts.agent).unwrap_or(false);
            let edits = edits.unwrap_or_default();
            if agent && edits.values().any(|edit| edit.0 == Some(FileRule::Show)) {
                return Err(LuaError::runtime(
                    "smelt.files.rules: rules for the agent can only skip; it searches ignored files with `include_ignored`",
                ));
            }
            let mut sets = lock(&rules_context.file_rules);
            let set: &mut Arc<FileRules> = if agent { &mut sets.agent } else { &mut sets.user };
            if !edits.is_empty() {
                let edits = edits.into_iter().map(|(pattern, edit)| (pattern, edit.0));
                let rules = set.with(edits).map_err(|error| {
                    LuaError::runtime(format!("smelt.files.rules: {error}"))
                })?;
                *set = Arc::new(rules);
            }
            Ok(set.iter().map(|(pattern, rule)| (pattern.to_string(), rule.into())).collect())
        },
    )?;

    let filter_context = Arc::clone(shared);
    files.fn_(
        "filter",
        "Choose which files searches list with a function. `filter` gets each path the rules leave; return `false` to hide it, with everything inside if it is a directory. Any filter can hide a path. Each path is judged once until a filter is added or removed, so decide from the path alone. `filter` must be quick and cannot yield. Applies where `smelt.files.rules` does, except to the agent's tools. Returns a `Reg` whose `:remove()` drops the filter.",
        &["filter"],
        move |lua, filter: LuaCallback<(LuaFile,), Option<bool>>| -> LuaResult<LuaReg> {
            let registry = &filter_context.hooks.file_filter;
            let id = registry.register(lua, filter.into_inner())?;
            Ok(registry.reg_for(id))
        },
    )?;

    let accept_context = Arc::clone(shared);
    files.at(Home::Change).live_only_fn(
        "accept",
        "Record a selected file result for recent-selection ranking. Returns true, or `(nil, err)`.",
        &["item", "opts"],
        move |_, (item, opts): (mlua::Table, Option<AcceptOpts>)| -> LuaResult<(Option<bool>, Option<String>)> {
            let cwd = opts.and_then(|opts| opts.cwd).map(PathBuf::from);
            let path = item
                .get::<Option<String>>("path")?
                .or_else(|| item.get::<Option<String>>("label").ok().flatten())
                .unwrap_or_default();
            if path.is_empty() {
                return Err(LuaError::runtime("smelt.files.accept: item.path is required"));
            }
            let root = item.get::<Option<String>>("root")?.map(PathBuf::from);
            let result = crate::host::try_with_core(|core| {
                let cwd = session_cwd(&accept_context, core, cwd.or(root));
                core.workspace_files.accept(AcceptRequest { cwd, path })
            });
            match result {
                Some(Ok(())) => Ok((Some(true), None)),
                Some(Err(err)) => Ok((None, Some(err))),
                None => Ok((None, Some("files.accept: no app context".to_string()))),
            }
        },
    )?;

    Ok(())
}

#[derive(Clone)]
struct LuaGrep {
    search: Arc<Search>,
    indexing: bool,
}

impl LuaType for LuaGrep {
    fn lua_type() -> String {
        "smelt.files.Grep".into()
    }
}

impl mlua::UserData for LuaGrep {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("document", |_, this, ()| {
            Ok(LuaDocument(this.search.clone()))
        });
        methods.add_method("sync", |_, this, ()| Ok(this.search.sync()));
        methods.add_method("progress", |lua, this, ()| {
            let table = lua.create_table()?;
            this.search.with_progress(|progress| {
                table.set("rows", progress.matches.len())?;
                table.set("total", progress.total)?;
                table.set("files_searched", progress.files_searched)?;
                table.set("files_total", progress.files_total)?;
                table.set("done", progress.done)?;
                table.set("version", progress.version)
            })?;
            table.set("indexing", this.indexing)?;
            Ok(table)
        });
        methods.add_method("item", |lua, this, row: usize| {
            let Some(index) = row.checked_sub(1).and_then(|row| this.search.match_at(row)) else {
                return Ok(None);
            };
            let Some(found) = this
                .search
                .with_progress(|progress| progress.matches.get(index).cloned())
            else {
                return Ok(None);
            };
            let table = lua.create_table()?;
            table.set("index", LuaIndex(index))?;
            let Some((group, path)) = this.search.file(found.file) else {
                return Ok(None);
            };
            table.set("root", group.root.to_string_lossy().as_ref())?;
            table.set("path", path)?;
            table.set("line", found.line)?;
            table.set("column", found.column)?;
            table.set("text", found.text)?;
            Ok(Some(table))
        });
        methods.add_method("row", |_, this, index: usize| {
            Ok(index
                .checked_sub(1)
                .and_then(|index| this.search.row_of(index))
                .map(LuaIndex))
        });
        methods.add_method("fill", |_, this, rows: usize| Ok(this.search.fill(rows)));
        methods.add_method("root", |_, this, ()| {
            Ok(this
                .search
                .root()
                .map(|root| root.to_string_lossy().into_owned()))
        });
        methods.add_method("cancel", |_, this, ()| {
            this.search.cancel();
            Ok(())
        });
    }
}

/// `cwd` against the project, or the cwd a call without one runs in.
fn session_cwd(shared: &LuaShared, core: &crate::runtime::Core, cwd: Option<PathBuf>) -> PathBuf {
    cwd.map(|cwd| shared.resolve_project_path(cwd))
        .unwrap_or_else(|| {
            if shared.is_live() {
                core.env.cwd()
            } else {
                shared.evaluation_cwd()
            }
        })
}

/// Which files a search looks at.
#[derive(Clone, Copy, Debug, LuaAlias)]
#[lua(name = "smelt.files.Source", mirror = "SearchSource")]
enum LuaSearchSource {
    /// All files the rules leave.
    Workspace,
    /// Files that Git tracks.
    Git,
    /// Directories up to six levels below each root.
    Directories,
    /// Git checkouts up to six levels below each root.
    Checkouts,
}

/// Options of `smelt.files.search`.
#[derive(Default, LuaOpts)]
#[lua(name = "smelt.files.SearchOpts")]
struct SearchOpts {
    /// Most items to return. Defaults to 200.
    limit: Option<usize>,
    /// Items to skip. Defaults to 0.
    offset: Option<usize>,
    /// Include directories. Defaults to true.
    include_dirs: Option<bool>,
    /// Search this directory instead of the attached projects.
    cwd: Option<String>,
    /// Defaults to `workspace`.
    source: Option<LuaSearchSource>,
}

/// File icons of `smelt.files.GrepOpts`.
#[derive(LuaOpts)]
#[lua(name = "smelt.files.IconOpts")]
struct GrepIconOpts {
    /// Color the icons. Defaults to true.
    colors: Option<bool>,
    /// Use the colors for light backgrounds. Defaults to false.
    light: Option<bool>,
}

/// Options of `smelt.files.grep`.
#[derive(Default, LuaOpts)]
#[lua(name = "smelt.files.GrepOpts")]
struct GrepOpts {
    /// Search this directory instead of the attached projects.
    cwd: Option<String>,
    /// Defaults to `workspace`.
    source: Option<LuaSearchSource>,
    /// Most lines to keep; counting continues past it. Defaults to 10000.
    limit: Option<usize>,
    /// Read the query as a regular expression. Defaults to false.
    regex: Option<bool>,
    /// Put the first match on the last row and fill short lists with blank rows above (see `fill`).
    reverse: Option<bool>,
    /// Add file icons before paths.
    icons: Option<GrepIconOpts>,
}

/// Options of `smelt.files.accept`.
#[derive(LuaOpts)]
#[lua(name = "smelt.files.AcceptOpts")]
struct AcceptOpts {
    /// Directory the item was searched from. Defaults to the item's root.
    cwd: Option<String>,
}

fn search_source(source: Option<LuaSearchSource>) -> SearchSource {
    source.map_or(SearchSource::Workspace, Into::into)
}

/// The files to search, already judged. `None` outside a session.
fn search_scope(
    lua: &Lua,
    shared: &LuaShared,
    cwd: Option<&str>,
    source: SearchSource,
) -> Option<SearchScope> {
    let scope = crate::host::try_with_core(|core| match cwd {
        Some(cwd) => SearchScope::directory(shared.resolve_project_path(cwd)),
        None if shared.is_live() => SearchScope::workspace(&core.projects, source),
        None => SearchScope::directory(shared.evaluation_cwd()),
    })?;
    judge_files(lua, shared, &scope, source);
    Some(scope)
}

fn response_to_lua(lua: &Lua, response: SearchResponse) -> LuaResult<mlua::Table> {
    let table = lua.create_table()?;
    table.set("root", response.root.map(|root| root.display().to_string()))?;
    table.set("total_matched", response.total_matched as u64)?;
    table.set("total_files", response.total_files as u64)?;
    table.set("total_dirs", response.total_dirs as u64)?;
    table.set("scanned", response.scanned as u64)?;
    table.set("scanning", response.scanning)?;
    table.set("searching", response.searching)?;
    table.set("ready", response.ready)?;
    table.set(
        "status",
        if response.scanning || response.searching {
            "loading"
        } else if !response.ready {
            "error"
        } else if response.items.is_empty() {
            "empty"
        } else {
            "ready"
        },
    )?;
    if let Some(message) = response.message {
        table.set("message", message)?;
    }

    let items = lua.create_table_with_capacity(response.items.len(), 0)?;
    for (index, item) in response.items.into_iter().enumerate() {
        let row = lua.create_table_with_capacity(0, 6)?;
        row.set("root", item.root.to_string_lossy().as_ref())?;
        row.set("id", item.id)?;
        row.set("label", item.label)?;
        row.set("path", item.path)?;
        row.set("insert_text", item.insert_text)?;
        row.set("kind", item.kind.as_str())?;
        row.set("score", item.score)?;
        if item.kind == ItemKind::Dir {
            row.set("description", "directory")?;
        }
        items.raw_set(index + 1, row)?;
    }
    table.set("items", items)?;
    Ok(table)
}

fn error_response_to_lua(lua: &Lua, err: String) -> LuaResult<mlua::Table> {
    let table = lua.create_table()?;
    table.set("items", lua.create_table()?)?;
    table.set("status", "error")?;
    table.set("message", err)?;
    table.set("ready", false)?;
    table.set("scanning", false)?;
    table.set("searching", false)?;
    table.set("scanned", 0u64)?;
    table.set("total_matched", 0u64)?;
    table.set("total_files", 0u64)?;
    table.set("total_dirs", 0u64)?;
    Ok(table)
}
