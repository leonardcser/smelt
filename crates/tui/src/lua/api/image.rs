//! Image handles for prompt attachments and transcript images. Keep encoded
//! data, pixels and the picture cache native; Lua chooses when to prepare and
//! display a picture.

use std::sync::Arc;

use smelt_buffer::attachment::Attachment;
use smelt_view::picture::{Align, Image, Picture};

use super::buf::LuaBuf;
use mlua::prelude::*;
use smelt_core::lua::doc::{record_class, visibility_for_type, Tier};
use smelt_core::lua::lua_type::{LuaClassDecl, LuaType};
use smelt_core::lua::module::LuaMod;

pub(crate) struct LuaImage(pub(crate) Image);
struct LuaPicture(Arc<Picture>);

impl LuaType for LuaImage {
    fn lua_type() -> String {
        "smelt.image.Image".into()
    }
}

impl LuaType for LuaPicture {
    fn lua_type() -> String {
        "smelt.image.Picture".into()
    }
}

/// Speculative work must neither queue unbounded image references nor delay
/// a visible picture. The cache coalesces identical requests, including `fit`.
fn prewarm(
    image: &Image,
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
        image.fit(cols, rows, align);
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

impl mlua::UserData for LuaImage {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("key", |_, this, ()| Ok(this.0.key() as i64));
        methods.add_method("label", |_, this, ()| Ok(this.0.label().to_owned()));
        methods.add_method("fit", |_, this, args| {
            let (cols, rows, align) = bounds(args)?;
            Ok(this.0.fit(cols, rows, align).map(LuaPicture))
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
            let id = super::buf::create_or_open(&shared, Default::default())?;
            crate::lua::with_app(|app| {
                let buf = app
                    .ui
                    .buf_mut(id)
                    .ok_or_else(|| LuaError::external("picture buffer unavailable"))?;
                buf.readonly = true;
                this.0.write_to(buf);
                Ok(LuaBuf { id })
            })?
        });
    }
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table) -> LuaResult<()> {
    record_class(LuaClassDecl {
        name: "smelt.image.Image",
        visibility: visibility_for_type("smelt.image.Image"),
        doc: "An immutable image: a prompt attachment, a transcript image or one made with `smelt.image.new`. The handle keeps the original bytes, even after the prompt or transcript changes, so release it with the view that shows it.",
        fields: smelt_core::class_methods! {
            "smelt.image.Image";
            "key" => fn() -> i64, "Opaque content key, shared by identical images.",
            "label" => fn() -> String, "Name to show for the image, such as its file name.",
            "fit" => fn(cols: u16, rows: u16, align: Option<String>) -> Option<LuaPicture>, "Fit within a positive cell box without enlarging. Align within the cells at `top` (default) or `bottom`. Nil for an invalid image.",
            "prewarm" => fn(cols: u16, rows: u16, align: Option<String>) -> (), "Prepare the same cached picture as `fit` in the background. Best effort: skipped if both workers are busy.",
        },
    });
    record_class(LuaClassDecl {
        name: "smelt.image.Picture",
        visibility: visibility_for_type("smelt.image.Picture"),
        doc: "A fitted terminal image with graphics or half-block rows.",
        fields: smelt_core::class_methods! {
            "smelt.image.Picture";
            "size" => fn() -> (u16, usize), "Return the picture's actual width and height in cells.",
            "buffer" => fn() -> LuaBuf, "Create a read-only buffer with the picture's rows and graphics metadata.",
        },
    });
    LuaMod::extend(lua, smelt.get("image")?, "smelt.image", Tier::UiHost).fn_(
        "new",
        "Make an image to show from a `data:` URL, such as `smelt.image.read_as_data_url` returns. `label` is the name to show for it.",
        &["data_url", "label"],
        |_, (data_url, label): (String, String)| {
            Ok(LuaImage(Image::attachment(Attachment::image(label, data_url))))
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use smelt_view::picture;

    #[tokio::test]
    async fn prewarmed_previews_are_cache_hits() {
        let mut png = Vec::new();
        image::RgbaImage::from_pixel(64, 32, image::Rgba([0, 128, 255, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let data_url = protocol::image::data_url_from_bytes(&png, "image/png");
        let image = Image::attachment(Attachment::image("blue.png".into(), data_url.clone()));
        prewarm(&image, 48, 12, Align::Bottom)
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
