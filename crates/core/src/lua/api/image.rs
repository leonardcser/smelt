//! `smelt.image` - image file detection and base64 data-URL loading.

use crate::lua::doc::Tier;
use crate::lua::module::LuaMod;
use crate::lua::{LuaJson, LuaShared};
use mlua::prelude::*;
use std::sync::Arc;

pub(super) fn register(lua: &Lua, smelt: &mlua::Table, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "image",
        "Image file detection and base64 data-URL loading.",
        Tier::Host,
    )?;
    m.fn_(
        "is_image_file",
        "Return `true` if `p` looks like an image file (matched by extension/sniffing).",
        &["p"],
        |_, p: String| Ok(protocol::image::is_image_file(&p)),
    )?;

    m.fn_(
        "mime_from_path",
        "Return the image MIME type inferred from `p`'s extension.",
        &["p"],
        |_, p: String| Ok(protocol::image::mime_from_path(&p).to_string()),
    )?;

    m.fn_(
        "is_supported_image_tool_result_mime",
        "Return `true` if image MIME type `mime` can be sent as a tool result image.",
        &["mime"],
        |_, mime: String| Ok(protocol::image::is_supported_image_tool_result_mime(&mime)),
    )?;

    m.fn_(
        "label_from_path",
        "Return a display label for an image path.",
        &["p"],
        |_, p: String| Ok(protocol::image::image_label_from_path(&p)),
    )?;

    let read = Arc::clone(shared);
    m.private_fn(
        "__read_as_data_url",
        &["path", "mime?"],
        move |_, (path, mime): (String, Option<String>)| -> LuaResult<u64> {
            Ok(read.start_blocking(move || match mime {
                Some(mime) => protocol::image::read_file_as_data_url(&path, &mime),
                None => protocol::image::read_image_as_data_url(&path),
            }))
        },
    )?;

    let display = Arc::clone(shared);
    m.private_fn(
        "__display_snapshot",
        &["path"],
        move |_, path: String| -> LuaResult<u64> {
            Ok(display.start_blocking(move || {
                let snapshot = smelt_transcript::image::display_snapshot(&path)?;
                LuaJson::new(serde_json::json!({
                    "data": snapshot.data,
                    "width": snapshot.width,
                    "height": snapshot.height,
                }))
            }))
        },
    )
}
