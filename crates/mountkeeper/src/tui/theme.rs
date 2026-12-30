use ratatui::style::{Color, Modifier, Style};

/// Respect NO_COLOR; never rely on color alone (state labels are text).
pub fn use_color() -> bool {
    std::env::var_os("NO_COLOR").is_none()
}

pub fn accent() -> Style {
    if use_color() {
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().add_modifier(Modifier::BOLD)
    }
}
pub fn selected() -> Style {
    let mut s = Style::default().add_modifier(Modifier::REVERSED);
    if use_color() {
        s = s.fg(Color::Yellow);
    }
    s
}
pub fn dim() -> Style {
    Style::default().add_modifier(Modifier::DIM)
}
pub fn warn() -> Style {
    if use_color() {
        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
    } else {
        Style::default().add_modifier(Modifier::BOLD)
    }
}
