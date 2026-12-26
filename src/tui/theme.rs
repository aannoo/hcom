use std::time::Duration;

use crossterm::event;
use ratatui::buffer::Buffer;
use ratatui::style::{Color, Modifier, Style};
use terminal_colorsaurus::{QueryOptions, background_color};

/// Defines each color with its light counterpart, so neither can be forgotten.
/// Widgets draw with the dark constants; [`Theme::apply`] swaps in the light
/// ones by value, so every dark color must be unique (a duplicate is an
/// unreachable-pattern warning).
macro_rules! palette {
    ($($(#[$meta:meta])* $name:ident: $dark:tt => $light:tt;)+) => {
        /// Tokyo Night inspired palette
        pub mod palette {
            use ratatui::style::Color;

            $($(#[$meta])* pub const $name: Color = Color::Rgb $dark;)+

            pub fn light(color: Color) -> Color {
                match color {
                    $($name => Color::Rgb $light,)+
                    other => other,
                }
            }
        }
    };
}

palette! {
    // Base
    /// Painted only when the theme is set explicitly.
    BG: (26, 27, 38) => (247, 248, 252);
    FG: (192, 202, 245) => (26, 34, 58);
    FG_MID: (140, 148, 190) => (62, 73, 106);
    FG_DIM: (86, 95, 137) => (94, 105, 134);
    FG_DARK: (59, 66, 97) => (124, 134, 158);

    // Accent
    BLUE: (122, 162, 247) => (26, 76, 167);
    CYAN: (125, 207, 255) => (0, 116, 174);
    GREEN: (158, 206, 106) => (47, 103, 34);
    TEAL: (80, 180, 150) => (0, 100, 86);
    RED: (247, 118, 142) => (170, 37, 65);
    YELLOW: (224, 175, 104) => (122, 83, 0);
    ORANGE: (255, 158, 100) => (152, 62, 4);
    MAGENTA: (187, 154, 247) => (111, 52, 161);

    // Surface
    SELECTION: (40, 44, 67) => (222, 230, 248);
    SEARCH_BG: (60, 55, 30) => (255, 212, 84);
    TAB_CURSOR_SELECTED: (55, 70, 135) => (179, 204, 250);
    TAB_SELECTED: (45, 60, 120) => (201, 219, 253);
    TAB_MENTION: (48, 28, 8) => (255, 204, 163);
    TAB_UNREAD: (46, 42, 14) => (250, 222, 120);

    // Mode-tinted input backgrounds
    MODE_SEARCH: (45, 42, 25) => (250, 228, 145);
    MODE_CMD: (42, 35, 55) => (239, 230, 252);
    MODE_TAG: (50, 38, 25) => (255, 216, 184);
    MODE_COMPOSE: (52, 57, 83) => (228, 233, 247);
    MODE_KILL: (58, 32, 42) => (255, 226, 232);
    MODE_FORK: (32, 42, 66) => (223, 236, 255);
    MODE_RESUME: (34, 52, 39) => (208, 238, 212);
}

/// The default is the dark palette on the terminal's own background.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Theme {
    light: bool,
    /// Paint the background too. Off when the palette was matched to the
    /// terminal's own background.
    paint: bool,
}

impl Theme {
    /// The `theme` setting, or a match for the terminal when it is unset. Asks
    /// the terminal and reads its reply from the tty, so call this in raw mode
    /// and before anything else reads input.
    pub fn resolve(setting: &str) -> Self {
        // The default timeout is only reached by a terminal that answers
        // nothing at all. Cutting it shorter would let a late reply (slow SSH)
        // arrive as keypresses.
        //
        // Only the background is asked for: some terminals, and tmux with no
        // known foreground, report that but not the foreground.
        Self::from_setting(setting, || {
            // A key pressed while hcom was starting would be read as the reply
            // and fail the query.
            while event::poll(Duration::ZERO).ok()? {
                event::read().ok()?;
            }
            let background = background_color(QueryOptions::default()).ok()?;
            Some(background.perceived_lightness() > 0.5)
        })
    }

    fn from_setting(setting: &str, is_light: impl FnOnce() -> Option<bool>) -> Self {
        match setting {
            "light" => Self {
                light: true,
                paint: true,
            },
            "dark" => Self {
                light: false,
                paint: true,
            },
            _ => Self {
                light: is_light() == Some(true),
                paint: false,
            },
        }
    }

    /// Recolor a finished buffer. Runs after every widget (including Clear) has
    /// drawn; inline scrollback is a separate buffer and gets its own pass.
    pub fn apply(&self, buffer: &mut Buffer) {
        if *self == Self::default() {
            return;
        }
        for cell in &mut buffer.content {
            if self.paint {
                if cell.fg == Color::Reset {
                    cell.fg = palette::FG;
                }
                if cell.bg == Color::Reset {
                    cell.bg = palette::BG;
                }
            }
            if self.light {
                cell.fg = palette::light(cell.fg);
                cell.bg = palette::light(cell.bg);
            }
        }
    }

    // Status
    pub fn active() -> Style {
        Style::default().fg(palette::GREEN)
    }
    pub fn listening() -> Style {
        Style::default().fg(palette::CYAN)
    }
    pub fn blocked() -> Style {
        Style::default().fg(palette::RED)
    }
    pub fn launching() -> Style {
        Style::default().fg(palette::YELLOW)
    }
    pub fn inactive() -> Style {
        Style::default().fg(palette::FG_DIM)
    }

    // UI chrome
    pub fn title() -> Style {
        Style::default()
            .fg(palette::BLUE)
            .add_modifier(Modifier::BOLD)
    }
    pub fn dim() -> Style {
        Style::default().fg(palette::FG_DIM)
    }
    pub fn separator() -> Style {
        Style::default().fg(palette::FG_DARK)
    }
    pub fn cursor() -> Style {
        Style::default().fg(palette::BLUE)
    }
    pub fn mention() -> Style {
        Style::default()
            .fg(palette::ORANGE)
            .add_modifier(Modifier::BOLD)
    }
    pub fn delivery() -> Style {
        Style::default().fg(palette::GREEN)
    }

    // Search
    pub fn search_match() -> Style {
        Style::default()
            .fg(palette::FG)
            .bg(palette::SEARCH_BG)
            .add_modifier(Modifier::BOLD)
    }

    // Flash
    pub fn flash_ok() -> Style {
        Style::default()
            .fg(palette::GREEN)
            .add_modifier(Modifier::BOLD)
    }
    pub fn flash_info() -> Style {
        Style::default()
            .fg(palette::BLUE)
            .add_modifier(Modifier::BOLD)
    }
    pub fn flash_err() -> Style {
        Style::default()
            .fg(palette::RED)
            .add_modifier(Modifier::BOLD)
    }

    // PTY delivery gate-blocked indicator
    pub fn pty_block() -> Style {
        Style::default().fg(palette::ORANGE)
    }

    // Agent
    pub fn agent_name() -> Style {
        Style::default()
            .fg(palette::FG)
            .add_modifier(Modifier::BOLD)
    }
    pub fn agent_context() -> Style {
        Style::default().fg(palette::FG_MID)
    }
    pub fn agent_dim() -> Style {
        Style::default().fg(palette::FG_DIM)
    }

    // Launch
    pub fn launch_active() -> Style {
        Style::default().fg(palette::BLUE)
    }
    pub fn launch_arrow() -> Style {
        Style::default().fg(palette::FG_DIM)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::layout::Rect;

    #[test]
    fn an_unset_theme_matches_the_terminal_and_a_set_one_does_not_ask() {
        let theme = |light, paint| Theme { light, paint };
        assert_eq!(Theme::from_setting("", || Some(true)), theme(true, false));
        assert_eq!(Theme::from_setting("", || Some(false)), Theme::default());
        assert_eq!(Theme::from_setting("", || None), Theme::default());

        let never = || panic!("asked the terminal");
        assert_eq!(Theme::from_setting("light", never), theme(true, true));
        assert_eq!(Theme::from_setting("dark", never), theme(false, true));
    }

    #[test]
    fn only_a_set_theme_replaces_the_terminals_own_colors() {
        let draw = |light, paint| {
            let mut buf = Buffer::empty(Rect::new(0, 0, 2, 1));
            buf[(1, 0)].set_fg(palette::BLUE).set_bg(palette::SELECTION);
            Theme { light, paint }.apply(&mut buf);
            [0, 1].map(|x| (buf[(x, 0)].fg, buf[(x, 0)].bg))
        };
        let reset = (Color::Reset, Color::Reset);
        let selected = (palette::BLUE, palette::SELECTION);
        let light = |(fg, bg)| (palette::light(fg), palette::light(bg));

        assert_eq!(draw(false, false), [reset, selected]);
        assert_eq!(draw(true, false), [reset, light(selected)]);
        assert_eq!(draw(false, true), [(palette::FG, palette::BG), selected]);
        assert_eq!(
            draw(true, true),
            [light((palette::FG, palette::BG)), light(selected)]
        );
    }
}
