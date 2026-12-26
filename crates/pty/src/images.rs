//! The images of a program, which it sends with the kitty graphics protocol and
//! shows with [placeholders](kitty::PLACEHOLDER). Other ways to place an image
//! are not understood.

use std::collections::HashMap;
use std::sync::Arc;

use smelt_style::image::RasterImage;
use smelt_term::kitty;

/// The images that a program can show, by the IDs it gave them.
#[derive(Default)]
pub(crate) struct Images {
    images: HashMap<u32, Arc<RasterImage>>,
    arriving: Option<Arriving>,
}

/// An image whose rest is yet to come.
struct Arriving {
    id: u32,
    size: (u16, u16),
    png_base64: String,
}

impl Images {
    /// Takes the string sequence `sequence`, if it is about images. Returns the
    /// answer to one that asks whether the terminal shows them.
    pub(crate) fn receive(&mut self, sequence: &[u8]) -> Option<String> {
        let command = sequence.strip_prefix(b"\x1b_G")?;
        let command = std::str::from_utf8(command.strip_suffix(b"\x1b\\")?).ok()?;
        let (keys, data) = command.split_once(';').unwrap_or((command, ""));
        let key = |name: &str| {
            let mut keys = keys.split(',').filter_map(|key| key.split_once('='));
            keys.find_map(|(key, value)| (key == name).then_some(value))
        };
        let number = |name| key(name).and_then(|value| value.parse::<u32>().ok());
        let id = number("i").unwrap_or(0);
        let has_placeholders = key("U") == Some("1");
        match key("a") {
            Some("q") if has_placeholders => return Some(format!("\x1b_Gi={id};OK\x1b\\")),
            Some("T") if has_placeholders && key("f") == Some("100") => {
                let cells = |name| number(name).and_then(|cells| cells.try_into().ok());
                self.arriving = Some(Arriving {
                    id,
                    size: (cells("c").unwrap_or(0), cells("r").unwrap_or(0)),
                    png_base64: String::new(),
                });
            }
            Some("d") if key("d") == Some("I") => {
                self.images.remove(&id);
                return None;
            }
            None => {}
            _ => return None,
        }
        let arriving = self.arriving.as_mut()?;
        if arriving.png_base64.len() + data.len() <= kitty::MAX_PNG_BASE64 {
            arriving.png_base64.push_str(data);
        } else {
            // What is left of it goes nowhere.
            self.arriving = None;
        }
        if key("m") != Some("1") {
            self.arrived();
        }
        None
    }

    fn arrived(&mut self) {
        let Some(Arriving {
            id,
            size: (cols, rows),
            png_base64,
        }) = self.arriving.take()
        else {
            return;
        };
        // One sent again keeps its place in the terminal around this one.
        let is_known = self.images.get(&id).is_some_and(|known| {
            (known.cols, known.rows) == (cols, rows) && *known.png_base64 == *png_base64
        });
        if !is_known {
            self.images.remove(&id);
            let own = kitty::next_image_id();
            let image = kitty::register_image(own, png_base64.into(), cols, rows);
            self.images.extend(image.map(|image| (id, image)));
        }
    }

    pub(crate) fn get(&self, id: u32) -> Option<&Arc<RasterImage>> {
        self.images.get(&id)
    }

    pub(crate) fn clear(&mut self) {
        self.images.clear();
        self.arriving = None;
    }

    /// The output that gives another terminal these images.
    pub(crate) fn restore(&self, out: &mut Vec<u8>) {
        for (id, image) in &self.images {
            let size = (image.cols, image.rows);
            out.extend(kitty::transmission(*id, size, &image.png_base64, true).flatten());
        }
        if let Some(Arriving {
            id,
            size,
            png_base64,
        }) = &self.arriving
        {
            out.extend(kitty::transmission(*id, *size, png_base64, false).flatten());
        }
    }
}
