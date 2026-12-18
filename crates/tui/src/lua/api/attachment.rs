//! Read-only attachment handles. Keep encoded data, pixels and the picture
//! cache native; Lua chooses when to prepare and display a picture.

use std::sync::Arc;

use smelt_buffer::attachment::Attachment;
use smelt_view::picture::{self, Align, Picture};

use super::buf::LuaBuf;
use mlua::prelude::*;
use smelt_core::lua::doc::{record_class, visibility_for_type};
use smelt_core::lua::lua_type::{LuaClassDecl, LuaType};
use smelt_core::lua::module::LuaMod;

struct LuaAttachment(Attachment);
struct LuaPicture(Arc<Picture>);

impl LuaType for LuaAttachment {
    fn lua_type() -> String {
        "smelt.prompt.Attachment".into()
    }
}

impl LuaType for LuaPicture {
    fn lua_type() -> String {
        "smelt.prompt.Picture".into()
    }
}

fn fit(image: &Attachment, cols: u16, rows: u16, align: Align) -> Option<Arc<Picture>> {
    picture::fitted(image.content_key(), cols, rows, align, || {
        smelt_transcript::image::decode_data_url(image.data_url())
    })
}

/// Speculative work must neither queue unbounded image references nor delay
/// a visible picture. The cache coalesces identical requests, including `fit`.
fn prewarm(
    image: &Attachment,
    cols: u16,
    rows: u16,
    align: Align,
) -> Option<tokio::task::JoinHandle<()>> {
    static WORKERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
    let runtime = tokio::runtime::Handle::try_current().ok()?;
    let permit = WORKERS.try_acquire().ok()?;
    let image = image.clone();
    Some(runtime.spawn_blocking(move || {
        let _permit = permit;
        fit(&image, cols, rows, align);
    }))
}

fn bounds((cols, rows, align): (u16, u16, Option<String>)) -> LuaResult<(u16, u16, Align)> {
    if cols == 0 || rows == 0 || u32::from(cols) * u32::from(rows) > 1_000_000 {
        return Err(LuaError::external(
            "expected a positive picture size of at most one million cells",
        ));
    }
    let align = match align.as_deref() {
        None | Some("top") => Align::Top,
        Some("bottom") => Align::Bottom,
        _ => {
            return Err(LuaError::external(
                "picture alignment must be top or bottom",
            ))
        }
    };
    Ok((cols, rows, align))
}

impl mlua::UserData for LuaAttachment {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("key", |_, this, ()| Ok(this.0.content_key() as i64));
        methods.add_method("fit", |_, this, args| {
            let (cols, rows, align) = bounds(args)?;
            Ok(fit(&this.0, cols, rows, align).map(LuaPicture))
        });
        methods.add_method("prewarm", |_, this, args| {
            let (cols, rows, align) = bounds(args)?;
            drop(prewarm(&this.0, cols, rows, align));
            Ok(())
        });
    }
}

impl mlua::UserData for LuaPicture {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("size", |_, this, ()| {
            Ok((this.0.cols(), this.0.rows().len()))
        });
        methods.add_method("buffer", |lua, this, ()| {
            let shared = super::current_shared(lua)?;
            let id = super::buf::create_or_open(&shared, None)?;
            crate::lua::with_ui_host(|host| {
                host.with_ui(|ui| {
                    let buf = ui
                        .buf_mut(id)
                        .ok_or_else(|| LuaError::external("picture buffer unavailable"))?;
                    buf.readonly = true;
                    this.0.write_to(buf);
                    Ok(LuaBuf { id })
                })
            })?
        });
    }
}

pub(super) fn register(m: &LuaMod<'_>) -> LuaResult<()> {
    record_class(LuaClassDecl {
        name: "smelt.prompt.Attachment",
        visibility: visibility_for_type("smelt.prompt.Attachment"),
        doc: "Immutable image attachment. The handle shares the original bytes even after an edit.",
        fields: smelt_core::class_methods! {
            "key" => fn() -> i64, "Opaque content key, shared by identical images.",
            "fit" => fn(cols: u16, rows: u16, align: Option<String>) -> Option<LuaPicture>, "Fit within a positive cell box without enlarging. Align within the cells at `top` (default) or `bottom`. Nil for an invalid image.",
            "prewarm" => fn(cols: u16, rows: u16, align: Option<String>) -> (), "Prepare the same cached picture as `fit` in the background. Best effort: skipped if both workers are busy.",
        },
    });
    record_class(LuaClassDecl {
        name: "smelt.prompt.Picture",
        visibility: visibility_for_type("smelt.prompt.Picture"),
        doc: "A fitted terminal image with graphics or half-block rows.",
        fields: smelt_core::class_methods! {
            "size" => fn() -> (u16, usize), "Return the picture's actual width and height in cells.",
            "buffer" => fn() -> LuaBuf, "Create a read-only buffer with the picture's rows and graphics metadata.",
        },
    });
    m.fn_("attachments", "Return image handles in prompt order. The `prompt_attachment` signal is nil except when the painted prompt caret is on a label. It then holds the image `key`, zero-based screen `row` and `col`, and terminal `width` and `height`.", &[], |_, ()| {
        Ok(crate::lua::try_with_ui_host(|host| host.with_ui(|ui| {
            ui.buf(crate::app::PROMPT_EDIT_BUF).map(|buf| buf.attachments.iter().cloned().map(LuaAttachment).collect::<Vec<_>>()).unwrap_or_default()
        })).unwrap_or_default())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn prewarmed_previews_are_cache_hits() {
        let mut png = Vec::new();
        image::RgbaImage::from_pixel(64, 32, image::Rgba([0, 128, 255, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let data_url = protocol::image::data_url_from_bytes(&png, "image/png");
        let attachment = Attachment::image("blue.png".into(), data_url.clone());
        prewarm(&attachment, 48, 12, Align::Bottom)
            .unwrap()
            .await
            .unwrap();
        // Same content, so the same cache key: a hit never decodes this one.
        let twin = Attachment::image("blue.png".into(), data_url);
        let picture = picture::fitted(twin.content_key(), 48, 12, Align::Bottom, || None)
            .expect("cached picture");
        assert_eq!((picture.cols(), picture.rows().len()), (8, 2));
    }
}
