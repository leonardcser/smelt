//! Transcript model and its presentation IR: blocks and tool state, shared
//! content storage, markdown and stream parsing, syntax and diff highlighting,
//! and the builders that turn blocks into styled lines.

pub mod code_search;
pub mod content;
pub mod diff;
pub mod feed;
pub mod file_preview;
pub mod find;
pub mod hash;
pub mod image;
pub mod image_label;
mod older;
pub mod paused_timer;
mod syntax_cache;
pub mod tool_presentation;
pub mod transcript_content;
pub mod transcript_model;

pub use smelt_buffer::{attachment, buffer, style, theme};

/// Tells the host that background work made progress it should show.
#[derive(Clone)]
pub struct Wake(std::sync::Arc<dyn Fn() + Send + Sync>);

impl Wake {
    pub fn new(wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self(std::sync::Arc::new(wake))
    }

    pub fn wake(&self) {
        (self.0)()
    }
}

impl std::fmt::Debug for Wake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Wake")
    }
}
