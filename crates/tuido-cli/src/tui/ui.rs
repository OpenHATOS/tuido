//! Drawing. Layout follows docs/cli-and-tui.md.

use std::collections::HashMap;

use chrono::Local;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, List, ListItem, ListState, Paragraph, Wrap};
use tuido_core::model::{IdeaBatch, Status};
use tuido_core::tree::TodoNode;

use edtui::{EditorTheme, EditorView};

use super::app::{
    App, Connection, Detail, HitMap, InputPurpose, LinkKind, Mode, Past, SearchView, Tab, Target,
    View, batch_where,
};
use crate::commands::{status_glyph, status_name};

/// Most important first: narrow panes truncate from the right.
const KEYS: &str = "q quit  j/k move  space status  a add  b blocker  / search  v open  A child  e edit  d del  C unclaim  R resources  ⏎ fold";
const PICKER_KEYS: &str = "resources: ↑/↓ move  ⏎ force-release  esc close";
const SEARCH_KEYS: &str = "esc back  ⏎ search/open  ↑/↓ hits  tab this list/all  ctrl-d done";
const DETAIL_KEYS: &str =
    "esc back  ↑/↓ link  ⏎ open  space status  e edit  u url  E describe  o open url";
const NOTES_KEYS: &str = "NORMAL  i insert  esc send  p past  1 todos  / search  q quit";
const LOCKED_KEYS: &str = "brainstorming  o open  c cancel  p past  1 todos  / search  q quit";
const PAST_KEYS: &str = "past: j/k move  ⏎ open  esc/p back";
const PAST_OPEN_KEYS: &str = "past: esc back";
const ACTIVITY_ROWS: usize = 3;

/// Footer notice while a restart waits for the open prompt.
pub const RESTART_PENDING: &str = "new version installed — restarting after this edit";

/// Draw the frame and refill `app.hits` with what it shows.
pub fn render(frame: &mut Frame, app: &mut App) {
    let mut hits = std::mem::take(&mut app.hits);
    hits.clear();
    draw(frame, app, &mut hits);
    app.hits = hits;
}

/// A one-row area `w` cells wide at (`x`, `y`), cut to `within`.
fn cells(x: u16, y: u16, w: u16, within: Rect) -> Rect {
    Rect::new(x, y, w, 1).intersection(within)
}

fn width(s: &str) -> u16 {
    s.chars().count() as u16
}

fn draw(frame: &mut Frame, app: &mut App, hits: &mut HitMap) {
    match app.stack.last() {
        Some(View::Detail(d)) => return render_detail(frame, app, d, hits),
        Some(View::Search(s)) => return render_search(frame, app, s, hits),
        None => {}
    }
    let activity_rows = match app.tab {
        Tab::Todos => app.activity.len().min(ACTIVITY_ROWS) as u16,
        Tab::Ideas => 0,
    };
    let strip = app.resources_line();
    let [header, resources, sep1, body, sep2, activity, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(u16::from(strip.is_some())),
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
        Constraint::Length(activity_rows),
        Constraint::Length(1),
    ])
    .areas(frame.area());

    let (dot, color) = live_dot(app);
    const SEARCH_HINT: &str = "[/ search] ";
    let [left, right] = Layout::horizontal([
        Constraint::Min(1),
        Constraint::Length((SEARCH_HINT.chars().count() + dot.chars().count()) as u16 + 1),
    ])
    .areas(header);
    let mut title = vec![
        Span::styled("tuido", Style::new().add_modifier(Modifier::BOLD)),
        Span::raw(format!(" · {}  ", app.title)),
    ];
    let mut x = left.x + title.iter().map(|s| width(&s.content)).sum::<u16>();
    let tab_spans = tabs(app);
    for (span, tab) in tab_spans.iter().step_by(2).zip([Tab::Todos, Tab::Ideas]) {
        let w = width(&span.content);
        hits.push(cells(x, left.y, w, left), Target::Tab(tab));
        x += w + 1;
    }
    title.extend(tab_spans);
    if !app.agents.is_empty() {
        title.push(Span::raw("  "));
        title.extend(agents_strip(app));
    }
    frame.render_widget(Paragraph::new(Line::from(title)), left);
    // Right-aligned: the text ends one cell short of the area's right edge.
    let button = width(SEARCH_HINT) - 1;
    hits.push(
        cells(right.x + 1, right.y, button, right),
        Target::SearchButton,
    );
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(SEARCH_HINT, Style::new().fg(Color::DarkGray)),
            Span::styled(dot, Style::new().fg(color)),
        ]))
        .right_aligned(),
        right,
    );

    let rule = "─".repeat(frame.area().width as usize);
    let dim = Style::new().fg(Color::DarkGray);
    if let Some(line) = strip {
        frame.render_widget(Paragraph::new(Span::styled(line, dim)), resources);
    }
    frame.render_widget(Paragraph::new(Span::styled(rule.clone(), dim)), sep1);
    frame.render_widget(Paragraph::new(Span::styled(rule, dim)), sep2);

    if app.tab == Tab::Ideas {
        return render_notes(frame, app, body, footer, hits);
    }

    let rows = app.visible();
    if rows.is_empty() {
        let hint = match app.connection {
            Connection::Live => "No todos yet. Agents add them through tuido-mcp, or press a.",
            Connection::Offline => "No todos yet. Waiting for tuido-service…",
        };
        let mut lines = Vec::new();
        if let Some(dir) = app
            .key
            .project
            .strip_prefix(tuido_core::context::PATH_PREFIX)
        {
            lines.push(Line::from(Span::styled(
                format!("not in a git repository: showing the list for {dir}"),
                dim,
            )));
        }
        lines.push(Line::from(Span::styled(hint, dim)));
        frame.render_widget(Paragraph::new(lines), body);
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
        for k in 0..body.height {
            let idx = state.offset() + k as usize;
            let Some((depth, n)) = rows.get(idx) else {
                break;
            };
            let y = body.y + k;
            hits.push(cells(body.x, y, body.width, body), Target::Row(idx));
            if !n.children.is_empty() {
                let x = body.x + 2 * *depth as u16;
                hits.push(cells(x, y, 2, body), Target::Fold(idx));
            }
        }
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

    if let Mode::PickResource { selected } = app.mode {
        render_picker(frame, app, selected, body);
    }

    let foot = footer_line(app, KEYS);
    frame.render_widget(Paragraph::new(foot), footer);
}

/// The `R` picker, over the bottom of the body: one row per holder
/// (`pi  ■ tuido / 3: smoke tests`) and per resource with a free slot.
fn render_picker(frame: &mut Frame, app: &App, selected: usize, body: Rect) {
    let rows = app.resource_rows();
    let items: Vec<ListItem> = rows
        .iter()
        .map(|(r, h)| {
            let text = match h {
                Some(h) => match &h.purpose {
                    Some(p) => format!("{}  ■ {}: {p}", r.name, h.label),
                    None => format!("{}  ■ {}", r.name, h.label),
                },
                None => format!("{}  □ free", r.name),
            };
            ListItem::new(text)
        })
        .collect();
    let height = (rows.len() as u16 + 2).min(body.height);
    let area = Rect::new(body.x, body.bottom() - height, body.width, height);
    frame.render_widget(Clear, area);
    let list = List::new(items)
        .block(Block::bordered().title(" resources "))
        .highlight_style(Style::new().add_modifier(Modifier::REVERSED));
    let mut state = ListState::default().with_selected(Some(selected));
    frame.render_stateful_widget(list, area, &mut state);
}

/// `agents: <label> ●|○ …`: ● working, ○ idle or unknown.
fn agents_strip(app: &App) -> Vec<Span<'static>> {
    let dim = Style::new().fg(Color::DarkGray);
    let mut spans = vec![Span::styled("agents:", dim)];
    for a in &app.agents {
        let working = a.shown_state() == Some("working");
        let (dot, color) = if working {
            ("●", Color::Green)
        } else {
            ("○", Color::DarkGray)
        };
        spans.push(Span::raw(format!(" {} ", a.label())));
        spans.push(Span::styled(dot, Style::new().fg(color)));
    }
    spans
}

/// `[Todos] Ideas` or `Todos [Ideas]`; the Ideas label carries `•` when
/// dirty, or `· saved HH:MM` after this pane's own save.
fn tabs(app: &App) -> Vec<Span<'static>> {
    let notes = if app.notes.dirty() {
        "Ideas •".to_string()
    } else if let Some(at) = app.notes.saved_at {
        format!("Ideas · saved {}", at.with_timezone(&Local).format("%H:%M"))
    } else {
        "Ideas".to_string()
    };
    let label = |name: String, on: bool| {
        if on {
            Span::styled(
                format!("[{name}]"),
                Style::new().add_modifier(Modifier::BOLD),
            )
        } else {
            Span::styled(name, Style::new().fg(Color::DarkGray))
        }
    };
    vec![
        label("Todos".into(), app.tab == Tab::Todos),
        Span::raw(" "),
        label(notes, app.tab == Tab::Ideas),
    ]
}

fn render_notes(frame: &mut Frame, app: &mut App, body: Rect, footer: Rect, hits: &mut HitMap) {
    let dim = Style::new().fg(Color::DarkGray);
    if !app.notes.loaded {
        frame.render_widget(Paragraph::new(Span::styled("loading…", dim)), body);
        frame.render_widget(Paragraph::new(footer_line(app, NOTES_KEYS)), footer);
        return;
    }
    let locked = app.ideas.is_some();
    let [banner, content, bar] = Layout::vertical([
        Constraint::Length(u16::from(locked)),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .areas(body);
    if let Some(b) = &app.ideas {
        let lead = format!("brainstorming in {} — ", batch_where(b));
        let (open, cancel) = ("[open]", "[cancel]");
        let x = banner.x + width(&lead);
        hits.push(cells(x, banner.y, width(open), banner), Target::IdeasOpen);
        let cx = x + width(open) + 1;
        hits.push(
            cells(cx, banner.y, width(cancel), banner),
            Target::IdeasCancel,
        );
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(lead, Style::new().fg(Color::Yellow)),
                Span::styled(open, Style::new().add_modifier(Modifier::BOLD)),
                Span::raw(" "),
                Span::styled(cancel, Style::new().add_modifier(Modifier::BOLD)),
            ])),
            banner,
        );
    }

    // The action bar: Send (unless locked) and the past toggle.
    let past_label = format!("past ({})", app.history.len());
    let mut x = bar.x;
    let mut spans = Vec::new();
    if !locked {
        let send = "[ Send ▸ ]";
        hits.push(cells(x, bar.y, width(send), bar), Target::IdeasSend);
        x += width(send);
        if app.hc_available {
            spans.push(Span::styled(
                send,
                Style::new().add_modifier(Modifier::BOLD),
            ));
        } else {
            let note = " needs hc";
            spans.push(Span::styled(format!("{send}{note}"), dim));
            x += width(note);
        }
        spans.push(Span::raw("  "));
        x += 2;
    }
    hits.push(cells(x, bar.y, width(&past_label), bar), Target::PastToggle);
    let toggle = if app.past.is_some() {
        Style::new().add_modifier(Modifier::BOLD)
    } else {
        dim
    };
    spans.push(Span::styled(past_label, toggle));
    frame.render_widget(Paragraph::new(Line::from(spans)), bar);

    if let Some(p) = app.past.clone() {
        render_past(frame, app, &p, content, hits);
    } else {
        hits.push(content, Target::Editor);
        frame.render_widget(
            EditorView::new(&mut app.notes.editor)
                .theme(EditorTheme::default().hide_status_line())
                .wrap(true),
            content,
        );
    }
    let hint = if app.past.as_ref().is_some_and(|p| p.open) {
        PAST_OPEN_KEYS.to_string()
    } else if app.past.is_some() {
        PAST_KEYS.to_string()
    } else if locked {
        LOCKED_KEYS.to_string()
    } else if app.notes.editing() {
        format!(
            "{}  esc normal",
            app.notes.editor.mode.name().to_uppercase()
        )
    } else {
        NOTES_KEYS.to_string()
    };
    frame.render_widget(Paragraph::new(footer_line(app, &hint)), footer);
}

/// `2026-12-09 14:03  archived  summary  (3 tasks)`
fn past_line(b: &IdeaBatch) -> String {
    let n = b.todos.len();
    format!(
        "{}  {}  {}  ({n} task{})",
        b.started_at.with_timezone(&Local).format("%Y-%m-%d %H:%M"),
        b.status.as_str(),
        b.summary.as_deref().unwrap_or(""),
        if n == 1 { "" } else { "s" }
    )
}

/// First row of the past list to show so `selected` stays in view.
fn past_offset(selected: usize, height: usize) -> usize {
    (selected + 1).saturating_sub(height.max(1))
}

/// The `past (N)` list, or one batch read-only with its tasks.
fn render_past(frame: &mut Frame, app: &App, p: &Past, area: Rect, hits: &mut HitMap) {
    let dim = Style::new().fg(Color::DarkGray);
    if app.history.is_empty() {
        frame.render_widget(Paragraph::new(Span::styled("no past ideas", dim)), area);
        return;
    }
    if p.open {
        let Some(b) = app.history.get(p.selected) else {
            return;
        };
        let mut lines = vec![
            Line::from(Span::styled(
                past_line(b),
                Style::new().add_modifier(Modifier::BOLD),
            )),
            Line::raw(""),
        ];
        lines.extend(b.body.lines().map(|l| Line::raw(l.to_string())));
        lines.push(Line::raw(""));
        lines.push(Line::from(Span::styled("tasks:", dim)));
        for t in &b.todos {
            lines.push(Line::raw(format!(
                "  {:<8} {}",
                t.change,
                t.title.as_deref().unwrap_or("(deleted)")
            )));
        }
        if b.todos.is_empty() {
            lines.push(Line::from(Span::styled("  none", dim)));
        }
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
        return;
    }
    let offset = past_offset(p.selected, area.height as usize);
    for (i, b) in app
        .history
        .iter()
        .enumerate()
        .skip(offset)
        .take(area.height as usize)
    {
        let row = Rect::new(area.x, area.y + (i - offset) as u16, area.width, 1);
        hits.push(row, Target::PastRow(i));
        let style = if i == p.selected {
            Style::new().add_modifier(Modifier::REVERSED)
        } else {
            Style::new()
        };
        frame.render_widget(Paragraph::new(Span::styled(past_line(b), style)), row);
    }
}

/// The footer every view shares: the open prompt, the delete confirmation, the
/// last error or the pending-restart notice; otherwise `hint`.
pub fn footer_line<'a>(app: &App, hint: &'a str) -> Line<'a> {
    let dim = Style::new().fg(Color::DarkGray);
    // Derived from state, not kept in `message`, which every key clears.
    let pending = app
        .restart_pending
        .then(|| Span::styled(RESTART_PENDING, Style::new().fg(Color::Magenta)));
    match (&app.mode, &app.message) {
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
        (Mode::ConfirmUnclaim { label, .. }, _) => Line::from(Span::styled(
            format!("Unclaim from {label}? y/n"),
            Style::new().fg(Color::Red),
        )),
        (
            Mode::ConfirmForceRelease {
                name,
                holder,
                label,
            },
            _,
        ) => Line::from(Span::styled(
            if holder == "user" {
                format!("Release your hold on {name}? y/n")
            } else {
                format!("Force-release {name} from {label}? y/n")
            },
            Style::new().fg(Color::Red),
        )),
        (Mode::ConfirmSend, _) => Line::from(Span::styled(
            "Send to a new brainstorming agent? y/n",
            Style::new().fg(Color::Red),
        )),
        (Mode::ConfirmCancelIdeas, _) => Line::from(Span::styled(
            "Cancel the brainstorm? y/n",
            Style::new().fg(Color::Red),
        )),
        (Mode::PickResource { .. }, _) => {
            Line::from(Span::styled(PICKER_KEYS, Style::new().fg(Color::Yellow)))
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
        // News that is not an error: yellow, in place of the hint.
        (Mode::Normal, None) if app.notice.is_some() => {
            let mut spans = vec![Span::styled(
                app.notice.clone().unwrap_or_default(),
                Style::new().fg(Color::Yellow),
            )];
            if let Some(p) = pending {
                spans.push(Span::raw("  "));
                spans.push(p);
            }
            Line::from(spans)
        }
        // The notice goes in front of the hint (Notes editor, search query).
        (Mode::Normal, None) if pending.is_some() => {
            let mut spans: Vec<Span> = pending.into_iter().collect();
            spans.push(Span::raw("  "));
            spans.push(Span::styled(hint, dim));
            Line::from(spans)
        }
        (Mode::Normal, None) => Line::from(Span::styled(hint, dim)),
    }
}

fn live_dot(app: &App) -> (&'static str, Color) {
    match app.connection {
        Connection::Live => ("● live", Color::Green),
        Connection::Offline => ("○ offline", Color::DarkGray),
    }
}

fn render_search(frame: &mut Frame, app: &App, s: &SearchView, hits: &mut HitMap) {
    let dim = Style::new().fg(Color::DarkGray);
    let [header, query, body, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .areas(frame.area());

    let (dot, color) = live_dot(app);
    let [left, right] = Layout::horizontal([
        Constraint::Min(1),
        Constraint::Length(dot.chars().count() as u16 + 1),
    ])
    .areas(header);
    hits.push(cells(left.x, left.y, width("← back"), left), Target::Back);
    frame.render_widget(Paragraph::new("← back"), left);
    frame.render_widget(
        Paragraph::new(Span::styled(dot, Style::new().fg(color))).right_aligned(),
        right,
    );

    let cursor = if s.editing { "▏" } else { "" };
    let lists = if s.all_lists {
        "[all lists]"
    } else {
        "[this list]"
    };
    let done = if s.include_done {
        "[with done]"
    } else {
        "[open only]"
    };
    let prefix = format!("/ {}{cursor}  ", s.query);
    hits.push(query, Target::Query);
    let scope_x = query.x + width(&prefix);
    hits.push(
        cells(scope_x, query.y, width(lists), query),
        Target::ScopeToggle,
    );
    hits.push(
        cells(scope_x + width(lists) + 1, query.y, width(done), query),
        Target::DoneToggle,
    );
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::raw(prefix),
            Span::styled(format!("{lists} {done}"), dim),
        ])),
        query,
    );

    if s.hits.is_empty() {
        if s.ran.is_some() {
            frame.render_widget(Paragraph::new(Span::styled("no matches", dim)), body);
        }
    } else {
        let items: Vec<ListItem> = s
            .hits
            .iter()
            .map(|h| {
                let mut spans = vec![Span::raw(format!("{} {}", status_glyph(h.status), h.title))];
                if !h.snippet.is_empty() {
                    spans.push(Span::styled(format!("  {}", h.snippet), dim));
                }
                if s.all_lists {
                    let list = match &h.key.branch {
                        Some(b) => format!("{} @ {b}", h.key.display_name()),
                        None => h.key.display_name(),
                    };
                    spans.push(Span::styled(format!("  · {list}"), dim));
                }
                ListItem::new(Line::from(spans))
            })
            .collect();
        let list = List::new(items).highlight_style(Style::new().add_modifier(Modifier::REVERSED));
        let mut state = ListState::default().with_selected((!s.editing).then_some(s.selected));
        frame.render_stateful_widget(list, body, &mut state);
        for k in 0..body.height {
            let idx = state.offset() + k as usize;
            if idx >= s.hits.len() {
                break;
            }
            hits.push(
                cells(body.x, body.y + k, body.width, body),
                Target::Hit(idx),
            );
        }
    }

    frame.render_widget(Paragraph::new(footer_line(app, SEARCH_KEYS)), footer);
}

fn render_detail(frame: &mut Frame, app: &App, d: &Detail, hits: &mut HitMap) {
    let dim = Style::new().fg(Color::DarkGray);
    let [header, body, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .areas(frame.area());

    let (dot, color) = live_dot(app);
    let [left, right] = Layout::horizontal([
        Constraint::Min(1),
        Constraint::Length(dot.chars().count() as u16 + 1),
    ])
    .areas(header);
    hits.push(cells(left.x, left.y, width("← back"), left), Target::Back);
    frame.render_widget(Paragraph::new("← back"), left);
    frame.render_widget(
        Paragraph::new(Span::styled(dot, Style::new().fg(color))).right_aligned(),
        right,
    );

    match app.shown_todo() {
        None => frame.render_widget(Paragraph::new("deleted — esc to go back"), body),
        Some(t) => {
            let links = app.detail_links();
            let mut top = vec![
                Line::from(Span::styled(
                    t.title.clone(),
                    Style::new().add_modifier(Modifier::BOLD),
                )),
                Line::from(format!("status: {}", status_name(t.effective_status()))),
            ];
            // Row of each clickable line within `top`.
            let mut url_line = None;
            let mut link_lines = Vec::new();
            if let Some(url) = &t.url {
                url_line = Some(top.len());
                top.push(Line::from(format!("url: {url}")));
            }
            for (kind, label) in [
                (LinkKind::WaitsOn, "waits on:"),
                (LinkKind::Blocks, "blocks:"),
            ] {
                if !links.iter().any(|l| l.kind == kind) {
                    continue;
                }
                top.push(Line::from(label));
                for (i, l) in links.iter().enumerate().filter(|(_, l)| l.kind == kind) {
                    let style = if i == d.link {
                        Style::new().add_modifier(Modifier::REVERSED)
                    } else {
                        Style::new()
                    };
                    link_lines.push((top.len(), i));
                    top.push(Line::from(Span::styled(
                        format!("  {} {}", status_glyph(l.status), l.title),
                        style,
                    )));
                }
            }
            let top_h = (top.len() as u16).min(body.height);
            let [fixed, rule, scrolled] = Layout::vertical([
                Constraint::Length(top_h),
                Constraint::Length(1),
                Constraint::Min(0),
            ])
            .areas(body);
            for (line, target) in url_line
                .map(|l| (l, Target::DetailUrl))
                .into_iter()
                .chain(link_lines.into_iter().map(|(l, i)| (l, Target::Link(i))))
            {
                if (line as u16) < fixed.height {
                    hits.push(
                        cells(fixed.x, fixed.y + line as u16, fixed.width, fixed),
                        target,
                    );
                }
            }
            frame.render_widget(Paragraph::new(top), fixed);
            frame.render_widget(
                Paragraph::new(Span::styled("─".repeat(body.width as usize), dim)),
                rule,
            );
            let mut text = Vec::new();
            if let Some(note) = &t.note {
                text.push(Line::from(format!("note: {note}")));
                text.push(Line::from(""));
            }
            for l in t.description.as_deref().unwrap_or("").lines() {
                text.push(Line::from(l.to_string()));
            }
            frame.render_widget(
                Paragraph::new(text)
                    .wrap(Wrap { trim: false })
                    .scroll((d.scroll, 0)),
                scrolled,
            );
        }
    }

    let read_only = d.other.is_some().then(|| match &d.key.branch {
        Some(b) => format!("read-only · {} @ {b}", d.key.display_name()),
        None => format!("read-only · {}", d.key.display_name()),
    });
    let foot = footer_line(app, read_only.as_deref().unwrap_or(DETAIL_KEYS));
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
    if let Some(label) = &t.claimed_by {
        spans.push(Span::styled(format!(" ⚑ {label}"), dim));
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
    #[test]
    fn past_list_scrolls_to_keep_the_selection_in_view() {
        use super::past_offset;
        assert_eq!(past_offset(0, 5), 0);
        assert_eq!(past_offset(4, 5), 0);
        assert_eq!(past_offset(5, 5), 1);
        assert_eq!(past_offset(9, 5), 5);
        assert_eq!(past_offset(3, 0), 3, "a zero-height area never panics");
    }

    use super::*;
    use crate::tui::app::fixtures::{key, sample};
    use crate::tui::app::{App, Connection};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn screen(app: &mut App, w: u16, h: u16) -> String {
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
        let s = screen(&mut app, 90, 14);
        assert!(s.contains("tuido · hatos/tuido @ feat/auth"), "{s}");
        assert!(s.contains("[/ search] ● live"), "{s}");
        assert!(s.contains("/ search  v open"), "{s}");
        assert!(s.contains("▾ [~] Implement auth flow"), "{s}");
        assert!(s.contains("    [x] Add users table migration"), "{s}");
        assert!(s.contains("      [ ] Rate limiting"), "{s}");
        assert!(s.contains("[!] OAuth callback"), "{s}");
        assert!(s.contains("agent:abc"), "{s}");
        assert!(s.contains("q quit"), "{s}");
    }

    #[test]
    fn path_list_says_it_is_not_a_git_repository() {
        let mut app = App::new(&tuido_core::model::ListKey {
            project: "path:/tmp/scratch".into(),
            branch: None,
        });
        app.connection = Connection::Live;
        let s = screen(&mut app, 80, 10);
        assert!(
            s.contains("not in a git repository: showing the list for /tmp/scratch"),
            "{s}"
        );
        // A git list says nothing of the sort.
        let mut git = App::new(&key());
        git.connection = Connection::Live;
        assert!(!screen(&mut git, 80, 10).contains("not in a git repository"));
    }

    #[test]
    fn offline_and_empty() {
        let mut app = App::new(&key());
        let s = screen(&mut app, 64, 10);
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
        let s = screen(&mut app, 64, 12);
        assert!(s.contains("▸ [~] Implement auth flow (4)"), "{s}");
    }

    #[test]
    fn blocked_rows_and_markers() {
        let mut app = App::new(&key());
        let (t, a) = sample();
        app.set_snapshot(t, a);
        let s = screen(&mut app, 80, 12);
        assert!(s.contains("[!] OAuth callback"), "{s}");
        assert!(s.contains("⧗ waiting on: Rate limiting"), "{s}");
        assert!(s.contains("Write docs ≡ ↗"), "{s}");
        assert!(s.contains("b blocker"), "{s}");
    }

    #[test]
    fn agents_strip_renders_labels() {
        use crate::tui::app::fixtures::agent;
        let mut app = App::new(&key());
        let (mut t, a) = sample();
        t[0].claimed_by = Some("work/api".into());
        app.set_snapshot(t, a);
        app.set_agents(vec![
            agent("agent:a", Some("work/api"), Some("working")),
            agent("agent:b", None, None),
            agent("agent:c", None, Some("nudged")),
        ]);
        let s = screen(&mut app, 120, 12);
        assert!(s.contains("agents: work/api ● agent:b ○ agent:c ●"), "{s}");
        assert!(s.contains("Implement auth flow ⚑ work/api"), "{s}");
    }

    #[test]
    fn resources_strip_and_picker_render() {
        use crate::tui::app::fixtures::resources;
        use ratatui::crossterm::event::{KeyCode, KeyEvent};
        let mut app = App::new(&key());
        let (t, a) = sample();
        app.set_snapshot(t, a);
        let plain = screen(&mut app, 90, 14);
        assert!(!plain.contains("■"), "{plain}");
        app.set_resources(resources());
        let s = screen(&mut app, 90, 14);
        let lines: Vec<&str> = s.lines().collect();
        // Right under the header.
        assert!(lines[1].contains("pi ■ tuido / 3 (+2) · phones □□"), "{s}");
        app.on_key(KeyEvent::from(KeyCode::Char('R')));
        let s = screen(&mut app, 90, 14);
        assert!(s.contains("tuido / 3: smoke tests"), "{s}");
        assert!(s.contains("phones"), "{s}");
        assert!(s.contains("⏎ force-release"), "{s}");
        app.on_key(KeyEvent::from(KeyCode::Enter));
        let s = screen(&mut app, 90, 14);
        assert!(s.contains("Force-release pi from tuido / 3? y/n"), "{s}");
    }

    #[test]
    fn own_hold_asks_to_release_not_force() {
        use crate::tui::app::fixtures::resources;
        use ratatui::crossterm::event::{KeyCode, KeyEvent};
        let mut app = App::new(&key());
        let (t, a) = sample();
        app.set_snapshot(t, a);
        let mut rs = resources();
        rs[0].holders[0].holder = "user".into();
        rs[0].holders[0].label = "you".into();
        app.set_resources(rs);
        app.on_key(KeyEvent::from(KeyCode::Char('R')));
        app.on_key(KeyEvent::from(KeyCode::Enter));
        let s = screen(&mut app, 90, 14);
        assert!(s.contains("Release your hold on pi? y/n"), "{s}");
        assert!(!s.contains("Force-release"), "{s}");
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
        let s = screen(&mut app, 120, 12);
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
        let s = screen(&mut app, 120, 12);
        assert!(s.contains("save failed: boom"), "{s}");
        assert!(s.contains("new version installed"), "{s}");
    }

    #[test]
    fn detail_view_renders_fields() {
        let mut app = App::new(&key());
        let (t, a) = sample();
        app.set_snapshot(t, a);
        app.open_detail("o".into());
        let s = screen(&mut app, 80, 20);
        for want in [
            "← back",
            "OAuth callback",
            "status: blocked",
            "waits on:",
            "[ ] Rate limiting",
        ] {
            assert!(s.contains(want), "{want}\n{s}");
        }
        assert!(s.contains("esc back"), "{s}");
        let mut app = App::new(&key());
        let (t, a) = sample();
        app.set_snapshot(t, a);
        app.open_detail("d".into());
        let s = screen(&mut app, 80, 20);
        assert!(s.contains("url: https://github.com/o/r/issues/7"), "{s}");
        assert!(s.contains("Cover the CLI."), "{s}");
    }

    #[test]
    fn deleted_detail_says_deleted() {
        let mut app = App::new(&key());
        let (t, a) = sample();
        app.set_snapshot(t.clone(), a.clone());
        app.open_detail("d".into());
        let mut t = t;
        t.retain(|x| x.id != "d");
        app.set_snapshot(t, a);
        let s = screen(&mut app, 80, 10);
        assert!(s.contains("deleted — esc to go back"), "{s}");
    }

    #[test]
    fn search_view_shows_toggles_and_hits() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent};
        use tuido_core::model::{ListKey, Status};
        use tuido_core::protocol::SearchHit;
        let mut app = App::new(&key());
        let (t, a) = sample();
        app.set_snapshot(t, a);
        app.on_key(KeyEvent::from(KeyCode::Char('/')));
        let s = screen(&mut app, 90, 12);
        assert!(s.contains("← back"), "{s}");
        assert!(
            s.contains("[this list]") && s.contains("[open only]"),
            "{s}"
        );
        assert!(s.contains("/ ▏"), "{s}");
        for c in "oauth".chars() {
            app.on_key(KeyEvent::from(KeyCode::Char(c)));
        }
        app.on_key(KeyEvent::from(KeyCode::Enter));
        app.set_hits(1, Vec::new());
        let s = screen(&mut app, 90, 12);
        assert!(s.contains("no matches"), "{s}");
        assert!(s.contains("/ oauth") && !s.contains('▏'), "{s}");
        app.on_key(KeyEvent::from(KeyCode::Tab));
        let hit = SearchHit {
            key: ListKey {
                project: "path:/tmp/tuido".into(),
                branch: Some("main".into()),
            },
            id: "x".into(),
            title: "Elsewhere".into(),
            status: Status::Pending,
            snippet: "the snip".into(),
        };
        app.set_hits(2, vec![hit]);
        let s = screen(&mut app, 90, 12);
        assert!(s.contains("[all lists]"), "{s}");
        assert!(s.contains("[ ] Elsewhere"), "{s}");
        assert!(s.contains("the snip"), "{s}");
        assert!(s.contains("· tuido @ main"), "{s}");
        assert!(s.contains("esc back  ⏎ search/open"), "{s}");
        assert!(!s.contains("no matches"), "{s}");
    }

    #[test]
    fn notes_tab_shows_dirty_marker_and_saved_time() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent};
        let mut app = App::new(&key());
        let (t, a) = sample();
        app.set_snapshot(t, a);
        app.set_notes(String::new(), None);
        let s = screen(&mut app, 90, 12);
        assert!(s.contains("[Todos] Ideas"), "{s}");
        for c in ['2', 'i', 'x'] {
            app.on_key(KeyEvent::from(KeyCode::Char(c)));
        }
        let s = screen(&mut app, 90, 12);
        assert!(s.contains("Todos [Ideas •]"), "{s}");
        assert!(
            !s.contains("agent:abc"),
            "no activity on the Ideas tab\n{s}"
        );
        assert!(s.contains("INSERT  esc normal"), "{s}");
        let at = chrono::Utc::now();
        app.notes_saved("x".into(), Some(at));
        let s = screen(&mut app, 90, 12);
        let hm = at.with_timezone(&Local).format("%H:%M").to_string();
        assert!(s.contains(&format!("[Ideas · saved {hm}]")), "{s}");
    }

    #[test]
    fn notes_editor_renders_text_and_mode() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent};
        let mut app = App::new(&key());
        app.on_key(KeyEvent::from(KeyCode::Char('2')));
        let s = screen(&mut app, 90, 12);
        assert!(s.contains("loading…"), "{s}");
        app.set_notes("first idea".into(), None);
        let s = screen(&mut app, 90, 12);
        assert!(s.contains("first idea"), "{s}");
        let footer = s.lines().last().unwrap();
        assert!(
            footer.starts_with("NORMAL  i insert  esc send  p past  1 todos  / search  q quit"),
            "{s}"
        );
    }

    #[test]
    fn restart_notice_precedes_notes_mode() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent};
        let mut app = App::new(&key());
        app.set_notes(String::new(), None);
        for c in ['2', 'i', 'x'] {
            app.on_key(KeyEvent::from(KeyCode::Char(c)));
        }
        assert_eq!(app.restart_requested(), None);
        let s = screen(&mut app, 120, 12);
        assert!(
            s.contains("new version installed — restarting after this edit  INSERT  esc normal"),
            "{s}"
        );
    }

    fn find(screen: &str, needle: &str) -> (u16, u16) {
        for (y, line) in screen.lines().enumerate() {
            if let Some(b) = line.find(needle) {
                return (line[..b].chars().count() as u16, y as u16);
            }
        }
        panic!("{needle:?} not on screen:\n{screen}");
    }

    #[test]
    fn render_records_header_row_and_fold_hits() {
        use crate::tui::app::Target;
        let mut app = App::new(&key());
        let (t, a) = sample();
        app.set_snapshot(t, a);
        let s = screen(&mut app, 80, 14);
        let (x, y) = find(&s, "[/ search]");
        assert_eq!(app.hits.at(x, y), Some(&Target::SearchButton));
        assert_eq!(app.hits.at(x + 9, y), Some(&Target::SearchButton));
        let (x, y) = find(&s, "Ideas");
        assert_eq!(app.hits.at(x, y), Some(&Target::Tab(Tab::Ideas)));
        let (x, y) = find(&s, "[Todos]");
        assert_eq!(app.hits.at(x, y), Some(&Target::Tab(Tab::Todos)));
        let (_, row) = find(&s, "Implement auth flow");
        assert_eq!(app.hits.at(0, row), Some(&Target::Fold(0)));
        assert_eq!(app.hits.at(20, row), Some(&Target::Row(0)));
        // A leaf has no fold arrow.
        let (_, row) = find(&s, "Add users table");
        assert_eq!(app.hits.at(0, row), Some(&Target::Row(1)));
    }

    #[test]
    fn scrolled_list_maps_rows_with_offset() {
        use crate::tui::app::Target;
        let mut app = App::new(&key());
        let (t, a) = sample();
        app.set_snapshot(t, a);
        // header, rule, 3 body rows, rule, 1 activity row, footer.
        app.selected = 5;
        let s = screen(&mut app, 80, 8);
        assert!(s.contains("Write docs"), "{s}");
        assert!(!s.contains("Implement auth flow"), "{s}");
        let (_, top) = find(&s, "Rate limiting");
        let Some(Target::Row(off)) = app.hits.at(20, top).cloned() else {
            panic!("no row hit\n{s}");
        };
        assert!(off > 0);
        app.on_mouse(
            ratatui::crossterm::event::MouseEvent {
                kind: ratatui::crossterm::event::MouseEventKind::Down(
                    ratatui::crossterm::event::MouseButton::Left,
                ),
                column: 20,
                row: top,
                modifiers: ratatui::crossterm::event::KeyModifiers::NONE,
            },
            std::time::Instant::now(),
        );
        assert_eq!(app.selected, off);
        assert_eq!(app.selected_node().unwrap().todo.title, "Rate limiting");
    }

    #[test]
    fn detail_records_url_and_link_hits() {
        use crate::tui::app::Target;
        let mut app = App::new(&key());
        let (mut t, a) = sample();
        t[4].url = Some("https://x.test/o".into());
        app.set_snapshot(t, a);
        app.open_detail("o".into());
        let s = screen(&mut app, 80, 14);
        let (x, y) = find(&s, "← back");
        assert_eq!(app.hits.at(x, y), Some(&Target::Back));
        let (x, y) = find(&s, "url: https");
        assert_eq!(app.hits.at(x + 3, y), Some(&Target::DetailUrl));
        let (x, y) = find(&s, "Rate limiting");
        assert_eq!(app.hits.at(x, y), Some(&Target::Link(0)));
    }

    #[test]
    fn search_records_labels_query_and_hits() {
        use crate::tui::app::Target;
        let mut app = App::new(&key());
        let (t, a) = sample();
        app.set_snapshot(t, a);
        app.open_search();
        let s = screen(&mut app, 80, 10);
        let (x, y) = find(&s, "← back");
        assert_eq!(app.hits.at(x, y), Some(&Target::Back));
        let (x, y) = find(&s, "[this list]");
        assert_eq!(app.hits.at(x, y), Some(&Target::ScopeToggle));
        let (x, y) = find(&s, "[open only]");
        assert_eq!(app.hits.at(x, y), Some(&Target::DoneToggle));
        assert_eq!(app.hits.at(1, y), Some(&Target::Query));
    }

    // --- Ideas tab (plan F) ---

    use tuido_core::model::{BatchStatus, BatchTodo, IdeaBatch};

    fn ideas_batch(status: BatchStatus, summary: Option<&str>) -> IdeaBatch {
        IdeaBatch {
            id: "01HXYZABCDEF".into(),
            key: key(),
            body: "the old draft".into(),
            status,
            helper_where: Some("tuido / 6".into()),
            summary: summary.map(Into::into),
            started_at: chrono::Utc::now(),
            finished_at: None,
            todos: vec![
                BatchTodo {
                    todo_id: "t1".into(),
                    title: Some("Write the parser".into()),
                    change: "added".into(),
                },
                BatchTodo {
                    todo_id: "t2".into(),
                    title: None,
                    change: "updated".into(),
                },
            ],
        }
    }

    fn on_ideas_tab(hc: bool) -> App {
        use ratatui::crossterm::event::{KeyCode, KeyEvent};
        let mut app = App::new(&key());
        app.set_notes("first idea".into(), None);
        app.set_ideas(None, vec![], hc);
        app.on_key(KeyEvent::from(KeyCode::Char('2')));
        app
    }

    #[test]
    fn send_button_and_past_toggle_render() {
        let mut app = on_ideas_tab(true);
        let s = screen(&mut app, 90, 12);
        assert!(s.contains("[ Send ▸ ]"), "{s}");
        assert!(!s.contains("needs hc"), "{s}");
        assert!(s.contains("past (0)"), "{s}");
    }

    #[test]
    fn send_disabled_without_hc() {
        use crate::tui::app::Target;
        let mut app = on_ideas_tab(false);
        let s = screen(&mut app, 90, 12);
        assert!(s.contains("[ Send ▸ ] needs hc"), "{s}");
        let (x, y) = find(&s, "[ Send");
        assert_eq!(app.hits.at(x, y), Some(&Target::IdeasSend));
    }

    #[test]
    fn locked_banner_and_read_only() {
        use crate::tui::app::Target;
        let mut app = on_ideas_tab(true);
        app.set_ideas(
            Some(ideas_batch(BatchStatus::Brainstorming, None)),
            vec![],
            true,
        );
        let s = screen(&mut app, 90, 12);
        assert!(
            s.contains("brainstorming in tuido / 6 — [open] [cancel]"),
            "{s}"
        );
        assert!(s.contains("first idea"), "{s}");
        assert!(!s.contains("[ Send ▸ ]"), "{s}");
        let (x, y) = find(&s, "[open]");
        assert_eq!(app.hits.at(x, y), Some(&Target::IdeasOpen));
        let (x, y) = find(&s, "[cancel]");
        assert_eq!(app.hits.at(x, y), Some(&Target::IdeasCancel));
    }

    #[test]
    fn confirm_prompts_render() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent};
        let mut app = on_ideas_tab(true);
        app.on_key(KeyEvent::from(KeyCode::Esc));
        let s = screen(&mut app, 90, 12);
        assert!(s.contains("Send to a new brainstorming agent? y/n"), "{s}");
    }

    #[test]
    fn history_lists_batches() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent};
        let mut app = on_ideas_tab(true);
        app.set_ideas(
            None,
            vec![
                ideas_batch(BatchStatus::Archived, Some("did a thing")),
                ideas_batch(BatchStatus::Abandoned, Some("cancelled")),
            ],
            true,
        );
        let s = screen(&mut app, 90, 12);
        assert!(s.contains("past (2)"), "{s}");
        app.on_key(KeyEvent::from(KeyCode::Char('p')));
        let s = screen(&mut app, 90, 12);
        assert!(s.contains("archived"), "{s}");
        assert!(s.contains("did a thing"), "{s}");
        assert!(s.contains("2 tasks"), "{s}");
        assert!(s.contains("abandoned"), "{s}");
        assert!(!s.contains("first idea"), "{s}");
        app.on_key(KeyEvent::from(KeyCode::Enter));
        let s = screen(&mut app, 90, 14);
        assert!(s.contains("the old draft"), "{s}");
        assert!(s.contains("Write the parser"), "{s}");
        assert!(s.contains("(deleted)"), "{s}");
    }
}
