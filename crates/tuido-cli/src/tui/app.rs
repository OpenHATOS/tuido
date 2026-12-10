//! TUI state and key handling. Pure: no I/O, so it is unit-tested directly.

use std::collections::{HashMap, HashSet};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use tuido_core::model::{Activity, ListKey, Status, Todo, dependents};
use tuido_core::tree::{TodoNode, build_tree, flatten};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Connection {
    Live,
    Offline,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputPurpose {
    Add {
        parent_id: Option<String>,
    },
    Rename {
        id: String,
    },
    /// A new todo that `blocks` will wait on, placed among its siblings.
    AddBlocker {
        blocks: String,
        parent_id: Option<String>,
    },
    EditUrl {
        id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    Normal,
    Input {
        purpose: InputPurpose,
        buffer: String,
    },
    ConfirmDelete {
        id: String,
        title: String,
    },
}

/// Something the event loop must do on the user's behalf.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Quit,
    Add {
        parent_id: Option<String>,
        title: String,
    },
    SetStatus {
        id: String,
        status: Status,
    },
    Rename {
        id: String,
        title: String,
    },
    Delete {
        id: String,
    },
    AddBlocker {
        blocks: String,
        parent_id: Option<String>,
        title: String,
    },
    /// An empty `url` clears it.
    SetUrl {
        id: String,
        url: String,
    },
    OpenUrl {
        url: String,
    },
    EditDescription {
        id: String,
        current: String,
    },
    /// Re-exec the TUI: a new version is installed.
    Restart,
}

/// PgUp/PgDn step in the detail view.
pub const PAGE: u16 = 10;

/// A todo's full-screen detail.
#[derive(Debug, Clone, PartialEq)]
pub struct Detail {
    pub key: ListKey,
    pub id: String,
    /// Some: a read-only snapshot of another list's todos (Task 4). None: this list, live.
    pub other: Option<Vec<Todo>>,
    pub scroll: u16,
    /// Index into `App::detail_links()`.
    pub link: usize,
}

/// A view pushed over the main list.
#[derive(Debug, Clone, PartialEq)]
pub enum View {
    Detail(Detail),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkKind {
    WaitsOn,
    Blocks,
}

/// A todo linked from the detail view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub id: String,
    pub title: String,
    pub status: Status,
    pub kind: LinkKind,
}

pub struct App {
    /// This pane's list.
    pub key: ListKey,
    /// Flat copy of the last snapshot.
    pub todos: Vec<Todo>,
    /// Views over the main one; empty = main view.
    pub stack: Vec<View>,
    /// `repo @ branch`, shown in the header.
    pub title: String,
    pub connection: Connection,
    pub roots: Vec<TodoNode>,
    pub activity: Vec<Activity>,
    pub folded: HashSet<String>,
    pub selected: usize,
    pub mode: Mode,
    /// Last error or notice, shown in the footer until the next key.
    pub message: Option<String>,
    /// Todo id → title, for "waiting on" labels.
    pub titles: HashMap<String, String>,
    /// The service restarted onto a new version while the user was typing;
    /// the TUI restarts as soon as the prompt closes.
    pub restart_pending: bool,
    /// Todo to select once it appears in a snapshot (kept across a restart).
    select_pending: Option<String>,
    /// Until the next key, a restart waits (an error the user must see is in
    /// the footer). See `hold_restart`.
    restart_held: bool,
}

/// Space cycles pending → in_progress → done → pending; blocked resumes.
pub fn next_status(s: Status) -> Status {
    match s {
        Status::Pending | Status::Blocked => Status::InProgress,
        Status::InProgress => Status::Done,
        Status::Done => Status::Pending,
    }
}

impl App {
    pub fn new(key: &ListKey) -> App {
        let title = match &key.branch {
            Some(b) => format!("{} @ {b}", key.display_name()),
            None => key.display_name(),
        };
        App {
            key: key.clone(),
            todos: Vec::new(),
            stack: Vec::new(),
            title,
            connection: Connection::Offline,
            roots: Vec::new(),
            activity: Vec::new(),
            folded: HashSet::new(),
            selected: 0,
            mode: Mode::Normal,
            message: None,
            titles: HashMap::new(),
            restart_pending: false,
            select_pending: None,
            restart_held: false,
        }
    }

    /// Hold any restart requested before the user's next key, so the footer
    /// message (a failed save) is seen and the edit isn't silently lost. A
    /// held restart becomes pending and runs after that key.
    pub fn hold_restart(&mut self) {
        self.restart_held = true;
    }

    /// The service is restarting. Some(Action::Restart) now, unless the user is
    /// typing (Mode::Input with a non-empty buffer): then remember it and return None.
    /// Also None while one is already pending or held.
    pub fn restart_requested(&mut self) -> Option<Action> {
        if self.restart_pending
            || self.restart_held
            || matches!(&self.mode, Mode::Input { buffer, .. } if !buffer.is_empty())
        {
            self.restart_pending = true;
            None
        } else {
            Some(Action::Restart)
        }
    }

    /// True once a deferred restart may run (the prompt closed); clears it.
    pub fn take_due_restart(&mut self) -> bool {
        if self.restart_pending && !self.restart_held && !matches!(self.mode, Mode::Input { .. }) {
            self.restart_pending = false;
            true
        } else {
            false
        }
    }

    /// Select this todo when it first appears in a snapshot.
    pub fn select_on_load(&mut self, id: String) {
        self.select_pending = Some(id);
    }

    /// Replace the data, keeping the selection on the same todo if it still exists.
    pub fn set_snapshot(&mut self, todos: Vec<Todo>, activity: Vec<Activity>) {
        let keep = self.selected_node().map(|n| n.todo.id.clone());
        let ids: HashSet<String> = todos.iter().map(|t| t.id.clone()).collect();
        let keep = match keep {
            Some(id) => Some(id),
            None => self.select_pending.take_if(|id| ids.contains(id)),
        };
        self.folded.retain(|id| ids.contains(id));
        self.todos = todos.clone();
        self.titles = todos
            .iter()
            .map(|t| (t.id.clone(), t.title.clone()))
            .collect();
        self.roots = build_tree(todos);
        self.activity = activity;
        let visible = self.visible();
        self.selected = keep
            .and_then(|id| visible.iter().position(|(_, n)| n.todo.id == id))
            .unwrap_or(self.selected)
            .min(visible.len().saturating_sub(1));
        self.clamp_link();
    }

    /// Rows currently shown: depth-first, children of folded nodes hidden.
    pub fn visible(&self) -> Vec<(usize, &TodoNode)> {
        flatten(&self.roots, &|id| self.folded.contains(id))
    }

    pub fn selected_node(&self) -> Option<&TodoNode> {
        self.visible().get(self.selected).map(|(_, n)| *n)
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Option<Action> {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Some(Action::Quit);
        }
        self.message = None;
        self.restart_held = false;
        match std::mem::replace(&mut self.mode, Mode::Normal) {
            Mode::Normal => self.normal_key(key.code),
            Mode::Input {
                purpose,
                mut buffer,
            } => match key.code {
                KeyCode::Esc => None,
                KeyCode::Enter => {
                    let text = buffer.trim().to_string();
                    if let InputPurpose::EditUrl { id } = purpose {
                        return Some(Action::SetUrl { id, url: text });
                    }
                    if text.is_empty() {
                        return None;
                    }
                    Some(match purpose {
                        InputPurpose::Add { parent_id } => Action::Add {
                            parent_id,
                            title: text,
                        },
                        InputPurpose::Rename { id } => Action::Rename { id, title: text },
                        InputPurpose::AddBlocker { blocks, parent_id } => Action::AddBlocker {
                            blocks,
                            parent_id,
                            title: text,
                        },
                        InputPurpose::EditUrl { .. } => unreachable!("handled above"),
                    })
                }
                code => {
                    match code {
                        KeyCode::Backspace => {
                            buffer.pop();
                        }
                        KeyCode::Char(c) => buffer.push(c),
                        _ => {}
                    }
                    self.mode = Mode::Input { purpose, buffer };
                    None
                }
            },
            Mode::ConfirmDelete { id, .. } => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => Some(Action::Delete { id }),
                _ => None,
            },
        }
    }

    /// Push the detail view of a todo in this list.
    pub fn open_detail(&mut self, id: String) {
        self.stack.push(View::Detail(Detail {
            key: self.key.clone(),
            id,
            other: None,
            scroll: 0,
            link: 0,
        }));
    }

    /// Pop one view; nothing on the main view.
    pub fn back(&mut self) {
        self.stack.pop();
        self.clamp_link();
    }

    /// Keep the top detail's link inside `detail_links()` after the data changed.
    fn clamp_link(&mut self) {
        let max = self.detail_links().len().saturating_sub(1);
        if let Some(View::Detail(d)) = self.stack.last_mut() {
            d.link = d.link.min(max);
        }
    }

    fn top_detail(&self) -> Option<&Detail> {
        match self.stack.last() {
            Some(View::Detail(d)) => Some(d),
            None => None,
        }
    }

    /// The todos the top detail view reads from.
    fn detail_todos(&self) -> &[Todo] {
        match self.top_detail() {
            Some(Detail { other: Some(t), .. }) => t,
            _ => &self.todos,
        }
    }

    /// The top detail view's todo; None when it was deleted (or no detail).
    pub fn shown_todo(&self) -> Option<&Todo> {
        let d = self.top_detail()?;
        self.detail_todos().iter().find(|t| t.id == d.id)
    }

    /// What the shown todo waits on (all, in order), then what waits on it.
    pub fn detail_links(&self) -> Vec<Link> {
        let Some(t) = self.shown_todo() else {
            return Vec::new();
        };
        let todos = self.detail_todos();
        let link = |o: &Todo, kind| Link {
            id: o.id.clone(),
            title: o.title.clone(),
            status: o.effective_status(),
            kind,
        };
        let waits = t
            .blocked_by
            .iter()
            .filter_map(|b| todos.iter().find(|o| &o.id == b))
            .map(|o| link(o, LinkKind::WaitsOn));
        let blocks = dependents(todos, &t.id)
            .into_iter()
            .map(|o| link(o, LinkKind::Blocks));
        waits.chain(blocks).collect()
    }

    fn normal_key(&mut self, code: KeyCode) -> Option<Action> {
        if self.top_detail().is_some() {
            return self.detail_key(code);
        }
        let len = self.visible().len();
        let sel = self.selected_node().map(|n| n.todo.clone());
        match code {
            KeyCode::Char('q') => return Some(Action::Quit),
            KeyCode::Char('v') => {
                if let Some(t) = sel {
                    self.open_detail(t.id);
                }
            }
            KeyCode::Char('j') | KeyCode::Down => {
                self.selected = (self.selected + 1).min(len.saturating_sub(1))
            }
            KeyCode::Char('k') | KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Enter | KeyCode::Tab => {
                if let Some(t) = sel
                    && !self.folded.remove(&t.id)
                {
                    self.folded.insert(t.id);
                }
            }
            KeyCode::Char(c @ (' ' | 'u' | 'o' | 'E' | 'e')) => {
                return match sel {
                    Some(t) => self.todo_key(t, KeyCode::Char(c)),
                    None if c == 'o' => {
                        self.message = Some("no url on this todo".into());
                        None
                    }
                    None => None,
                };
            }
            KeyCode::Char('b') => {
                if let Some(t) = sel {
                    self.mode = Mode::Input {
                        purpose: InputPurpose::AddBlocker {
                            blocks: t.id,
                            parent_id: t.parent_id,
                        },
                        buffer: String::new(),
                    };
                }
            }
            KeyCode::Char('a') => {
                let parent_id = sel.and_then(|t| t.parent_id);
                self.mode = Mode::Input {
                    purpose: InputPurpose::Add { parent_id },
                    buffer: String::new(),
                };
            }
            KeyCode::Char('A') => {
                let parent_id = sel.map(|t| t.id);
                self.mode = Mode::Input {
                    purpose: InputPurpose::Add { parent_id },
                    buffer: String::new(),
                };
            }
            KeyCode::Char('d') => {
                if let Some(t) = sel {
                    self.mode = Mode::ConfirmDelete {
                        id: t.id,
                        title: t.title,
                    };
                }
            }
            _ => {}
        }
        None
    }

    /// `space`, `e`, `u`, `E` and `o` on a todo, from the list or the detail view.
    fn todo_key(&mut self, t: Todo, code: KeyCode) -> Option<Action> {
        match code {
            KeyCode::Char(' ') => {
                return Some(Action::SetStatus {
                    id: t.id,
                    status: next_status(t.status),
                });
            }
            KeyCode::Char('u') => {
                self.mode = Mode::Input {
                    purpose: InputPurpose::EditUrl { id: t.id },
                    buffer: t.url.unwrap_or_default(),
                };
            }
            KeyCode::Char('o') => match t.url {
                Some(url) => return Some(Action::OpenUrl { url }),
                None => self.message = Some("no url on this todo".into()),
            },
            KeyCode::Char('E') => {
                return Some(Action::EditDescription {
                    id: t.id,
                    current: t.description.unwrap_or_default(),
                });
            }
            KeyCode::Char('e') => {
                self.mode = Mode::Input {
                    purpose: InputPurpose::Rename { id: t.id },
                    buffer: t.title,
                };
            }
            _ => {}
        }
        None
    }

    fn detail_key(&mut self, code: KeyCode) -> Option<Action> {
        if code == KeyCode::Esc {
            self.back();
            return None;
        }
        let shown = self.shown_todo().cloned()?;
        let links = self.detail_links();
        let Some(View::Detail(d)) = self.stack.last_mut() else {
            return None;
        };
        match code {
            KeyCode::Char('j') | KeyCode::Down => {
                d.link = (d.link + 1).min(links.len().saturating_sub(1));
            }
            KeyCode::Char('k') | KeyCode::Up => d.link = d.link.saturating_sub(1),
            KeyCode::PageDown => d.scroll = d.scroll.saturating_add(PAGE),
            KeyCode::PageUp => d.scroll = d.scroll.saturating_sub(PAGE),
            KeyCode::Enter => {
                if let Some(l) = links.get(d.link) {
                    let next = Detail {
                        key: d.key.clone(),
                        id: l.id.clone(),
                        other: d.other.clone(),
                        scroll: 0,
                        link: 0,
                    };
                    self.stack.push(View::Detail(next));
                }
            }
            KeyCode::Char(' ' | 'e' | 'u' | 'E' | 'o') => {
                if d.other.is_some() {
                    self.message =
                        Some("read-only: open that branch with tuido -b <branch>".into());
                } else {
                    return self.todo_key(shown, code);
                }
            }
            _ => {}
        }
        None
    }
}

#[cfg(test)]
pub(crate) mod fixtures {
    use chrono::Utc;
    use tuido_core::model::{Activity, ListKey, Status, Todo};

    pub fn todo(id: &str, parent: Option<&str>, pos: i64, status: Status, title: &str) -> Todo {
        Todo {
            id: id.into(),
            list_id: "l".into(),
            parent_id: parent.map(Into::into),
            title: title.into(),
            note: None,
            status,
            position: pos,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            created_by: "u".into(),
            updated_by: "u".into(),
            url: None,
            description: None,
            blocked_by: Vec::new(),
            waiting_on: Vec::new(),
        }
    }

    pub fn key() -> ListKey {
        ListKey {
            project: "/home/u/projects/hatos/tuido/.git".into(),
            branch: Some("feat/auth".into()),
        }
    }

    /// The mockup from the design: a parent with three children, one nested deeper.
    pub fn sample() -> (Vec<Todo>, Vec<Activity>) {
        let mut oauth = todo("o", Some("p"), 2, Status::Pending, "OAuth callback");
        oauth.blocked_by = vec!["r".into()];
        oauth.waiting_on = vec!["r".into()];
        let mut docs = todo("d", None, 1, Status::Pending, "Write docs");
        docs.url = Some("https://github.com/o/r/issues/7".into());
        docs.description = Some("Cover the CLI.".into());
        let todos = vec![
            todo("p", None, 0, Status::InProgress, "Implement auth flow"),
            todo("m", Some("p"), 0, Status::Done, "Add users table migration"),
            todo("l", Some("p"), 1, Status::InProgress, "Login endpoint"),
            todo("r", Some("l"), 0, Status::Pending, "Rate limiting"),
            oauth,
            docs,
        ];
        let activity = vec![Activity {
            id: "a1".into(),
            list_id: "l".into(),
            todo_id: Some("m".into()),
            actor: "agent:abc".into(),
            action: "update".into(),
            summary: "status → done: \"Add users table migration\"".into(),
            at: Utc::now(),
        }];
        (todos, activity)
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use tuido_core::model::Status;

    fn press(app: &mut App, code: KeyCode) -> Option<Action> {
        app.on_key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn type_str(app: &mut App, s: &str) {
        for c in s.chars() {
            assert!(press(app, KeyCode::Char(c)).is_none());
        }
    }

    fn loaded() -> App {
        let mut app = App::new(&key());
        let (t, a) = sample();
        app.set_snapshot(t, a);
        app
    }

    fn selected_id(app: &App) -> String {
        app.selected_node().unwrap().todo.id.clone()
    }

    #[test]
    fn title_and_initial_state() {
        let app = App::new(&key());
        assert_eq!(app.title, "hatos/tuido @ feat/auth");
        assert_eq!(app.connection, Connection::Offline);
        assert!(app.selected_node().is_none());
    }

    #[test]
    fn navigation_is_clamped() {
        let mut app = loaded();
        assert_eq!(selected_id(&app), "p");
        press(&mut app, KeyCode::Char('k'));
        assert_eq!(selected_id(&app), "p");
        for _ in 0..10 {
            press(&mut app, KeyCode::Char('j'));
        }
        assert_eq!(selected_id(&app), "d");
        press(&mut app, KeyCode::Up);
        assert_eq!(selected_id(&app), "o");
    }

    #[test]
    fn enter_folds_children() {
        let mut app = loaded();
        assert_eq!(app.visible().len(), 6);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.visible().len(), 2);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.visible().len(), 6);
    }

    #[test]
    fn space_cycles_status() {
        let mut app = loaded();
        // p is in_progress → done
        assert_eq!(
            press(&mut app, KeyCode::Char(' ')),
            Some(Action::SetStatus {
                id: "p".into(),
                status: Status::Done
            })
        );
        assert_eq!(next_status(Status::Pending), Status::InProgress);
        assert_eq!(next_status(Status::Done), Status::Pending);
        assert_eq!(next_status(Status::Blocked), Status::InProgress);
    }

    #[test]
    fn add_sibling_and_child() {
        let mut app = loaded();
        press(&mut app, KeyCode::Char('j')); // m, child of p
        assert!(press(&mut app, KeyCode::Char('a')).is_none());
        type_str(&mut app, "new");
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            Some(Action::Add {
                parent_id: Some("p".into()),
                title: "new".into()
            })
        );
        assert!(press(&mut app, KeyCode::Char('A')).is_none());
        type_str(&mut app, "kid");
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            Some(Action::Add {
                parent_id: Some("m".into()),
                title: "kid".into()
            })
        );
    }

    #[test]
    fn add_on_empty_list_is_top_level() {
        let mut app = App::new(&key());
        press(&mut app, KeyCode::Char('a'));
        type_str(&mut app, "first");
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            Some(Action::Add {
                parent_id: None,
                title: "first".into()
            })
        );
    }

    #[test]
    fn input_editing_and_cancel() {
        let mut app = loaded();
        press(&mut app, KeyCode::Char('a'));
        type_str(&mut app, "ab");
        press(&mut app, KeyCode::Backspace);
        assert!(matches!(&app.mode, Mode::Input { buffer, .. } if buffer == "a"));
        assert!(press(&mut app, KeyCode::Esc).is_none());
        assert_eq!(app.mode, Mode::Normal);
        // q inside input is text, not quit
        press(&mut app, KeyCode::Char('a'));
        assert!(press(&mut app, KeyCode::Char('q')).is_none());
        // blank input submits nothing
        press(&mut app, KeyCode::Backspace);
        assert!(press(&mut app, KeyCode::Enter).is_none());
        assert_eq!(app.mode, Mode::Normal);
    }

    #[test]
    fn edit_prefills_title() {
        let mut app = loaded();
        press(&mut app, KeyCode::Char('e'));
        assert!(matches!(&app.mode, Mode::Input { buffer, .. } if buffer == "Implement auth flow"));
        type_str(&mut app, "!");
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            Some(Action::Rename {
                id: "p".into(),
                title: "Implement auth flow!".into()
            })
        );
    }

    #[test]
    fn delete_needs_confirmation() {
        let mut app = loaded();
        assert!(press(&mut app, KeyCode::Char('d')).is_none());
        assert!(press(&mut app, KeyCode::Char('n')).is_none());
        assert_eq!(app.mode, Mode::Normal);
        press(&mut app, KeyCode::Char('d'));
        assert_eq!(
            press(&mut app, KeyCode::Char('y')),
            Some(Action::Delete { id: "p".into() })
        );
    }

    #[test]
    fn quit_keys() {
        let mut app = loaded();
        assert_eq!(press(&mut app, KeyCode::Char('q')), Some(Action::Quit));
        assert_eq!(press(&mut app, KeyCode::Esc), None);
        assert_eq!(
            app.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(Action::Quit)
        );
    }

    #[test]
    fn snapshot_keeps_selection_by_id() {
        let mut app = loaded();
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('j')); // l
        let (mut t, a) = sample();
        t.retain(|x| x.id != "m"); // a row above disappears
        app.set_snapshot(t, a);
        assert_eq!(selected_id(&app), "l");
        app.set_snapshot(vec![], vec![]);
        assert!(app.selected_node().is_none());
    }

    fn select(app: &mut App, id: &str) {
        app.selected = app
            .visible()
            .iter()
            .position(|(_, n)| n.todo.id == id)
            .unwrap();
    }

    #[test]
    fn b_adds_blocker_for_selected() {
        let mut app = loaded();
        select(&mut app, "o");
        assert!(press(&mut app, KeyCode::Char('b')).is_none());
        type_str(&mut app, "Get secret");
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            Some(Action::AddBlocker {
                blocks: "o".into(),
                parent_id: Some("p".into()),
                title: "Get secret".into()
            })
        );
    }

    #[test]
    fn u_edits_url_and_empty_clears() {
        let mut app = loaded();
        select(&mut app, "d");
        press(&mut app, KeyCode::Char('u'));
        let url = "https://github.com/o/r/issues/7";
        assert_eq!(
            app.mode,
            Mode::Input {
                purpose: InputPurpose::EditUrl { id: "d".into() },
                buffer: url.into()
            }
        );
        for _ in 0..url.len() {
            press(&mut app, KeyCode::Backspace);
        }
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            Some(Action::SetUrl {
                id: "d".into(),
                url: String::new()
            })
        );
    }

    #[test]
    fn o_opens_url_or_says_none() {
        let mut app = loaded();
        select(&mut app, "d");
        assert_eq!(
            press(&mut app, KeyCode::Char('o')),
            Some(Action::OpenUrl {
                url: "https://github.com/o/r/issues/7".into()
            })
        );
        select(&mut app, "p");
        assert_eq!(press(&mut app, KeyCode::Char('o')), None);
        assert_eq!(app.message.as_deref(), Some("no url on this todo"));
    }

    #[test]
    fn shift_e_edits_description() {
        let mut app = loaded();
        assert_eq!(
            press(&mut app, KeyCode::Char('E')),
            Some(Action::EditDescription {
                id: "p".into(),
                current: String::new()
            })
        );
        select(&mut app, "d");
        assert_eq!(
            press(&mut app, KeyCode::Char('E')),
            Some(Action::EditDescription {
                id: "d".into(),
                current: "Cover the CLI.".into()
            })
        );
    }

    #[test]
    fn snapshot_builds_title_lookup() {
        let app = loaded();
        assert_eq!(
            app.titles.get("r").map(String::as_str),
            Some("Rate limiting")
        );
    }

    #[test]
    fn restart_now_when_idle() {
        let mut app = loaded();
        assert_eq!(app.restart_requested(), Some(Action::Restart));
        assert!(!app.restart_pending);
    }

    #[test]
    fn restart_deferred_while_typing() {
        let mut app = loaded();
        press(&mut app, KeyCode::Char('a'));
        type_str(&mut app, "x");
        assert_eq!(app.restart_requested(), None);
        assert!(app.restart_pending);
        assert!(!app.take_due_restart());
    }

    #[test]
    fn deferred_restart_fires_after_enter() {
        let mut app = loaded();
        press(&mut app, KeyCode::Char('a'));
        type_str(&mut app, "x");
        assert_eq!(app.restart_requested(), None);
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            Some(Action::Add {
                parent_id: None,
                title: "x".into()
            })
        );
        assert!(app.take_due_restart());
        assert!(!app.take_due_restart());
        assert!(!app.restart_pending);
    }

    #[test]
    fn empty_prompt_does_not_defer() {
        let mut app = loaded();
        press(&mut app, KeyCode::Char('a'));
        assert_eq!(app.restart_requested(), Some(Action::Restart));
    }

    #[test]
    fn select_on_load_selects_after_snapshot() {
        let mut app = App::new(&key());
        app.select_on_load("d".into());
        let (t, a) = sample();
        app.set_snapshot(t, a);
        assert_eq!(app.selected_node().unwrap().todo.id, "d");
    }

    #[test]
    fn held_restart_waits_for_next_key() {
        let mut app = loaded();
        app.hold_restart();
        assert_eq!(app.restart_requested(), None);
        assert!(app.restart_pending);
        assert!(!app.take_due_restart(), "not before the user has seen it");
        assert!(press(&mut app, KeyCode::Char('j')).is_none());
        assert!(app.take_due_restart());
        assert!(!app.take_due_restart());
    }

    #[test]
    fn hold_without_a_restart_expires_on_next_key() {
        let mut app = loaded();
        app.hold_restart();
        press(&mut app, KeyCode::Char('j'));
        assert!(!app.take_due_restart());
        assert_eq!(app.restart_requested(), Some(Action::Restart));
    }

    #[test]
    fn no_second_restart_while_one_is_pending() {
        let mut app = loaded();
        press(&mut app, KeyCode::Char('a'));
        type_str(&mut app, "x");
        assert_eq!(app.restart_requested(), None);
        press(&mut app, KeyCode::Backspace); // buffer empty, still pending
        assert_eq!(app.restart_requested(), None);
    }

    fn in_detail(id: &str) -> App {
        let mut app = loaded();
        app.open_detail(id.into());
        app
    }

    fn shown_id(app: &App) -> String {
        app.shown_todo().unwrap().id.clone()
    }

    #[test]
    fn v_opens_detail_and_esc_returns() {
        let mut app = loaded();
        assert!(press(&mut app, KeyCode::Char('v')).is_none());
        assert_eq!(app.stack.len(), 1);
        assert_eq!(shown_id(&app), "p");
        assert!(press(&mut app, KeyCode::Esc).is_none());
        assert!(app.stack.is_empty());
    }

    #[test]
    fn esc_does_not_quit_main_view() {
        let mut app = loaded();
        assert_eq!(press(&mut app, KeyCode::Esc), None);
        assert_eq!(press(&mut app, KeyCode::Char('q')), Some(Action::Quit));
    }

    #[test]
    fn q_does_not_quit_from_detail() {
        let mut app = in_detail("p");
        assert_eq!(press(&mut app, KeyCode::Char('q')), None);
        assert_eq!(app.stack.len(), 1);
    }

    #[test]
    fn detail_links_waits_on_then_blocks() {
        let app = in_detail("o");
        let links = app.detail_links();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].id, "r");
        assert_eq!(links[0].kind, LinkKind::WaitsOn);
        assert_eq!(links[0].title, "Rate limiting");
        let app = in_detail("r");
        let links = app.detail_links();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].id, "o");
        assert_eq!(links[0].kind, LinkKind::Blocks);
    }

    #[test]
    fn enter_on_link_pushes_and_esc_pops_one() {
        let mut app = in_detail("o");
        press(&mut app, KeyCode::Enter);
        assert_eq!(shown_id(&app), "r");
        assert_eq!(app.stack.len(), 2);
        press(&mut app, KeyCode::Esc);
        assert_eq!(shown_id(&app), "o");
    }

    #[test]
    fn detail_keys_act_on_shown_todo() {
        let mut app = in_detail("d");
        assert_eq!(
            press(&mut app, KeyCode::Char(' ')),
            Some(Action::SetStatus {
                id: "d".into(),
                status: Status::InProgress
            })
        );
        assert_eq!(
            press(&mut app, KeyCode::Char('o')),
            Some(Action::OpenUrl {
                url: "https://github.com/o/r/issues/7".into()
            })
        );
        assert_eq!(
            press(&mut app, KeyCode::Char('E')),
            Some(Action::EditDescription {
                id: "d".into(),
                current: "Cover the CLI.".into()
            })
        );
        // a prompt opened here leaves the detail on top afterwards
        press(&mut app, KeyCode::Char('e'));
        assert!(matches!(&app.mode, Mode::Input { buffer, .. } if buffer == "Write docs"));
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.stack.len(), 1);
    }

    #[test]
    fn read_only_detail_refuses_edits() {
        let mut app = loaded();
        let (t, _) = sample();
        app.stack.push(View::Detail(Detail {
            key: key(),
            id: "d".into(),
            other: Some(t),
            scroll: 0,
            link: 0,
        }));
        for c in [' ', 'e', 'u', 'E', 'o'] {
            app.message = None;
            assert_eq!(press(&mut app, KeyCode::Char(c)), None);
            assert_eq!(app.mode, Mode::Normal);
            assert_eq!(
                app.message.as_deref(),
                Some("read-only: open that branch with tuido -b <branch>")
            );
        }
    }

    #[test]
    fn detail_marks_deleted_todo() {
        let mut app = in_detail("d");
        let (mut t, a) = sample();
        t.retain(|x| x.id != "d");
        app.set_snapshot(t, a);
        assert!(app.shown_todo().is_none());
        assert_eq!(press(&mut app, KeyCode::Char(' ')), None);
        press(&mut app, KeyCode::Esc);
        assert!(app.stack.is_empty());
    }

    #[test]
    fn pgdn_scrolls_and_pgup_saturates() {
        let mut app = in_detail("d");
        press(&mut app, KeyCode::PageDown);
        assert!(matches!(&app.stack[0], View::Detail(d) if d.scroll == PAGE));
        press(&mut app, KeyCode::PageUp);
        press(&mut app, KeyCode::PageUp);
        assert!(matches!(&app.stack[0], View::Detail(d) if d.scroll == 0));
    }

    #[test]
    fn jk_move_link_clamped() {
        let mut app = in_detail("p"); // blocks nothing, waits on nothing
        press(&mut app, KeyCode::Char('j'));
        assert!(matches!(&app.stack[0], View::Detail(d) if d.link == 0));
        // "r" waits on nothing and blocks "o"; add a second dependent
        let (mut todos, a) = sample();
        let mut x = todo("x", None, 9, Status::Pending, "Extra");
        x.blocked_by = vec!["r".into()];
        todos.push(x);
        app.set_snapshot(todos, a);
        app.stack.clear();
        app.open_detail("r".into());
        assert_eq!(app.detail_links().len(), 2);
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Down);
        assert!(matches!(&app.stack[0], View::Detail(d) if d.link == 1));
        press(&mut app, KeyCode::Char('k'));
        press(&mut app, KeyCode::Up);
        assert!(matches!(&app.stack[0], View::Detail(d) if d.link == 0));
    }

    #[test]
    fn shrinking_links_clamps_selection() {
        let mut app = in_detail("r");
        let (mut todos, a) = sample();
        let mut x = todo("x", None, 9, Status::Pending, "Extra");
        x.blocked_by = vec!["r".into()];
        todos.push(x);
        app.set_snapshot(todos, a.clone());
        press(&mut app, KeyCode::Char('j'));
        assert!(matches!(&app.stack[0], View::Detail(d) if d.link == 1));
        let (t, _) = sample();
        app.set_snapshot(t, a);
        assert!(matches!(&app.stack[0], View::Detail(d) if d.link == 0));
        assert!(press(&mut app, KeyCode::Enter).is_none());
        assert_eq!(shown_id(&app), "o");
    }
}
