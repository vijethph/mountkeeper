//! Rendering only (no filesystem access). Layout by terminal width.

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};

use mountkeeper_core::scan::{EntryKind, ScanNode};

use super::app::{App, Screen};
use crate::cli::format_bytes;

pub fn sanitize(s: &str) -> String {
    mountkeeper_core::safety::sanitize_display_name(s)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutKind {
    TooSmall,
    OnePane,
    Standard,
    Wide,
}

pub fn layout_kind(w: u16, h: u16) -> LayoutKind {
    if w < 60 || h < 15 {
        LayoutKind::TooSmall
    } else if w < 100 {
        LayoutKind::OnePane
    } else if w < 140 {
        LayoutKind::Standard
    } else {
        LayoutKind::Wide
    }
}

pub fn render(f: &mut Frame, app: &App) {
    let area = f.area();
    match layout_kind(area.width, area.height) {
        LayoutKind::TooSmall => {
            let p = Paragraph::new(
                "Terminal too small\nmountkeeper needs at least 60 columns and 15 rows.",
            )
            .block(Block::default().borders(Borders::ALL).title("mountkeeper"));
            f.render_widget(p, area);
            return;
        }
        _ => {}
    }
    let kind = layout_kind(area.width, area.height);
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .split(area);
    render_header(f, app, chunks[0]);
    match app.screen {
        Screen::Mounts => render_mounts(f, app, chunks[1], kind),
        Screen::Browser => render_browser(f, app, chunks[1], kind),
        Screen::Confirm => render_confirm(f, app, chunks[1]),
        Screen::History => render_history(f, app, chunks[1]),
        Screen::Help => render_help(f, app, chunks[1]),
    }
    let footer = Paragraph::new(footer_text(app)).style(super::theme::dim());
    f.render_widget(footer, chunks[2]);
}

fn footer_text(app: &App) -> String {
    if app.filtering {
        return format!("/{}  (enter apply, esc clear)", app.filter);
    }
    match app.screen {
        Screen::Mounts => "enter scan  c continue  r rescan  h history  ? help  q quit".into(),
        Screen::Browser => {
            if app.scan_only {
                "enter open  esc back  / filter  s sort  a apparent  c continue  r rescan  q quit  [READ-ONLY]".into()
            } else {
                "enter open  space select  l link  m move  esc back  / filter  s sort  a apparent  c continue  r rescan  q quit".into()
            }
        }
        Screen::Confirm => "enter confirm  esc cancel".into(),
        Screen::History => "esc back  q quit".into(),
        Screen::Help => "? close  q quit".into(),
    }
}

fn render_header(f: &mut Frame, app: &App, area: Rect) {
    let right = if app.scan_only { "  [READ-ONLY]" } else { "" };
    let scanning = app.scanning.as_ref().map(|_| "  scanning…").unwrap_or("");
    let title = format!(
        "mountkeeper{}{}{}   {}",
        right,
        scanning,
        if !app.cached_note.is_empty() {
            format!("   {}", app.cached_note)
        } else {
            String::new()
        },
        app.status_msg
    );
    let p = Paragraph::new(title).block(
        Block::default()
            .borders(Borders::ALL)
            .title(" mountkeeper "),
    );
    f.render_widget(p, area);
}

fn render_mounts(f: &mut Frame, app: &App, area: Rect, _kind: LayoutKind) {
    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(Span::styled(
        "  Mounts (NFS)",
        super::theme::accent(),
    )));
    if app.mounts.is_empty() {
        lines.push(Line::from("  no NFS mounts found"));
    }
    for (i, m) in app.mounts.iter().enumerate() {
        let marker = if i == app.mount_cursor { ">" } else { " " };
        let ro = if m.read_only { "  [READ-ONLY]" } else { "" };
        let line = format!(
            "{} {}:{:<24} {:<32} {}{}",
            marker,
            m.server,
            m.export.display(),
            sanitize(&m.mount_point.to_string_lossy()),
            m.version.as_deref().unwrap_or(&m.fs_type),
            ro
        );
        let span = Span::styled(
            line,
            if i == app.mount_cursor {
                super::theme::selected()
            } else {
                super::theme::dim()
            },
        );
        lines.push(Line::from(span));
    }
    f.render_widget(
        Paragraph::new(lines).block(Block::default().borders(Borders::ALL)),
        area,
    );
}

fn size_of(app: &App, n: &ScanNode) -> u64 {
    if app.apparent {
        n.total_apparent
    } else {
        n.total_alloc
    }
}

fn render_browser(f: &mut Frame, app: &App, area: Rect, kind: LayoutKind) {
    let Some(frame) = app.current_frame() else {
        f.render_widget(Paragraph::new("no scan yet"), area);
        return;
    };
    let node = &frame.node;
    let vis = app.visible_entries();
    let wide = kind == LayoutKind::Wide;
    let mut lines: Vec<Line> = Vec::new();
    let header = if kind == LayoutKind::OnePane {
        format!("  {:>12}  Name", "Size")
    } else {
        format!(
            "  {:>12}  {:>4}  {:<28}  {:>8}  State",
            "Size", "%", "Name", "Items"
        )
    };
    lines.push(Line::from(Span::styled(header, super::theme::accent())));
    lines.push(Line::from(Span::styled(
        format!(
            "  {}  {}{}",
            sanitize(&node.path.to_string_lossy()),
            if node.complete {
                ""
            } else {
                "  (partial: sizes are lower bounds)"
            },
            if app.apparent { "  [apparent]" } else { "" }
        ),
        super::theme::dim(),
    )));
    let parent_total = size_of(app, node).max(1);
    let detail_idx = frame.cursor.min(vis.len().saturating_sub(1));
    for (i, child) in vis.iter().enumerate() {
        let size = size_of(app, child);
        let pct = (size * 100 / parent_total.max(1)) as u64;
        let name = sanitize(&child.name);
        let suffix = if child.kind == EntryKind::Dir {
            "/"
        } else {
            ""
        };
        let sel = if app.selected.contains(&child.path) {
            "+"
        } else {
            " "
        };
        let line = if kind == LayoutKind::OnePane {
            format!(
                "{}{:>12}  {}{}",
                sel,
                format_bytes(size, child.complete),
                name,
                suffix
            )
        } else {
            let state = state_label(child);
            format!(
                "{}{:>12}  {:>3}%  {:<28}  {:>8}  {}",
                sel,
                format_bytes(size, child.complete),
                pct,
                truncate(&format!("{}{}", name, suffix), 28),
                if child.kind == EntryKind::Dir {
                    child.children.len().to_string()
                } else {
                    "-".into()
                },
                state
            )
        };
        let style = if i == frame.cursor {
            super::theme::selected()
        } else if child.skipped_snapshot || child.is_boundary {
            super::theme::dim()
        } else {
            super::theme::dim()
        };
        // selected rows keep dim when not cursor; cursor overrides
        lines.push(Line::from(Span::styled(line, style)));
    }
    let list = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .title(format!(" {} ", sanitize(&node.path.to_string_lossy()))),
    );
    if wide {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(65), Constraint::Percentage(35)])
            .split(area);
        f.render_widget(list, cols[0]);
        let detail = vis.get(detail_idx);
        let text = match detail {
            Some(d) => format!(
                "{}\n\nSize (subtree): {}\nApparent: {}\nKind: {:?}\nUID: {}\nModified: {}\nComplete: {}",
                sanitize(&d.path.to_string_lossy()),
                format_bytes(d.total_alloc, d.complete),
                format_bytes(d.total_apparent, d.complete),
                d.kind,
                d.uid,
                d.mtime,
                d.complete
            ),
            None => "nothing selected".into(),
        };
        f.render_widget(
            Paragraph::new(text).block(Block::default().borders(Borders::ALL).title(" detail ")),
            cols[1],
        );
    } else {
        f.render_widget(list, area);
    }
}

fn state_label(n: &ScanNode) -> &'static str {
    if n.skipped_snapshot {
        "skipped"
    } else if n.is_boundary {
        "boundary"
    } else if n.complete {
        "complete"
    } else {
        "partial"
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!(
            "{}…",
            s.chars().take(max.saturating_sub(1)).collect::<String>()
        )
    }
}

fn render_confirm(f: &mut Frame, app: &App, area: Rect) {
    let Some(conf) = &app.confirm else {
        return;
    };
    let mut lines = vec![Line::from(Span::styled(
        format!(
            "{} {} item(s) to {}",
            if matches!(conf.kind, super::app::ConfirmKind::Link) {
                "Link"
            } else {
                "Move"
            },
            conf.items.len(),
            conf.workspace.display()
        ),
        super::theme::accent(),
    ))];
    for w in &conf.warnings {
        lines.push(Line::from(Span::styled(
            format!("warning: {}", sanitize(w)),
            super::theme::warn(),
        )));
    }
    if matches!(conf.kind, super::app::ConfirmKind::Move) {
        lines.push(Line::from(
            "mountkeeper cannot see files open on other hosts.",
        ));
    }
    for s in &conf.plan_summary {
        lines.push(Line::from(format!("  {}", sanitize(s))));
    }
    for item in &conf.items {
        lines.push(Line::from(format!(
            "  {}",
            sanitize(&item.to_string_lossy())
        )));
    }
    if conf.large {
        lines.push(Line::from(Span::styled(
            format!("large move: type the item name to confirm: {}", conf.typed),
            super::theme::warn(),
        )));
    }
    f.render_widget(
        Paragraph::new(lines).block(Block::default().borders(Borders::ALL).title(" confirm ")),
        area,
    );
}

fn render_history(f: &mut Frame, app: &App, area: Rect) {
    let mut lines = vec![Line::from(Span::styled(
        "  History",
        super::theme::accent(),
    ))];
    if app.history.is_empty() {
        lines.push(Line::from("  no operations recorded"));
    }
    for (i, op) in app.history.iter().enumerate() {
        let marker = if i == app.history_cursor { ">" } else { " " };
        lines.push(Line::from(format!(
            "{} {} {} {} -> {} [{}]",
            marker,
            op.created_at,
            op.kind,
            sanitize(&op.src.to_string_lossy()),
            sanitize(&op.dst.to_string_lossy()),
            op.state
        )));
    }
    f.render_widget(
        Paragraph::new(lines).block(Block::default().borders(Borders::ALL)),
        area,
    );
}

fn render_help(f: &mut Frame, app: &App, area: Rect) {
    let text = "\
mountkeeper keys
  enter       scan / open directory
  j/k, arrows move
  space       select (browser)
  l / m       link / move selected to workspace
  c           continue an interrupted scan
  r           rescan
  /           filter by name
  s           sort by size/name
  a           toggle apparent size
  h           history (mounts screen)
  ?           help
  q           quit

A symlink does not reduce NFS load; only a move does.
Sizes are allocated bytes (st_blocks*512); >= means a lower bound.";
    let _ = app;
    f.render_widget(
        Paragraph::new(text).block(Block::default().borders(Borders::ALL).title(" help ")),
        area,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn render_at(w: u16, h: u16) -> String {
        let mounts = vec![mountkeeper_core::Mount {
            id: mountkeeper_core::MountId("/mnt/nas".into()),
            server: "nas01".into(),
            export: std::path::PathBuf::from("/home"),
            mount_point: std::path::PathBuf::from("/mnt/nas"),
            root: std::path::PathBuf::from("/"),
            device: "0:1".into(),
            fs_type: "nfs4".into(),
            version: Some("4.2".into()),
            hard: true,
            read_only: true,
        }];
        let app = App::new(mounts, true, std::path::PathBuf::from("/scratch/me"));
        let backend = TestBackend::new(w, h);
        let mut term = Terminal::new(backend).unwrap();
        term.draw(|f| render(f, &app)).unwrap();
        let buf = term.backend().buffer().clone();
        let mut s = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                s.push_str(buf[(x, y)].symbol());
            }
            s.push('\n');
        }
        s
    }

    #[test]
    fn layouts_at_all_widths() {
        assert_eq!(layout_kind(59, 20), LayoutKind::TooSmall);
        assert_eq!(layout_kind(80, 20), LayoutKind::OnePane);
        assert_eq!(layout_kind(110, 20), LayoutKind::Standard);
        assert_eq!(layout_kind(160, 20), LayoutKind::Wide);
        for w in [60u16, 100, 160] {
            let s = render_at(w, 20);
            assert!(s.contains("nas01"), "width {w}:\n{s}");
            assert!(s.contains("READ-ONLY"), "scan-only badge width {w}:\n{s}");
        }
        assert!(render_at(40, 10).contains("too small"));
    }
}
