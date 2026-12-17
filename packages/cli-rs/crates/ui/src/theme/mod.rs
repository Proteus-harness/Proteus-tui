//! Resolves built-in, custom and terminal themes to semantic tokens.

mod catalog;
mod color;
mod discovery;
mod document;
mod resolve;
mod state;
mod system;
mod tokens;
mod v1;
mod v1_new;

use std::cell::OnceCell;
use std::ops::Deref;
use std::rc::Rc;

use opentui::style::Color;
pub use opentui::theme::ThemeMode;

pub use catalog::{Catalog, Loaded, ThemeSource, is_theme_source};
pub(crate) use color::contrast;
pub use color::{from_hex, tint};
pub use discovery::{config_directories, discover};
pub use state::{Effect, ModeSetting, ThemeError, ThemeState, ThemeStateOptions};
pub use system::{TerminalColors, generate_system, terminal_mode};
pub use tokens::{
    ActionStates, Actions, Background, Base, Diff, DiffBackground, DiffLineNumber, DiffPair, DiffText, Feedback, Find,
    FindBackground, FindText, Markdown, Raised, Stateful, Syntax, Text, TextFeedback, Tokens,
};

/// The hue steps, lightest role first: index 0 is step 100.
pub const STEPS: [u16; 9] = document::STEPS;

/// A raised surface whose tokens differ from the page's.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Surface {
    Dialog,
    DialogFooter,
}

/// One hue's nine steps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scale(pub [Color; 9]);

impl Scale {
    /// The color at `step` (100 to 900); other values clamp to the nearest step.
    pub fn step(&self, step: u16) -> Color {
        self.0[usize::from(step.clamp(100, 900) / 100 - 1)]
    }
}

/// Where a color sits on a hue scale.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HueSource<'a> {
    pub hue: &'a str,
    pub step: u16,
}

pub(crate) struct Views {
    pub hue: Vec<(String, Scale)>,
    pub categorical: Vec<Scale>,
    agent_palette: OnceCell<Vec<Color>>,
    /// The index into `hue` of each categorical scale.
    pub categorical_hues: Vec<usize>,
    /// Page, dialog, and dialog footer, in that order.
    surfaces: [Palette; 3],
}

type Origin = Option<(usize, usize)>;

#[derive(Clone)]
struct Palette {
    tokens: Tokens,
    /// Color lives in the token field. Keep only its source, in declaration order.
    origins: Vec<Origin>,
}

impl Palette {
    fn visit(&self, mut f: impl FnMut(&Color, &Origin)) {
        let mut origins = self.origins.iter();
        self.tokens.visit_colors(&mut |color| f(color, origins.next().expect("resolved token")));
    }
}

/// A resolved theme seen from one surface (`ResolvedTheme`). Dereferences to that surface's [`Tokens`]; cloning is
/// cheap.
#[derive(Clone)]
pub struct Theme {
    views: Rc<Views>,
    surface: usize,
}

impl Deref for Theme {
    type Target = Tokens;

    fn deref(&self) -> &Tokens {
        &self.views.surfaces[self.surface].tokens
    }
}

/// Equal when the surface and every color it can reach are, so a rebuild that resolves the same colors is not a
/// change.
impl PartialEq for Theme {
    fn eq(&self, other: &Self) -> bool {
        self.surface == other.surface
            && (Rc::ptr_eq(&self.views, &other.views)
                || (self.views.surfaces.iter().zip(&other.views.surfaces).all(|(a, b)| a.tokens == b.tokens)
                    && self.views.hue == other.views.hue
                    && self.views.categorical == other.views.categorical))
    }
}

impl std::fmt::Debug for Theme {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Theme").field("surface", &self.surface).field("tokens", &**self).finish_non_exhaustive()
    }
}

/// The theme a view paints in, shared with whoever switches it: views that keep one read it when they paint, so a
/// theme switch reaches them in place. Cloning shares it.
#[derive(Clone)]
pub struct Live(Rc<std::cell::RefCell<Theme>>);

impl Live {
    pub fn new(theme: Theme) -> Self {
        Self(Rc::new(std::cell::RefCell::new(theme)))
    }

    /// The current theme. Cheap: a theme clone shares its tokens.
    pub fn get(&self) -> Theme {
        self.0.borrow().clone()
    }

    pub fn set(&self, theme: Theme) {
        *self.0.borrow_mut() = theme;
    }
}

/// What a view paints from the theme, kept so a theme switch paints it again in place: each entry sets a widget's
/// colors and holds that widget, not the view. Cloning shares the list.
#[derive(Clone, Default)]
pub struct Paints(Rc<std::cell::RefCell<Vec<Paint>>>);

/// One [`Paints`] entry.
type Paint = Box<dyn Fn(&Theme)>;

impl Paints {
    /// Paints with `paint` in `theme` now, and again in the theme of each [`Self::restyle`].
    pub fn add(&self, theme: &Theme, paint: impl Fn(&Theme) + 'static) {
        paint(theme);
        self.0.borrow_mut().push(Box::new(paint));
    }

    /// Paints with `paint` in the theme of each [`Self::restyle`], for a widget built in the current theme already.
    pub fn keep(&self, paint: impl Fn(&Theme) + 'static) {
        self.0.borrow_mut().push(Box::new(paint));
    }

    /// Forgets every entry, for widgets that are gone.
    pub fn clear(&self) {
        self.0.borrow_mut().clear();
    }

    pub fn restyle(&self, theme: &Theme) {
        for paint in self.0.borrow().iter() {
            paint(theme);
        }
    }
}

impl Theme {
    fn new(views: Views) -> Self {
        Self { views: Rc::new(views), surface: 0 }
    }

    /// The same theme on a raised surface. Absolute: every view's surfaces are the page theme's.
    pub fn surface(&self, surface: Surface) -> Theme {
        let surface = match surface {
            Surface::Dialog => 1,
            Surface::DialogFooter => 2,
        };
        Theme { views: self.views.clone(), surface }
    }

    /// The page view.
    pub fn page(&self) -> Theme {
        Theme { views: self.views.clone(), surface: 0 }
    }

    /// Every named hue in definition order, the semantic `accent`, `interactive`, and `neutral` among them.
    pub fn hues(&self) -> &[(String, Scale)] {
        &self.views.hue
    }

    pub fn hue(&self, name: &str) -> Option<&Scale> {
        self.views.hue.iter().find(|(hue, _)| hue == name).map(|(_, scale)| scale)
    }

    pub fn accent(&self) -> &Scale {
        self.semantic("accent")
    }

    pub fn interactive(&self) -> &Scale {
        self.semantic("interactive")
    }

    pub fn neutral(&self) -> &Scale {
        self.semantic("neutral")
    }

    fn semantic(&self, name: &str) -> &Scale {
        // Every resolved theme defines the semantic hues; the schema and the migrations require them.
        self.hue(name).unwrap_or(&self.views.hue[0].1)
    }

    pub fn categorical(&self) -> &[Scale] {
        &self.views.categorical
    }

    /// The first occurrence of each categorical step-400 color, shared by agent surfaces.
    pub fn agent_palette(&self) -> &[Color] {
        self.views.agent_palette.get_or_init(|| {
            let mut palette = Vec::new();
            for color in self.categorical().iter().map(|scale| scale.step(400)) {
                if !palette.contains(&color) {
                    palette.push(color);
                }
            }
            palette
        })
    }

    /// The hue step `color` was read from. Like TypeScript, which matches by object identity, this takes a
    /// reference into the theme: a token field (on any surface) or a step of [`Theme::hues`] or
    /// [`Theme::categorical`]. A copy, a literal token, or a foreign color has no source.
    pub fn source(&self, color: &Color) -> Option<HueSource<'_>> {
        self.identity(color)
            .flatten()
            .map(|(hue, position)| HueSource { hue: &self.views.hue[hue].0, step: STEPS[position] })
    }

    /// `color` moved `amount` steps toward 100 on its hue, clamped. A reference into the theme shifts by its
    /// [`Theme::source`]. A copy shifts by value: by the tokens of that value on this surface, else on the
    /// others, else by the hue steps of that value, when they all move it alike. Otherwise it is unchanged.
    pub fn decrease(&self, color: &Color, amount: i32) -> Color {
        self.shift(color, -amount)
    }

    fn shift(&self, color: &Color, amount: i32) -> Color {
        let shifted = |tone: Origin| {
            tone.map_or(*color, |(hue, position)| {
                let position = (position as i32 + amount).clamp(0, STEPS.len() as i32 - 1) as usize;
                self.views.hue[hue].1.0[position]
            })
        };
        if let Some(tone) = self.identity(color) {
            return shifted(tone);
        }
        // `Color` is `Copy`, so callers copy tokens without noticing; TypeScript keeps the token object.
        for local in [true, false] {
            let mut first = None;
            let mut unanimous = true;
            for (surface, palette) in self.views.surfaces.iter().enumerate() {
                if (surface == self.surface) != local {
                    continue;
                }
                palette.visit(|token, origin| {
                    if unanimous && token == color {
                        let value = shifted(*origin);
                        unanimous = *first.get_or_insert(value) == value;
                    }
                });
            }
            if let Some(value) = first {
                return if unanimous { value } else { *color };
            }
        }
        let mut colors = self.steps().filter(|(step, _)| *step == color).map(|(_, origin)| shifted(Some(origin)));
        let Some(first) = colors.next() else { return *color };
        if colors.all(|c| c == first) { first } else { *color }
    }

    fn steps(&self) -> impl Iterator<Item = (&Color, (usize, usize))> {
        let named = self.views.hue.iter().map(|(_, scale)| scale).enumerate();
        let categorical =
            self.views.categorical.iter().zip(&self.views.categorical_hues).map(|(scale, hue)| (*hue, scale));
        named
            .chain(categorical)
            .flat_map(|(hue, scale)| scale.0.iter().enumerate().map(move |(step, color)| (color, (hue, step))))
    }

    /// A literal token still has identity (Some(None)); an external color has none.
    fn identity(&self, color: &Color) -> Option<Origin> {
        for palette in &self.views.surfaces {
            let mut found = None;
            palette.visit(|token, origin| {
                if std::ptr::eq(token, color) {
                    found = Some(*origin);
                }
            });
            if found.is_some() {
                return found;
            }
        }
        self.steps().find_map(|(step, origin)| std::ptr::eq(step, color).then_some(Some(origin)))
    }
}

pub(crate) fn mode_name(mode: ThemeMode) -> &'static str {
    v1::mode_name(mode)
}

/// A built-in or custom theme document resolved in `mode`, or in its first mode when it lacks `mode`.
pub(crate) fn resolve(document: &serde_json::Value, mode: ThemeMode) -> Result<(Theme, ThemeMode), String> {
    let (views, mode) = resolve::resolve_document(document, mode)?;
    Ok((Theme::new(views), mode))
}
