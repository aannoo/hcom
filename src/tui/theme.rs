use ratatui::buffer::Buffer;
use ratatui::style::{Color, Modifier, Style};

use crate::config::{HcomConfig, parse_tui_color};

/// Tokyo Night inspired palette
pub mod palette {
    use ratatui::style::Color;

    // Base
    pub const BG: Color = Color::Rgb(26, 27, 38);
    pub const FG: Color = Color::Rgb(192, 202, 245);
    pub const FG_MID: Color = Color::Rgb(140, 148, 190);
    pub const FG_DIM: Color = Color::Rgb(86, 95, 137);
    pub const FG_DARK: Color = Color::Rgb(59, 66, 97);

    // Accent
    pub const BLUE: Color = Color::Rgb(122, 162, 247);
    pub const CYAN: Color = Color::Rgb(125, 207, 255);
    pub const GREEN: Color = Color::Rgb(158, 206, 106);
    pub const TEAL: Color = Color::Rgb(80, 180, 150);
    pub const RED: Color = Color::Rgb(247, 118, 142);
    pub const YELLOW: Color = Color::Rgb(224, 175, 104);
    pub const ORANGE: Color = Color::Rgb(255, 158, 100);
    pub const MAGENTA: Color = Color::Rgb(187, 154, 247);

    // Surface
    pub const SELECTION: Color = Color::Rgb(40, 44, 67);
    pub const SEARCH_BG: Color = Color::Rgb(60, 55, 30);
    pub const TAB_CURSOR_SELECTED: Color = Color::Rgb(55, 70, 135);
    pub const TAB_SELECTED: Color = Color::Rgb(45, 60, 120);
    pub const TAB_MENTION: Color = Color::Rgb(48, 28, 8);
    pub const TAB_UNREAD: Color = Color::Rgb(46, 42, 14);

    // Mode-tinted input backgrounds
    pub const MODE_SEARCH: Color = Color::Rgb(45, 42, 25);
    pub const MODE_CMD: Color = Color::Rgb(42, 35, 55);
    pub const MODE_TAG: Color = Color::Rgb(50, 38, 25);
    pub const MODE_COMPOSE: Color = Color::Rgb(52, 57, 83);
    pub const MODE_KILL: Color = Color::Rgb(58, 32, 42);
    pub const MODE_FORK: Color = Color::Rgb(32, 42, 66);
    pub const MODE_RESUME: Color = Color::Rgb(34, 52, 39);
}

#[derive(Default)]
pub struct Theme {
    light: bool,
    fg: Option<Color>,
    bg: Option<Color>,
}

impl Theme {
    pub fn from_config(config: &HcomConfig) -> Self {
        let color = |s: &str| parse_tui_color(s).map(|(r, g, b)| Color::Rgb(r, g, b));
        let (fg, bg) = match config.theme.as_str() {
            "light" => (
                Some(light_foreground(palette::FG)),
                Some(Color::Rgb(247, 248, 252)),
            ),
            "dark" => (Some(palette::FG), Some(palette::BG)),
            _ => (None, None),
        };
        Self {
            light: config.theme == "light",
            fg: color(&config.tui_fg).or(fg),
            bg: color(&config.tui_bg).or(bg),
        }
    }

    /// Resolve the palette once widgets (including Clear) have finished painting.
    /// Inline scrollback is a separate buffer and uses the same mapping.
    pub fn apply(&self, buffer: &mut Buffer) {
        if self.fg.is_none() && self.bg.is_none() {
            return;
        }
        for cell in &mut buffer.content {
            // Explicit backgrounds (selections, inputs, tabs and matches) need
            // their paired foreground, even for text with no explicit color.
            cell.fg = match cell.fg {
                Color::Reset | palette::FG if cell.bg == Color::Reset => self.fg.unwrap_or(cell.fg),
                Color::Reset | palette::FG if self.light => light_foreground(palette::FG),
                Color::Reset | palette::FG => palette::FG,
                fg if self.light => light_foreground(fg),
                fg => fg,
            };
            cell.bg = match cell.bg {
                Color::Reset => self.bg.unwrap_or(Color::Reset),
                bg if self.light => light_background(bg),
                bg => bg,
            };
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

fn light_foreground(color: Color) -> Color {
    use Color::Rgb;
    match color {
        palette::FG => Rgb(38, 48, 76),
        palette::FG_MID => Rgb(69, 80, 111),
        palette::FG_DIM => Rgb(85, 97, 124),
        palette::FG_DARK => Rgb(101, 112, 137),
        palette::BLUE => Rgb(26, 76, 167),
        palette::CYAN => Rgb(0, 94, 132),
        palette::GREEN => Rgb(47, 103, 34),
        palette::TEAL => Rgb(0, 100, 86),
        palette::RED => Rgb(170, 37, 65),
        palette::YELLOW => Rgb(122, 83, 0),
        palette::ORANGE => Rgb(152, 62, 4),
        palette::MAGENTA => Rgb(111, 52, 161),
        other => other,
    }
}

fn light_background(color: Color) -> Color {
    use Color::Rgb;
    match color {
        palette::SELECTION => Rgb(222, 230, 248),
        palette::SEARCH_BG => Rgb(255, 230, 142),
        palette::TAB_CURSOR_SELECTED => Rgb(179, 204, 250),
        palette::TAB_SELECTED => Rgb(201, 219, 253),
        palette::TAB_MENTION => Rgb(255, 227, 201),
        palette::TAB_UNREAD => Rgb(255, 242, 194),
        palette::MODE_SEARCH => Rgb(252, 244, 209),
        palette::MODE_CMD => Rgb(239, 230, 252),
        palette::MODE_TAG => Rgb(255, 235, 216),
        palette::MODE_COMPOSE => Rgb(228, 233, 247),
        palette::MODE_KILL => Rgb(255, 226, 232),
        palette::MODE_FORK => Rgb(223, 236, 255),
        palette::MODE_RESUME => Rgb(224, 244, 226),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::layout::Rect;

    #[test]
    fn foreground_override_only_applies_on_the_default_background() {
        for mode in ["", "dark", "light"] {
            let theme = Theme::from_config(&HcomConfig {
                theme: mode.into(),
                tui_fg: "#282c43".into(),
                tui_bg: "#ffffff".into(),
                ..Default::default()
            });
            for fg in [Color::Reset, palette::FG] {
                let mut buf = Buffer::empty(Rect::new(0, 0, 4, 1));
                for (cell, bg) in buf.content.iter_mut().zip([
                    Color::Reset,
                    palette::SELECTION,
                    palette::MODE_SEARCH,
                    palette::TAB_UNREAD,
                ]) {
                    cell.set_fg(fg).set_bg(bg);
                }
                theme.apply(&mut buf);

                assert_eq!(buf[(0, 0)].fg, Color::Rgb(40, 44, 67));
                let expected = if mode == "light" {
                    Color::Rgb(38, 48, 76)
                } else {
                    palette::FG
                };
                for cell in &buf.content[1..] {
                    assert_eq!(cell.fg, expected, "{mode} on {:?}", cell.bg);
                    assert_ne!(cell.fg, cell.bg);
                }
            }
        }
    }
}
