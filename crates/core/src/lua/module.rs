//! Path-tracking module builder for the Lua FFI surface.
//!
//! Every `LuaMod` carries its full dotted path (`smelt.http.cache`) and
//! the tier it belongs to. Sub-modules are created with `.sub(name, doc)`
//! and derive their path by concatenation - the path string appears once,
//! at module creation, and the matching `record_module_doc` call fires
//! automatically. Function registration goes through
//! `.fn_(name, doc, params, f)`; the LuaCATS signature is derived from
//! the Rust closure's argument-tuple and return types so drift becomes a
//! compile error.

use mlua::{FromLuaMulti, IntoLua, IntoLuaMulti, Lua, MaybeSend};
use std::sync::{Mutex, OnceLock};

use super::doc::{record_module_doc, register_fn_inner, ApiVisibility, CallMode, Home, Tier};
use super::lua_type::{LuaType, LuaTypeTuple};

const INTERNAL_API_REGISTRY: &str = "__smelt_internal_api";

/// Where public functions run, as `{ ["fs.read"] = "machine" }`. One that is
/// absent runs where it is called.
const HOMES: &str = "smelt.remote.homes";

/// Declare that the public function `smelt.<path>` runs at `home`.
pub(super) fn declare_home(lua: &Lua, path: &str, home: Home) -> mlua::Result<()> {
    internal_api_table(lua, HOMES)?.raw_set(path, home.name())
}

fn internal_api_suffix(path: &str) -> mlua::Result<&str> {
    if path == "smelt" {
        Ok("")
    } else if let Some(suffix) = path.strip_prefix("smelt.") {
        Ok(suffix)
    } else {
        Err(mlua::Error::external(format!(
            "Internal Lua API path must be `smelt` or start with `smelt.`: {path}"
        )))
    }
}

/// Return the VM-private root that mirrors the public `smelt` namespace for
/// bundled implementation capabilities. The table lives only in the registry;
/// ordinary config and plugin chunks never receive a reference to it.
pub fn internal_api_root(lua: &Lua) -> mlua::Result<mlua::Table> {
    match lua.named_registry_value::<mlua::Value>(INTERNAL_API_REGISTRY)? {
        mlua::Value::Table(root) => Ok(root),
        mlua::Value::Nil => {
            let root = lua.create_table()?;
            lua.set_named_registry_value(INTERNAL_API_REGISTRY, root.clone())?;
            Ok(root)
        }
        other => Err(mlua::Error::external(format!(
            "Internal Lua API registry is {}, expected table",
            other.type_name()
        ))),
    }
}

/// Resolve or create an Internal module table for a canonical `smelt.*` path.
pub fn internal_api_table(lua: &Lua, path: &str) -> mlua::Result<mlua::Table> {
    let mut table = internal_api_root(lua)?;
    for part in internal_api_suffix(path)?
        .split('.')
        .filter(|part| !part.is_empty())
    {
        let value = table.raw_get::<mlua::Value>(part)?;
        table = match value {
            mlua::Value::Nil => {
                let child = lua.create_table()?;
                table.raw_set(part, child.clone())?;
                child
            }
            mlua::Value::Table(child) => child,
            other => {
                return Err(mlua::Error::external(format!(
                    "Internal Lua API path component `{part}` is {}, expected table",
                    other.type_name()
                )))
            }
        };
    }
    Ok(table)
}

fn find_internal_api_table(lua: &Lua, path: &str) -> mlua::Result<Option<mlua::Table>> {
    let mut table = match lua.named_registry_value::<mlua::Value>(INTERNAL_API_REGISTRY)? {
        mlua::Value::Table(root) => root,
        mlua::Value::Nil => return Ok(None),
        other => {
            return Err(mlua::Error::external(format!(
                "Internal Lua API registry is {}, expected table",
                other.type_name()
            )))
        }
    };
    for part in internal_api_suffix(path)?
        .split('.')
        .filter(|part| !part.is_empty())
    {
        table = match table.raw_get::<mlua::Value>(part)? {
            mlua::Value::Table(child) => child,
            mlua::Value::Nil => return Ok(None),
            other => {
                return Err(mlua::Error::external(format!(
                    "Internal Lua API path component `{part}` is {}, expected table",
                    other.type_name()
                )))
            }
        };
    }
    Ok(Some(table))
}

/// Resolve one callable from the VM-private Internal capability tree without
/// creating missing module tables.
pub fn internal_api_function(lua: &Lua, module: &str, name: &str) -> mlua::Result<mlua::Function> {
    let table = find_internal_api_table(lua, module)?.ok_or_else(|| {
        mlua::Error::external(format!(
            "Internal Lua API module is not registered: {module}"
        ))
    })?;
    table.raw_get(name)
}

fn chunk_environment(lua: &Lua) -> mlua::Result<mlua::Table> {
    let env = lua.create_table()?;
    let globals = lua.globals();
    let metatable = lua.create_table()?;
    metatable.raw_set("__index", globals.clone())?;
    metatable.raw_set("__newindex", globals)?;
    env.set_metatable(Some(metatable))?;
    Ok(env)
}

/// A chunk environment for trusted bundled Lua. Public names still resolve
/// through globals, while Internal capabilities are available only through the
/// environment-local `__smelt_internal` binding. Global assignments retain
/// their normal behavior by forwarding through `__newindex`.
pub fn bundled_chunk_environment(lua: &Lua) -> mlua::Result<mlua::Table> {
    let env = chunk_environment(lua)?;
    env.raw_set("__smelt_internal", internal_api_root(lua)?)?;
    Ok(env)
}

/// Bootstrap environment for bundled Lua. Internal capabilities are attached
/// only for sources from the trusted runtime root.
pub fn bootstrap_chunk_environment(lua: &Lua, trusted: bool) -> mlua::Result<mlua::Table> {
    let env = chunk_environment(lua)?;
    if trusted {
        env.raw_set("__smelt_internal", internal_api_root(lua)?)?;
    }
    Ok(env)
}

/// A live Lua module under construction. The `tbl` is already attached
/// to its parent; `path` is the dotted path stored in the doc registry.
/// Its functions run where they are called, unless [`LuaMod::at`] says so.
pub struct LuaMod<'a> {
    pub tbl: mlua::Table,
    lua: &'a Lua,
    path: &'static str,
    tier: Tier,
    home: Home,
    visibility: ApiVisibility,
}

#[derive(Clone, Copy)]
enum FunctionTarget {
    Facade,
    Private,
    Metamethod,
}

impl<'a> LuaMod<'a> {
    /// A module for bundled code only: its functions live under
    /// `__smelt_internal.<name>` and no public `smelt.<name>` table exists.
    pub fn internal(
        lua: &'a Lua,
        name: &'static str,
        doc: &'static str,
        tier: Tier,
    ) -> mlua::Result<Self> {
        let path: &'static str = intern_path(format!("smelt.{name}"));
        let tbl = internal_api_table(lua, path)?;
        record_module_doc(path, doc, ApiVisibility::Internal);
        Ok(Self {
            tbl,
            lua,
            path,
            tier,
            home: Home::Caller,
            visibility: ApiVisibility::Internal,
        })
    }

    /// The same module, whose public functions registered through it run at
    /// `home`.
    pub fn at(&self, home: Home) -> Self {
        Self {
            tbl: self.tbl.clone(),
            home,
            ..*self
        }
    }

    /// Attach a fresh module named `name` directly under the `smelt` root.
    pub fn public(
        lua: &'a Lua,
        smelt: &mlua::Table,
        name: &'static str,
        doc: &'static str,
        tier: Tier,
    ) -> mlua::Result<Self> {
        let path = intern_path(format!("smelt.{name}"));
        let tbl = lua.create_table()?;
        smelt.set(name, tbl.clone())?;
        Ok(Self::own(lua, tbl, path, doc, tier))
    }

    /// Extend an existing public table from another tier.
    pub fn extend(lua: &'a Lua, tbl: mlua::Table, path: &'static str, tier: Tier) -> Self {
        Self {
            tbl,
            lua,
            path,
            tier,
            home: Home::Caller,
            visibility: ApiVisibility::Public,
        }
    }

    /// Declare an existing table as a public module.
    pub fn own(
        lua: &'a Lua,
        tbl: mlua::Table,
        path: &'static str,
        doc: &'static str,
        tier: Tier,
    ) -> Self {
        record_module_doc(path, doc, ApiVisibility::Public);
        Self::extend(lua, tbl, path, tier)
    }

    /// Add a sub-module inheriting the parent's tier, home and visibility.
    pub fn sub(&self, name: &'static str, doc: &'static str) -> mlua::Result<LuaMod<'a>> {
        let visibility = self.visibility;
        let path: &'static str = intern_path(format!("{}.{name}", self.path));
        let tbl = if visibility == ApiVisibility::Internal {
            internal_api_table(self.lua, path)?
        } else {
            let tbl = self.lua.create_table()?;
            self.tbl.set(name, tbl.clone())?;
            tbl
        };
        record_module_doc(path, doc, visibility);
        Ok(LuaMod {
            tbl,
            lua: self.lua,
            path,
            tier: self.tier,
            home: self.home,
            visibility,
        })
    }

    fn register<F, A, R>(
        &self,
        target: FunctionTarget,
        name: &'static str,
        doc: &'static str,
        params: &[&'static str],
        mode: CallMode,
        f: F,
    ) -> mlua::Result<()>
    where
        F: Fn(&Lua, A) -> mlua::Result<R> + MaybeSend + 'static,
        A: FromLuaMulti + LuaTypeTuple,
        R: IntoLuaMulti + LuaType,
    {
        let (table, visibility) = match target {
            FunctionTarget::Facade => (self.tbl.clone(), self.visibility),
            FunctionTarget::Private => (
                internal_api_table(self.lua, self.path)?,
                ApiVisibility::Internal,
            ),
            FunctionTarget::Metamethod => (self.tbl.clone(), ApiVisibility::Internal),
        };
        if self.home != Home::Caller && visibility == ApiVisibility::Public {
            let module = internal_api_suffix(self.path)?;
            declare_home(self.lua, &format!("{module}.{name}"), self.home)?;
        }
        register_fn_inner(
            &table, self.path, name, doc, params, self.lua, f, self.tier, visibility, mode,
        )
    }

    /// Register a Lua function at `<self.path>.<name>`. Trait bounds derive the
    /// LuaCATS signature from the Rust types, so signature drift becomes a
    /// compile error.
    pub fn fn_<F, A, R>(
        &self,
        name: &'static str,
        doc: &'static str,
        params: &[&'static str],
        f: F,
    ) -> mlua::Result<()>
    where
        F: Fn(&Lua, A) -> mlua::Result<R> + MaybeSend + 'static,
        A: FromLuaMulti + LuaTypeTuple,
        R: IntoLuaMulti + LuaType,
    {
        self.register(
            FunctionTarget::Facade,
            name,
            doc,
            params,
            CallMode::Normal,
            f,
        )
    }

    /// A UI binding that also works while evaluating config without a terminal.
    pub fn declaration_fn<F, A, R>(
        &self,
        name: &'static str,
        doc: &'static str,
        params: &[&'static str],
        f: F,
    ) -> mlua::Result<()>
    where
        F: Fn(&Lua, A) -> mlua::Result<R> + MaybeSend + 'static,
        A: FromLuaMulti + LuaTypeTuple,
        R: IntoLuaMulti + LuaType,
    {
        self.register(
            FunctionTarget::Facade,
            name,
            doc,
            params,
            CallMode::Declaration,
            f,
        )
    }

    /// Set the value field `<self.path>.<name>` and document it as type `ty`.
    pub fn value(
        &self,
        name: &'static str,
        doc: &'static str,
        ty: &str,
        value: impl IntoLua,
    ) -> mlua::Result<()> {
        self.tbl.set(name, value)?;
        super::doc::record(super::doc::LuaFnMeta {
            module: self.path,
            name,
            doc,
            sig: ty.to_string(),
            tier: self.tier,
            visibility: self.visibility,
            live_only: false,
        });
        Ok(())
    }

    /// Register a direct effect that is unavailable while a replacement Lua
    /// generation is being evaluated.
    pub fn live_only_fn<F, A, R>(
        &self,
        name: &'static str,
        doc: &'static str,
        params: &[&'static str],
        f: F,
    ) -> mlua::Result<()>
    where
        F: Fn(&Lua, A) -> mlua::Result<R> + MaybeSend + 'static,
        A: FromLuaMulti + LuaTypeTuple,
        R: IntoLuaMulti + LuaType,
    {
        self.register(
            FunctionTarget::Facade,
            name,
            doc,
            params,
            CallMode::LiveOnly,
            f,
        )
    }

    /// Register an Internal implementation hook consumed by bundled Lua. The
    /// callable is stored only in the VM-private capability tree.
    pub fn private_fn<F, A, R>(
        &self,
        name: &'static str,
        params: &[&'static str],
        f: F,
    ) -> mlua::Result<()>
    where
        F: Fn(&Lua, A) -> mlua::Result<R> + MaybeSend + 'static,
        A: FromLuaMulti + LuaTypeTuple,
        R: IntoLuaMulti + LuaType,
    {
        self.register(
            FunctionTarget::Private,
            name,
            "Bundled runtime implementation hook.",
            params,
            CallMode::Normal,
            f,
        )
    }

    pub fn private_declaration_fn<F, A, R>(
        &self,
        name: &'static str,
        params: &[&'static str],
        f: F,
    ) -> mlua::Result<()>
    where
        F: Fn(&Lua, A) -> mlua::Result<R> + MaybeSend + 'static,
        A: FromLuaMulti + LuaTypeTuple,
        R: IntoLuaMulti + LuaType,
    {
        self.register(
            FunctionTarget::Private,
            name,
            "Bundled runtime implementation hook.",
            params,
            CallMode::Declaration,
            f,
        )
    }

    pub fn private_live_only_fn<F, A, R>(
        &self,
        name: &'static str,
        params: &[&'static str],
        f: F,
    ) -> mlua::Result<()>
    where
        F: Fn(&Lua, A) -> mlua::Result<R> + MaybeSend + 'static,
        A: FromLuaMulti + LuaTypeTuple,
        R: IntoLuaMulti + LuaType,
    {
        self.register(
            FunctionTarget::Private,
            name,
            "Bundled runtime implementation hook.",
            params,
            CallMode::LiveOnly,
            f,
        )
    }

    /// Install an Internal metamethod on an unexposed metatable. Unlike
    /// namespace capabilities, the callable must remain on `self.tbl` so Lua's
    /// metatable dispatch can reach it.
    pub fn private_metamethod<F, A, R>(
        &self,
        name: &'static str,
        params: &[&'static str],
        f: F,
    ) -> mlua::Result<()>
    where
        F: Fn(&Lua, A) -> mlua::Result<R> + MaybeSend + 'static,
        A: FromLuaMulti + LuaTypeTuple,
        R: IntoLuaMulti + LuaType,
    {
        self.register(
            FunctionTarget::Metamethod,
            name,
            "Internal metatable implementation.",
            params,
            CallMode::Normal,
            f,
        )
    }
}

/// Intern a generated module path for the process lifetime. Lua runtimes are
/// recreated during reloads and tests, so retaining one copy per distinct path
/// keeps the documentation registry's static references bounded.
fn intern_path(s: String) -> &'static str {
    static PATHS: OnceLock<Mutex<Vec<&'static str>>> = OnceLock::new();
    let mut paths = PATHS
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .expect("Lua module path interner poisoned");
    if let Some(path) = paths.iter().copied().find(|path| *path == s) {
        return path;
    }
    let path = Box::leak(s.into_boxed_str());
    paths.push(path);
    path
}
