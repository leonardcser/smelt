//! `smelt.theme` bindings - apply a colorscheme, read/write individual
//! groups, and read what the active theme is.
//!
//! A colorscheme is a `ThemeSpec` table with optional metadata and a required
//! `groups` map. Pass the table to `apply()`, or have
//! `runtime/lua/smelt/colorschemes/<name>.lua` return one and call
//! `theme.apply("<name>")`.

use crate::theme::{StyleDecl, ThemeSpec};
use lua_doc_derive::LuaAlias;
use mlua::prelude::*;
use smelt_core::lua::doc::Tier;
use smelt_core::lua::module::LuaMod;
use smelt_core::style::Style;

/// Which side of a cell a color paints, for `smelt.theme.rgb`.
#[derive(Clone, Copy, Debug, LuaAlias)]
#[lua(name = "smelt.theme.Layer")]
pub enum LuaColorLayer {
    /// The glyph color. A missing color is the terminal's default foreground.
    Fg,
    /// The cell background. A missing color is the terminal's default background.
    Bg,
}

impl From<LuaColorLayer> for crate::lua::parse::Layer {
    fn from(layer: LuaColorLayer) -> Self {
        match layer {
            LuaColorLayer::Fg => Self::Fg,
            LuaColorLayer::Bg => Self::Bg,
        }
    }
}

impl From<LuaColorLayer> for smelt_core::palette::Layer {
    fn from(layer: LuaColorLayer) -> Self {
        match layer {
            LuaColorLayer::Fg => Self::Fg,
            LuaColorLayer::Bg => Self::Bg,
        }
    }
}

// Composition retains Lua references; drawing APIs use the compiled LuaStyle.
struct StyleValue(mlua::Value);

impl smelt_core::lua::lua_type::LuaType for StyleValue {
    fn lua_type() -> String {
        <crate::lua::parse::LuaStyle as smelt_core::lua::lua_type::LuaType>::lua_type()
    }
}

impl mlua::FromLua for StyleValue {
    fn from_lua(value: mlua::Value, lua: &Lua) -> LuaResult<Self> {
        crate::lua::parse::LuaStyle::from_lua(value.clone(), lua)?.resolve()?;
        Ok(Self(value))
    }
}

/// What host-tier render callbacks read about the theme without borrowing
/// the UI.
#[derive(Clone)]
pub(crate) struct ThemeMetadata {
    name: Option<String>,
    is_light: bool,
    syntax_theme: Option<String>,
}

impl ThemeMetadata {
    pub(crate) fn of(theme: &smelt_core::theme::Theme) -> Self {
        Self {
            name: theme.name().map(str::to_owned),
            is_light: theme.is_light(),
            syntax_theme: theme.syntax_theme().map(str::to_owned),
        }
    }
}

/// What `smelt.theme.current` returns.
struct LuaCurrentTheme(ThemeMetadata);

impl smelt_core::lua::lua_type::LuaType for LuaCurrentTheme {
    fn lua_type() -> String {
        use smelt_core::lua::lua_type::{LuaClassDecl, LuaClassField};
        smelt_core::lua::doc::record_class(LuaClassDecl {
            name: "smelt.theme.Current",
            classification: smelt_core::lua::doc::classification_for_type("smelt.theme.Current"),
            doc: "The theme that shows.",
            fields: vec![
                LuaClassField {
                    name: "name",
                    ty: "string".into(),
                    optional: true,
                    doc: "The `name` of the colorscheme it came from. Bundled colorschemes use their `module` slug from `smelt.theme.list`.",
                },
                LuaClassField {
                    name: "light",
                    ty: "boolean".into(),
                    optional: false,
                    doc: "Whether it is a light theme. Plugins flip glyphs or contrast on it.",
                },
                LuaClassField {
                    name: "syntax",
                    ty: "string".into(),
                    optional: true,
                    doc: "The bundled syntax theme that highlights code, if the colorscheme set one.",
                },
            ],
        });
        "smelt.theme.Current".into()
    }
}

impl mlua::IntoLua for LuaCurrentTheme {
    fn into_lua(self, lua: &Lua) -> LuaResult<mlua::Value> {
        let out = lua.create_table()?;
        out.set("name", self.0.name)?;
        out.set("light", self.0.is_light)?;
        out.set("syntax", self.0.syntax_theme)?;
        Ok(mlua::Value::Table(out))
    }
}

/// A colorscheme by name, or a `ThemeSpec`, as `smelt.theme.apply` takes it.
enum ThemeChoice {
    Name(String),
    Spec(ThemeSpec),
}

impl smelt_core::lua::lua_type::LuaType for ThemeChoice {
    fn lua_type() -> String {
        format!(
            "string|{}",
            <ThemeSpec as smelt_core::lua::lua_type::LuaType>::lua_type()
        )
    }
}

impl mlua::FromLua for ThemeChoice {
    fn from_lua(value: mlua::Value, lua: &Lua) -> LuaResult<Self> {
        match value {
            mlua::Value::String(name) => Ok(Self::Name(name.to_str()?.to_owned())),
            value => ThemeSpec::from_lua(value, lua).map(Self::Spec),
        }
    }
}

/// The `ThemeSpec` of colorscheme `name`, from `smelt.theme.spec`.
fn named_spec(lua: &Lua, name: &str) -> LuaResult<ThemeSpec> {
    let spec_fn: mlua::Function = lua
        .globals()
        .get::<mlua::Table>("smelt")?
        .get::<mlua::Table>("theme")?
        .get("spec")?;
    spec_fn.call(name)
}

/// The metadata of the theme `lua`'s generation shows. A runtime without a
/// TUI shows the default theme.
fn metadata(lua: &Lua) -> ThemeMetadata {
    super::win::current_shared(lua).map_or_else(
        |_| ThemeMetadata::of(crate::theme::default_baked()),
        |shared| shared.theme_metadata(),
    )
}

/// The session's appearance overrides, as `smelt.theme.session` returns them
/// and `smelt.theme.set_session` takes them.
struct LuaSessionAppearance(mlua::Table);

impl smelt_core::lua::lua_type::LuaType for LuaSessionAppearance {
    fn lua_type() -> String {
        use smelt_core::lua::lua_type::{LuaClassDecl, LuaClassField};
        smelt_core::lua::doc::record_class(LuaClassDecl {
            name: "smelt.theme.Session",
            classification: smelt_core::lua::doc::classification_for_type("smelt.theme.Session"),
            doc: "Session appearance overrides. They last for the session and show over the theme every Lua generation declares.",
            fields: vec![
                LuaClassField {
                    name: "theme",
                    ty: "string".into(),
                    optional: true,
                    doc: "Bundled colorscheme, by module slug or display name as `smelt.theme.apply` takes it, that replaces the config's whole theme.",
                },
                LuaClassField {
                    name: "tint",
                    ty: crate::lua::parse::COLOR_TYPE.into(),
                    optional: true,
                    doc: "Color of the slug pill, prompt bars and statusline separator, over whichever theme shows. `nil` or `false` leaves them as the theme colors them.",
                },
            ],
        });
        "smelt.theme.Session".into()
    }
}

impl mlua::FromLua for LuaSessionAppearance {
    fn from_lua(value: mlua::Value, lua: &Lua) -> LuaResult<Self> {
        Ok(Self(mlua::Table::from_lua(value, lua)?))
    }
}

impl mlua::IntoLua for LuaSessionAppearance {
    fn into_lua(self, lua: &Lua) -> LuaResult<mlua::Value> {
        self.0.into_lua(lua)
    }
}

fn session_to_lua(
    lua: &Lua,
    session: &crate::app::appearance::SessionAppearance,
) -> LuaResult<LuaSessionAppearance> {
    let out = lua.create_table()?;
    if let Some(theme) = &session.theme {
        out.set("theme", theme.name.as_str())?;
    }
    if let Some(tint) = session.tint {
        out.set("tint", crate::lua::parse::color_to_lua(lua, tint)?)?;
    }
    Ok(LuaSessionAppearance(out))
}

fn session_from_lua(
    lua: &Lua,
    overrides: LuaSessionAppearance,
    is_light: bool,
) -> LuaResult<crate::app::appearance::SessionAppearance> {
    let mut reader = smelt_core::lua::options::LuaOptions::new(overrides.0, "theme.session");
    let name = reader.string("theme")?;
    let tint = reader.get::<mlua::Value>("tint")?;
    reader.finish()?;
    // `false`, the terminal-default color elsewhere, clears the tint like nil.
    let tint = match tint {
        mlua::Value::Boolean(false) => None,
        tint => crate::lua::parse::color_literal(&tint)
            .map_err(|error| LuaError::RuntimeError(format!("theme.session.tint: {error}")))?,
    };
    let theme = match name {
        Some(name) => {
            let spec = named_spec(lua, &name)?;
            let theme = crate::theme::compile(&spec, is_light)
                .map_err(|error| LuaError::RuntimeError(format!("theme.session: {error}")))?;
            Some(crate::app::appearance::SessionTheme { name, theme })
        }
        None => None,
    };
    Ok(crate::app::appearance::SessionAppearance { theme, tint })
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table) -> LuaResult<()> {
    crate::lua::parse::register_style_doc();
    let m = LuaMod::supported(
        lua,
        smelt,
        "theme",
        "List bundled colorschemes, or apply, read, and override the active one. Highlight \
groups follow nvim's PascalCase convention (`Comment`, `SmeltAccent`, …). \
A `ThemeSpec` has optional `name`, `syntax`, and `light` metadata plus a \
required `groups` map. Catalog reads and `current` are Host-tier; \
highlight-group access and mutations require UiHost.",
        Tier::UiHost,
    )?;

    m.fn_(
        "apply",
        "Install a colorscheme as the active theme. `theme` is a colorscheme \
name, by module slug or display name as `smelt.theme.spec` takes it, or a \
`ThemeSpec`. The spec compiles against the current light/dark setting. \
String-valued group entries are resolved at compile time; cycles and \
dangling references raise a runtime error.",
        &["theme"],
        |lua, (theme,): (ThemeChoice,)| -> LuaResult<()> {
            let spec = match theme {
                ThemeChoice::Name(name) => named_spec(lua, &name)?,
                ThemeChoice::Spec(spec) => spec,
            };
            crate::lua::with_runtime_host(|host| host.apply_theme(&spec))
                .map_err(|error| LuaError::RuntimeError(format!("theme.apply: {error}")))
        },
    )?;

    m.fn_(
        "set",
        "Override a single highlight group's style. `style` is a \
`StyleDecl` table (`{ fg = 244, bold = true }`). The override \
sticks until the next `apply()` call. Session overrides from \
`set_session` still show over it.",
        &["group", "style"],
        |_, (group, style): (String, StyleDecl)| -> LuaResult<()> {
            crate::lua::with_runtime_host(|host| {
                let style = style_decl_to_style(&style, host.theme_is_light());
                host.set_theme_group(group, style);
            });
            Ok(())
        },
    )?;

    m.fn_(
        "session",
        "Return the session's appearance overrides, set by `smelt.theme.set_session`, `/theme` and `/color`.",
        &[],
        |lua, ()| -> LuaResult<LuaSessionAppearance> {
            let session = crate::lua::with_runtime_host(|host| host.session_appearance());
            session_to_lua(lua, &session)
        },
    )?;

    m.live_only_fn(
        "set_session",
        "Replace the session's appearance overrides with `overrides`; a field left out clears that override. `theme` names a bundled colorscheme that replaces the config's whole theme, and `tint` colors the slug pill, prompt bars and statusline separator over whichever theme shows. The overrides last for the session and show over the theme every Lua generation declares, whatever order config, `ready` handlers and reloads change it in. Raises on an unknown colorscheme or color, changing nothing.",
        &["overrides"],
        |lua, (overrides,): (LuaSessionAppearance,)| -> LuaResult<()> {
            let is_light = crate::lua::with_runtime_host(|host| host.base_theme_is_light());
            let session = session_from_lua(lua, overrides, is_light)?;
            crate::lua::with_runtime_host(|host| host.set_session_appearance(session));
            Ok(())
        },
    )?;

    m.fn_(
        "get",
        "Read the resolved `StyleDecl` for `group`. Unknown groups \
resolve to an empty table.",
        &["group"],
        |lua, group: String| -> LuaResult<mlua::Table> {
            let style = crate::lua::theme_group(&group).unwrap_or_default();
            crate::lua::parse::style_to_lua(lua, style)
        },
    )?;

    let styles = LuaMod::supported(lua, smelt, "style", "Compose shared style values without resolving their theme references, or resolve a current style snapshot.", Tier::UiHost)?;
    styles.fn_("resolve", "Validate a shared style and resolve its theme references. The result is a snapshot; keep references in long-lived views to follow theme changes.", &["style"], |lua, (style,): (crate::lua::parse::LuaStyle,)| {
        crate::lua::parse::style_to_lua(lua, style.resolve()?)
    })?;
    styles.fn_("merge", "Return a fresh style table with patch fields over base fields. Strings become hl_group references; colors and explicit false stay unchanged. Neither input is modified. A patch hl_group replaces the base group reference, while other explicit base fields remain.", &["base", "patch"], |lua, (base, patch): (StyleValue, StyleValue)| -> LuaResult<mlua::Table> {
        let out = lua.create_table()?;
        for value in [base.0, patch.0] {
            match value {
                mlua::Value::String(group) => out.set("hl_group", group)?,
                mlua::Value::Table(spec) => for pair in spec.pairs::<mlua::Value, mlua::Value>() { let (key, value) = pair?; out.raw_set(key, value)?; },
                _ => unreachable!("validated style"),
            }
        }
        Ok(out)
    })?;

    m.fn_(
        "rgb",
        "Resolve any color, or a theme group name such as `\"Comment\"`, to \
`{ r, g, b }` as the terminal shows it on `layer` (`\"fg\"` when omitted). The \
16 ANSI colors and the terminal default (`nil` or `false`) use the terminal's \
own palette when it reports one at startup, and the xterm palette otherwise. \
Use it to blend colors, for example in a paint.",
        &["color", "layer"],
        |lua, (color, layer): (mlua::Value, Option<LuaColorLayer>)| -> LuaResult<mlua::Table> {
            let layer = layer.unwrap_or(LuaColorLayer::Fg);
            let color = crate::lua::parse::color(&color, layer.into(), &crate::lua::theme_group)
                .map_err(LuaError::RuntimeError)?;
            let (r, g, b) = smelt_core::palette::terminal().rgb(color, layer.into());
            lua.create_sequence_from([r, g, b])
        },
    )?;

    let host = LuaMod::extend_supported(lua, m.tbl.clone(), "smelt.theme", Tier::Host);
    host.fn_(
        "current",
        "Describe the theme that shows: its colorscheme `name`, whether it is \
`light`, and its `syntax` theme. It reflects session overrides from \
`set_session`.",
        &[],
        |lua, ()| Ok(LuaCurrentTheme(metadata(lua))),
    )?;

    Ok(())
}

fn style_decl_to_style(decl: &StyleDecl, is_light: bool) -> Style {
    Style {
        fg: decl.fg.as_ref().and_then(|c| c.to_color(is_light)),
        bg: decl.bg.as_ref().and_then(|c| c.to_color(is_light)),
        bold: decl.bold.unwrap_or(false),
        italic: decl.italic.unwrap_or(false),
        dim: decl.dim.unwrap_or(false),
        underline: decl.underline.unwrap_or(false),
        crossedout: decl.crossedout.unwrap_or(false),
        reverse: decl.reverse.unwrap_or(false),
    }
}
