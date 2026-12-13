use ratatui::style::{Color, Modifier, Style};

pub(super) const BACKGROUND: Color = Color::Indexed(234);
pub(super) const SURFACE: Color = Color::Indexed(236);
pub(super) const RAIL: Color = Color::Indexed(23);
pub(super) const TEXT: Color = Color::Indexed(255);
pub(super) const MUTED: Color = Color::Indexed(250);
pub(super) const ACCENT: Color = Color::Indexed(159);
pub(super) const WARNING: Color = Color::Indexed(216);
pub(super) const ERROR: Color = Color::Indexed(210);

pub(super) fn strong(color: Color) -> Style {
    Style::new().fg(color).add_modifier(Modifier::BOLD)
}

pub(super) fn selected() -> Style {
    strong(BACKGROUND).bg(ACCENT)
}
