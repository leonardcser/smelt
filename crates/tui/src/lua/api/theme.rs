//! `smelt.theme` bindings - apply a colorscheme, read/write individual
//! groups, and read what the active theme is.
//!
//! A colorscheme is a `ThemeSpec` table with optional metadata and a required
//! `groups` map. Pass the table to `apply()`, or have
//! `runtime/lua/smelt/colorschemes/<name>.lua` return one and call
//! `theme.apply("<name>")`.

use crate::app::appearance::{Appearance, ThemeLayer};
use crate::theme::{StyleDecl, ThemeSpec};
use lua_doc_derive::LuaAlias;
use mlua::prelude::*;
use smelt_core::lua::doc::Tier;
use smelt_core::lua::module::LuaMod;
use smelt_core::theme::Theme;
use std::sync::Arc;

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
        crate::lua::parse::LuaStyle::from_lua(value.clone(), lua)?;
        Ok(Self(value))
    }
}

/// What `smelt.theme.current` returns.
struct LuaCurrentTheme(Arc<Theme>);

impl smelt_core::lua::lua_type::LuaType for LuaCurrentTheme {
    fn lua_type() -> String {
        use smelt_core::lua::lua_type::{LuaClassDecl, LuaClassField};
        smelt_core::lua::doc::record_class(LuaClassDecl {
            name: "smelt.theme.Current",
            visibility: smelt_core::lua::doc::visibility_for_type("smelt.theme.Current"),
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
        out.set("name", self.0.name())?;
        out.set("light", self.0.is_light())?;
        out.set("syntax", self.0.syntax_theme())?;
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

/// Read the generation's snapshot, including in render callbacks without a UI borrow.
fn current(lua: &Lua) -> Arc<Theme> {
    super::current_shared(lua).map_or_else(
        |_| crate::theme::default_baked().clone(),
        |shared| shared.appearance().current(),
    )
}

/// Share one snapshot across a style's references. Literal styles need no lookup.
pub(crate) fn groups(lua: &Lua) -> impl Fn(&str) -> Option<smelt_core::style::Style> + '_ {
    let theme = std::cell::OnceCell::new();
    move |name| theme.get_or_init(|| current(lua)).lookup(name)
}

/// Finish the declaration before projecting it onto a live or staged UI.
fn update(lua: &Lua, change: impl FnOnce(&mut Appearance) -> Option<Arc<Theme>>) -> LuaResult<()> {
    let shared = super::current_shared(lua)?;
    let changed = change(&mut shared.appearance());
    if let Some(theme) = changed {
        crate::lua::try_with_runtime_host(|host| host.show_theme(theme));
    }
    Ok(())
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table) -> LuaResult<()> {
    crate::lua::parse::register_style_doc();
    let m = LuaMod::public(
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

    m.declaration_fn(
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
            let is_light = super::current_shared(lua)?.appearance().base_is_light();
            let theme = crate::theme::compile(&spec, is_light)
                .map_err(|error| LuaError::RuntimeError(format!("theme.apply: {error}")))?;
            update(lua, |appearance| appearance.set_theme(theme))
        },
    )?;

    m.declaration_fn(
        "set",
        "Override a single highlight group's style. `style` is a \
`StyleDecl` table (`{ fg = 244, bold = true }`). The override \
sticks until the next `apply()` call. Session overrides from \
`set_session` still show over it.",
        &["group", "style"],
        |lua, (group, style): (String, StyleDecl)| -> LuaResult<()> {
            update(lua, |appearance| appearance.set_group(group, style))
        },
    )?;

    m.live_only_fn(
        "set_layer",
        "Atomically replace the style layer above the config theme. `spec` optionally replaces the base colorscheme. `patches` maps group names to partial styles; omitted properties track the underlying theme. References resolve at installation. The layer survives reload. Replacing it clears the choices made with `set_session`. Pass nil and an empty table to clear it.",
        &["spec", "patches"],
        |lua, (spec, patches): (Option<ThemeSpec>, std::collections::BTreeMap<String, crate::lua::parse::LuaStyle>)| -> LuaResult<()> {
            let is_light = super::current_shared(lua)?.appearance().base_is_light();
            let theme = spec.map(|spec| crate::theme::compile(&spec, is_light).map(Arc::new))
                .transpose().map_err(|error| LuaError::RuntimeError(format!("theme.set_layer: {error}")))?;
            update(lua, |appearance| appearance.set_session(Arc::new(ThemeLayer { theme, patches })))
        },
    )?;

    m.declaration_fn(
        "get",
        "Read the resolved `StyleDecl` for `group`. Unknown groups \
resolve to an empty table.",
        &["group"],
        |lua, group: String| -> LuaResult<mlua::Table> {
            let style = current(lua).lookup(&group).unwrap_or_default();
            crate::lua::parse::style_to_lua(lua, style)
        },
    )?;

    let styles = LuaMod::public(lua, smelt, "style", "Compose shared style values without resolving their theme references, or resolve a current style snapshot.", Tier::UiHost)?;
    styles.declaration_fn("resolve", "Validate a shared style and resolve its theme references. The result is a snapshot; keep references in long-lived views to follow theme changes.", &["style"], |lua, (style,): (crate::lua::parse::LuaStyle,)| {
        crate::lua::parse::style_to_lua(lua, style.resolve())
    })?;
    styles.declaration_fn("merge", "Return a fresh style table with patch fields over base fields. Strings become hl_group references; colors and explicit false stay unchanged. Neither input is modified. A patch hl_group replaces the base group reference, while other explicit base fields remain.", &["base", "patch"], |lua, (base, patch): (StyleValue, StyleValue)| -> LuaResult<mlua::Table> {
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

    m.declaration_fn(
        "rgb",
        "Resolve any color, or a theme group name such as `\"Comment\"`, to \
`{ r, g, b }` as the terminal shows it on `layer` (`\"fg\"` when omitted). The \
16 ANSI colors and the terminal default (`nil` or `false`) use the terminal's \
own palette when it reports one at startup, and the xterm palette otherwise. \
Use it to blend colors, for example in a paint.",
        &["color", "layer"],
        |lua, (color, layer): (mlua::Value, Option<LuaColorLayer>)| -> LuaResult<mlua::Table> {
            let layer = layer.unwrap_or(LuaColorLayer::Fg);
            let color = crate::lua::parse::color(&color, layer.into(), &groups(lua))
                .map_err(LuaError::RuntimeError)?;
            let (r, g, b) = smelt_core::palette::terminal().rgb(color, layer.into());
            lua.create_sequence_from([r, g, b])
        },
    )?;

    let host = LuaMod::extend(lua, m.tbl.clone(), "smelt.theme", Tier::Host);
    host.fn_(
        "current",
        "Describe the theme that shows: its colorscheme `name`, whether it is \
`light`, and its `syntax` theme. It reflects session overrides from \
`set_session`.",
        &[],
        |lua, ()| Ok(LuaCurrentTheme(current(lua))),
    )?;

    Ok(())
}
