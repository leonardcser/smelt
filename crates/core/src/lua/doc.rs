//! Doc-collection registry for Lua FFI bindings.
//!
//! [`super::module::LuaMod`] is the entry point - every Lua module
//! constructs one and registers its functions via `.fn_(...)`. The
//! LuaCATS signature is *derived* from the closure's argument-tuple
//! and return types via [`super::lua_type::LuaType`] /
//! [`super::lua_type::LuaTypeTuple`], so it can never drift from the
//! actual mlua marshalling - drift becomes a compile error.
//!
//! `gen-lua-docs` reads [`snapshot`] after spinning up a
//! [`crate::lua::LuaRuntime`] (registration is the side-effect that
//! fills the registry; the closures themselves are never fired) and
//! emits LuaCATS stubs + Markdown reference pages.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;

use mlua::{FromLuaMulti, IntoLuaMulti, Lua, MaybeSend};

use super::lua_type::{LuaAliasDecl, LuaClassDecl, LuaType, LuaTypeTuple};

/// Which Lua-runtime tier a binding belongs to.
///
/// `Host` bindings (`smelt.fs`, `smelt.http`, `smelt.signal`, …) work without a
/// terminal UI. `UiHost` bindings (`smelt.win`, `smelt.theme`, `smelt.confirm`,
/// …) return a Lua error when invoked without an active terminal UI entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier {
    Host,
    UiHost,
}

#[derive(Clone, Copy)]
struct UiHostAvailability(fn() -> bool);

struct UiHostDeclarationContext(AtomicUsize);

/// Install the frontend-owned availability check applied to every UiHost binding.
pub fn install_ui_host_availability(lua: &Lua, available: fn() -> bool) {
    lua.set_app_data(UiHostAvailability(available));
}

/// Permit explicitly registered UI declarations during config and bootstrap
/// without making a terminal available to other UI calls.
pub fn with_ui_host_declarations<R>(lua: &Lua, body: impl FnOnce() -> R) -> R {
    if lua.app_data_ref::<UiHostDeclarationContext>().is_none() {
        lua.set_app_data(UiHostDeclarationContext(AtomicUsize::new(0)));
    }
    lua.app_data_ref::<UiHostDeclarationContext>()
        .expect("declaration context installed")
        .0
        .fetch_add(1, Ordering::AcqRel);

    struct Restore<'lua>(&'lua Lua);
    impl Drop for Restore<'_> {
        fn drop(&mut self) {
            if let Some(context) = self.0.app_data_ref::<UiHostDeclarationContext>() {
                context.0.fetch_sub(1, Ordering::AcqRel);
            }
        }
    }

    let _restore = Restore(lua);
    body()
}

fn ui_host_available(lua: &Lua) -> bool {
    lua.app_data_ref::<UiHostAvailability>()
        .is_some_and(|available| (available.0)())
}

fn ui_host_declarations_active(lua: &Lua) -> bool {
    lua.app_data_ref::<UiHostDeclarationContext>()
        .is_some_and(|context| context.0.load(Ordering::Acquire) > 0)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CallMode {
    Normal,
    Declaration,
    LiveOnly,
}

pub(super) fn ui_host_error(api: &str) -> mlua::Error {
    mlua::Error::RuntimeError(format!("{api} requires an active terminal UI"))
}

fn require_ui_host(lua: &Lua, api: &str, mode: CallMode) -> mlua::Result<()> {
    if ui_host_available(lua) || (mode == CallMode::Declaration && ui_host_declarations_active(lua))
    {
        Ok(())
    } else {
        Err(ui_host_error(api))
    }
}

impl Tier {
    pub fn from_annotation(value: &str) -> Option<Self> {
        match value {
            "host" => Some(Self::Host),
            "ui_host" => Some(Self::UiHost),
            _ => None,
        }
    }
}

/// Where a function runs when a UI calls it. A session always runs its own.
/// `bootstrap/remote.lua` builds what the UI calls instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Home {
    /// In the process that calls it.
    #[default]
    Caller,
    /// In the session, while the calling task waits.
    Session,
    /// Like `Session`, for a request with a guard that only the UI can check.
    Guarded,
    /// In the session. Outside a task it returns at once, and a failure becomes
    /// a notice.
    Change,
    /// In the UI, with the value that the session last sent.
    State,
    /// In the session. The UI answers at once with what it knows so far.
    Search,
    /// On the machine of the session, while the calling task waits.
    Machine,
    /// On the machine of the session, and shown by the UI.
    Program,
    /// In the process that calls it, as it keeps something open there. Fails if
    /// the session is on another machine.
    Stays,
}

impl Home {
    const NAMES: [(Self, &str); 9] = [
        (Self::Caller, "caller"),
        (Self::Session, "session"),
        (Self::Guarded, "guarded"),
        (Self::Change, "change"),
        (Self::State, "state"),
        (Self::Search, "search"),
        (Self::Machine, "machine"),
        (Self::Program, "program"),
        (Self::Stays, "stays"),
    ];

    /// The name that bundled Lua declares it by.
    pub fn name(self) -> &'static str {
        let named = Self::NAMES.iter().find(|(home, _)| *home == self);
        named.expect("every home has a name").1
    }

    pub fn from_name(name: &str) -> Option<Self> {
        let named = Self::NAMES.iter().find(|(_, known)| *known == name);
        named.map(|(home, _)| *home)
    }
}

/// Only public APIs appear in plugin documentation and completion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApiVisibility {
    Public,
    Internal,
}

impl ApiVisibility {
    pub fn is_user_facing(self) -> bool {
        self != Self::Internal
    }
}

/// Whether the VM's generation is live, as [`crate::lua::LuaShared::is_live`]
/// reports it. A candidate loads with the flag cleared; activation sets it.
pub(crate) struct Live(pub(crate) std::sync::Arc<AtomicBool>);

/// Whether `lua`'s generation is live. A VM without a generation is.
pub(crate) fn is_live(lua: &Lua) -> bool {
    lua.app_data_ref::<Live>()
        .is_none_or(|live| live.0.load(Ordering::Acquire))
}

pub(crate) fn require_live(lua: &Lua, api: &str) -> mlua::Result<()> {
    if !is_live(lua) {
        Err(mlua::Error::RuntimeError(format!(
            "{api} is unavailable while loading a Lua candidate"
        )))
    } else {
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct LuaFnMeta {
    pub module: &'static str,
    pub name: &'static str,
    pub doc: &'static str,
    pub sig: String,
    pub tier: Tier,
    pub visibility: ApiVisibility,
    /// An effect that raises while a generation loads, such as in a module
    /// body.
    pub live_only: bool,
}

/// Module-level documentation, attached by [`record_module_doc`].
/// Surfaces above the function list in the per-module markdown page
/// and as a top-of-file comment in the LuaCATS stub. `tier` is the
/// declared tier of the module; the page falls back to this when every
/// function is `__`-prefixed and filtered out of the rendered surface.
#[derive(Clone, Debug)]
pub struct LuaModuleMeta {
    pub module: &'static str,
    pub doc: &'static str,
    pub visibility: ApiVisibility,
}

static REGISTRY: Mutex<Vec<LuaFnMeta>> = Mutex::new(Vec::new());
static CLASSES: Mutex<Vec<LuaClassDecl>> = Mutex::new(Vec::new());
static ALIASES: Mutex<Vec<LuaAliasDecl>> = Mutex::new(Vec::new());
static MODULES: Mutex<Vec<LuaModuleMeta>> = Mutex::new(Vec::new());

pub fn record(meta: LuaFnMeta) {
    if let Ok(mut v) = REGISTRY.lock() {
        v.retain(|m| !(m.module == meta.module && m.name == meta.name));
        v.push(meta);
    }
}

pub fn snapshot() -> Vec<LuaFnMeta> {
    REGISTRY.lock().map(|v| v.clone()).unwrap_or_default()
}

/// Push a class declaration into the side-table. Called from the
/// `LuaType` impl emitted by `#[derive(LuaOpts)]` the first time the
/// type's `lua_type()` runs, so any opts struct that ends up in a
/// `LuaMod::fn_` sig is automatically discovered.
pub fn record_class(decl: LuaClassDecl) {
    if let Ok(mut v) = CLASSES.lock() {
        v.retain(|c| c.name != decl.name);
        v.push(decl);
    }
}

pub fn classes_snapshot() -> Vec<LuaClassDecl> {
    CLASSES.lock().map(|v| v.clone()).unwrap_or_default()
}

/// Push an alias declaration into the side-table. Called from the
/// `LuaType` impl emitted by `#[derive(LuaAlias)]`.
pub fn record_alias(decl: LuaAliasDecl) {
    if let Ok(mut v) = ALIASES.lock() {
        v.retain(|a| a.name != decl.name);
        v.push(decl);
    }
}

pub fn aliases_snapshot() -> Vec<LuaAliasDecl> {
    ALIASES.lock().map(|v| v.clone()).unwrap_or_default()
}

/// Attach a description and visibility to a Lua module.
/// Normally recorded automatically by `LuaMod`;
/// call directly only for bundled-Lua namespaces that do not have a Rust module
/// builder. Repeated calls for the same module replace the previous entry.
pub fn record_module_doc(module: &'static str, doc: &'static str, visibility: ApiVisibility) {
    if let Ok(mut v) = MODULES.lock() {
        v.retain(|m| m.module != module);
        v.push(LuaModuleMeta {
            module,
            doc,
            visibility,
        });
    }
}

pub fn modules_snapshot() -> Vec<LuaModuleMeta> {
    MODULES.lock().map(|v| v.clone()).unwrap_or_default()
}

/// Resolve a named class or alias to the most specific declared namespace.
/// Derived type declarations use this so their visibility cannot drift from
/// the module that owns them.
pub fn visibility_for_type(name: &str) -> ApiVisibility {
    MODULES
        .lock()
        .expect("Lua module registry poisoned")
        .iter()
        .filter(|module| {
            name == module.module
                || name
                    .strip_prefix(module.module)
                    .is_some_and(|suffix| suffix.starts_with('.'))
        })
        .max_by_key(|module| module.module.len())
        .unwrap_or_else(|| panic!("Lua type `{name}` has no owning module"))
        .visibility
}

#[allow(clippy::too_many_arguments)]
pub(super) fn register_fn_inner<F, A, R>(
    tbl: &mlua::Table,
    module: &'static str,
    name: &'static str,
    doc: &'static str,
    param_names: &[&'static str],
    lua: &Lua,
    f: F,
    tier: Tier,
    visibility: ApiVisibility,
    mode: CallMode,
) -> mlua::Result<()>
where
    F: Fn(&Lua, A) -> mlua::Result<R> + MaybeSend + 'static,
    A: FromLuaMulti + LuaTypeTuple,
    R: IntoLuaMulti + LuaType,
{
    assert_eq!(
        param_names.len(),
        A::ARITY,
        "param_names length ({}) does not match arity ({}) for {}.{}",
        param_names.len(),
        A::ARITY,
        module,
        name
    );
    let sig = format!("fun({}): {}", A::lua_param_list(param_names), R::lua_type());
    let api = format!("{module}.{name}");
    let function = lua.create_function(move |lua, args| {
        if mode == CallMode::LiveOnly {
            require_live(lua, &api)?;
        }
        if tier == Tier::UiHost {
            require_ui_host(lua, &api, mode)?;
        }
        f(lua, args)
    })?;
    tbl.set(name, function)?;
    record(LuaFnMeta {
        module,
        name,
        doc,
        sig,
        tier,
        visibility,
        live_only: mode == CallMode::LiveOnly,
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lua::module::LuaMod;

    #[test]
    fn live_only_functions_are_blocked_until_candidate_commit() {
        let lua = Lua::new();
        let module = LuaMod::own(
            &lua,
            lua.create_table().unwrap(),
            "smelt.effect_test",
            "Effect guard test module.",
            Tier::Host,
        );
        module
            .live_only_fn("effect", "Direct effect.", &[], |_, ()| Ok(()))
            .unwrap();

        let live = std::sync::Arc::new(AtomicBool::new(false));
        lua.set_app_data(Live(std::sync::Arc::clone(&live)));
        let effect: mlua::Function = module.tbl.get("effect").unwrap();
        assert!(effect
            .call::<()>(())
            .unwrap_err()
            .to_string()
            .contains("smelt.effect_test.effect is unavailable while loading a Lua candidate"));
        live.store(true, Ordering::Release);
        effect.call::<()>(()).unwrap();
    }

    #[test]
    fn ui_host_and_private_storage_are_enforced() {
        let lua = Lua::new();
        let module = LuaMod::own(
            &lua,
            lua.create_table().unwrap(),
            "smelt.ui_test",
            "UI test module.",
            Tier::UiHost,
        );
        module
            .fn_("visible", "Visible call.", &[], |_, ()| Ok("visible"))
            .unwrap();
        module
            .private_fn("hidden", &[], |_, ()| Ok("hidden"))
            .unwrap();
        module
            .private_metamethod("__call", &[], |_, ()| Ok("metamethod"))
            .unwrap();

        let visible: mlua::Function = module.tbl.get("visible").unwrap();
        assert!(visible.call::<String>(()).is_err());
        module
            .declaration_fn("declare", "Config declaration.", &[], |_, ()| Ok(()))
            .unwrap();
        let declare: mlua::Function = module.tbl.get("declare").unwrap();
        with_ui_host_declarations(&lua, || {
            assert!(visible.call::<String>(()).is_err());
            declare.call::<()>(()).unwrap();
        });
        assert!(declare.call::<()>(()).is_err());
        assert!(matches!(
            module.tbl.raw_get::<mlua::Value>("hidden").unwrap(),
            mlua::Value::Nil
        ));
        let hidden =
            crate::lua::module::internal_api_function(&lua, "smelt.ui_test", "hidden").unwrap();
        assert!(
            crate::lua::module::internal_api_function(&lua, "smelt.missing", "hidden")
                .unwrap_err()
                .to_string()
                .contains("Internal Lua API module is not registered: smelt.missing")
        );
        let internal = crate::lua::module::internal_api_root(&lua).unwrap();
        assert!(matches!(
            internal.raw_get::<mlua::Value>("missing").unwrap(),
            mlua::Value::Nil
        ));
        install_ui_host_availability(&lua, || true);
        assert_eq!(hidden.call::<String>(()).unwrap(), "hidden");
        assert!(matches!(
            module.tbl.raw_get::<mlua::Value>("__call").unwrap(),
            mlua::Value::Function(_)
        ));
    }
}
