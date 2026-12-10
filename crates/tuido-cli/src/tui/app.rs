//! TUI state and key handling. Pure: no I/O, so it is unit-tested directly.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use tuido_core::model::{
    Activity, Agent, BatchStatus, IdeaBatch, ListKey, Resource, ResourceHolder, Status, Todo,
    dependents,
};
use tuido_core::protocol::SearchHit;
use tuido_core::tree::{TodoNode, build_tree, flatten};

use super::notes::{AUTOSAVE, Notes};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Connection {
    Live,
    Offline,
}

/// The main view's tabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Todos,
    Ideas,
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
    /// `Unclaim from <label>? y/n`
    ConfirmUnclaim {
        id: String,
        label: String,
    },
    /// `Send to a new brainstorming agent? y/n`
    ConfirmSend,
    /// `Cancel the brainstorm? y/n`
    ConfirmCancelIdeas,
    /// The `R` picker: one row per holder, plus one per resource with a
    /// free slot (see `App::resource_rows`).
    PickResource {
        selected: usize,
    },
    /// `Force-release <name> from <label>? y/n`
    ConfirmForceRelease {
        name: String,
        holder: String,
        label: String,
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
    /// Run a search; `seq` tells the answer from a stale one.
    Search {
        seq: u64,
        query: String,
        all_lists: bool,
        include_done: bool,
    },
    /// Fetch another list to show one of its todos read-only.
    OpenOther {
        key: ListKey,
        id: String,
    },
    /// Write this list's notes.
    SaveNotes {
        body: String,
    },
    /// Send the (saved) draft to a new brainstorming agent.
    SendIdeas,
    /// Abandon the active brainstorm.
    CancelIdeas,
    /// Release the claim on this todo.
    Unclaim(String),
    /// Release `holder`'s hold on resource `name` (the user override).
    ForceRelease {
        name: String,
        holder: String,
    },
}

impl Action {
    /// A short stable name, for the `tui_action` span.
    pub fn name(&self) -> &'static str {
        match self {
            Action::Quit => "quit",
            Action::Add { .. } => "add",
            Action::SetStatus { .. } => "status",
            Action::Rename { .. } => "rename",
            Action::Delete { .. } => "delete",
            Action::AddBlocker { .. } => "add_blocker",
            Action::SetUrl { .. } => "set_url",
            Action::OpenUrl { .. } => "open_url",
            Action::EditDescription { .. } => "edit_description",
            Action::Restart => "restart",
            Action::Search { .. } => "search",
            Action::OpenOther { .. } => "open_other",
            Action::SaveNotes { .. } => "save_notes",
            Action::SendIdeas => "send_ideas",
            Action::CancelIdeas => "cancel_ideas",
            Action::Unclaim(_) => "unclaim",
            Action::ForceRelease { .. } => "force_release",
        }
    }
}

/// What a mouse click can land on; `ui::render` records one per clickable area.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Tab(Tab),
    SearchButton,
    Back,
    /// Visible row index in the todo tree.
    Row(usize),
    /// The fold arrow of that visible row.
    Fold(usize),
    DetailUrl,
    /// Index into `detail_links()`.
    Link(usize),
    /// Index into the search hits.
    Hit(usize),
    ScopeToggle,
    DoneToggle,
    Query,
    Editor,
    /// The `[ Send ▸ ]` button.
    IdeasSend,
    /// The banner's `[open]`.
    IdeasOpen,
    /// The banner's `[cancel]`.
    IdeasCancel,
    /// The `past (N)` toggle.
    PastToggle,
    /// Index into the history.
    PastRow(usize),
}

/// The clickable areas of the last frame.
#[derive(Debug, Default)]
pub struct HitMap {
    areas: Vec<(Rect, Target)>,
}

impl HitMap {
    pub fn clear(&mut self) {
        self.areas.clear();
    }

    pub fn push(&mut self, area: Rect, t: Target) {
        self.areas.push((area, t));
    }

    /// The last pushed area containing the point.
    pub fn at(&self, col: u16, row: u16) -> Option<&Target> {
        self.areas
            .iter()
            .rev()
            .find(|(r, _)| r.contains((col, row).into()))
            .map(|(_, t)| t)
    }
}

/// Two left clicks on the same target within this are a double-click.
pub const DOUBLE_CLICK: Duration = Duration::from_millis(400);

/// PgUp/PgDn step in the detail view.
pub const PAGE: u16 = 10;

/// The Ideas tab's `past (N)` view.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Past {
    pub selected: usize,
    /// The selected batch is open (read-only, with its tasks).
    pub open: bool,
}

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

/// The search view.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SearchView {
    pub query: String,
    /// The query line has focus (true on open).
    pub editing: bool,
    /// false: this list.
    pub all_lists: bool,
    /// false: open todos only.
    pub include_done: bool,
    pub hits: Vec<SearchHit>,
    pub selected: usize,
    /// Seq of the newest search sent; older results are dropped.
    pub seq: u64,
    /// The query the shown hits answer; None before the first run.
    pub ran: Option<String>,
}

/// A view pushed over the main list.
#[derive(Debug, Clone, PartialEq)]
pub enum View {
    Detail(Detail),
    Search(SearchView),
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
    /// Last `Action::Search::seq` handed out.
    search_seq: u64,
    /// The main view's tab.
    pub tab: Tab,
    pub notes: Notes,
    /// The batch being brainstormed: while Some, the draft is locked.
    pub ideas: Option<IdeaBatch>,
    /// Archived and abandoned batches, newest first.
    pub history: Vec<IdeaBatch>,
    /// The service has hc, so Send can work.
    pub hc_available: bool,
    /// The `past (N)` view, when open.
    pub past: Option<Past>,
    /// Send was confirmed; it goes out when the pending notes save lands.
    send_wait: bool,
    /// `SendIdeas` went out and its reply hasn't arrived: the draft stays
    /// read-only meanwhile.
    send_inflight: bool,
    /// A status line that is not an error (hints, unlock news); cleared by
    /// the next key like `message`.
    pub notice: Option<String>,
    /// Live agents of this list, for the header strip.
    pub agents: Vec<Agent>,
    /// Every shared resource, for the resources strip and the `R` picker.
    pub resources: Vec<Resource>,
    /// Set after a failed save on quit: the next quit skips the save.
    pub quit_anyway: bool,
    /// Clickable areas, refilled by `ui::render` every frame.
    pub hits: HitMap,
    last_click: Option<(Target, Instant)>,
}

/// The name `hc run` gave the helper: `tuido-ideas-<last 6 of the batch id>`.
pub fn helper_name(batch_id: &str) -> String {
    let n = batch_id.chars().count();
    let tail: String = batch_id.chars().skip(n.saturating_sub(6)).collect();
    format!("tuido-ideas-{}", tail.to_lowercase())
}

/// Where a batch's helper runs: its herdr place, else its terminal's name.
pub fn batch_where(b: &IdeaBatch) -> String {
    match b.helper_where.as_deref() {
        Some(w) if !w.is_empty() => w.to_string(),
        _ => helper_name(&b.id),
    }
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
            search_seq: 0,
            tab: Tab::Todos,
            notes: Notes::new(),
            ideas: None,
            history: Vec::new(),
            hc_available: false,
            past: None,
            send_wait: false,
            send_inflight: false,
            notice: None,
            agents: Vec::new(),
            resources: Vec::new(),
            quit_anyway: false,
            hits: HitMap::default(),
            last_click: None,
        }
    }

    /// A prompt or picker that takes keys is open (a restart waits for it).
    fn prompting(&self) -> bool {
        matches!(
            self.mode,
            Mode::ConfirmUnclaim { .. }
                | Mode::ConfirmSend
                | Mode::ConfirmCancelIdeas
                | Mode::PickResource { .. }
                | Mode::ConfirmForceRelease { .. }
        )
    }

    /// The user is mid-edit somewhere a restart would interrupt: a prompt
    /// with text, a confirmation or picker, the Notes editor out of normal
    /// mode, or a typed search query.
    fn typing(&self) -> bool {
        matches!(&self.mode, Mode::Input { buffer, .. } if !buffer.is_empty())
            || self.prompting()
            || self.notes.editing()
            || self.search_query_typed()
            || self.held_notes()
    }

    /// Text typed before a brainstorm locked the draft, which can't be saved
    /// until it unlocks.
    pub fn held_notes(&self) -> bool {
        self.ideas.is_some() && self.notes.dirty()
    }

    /// The draft can't be edited: a batch holds it, or a Send is under way
    /// (confirmed, saving first, or waiting for the service's reply).
    fn draft_locked(&self) -> bool {
        self.ideas.is_some() || self.send_wait || self.send_inflight
    }

    fn search_query_typed(&self) -> bool {
        matches!(self.stack.last(), Some(View::Search(s)) if s.editing && !s.query.is_empty())
    }

    /// Hold any restart requested before the user's next key, so the footer
    /// message (a failed save) is seen and the edit isn't silently lost. A
    /// held restart becomes pending and runs after that key.
    pub fn hold_restart(&mut self) {
        self.restart_held = true;
    }

    /// The service is restarting. Some(Action::Restart) now, unless the user is
    /// typing (Mode::Input with a non-empty buffer, the Notes editor out of
    /// normal mode, or a search query being typed): then remember it and
    /// return None. Also None while one is already pending or held.
    pub fn restart_requested(&mut self) -> Option<Action> {
        if self.restart_pending || self.restart_held || self.typing() {
            self.restart_pending = true;
            None
        } else {
            Some(Action::Restart)
        }
    }

    /// True once a deferred restart may run (the prompt closed); clears it.
    pub fn take_due_restart(&mut self) -> bool {
        if self.restart_pending
            && !self.restart_held
            && !matches!(self.mode, Mode::Input { .. })
            && !self.prompting()
            && !self.notes.editing()
            && !self.search_query_typed()
            && !self.held_notes()
        {
            self.restart_pending = false;
            true
        } else {
            false
        }
    }

    pub fn set_agents(&mut self, agents: Vec<Agent>) {
        self.agents = agents;
    }

    /// Replace the resources; an open picker keeps a valid row.
    pub fn set_resources(&mut self, resources: Vec<Resource>) {
        self.resources = resources;
        let rows = self.resource_rows().len();
        if let Mode::PickResource { selected } = &mut self.mode {
            if rows == 0 {
                self.mode = Mode::Normal;
            } else {
                *selected = (*selected).min(rows - 1);
            }
        }
    }

    /// The resources strip: `pi ■ tuido / 3 (+2) · phones □□` (■ a holder,
    /// □ a free slot, `(+N)` waiting). `None` when there are no resources.
    pub fn resources_line(&self) -> Option<String> {
        if self.resources.is_empty() {
            return None;
        }
        let parts: Vec<String> = self
            .resources
            .iter()
            .map(|r| {
                let mut s = r.name.clone();
                for h in &r.holders {
                    s.push_str(&format!(" ■ {}", h.label));
                }
                let free = (r.slots as usize).saturating_sub(r.holders.len());
                if free > 0 {
                    s.push(' ');
                    s.push_str(&"□".repeat(free));
                }
                if !r.queue.is_empty() {
                    s.push_str(&format!(" (+{})", r.queue.len()));
                }
                s
            })
            .collect();
        Some(parts.join(" · "))
    }

    /// The `R` picker's rows: (resource, a holder), one per holder; a
    /// resource with a free slot also gets one (resource, None).
    pub fn resource_rows(&self) -> Vec<(&Resource, Option<&ResourceHolder>)> {
        let mut rows = Vec::new();
        for r in &self.resources {
            rows.extend(r.holders.iter().map(|h| (r, Some(h))));
            if (r.slots as usize) > r.holders.len() {
                rows.push((r, None));
            }
        }
        rows
    }

    fn pick_resource_key(&mut self, selected: usize, code: KeyCode) -> Option<Action> {
        let rows = self.resource_rows().len();
        match code {
            KeyCode::Char('j') | KeyCode::Down => {
                self.mode = Mode::PickResource {
                    selected: (selected + 1).min(rows.saturating_sub(1)),
                };
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.mode = Mode::PickResource {
                    selected: selected.saturating_sub(1),
                };
            }
            KeyCode::Enter => {
                let rows = self.resource_rows();
                match rows.get(selected) {
                    Some((r, Some(h))) => {
                        self.mode = Mode::ConfirmForceRelease {
                            name: r.name.clone(),
                            holder: h.holder.clone(),
                            label: h.label.clone(),
                        };
                    }
                    Some((r, None)) => {
                        self.message = Some(format!("{} has a free slot", r.name));
                    }
                    None => {}
                }
            }
            // Esc, q and anything else close the picker.
            _ => {}
        }
        None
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
        self.on_key_at(key, Instant::now())
    }

    /// `on_key`, with the time a text change in the Notes editor is stamped with.
    /// Any key but a quit clears `quit_anyway`: the next quit tries the save again.
    pub fn on_key_at(&mut self, key: KeyEvent, now: Instant) -> Option<Action> {
        let action = self.dispatch_key(key, now);
        if action != Some(Action::Quit) {
            self.quit_anyway = false;
        }
        action
    }

    fn dispatch_key(&mut self, key: KeyEvent, now: Instant) -> Option<Action> {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Some(Action::Quit);
        }
        self.message = None;
        self.notice = None;
        self.restart_held = false;
        if self.stack.is_empty() && self.tab == Tab::Ideas && self.mode == Mode::Normal {
            return self.notes_key(key, now);
        }
        if matches!(self.stack.last(), Some(View::Search(_))) && self.mode == Mode::Normal {
            return self.search_key(key);
        }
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
            Mode::ConfirmUnclaim { id, .. } => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => Some(Action::Unclaim(id)),
                _ => None,
            },
            Mode::ConfirmSend => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => self.begin_send(),
                _ => None,
            },
            Mode::ConfirmCancelIdeas => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => Some(Action::CancelIdeas),
                _ => None,
            },
            Mode::PickResource { selected } => self.pick_resource_key(selected, key.code),
            Mode::ConfirmForceRelease { name, holder, .. } => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    Some(Action::ForceRelease { name, holder })
                }
                _ => None,
            },
        }
    }

    /// The main view's Ideas tab. Until loaded only `q`, `1` and `/` work;
    /// while editing, every key goes to the editor; while a batch is being
    /// brainstormed the draft is read-only.
    fn notes_key(&mut self, key: KeyEvent, now: Instant) -> Option<Action> {
        if self.notes.loaded && self.notes.editing() && !self.draft_locked() {
            self.notes.key(key, now);
            return None;
        }
        match key.code {
            KeyCode::Char('q') => return Some(Action::Quit),
            KeyCode::Char('1') => {
                self.tab = Tab::Todos;
                return self.take_save();
            }
            KeyCode::Char('/') => self.open_search(),
            KeyCode::Char('2') => {}
            _ if self.past.is_some() => self.past_key(key.code),
            KeyCode::Char('p') => self.toggle_past(),
            KeyCode::Char('o') if self.ideas.is_some() => self.show_attach(),
            KeyCode::Char('c') if self.ideas.is_some() => self.mode = Mode::ConfirmCancelIdeas,
            KeyCode::Esc if !self.draft_locked() && self.notes.loaded => self.ask_send(),
            _ if self.notes.loaded && !self.draft_locked() => self.notes.key(key, now),
            _ => {}
        }
        None
    }

    fn toggle_past(&mut self) {
        self.past = match self.past {
            Some(_) => None,
            None => Some(Past::default()),
        };
    }

    fn past_key(&mut self, code: KeyCode) {
        let last = self.history.len().saturating_sub(1);
        let Some(p) = self.past.as_mut() else {
            return;
        };
        match code {
            KeyCode::Char('p') => self.past = None,
            KeyCode::Esc if p.open => p.open = false,
            KeyCode::Esc => self.past = None,
            KeyCode::Char('j') | KeyCode::Down if !p.open => {
                p.selected = (p.selected + 1).min(last)
            }
            KeyCode::Char('k') | KeyCode::Up if !p.open => {
                p.selected = p.selected.saturating_sub(1)
            }
            KeyCode::Enter if !self.history.is_empty() => p.open = true,
            _ => {}
        }
    }

    /// Esc in normal mode: confirm sending the draft.
    fn ask_send(&mut self) {
        if self.notes.text().trim().is_empty() {
            return;
        }
        if !self.hc_available {
            self.message = Some("sending ideas needs hc".into());
            return;
        }
        self.mode = Mode::ConfirmSend;
    }

    /// Send the draft: after the notes save in flight (or needed) lands, so
    /// the batch snapshots what was typed.
    fn begin_send(&mut self) -> Option<Action> {
        // A batch started meanwhile (the prompt is stale): nothing to send.
        if self.ideas.is_some() {
            return None;
        }
        if self.notes.dirty() || self.notes.saving.is_some() {
            self.send_wait = true;
            return self.take_save();
        }
        self.send_inflight = true;
        Some(Action::SendIdeas)
    }

    /// A Send failed before any reply: the draft is editable again.
    pub fn send_failed(&mut self) {
        self.send_inflight = false;
    }

    /// `[open]`: tuido doesn't focus herdr panes; say how.
    fn show_attach(&mut self) {
        if let Some(b) = &self.ideas {
            self.notice = Some(format!("hc attach {}", helper_name(&b.id)));
        }
    }

    /// Batches from the service. Locking drops any editor mode left over;
    /// unlocking saves the edits held back while locked, once, and says so
    /// if the helper went away without finishing.
    pub fn set_ideas(
        &mut self,
        active: Option<IdeaBatch>,
        history: Vec<IdeaBatch>,
        hc: bool,
    ) -> Option<Action> {
        let was = self.ideas.take();
        let was_locked = was.is_some();
        let changed = was.as_ref().map(|b| &b.id) != active.as_ref().map(|b| &b.id);
        self.ideas = active;
        self.hc_available = hc;
        // Whatever was waiting on the old state is stale: a confirmation
        // asked about another batch (or none), and a Send has its answer.
        self.send_inflight = false;
        if changed {
            self.send_wait = false;
            if matches!(self.mode, Mode::ConfirmSend | Mode::ConfirmCancelIdeas) {
                self.mode = Mode::Normal;
            }
        }
        self.history = history;
        if let Some(p) = self.past.as_mut() {
            p.selected = p.selected.min(self.history.len().saturating_sub(1));
            p.open &= !self.history.is_empty();
        }
        if self.ideas.is_some() {
            self.notes.leave_modes();
            return None;
        }
        if let Some(was) = was
            && let Some(b) = self.history.iter().find(|b| b.id == was.id)
            && b.status == BatchStatus::Abandoned
        {
            self.notice = Some(if b.summary.as_deref() == Some("cancelled") {
                "brainstorm cancelled — draft unlocked".into()
            } else {
                "brainstorm ended without finishing — draft unlocked".into()
            });
        }
        // Edits held back by the lock (their timer was dropped): save once.
        if was_locked || self.notes.last_edit.is_none() {
            return self.take_save();
        }
        None
    }

    /// The `[ Send ▸ ]` button: no confirm.
    fn click_send(&mut self) -> Option<Action> {
        if self.draft_locked() || self.notes.text().trim().is_empty() {
            return None;
        }
        if !self.hc_available {
            self.message = Some("sending ideas needs hc".into());
            return None;
        }
        self.begin_send()
    }

    /// A save of the unsaved notes, if any; it consumes the autosave timer.
    /// Single-flight: while a save runs this only marks `resave`.
    fn take_save(&mut self) -> Option<Action> {
        // Suspended while the batch locks the draft: the service would refuse.
        if self.ideas.is_some() {
            return None;
        }
        let body = self.unsaved_notes()?;
        self.notes.last_edit = None;
        if self.notes.saving.is_some() {
            self.notes.resave = true;
            return None;
        }
        self.notes.saving = Some(body.clone());
        Some(Action::SaveNotes { body })
    }

    /// Notes from the service, as of `updated_at`. Ignored while a save is in
    /// flight or when older than the text last confirmed (a stale read); an
    /// answer with no `updated_at` (no notes on the service) is never stale.
    /// Clean (or first load): show them. Dirty: keep the local text and save
    /// it — local edits win.
    pub fn set_notes(&mut self, body: String, updated_at: Option<DateTime<Utc>>) -> Option<Action> {
        // `None` is not stale: the service has no notes now (the list moved away).
        let stale = self.notes.loaded && updated_at.is_some() && updated_at < self.notes.version;
        if self.notes.saving.is_some() || stale {
            return None;
        }
        if updated_at.is_some() {
            self.notes.ignore_empty_once = false;
        } else if std::mem::take(&mut self.notes.ignore_empty_once) {
            return None;
        }
        if self.notes.dirty() {
            return self.take_save();
        }
        self.notes.replace(&body);
        self.notes.version = updated_at;
        None
    }

    /// The save of `body` succeeded at `at`; returns the coalesced next save, if any.
    pub fn notes_saved(&mut self, body: String, at: Option<DateTime<Utc>>) -> Option<Action> {
        self.notes.saving = None;
        self.notes.ignore_empty_once = true;
        self.notes.saved = body;
        self.notes.saved_at = at;
        self.notes.version = self.notes.version.max(at);
        if std::mem::take(&mut self.notes.resave)
            && let Some(save) = self.take_save()
        {
            return Some(save);
        }
        if self.send_wait && !self.notes.dirty() {
            self.send_wait = false;
            self.send_inflight = true;
            return Some(Action::SendIdeas);
        }
        None
    }

    /// A save failed: say so and retry after another `AUTOSAVE`.
    pub fn notes_save_failed(&mut self, err: String, now: Instant) {
        self.notes.saving = None;
        self.notes.resave = false;
        self.send_wait = false;
        // A locked draft is saved once it unlocks, not retried on a timer.
        self.notes.last_edit = if err.contains("being brainstormed") {
            None
        } else {
            Some(now)
        };
        self.message = Some(format!("notes not saved: {err}"));
    }

    /// When the pending autosave is due, if the notes are dirty.
    pub fn save_deadline(&self) -> Option<Instant> {
        if !self.notes.dirty() || self.ideas.is_some() {
            return None;
        }
        self.notes.last_edit.map(|t| t + AUTOSAVE)
    }

    /// At or after the deadline, the autosave to run.
    pub fn autosave_due(&mut self, now: Instant) -> Option<Action> {
        if self.save_deadline().is_some_and(|d| now >= d) {
            self.take_save()
        } else {
            None
        }
    }

    /// The editor's text when it differs from what the service has.
    pub fn unsaved_notes(&self) -> Option<String> {
        // Held back while locked: the service refuses it.
        (self.ideas.is_none() && self.notes.dirty()).then(|| self.notes.text())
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

    /// Push a fresh search view with the query focused.
    pub fn open_search(&mut self) {
        self.stack.push(View::Search(SearchView {
            editing: true,
            ..SearchView::default()
        }));
    }

    /// Show search results, unless they answer an older search or the view is gone.
    pub fn set_hits(&mut self, seq: u64, hits: Vec<SearchHit>) {
        if let Some(View::Search(s)) = self.stack.last_mut()
            && s.seq == seq
        {
            s.hits = hits;
            s.selected = 0;
        }
    }

    /// Push the read-only detail of a todo from another list's snapshot.
    /// Dropped if the search view is no longer on top (left before the answer came).
    pub fn show_other(&mut self, key: ListKey, id: String, todos: Vec<Todo>) {
        if !matches!(self.stack.last(), Some(View::Search(_))) {
            return;
        }
        self.stack.push(View::Detail(Detail {
            key,
            id,
            other: Some(todos),
            scroll: 0,
            link: 0,
        }));
    }

    fn search_key(&mut self, key: KeyEvent) -> Option<Action> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let code = key.code;
        if code == KeyCode::Esc {
            self.back();
            return None;
        }
        let Some(View::Search(s)) = self.stack.last_mut() else {
            return None;
        };
        // Tab / Ctrl-D toggle a filter and rerun the last search, if any.
        let toggled = match code {
            KeyCode::Tab => {
                s.all_lists = !s.all_lists;
                true
            }
            KeyCode::Char('d') if ctrl => {
                s.include_done = !s.include_done;
                true
            }
            _ => false,
        };
        if toggled {
            let query = s.ran.clone()?;
            return self.next_search(query);
        }
        match code {
            KeyCode::Enter if s.editing => {
                let query = s.query.trim().to_string();
                if query.is_empty() {
                    return None;
                }
                s.editing = false;
                return self.next_search(query);
            }
            KeyCode::Enter => return self.open_selected_hit(),
            KeyCode::Down if s.editing => s.editing = false,
            KeyCode::Down => s.selected = (s.selected + 1).min(s.hits.len().saturating_sub(1)),
            KeyCode::Up if !s.editing => s.selected = s.selected.saturating_sub(1),
            KeyCode::Backspace => {
                s.editing = true;
                s.query.pop();
            }
            KeyCode::Char(c) if !ctrl => {
                s.editing = true;
                s.query.push(c);
            }
            _ => {}
        }
        None
    }

    /// Open the selected hit: this list's in a detail view, another's via a fetch.
    fn open_selected_hit(&mut self) -> Option<Action> {
        let Some(View::Search(s)) = self.stack.last() else {
            return None;
        };
        let hit = s.hits.get(s.selected).cloned()?;
        if hit.key == self.key {
            self.open_detail(hit.id);
            None
        } else {
            Some(Action::OpenOther {
                key: hit.key,
                id: hit.id,
            })
        }
    }

    /// Stamp the top search view with a new seq and the query it runs.
    fn next_search(&mut self, query: String) -> Option<Action> {
        let Some(View::Search(s)) = self.stack.last_mut() else {
            return None;
        };
        self.search_seq += 1;
        s.seq = self.search_seq;
        s.ran = Some(query.clone());
        Some(Action::Search {
            seq: s.seq,
            query,
            all_lists: s.all_lists,
            include_done: s.include_done,
        })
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
            _ => None,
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
            KeyCode::Char('/') => self.open_search(),
            KeyCode::Char('2') => self.tab = Tab::Ideas,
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
            KeyCode::Char('C') => {
                if let Some(t) = sel
                    && let Some(label) = t.claimed_by
                {
                    self.mode = Mode::ConfirmUnclaim { id: t.id, label };
                }
            }
            KeyCode::Char('R') => {
                if self.resource_rows().is_empty() {
                    self.message = Some("no shared resources".into());
                } else {
                    self.mode = Mode::PickResource { selected: 0 };
                }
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

    /// Push the detail of link `i` of the top detail view.
    fn push_link(&mut self, i: usize) {
        let links = self.detail_links();
        let Some(View::Detail(d)) = self.stack.last() else {
            return;
        };
        if let Some(l) = links.get(i) {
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

    /// A mouse event over the last frame's `hits`. Ignored while a prompt is open.
    /// Unlike keys, mouse input deliberately does not clear `message` or
    /// `restart_held`: only a key releases a held restart.
    pub fn on_mouse(&mut self, ev: MouseEvent, now: Instant) -> Option<Action> {
        if self.mode != Mode::Normal {
            return None;
        }
        let target = self.hits.at(ev.column, ev.row).cloned();
        match ev.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let target = target?;
                let double = matches!(&self.last_click, Some((t, at))
                    if *t == target && now.saturating_duration_since(*at) <= DOUBLE_CLICK);
                self.last_click = match target {
                    Target::Row(_) | Target::Hit(_) | Target::PastRow(_) if !double => {
                        Some((target.clone(), now))
                    }
                    _ => None,
                };
                self.click(target, double, ev)
            }
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                let down = ev.kind == MouseEventKind::ScrollDown;
                if target == Some(Target::Editor) {
                    if self.notes.loaded && !self.draft_locked() {
                        self.notes.mouse(ev);
                    }
                    return None;
                }
                self.wheel(down);
                None
            }
            _ => {
                if target == Some(Target::Editor) && self.notes.loaded && !self.draft_locked() {
                    self.notes.mouse(ev);
                }
                None
            }
        }
    }

    fn wheel(&mut self, down: bool) {
        let len = self.visible().len();
        match self.stack.last_mut() {
            Some(View::Detail(d)) => {
                d.scroll = if down {
                    d.scroll.saturating_add(1)
                } else {
                    d.scroll.saturating_sub(1)
                };
            }
            Some(View::Search(s)) => {
                s.selected = if down {
                    (s.selected + 1).min(s.hits.len().saturating_sub(1))
                } else {
                    s.selected.saturating_sub(1)
                };
            }
            None if self.tab == Tab::Todos => {
                self.selected = if down {
                    (self.selected + 1).min(len.saturating_sub(1))
                } else {
                    self.selected.saturating_sub(1)
                };
            }
            None => {}
        }
    }

    fn click(&mut self, target: Target, double: bool, ev: MouseEvent) -> Option<Action> {
        match target {
            // While the editor is in insert, visual or search mode, `1` and `/`
            // are text, so these clicks are ignored too.
            Target::Tab(Tab::Todos) | Target::SearchButton if self.notes.editing() => {}
            Target::Tab(Tab::Todos) => {
                self.tab = Tab::Todos;
                return self.take_save();
            }
            Target::Tab(Tab::Ideas) => self.tab = Tab::Ideas,
            Target::IdeasSend => return self.click_send(),
            Target::IdeasOpen => self.show_attach(),
            Target::IdeasCancel => {
                if self.ideas.is_some() {
                    self.mode = Mode::ConfirmCancelIdeas;
                }
            }
            Target::PastToggle => self.toggle_past(),
            Target::PastRow(i) => {
                if let Some(p) = self.past.as_mut() {
                    p.selected = i;
                    if double {
                        p.open = true;
                    }
                }
            }
            Target::SearchButton => self.open_search(),
            Target::Back => self.back(),
            Target::Row(i) => {
                self.selected = i;
                if double && let Some(n) = self.selected_node() {
                    let id = n.todo.id.clone();
                    self.open_detail(id);
                }
            }
            Target::Fold(i) => {
                self.selected = i;
                if let Some(id) = self.selected_node().map(|n| n.todo.id.clone())
                    && !self.folded.remove(&id)
                {
                    self.folded.insert(id);
                }
            }
            Target::DetailUrl => {
                let url = self.shown_todo()?.url.clone()?;
                return Some(Action::OpenUrl { url });
            }
            Target::Link(i) => self.push_link(i),
            Target::Hit(i) => {
                if let Some(View::Search(s)) = self.stack.last_mut() {
                    s.selected = i;
                    s.editing = false;
                }
                if double {
                    return self.open_selected_hit();
                }
            }
            Target::ScopeToggle => {
                return self.search_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
            }
            Target::DoneToggle => {
                return self.search_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
            }
            Target::Query => {
                if let Some(View::Search(s)) = self.stack.last_mut() {
                    s.editing = true;
                }
            }
            Target::Editor => {
                if self.notes.loaded && !self.draft_locked() {
                    self.notes.mouse(ev);
                }
            }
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
                let i = d.link;
                self.push_link(i);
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
            claimed_by: None,
        }
    }

    pub fn agent(
        actor: &str,
        hc_where: Option<&str>,
        state: Option<&str>,
    ) -> tuido_core::model::Agent {
        tuido_core::model::Agent {
            id: format!("id-{actor}"),
            actor: actor.into(),
            key: key(),
            pid: 1,
            host_pid: 2,
            hc_terminal: None,
            hc_space: None,
            hc_tab: None,
            hc_where: hc_where.map(Into::into),
            hc_state: state.map(Into::into),
            registered_at: Utc::now(),
            last_seen: Utc::now(),
            gone_at: None,
            idea_batch: None,
        }
    }

    pub fn key() -> ListKey {
        ListKey {
            project: "/home/u/projects/hatos/tuido/.git".into(),
            branch: Some("feat/auth".into()),
        }
    }

    /// `pi` (1 slot) held by `tuido / 3` with two waiting; `phones` (2 slots) free.
    pub fn resources() -> Vec<tuido_core::model::Resource> {
        use tuido_core::model::{Resource, ResourceHolder};
        let h = |holder: &str, label: &str| ResourceHolder {
            holder: holder.into(),
            label: label.into(),
            purpose: Some("smoke tests".into()),
            since: Utc::now(),
        };
        vec![
            Resource {
                name: "pi".into(),
                slots: 1,
                description: None,
                holders: vec![h("a3", "tuido / 3")],
                queue: vec![h("a4", "tuido / 4"), h("user", "you")],
            },
            Resource {
                name: "phones".into(),
                slots: 2,
                description: None,
                holders: vec![],
                queue: vec![],
            },
        ]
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

    #[test]
    fn action_names() {
        let add = Action::Add {
            parent_id: None,
            title: "t".into(),
        };
        assert_eq!(add.name(), "add");
        let st = Action::SetStatus {
            id: "i".into(),
            status: Status::Done,
        };
        assert_eq!(st.name(), "status");
        let b = Action::AddBlocker {
            blocks: "i".into(),
            parent_id: None,
            title: "t".into(),
        };
        assert_eq!(b.name(), "add_blocker");
    }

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

    fn claimed() -> App {
        let mut app = App::new(&key());
        let (mut t, a) = sample();
        t[0].claimed_by = Some("work/api".into());
        app.set_snapshot(t, a);
        app
    }

    #[test]
    fn c_on_claimed_asks_then_unclaims() {
        let mut app = claimed();
        assert!(press(&mut app, KeyCode::Char('C')).is_none());
        assert!(matches!(&app.mode, Mode::ConfirmUnclaim { label, .. } if label == "work/api"));
        // A prompt counts as typing: a restart waits until it closes.
        assert_eq!(app.restart_requested(), None);
        assert!(app.restart_pending);
        assert!(!app.take_due_restart());
        assert_eq!(
            press(&mut app, KeyCode::Char('y')),
            Some(Action::Unclaim("p".into()))
        );
        assert!(app.take_due_restart());
        // Anything else cancels.
        press(&mut app, KeyCode::Char('C'));
        assert!(press(&mut app, KeyCode::Char('n')).is_none());
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(Action::Unclaim("p".into()).name(), "unclaim");
    }

    #[test]
    fn resources_strip_renders() {
        let mut app = loaded();
        assert_eq!(app.resources_line(), None);
        app.set_resources(resources());
        assert_eq!(
            app.resources_line().as_deref(),
            Some("pi ■ tuido / 3 (+2) · phones □□")
        );
        // A second slot, one held: the holder then the free slot.
        let mut rs = resources();
        rs[0].slots = 2;
        rs[0].queue.clear();
        app.set_resources(rs);
        assert_eq!(
            app.resources_line().as_deref(),
            Some("pi ■ tuido / 3 □ · phones □□")
        );
    }

    #[test]
    fn r_force_release_confirms() {
        let mut app = loaded();
        // Nothing to pick yet.
        assert!(press(&mut app, KeyCode::Char('R')).is_none());
        assert_eq!(app.mode, Mode::Normal);
        assert!(app.message.is_some());
        app.set_resources(resources());
        assert!(press(&mut app, KeyCode::Char('R')).is_none());
        assert!(matches!(app.mode, Mode::PickResource { selected: 0 }));
        // The picker counts as typing: a restart waits until it closes.
        assert_eq!(app.restart_requested(), None);
        assert!(!app.take_due_restart());
        // Row 1 is phones' free slot: nothing to release.
        press(&mut app, KeyCode::Char('j'));
        assert!(press(&mut app, KeyCode::Enter).is_none());
        assert_eq!(app.mode, Mode::Normal);
        assert!(app.message.as_deref().unwrap_or("").contains("phones"));
        assert!(app.take_due_restart());

        press(&mut app, KeyCode::Char('R'));
        assert!(press(&mut app, KeyCode::Enter).is_none());
        assert!(matches!(
            &app.mode,
            Mode::ConfirmForceRelease { name, holder, label }
                if name == "pi" && holder == "a3" && label == "tuido / 3"
        ));
        assert_eq!(app.restart_requested(), None);
        assert!(!app.take_due_restart());
        assert_eq!(
            press(&mut app, KeyCode::Char('y')),
            Some(Action::ForceRelease {
                name: "pi".into(),
                holder: "a3".into()
            })
        );
        assert!(app.take_due_restart());
        // Anything else cancels; esc closes the picker.
        press(&mut app, KeyCode::Char('R'));
        press(&mut app, KeyCode::Enter);
        assert!(press(&mut app, KeyCode::Char('n')).is_none());
        assert_eq!(app.mode, Mode::Normal);
        press(&mut app, KeyCode::Char('R'));
        assert!(press(&mut app, KeyCode::Esc).is_none());
        assert_eq!(app.mode, Mode::Normal);
        let a = Action::ForceRelease {
            name: "pi".into(),
            holder: "a3".into(),
        };
        assert_eq!(a.name(), "force_release");
    }

    #[test]
    fn c_on_unclaimed_does_nothing() {
        let mut app = loaded();
        assert!(press(&mut app, KeyCode::Char('C')).is_none());
        assert_eq!(app.mode, Mode::Normal);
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

    // ---- search view ----

    fn hit(key: ListKey, id: &str, title: &str) -> tuido_core::protocol::SearchHit {
        tuido_core::protocol::SearchHit {
            key,
            id: id.into(),
            title: title.into(),
            status: Status::Pending,
            snippet: String::new(),
        }
    }

    fn other_key() -> ListKey {
        ListKey {
            project: key().project,
            branch: Some("main".into()),
        }
    }

    fn search(app: &App) -> &SearchView {
        match app.stack.last() {
            Some(View::Search(s)) => s,
            other => panic!("not a search view: {other:?}"),
        }
    }

    fn ctrl(app: &mut App, c: char) -> Option<Action> {
        app.on_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
    }

    fn run_search(app: &mut App, q: &str) -> Option<Action> {
        press(app, KeyCode::Char('/'));
        type_str(app, q);
        press(app, KeyCode::Enter)
    }

    fn search_action(seq: u64, all_lists: bool, include_done: bool) -> Option<Action> {
        Some(Action::Search {
            seq,
            query: "oauth".into(),
            all_lists,
            include_done,
        })
    }

    #[test]
    fn slash_opens_search_with_query_focused() {
        let mut app = loaded();
        assert!(press(&mut app, KeyCode::Char('/')).is_none());
        let s = search(&app);
        assert!(s.editing && !s.all_lists && !s.include_done);
    }

    #[test]
    fn typing_q_in_query_is_text() {
        let mut app = loaded();
        press(&mut app, KeyCode::Char('/'));
        type_str(&mut app, "qj");
        assert_eq!(search(&app).query, "qj");
    }

    #[test]
    fn enter_runs_search_and_toggles_rerun() {
        let mut app = loaded();
        assert_eq!(
            run_search(&mut app, "oauth"),
            search_action(1, false, false)
        );
        assert!(!search(&app).editing);
        assert_eq!(press(&mut app, KeyCode::Tab), search_action(2, true, false));
        assert_eq!(ctrl(&mut app, 'd'), search_action(3, true, true));
    }

    #[test]
    fn blank_query_does_nothing() {
        let mut app = loaded();
        press(&mut app, KeyCode::Char('/'));
        type_str(&mut app, "  ");
        assert!(press(&mut app, KeyCode::Enter).is_none());
        assert!(search(&app).editing);
    }

    #[test]
    fn toggle_before_first_run_sends_nothing() {
        let mut app = loaded();
        press(&mut app, KeyCode::Char('/'));
        assert!(press(&mut app, KeyCode::Tab).is_none());
        assert!(search(&app).all_lists);
    }

    #[test]
    fn stale_hits_are_ignored() {
        let mut app = loaded();
        run_search(&mut app, "oauth");
        press(&mut app, KeyCode::Tab);
        app.set_hits(1, vec![hit(key(), "d", "Write docs")]);
        assert!(search(&app).hits.is_empty());
        app.set_hits(2, vec![hit(key(), "d", "Write docs")]);
        assert_eq!(search(&app).hits.len(), 1);
    }

    #[test]
    fn hits_dropped_when_search_view_is_gone() {
        let mut app = loaded();
        run_search(&mut app, "oauth");
        press(&mut app, KeyCode::Esc);
        app.set_hits(1, vec![hit(key(), "d", "Write docs")]);
        assert!(app.stack.is_empty());
    }

    #[test]
    fn enter_on_current_list_hit_opens_detail() {
        let mut app = loaded();
        run_search(&mut app, "oauth");
        app.set_hits(1, vec![hit(key(), "d", "Write docs")]);
        assert!(press(&mut app, KeyCode::Enter).is_none());
        assert_eq!(shown_id(&app), "d");
        assert!(matches!(app.stack.last(), Some(View::Detail(d)) if d.other.is_none()));
        press(&mut app, KeyCode::Esc);
        assert!(matches!(app.stack.last(), Some(View::Search(_))));
    }

    #[test]
    fn other_list_hit_opens_read_only() {
        let mut app = loaded();
        run_search(&mut app, "oauth");
        app.set_hits(1, vec![hit(other_key(), "x", "Elsewhere")]);
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            Some(Action::OpenOther {
                key: other_key(),
                id: "x".into()
            })
        );
        let todos = vec![todo("x", None, 0, Status::Pending, "Elsewhere")];
        app.show_other(other_key(), "x".into(), todos);
        assert!(matches!(app.stack.last(), Some(View::Detail(d)) if d.other.is_some()));
        assert!(press(&mut app, KeyCode::Char(' ')).is_none());
        assert!(app.message.as_deref().unwrap().starts_with("read-only"));
    }

    #[test]
    fn hits_move_clamped() {
        let mut app = loaded();
        run_search(&mut app, "oauth");
        app.set_hits(1, vec![hit(key(), "a", "A"), hit(key(), "b", "B")]);
        press(&mut app, KeyCode::Up);
        assert_eq!(search(&app).selected, 0);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        assert_eq!(search(&app).selected, 1);
    }

    #[test]
    fn down_from_query_focuses_hits() {
        let mut app = loaded();
        press(&mut app, KeyCode::Char('/'));
        press(&mut app, KeyCode::Down);
        assert!(!search(&app).editing);
    }

    #[test]
    fn typing_after_hits_returns_to_query() {
        let mut app = loaded();
        run_search(&mut app, "oauth");
        assert!(press(&mut app, KeyCode::Char('x')).is_none());
        assert!(search(&app).editing);
        assert_eq!(search(&app).query, "oauthx");
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Backspace);
        assert!(search(&app).editing);
        assert_eq!(search(&app).query, "oauth");
    }

    #[test]
    fn esc_leaves_search_and_q_does_not_quit_there() {
        let mut app = loaded();
        run_search(&mut app, "oauth");
        assert!(press(&mut app, KeyCode::Char('q')).is_none());
        press(&mut app, KeyCode::Esc);
        assert!(app.stack.is_empty());
    }

    // --- Notes tab ---

    use std::time::{Duration, Instant};

    fn at(app: &mut App, code: KeyCode, now: Instant) -> Option<Action> {
        app.on_key_at(KeyEvent::new(code, KeyModifiers::NONE), now)
    }

    fn type_at(app: &mut App, s: &str, now: Instant) {
        for c in s.chars() {
            assert_eq!(at(app, KeyCode::Char(c), now), None, "{c}");
        }
    }

    /// Notes loaded with `body`, on the Notes tab.
    fn on_notes(body: &str) -> App {
        let mut app = loaded();
        assert_eq!(app.set_notes(body.into(), None), None);
        press(&mut app, KeyCode::Char('2'));
        assert_eq!(app.tab, Tab::Ideas);
        app
    }

    fn save(body: &str) -> Option<Action> {
        Some(Action::SaveNotes { body: body.into() })
    }

    #[test]
    fn two_switches_to_notes_and_one_back() {
        let mut app = loaded();
        assert_eq!(app.tab, Tab::Todos);
        press(&mut app, KeyCode::Char('2'));
        assert_eq!(app.tab, Tab::Ideas);
        app.set_notes(String::new(), None);
        assert_eq!(press(&mut app, KeyCode::Char('1')), None);
        assert_eq!(app.tab, Tab::Todos);
    }

    #[test]
    fn notes_not_editable_until_loaded() {
        let mut app = loaded();
        press(&mut app, KeyCode::Char('2'));
        press(&mut app, KeyCode::Char('i'));
        press(&mut app, KeyCode::Char('x'));
        assert_eq!(app.notes.text(), "");
        assert!(!app.notes.editing());
        assert_eq!(app.set_notes("old".into(), None), None);
        assert_eq!(app.notes.text(), "old");
        assert!(!app.notes.dirty());
    }

    #[test]
    fn insert_mode_keeps_app_keys_for_editor() {
        let mut app = on_notes("");
        let t0 = Instant::now();
        at(&mut app, KeyCode::Char('i'), t0);
        type_at(&mut app, "q1/2", t0);
        assert_eq!(app.notes.text(), "q1/2");
        assert_eq!(app.tab, Tab::Ideas);
        assert!(app.stack.is_empty());
    }

    #[test]
    fn normal_mode_q_quits() {
        let mut app = on_notes("");
        assert_eq!(press(&mut app, KeyCode::Char('q')), Some(Action::Quit));
    }

    #[test]
    fn normal_mode_slash_opens_search() {
        let mut app = on_notes("");
        press(&mut app, KeyCode::Char('/'));
        assert!(matches!(app.stack.last(), Some(View::Search(_))));
        press(&mut app, KeyCode::Esc);
        assert!(app.stack.is_empty());
        assert_eq!(app.tab, Tab::Ideas);
    }

    #[test]
    fn autosave_two_seconds_after_last_change() {
        let mut app = on_notes("");
        let t0 = Instant::now();
        at(&mut app, KeyCode::Char('i'), t0);
        at(&mut app, KeyCode::Char('a'), t0);
        assert_eq!(app.save_deadline(), Some(t0 + Duration::from_secs(2)));
        at(&mut app, KeyCode::Char('b'), t0 + Duration::from_secs(1));
        assert_eq!(app.save_deadline(), Some(t0 + Duration::from_secs(3)));
        assert_eq!(app.autosave_due(t0 + Duration::from_millis(2500)), None);
        assert_eq!(app.autosave_due(t0 + Duration::from_secs(3)), save("ab"));
        assert_eq!(app.save_deadline(), None);
    }

    #[test]
    fn cursor_motion_does_not_arm_autosave() {
        let mut app = on_notes("a\nb");
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(app.notes.editor.cursor.row, 1);
        assert_eq!(app.save_deadline(), None);
        assert!(!app.notes.dirty());
    }

    #[test]
    fn switching_tab_saves_unsaved() {
        let mut app = on_notes("");
        press(&mut app, KeyCode::Char('i'));
        type_str(&mut app, "idea");
        press(&mut app, KeyCode::Esc);
        assert_eq!(press(&mut app, KeyCode::Char('1')), save("idea"));
        assert_eq!(app.tab, Tab::Todos);
    }

    #[test]
    fn remote_change_replaces_clean_notes() {
        let mut app = on_notes("x");
        assert_eq!(app.set_notes("y".into(), None), None);
        assert_eq!(app.notes.text(), "y");
        assert!(!app.notes.dirty());
    }

    #[test]
    fn remote_change_keeps_cursor_row_or_clamps() {
        let mut app = on_notes("a\nb\nc");
        press(&mut app, KeyCode::Char('j'));
        app.set_notes("1\n2\n3".into(), None);
        assert_eq!(app.notes.editor.cursor.row, 1);
        press(&mut app, KeyCode::Char('j'));
        app.set_notes("only".into(), None);
        assert_eq!(app.notes.editor.cursor.row, 0);
    }

    #[test]
    fn remote_change_keeps_dirty_and_saves() {
        let mut app = on_notes("x");
        press(&mut app, KeyCode::Char('a'));
        press(&mut app, KeyCode::Char('z'));
        assert_eq!(app.notes.text(), "xz");
        assert_eq!(app.set_notes("y".into(), None), save("xz"));
        assert_eq!(app.notes.text(), "xz");
    }

    #[test]
    fn saved_clears_dirty_only_if_text_matches() {
        let mut app = on_notes("");
        let t = chrono::Utc::now();
        press(&mut app, KeyCode::Char('i'));
        press(&mut app, KeyCode::Char('a'));
        assert!(app.notes.dirty());
        app.notes_saved("a".into(), Some(t));
        assert!(!app.notes.dirty());
        assert_eq!(app.notes.saved_at, Some(t));
        press(&mut app, KeyCode::Char('b'));
        app.notes_saved("a".into(), Some(t));
        assert!(app.notes.dirty());
        assert_eq!(app.unsaved_notes(), Some("ab".into()));
    }

    #[test]
    fn failed_save_rearms() {
        let mut app = on_notes("");
        let t0 = Instant::now();
        at(&mut app, KeyCode::Char('i'), t0);
        at(&mut app, KeyCode::Char('a'), t0);
        let t1 = t0 + Duration::from_secs(2);
        assert_eq!(app.autosave_due(t1), save("a"));
        app.notes_save_failed("too large".into(), t1);
        assert!(app.notes.dirty());
        assert!(
            app.message
                .as_deref()
                .is_some_and(|m| m.contains("notes not saved: too large")),
            "{:?}",
            app.message
        );
        assert_eq!(app.save_deadline(), Some(t1 + Duration::from_secs(2)));
    }

    #[test]
    fn restart_deferred_while_editing_notes() {
        let mut app = on_notes("");
        press(&mut app, KeyCode::Char('i'));
        press(&mut app, KeyCode::Char('x'));
        assert_eq!(app.restart_requested(), None);
        assert!(app.restart_pending);
        assert!(!app.take_due_restart());
        press(&mut app, KeyCode::Esc);
        assert!(app.take_due_restart());
        assert_eq!(app.unsaved_notes(), Some("x".into()));
    }

    #[test]
    fn restart_deferred_while_search_query_typed() {
        let mut app = loaded();
        press(&mut app, KeyCode::Char('/'));
        assert_eq!(
            app.restart_requested(),
            Some(Action::Restart),
            "empty query"
        );
        type_str(&mut app, "oa");
        assert_eq!(app.restart_requested(), None);
        assert!(app.restart_pending);
        assert!(!app.take_due_restart());
        press(&mut app, KeyCode::Enter);
        assert!(app.take_due_restart());
    }

    // --- R-B4: single-flight saves, stale refetches ---

    fn ts(secs: i64) -> Option<chrono::DateTime<chrono::Utc>> {
        chrono::DateTime::from_timestamp(1_800_000_000 + secs, 0)
    }

    /// Notes loaded "" on the Notes tab, "a" typed at t0, its autosave in flight.
    fn saving_a(t0: Instant) -> App {
        let mut app = on_notes("");
        at(&mut app, KeyCode::Char('i'), t0);
        at(&mut app, KeyCode::Char('a'), t0);
        assert_eq!(app.autosave_due(t0 + Duration::from_secs(2)), save("a"));
        app
    }

    #[test]
    fn second_save_waits_for_first_reply_then_sends_latest() {
        let t0 = Instant::now();
        let mut app = saving_a(t0);
        type_at(&mut app, "bc", t0 + Duration::from_secs(2));
        assert_eq!(app.autosave_due(t0 + Duration::from_secs(5)), None);
        press(&mut app, KeyCode::Esc);
        assert_eq!(press(&mut app, KeyCode::Char('1')), None, "coalesced");
        assert_eq!(app.notes_saved("a".into(), ts(1)), save("abc"));
        assert_eq!(app.notes_saved("abc".into(), ts(2)), None);
        assert!(!app.notes.dirty());
    }

    #[test]
    fn set_notes_ignored_while_saving() {
        let t0 = Instant::now();
        let mut app = saving_a(t0);
        assert_eq!(app.set_notes("remote".into(), ts(5)), None);
        assert_eq!(app.notes.text(), "a");
        assert_eq!(app.notes.saved, "");
    }

    #[test]
    fn stale_refetch_after_saved_does_not_revert() {
        let t0 = Instant::now();
        let mut app = saving_a(t0);
        assert_eq!(app.notes_saved("a".into(), ts(10)), None);
        assert_eq!(app.set_notes(String::new(), ts(9)), None);
        assert_eq!(app.notes.text(), "a");
        assert!(!app.notes.dirty());
        assert_eq!(app.set_notes("remote".into(), ts(11)), None);
        assert_eq!(app.notes.text(), "remote");
    }

    #[test]
    fn stale_empty_read_after_first_save_does_not_wipe_the_note() {
        let t0 = Instant::now();
        let mut app = saving_a(t0);
        // The first save of a brand-new note lands; a read issued before it
        // answers "no notes yet" afterwards.
        assert_eq!(app.notes_saved("a".into(), ts(10)), None);
        assert_eq!(app.set_notes(String::new(), None), None);
        assert_eq!(app.notes.text(), "a");
        assert!(!app.notes.dirty());
        // Only one: a later empty answer (the list moved away) is believed.
        assert_eq!(app.set_notes(String::new(), None), None);
        assert_eq!(app.notes.text(), "");
    }

    #[test]
    fn a_real_answer_clears_the_stale_empty_guard() {
        let t0 = Instant::now();
        let mut app = saving_a(t0);
        assert_eq!(app.notes_saved("a".into(), ts(10)), None);
        assert_eq!(app.set_notes("remote".into(), ts(11)), None);
        assert_eq!(app.notes.text(), "remote");
        // The guard is spent: moving away shows the empty notes.
        assert_eq!(app.set_notes(String::new(), None), None);
        assert_eq!(app.notes.text(), "");
    }

    #[test]
    fn failed_in_flight_save_rearms_and_allows_next() {
        let t0 = Instant::now();
        let mut app = saving_a(t0);
        let t1 = t0 + Duration::from_secs(3);
        app.notes_save_failed("offline".into(), t1);
        assert_eq!(app.autosave_due(t1 + Duration::from_secs(2)), save("a"));
    }

    #[test]
    fn remote_replace_resets_undo() {
        let mut app = on_notes("x");
        assert_eq!(app.set_notes("y".into(), ts(1)), None);
        press(&mut app, KeyCode::Char('u'));
        assert_eq!(app.notes.text(), "y");
    }

    #[test]
    fn non_quit_key_clears_quit_anyway() {
        let mut app = on_notes("");
        app.quit_anyway = true;
        press(&mut app, KeyCode::Char('j'));
        assert!(!app.quit_anyway);
        app.quit_anyway = true;
        assert_eq!(press(&mut app, KeyCode::Char('q')), Some(Action::Quit));
        assert!(app.quit_anyway);
    }

    // ---- mouse ----

    use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    use ratatui::layout::Rect;

    fn mouse(
        app: &mut App,
        kind: MouseEventKind,
        col: u16,
        row: u16,
        now: Instant,
    ) -> Option<Action> {
        app.on_mouse(
            MouseEvent {
                kind,
                column: col,
                row,
                modifiers: KeyModifiers::NONE,
            },
            now,
        )
    }

    fn click(app: &mut App, col: u16, row: u16, now: Instant) -> Option<Action> {
        mouse(app, MouseEventKind::Down(MouseButton::Left), col, row, now)
    }

    /// One full-width row at `row` for `t`.
    fn area(app: &mut App, row: u16, t: Target) {
        app.hits.push(Rect::new(0, row, 40, 1), t);
    }

    #[test]
    fn hitmap_last_pushed_area_wins() {
        let mut h = HitMap::default();
        h.push(Rect::new(0, 0, 10, 1), Target::Row(0));
        h.push(Rect::new(0, 0, 2, 1), Target::Fold(0));
        assert_eq!(h.at(1, 0), Some(&Target::Fold(0)));
        assert_eq!(h.at(5, 0), Some(&Target::Row(0)));
        assert_eq!(h.at(5, 1), None);
        h.clear();
        assert_eq!(h.at(1, 0), None);
    }

    #[test]
    fn click_selects_row() {
        let mut app = loaded();
        area(&mut app, 3, Target::Row(3));
        assert!(click(&mut app, 5, 3, Instant::now()).is_none());
        assert_eq!(app.selected, 3);
        assert!(app.stack.is_empty());
    }

    #[test]
    fn double_click_within_400ms_opens_detail() {
        let mut app = loaded();
        area(&mut app, 4, Target::Row(4));
        let t0 = Instant::now();
        click(&mut app, 5, 4, t0);
        click(&mut app, 5, 4, t0 + Duration::from_millis(300));
        assert_eq!(app.stack.len(), 1);
        assert_eq!(shown_id(&app), "o");

        let mut app = loaded();
        area(&mut app, 4, Target::Row(4));
        click(&mut app, 5, 4, t0);
        click(&mut app, 5, 4, t0 + Duration::from_millis(500));
        assert!(app.stack.is_empty());
    }

    #[test]
    fn click_fold_arrow_folds_and_never_double_clicks() {
        let mut app = loaded();
        area(&mut app, 0, Target::Fold(0));
        let t0 = Instant::now();
        click(&mut app, 0, 0, t0);
        assert!(app.folded.contains("p"));
        click(&mut app, 0, 0, t0 + Duration::from_millis(100));
        assert!(!app.folded.contains("p"));
        assert!(app.stack.is_empty());
    }

    #[test]
    fn wheel_moves_selection_and_scrolls_detail() {
        let mut app = loaded();
        let t = Instant::now();
        mouse(&mut app, MouseEventKind::ScrollDown, 1, 1, t);
        mouse(&mut app, MouseEventKind::ScrollDown, 1, 1, t);
        assert_eq!(app.selected, 2);
        for _ in 0..20 {
            mouse(&mut app, MouseEventKind::ScrollDown, 1, 1, t);
        }
        assert_eq!(app.selected, 5, "clamped");
        for _ in 0..20 {
            mouse(&mut app, MouseEventKind::ScrollUp, 1, 1, t);
        }
        assert_eq!(app.selected, 0);

        let mut app = in_detail("o");
        mouse(&mut app, MouseEventKind::ScrollDown, 1, 1, t);
        mouse(&mut app, MouseEventKind::ScrollDown, 1, 1, t);
        mouse(&mut app, MouseEventKind::ScrollUp, 1, 1, t);
        assert!(matches!(app.stack.last(), Some(View::Detail(d)) if d.scroll == 1));
        mouse(&mut app, MouseEventKind::ScrollUp, 1, 1, t);
        mouse(&mut app, MouseEventKind::ScrollUp, 1, 1, t);
        assert!(matches!(app.stack.last(), Some(View::Detail(d)) if d.scroll == 0));
    }

    #[test]
    fn back_button_pops() {
        let mut app = in_detail("o");
        area(&mut app, 0, Target::Back);
        click(&mut app, 2, 0, Instant::now());
        assert!(app.stack.is_empty());
    }

    #[test]
    fn search_button_and_toggle_labels() {
        let mut app = loaded();
        area(&mut app, 0, Target::SearchButton);
        click(&mut app, 3, 0, Instant::now());
        assert!(matches!(app.stack.last(), Some(View::Search(_))));

        app.hits.clear();
        area(&mut app, 1, Target::ScopeToggle);
        area(&mut app, 2, Target::DoneToggle);
        click(&mut app, 3, 1, Instant::now());
        assert!(search(&app).all_lists);
        click(&mut app, 3, 2, Instant::now());
        assert!(search(&app).include_done);
    }

    #[test]
    fn click_link_opens_its_detail() {
        let mut app = in_detail("o");
        area(&mut app, 5, Target::Link(0));
        click(&mut app, 3, 5, Instant::now());
        assert_eq!(app.stack.len(), 2);
        assert_eq!(shown_id(&app), "r");
    }

    #[test]
    fn mouse_ignored_while_prompt_open() {
        let mut app = loaded();
        area(&mut app, 3, Target::Row(3));
        press(&mut app, KeyCode::Char('a'));
        assert!(click(&mut app, 5, 3, Instant::now()).is_none());
        assert_eq!(app.selected, 0);
        assert!(matches!(app.mode, Mode::Input { .. }));
    }

    #[test]
    fn hit_click_selects_and_double_click_opens() {
        let mut app = loaded();
        run_search(&mut app, "oauth");
        app.set_hits(
            1,
            vec![
                hit(key(), "o", "OAuth callback"),
                hit(key(), "d", "Write docs"),
            ],
        );
        area(&mut app, 4, Target::Hit(0));
        area(&mut app, 5, Target::Hit(1));
        let t0 = Instant::now();
        click(&mut app, 2, 5, t0);
        assert_eq!(search(&app).selected, 1);
        assert!(!search(&app).editing);
        click(&mut app, 2, 5, t0 + Duration::from_millis(100));
        assert_eq!(shown_id(&app), "d");
    }

    #[test]
    fn query_click_focuses_query() {
        let mut app = loaded();
        run_search(&mut app, "oauth");
        assert!(!search(&app).editing);
        area(&mut app, 1, Target::Query);
        click(&mut app, 2, 1, Instant::now());
        assert!(search(&app).editing);
    }

    #[test]
    fn tab_labels_switch_tabs() {
        let mut app = loaded();
        area(&mut app, 0, Target::Tab(Tab::Ideas));
        click(&mut app, 1, 0, Instant::now());
        assert_eq!(app.tab, Tab::Ideas);
        app.hits.clear();
        area(&mut app, 0, Target::Tab(Tab::Todos));
        click(&mut app, 1, 0, Instant::now());
        assert_eq!(app.tab, Tab::Todos);
    }

    #[test]
    fn detail_url_click_opens_url() {
        let mut app = in_detail("d");
        area(&mut app, 2, Target::DetailUrl);
        assert_eq!(
            click(&mut app, 3, 2, Instant::now()),
            Some(Action::OpenUrl {
                url: "https://github.com/o/r/issues/7".into()
            })
        );
    }

    #[test]
    fn clicks_ignored_in_notes_insert_mode() {
        let mut app = on_notes("");
        press(&mut app, KeyCode::Char('i'));
        assert!(app.notes.editing());
        area(&mut app, 0, Target::Tab(Tab::Todos));
        area(&mut app, 1, Target::SearchButton);
        click(&mut app, 1, 0, Instant::now());
        click(&mut app, 1, 1, Instant::now());
        assert_eq!(app.tab, Tab::Ideas);
        assert!(app.stack.is_empty());
    }

    #[test]
    fn editor_click_forwarded_only_when_loaded() {
        let click_editor = |app: &mut App| {
            // edtui learns its screen area from a render.
            let mut term =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 10)).unwrap();
            term.draw(|f| crate::tui::ui::render(f, app)).unwrap();
            click(app, 3, 2, Instant::now());
        };
        let mut app = on_notes("abcdef\nabcdef");
        app.notes.editor.cursor = edtui::Index2::new(0, 0);
        click_editor(&mut app);
        assert_ne!(app.notes.editor.cursor, edtui::Index2::new(0, 0));

        let mut app = loaded();
        app.tab = Tab::Ideas;
        app.notes.editor.cursor = edtui::Index2::new(0, 0);
        click_editor(&mut app);
        assert_eq!(app.notes.editor.cursor, edtui::Index2::new(0, 0));
    }

    #[test]
    fn notes_gone_from_service_replace_clean_editor() {
        // The list moved away: GetNotes answers updated_at None.
        let t0 = Instant::now();
        let mut app = saving_a(t0);
        assert_eq!(app.notes_saved("a".into(), ts(10)), None);
        // The first empty answer after a save may be stale (see
        // `stale_empty_read_after_first_save_does_not_wipe_the_note`).
        assert_eq!(app.set_notes(String::new(), None), None);
        assert_eq!(app.notes.text(), "a");
        assert_eq!(app.set_notes(String::new(), None), None);
        assert_eq!(app.notes.text(), "");
        assert!(!app.notes.dirty());
        // Later notes are accepted again.
        assert_eq!(app.set_notes("new".into(), ts(1)), None);
        assert_eq!(app.notes.text(), "new");
    }

    #[test]
    fn notes_gone_from_service_dirty_editor_wins() {
        let mut app = on_notes("x");
        app.notes_saved("x".into(), ts(10));
        assert_eq!(app.set_notes(String::new(), None), None, "stale, ignored");
        press(&mut app, KeyCode::Char('a'));
        press(&mut app, KeyCode::Char('z'));
        assert_eq!(app.set_notes(String::new(), None), save("xz"));
        assert_eq!(app.notes.text(), "xz");
    }

    #[test]
    fn other_hit_after_leaving_search_is_dropped() {
        let mut app = loaded();
        run_search(&mut app, "oauth");
        app.set_hits(1, vec![hit(other_key(), "x", "Elsewhere")]);
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Esc);
        let todos = vec![todo("x", None, 0, Status::Pending, "Elsewhere")];
        app.show_other(other_key(), "x".into(), todos);
        assert!(app.stack.is_empty());
    }

    // --- Ideas tab (plan F) ---

    use tuido_core::model::{BatchStatus, BatchTodo, IdeaBatch};

    fn batch(id: &str, status: BatchStatus, summary: Option<&str>) -> IdeaBatch {
        IdeaBatch {
            id: id.into(),
            key: key(),
            body: format!("body of {id}"),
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

    /// Ideas tab with `body` loaded and hc available.
    fn on_ideas(body: &str) -> App {
        let mut app = on_notes(body);
        assert_eq!(app.set_ideas(None, vec![], true), None);
        app
    }

    fn lock(app: &mut App) {
        let b = batch("01HXYZABCDEF", BatchStatus::Brainstorming, None);
        assert_eq!(app.set_ideas(Some(b), vec![], true), None);
    }

    #[test]
    fn esc_in_normal_mode_confirms_send() {
        let mut app = on_ideas("an idea");
        assert_eq!(press(&mut app, KeyCode::Esc), None);
        assert_eq!(app.mode, Mode::ConfirmSend);
        // The prompt counts as typing: a restart waits for it.
        assert_eq!(app.restart_requested(), None);
        assert!(!app.take_due_restart());
        assert_eq!(press(&mut app, KeyCode::Char('y')), Some(Action::SendIdeas));
        assert_eq!(app.mode, Mode::Normal);
        // Any other key declines.
        press(&mut app, KeyCode::Esc);
        assert_eq!(press(&mut app, KeyCode::Char('n')), None);
        assert_eq!(app.mode, Mode::Normal);
        // An empty draft has nothing to send.
        let mut empty = on_ideas("  \n");
        assert_eq!(press(&mut empty, KeyCode::Esc), None);
        assert_eq!(empty.mode, Mode::Normal);
    }

    #[test]
    fn esc_in_insert_mode_only_leaves_insert() {
        let mut app = on_ideas("an idea");
        press(&mut app, KeyCode::Char('i'));
        assert!(app.notes.editing());
        assert_eq!(press(&mut app, KeyCode::Esc), None);
        assert!(!app.notes.editing());
        assert_eq!(app.mode, Mode::Normal);
    }

    #[test]
    fn send_disabled_without_hc() {
        let mut app = on_notes("an idea");
        assert_eq!(app.set_ideas(None, vec![], false), None);
        assert_eq!(press(&mut app, KeyCode::Esc), None);
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.message.as_deref(), Some("sending ideas needs hc"));
        app.hits.clear();
        area(&mut app, 3, Target::IdeasSend);
        assert_eq!(click(&mut app, 1, 3, Instant::now()), None);
        assert!(!app.hc_available);
    }

    #[test]
    fn send_button_sends_without_confirm() {
        let mut app = on_ideas("an idea");
        area(&mut app, 3, Target::IdeasSend);
        assert_eq!(
            click(&mut app, 1, 3, Instant::now()),
            Some(Action::SendIdeas)
        );
        assert_eq!(app.mode, Mode::Normal);
    }

    #[test]
    fn send_first_awaits_the_pending_save() {
        let mut app = on_ideas("");
        let t0 = Instant::now();
        type_at(&mut app, "i", t0);
        type_at(&mut app, "x", t0);
        at(&mut app, KeyCode::Esc, t0);
        // Autosave in flight when Esc, y arrive.
        assert_eq!(app.autosave_due(t0 + Duration::from_secs(3)), save("x"));
        assert_eq!(at(&mut app, KeyCode::Esc, t0), None);
        assert_eq!(app.mode, Mode::ConfirmSend);
        assert_eq!(at(&mut app, KeyCode::Char('y'), t0), None, "waits");
        assert_eq!(
            app.notes_saved("x".into(), Some(chrono::Utc::now())),
            Some(Action::SendIdeas)
        );
        // Dirty and nothing in flight: saves first, sends on the reply.
        let mut app = on_ideas("");
        type_at(&mut app, "ix", t0);
        at(&mut app, KeyCode::Esc, t0);
        at(&mut app, KeyCode::Esc, t0);
        assert_eq!(at(&mut app, KeyCode::Char('y'), t0), save("x"));
        assert_eq!(
            app.notes_saved("x".into(), Some(chrono::Utc::now())),
            Some(Action::SendIdeas)
        );
        // A failed save cancels the send.
        let mut app = on_ideas("");
        type_at(&mut app, "ix", t0);
        at(&mut app, KeyCode::Esc, t0);
        at(&mut app, KeyCode::Esc, t0);
        at(&mut app, KeyCode::Char('y'), t0);
        app.notes_save_failed("offline".into(), t0);
        assert_eq!(app.notes_saved("x".into(), None), None);
    }

    #[test]
    fn locked_banner_and_read_only() {
        let mut app = on_ideas("an idea");
        lock(&mut app);
        assert!(app.ideas.is_some());
        press(&mut app, KeyCode::Char('i'));
        type_str(&mut app, "zzz");
        assert_eq!(app.notes.text(), "an idea");
        assert!(!app.notes.editing());
        assert_eq!(press(&mut app, KeyCode::Esc), None);
        assert_eq!(app.mode, Mode::Normal, "no send while locked");
        // [open] shows the attach command in the status line.
        assert_eq!(press(&mut app, KeyCode::Char('o')), None);
        assert_eq!(app.notice.as_deref(), Some("hc attach tuido-ideas-abcdef"));
        // An insert mode left over from before the lock is dropped.
        let mut app = on_ideas("a");
        press(&mut app, KeyCode::Char('i'));
        lock(&mut app);
        assert!(!app.notes.editing());
    }

    #[test]
    fn cancel_confirms() {
        let mut app = on_ideas("an idea");
        lock(&mut app);
        assert_eq!(press(&mut app, KeyCode::Char('c')), None);
        assert_eq!(app.mode, Mode::ConfirmCancelIdeas);
        assert_eq!(app.restart_requested(), None, "prompt counts as typing");
        assert_eq!(
            press(&mut app, KeyCode::Char('y')),
            Some(Action::CancelIdeas)
        );
        press(&mut app, KeyCode::Char('c'));
        assert_eq!(press(&mut app, KeyCode::Char('n')), None);
        assert_eq!(app.mode, Mode::Normal);
        // The banner's [cancel] asks first too.
        app.hits.clear();
        area(&mut app, 3, Target::IdeasCancel);
        assert_eq!(click(&mut app, 1, 3, Instant::now()), None);
        assert_eq!(app.mode, Mode::ConfirmCancelIdeas);
    }

    #[test]
    fn locked_draft_rejects_local_save_and_retries_after_unlock() {
        let mut app = on_ideas("");
        let t0 = Instant::now();
        type_at(&mut app, "ia", t0);
        at(&mut app, KeyCode::Esc, t0);
        assert!(app.notes.dirty());
        lock(&mut app);
        // Autosave is suspended while locked: no deadline, no save.
        assert_eq!(app.save_deadline(), None);
        assert_eq!(app.autosave_due(t0 + Duration::from_secs(60)), None);
        assert_eq!(app.unsaved_notes(), None);
        // Unlocked: the unsaved edit is saved once.
        let gone = batch("01HXYZABCDEF", BatchStatus::Abandoned, Some("helper gone"));
        assert_eq!(app.set_ideas(None, vec![gone.clone()], true), save("a"));
        assert_eq!(app.set_ideas(None, vec![gone], true), None, "once");
    }

    #[test]
    fn conflict_reply_does_not_retry_forever() {
        let mut app = on_ideas("");
        let t0 = Instant::now();
        type_at(&mut app, "ia", t0);
        at(&mut app, KeyCode::Esc, t0);
        assert_eq!(app.autosave_due(t0 + Duration::from_secs(3)), save("a"));
        // The batch was started elsewhere; this pane hasn't heard yet.
        app.notes_save_failed(
            "conflict: ideas are being brainstormed in tuido / 6".into(),
            t0,
        );
        assert_eq!(app.save_deadline(), None);
        lock(&mut app);
        assert_eq!(app.save_deadline(), None);
        let done = batch("01HXYZABCDEF", BatchStatus::Archived, Some("done"));
        // Archived: the service cleared the draft, but the unsaved local
        // edit is kept and saved.
        assert_eq!(app.set_ideas(None, vec![done], true), save("a"));
    }

    #[test]
    fn a_lock_arriving_during_send_confirmation_drops_the_prompt() {
        let mut app = on_ideas("an idea");
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.mode, Mode::ConfirmSend);
        lock(&mut app);
        assert_eq!(app.mode, Mode::Normal, "the stale prompt is gone");
        assert_eq!(press(&mut app, KeyCode::Char('y')), None);
        let gone = batch("01HXYZABCDEF", BatchStatus::Abandoned, Some("helper gone"));
        app.set_ideas(None, vec![gone], true);
        assert_eq!(press(&mut app, KeyCode::Char('y')), None, "still nothing");
        // Even a prompt that survived (set directly) sends nothing while locked.
        lock(&mut app);
        app.mode = Mode::ConfirmSend;
        assert_eq!(press(&mut app, KeyCode::Char('y')), None);
    }

    #[test]
    fn a_lock_clears_a_send_waiting_for_its_save() {
        let mut app = on_ideas("");
        let t0 = Instant::now();
        type_at(&mut app, "ix", t0);
        at(&mut app, KeyCode::Esc, t0);
        at(&mut app, KeyCode::Esc, t0);
        assert_eq!(at(&mut app, KeyCode::Char('y'), t0), save("x"));
        lock(&mut app);
        assert_eq!(app.notes_saved("x".into(), Some(chrono::Utc::now())), None);
    }

    #[test]
    fn a_cancel_prompt_does_not_outlive_its_batch() {
        let mut app = on_ideas("an idea");
        lock(&mut app);
        press(&mut app, KeyCode::Char('c'));
        assert_eq!(app.mode, Mode::ConfirmCancelIdeas);
        // The same batch refetched: the prompt stays.
        lock(&mut app);
        assert_eq!(app.mode, Mode::ConfirmCancelIdeas);
        // It ended meanwhile: the prompt goes.
        let done = batch("01HXYZABCDEF", BatchStatus::Archived, Some("done"));
        app.set_ideas(None, vec![done], true);
        assert_eq!(app.mode, Mode::Normal);
        // A different batch replaced it: the prompt is dropped as well.
        lock(&mut app);
        press(&mut app, KeyCode::Char('c'));
        let other = batch("01HOTHERBATCH", BatchStatus::Brainstorming, None);
        app.set_ideas(Some(other), vec![], true);
        assert_eq!(app.mode, Mode::Normal);
    }

    #[test]
    fn text_held_by_the_lock_defers_a_restart() {
        let mut app = on_ideas("");
        let t0 = Instant::now();
        type_at(&mut app, "ia", t0);
        at(&mut app, KeyCode::Esc, t0);
        assert!(!app.held_notes());
        lock(&mut app);
        assert!(app.held_notes());
        assert_eq!(app.restart_requested(), None, "held text counts as typing");
        assert!(!app.take_due_restart());
        let gone = batch("01HXYZABCDEF", BatchStatus::Abandoned, Some("helper gone"));
        assert_eq!(app.set_ideas(None, vec![gone], true), save("a"));
        assert!(!app.held_notes());
        assert!(app.take_due_restart());
    }

    #[test]
    fn the_editor_is_read_only_from_confirmation_until_the_reply() {
        let mut app = on_ideas("");
        let t0 = Instant::now();
        type_at(&mut app, "ix", t0);
        at(&mut app, KeyCode::Esc, t0);
        at(&mut app, KeyCode::Esc, t0);
        assert_eq!(at(&mut app, KeyCode::Char('y'), t0), save("x"));
        // Waiting for the save: typing goes nowhere.
        type_at(&mut app, "iA", t0);
        assert_eq!(app.notes.text(), "x");
        assert_eq!(
            app.notes_saved("x".into(), Some(chrono::Utc::now())),
            Some(Action::SendIdeas)
        );
        // SendIdeas is out: still read-only, and a second Send is refused.
        type_at(&mut app, "iB", t0);
        assert_eq!(app.notes.text(), "x");
        assert!(!app.notes.editing());
        area(&mut app, 3, Target::IdeasSend);
        assert_eq!(click(&mut app, 1, 3, Instant::now()), None);
        // The reply (here: no batch) or a failure frees it.
        app.send_failed();
        type_at(&mut app, "iC", t0);
        assert_eq!(app.notes.text(), "Cx");
    }

    #[test]
    fn abandoned_message_shown() {
        let mut app = on_ideas("an idea");
        lock(&mut app);
        let gone = batch("01HXYZABCDEF", BatchStatus::Abandoned, Some("helper gone"));
        app.set_ideas(None, vec![gone], true);
        assert_eq!(
            app.notice.as_deref(),
            Some("brainstorm ended without finishing — draft unlocked")
        );
        assert_eq!(app.message, None, "news, not an error");
        assert!(app.ideas.is_none());
        // An archive is no such thing.
        let mut app = on_ideas("an idea");
        lock(&mut app);
        let done = batch("01HXYZABCDEF", BatchStatus::Archived, Some("done"));
        app.set_ideas(None, vec![done], true);
        assert_eq!(app.message, None);
    }

    #[test]
    fn history_lists_batches() {
        let mut app = on_ideas("an idea");
        let a = batch("01HAAAAAAAAA", BatchStatus::Archived, Some("did a thing"));
        let b = batch("01HBBBBBBBBB", BatchStatus::Abandoned, Some("cancelled"));
        app.set_ideas(None, vec![a, b], true);
        assert!(app.past.is_none());
        press(&mut app, KeyCode::Char('p'));
        assert!(app.past.is_some());
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(app.past.as_ref().unwrap().selected, 1);
        press(&mut app, KeyCode::Char('k'));
        press(&mut app, KeyCode::Enter);
        assert!(app.past.as_ref().unwrap().open);
        // Esc closes the batch, then the list; the draft is untouched.
        press(&mut app, KeyCode::Esc);
        assert!(!app.past.as_ref().unwrap().open);
        press(&mut app, KeyCode::Esc);
        assert!(app.past.is_none());
        press(&mut app, KeyCode::Char('p'));
        press(&mut app, KeyCode::Char('p'));
        assert!(app.past.is_none());
        assert_eq!(app.notes.text(), "an idea");
        assert_eq!(app.mode, Mode::Normal);
    }
}
