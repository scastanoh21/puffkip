//! Shared palette, styles and terminal lifecycle for Puffkip's interactive
//! screens: the dashboard, Groups, Settings and the setup checklist.
//!
//! Soft RGB palette: mint health, cyan signal, amber attention, slate borders
//! and a petrol-blue selection wash. `NO_COLOR` collapses every accent to a
//! plain style while bold and reverse emphasis stay readable.

use std::{ffi::OsStr, io};

use crossterm::{
    cursor,
    event::{KeyEvent, KeyEventKind},
    execute,
    terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::style::{Color, Modifier, Style};

pub(crate) const MINT: Color = Color::Rgb(105, 223, 179);
pub(crate) const CYAN: Color = Color::Rgb(100, 206, 231);
pub(crate) const AMBER: Color = Color::Rgb(244, 188, 107);
pub(crate) const SLATE: Color = Color::Rgb(92, 118, 148);
pub(crate) const SLATE_DIM: Color = Color::Rgb(58, 78, 104);
pub(crate) const PETROL: Color = Color::Rgb(16, 54, 72);
pub(crate) const INK: Color = Color::Rgb(228, 238, 246);
pub(crate) const MUTED_INK: Color = Color::Rgb(128, 150, 172);
/// Full-screen backdrop and raised panel used by the Settings editor.
pub(crate) const BACKDROP: Color = Color::Rgb(9, 20, 29);
pub(crate) const PANEL: Color = Color::Rgb(13, 30, 43);

/// Brand signature drawn before the product name.
pub(crate) const SIGNATURE: [char; 4] = ['▂', '▄', '▆', '█'];

/// Colour-aware style factory. With `color` off every accent is plain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Theme {
    pub(crate) color: bool,
}

impl Default for Theme {
    fn default() -> Self {
        Self { color: true }
    }
}

impl Theme {
    pub(crate) fn new(color: bool) -> Self {
        Self { color }
    }

    pub(crate) fn from_env() -> Self {
        Self::new(color_enabled(std::env::var_os("NO_COLOR").as_deref()))
    }

    pub(crate) fn plain() -> Self {
        Self::new(false)
    }

    pub(crate) fn fg(self, color: Color) -> Style {
        if self.color {
            Style::default().fg(color)
        } else {
            Style::default()
        }
    }

    fn bg(self, color: Color) -> Style {
        if self.color {
            Style::default().bg(color)
        } else {
            Style::default()
        }
    }

    pub(crate) fn muted(self) -> Style {
        self.fg(MUTED_INK)
    }

    pub(crate) fn muted_bold(self) -> Style {
        self.muted().add_modifier(Modifier::BOLD)
    }

    pub(crate) fn text(self) -> Style {
        self.fg(INK)
    }

    pub(crate) fn text_bold(self) -> Style {
        self.text().add_modifier(Modifier::BOLD)
    }

    pub(crate) fn cyan(self) -> Style {
        self.fg(CYAN)
    }

    pub(crate) fn cyan_bold(self) -> Style {
        self.cyan().add_modifier(Modifier::BOLD)
    }

    pub(crate) fn mint(self) -> Style {
        self.fg(MINT)
    }

    pub(crate) fn mint_bold(self) -> Style {
        self.mint().add_modifier(Modifier::BOLD)
    }

    pub(crate) fn amber(self) -> Style {
        self.fg(AMBER)
    }

    pub(crate) fn amber_bold(self) -> Style {
        self.amber().add_modifier(Modifier::BOLD)
    }

    pub(crate) fn slate(self) -> Style {
        self.fg(SLATE)
    }

    pub(crate) fn slate_dim(self) -> Style {
        self.fg(SLATE_DIM)
    }

    pub(crate) fn border(self) -> Style {
        self.fg(SLATE)
    }

    /// Petrol selection wash, or bold reverse video without colour.
    pub(crate) fn selected(self) -> Style {
        if self.color {
            Style::default()
                .fg(INK)
                .bg(PETROL)
                .add_modifier(Modifier::BOLD)
        } else {
            Self::reversed()
        }
    }

    /// Bold reverse video regardless of colour support.
    pub(crate) fn reversed() -> Style {
        Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED)
    }

    pub(crate) fn backdrop(self) -> Style {
        self.bg(BACKDROP)
    }

    pub(crate) fn panel(self) -> Style {
        self.bg(PANEL)
    }

    /// Amber badge for pending changes, or bold reverse video without colour.
    pub(crate) fn badge(self) -> Style {
        if self.color {
            Style::default()
                .fg(BACKDROP)
                .bg(AMBER)
                .add_modifier(Modifier::BOLD)
        } else {
            Self::reversed()
        }
    }
}

/// `NO_COLOR` disables colour when set to any non-empty value.
pub(crate) fn color_enabled(no_color: Option<&OsStr>) -> bool {
    no_color.is_none_or(|value| value.is_empty())
}

/// Interactive screens need both a terminal input and output.
pub(crate) fn terminal_attached(stdin: bool, stdout: bool) -> bool {
    stdin && stdout
}

/// Presses and auto-repeats act; releases are ignored.
pub(crate) fn is_action_key(key: &KeyEvent) -> bool {
    matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat)
}

/// Raw mode on an alternate screen, restored on drop even after errors.
pub(crate) struct TerminalGuard;

impl TerminalGuard {
    pub(crate) fn enter() -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        let guard = Self;
        execute!(io::stdout(), EnterAlternateScreen, cursor::Hide)?;
        Ok(guard)
    }

    /// Hand the terminal to a child process until `resume`.
    pub(crate) fn suspend() -> io::Result<()> {
        terminal::disable_raw_mode()?;
        execute!(io::stdout(), LeaveAlternateScreen, cursor::Show)
    }

    pub(crate) fn resume() -> io::Result<()> {
        terminal::enable_raw_mode()?;
        execute!(io::stdout(), EnterAlternateScreen, cursor::Hide)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = terminal::disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen, cursor::Show);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEventState, KeyModifiers};

    #[test]
    fn plain_theme_drops_every_colour_but_keeps_emphasis() {
        let plain = Theme::plain();
        for style in [
            plain.muted(),
            plain.text(),
            plain.cyan(),
            plain.mint(),
            plain.amber(),
            plain.slate(),
            plain.slate_dim(),
            plain.border(),
            plain.backdrop(),
            plain.panel(),
        ] {
            assert_eq!(style.fg, None);
            assert_eq!(style.bg, None);
        }
        for style in [plain.selected(), plain.badge(), Theme::reversed()] {
            assert_eq!(style.fg, None);
            assert_eq!(style.bg, None);
            assert!(style.add_modifier.contains(Modifier::REVERSED));
            assert!(style.add_modifier.contains(Modifier::BOLD));
        }
        assert!(plain.cyan_bold().add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn colour_theme_uses_the_shared_palette() {
        let theme = Theme::default();
        assert!(theme.color);
        assert_eq!(theme.mint().fg, Some(MINT));
        assert_eq!(theme.cyan().fg, Some(CYAN));
        assert_eq!(theme.amber().fg, Some(AMBER));
        assert_eq!(theme.border().fg, Some(SLATE));
        assert_eq!(theme.slate_dim().fg, Some(SLATE_DIM));
        assert_eq!(theme.muted().fg, Some(MUTED_INK));
        assert_eq!(theme.selected().bg, Some(PETROL));
        assert_eq!(theme.selected().fg, Some(INK));
        assert_eq!(theme.backdrop().bg, Some(BACKDROP));
        assert_eq!(theme.panel().bg, Some(PANEL));
        assert_eq!(theme.badge().bg, Some(AMBER));
        assert_eq!(Theme::new(false), Theme::plain());
    }

    #[test]
    fn no_color_terminal_and_key_helpers() {
        assert!(color_enabled(None));
        assert!(color_enabled(Some(OsStr::new(""))));
        assert!(!color_enabled(Some(OsStr::new("1"))));
        assert!(terminal_attached(true, true));
        assert!(!terminal_attached(true, false));
        assert!(!terminal_attached(false, true));
        let mut key = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE);
        assert!(is_action_key(&key));
        key.kind = KeyEventKind::Repeat;
        assert!(is_action_key(&key));
        key.kind = KeyEventKind::Release;
        key.state = KeyEventState::NONE;
        assert!(!is_action_key(&key));
    }
}
