//! The todo data model shared by the service and its clients.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Progress state of a todo. Only `Pending`, `InProgress` and `Done` are
/// stored; `Blocked` is derived (see [`Todo::effective_status`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Pending,
    InProgress,
    Done,
    Blocked,
}

/// Identifies a list: a project (git common dir, or `path:<dir>`) plus a branch.
///
/// `branch` is `None` for `path:` lists outside git. See `context::resolve`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ListKey {
    pub project: String,
    pub branch: Option<String>,
}

/// A todo list, created lazily by the service on first write.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TodoList {
    pub id: String,
    pub key: ListKey,
    pub created_at: DateTime<Utc>,
}

/// One todo item. Nesting is expressed through `parent_id`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Todo {
    pub id: String,
    pub list_id: String,
    pub parent_id: Option<String>,
    pub title: String,
    pub note: Option<String>,
    pub status: Status,
    /// Order among siblings (same `parent_id`), ascending.
    pub position: i64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub created_by: String,
    pub updated_by: String,
    /// Tracker link (an issue or ticket), http(s) only.
    #[serde(default)]
    pub url: Option<String>,
    /// Long-form detail; `note` stays a one-line status.
    #[serde(default)]
    pub description: Option<String>,
    /// Ids of every todo this one waits on, done or not, in link order.
    /// Filled by the service.
    #[serde(default)]
    pub blocked_by: Vec<String>,
    /// The subset of `blocked_by` that is not done yet. Filled by the service.
    #[serde(default)]
    pub waiting_on: Vec<String>,
    /// `Agent::label()` of the agent holding the claim, if any. Filled by the
    /// service.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_by: Option<String>,
}

impl Todo {
    /// `Blocked` while not done and waiting on an open blocker; otherwise the
    /// stored status. Nobody stores `Blocked`.
    pub fn effective_status(&self) -> Status {
        if self.status != Status::Done && !self.waiting_on.is_empty() {
            Status::Blocked
        } else {
            self.status
        }
    }
}

/// A registered agent: one MCP process working on a list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Agent {
    pub id: String,
    pub actor: String,
    pub key: ListKey,
    pub pid: u32,
    pub host_pid: u32,
    pub hc_terminal: Option<String>,
    pub hc_space: Option<String>,
    pub hc_tab: Option<String>,
    pub hc_where: Option<String>,
    pub hc_state: Option<String>,
    pub registered_at: DateTime<Utc>,
    pub last_seen: DateTime<Utc>,
    pub gone_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub idea_batch: Option<String>,
}

impl Agent {
    /// How the agent is shown to people: `hc_where`, else `hc_terminal`,
    /// else `actor`.
    pub fn label(&self) -> String {
        self.hc_where
            .clone()
            .or_else(|| self.hc_terminal.clone())
            .unwrap_or_else(|| self.actor.clone())
    }

    /// `hc_state` as shown to people. The service's `nudged` (a nudge was
    /// typed, the turn hasn't been reported yet) shows as `working`.
    pub fn shown_state(&self) -> Option<&str> {
        match self.hc_state.as_deref() {
            Some("nudged") => Some("working"),
            s => s,
        }
    }
}

/// Todos whose `blocked_by` contains `id`, in input order.
pub fn dependents<'a>(todos: &'a [Todo], id: &str) -> Vec<&'a Todo> {
    todos
        .iter()
        .filter(|t| t.blocked_by.iter().any(|b| b == id))
        .collect()
}

/// An entry in a list's activity log: who changed what, and when.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Activity {
    pub id: String,
    pub list_id: String,
    pub todo_id: Option<String>,
    pub actor: String,
    pub action: String,
    pub summary: String,
    pub at: DateTime<Utc>,
}

/// One holder of (or waiter for) a shared resource. `holder` is an agent id or
/// `user`; `label` is how it is shown (`Agent::label()`, or `you`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResourceHolder {
    pub holder: String,
    pub label: String,
    pub purpose: Option<String>,
    pub since: DateTime<Utc>,
}

/// A global named semaphore: `slots` concurrent holders, FIFO queue behind them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Resource {
    pub name: String,
    pub slots: u32,
    pub description: Option<String>,
    pub holders: Vec<ResourceHolder>,
    pub queue: Vec<ResourceHolder>,
}

/// An entry in the global resource activity log.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResourceActivity {
    pub id: String,
    pub name: String,
    pub actor: String,
    pub action: String,
    pub summary: String,
    pub at: DateTime<Utc>,
}

/// A new time-sortable id (UUIDv7, hyphenated).
pub fn new_id() -> String {
    uuid::Uuid::now_v7().to_string()
}

/// Where a brainstorming batch stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BatchStatus {
    Brainstorming,
    Archived,
    Abandoned,
}

impl BatchStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            BatchStatus::Brainstorming => "brainstorming",
            BatchStatus::Archived => "archived",
            BatchStatus::Abandoned => "abandoned",
        }
    }
}

/// A todo a batch added or updated. `title` is `None` if the todo was deleted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchTodo {
    pub todo_id: String,
    pub title: Option<String>,
    /// `added` or `updated`.
    pub change: String,
}

/// The notes draft sent to a brainstorming helper agent, and what came of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdeaBatch {
    pub id: String,
    pub key: ListKey,
    pub body: String,
    pub status: BatchStatus,
    pub helper_where: Option<String>,
    /// The helper's summary when archived; the abandon reason (e.g.
    /// `cancelled`, `helper gone`) when abandoned.
    pub summary: Option<String>,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    pub todos: Vec<BatchTodo>,
}

/// Fewest characters a suffix or prefix id may have.
pub const MIN_ID_MATCH: usize = 4;

/// How `given` matched a set of todo ids.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdMatch {
    Found(String),
    NoMatch,
    /// More than one todo matches; the count.
    Ambiguous(usize),
}

/// Match `given` against `ids`: exact; else (at least [`MIN_ID_MATCH`]
/// characters after trimming) the one id that ends or starts with it. Two
/// different todos matching, by suffix or by prefix, is ambiguous.
pub fn match_id<'a>(ids: impl IntoIterator<Item = &'a str>, given: &str) -> IdMatch {
    let given = given.trim();
    let mut hits: Vec<&str> = Vec::new();
    for id in ids {
        if id == given {
            return IdMatch::Found(id.to_string());
        }
        if given.chars().count() >= MIN_ID_MATCH && (id.ends_with(given) || id.starts_with(given)) {
            hits.push(id);
        }
    }
    match hits.len() {
        0 => IdMatch::NoMatch,
        1 => IdMatch::Found(hits[0].to_string()),
        n => IdMatch::Ambiguous(n),
    }
}

#[cfg(test)]
mod match_id_tests {
    use super::*;

    #[test]
    fn rules() {
        let ids = ["0001-aaaa1111", "0001-bbbb2222"];
        let m = |g: &str| match_id(ids.iter().copied(), g);
        assert_eq!(m(" 0001-aaaa1111 "), IdMatch::Found(ids[0].into()));
        assert_eq!(m("2222"), IdMatch::Found(ids[1].into()));
        assert_eq!(m("0001-b"), IdMatch::Found(ids[1].into()));
        assert_eq!(m("0001"), IdMatch::Ambiguous(2));
        assert_eq!(m("222"), IdMatch::NoMatch, "too short");
        // Suffix of one, prefix of another: different todos.
        let ids = ["abcd-xxxx", "zzzz-abcd"];
        assert_eq!(match_id(ids.iter().copied(), "abcd"), IdMatch::Ambiguous(2));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD_TODO_JSON: &str = r#"{"id":"a","list_id":"l","parent_id":null,"title":"t","note":null,"status":"pending","position":0,"created_at":"2026-12-09T00:00:00Z","updated_at":"2026-12-09T00:00:00Z","created_by":"u","updated_by":"u"}"#;

    fn sample_todo() -> Todo {
        serde_json::from_str(OLD_TODO_JSON).unwrap()
    }

    fn with_blockers(id: &str, blocked_by: &[&str]) -> Todo {
        Todo {
            id: id.into(),
            blocked_by: blocked_by.iter().map(|s| s.to_string()).collect(),
            ..sample_todo()
        }
    }

    #[test]
    fn effective_status_follows_open_blockers() {
        let mut t = sample_todo();
        assert_eq!(t.effective_status(), Status::Pending);
        t.waiting_on = vec!["b".into()];
        assert_eq!(t.effective_status(), Status::Blocked);
        t.status = Status::InProgress;
        assert_eq!(t.effective_status(), Status::Blocked);
        t.status = Status::Done;
        assert_eq!(t.effective_status(), Status::Done);
    }

    #[test]
    fn dependents_lists_todos_waiting_on_id() {
        let todos = [
            with_blockers("a", &["x"]),
            with_blockers("b", &[]),
            with_blockers("c", &["y", "x"]),
        ];
        let ids: Vec<&str> = dependents(&todos, "x")
            .iter()
            .map(|t| t.id.as_str())
            .collect();
        assert_eq!(ids, ["a", "c"]);
    }

    #[test]
    fn agent_label_prefers_where_then_terminal_then_actor() {
        let now = Utc::now();
        let mut a = Agent {
            id: "a".into(),
            actor: "claude".into(),
            key: ListKey {
                project: "p".into(),
                branch: None,
            },
            pid: 1,
            host_pid: 2,
            hc_terminal: Some("term".into()),
            hc_space: None,
            hc_tab: None,
            hc_where: Some("space/tab".into()),
            hc_state: None,
            registered_at: now,
            last_seen: now,
            gone_at: None,
            idea_batch: None,
        };
        assert_eq!(a.label(), "space/tab");
        a.hc_where = None;
        assert_eq!(a.label(), "term");
        a.hc_terminal = None;
        assert_eq!(a.label(), "claude");
    }

    #[test]
    fn agent_shown_state_counts_nudged_as_working() {
        let now = Utc::now();
        let mut a = Agent {
            id: "a".into(),
            actor: "claude".into(),
            key: ListKey {
                project: "p".into(),
                branch: None,
            },
            pid: 1,
            host_pid: 2,
            hc_terminal: None,
            hc_space: None,
            hc_tab: None,
            hc_where: None,
            hc_state: Some("nudged".into()),
            registered_at: now,
            last_seen: now,
            gone_at: None,
            idea_batch: None,
        };
        assert_eq!(a.shown_state(), Some("working"));
        a.hc_state = Some("idle".into());
        assert_eq!(a.shown_state(), Some("idle"));
        a.hc_state = None;
        assert_eq!(a.shown_state(), None);
    }

    #[test]
    fn todo_claimed_by_defaults_none_and_skips() {
        let t = sample_todo();
        assert_eq!(t.claimed_by, None);
        assert!(!serde_json::to_string(&t).unwrap().contains("claimed_by"));
    }

    #[test]
    fn old_todo_json_parses_with_defaults() {
        let t: Todo = serde_json::from_str(OLD_TODO_JSON).unwrap();
        assert!(t.url.is_none() && t.description.is_none());
        assert!(t.blocked_by.is_empty() && t.waiting_on.is_empty());
    }
}
