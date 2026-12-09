//! The todo data model shared by the service and its clients.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Progress state of a todo.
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

/// A new time-sortable id (UUIDv7, hyphenated).
pub fn new_id() -> String {
    uuid::Uuid::now_v7().to_string()
}
