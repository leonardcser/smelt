//! Each Lua generation declares a theme over the terminal default. Only the
//! default and the session picks from `/theme` and `/color` survive a reload.

use crate::lua::parse::LuaStyle;
use smelt_core::theme::Theme;
use std::sync::Arc;

/// Compiled layer that survives Lua reloads.
#[derive(Default)]
pub(crate) struct ThemeLayer {
    pub(crate) theme: Option<Arc<Theme>>,
    pub(crate) patches: std::collections::BTreeMap<String, LuaStyle>,
}

impl ThemeLayer {
    /// The theme to show over `generation`.
    fn over(&self, generation: &Arc<Theme>) -> Arc<Theme> {
        let mut theme = self.theme.as_ref().unwrap_or(generation).clone();
        for (group, patch) in &self.patches {
            let base = theme.lookup(group).unwrap_or_default();
            Arc::make_mut(&mut theme).set(group, patch.apply(base));
        }
        theme
    }
}

pub(crate) struct Appearance {
    base: Arc<Theme>,
    declared: Arc<Theme>,
    session: Arc<ThemeLayer>,
    /// The snapshot shared by Lua, the UI and its buffers.
    current: Arc<Theme>,
}

impl Default for Appearance {
    fn default() -> Self {
        Self::new(crate::theme::default_baked().clone(), Arc::default())
    }
}

impl Appearance {
    fn new(base: Arc<Theme>, session: Arc<ThemeLayer>) -> Self {
        Self {
            current: session.over(&base),
            declared: base.clone(),
            base,
            session,
        }
    }

    pub(crate) fn next_generation(&self) -> Self {
        Self::new(self.base.clone(), self.session.clone())
    }

    pub(crate) fn set_background(&mut self, light: bool) -> Arc<Theme> {
        if self.base.is_light() != light {
            let base = Arc::new(crate::theme::default_baked_with_background(light));
            *self = Self::new(base, self.session.clone());
        }
        self.current()
    }

    pub(crate) fn base_is_light(&self) -> bool {
        self.base.is_light()
    }

    pub(crate) fn current(&self) -> Arc<Theme> {
        self.current.clone()
    }

    pub(crate) fn set_theme(&mut self, theme: Theme) -> Option<Arc<Theme>> {
        self.declared = Arc::new(theme);
        self.declaration_changed()
    }

    pub(crate) fn set_group(
        &mut self,
        group: String,
        style: crate::theme::StyleDecl,
    ) -> Option<Arc<Theme>> {
        let style = style.to_style(self.declared.is_light());
        if self.declared.lookup(&group) == Some(style) {
            return None;
        }
        Arc::make_mut(&mut self.declared).set(group, style);
        self.declaration_changed()
    }

    /// A session colorscheme hides declarations until the override is cleared.
    fn declaration_changed(&mut self) -> Option<Arc<Theme>> {
        if self.session.theme.is_some() {
            return None;
        }
        self.current = self.session.over(&self.declared);
        Some(self.current())
    }

    pub(crate) fn session(&self) -> Arc<ThemeLayer> {
        self.session.clone()
    }

    /// Return a fresh snapshot only if the session picks changed.
    pub(crate) fn set_session(&mut self, session: Arc<ThemeLayer>) -> Option<Arc<Theme>> {
        if Arc::ptr_eq(&self.session, &session) {
            return None;
        }
        self.current = session.over(&self.declared);
        self.session = session;
        Some(self.current())
    }
}
