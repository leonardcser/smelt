//! The theme the UI shows, in layers: the theme a Lua generation declares,
//! which starts from the default each generation, under the session's own
//! appearance picks from `/theme` and `/color`. The session layer belongs to
//! the host, so it wins over every generation and every hook, in any order.

use smelt_core::style::Color;
use smelt_core::theme::Theme;

/// The groups a session tint recolors: the slug pill, prompt bars and
/// statusline separator.
const TINTED_GROUPS: [(&str, TintLayer); 2] = [
    ("SmeltSlug", TintLayer::Bg),
    ("SmeltSeparator", TintLayer::Fg),
];

#[derive(Clone, Copy)]
enum TintLayer {
    Fg,
    Bg,
}

/// A colorscheme picked for the session.
#[derive(Clone)]
pub(crate) struct SessionTheme {
    pub(crate) name: String,
    pub(crate) theme: Theme,
}

/// Appearance picks that last for the session, across Lua reloads.
#[derive(Clone, Default)]
pub(crate) struct SessionAppearance {
    /// Replaces the generation's whole theme.
    pub(crate) theme: Option<SessionTheme>,
    /// Recolors [`TINTED_GROUPS`] over whichever theme shows.
    pub(crate) tint: Option<Color>,
}

impl SessionAppearance {
    /// The theme to show over `generation`.
    fn over(&self, generation: &Theme) -> Theme {
        let mut theme = self
            .theme
            .as_ref()
            .map_or(generation, |session| &session.theme)
            .clone();
        if let Some(tint) = self.tint {
            for (group, layer) in TINTED_GROUPS {
                let mut style = theme.lookup(group).unwrap_or_default();
                match layer {
                    TintLayer::Fg => style.fg = Some(tint),
                    TintLayer::Bg => style.bg = Some(tint),
                }
                theme.set(group, style);
            }
        }
        theme
    }
}

pub(crate) struct Appearance {
    /// The default colorscheme compiled for the terminal background.
    base: Theme,
    /// What the Lua generation declared; a loading candidate's while it loads.
    generation: Theme,
    session: SessionAppearance,
}

impl Appearance {
    pub(crate) fn new(base: Theme) -> Self {
        Self {
            generation: base.clone(),
            base,
            session: SessionAppearance::default(),
        }
    }

    pub(crate) fn base(&self) -> &Theme {
        &self.base
    }

    /// Replace the default, as the terminal background is known only once
    /// the terminal starts. No generation has declared a theme yet.
    pub(crate) fn set_base(&mut self, base: Theme) {
        self.generation = base.clone();
        self.base = base;
    }

    pub(crate) fn generation(&self) -> &Theme {
        &self.generation
    }

    pub(crate) fn set_generation(&mut self, theme: Theme) {
        self.generation = theme;
    }

    /// Install `theme` as the generation's, returning the one it replaces.
    pub(crate) fn swap_generation(&mut self, theme: Theme) -> Theme {
        std::mem::replace(&mut self.generation, theme)
    }

    pub(crate) fn session(&self) -> &SessionAppearance {
        &self.session
    }

    pub(crate) fn set_session(&mut self, session: SessionAppearance) {
        self.session = session;
    }

    /// The theme to show: the session's picks over the generation's theme.
    pub(crate) fn compose(&self) -> Theme {
        self.session.over(&self.generation)
    }
}
