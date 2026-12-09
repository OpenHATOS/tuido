//! Wire protocol between `tuido-service` and its clients.
//!
//! Newline-delimited JSON over a Unix socket: one [`Envelope`] per line from
//! the client, one [`Reply`] per line back. After a successful
//! [`Request::Subscribe`] the connection carries [`EventFrame`] lines instead.
//! See `docs/protocol.md`.

use serde::{Deserialize, Serialize};

use crate::model::{Activity, ListKey, Status, Todo, TodoList};

/// A client request with its correlation id and the acting identity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Envelope {
    pub id: u64,
    pub actor: String,
    pub req: Request,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Request {
    Ping,
    GetList {
        key: ListKey,
    },
    AddTodo {
        key: ListKey,
        parent_id: Option<String>,
        title: String,
        note: Option<String>,
    },
    UpdateTodo {
        key: ListKey,
        id: String,
        title: Option<String>,
        note: Option<String>,
        status: Option<Status>,
    },
    MoveTodo {
        key: ListKey,
        id: String,
        parent_id: Option<String>,
        position: Option<i64>,
    },
    DeleteTodo {
        key: ListKey,
        id: String,
    },
    GetActivity {
        key: ListKey,
        limit: Option<u32>,
    },
    MoveList {
        from: ListKey,
        to: ListKey,
    },
    Subscribe {
        key: ListKey,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Response {
    Pong,
    /// `list` is `None` when nothing has been written to the key yet.
    List {
        list: Option<TodoList>,
        todos: Vec<Todo>,
    },
    Todo {
        todo: Todo,
    },
    Deleted {
        id: String,
    },
    Activity {
        entries: Vec<Activity>,
    },
    ListMoved,
    Subscribed,
}

/// The answer to one [`Envelope`], matched by `id`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reply {
    pub id: u64,
    #[serde(flatten)]
    pub body: ReplyBody,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ReplyBody {
    #[serde(rename = "ok")]
    Ok(Response),
    #[serde(rename = "err")]
    Err(ErrorBody),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub code: ErrorCode,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    NotImplemented,
    NotFound,
    Invalid,
    AlreadyRunning,
    Internal,
}

/// One pushed change on a subscribed connection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventFrame {
    pub event: Event,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Event {
    TodoChanged { key: ListKey, todo: Todo },
    TodoDeleted { key: ListKey, id: String },
    ListMoved { from: ListKey, to: ListKey },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Status;

    #[test]
    fn ping_envelope_wire() {
        let e = Envelope {
            id: 1,
            actor: "user".into(),
            req: Request::Ping,
        };
        assert_eq!(
            serde_json::to_string(&e).unwrap(),
            r#"{"id":1,"actor":"user","req":{"type":"Ping"}}"#
        );
    }

    #[test]
    fn error_reply_wire() {
        let r = Reply {
            id: 7,
            body: ReplyBody::Err(ErrorBody {
                code: ErrorCode::NotImplemented,
                message: "x".into(),
            }),
        };
        assert_eq!(
            serde_json::to_string(&r).unwrap(),
            r#"{"id":7,"err":{"code":"not_implemented","message":"x"}}"#
        );
    }

    #[test]
    fn ok_reply_roundtrip() {
        let s = r#"{"id":2,"ok":{"type":"Pong"}}"#;
        let r: Reply = serde_json::from_str(s).unwrap();
        assert!(matches!(r.body, ReplyBody::Ok(Response::Pong)));
    }

    #[test]
    fn status_snake_case() {
        assert_eq!(
            serde_json::to_string(&Status::InProgress).unwrap(),
            r#""in_progress""#
        );
    }
}
