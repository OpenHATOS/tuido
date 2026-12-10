//! Drawing. Layout follows docs/cli-and-tui.md.

use std::collections::HashMap;

use chrono::Local;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{List, ListItem, ListState, Paragraph};
use tuido_core::model::Status;
use tuido_core::tree::TodoNode;

use super::app::{App, Connection, InputPurpose, Mode};
use crate::commands::status_glyph;

/// Most important first: narrow panes truncate from the right.
const KEYS: &str =
    "q quit  j/k move  space status  a add  b blocker  A child  e edit  d del  ⏎ fold";
const ACTIVITY_ROWS: usize = 3;

/// Footer notice while a restart waits for the open prompt.
pub const RESTART_PENDING: &str = "new version installed — restarting after this edit";

pub fn render(frame: &mut Frame, app: &App) {
    let activity_rows = app.activity.len().min(ACTIVITY_ROWS) as u16;
    let [header, sep1, body, sep2, activity, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
        Constraint::Length(activity_rows),
        Constraint::Length(1),
    ])
    .areas(frame.area());

    let (dot, color) = match app.connection {
        Connection::Live => ("● live", Color::Green),
        Connection::Offline => ("○ offline", Color::DarkGray),
    };
    let [left, right] = Layout::horizontal([
        Constraint::Min(1),
        Constraint::Length(dot.chars().count() as u16 + 1),
    ])
    .areas(header);
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("tuido", Style::new().add_modifier(Modifier::BOLD)),
            Span::raw(format!(" · {}", app.title)),
        ])),
        left,
    );
    frame.render_widget(
        Paragraph::new(Span::styled(dot, Style::new().fg(color))).right_aligned(),
        right,
    );

    let rule = "─".repeat(frame.area().width as usize);
    let dim = Style::new().fg(Color::DarkGray);
    frame.render_widget(Paragraph::new(Span::styled(rule.clone(), dim)), sep1);
    frame.render_widget(Paragraph::new(Span::styled(rule, dim)), sep2);

    let rows = app.visible();
    if rows.is_empty() {
        let hint = match app.connection {
            Connection::Live => "No todos yet. Agents add them through tuido-mcp, or press a.",
            Connection::Offline => "No todos yet. Waiting for tuido-service…",
        };
        frame.render_widget(Paragraph::new(Span::styled(hint, dim)), body);
    } else {
        let items: Vec<ListItem> = rows
            .iter()
            .map(|(depth, n)| {
                ListItem::new(row(*depth, n, app.folded.contains(&n.todo.id), &app.titles))
            })
            .collect();
        let list = List::new(items).highlight_style(Style::new().add_modifier(Modifier::REVERSED));
        let mut state = ListState::default().with_selected(Some(app.selected));
        frame.render_stateful_widget(list, body, &mut state);
    }

    let lines: Vec<Line> = app
        .activity
        .iter()
        .take(ACTIVITY_ROWS)
        .map(|a| {
            Line::from(vec![
                Span::styled(a.at.with_timezone(&Local).format("%H:%M ").to_string(), dim),
                Span::styled(format!("{}  ", a.actor), Style::new().fg(Color::Cyan)),
                Span::raw(a.summary.clone()),
            ])
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), activity);

    // Derived from state, not kept in `message`, which every key clears.
    let pending = app
        .restart_pending
        .then(|| Span::styled(RESTART_PENDING, Style::new().fg(Color::Magenta)));
    let foot = match (&app.mode, &app.message) {
        (Mode::Input { purpose, buffer }, _) => {
            let verb = match purpose {
                InputPurpose::Add { .. } => "add",
                InputPurpose::Rename { .. } => "edit",
                InputPurpose::AddBlocker { .. } => "blocker",
                InputPurpose::EditUrl { .. } => "url",
            };
            let mut spans: Vec<Span> = pending.into_iter().collect();
            if !spans.is_empty() {
                spans.push(Span::raw("  "));
            }
            spans.push(Span::styled(
                format!("{verb}: "),
                Style::new().fg(Color::Yellow),
            ));
            spans.push(Span::raw(format!("{buffer}▏  (⏎ save, esc cancel)")));
            Line::from(spans)
        }
        (Mode::ConfirmDelete { title, .. }, _) => Line::from(Span::styled(
            format!("delete \"{title}\" and its children? y/n"),
            Style::new().fg(Color::Red),
        )),
        // A held restart (after a failed save) keeps the error in view.
        (Mode::Normal, Some(msg)) => {
            let mut spans = vec![Span::styled(msg.clone(), Style::new().fg(Color::Red))];
            if let Some(p) = pending {
                spans.push(Span::raw("  "));
                spans.push(p);
            }
            Line::from(spans)
        }
        _ if pending.is_some() => Line::from(pending.into_iter().collect::<Vec<_>>()),
        (Mode::Normal, None) => Line::from(Span::styled(KEYS, dim)),
    };
    frame.render_widget(Paragraph::new(foot), footer);
}

fn row(
    depth: usize,
    n: &TodoNode,
    folded: bool,
    titles: &HashMap<String, String>,
) -> Line<'static> {
    let t = &n.todo;
    let status = t.effective_status();
    let arrow = match (n.children.is_empty(), folded) {
        (true, _) => "  ",
        (false, false) => "▾ ",
        (false, true) => "▸ ",
    };
    let style = match status {
        Status::Done => Style::new().fg(Color::DarkGray),
        Status::InProgress => Style::new().fg(Color::Yellow),
        Status::Blocked => Style::new().fg(Color::Red),
        Status::Pending => Style::new(),
    };
    let mut spans = vec![
        Span::raw(format!("{}{arrow}", "  ".repeat(depth))),
        Span::styled(format!("{} ", status_glyph(status)), style),
        Span::styled(t.title.clone(), style),
    ];
    let dim = Style::new().fg(Color::DarkGray);
    if t.description.is_some() {
        spans.push(Span::styled(" ≡", dim));
    }
    if t.url.is_some() {
        spans.push(Span::styled(" ↗", dim));
    }
    if status == Status::Blocked {
        let names: Vec<&str> = t
            .waiting_on
            .iter()
            .map(|b| titles.get(b).map_or(b.as_str(), String::as_str))
            .collect();
        spans.push(Span::styled(
            format!(" ⧗ waiting on: {}", names.join(", ")),
            dim,
        ));
    }
    if folded {
        spans.push(Span::styled(
            format!(" ({})", descendants(n)),
            Style::new().fg(Color::DarkGray),
        ));
    }
    if let Some(note) = &t.note {
        spans.push(Span::styled(
            format!(" — {note}"),
            Style::new().fg(Color::DarkGray),
        ));
    }
    Line::from(spans)
}

fn descendants(n: &TodoNode) -> usize {
    n.children.iter().map(|c| 1 + descendants(c)).sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::fixtures::{key, sample};
    use crate::tui::app::{App, Connection};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn screen(app: &App, w: u16, h: u16) -> String {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| render(f, app)).unwrap();
        let buf = term.backend().buffer().clone();
        let mut s = String::new();
        for y in 0..h {
            for x in 0..w {
                s.push_str(buf[(x, y)].symbol());
            }
            s.push('\n');
        }
        s
    }

    #[test]
    fn renders_mockup_layout() {
        let mut app = App::new(&key());
        let (t, a) = sample();
        app.set_snapshot(t, a);
        app.connection = Connection::Live;
        let s = screen(&app, 64, 14);
        assert!(s.contains("tuido · hatos/tuido @ feat/auth"), "{s}");
        assert!(s.contains("● live"), "{s}");
        assert!(s.contains("▾ [~] Implement auth flow"), "{s}");
        assert!(s.contains("    [x] Add users table migration"), "{s}");
        assert!(s.contains("      [ ] Rate limiting"), "{s}");
        assert!(s.contains("[!] OAuth callback"), "{s}");
        assert!(s.contains("agent:abc"), "{s}");
        assert!(s.contains("q quit"), "{s}");
    }

    #[test]
    fn offline_and_empty() {
        let app = App::new(&key());
        let s = screen(&app, 64, 10);
        assert!(s.contains("○ offline"), "{s}");
        assert!(s.contains("No todos yet"), "{s}");
    }

    #[test]
    fn folded_parent_shows_count() {
        let mut app = App::new(&key());
        let (t, a) = sample();
        app.set_snapshot(t, a);
        app.on_key(ratatui::crossterm::event::KeyEvent::from(
            ratatui::crossterm::event::KeyCode::Enter,
        ));
        let s = screen(&app, 64, 12);
        assert!(s.contains("▸ [~] Implement auth flow (4)"), "{s}");
    }

    #[test]
    fn blocked_rows_and_markers() {
        let mut app = App::new(&key());
        let (t, a) = sample();
        app.set_snapshot(t, a);
        let s = screen(&app, 80, 12);
        assert!(s.contains("[!] OAuth callback"), "{s}");
        assert!(s.contains("⧗ waiting on: Rate limiting"), "{s}");
        assert!(s.contains("Write docs ≡ ↗"), "{s}");
        assert!(s.contains("b blocker"), "{s}");
    }

    #[test]
    fn pending_restart_notice_in_footer() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent};
        let mut app = App::new(&key());
        let (t, a) = sample();
        app.set_snapshot(t, a);
        app.on_key(KeyEvent::from(KeyCode::Char('a')));
        app.on_key(KeyEvent::from(KeyCode::Char('x')));
        assert_eq!(app.restart_requested(), None);
        let s = screen(&app, 120, 12);
        assert!(
            s.contains("new version installed — restarting after this edit  add: x▏"),
            "{s}"
        );
    }

    #[test]
    fn error_stays_visible_while_restart_is_held() {
        let mut app = App::new(&key());
        let (t, a) = sample();
        app.set_snapshot(t, a);
        app.message = Some("save failed: boom".into());
        app.hold_restart();
        assert_eq!(app.restart_requested(), None);
        let s = screen(&app, 120, 12);
        assert!(s.contains("save failed: boom"), "{s}");
        assert!(s.contains("new version installed"), "{s}");
    }
}
