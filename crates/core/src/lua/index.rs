//! Positions of rows and items, which Lua counts from 1.

use mlua::prelude::*;

use super::lua_type::{LuaType, Scalar};

/// A position held from 0 in Rust and passed from 1 in Lua.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LuaIndex(pub usize);

impl LuaType for LuaIndex {
    fn lua_type() -> String {
        "integer".into()
    }

    fn scalar() -> Option<Scalar> {
        Some(Scalar::Integer)
    }
}

impl serde::Serialize for LuaIndex {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        (self.0 as u64).saturating_add(1).serialize(serializer)
    }
}

impl FromLua for LuaIndex {
    fn from_lua(value: LuaValue, lua: &Lua) -> LuaResult<Self> {
        usize::from_lua(value, lua)?
            .checked_sub(1)
            .map(Self)
            .ok_or_else(|| LuaError::external("expected a position from 1, got 0"))
    }
}

impl IntoLua for LuaIndex {
    fn into_lua(self, lua: &Lua) -> LuaResult<LuaValue> {
        self.0.saturating_add(1).into_lua(lua)
    }
}
