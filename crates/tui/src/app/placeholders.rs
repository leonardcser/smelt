//! The placeholders of the prompt and of other windows.
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// What windows show while they are empty. Only Lua sets it.
#[derive(Clone, Default)]
pub(crate) struct Placeholders {
    prompt_display: Arc<Mutex<Option<String>>>,
    text: HashMap<smelt_edit::WinId, String>,
}

impl Placeholders {
    pub(super) fn prompt_display(&self) -> Arc<Mutex<Option<String>>> {
        Arc::clone(&self.prompt_display)
    }

    pub(crate) fn text(&self, win: smelt_edit::WinId) -> Option<&str> {
        self.text.get(&win).map(String::as_str)
    }

    pub(crate) fn set_text(&mut self, win: smelt_edit::WinId, text: String) {
        debug_assert!(!text.is_empty());
        self.text.insert(win, text);
    }

    pub(crate) fn clear(&mut self, win: smelt_edit::WinId) {
        self.text.remove(&win);
    }

    /// Stage the placeholders of a candidate Lua generation, whose UI is
    /// `ui`: none, as only Lua sets them. The committed generation's
    /// placeholders are cleared from `ui`'s buffers.
    pub(crate) fn begin_lua_generation(&self, ui: &mut smelt_edit::Ui) -> Self {
        for &win in self.text.keys() {
            if let Some(buf) = ui.win_buf_mut(win) {
                crate::content::prompt_buf::set_placeholder_extmark(buf, None);
            }
        }
        Self {
            prompt_display: self.prompt_display(),
            text: HashMap::new(),
        }
    }

    pub(crate) fn retain_windows(&mut self, ui: &smelt_edit::Ui) {
        self.text.retain(|win, _| ui.win(*win).is_some());
    }

    pub(crate) fn sync_prompt_display(&self) -> bool {
        let text = self.text.get(&crate::app::PROMPT_WIN).cloned();
        let mut display = self
            .prompt_display
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if *display == text {
            return false;
        }
        *display = text;
        true
    }
}
