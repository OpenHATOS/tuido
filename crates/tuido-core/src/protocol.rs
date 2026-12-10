//! Wire protocol between `tuido-service` and its clients.
//!
//! Newline-delimited JSON over a Unix socket: one [`Envelope`] per line from
//! the client, one [`Reply`] per line back. After a successful
//! [`Request::Subscribe`] the connection carries [`EventFrame`] lines instead.
//! See `docs/protocol.md`.

use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::model::{
    Activity, Agent, IdeaBatch, ListKey, Resource, ResourceActivity, ResourceHolder, Status, Todo,
    TodoList,
};

/// Bumped whenever a request gains a field or variant a client relies on.
/// A service older than this drops new fields silently (serde ignores
/// unknown fields), so clients refuse it; see `client::ensure_running`.
/// 1: the MVP (no `Version` request). 2: links, url, description, search. 3: notes. 4: agents and claims.
/// 5: shared resources. 6: idea batches.
pub const PROTOCOL_VERSION: u32 = 6;

/// A client request with its correlation id and the acting identity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Envelope {
    pub id: u64,
    pub actor: String,
    pub req: Request,
    /// W3C trace context (`00-<trace>-<span>-<flags>`) of the caller's span.
    /// Optional; a receiver ignores it when absent or malformed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub traceparent: Option<String>,
    /// Registered agent id of the caller; absent for the CLI and TUI (the
    /// user).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Request {
    Ping,
    /// Answered with `Response::Version`. Services before protocol 2 reply
    /// with an error instead.
    Version,
    GetList {
        key: ListKey,
    },
    AddTodo {
        key: ListKey,
        parent_id: Option<String>,
        title: String,
        note: Option<String>,
        #[serde(default)]
        url: Option<String>,
        #[serde(default)]
        description: Option<String>,
        /// Id of an existing todo that will wait on the new one.
        #[serde(default)]
        blocks: Option<String>,
    },
    UpdateTodo {
        key: ListKey,
        id: String,
        title: Option<String>,
        note: Option<String>,
        status: Option<Status>,
        /// Empty string clears it.
        #[serde(default)]
        url: Option<String>,
        /// Empty string clears it.
        #[serde(default)]
        description: Option<String>,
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
    /// Make `id` wait on `blocker_id` (same list).
    AddLink {
        key: ListKey,
        id: String,
        blocker_id: String,
    },
    RemoveLink {
        key: ListKey,
        id: String,
        blocker_id: String,
    },
    /// Full-text search over title, note, description and url.
    Search {
        key: ListKey,
        query: String,
        #[serde(default)]
        all_lists: bool,
        #[serde(default)]
        include_done: bool,
        #[serde(default)]
        limit: Option<u32>,
    },
    /// The list's notes document; answered with `Response::Notes`.
    GetNotes {
        key: ListKey,
    },
    /// Replace the list's notes document (at most 256 KiB).
    SetNotes {
        key: ListKey,
        body: String,
    },
    /// Register (or re-register) the calling agent; answered with
    /// `Response::Ok`.
    RegisterAgent {
        agent_id: String,
        key: ListKey,
        pid: u32,
        host_pid: u32,
        hc_terminal: Option<String>,
        #[serde(default)]
        idea_batch: Option<String>,
    },
    Heartbeat {
        agent_id: String,
    },
    DeregisterAgent {
        agent_id: String,
    },
    /// Agents of the list; `all` includes those that are gone.
    ListAgents {
        key: ListKey,
        #[serde(default)]
        all: bool,
    },
    /// Release the claim on todo `id`.
    Unclaim {
        key: ListKey,
        id: String,
    },
    /// Create or update a shared resource (global, not per list). `None`
    /// keeps the current value; answered with `Response::Resources` (the one).
    DefineResource {
        name: String,
        slots: Option<u32>,
        description: Option<String>,
    },
    /// Remove a resource; user only, refused while held. Answered `Ok`.
    DeleteResource {
        name: String,
    },
    /// Take a slot or queue for one, as the envelope's `agent` (else `user`).
    AcquireResource {
        name: String,
        purpose: Option<String>,
    },
    /// Give back a hold or leave the queue. `holder` (force-release target)
    /// is honoured only from the user (no `agent`). Answered `Ok`.
    ReleaseResource {
        name: String,
        #[serde(default)]
        holder: Option<String>,
    },
    ListResources,
    ResourceActivity {
        limit: Option<u32>,
    },
    /// Send the notes draft to a new brainstorming helper agent started in
    /// `cwd`. `hc_terminal` is the sender's `$HC_TERMINAL_ID`. User only.
    /// Answered with `Response::Ideas`.
    SendIdeas {
        key: ListKey,
        cwd: PathBuf,
        #[serde(default)]
        hc_terminal: Option<String>,
    },
    /// Abandon the list's active batch ("cancelled"); the draft stays.
    /// User only. Answered with `Response::Ideas`.
    CancelIdeas {
        key: ListKey,
    },
    /// The active batch and the most recent finished ones.
    GetIdeas {
        key: ListKey,
        #[serde(default)]
        history: Option<u32>,
    },
    /// The helper agent is done: archive its batch and clear the draft.
    /// Helper only (the batch comes from the caller's agent).
    FinishIdeas {
        summary: String,
    },
}

impl Request {
    /// The variant name, e.g. `"AddTodo"`.
    pub fn kind(&self) -> &'static str {
        match self {
            Request::Ping => "Ping",
            Request::Version => "Version",
            Request::GetList { .. } => "GetList",
            Request::AddTodo { .. } => "AddTodo",
            Request::UpdateTodo { .. } => "UpdateTodo",
            Request::MoveTodo { .. } => "MoveTodo",
            Request::DeleteTodo { .. } => "DeleteTodo",
            Request::GetActivity { .. } => "GetActivity",
            Request::MoveList { .. } => "MoveList",
            Request::Subscribe { .. } => "Subscribe",
            Request::AddLink { .. } => "AddLink",
            Request::RemoveLink { .. } => "RemoveLink",
            Request::Search { .. } => "Search",
            Request::GetNotes { .. } => "GetNotes",
            Request::SetNotes { .. } => "SetNotes",
            Request::RegisterAgent { .. } => "RegisterAgent",
            Request::Heartbeat { .. } => "Heartbeat",
            Request::DeregisterAgent { .. } => "DeregisterAgent",
            Request::ListAgents { .. } => "ListAgents",
            Request::Unclaim { .. } => "Unclaim",
            Request::DefineResource { .. } => "DefineResource",
            Request::DeleteResource { .. } => "DeleteResource",
            Request::AcquireResource { .. } => "AcquireResource",
            Request::ReleaseResource { .. } => "ReleaseResource",
            Request::ListResources => "ListResources",
            Request::ResourceActivity { .. } => "ResourceActivity",
            Request::SendIdeas { .. } => "SendIdeas",
            Request::CancelIdeas { .. } => "CancelIdeas",
            Request::GetIdeas { .. } => "GetIdeas",
            Request::FinishIdeas { .. } => "FinishIdeas",
        }
    }

    /// The list this request addresses (`MoveList`: the source). Resources
    /// are global: `None`.
    pub fn list_key(&self) -> Option<&ListKey> {
        match self {
            Request::GetList { key, .. }
            | Request::AddTodo { key, .. }
            | Request::UpdateTodo { key, .. }
            | Request::MoveTodo { key, .. }
            | Request::DeleteTodo { key, .. }
            | Request::GetActivity { key, .. }
            | Request::Subscribe { key, .. }
            | Request::AddLink { key, .. }
            | Request::RemoveLink { key, .. }
            | Request::Search { key, .. }
            | Request::GetNotes { key, .. }
            | Request::SetNotes { key, .. }
            | Request::RegisterAgent { key, .. }
            | Request::ListAgents { key, .. }
            | Request::Unclaim { key, .. }
            | Request::SendIdeas { key, .. }
            | Request::CancelIdeas { key, .. }
            | Request::GetIdeas { key, .. } => Some(key),
            Request::MoveList { from, .. } => Some(from),
            Request::Ping
            | Request::Version
            | Request::Heartbeat { .. }
            | Request::DeregisterAgent { .. }
            | Request::DefineResource { .. }
            | Request::DeleteResource { .. }
            | Request::AcquireResource { .. }
            | Request::ReleaseResource { .. }
            | Request::ListResources
            | Request::ResourceActivity { .. }
            | Request::FinishIdeas { .. } => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Response {
    Pong,
    Version {
        protocol: u32,
    },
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
    SearchResults {
        hits: Vec<SearchHit>,
    },
    /// `body` is empty and the rest `None` when the list has no notes yet.
    Notes {
        body: String,
        #[serde(default)]
        updated_at: Option<DateTime<Utc>>,
        #[serde(default)]
        updated_by: Option<String>,
    },
    Agents {
        agents: Vec<Agent>,
    },
    /// Answers `RegisterAgent`, `Heartbeat`, `DeregisterAgent`,
    /// `DeleteResource` and `ReleaseResource`.
    Ok,
    /// Every resource (`ListResources`), or the one just defined.
    Resources {
        resources: Vec<Resource>,
    },
    /// `held`, or queued at 1-based `position` behind `held_by`.
    Acquired {
        held: bool,
        position: Option<u32>,
        held_by: Vec<ResourceHolder>,
    },
    /// Newest first.
    ResourceActivity {
        entries: Vec<ResourceActivity>,
    },
    /// The active batch, finished ones (newest first), and whether the
    /// service has `hc` (so Send is possible).
    Ideas {
        active: Option<IdeaBatch>,
        history: Vec<IdeaBatch>,
        hc: bool,
    },
    /// Answers `FinishIdeas`: how many todos the batch added or updated.
    IdeasFinished {
        tasks: u32,
    },
}

/// One search result. `status` is the effective status.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchHit {
    pub key: ListKey,
    pub id: String,
    pub title: String,
    pub status: Status,
    pub snippet: String,
}

/// The answer to one [`Envelope`], matched by `id`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reply {
    pub id: u64,
    #[serde(flatten)]
    pub body: ReplyBody,
    /// Messages for the caller (e.g. nudges); shown to the user or agent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notices: Vec<String>,
}

#[expect(
    clippy::large_enum_variant,
    reason = "short-lived wire messages; boxing would only add noise at every match"
)]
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
    Conflict,
}

impl ErrorCode {
    /// The wire (serde snake_case) name.
    pub fn as_str(self) -> &'static str {
        match self {
            ErrorCode::NotImplemented => "not_implemented",
            ErrorCode::NotFound => "not_found",
            ErrorCode::Invalid => "invalid",
            ErrorCode::AlreadyRunning => "already_running",
            ErrorCode::Internal => "internal",
            ErrorCode::Conflict => "conflict",
        }
    }
}

/// One pushed change on a subscribed connection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventFrame {
    pub event: Event,
}

#[expect(
    clippy::large_enum_variant,
    reason = "short-lived wire messages; boxing would only add noise at every match"
)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Event {
    TodoChanged {
        key: ListKey,
        todo: Todo,
    },
    TodoDeleted {
        key: ListKey,
        id: String,
    },
    ListMoved {
        from: ListKey,
        to: ListKey,
    },
    NotesChanged {
        key: ListKey,
    },
    AgentsChanged {
        key: ListKey,
    },
    /// An idea batch started, finished or was abandoned; refetch with `GetIdeas`.
    IdeasChanged {
        key: ListKey,
    },
    /// A shared resource's holders or queue changed. Resources are global, so
    /// every subscriber gets it.
    ResourcesChanged,
    /// A new service binary was installed; the service is about to restart.
    Restarting,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Status;

    #[test]
    fn restarting_event_wire() {
        let f = EventFrame {
            event: Event::Restarting,
        };
        let s = serde_json::to_string(&f).unwrap();
        assert_eq!(s, r#"{"event":{"type":"Restarting"}}"#);
        assert_eq!(serde_json::from_str::<EventFrame>(&s).unwrap(), f);
    }

    #[test]
    fn ping_envelope_wire() {
        let e = Envelope {
            id: 1,
            actor: "user".into(),
            req: Request::Ping,
            traceparent: None,
            agent: None,
        };
        assert_eq!(
            serde_json::to_string(&e).unwrap(),
            r#"{"id":1,"actor":"user","req":{"type":"Ping"}}"#
        );
    }

    #[test]
    fn envelope_traceparent_roundtrip() {
        let tp = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";
        let e = Envelope {
            id: 1,
            actor: "user".into(),
            req: Request::Ping,
            traceparent: Some(tp.into()),
            agent: None,
        };
        let s = serde_json::to_string(&e).unwrap();
        assert!(s.contains(tp), "{s}");
        assert_eq!(serde_json::from_str::<Envelope>(&s).unwrap(), e);
    }

    #[test]
    fn envelope_without_traceparent_parses() {
        let e: Envelope =
            serde_json::from_str(r#"{"id":1,"actor":"a","req":{"type":"Ping"}}"#).unwrap();
        assert_eq!(e.traceparent, None);
    }

    #[test]
    fn request_kind_and_list_key() {
        let k = key();
        let add = Request::AddTodo {
            key: k.clone(),
            parent_id: None,
            title: "t".into(),
            note: None,
            url: None,
            description: None,
            blocks: None,
        };
        assert_eq!(add.kind(), "AddTodo");
        assert_eq!(add.list_key(), Some(&k));
        let to = ListKey {
            branch: Some("other".into()),
            ..k.clone()
        };
        let mv = Request::MoveList {
            from: k.clone(),
            to,
        };
        assert_eq!(mv.kind(), "MoveList");
        assert_eq!(mv.list_key(), Some(&k));
        assert_eq!(Request::Ping.kind(), "Ping");
        assert_eq!(Request::Ping.list_key(), None);
        assert_eq!(Request::Version.kind(), "Version");
        assert_eq!(Request::Version.list_key(), None);
    }

    #[test]
    fn error_code_as_str_matches_wire() {
        for c in [
            ErrorCode::NotImplemented,
            ErrorCode::NotFound,
            ErrorCode::Invalid,
            ErrorCode::AlreadyRunning,
            ErrorCode::Internal,
            ErrorCode::Conflict,
        ] {
            assert_eq!(
                serde_json::to_string(&c).unwrap(),
                format!("\"{}\"", c.as_str())
            );
        }
    }

    #[test]
    fn error_reply_wire() {
        let r = Reply {
            id: 7,
            body: ReplyBody::Err(ErrorBody {
                code: ErrorCode::NotImplemented,
                message: "x".into(),
            }),
            notices: vec![],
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

    #[test]
    fn envelope_agent_is_optional_on_the_wire() {
        let old = r#"{"id":1,"actor":"user","req":{"type":"Ping"}}"#;
        let env: Envelope = serde_json::from_str(old).unwrap();
        assert_eq!(env.agent, None);
        assert!(!serde_json::to_string(&env).unwrap().contains("agent"));
        let with = Envelope {
            agent: Some("a1".into()),
            ..env
        };
        let s = serde_json::to_string(&with).unwrap();
        assert!(s.contains(r#""agent":"a1""#), "{s}");
        assert_eq!(serde_json::from_str::<Envelope>(&s).unwrap(), with);
    }

    #[test]
    fn reply_notices_default_empty_and_skip() {
        let r: Reply = serde_json::from_str(r#"{"id":1,"ok":{"type":"Pong"}}"#).unwrap();
        assert!(r.notices.is_empty());
        assert!(!serde_json::to_string(&r).unwrap().contains("notices"));
        let r = Reply {
            notices: vec!["tuido: hi".into()],
            ..r
        };
        let s = serde_json::to_string(&r).unwrap();
        assert!(s.contains(r#""notices":["tuido: hi"]"#), "{s}");
        assert_eq!(serde_json::from_str::<Reply>(&s).unwrap(), r);
    }

    #[test]
    fn register_agent_roundtrip() {
        let req = Request::RegisterAgent {
            agent_id: "a".into(),
            key: key(),
            pid: 1,
            host_pid: 2,
            hc_terminal: Some("t".into()),
            idea_batch: None,
        };
        let s = serde_json::to_string(&req).unwrap();
        assert!(s.contains(r#""type":"RegisterAgent""#), "{s}");
        assert_eq!(serde_json::from_str::<Request>(&s).unwrap(), req);
        let minimal = r#"{"type":"RegisterAgent","agent_id":"a","key":{"project":"p","branch":null},"pid":1,"host_pid":2,"hc_terminal":null}"#;
        assert!(matches!(
            serde_json::from_str::<Request>(minimal).unwrap(),
            Request::RegisterAgent {
                idea_batch: None,
                ..
            }
        ));
    }

    #[test]
    fn agent_requests_kind_and_list_key() {
        let k = key();
        let list = Request::ListAgents {
            key: k.clone(),
            all: false,
        };
        assert_eq!(list.kind(), "ListAgents");
        assert_eq!(list.list_key(), Some(&k));
        let un = Request::Unclaim {
            key: k.clone(),
            id: "x".into(),
        };
        assert_eq!(un.kind(), "Unclaim");
        assert_eq!(un.list_key(), Some(&k));
        let reg = Request::RegisterAgent {
            agent_id: "a".into(),
            key: k.clone(),
            pid: 1,
            host_pid: 1,
            hc_terminal: None,
            idea_batch: None,
        };
        assert_eq!(reg.kind(), "RegisterAgent");
        assert_eq!(reg.list_key(), Some(&k));
        let hb = Request::Heartbeat {
            agent_id: "a".into(),
        };
        assert_eq!(hb.kind(), "Heartbeat");
        assert_eq!(hb.list_key(), None);
        let de = Request::DeregisterAgent {
            agent_id: "a".into(),
        };
        assert_eq!(de.kind(), "DeregisterAgent");
        assert_eq!(de.list_key(), None);
        let r: Request =
            serde_json::from_str(r#"{"type":"ListAgents","key":{"project":"p","branch":null}}"#)
                .unwrap();
        assert!(matches!(r, Request::ListAgents { all: false, .. }));
    }

    #[test]
    fn resources_changed_event_wire() {
        let f = EventFrame {
            event: Event::ResourcesChanged,
        };
        let s = serde_json::to_string(&f).unwrap();
        assert_eq!(s, r#"{"event":{"type":"ResourcesChanged"}}"#);
        assert_eq!(serde_json::from_str::<EventFrame>(&s).unwrap(), f);
    }

    #[test]
    fn agents_changed_event_and_response_wire() {
        let f = EventFrame {
            event: Event::AgentsChanged { key: key() },
        };
        let s = serde_json::to_string(&f).unwrap();
        assert!(s.contains(r#""type":"AgentsChanged""#), "{s}");
        assert_eq!(serde_json::from_str::<EventFrame>(&s).unwrap(), f);
        let r = Response::Agents { agents: vec![] };
        let s = serde_json::to_string(&r).unwrap();
        assert_eq!(s, r#"{"type":"Agents","agents":[]}"#);
        assert_eq!(
            serde_json::to_string(&Response::Ok).unwrap(),
            r#"{"type":"Ok"}"#
        );
    }

    #[test]
    fn conflict_code_is_snake_case() {
        assert_eq!(
            serde_json::to_string(&ErrorCode::Conflict).unwrap(),
            "\"conflict\""
        );
        assert_eq!(ErrorCode::Conflict.as_str(), "conflict");
    }

    #[test]
    fn resource_requests_roundtrip_and_have_no_list_key() {
        let reqs = [
            Request::DefineResource {
                name: "pi".into(),
                slots: Some(2),
                description: Some("the Pi".into()),
            },
            Request::DeleteResource { name: "pi".into() },
            Request::AcquireResource {
                name: "pi".into(),
                purpose: Some("smoke tests".into()),
            },
            Request::ReleaseResource {
                name: "pi".into(),
                holder: Some("a1".into()),
            },
            Request::ListResources,
            Request::ResourceActivity { limit: Some(5) },
        ];
        let kinds = [
            "DefineResource",
            "DeleteResource",
            "AcquireResource",
            "ReleaseResource",
            "ListResources",
            "ResourceActivity",
        ];
        for (req, kind) in reqs.iter().zip(kinds) {
            let s = serde_json::to_string(req).unwrap();
            assert!(s.contains(&format!(r#""type":"{kind}""#)), "{s}");
            assert_eq!(&serde_json::from_str::<Request>(&s).unwrap(), req);
            assert_eq!(req.kind(), kind);
            assert_eq!(req.list_key(), None);
        }
        // `holder` may be omitted.
        let r: Request = serde_json::from_str(r#"{"type":"ReleaseResource","name":"pi"}"#).unwrap();
        assert_eq!(
            r,
            Request::ReleaseResource {
                name: "pi".into(),
                holder: None
            }
        );
    }

    #[test]
    fn resource_responses_wire() {
        let a = Response::Acquired {
            held: false,
            position: Some(1),
            held_by: vec![],
        };
        let s = serde_json::to_string(&a).unwrap();
        assert_eq!(
            s,
            r#"{"type":"Acquired","held":false,"position":1,"held_by":[]}"#
        );
        assert_eq!(serde_json::from_str::<Response>(&s).unwrap(), a);
        let r = Response::Resources { resources: vec![] };
        assert_eq!(
            serde_json::to_string(&r).unwrap(),
            r#"{"type":"Resources","resources":[]}"#
        );
        let r = Response::ResourceActivity { entries: vec![] };
        assert_eq!(
            serde_json::to_string(&r).unwrap(),
            r#"{"type":"ResourceActivity","entries":[]}"#
        );
    }

    fn key() -> ListKey {
        ListKey {
            project: "p".into(),
            branch: Some("main".into()),
        }
    }

    #[test]
    fn search_and_link_wire() {
        let e: Envelope = serde_json::from_str(
            r#"{"id":1,"actor":"u","req":{"type":"Search","key":{"project":"p","branch":"main"},"query":"oauth"}}"#,
        )
        .unwrap();
        assert!(matches!(
            e.req,
            Request::Search {
                all_lists: false,
                include_done: false,
                limit: None,
                ..
            }
        ));
        let add_link = Request::AddLink {
            key: key(),
            id: "a".into(),
            blocker_id: "b".into(),
        };
        let json = serde_json::to_value(&add_link).unwrap();
        assert_eq!(json["type"], "AddLink");
        assert_eq!(json["blocker_id"], "b");
        let old: Request = serde_json::from_str(
            r#"{"type":"AddTodo","key":{"project":"p","branch":null},"parent_id":null,"title":"t","note":null}"#,
        )
        .unwrap();
        assert!(matches!(
            old,
            Request::AddTodo {
                blocks: None,
                url: None,
                description: None,
                ..
            }
        ));
    }

    #[test]
    fn notes_wire() {
        let set = Request::SetNotes {
            key: key(),
            body: "x".into(),
        };
        let json = serde_json::to_value(&set).unwrap();
        assert_eq!(json["type"], "SetNotes");
        assert_eq!(json["body"], "x");
        let r: Response = serde_json::from_str(r#"{"type":"Notes","body":""}"#).unwrap();
        assert_eq!(
            r,
            Response::Notes {
                body: String::new(),
                updated_at: None,
                updated_by: None
            }
        );
        let f = EventFrame {
            event: Event::NotesChanged { key: key() },
        };
        let s = serde_json::to_string(&f).unwrap();
        assert!(s.contains(r#""type":"NotesChanged""#));
        assert_eq!(serde_json::from_str::<EventFrame>(&s).unwrap(), f);
    }

    #[test]
    fn idea_requests_wire_and_keys() {
        let send = Request::SendIdeas {
            key: key(),
            cwd: "/w".into(),
            hc_terminal: None,
        };
        let json = serde_json::to_value(&send).unwrap();
        assert_eq!(json["type"], "SendIdeas");
        assert_eq!(json["cwd"], "/w");
        // hc_terminal and history default when absent.
        let r: Request = serde_json::from_str(
            r#"{"type":"SendIdeas","key":{"project":"/r/.git","branch":null},"cwd":"/w"}"#,
        )
        .unwrap();
        assert!(matches!(
            r,
            Request::SendIdeas {
                hc_terminal: None,
                ..
            }
        ));
        let r: Request = serde_json::from_str(
            r#"{"type":"GetIdeas","key":{"project":"/r/.git","branch":null}}"#,
        )
        .unwrap();
        assert!(matches!(r, Request::GetIdeas { history: None, .. }));
        let fin = Request::FinishIdeas {
            summary: "s".into(),
        };
        assert_eq!(fin.kind(), "FinishIdeas");
        assert!(fin.list_key().is_none());
        assert_eq!(send.kind(), "SendIdeas");
        assert!(send.list_key().is_some());
        assert!(Request::CancelIdeas { key: key() }.list_key().is_some());
        assert!(
            Request::GetIdeas {
                key: key(),
                history: Some(3)
            }
            .list_key()
            .is_some()
        );
        let ev = EventFrame {
            event: Event::IdeasChanged { key: key() },
        };
        assert!(
            serde_json::to_string(&ev)
                .unwrap()
                .contains(r#""type":"IdeasChanged""#)
        );
        let r = Response::IdeasFinished { tasks: 2 };
        assert!(serde_json::to_string(&r).unwrap().contains("IdeasFinished"));
        assert_eq!(PROTOCOL_VERSION, 6);
    }
}
