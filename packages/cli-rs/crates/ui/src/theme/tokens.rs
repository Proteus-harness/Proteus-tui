//! Semantic tokens for one resolved theme view.

use opentui::style::Color;

/// Which states an action or form field is in. [`Stateful::state`] picks the first set state in the order
/// disabled, pressed, focused, selected, hovered.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ActionStates {
    pub disabled: bool,
    pub pressed: bool,
    pub focused: bool,
    pub selected: bool,
    pub hovered: bool,
}

/// Field order drives both resolution and tone lookup. Spell out only differing TypeScript keys.
macro_rules! tokens {
    (@key $field:ident) => { stringify!($field) };
    (@key $field:ident $key:literal) => { $key };
    ($($(#[$meta:meta])* pub struct $name:ident $(<$arg:ident>)? {
        $(pub $field:ident: $ty:ty $(=> $key:literal)?,)*
    })*) => {$(
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub struct $name $(<$arg>)? {
            $(pub $field: $ty,)*
        }

        impl $(<$arg: Blank>)? Blank for $name $(<$arg>)? {
            fn blank() -> Self {
                Self { $($field: Blank::blank(),)* }
            }
        }

        impl $(<$arg: Colors>)? Colors for $name $(<$arg>)? {
            fn colors<'a>(&'a self, f: &mut impl FnMut(&'a Color)) {
                $(self.$field.colors(f);)*
            }

            fn named<'a>(&'a self, path: &mut String, f: &mut dyn FnMut(&str, &'a Color)) {
                let base = path.len();
                $(
                    push_key(path, tokens!(@key $field $($key)?));
                    self.$field.named(path, f);
                    path.truncate(base);
                )*
            }

            fn named_mut(&mut self, path: &mut String, f: &mut dyn FnMut(&str, &mut Color)) {
                let base = path.len();
                $(
                    push_key(path, tokens!(@key $field $($key)?));
                    self.$field.named_mut(path, f);
                    path.truncate(base);
                )*
            }
        }
    )*};
}

trait Blank {
    fn blank() -> Self;
}

impl Blank for Color {
    fn blank() -> Self {
        Color::TRANSPARENT
    }
}

fn push_key(path: &mut String, key: &str) {
    if !path.is_empty() {
        path.push('.');
    }
    path.push_str(key);
}

trait Colors {
    fn colors<'a>(&'a self, f: &mut impl FnMut(&'a Color));
    fn named<'a>(&'a self, path: &mut String, f: &mut dyn FnMut(&str, &'a Color));
    fn named_mut(&mut self, path: &mut String, f: &mut dyn FnMut(&str, &mut Color));
}

impl Colors for Color {
    fn colors<'a>(&'a self, f: &mut impl FnMut(&'a Color)) {
        f(self);
    }

    fn named<'a>(&'a self, path: &mut String, f: &mut dyn FnMut(&str, &'a Color)) {
        f(path, self);
    }

    fn named_mut(&mut self, path: &mut String, f: &mut dyn FnMut(&str, &mut Color)) {
        f(path, self);
    }
}

tokens! {
    pub struct Feedback<T> {
        pub error: T,
        pub warning: T,
        pub success: T,
        pub info: T,
    }

    /// A color per action state.
    pub struct Stateful {
        pub base: Color,
        pub disabled: Color,
        pub pressed: Color,
        pub focused: Color,
        pub selected: Color,
        pub hovered: Color,
    }

    pub struct Actions {
        pub primary: Stateful,
        pub secondary: Stateful,
        pub destructive: Stateful,
    }

    pub struct TextFeedback {
        pub base: Color,
        pub muted: Color,
    }

    /// A token group with one color, such as `border.base`.
    pub struct Base {
        pub base: Color,
    }

    pub struct Text {
        pub base: Color,
        pub muted: Color,
        pub faint: Color,
        pub selection: Color,
        pub action: Actions,
        pub formfield: Stateful,
        pub feedback: Feedback<TextFeedback>,
    }

    pub struct Raised {
        pub base: Color,
        pub high: Color,
        pub max: Color,
    }

    pub struct Background {
        pub base: Color,
        pub selection: Color,
        pub raised: Raised,
        pub action: Actions,
        pub formfield: Stateful,
        pub feedback: Feedback<Base>,
    }

    pub struct DiffText {
        pub added: Color,
        pub removed: Color,
        pub context: Color,
        pub hunk_header: Color => "hunkHeader",
    }

    pub struct DiffBackground {
        pub added: Color,
        pub removed: Color,
        pub context: Color,
    }

    pub struct DiffPair {
        pub added: Color,
        pub removed: Color,
    }

    pub struct DiffLineNumber {
        pub text: Color,
        pub background: DiffPair,
    }

    pub struct Diff {
        pub text: DiffText,
        pub background: DiffBackground,
        pub highlight: DiffPair,
        pub line_number: DiffLineNumber => "lineNumber",
    }

    pub struct FindText {
        pub current: Color,
    }

    pub struct FindBackground {
        pub r#match: Color => "match",
        pub current: Color,
    }

    pub struct Find {
        pub text: FindText,
        pub background: FindBackground,
    }

    pub struct Syntax {
        pub comment: Color,
        pub keyword: Color,
        pub function: Color,
        pub variable: Color,
        pub string: Color,
        pub number: Color,
        pub r#type: Color => "type",
        pub operator: Color,
        pub punctuation: Color,
    }

    pub struct Markdown {
        pub text: Color,
        pub heading: Color,
        pub link: Color,
        pub link_text: Color => "linkText",
        pub code: Color,
        pub block_quote: Color => "blockQuote",
        pub emphasis: Color,
        pub strong: Color,
        pub horizontal_rule: Color => "horizontalRule",
        pub list_item: Color => "listItem",
        pub list_enumeration: Color => "listEnumeration",
        pub image: Color,
        pub image_text: Color => "imageText",
        pub code_block: Color => "codeBlock",
    }

    /// The semantic tokens of one surface.
    pub struct Tokens {
        pub text: Text,
        pub background: Background,
        pub border: Base,
        pub scrollbar: Base,
        pub diff: Diff,
        pub find: Find,
        pub syntax: Syntax,
        pub markdown: Markdown,
    }
}

impl Stateful {
    pub fn state(&self, states: ActionStates) -> Color {
        [
            (states.disabled, self.disabled),
            (states.pressed, self.pressed),
            (states.focused, self.focused),
            (states.selected, self.selected),
            (states.hovered, self.hovered),
        ]
        .into_iter()
        .find_map(|(set, color)| set.then_some(color))
        .unwrap_or(self.base)
    }
}

// Keep one reusable path buffer per named visit. Longer future keys can still grow.
const PATH_CAPACITY: usize = 40;

impl Tokens {
    /// Every token transparent; the resolver fills it through [`Tokens::visit`].
    pub(crate) fn blank() -> Self {
        Blank::blank()
    }

    /// Calls `f` with every token and its TypeScript path, such as `text.action.primary.hovered`.
    pub fn visit(&mut self, f: &mut impl FnMut(&str, &mut Color)) {
        self.named_mut(&mut String::with_capacity(PATH_CAPACITY), f);
    }

    /// [`Tokens::visit`] without mutation.
    pub fn visit_ref<'a>(&'a self, f: &mut impl FnMut(&str, &'a Color)) {
        self.named(&mut String::with_capacity(PATH_CAPACITY), f);
    }

    /// Every token in [`Tokens::visit`] order, without its path.
    pub(crate) fn visit_colors<'a>(&'a self, f: &mut impl FnMut(&'a Color)) {
        self.colors(f);
    }

    /// The token at a TypeScript path.
    pub fn get(&self, path: &str) -> Option<&Color> {
        let mut found = None;
        self.visit_ref(&mut |name, color| {
            if name == path {
                found = Some(color);
            }
        });
        found
    }

    /// Every token with its TypeScript path, in [`Tokens::visit`] order.
    pub fn list(&self) -> Vec<(String, Color)> {
        let mut list = Vec::new();
        self.visit_ref(&mut |path, color| list.push((path.to_owned(), *color)));
        list
    }
}
