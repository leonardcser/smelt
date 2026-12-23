//! `smelt.path` - pure path arithmetic (normalize, join, relative, expand, display, etc.).

use crate::lua::doc::Tier;
use crate::lua::module::LuaMod;
use crate::lua::LuaShared;
use lua_doc_derive::LuaOpts;
use mlua::prelude::*;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Options of `smelt.path.icon`.
#[derive(Default, LuaOpts)]
#[lua(name = "smelt.path.IconOpts")]
struct IconOpts {
    /// Return the color. Defaults to true.
    colors: Option<bool>,
    /// Use the color for light backgrounds. Defaults to false.
    light: Option<bool>,
}

pub(super) fn register(
    lua: &Lua,
    smelt: &mlua::Table,
    shared: &Arc<LuaShared>,
    paths: &crate::lua::runtime::LuaLoadPaths,
) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "path",
        "Pure path arithmetic: normalize, join, relative, expand, display, etc.",
        Tier::Host,
    )?;
    m.fn_(
        "icon",
        "Return `(glyph, color)` for `p`, using the bundled nvim-web-devicons mapping and a generic icon for unknown types. Color is a hex RGB string. Does not access the filesystem or depend on the file_icons setting. Returns `(nil, nil)` when `p` has no file name.",
        &["p", "opts"],
        |_, (p, opts): (String, Option<IconOpts>)| -> LuaResult<(Option<String>, Option<String>)> {
            let opts = opts.unwrap_or_default();
            let (colors, light) = (opts.colors.unwrap_or(true), opts.light.unwrap_or(false));
            let options = smelt_transcript::content::file_icons::FileIconOptions::new(true, colors, light, None);
            Ok(match smelt_transcript::content::file_icons::lookup_path_with_color(Path::new(&p), &options) {
                Some((icon, color)) => {
                    let color = match color {
                        Some(crate::style::Color::Rgb { r, g, b }) => Some(format!("#{r:02x}{g:02x}{b:02x}")),
                        _ => None,
                    };
                    (Some(icon.to_string()), color)
                }
                None => (None, None),
            })
        },
    )?;

    m.fn_(
        "normalize",
        "Normalize `p` by collapsing redundant `.`, `..`, and separator components without touching the filesystem.",
        &["p"],
        |_, p: String| Ok(to_string(smelt_paths::path::normalize(&p))),
    )?;

    let canonical_context = Arc::clone(shared);
    m.fn_(
        "canonical",
        "Resolve `p` to its canonical absolute form (following symlinks). Returns `(path, nil)` on success or `(nil, err_string)` on failure.",
        &["p"],
        move |_, p: String| {
            match smelt_paths::path::canonical(canonical_context.resolve_project_path(p)) {
                Ok(resolved) => Ok((Some(to_string(resolved)), None)),
                Err(err) => Ok((None, Some(err.to_string()))),
            }
        },
    )?;

    m.fn_(
        "relative",
        "Return `target` relative to `base`, using `..` for paths outside `base`. Both paths are normalized, but `~` is not expanded and relative paths are not resolved against the runtime cwd. Use `smelt.path.resolve` on both inputs first if needed.",
        &["base", "target"],
        |_, (base, target): (String, String)| {
            Ok(to_string(smelt_paths::path::relative(&base, &target)))
        },
    )?;

    let expand_context = Arc::clone(shared);
    m.fn_(
        "expand",
        "Expand config-path syntax in `p`: leading `~`, `$VAR`, and `${VAR}`. Does not invoke a shell, expand globs, or canonicalize symlinks.",
        &["p"],
        move |_, p: String| -> LuaResult<String> {
            smelt_paths::path::expand_from(&p, &expand_context.runtime_home())
                .map(to_string)
                .map_err(mlua::Error::external)
        },
    )?;

    let resolve_context = Arc::clone(shared);
    m.fn_(
        "resolve",
        "Resolve runtime path `p` to a normalized absolute path. Expands a leading `~` using the runtime home and resolves relative paths from the runtime cwd without touching the filesystem or expanding environment variables.",
        &["p"],
        move |_, p: String| {
            Ok(to_string(smelt_paths::path::resolve_from(
                p,
                resolve_context.evaluation_cwd(),
                resolve_context.runtime_home(),
            )))
        },
    )?;

    let context = Arc::clone(shared);
    m.fn_(
        "is_within",
        "Return whether `path` is `root` or one of its descendants. Resolves both paths like `smelt.path.resolve` and compares whole components, without following symlinks.",
        &["path", "root"],
        move |_, (path, root): (String, String)| {
            let cwd = context.evaluation_cwd();
            let home = context.runtime_home();
            let resolve = |p: String| smelt_paths::path::resolve_from(p, &cwd, &home);
            Ok(resolve(path).starts_with(resolve(root)))
        },
    )?;

    m.fn_(
        "join",
        "Join the variadic `parts` into a single path using the platform separator.",
        &["parts"],
        |_, parts: mlua::Variadic<String>| -> LuaResult<String> {
            let mut out = PathBuf::new();
            for part in parts {
                out.push(part);
            }
            Ok(to_string(out))
        },
    )?;

    m.fn_(
        "parent",
        "Return the parent directory of `p`, or `nil` if `p` has no parent component.",
        &["p"],
        |_, p: String| -> LuaResult<Option<String>> {
            Ok(Path::new(&p).parent().map(|x| to_string(x.to_path_buf())))
        },
    )?;

    m.fn_(
        "basename",
        "Return the final component (file name) of `p`, or `nil` if `p` ends in `..`.",
        &["p"],
        |_, p: String| -> LuaResult<Option<String>> {
            Ok(Path::new(&p)
                .file_name()
                .map(|s| s.to_string_lossy().into_owned()))
        },
    )?;

    m.fn_(
        "extension",
        "Return the file extension of `p` (without the leading dot), or `nil` if there is none.",
        &["p"],
        |_, p: String| {
            Ok(Path::new(&p)
                .extension()
                .map(|s| s.to_string_lossy().into_owned()))
        },
    )?;

    m.fn_(
        "is_absolute",
        "Return `true` if `p` is an absolute path on the current platform.",
        &["p"],
        |_, p: String| Ok(Path::new(&p).is_absolute()),
    )?;

    let display_context = Arc::clone(shared);
    m.fn_(
        "display",
        "Return a user-friendly rendering of `p` for UI display (e.g. with the home dir abbreviated to `~`).",
        &["p"],
        move |_, p: String| {
            Ok(smelt_tools::path_display::display_path_from(
                &p,
                &display_context.evaluation_cwd(),
                &display_context.runtime_home(),
            ))
        },
    )?;

    let streaming_display_context = Arc::clone(shared);
    // `display` for a possibly partial path in a streaming tool summary.
    // Absolute paths that may still collapse to the cwd or home directory
    // return an empty string until enough path has arrived.
    m.private_fn("__display_streaming", &["p"], move |_, p: String| {
        Ok(smelt_tools::path_display::display_path_streaming_from(
            &p,
            &streaming_display_context.evaluation_cwd(),
            &streaming_display_context.runtime_home(),
        ))
    })?;

    for (name, doc, root) in [
        (
            "state_dir",
            "Return smelt's state directory.",
            &paths.state_root,
        ),
        (
            "cache_dir",
            "Return smelt's cache directory.",
            &paths.cache_root,
        ),
        (
            "data_dir",
            "Return smelt's data directory.",
            &paths.data_root,
        ),
    ] {
        let path = root.to_string_lossy().into_owned();
        m.fn_(name, doc, &[], move |_, ()| Ok(path.clone()))?;
    }

    m.fn_(
        "config_dir",
        "Return the absolute path to the user config directory this session loads: `--config <dir>`, or the default. Returns `nil` when the session loads a single config file or runs with `--clean`.",
        &[],
        |_, ()| -> LuaResult<Option<String>> {
            Ok(crate::host::try_with_core(|core| {
                core.env
                    .config_dir()
                    .map(|dir| dir.to_string_lossy().into_owned())
            })
            .flatten())
        },
    )?;

    {
        let shared = Arc::clone(shared);
        m.fn_(
            "init_lua",
            "Return the absolute path to the user `init.lua` this session loads: the `--config` file, or `init.lua` in `config_dir()`. The file may not exist. Returns `nil` with `--clean`.",
            &[],
            move |_, ()| -> LuaResult<Option<String>> { Ok(shared.init_lua_path().map(to_string)) },
        )?;
    }

    Ok(())
}

fn to_string(p: PathBuf) -> String {
    p.to_string_lossy().into_owned()
}

#[test]
fn is_within_compares_resolved_path_components() {
    let runtime = crate::lua::LuaRuntime::new();
    runtime
        .lua
        .load(
            r#"
        local path = smelt.path
        assert(path.is_within('.', smelt.os.cwd()))
        assert(path.is_within('~/work/child', path.resolve('~/work')))
        assert(not path.is_within('~/work-other', '~/work'))
        assert(not path.is_within('~/work/../other', '~/work'))
    "#,
        )
        .exec()
        .unwrap();
}
