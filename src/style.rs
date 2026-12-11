//! Terminal colour that respects `NO_COLOR` (https://no-color.org/).
//!
//! crossterm already drops colour codes when `NO_COLOR` is set, but it still
//! writes bold and reset codes. This trait has the same method names as
//! `crossterm::style::Stylize`, so a module switches by changing its `use`
//! line. With `NO_COLOR` set it prints the plain text and nothing else.

use crossterm::style::{Attribute, Color};
use std::fmt::{self, Display};
use std::sync::OnceLock;

/// False when `NO_COLOR` is set to any non-empty value.
pub fn color_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty()))
}

/// Text with an optional colour and bold, written plain when colour is off.
pub struct Paint<D> {
    content: D,
    fg: Option<Color>,
    bold: bool,
}

impl<D: Display> Display for Paint<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !color_enabled() || (self.fg.is_none() && !self.bold) {
            return write!(f, "{}", self.content);
        }
        let mut styled = crossterm::style::style(&self.content);
        if let Some(c) = self.fg {
            styled = crossterm::style::Stylize::with(styled, c);
        }
        if self.bold {
            styled = crossterm::style::Stylize::attribute(styled, Attribute::Bold);
        }
        write!(f, "{styled}")
    }
}

macro_rules! colors {
    ($($name:ident => $color:ident),* $(,)?) => {
        $(fn $name(self) -> Paint<Self> { self.with(Color::$color) })*
    };
}

pub trait Stylize: Display + Sized {
    fn with(self, color: Color) -> Paint<Self> {
        Paint {
            content: self,
            fg: Some(color),
            bold: false,
        }
    }
    fn bold(self) -> Paint<Self> {
        Paint {
            content: self,
            fg: None,
            bold: true,
        }
    }
    colors! {
        red => Red, green => Green, yellow => Yellow, blue => Blue, cyan => Cyan,
        dark_red => DarkRed, dark_green => DarkGreen, dark_yellow => DarkYellow,
        dark_cyan => DarkCyan, dark_grey => DarkGrey,
    }
}

// The same receivers crossterm's trait has, so method lookup (and
// auto-deref from `&String`, `Cow<str>` and the like) works as before.
impl Stylize for String {}
impl Stylize for char {}
impl Stylize for &str {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paint_without_style_is_the_plain_text() {
        let p = Paint {
            content: "x",
            fg: None,
            bold: false,
        };
        assert_eq!(p.to_string(), "x");
    }
}
