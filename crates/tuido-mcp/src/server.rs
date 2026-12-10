//! MCP tools over the tuido service.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use opentelemetry::KeyValue;
use opentelemetry::metrics::Counter;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::tool::ToolCallContext;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ServerCapabilities,
    ServerConfig,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use tracing::Instrument as _;
use tracing::field::Empty;
use tuido_core::client::ensure_running;
use tuido_core::config::Config;
use tuido_core::model::{Agent, ListKey, Resource, ResourceHolder, Status, Todo, dependents};
use tuido_core::paths::Paths;
use tuido_core::protocol::{ErrorBody, ErrorCode, Request, Response, SearchHit};
use tuido_core::tree::{TodoNode, build_tree};

use crate::actor::resolve_actor;

/// The start of the instructions, shared by every agent.
macro_rules! intro {
    () => {
        "tuido is a shared todo list for the git repository and branch this \
server was started in; the user watches it live in a terminal pane, and the next agent on this \
branch reads it to pick up where you left off. Call get_activity and list_todos when you start or \
resume work. Break work into todos (nest sub-steps with parent_id). "
    };
}

/// What follows the start/finish rules, shared by every agent.
macro_rules! middle {
    () => {
        "When you can't proceed, add a todo describing what would unblock it, with blocks set to \
the stuck todo's id; blocked status comes only from these links, and a blocked todo can't be \
started. Put a todo's detail in description and keep note to one line. Use search_todos before \
adding a todo that may already exist. Keep the list current; it is how progress is reported. The \
user's draft ideas live in get_notes (read-only for you); a brainstorming agent turns them into \
tasks, so don't act on them directly unless the user asks. "
    };
}

const INSTRUCTIONS: &str = concat!(
    intro!(),
    "Mark a todo in_progress before you start it and done as soon as it is finished. ",
    middle!(),
    "Starting a todo (in_progress) claims it for you until you finish it or set it back to \
pending; other agents can't change a todo you've claimed. Lines starting 'tuido:' at the end of a \
reply are notices for you. Before using shared hardware or another exclusive resource, \
acquire_resource it; if queued, do other work until a 'tuido:' notice says it's yours. Release it \
as soon as you're done."
);

/// A brainstorming helper (`TUIDO_IDEA_BATCH`) plans: no start/finish, claim
/// or resource sentences.
const HELPER_INSTRUCTIONS: &str = concat!(
    "You were started to brainstorm the user's ideas (read them with get_notes) into tasks on \
this branch, interactively with the user in this terminal. Add and update todos; don't start or \
finish any, and don't change todos another agent has claimed. Call finish_ideas with a one-line \
summary when the user is satisfied. ",
    intro!(),
    middle!(),
    "Lines starting 'tuido:' at the end of a reply are notices for you."
);

/// Status values accepted by the tools.
#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StatusArg {
    Pending,
    InProgress,
    Done,
}

impl From<StatusArg> for Status {
    fn from(s: StatusArg) -> Status {
        match s {
            StatusArg::Pending => Status::Pending,
            StatusArg::InProgress => Status::InProgress,
            StatusArg::Done => Status::Done,
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListArgs {
    /// Another branch of this repository to read instead of the current one.
    pub branch: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AddArgs {
    /// Short description of the work item.
    pub title: String,
    /// Id of the todo to nest this one under; omit for a top-level todo.
    pub parent_id: Option<String>,
    /// One-line status note.
    pub note: Option<String>,
    /// Long-form detail: what this is and how to do it.
    pub description: Option<String>,
    /// Tracker link (issue or ticket), http(s).
    pub url: Option<String>,
    /// Id of an existing todo that must wait for this new one. Use this when you are stuck:
    /// describe what would unblock the stuck todo as the new todo.
    pub blocks: Option<String>,
    /// Another branch of this repository to write to instead of the current one.
    pub branch: Option<String>,
    /// Name to record in the activity log instead of the default for this session.
    pub actor: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct UpdateArgs {
    /// Id of the todo to change.
    pub id: String,
    /// New title.
    pub title: Option<String>,
    /// New note; an empty string clears it.
    pub note: Option<String>,
    /// New status (pending, in_progress, done). Blocked can't be set.
    pub status: Option<StatusArg>,
    /// New description; an empty string clears it.
    pub description: Option<String>,
    /// New tracker url; an empty string clears it.
    pub url: Option<String>,
    /// Another branch of this repository instead of the current one.
    pub branch: Option<String>,
    /// Name to record in the activity log instead of the default for this session.
    pub actor: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct MoveArgs {
    /// Id of the todo to move.
    pub id: String,
    /// New parent id; omit to move to the top level.
    pub parent_id: Option<String>,
    /// Zero-based position among the new siblings; omit to append.
    pub position: Option<i64>,
    /// Another branch of this repository instead of the current one.
    pub branch: Option<String>,
    /// Name to record in the activity log instead of the default for this session.
    pub actor: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DeleteArgs {
    /// Id of the todo to delete. Its children are deleted too.
    pub id: String,
    /// Another branch of this repository instead of the current one.
    pub branch: Option<String>,
    /// Name to record in the activity log instead of the default for this session.
    pub actor: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ActivityArgs {
    /// Maximum entries to return, newest first (default 20).
    pub limit: Option<u32>,
    /// Another branch of this repository instead of the current one.
    pub branch: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BlockerArgs {
    /// Id of the todo that waits.
    pub id: String,
    /// Id of the todo it waits on.
    pub blocker_id: String,
    /// Another branch of this repository instead of the current one.
    pub branch: Option<String>,
    /// Name to record in the activity log instead of the default for this session.
    pub actor: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GetArgs {
    /// Id of the todo.
    pub id: String,
    /// Another branch of this repository instead of the current one.
    pub branch: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct NotesArgs {
    /// Another branch of this repository instead of the current one.
    pub branch: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SearchArgs {
    /// Words to find; each matches as a prefix, all are required.
    pub query: String,
    /// Search every list on this machine, not just this branch's.
    pub all_lists: Option<bool>,
    /// Include done todos.
    pub include_done: Option<bool>,
    /// Maximum hits (default 20, at most 100).
    pub limit: Option<u32>,
    /// Another branch of this repository instead of the current one.
    pub branch: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AgentsArgs {
    /// Include agents that are gone.
    pub all: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ResourceListArgs {}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DefineResourceArgs {
    /// Resource name: lowercase letters, digits, '.', '_' or '-', at most 64.
    pub name: String,
    /// How many can hold it at once (1 to 64; default 1, or unchanged).
    pub slots: Option<u32>,
    /// What it is; an empty string clears it.
    pub description: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AcquireResourceArgs {
    /// Name of the resource.
    pub name: String,
    /// What you need it for, shown to others waiting.
    pub purpose: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FinishIdeasArgs {
    /// One line on what you planned.
    pub summary: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReleaseResourceArgs {
    /// Name of the resource.
    pub name: String,
}

#[derive(Clone)]
pub struct TuidoMcp {
    key: ListKey,
    paths: Paths,
    config: Config,
    proc_id: String,
    /// Whether the service has been told about this agent; shared with the
    /// heartbeat loop.
    registered: Arc<AtomicBool>,
    /// The default actor the tool path last resolved from the client's info;
    /// lifecycle requests reuse it so the stored actor doesn't flip.
    actor_seen: Arc<Mutex<Option<String>>>,
    /// Signalled once `initialize` has delivered the client's name.
    client_known: Arc<tokio::sync::Notify>,
    tool_router: ToolRouter<Self>,
    /// Started to brainstorm ideas (`TUIDO_IDEA_BATCH`): gets `finish_ideas`
    /// and the helper preamble.
    helper: bool,
    /// `tuido.mcp.tool_calls{tool, outcome}`; a no-op unless `[otel]` is on.
    tool_calls: Counter<u64>,
}

impl TuidoMcp {
    pub fn new(key: ListKey, paths: Paths, config: Config, proc_id: String) -> TuidoMcp {
        TuidoMcp {
            key,
            paths,
            config,
            proc_id,
            registered: Arc::new(AtomicBool::new(false)),
            actor_seen: Arc::new(Mutex::new(None)),
            client_known: Arc::new(tokio::sync::Notify::new()),
            // `finish_ideas` is routed only for a helper (see `as_helper`), so
            // listing, calling and telemetry all follow the router.
            tool_router: {
                let mut r = Self::tool_router();
                r.remove_route("finish_ideas");
                r
            },
            helper: false,
            tool_calls: opentelemetry::global::meter("tuido-mcp")
                .u64_counter("tuido.mcp.tool_calls")
                .with_description("MCP tool calls, by tool and outcome")
                .build(),
        }
    }

    /// Make this a brainstorming helper: list and allow `finish_ideas` and
    /// add the helper preamble to the instructions.
    pub fn as_helper(mut self) -> TuidoMcp {
        self.tool_router = Self::tool_router();
        self.helper = true;
        self
    }

    pub fn proc_id(&self) -> &str {
        &self.proc_id
    }

    pub fn list_key(&self) -> &ListKey {
        &self.key
    }

    pub fn registered(&self) -> bool {
        self.registered.load(Ordering::Relaxed)
    }

    pub fn set_registered(&self, v: bool) {
        self.registered.store(v, Ordering::Relaxed);
    }

    pub fn paths(&self) -> &Paths {
        &self.paths
    }

    fn env_actor(&self) -> Option<String> {
        self.config
            .mcp
            .actor_env
            .as_ref()
            .and_then(|v| std::env::var(v).ok())
    }

    /// The actor string for lifecycle requests: what the tool path last
    /// resolved, else (no client info yet) `agent:<id>`.
    pub fn agent_actor(&self) -> String {
        let seen = self.actor_seen.lock().ok().and_then(|g| g.clone());
        seen.unwrap_or_else(|| resolve_actor(None, self.env_actor(), None, &self.proc_id))
    }

    /// Remember the default actor for this client (never a per-call override).
    /// If the service was told a different one, register again.
    fn remember_actor(&self, client: Option<&str>) {
        let a = resolve_actor(None, self.env_actor(), client, &self.proc_id);
        if let Ok(mut g) = self.actor_seen.lock() {
            if g.as_deref() != Some(a.as_str()) {
                self.set_registered(false);
            }
            *g = Some(a);
        }
    }

    fn note_actor(&self, ctx: &RequestContext<RoleServer>) {
        let client = ctx.peer.peer_info().map(|i| i.client_info.name.clone());
        self.remember_actor(client.as_deref());
    }

    /// Wait (up to `limit`) until `initialize` has told us who the client is,
    /// so the first registration carries its name rather than `agent:`.
    pub async fn wait_for_client(&self, limit: std::time::Duration) {
        let known = || self.actor_seen.lock().is_ok_and(|g| g.is_some());
        if !known() {
            let _ = tokio::time::timeout(limit, self.client_known.notified()).await;
        }
    }

    fn key_for(&self, branch: Option<String>) -> ListKey {
        match branch.filter(|b| !b.trim().is_empty()) {
            Some(b) => ListKey {
                project: self.key.project.clone(),
                branch: Some(b),
            },
            None => self.key.clone(),
        }
    }

    fn actor(&self, arg: Option<&str>, ctx: &RequestContext<RoleServer>) -> String {
        let client = ctx.peer.peer_info().map(|i| i.client_info.name.clone());
        resolve_actor(arg, self.env_actor(), client.as_deref(), &self.proc_id)
    }

    /// Send one request, connecting (and starting the service) on demand.
    /// Failures become tool-level errors so the agent sees them as text.
    async fn send(&self, actor: &str, req: Request) -> CallToolResult {
        let r = self.call(actor, req).await;
        finish(r, render)
    }

    /// One request as this agent; the reply's notices come back with it. If
    /// the service doesn't know this agent (it restarted), register again and
    /// retry once.
    async fn call(&self, actor: &str, req: Request) -> tuido_core::Result<(Response, Vec<String>)> {
        let mut client = ensure_running(&self.paths, &self.config).await?;
        if !self.registered() {
            // The service may have just been started by this call; don't
            // wait for the next heartbeat to become known to it.
            self.register_on(&mut client).await;
        }
        match client
            .call_as(actor, Some(&self.proc_id), req.clone())
            .await
        {
            Err(tuido_core::Error::Service(e)) if is_unknown_agent(&e) => {
                self.set_registered(false);
                self.register_on(&mut client).await;
                client.call_as(actor, Some(&self.proc_id), req).await
            }
            other => other,
        }
    }

    /// Best effort: a failure is logged and the tool call goes on.
    async fn register_on(&self, client: &mut tuido_core::client::ServiceClient) {
        let reg = crate::lifecycle::registration(self);
        match client
            .call_as(&self.agent_actor(), Some(&self.proc_id), reg)
            .await
        {
            Ok(_) => self.set_registered(true),
            Err(e) => tracing::debug!(error = %e, "agent registration failed"),
        }
    }
}

/// The service's `NotFound("agent")`. Exact: other not-found messages can
/// name an agent label (`agent:3f2a neither holds nor waits for …`).
fn is_unknown_agent(e: &ErrorBody) -> bool {
    e.code == ErrorCode::NotFound && e.message == "not found: agent"
}

/// Turn a call outcome into a tool result with the notices footer; an error
/// becomes a tool-level error.
fn finish<T>(
    r: tuido_core::Result<(T, Vec<String>)>,
    render: impl FnOnce(T) -> CallToolResult,
) -> CallToolResult {
    let (result, notices) = match r {
        Ok((v, n)) => (render(v), n),
        Err(e) => (error(e.to_string()), Vec::new()),
    };
    with_footer(result, &notices)
}

/// `"error"` for a protocol error or a tool-level error result, else `"ok"`.
fn tool_outcome(r: &Result<CallToolResponse, ErrorData>) -> &'static str {
    match r {
        Ok(CallToolResponse::Complete(res)) if res.is_error != Some(true) => "ok",
        Ok(CallToolResponse::Complete(_)) | Err(_) => "error",
        Ok(_) => "ok",
    }
}

const NOTICE_PREFIX: &str = "tuido: ";

/// Notices joined with " · ", keeping only the first `tuido: ` prefix.
pub fn footer(notices: &[String]) -> Option<String> {
    let mut parts = notices.iter().map(|n| n.trim()).filter(|n| !n.is_empty());
    let first = parts.next()?;
    let mut out = first.to_string();
    for n in parts {
        out.push_str(" · ");
        out.push_str(n.strip_prefix(NOTICE_PREFIX).unwrap_or(n));
    }
    Some(out)
}

fn with_footer(mut result: CallToolResult, notices: &[String]) -> CallToolResult {
    if let Some(f) = footer(notices) {
        result.content.push(ContentBlock::text(f));
    }
    result
}

fn render_agents(agents: &[Agent], me: &str) -> serde_json::Value {
    let rows: Vec<_> = agents
        .iter()
        .map(|a| {
            serde_json::json!({
                "agent": a.label(),
                "actor": a.actor,
                "state": a.shown_state(),
                "you": a.id == me,
            })
        })
        .collect();
    serde_json::Value::Array(rows)
}

/// `12s`, `4m`, `2h`, `3d`.
fn age(since: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let s = (now - since).num_seconds().max(0);
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        3600..86400 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86400),
    }
}

/// `tuido / 3: running smoke tests (4m)`; without a purpose `tuido / 3 (4m)`.
/// The user's hold shows as `user`: the service labels it `you` (for the
/// CLI/TUI), which an agent would read as itself.
fn holder_line(h: &ResourceHolder, now: DateTime<Utc>) -> String {
    let who = if h.holder == "user" { "user" } else { &h.label };
    match &h.purpose {
        Some(p) => format!("{who}: {p} ({})", age(h.since, now)),
        None => format!("{who} ({})", age(h.since, now)),
    }
}

fn render_resource(r: &Resource, now: DateTime<Utc>) -> serde_json::Value {
    let lines =
        |hs: &[ResourceHolder]| -> Vec<String> { hs.iter().map(|h| holder_line(h, now)).collect() };
    let mut v = serde_json::json!({
        "name": r.name,
        "slots": r.slots,
        "held_by": lines(&r.holders),
        "queue": lines(&r.queue),
    });
    if let Some(d) = &r.description {
        v["description"] = d.clone().into();
    }
    v
}

const QUEUED_HINT: &str = "you'll get a 'tuido:' notice when it's yours";

fn render_acquired(
    held: bool,
    position: Option<u32>,
    held_by: &[ResourceHolder],
) -> CallToolResult {
    if held {
        return json(serde_json::json!({ "held": true }));
    }
    let now = Utc::now();
    let held_by: Vec<String> = held_by.iter().map(|h| holder_line(h, now)).collect();
    let mut r = json(serde_json::json!({ "queued": position, "held_by": held_by }));
    r.content.push(ContentBlock::text(QUEUED_HINT));
    r
}

fn error(msg: String) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(msg)])
}

fn json(v: serde_json::Value) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(v.to_string())])
}

/// `"<repo> @ <branch>"` for hits outside the current list.
fn list_label(key: &ListKey) -> String {
    match &key.branch {
        Some(b) => format!("{} @ {b}", key.display_name()),
        None => key.display_name(),
    }
}

fn render_hits(hits: &[SearchHit], current: &ListKey) -> serde_json::Value {
    let hits: Vec<_> = hits
        .iter()
        .map(|h| {
            let mut v = serde_json::json!({
                "id": h.id,
                "title": h.title,
                "status": h.status,
                "snippet": h.snippet,
            });
            if &h.key != current {
                v["list"] = list_label(&h.key).into();
            }
            v
        })
        .collect();
    serde_json::json!({ "hits": hits })
}

/// Everything about one todo, with the titles of what it waits on and what
/// waits on it. `None` if `id` isn't in `todos`.
fn todo_detail(todos: &[Todo], id: &str) -> Option<serde_json::Value> {
    let t = todos.iter().find(|t| t.id == id)?;
    let brief = |o: &Todo| serde_json::json!({ "id": o.id, "title": o.title, "status": o.effective_status() });
    let mut v = compact_todo(t);
    if let Some(map) = v.as_object_mut() {
        map.remove("has_description");
    }
    v["description"] = t.description.clone().into();
    v["note"] = t.note.clone().into();
    v["url"] = t.url.clone().into();
    v["created_by"] = t.created_by.clone().into();
    v["created_at"] = t.created_at.to_rfc3339().into();
    v["updated_at"] = t.updated_at.to_rfc3339().into();
    v["waits_on"] = t
        .blocked_by
        .iter()
        .filter_map(|b| todos.iter().find(|o| &o.id == b))
        .map(brief)
        .collect::<Vec<_>>()
        .into();
    v["blocks"] = dependents(todos, id)
        .into_iter()
        .map(brief)
        .collect::<Vec<_>>()
        .into();
    Some(v)
}

impl TuidoMcp {}

fn render(resp: Response) -> CallToolResult {
    let value = match resp {
        Response::List { todos, .. } => {
            let nodes: Vec<_> = build_tree(todos).iter().map(compact).collect();
            serde_json::json!({ "todos": nodes })
        }
        Response::Todo { todo } => serde_json::json!({ "todo": compact_todo(&todo) }),
        Response::Deleted { id } => serde_json::json!({ "deleted": id }),
        Response::Activity { entries } => serde_json::json!({ "activity": entries }),
        other => serde_json::json!({ "result": format!("{other:?}") }),
    };
    json(value)
}

/// The agent-facing shape of a todo: only what an agent acts on. `status` is
/// effective; the description is flagged, not included (see `get_todo`).
fn compact_todo(t: &Todo) -> serde_json::Value {
    let mut v = serde_json::json!({
        "id": t.id,
        "title": t.title,
        "status": t.effective_status(),
        "updated_by": t.updated_by,
    });
    if let Some(n) = &t.note {
        v["note"] = n.clone().into();
    }
    if let Some(u) = &t.url {
        v["url"] = u.clone().into();
    }
    if !t.waiting_on.is_empty() {
        v["waiting_on"] = t.waiting_on.clone().into();
    }
    if !t.blocked_by.is_empty() {
        v["blocked_by"] = t.blocked_by.clone().into();
    }
    if t.description.is_some() {
        v["has_description"] = true.into();
    }
    if let Some(c) = &t.claimed_by {
        v["claimed_by"] = c.clone().into();
    }
    v
}

/// A tree node: `compact_todo` plus children.
fn compact(node: &TodoNode) -> serde_json::Value {
    let mut v = compact_todo(&node.todo);
    if !node.children.is_empty() {
        v["children"] = node.children.iter().map(compact).collect::<Vec<_>>().into();
    }
    v
}

#[tool_router]
impl TuidoMcp {
    #[tool(
        description = "List the todo tree for the current repository and branch. Each todo has id, title, status (pending|in_progress|done|blocked), note, children, and when set url, waiting_on (ids of open blockers), blocked_by (all blocker ids) and has_description. Use get_todo for the full description."
    )]
    async fn list_todos(
        &self,
        Parameters(a): Parameters<ListArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(self
            .send(
                "reader",
                Request::GetList {
                    key: self.key_for(a.branch),
                },
            )
            .await)
    }

    #[tool(
        description = "Add a todo, optionally nested under parent_id. Set blocks to make an existing todo wait on the new one. Returns the created todo with its id."
    )]
    async fn add_todo(
        &self,
        Parameters(a): Parameters<AddArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = self.actor(a.actor.as_deref(), &ctx);
        let req = Request::AddTodo {
            key: self.key_for(a.branch),
            parent_id: a.parent_id,
            title: a.title,
            note: a.note,
            url: a.url,
            description: a.description,
            blocks: a.blocks,
        };
        Ok(self.send(&actor, req).await)
    }

    #[tool(
        description = "Change a todo's title, note, description, url or status. Mark in_progress when starting and done when finished. You can't set blocked; add a blocker instead. Starting or finishing a todo that has open blockers fails with `blocked by: <titles>; finish or remove those first`."
    )]
    async fn update_todo(
        &self,
        Parameters(a): Parameters<UpdateArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = self.actor(a.actor.as_deref(), &ctx);
        let req = Request::UpdateTodo {
            key: self.key_for(a.branch),
            id: a.id,
            title: a.title,
            note: a.note,
            status: a.status.map(Into::into),
            url: a.url,
            description: a.description,
        };
        Ok(self.send(&actor, req).await)
    }

    #[tool(
        description = "Move a todo under a new parent (omit parent_id for top level) and/or to a position among its siblings."
    )]
    async fn move_todo(
        &self,
        Parameters(a): Parameters<MoveArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = self.actor(a.actor.as_deref(), &ctx);
        let req = Request::MoveTodo {
            key: self.key_for(a.branch),
            id: a.id,
            parent_id: a.parent_id,
            position: a.position,
        };
        Ok(self.send(&actor, req).await)
    }

    #[tool(description = "Delete a todo and all of its children.")]
    async fn delete_todo(
        &self,
        Parameters(a): Parameters<DeleteArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = self.actor(a.actor.as_deref(), &ctx);
        Ok(self
            .send(
                &actor,
                Request::DeleteTodo {
                    key: self.key_for(a.branch),
                    id: a.id,
                },
            )
            .await)
    }

    #[tool(
        description = "Recent changes to this list, newest first: who did what and when. Read this when picking up work from another session."
    )]
    async fn get_activity(
        &self,
        Parameters(a): Parameters<ActivityArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(self
            .send(
                "reader",
                Request::GetActivity {
                    key: self.key_for(a.branch),
                    limit: a.limit,
                },
            )
            .await)
    }

    #[tool(
        description = "Make todo id wait on blocker_id (same list). Blocked status comes only from these links. Refused if it would create a loop or id is done (set it back to pending first)."
    )]
    async fn add_blocker(
        &self,
        Parameters(a): Parameters<BlockerArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = self.actor(a.actor.as_deref(), &ctx);
        let req = Request::AddLink {
            key: self.key_for(a.branch),
            id: a.id,
            blocker_id: a.blocker_id,
        };
        Ok(self.send(&actor, req).await)
    }

    #[tool(description = "Stop todo id waiting on blocker_id.")]
    async fn remove_blocker(
        &self,
        Parameters(a): Parameters<BlockerArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = self.actor(a.actor.as_deref(), &ctx);
        let req = Request::RemoveLink {
            key: self.key_for(a.branch),
            id: a.id,
            blocker_id: a.blocker_id,
        };
        Ok(self.send(&actor, req).await)
    }

    #[tool(
        description = "Everything about one todo: description, note, url, timestamps, and the titles of what it waits on (waits_on) and what waits on it (blocks)."
    )]
    async fn get_todo(
        &self,
        Parameters(a): Parameters<GetArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let key = self.key_for(a.branch);
        let r = self.call("reader", Request::GetList { key }).await;
        Ok(finish(r, |resp| match resp {
            Response::List { todos, .. } => {
                match tuido_core::model::match_id(todos.iter().map(|t| t.id.as_str()), &a.id) {
                    tuido_core::model::IdMatch::Found(id) => match todo_detail(&todos, &id) {
                        Some(v) => json(serde_json::json!({ "todo": v })),
                        None => error(format!("no todo {} in this list", a.id)),
                    },
                    tuido_core::model::IdMatch::NoMatch => {
                        error(format!("no todo {} in this list", a.id))
                    }
                    tuido_core::model::IdMatch::Ambiguous(n) => {
                        error(format!("ambiguous id {:?}: {n} todos match", a.id))
                    }
                }
            }
            other => error(format!("unexpected reply: {other:?}")),
        }))
    }

    #[tool(
        description = "The user's draft ideas for this branch. A brainstorming agent turns them into tasks; don't act on them directly unless the user asks."
    )]
    async fn get_notes(
        &self,
        Parameters(a): Parameters<NotesArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let key = self.key_for(a.branch);
        let r = self.call("reader", Request::GetNotes { key }).await;
        Ok(finish(r, |resp| match resp {
            Response::Notes {
                body, updated_at, ..
            } => json(serde_json::json!({
                "body": body,
                "updated_at": updated_at.map(|t| t.to_rfc3339()),
            })),
            other => error(format!("unexpected reply: {other:?}")),
        }))
    }

    #[tool(
        description = "Full-text search over todo titles, notes, descriptions and urls. Each word matches as a prefix; all words are required. Open todos in this list by default; set all_lists or include_done to widen it."
    )]
    async fn search_todos(
        &self,
        Parameters(a): Parameters<SearchArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let key = self.key_for(a.branch);
        let req = Request::Search {
            key: key.clone(),
            query: a.query,
            all_lists: a.all_lists.unwrap_or(false),
            include_done: a.include_done.unwrap_or(false),
            limit: a.limit,
        };
        let r = self.call("reader", req).await;
        Ok(finish(r, |resp| match resp {
            Response::SearchResults { hits } => json(render_hits(&hits, &key)),
            other => render(other),
        }))
    }

    #[tool(
        description = "Agents working in this list: agent (where it runs), actor, state (hc state, if known) and you (true for this session). Gone agents are hidden unless all is true."
    )]
    async fn list_agents(
        &self,
        Parameters(a): Parameters<AgentsArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let req = Request::ListAgents {
            key: self.key.clone(),
            all: a.all.unwrap_or(false),
        };
        let r = self.call("reader", req).await;
        Ok(finish(r, |resp| match resp {
            Response::Agents { agents } => json(render_agents(&agents, &self.proc_id)),
            other => error(format!("unexpected reply: {other:?}")),
        }))
    }

    #[tool(
        description = "Shared resources (global, across repositories): name, slots, description, held_by and queue (each 'who: purpose (for how long)')."
    )]
    async fn list_resources(
        &self,
        Parameters(_): Parameters<ResourceListArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let r = self.call("reader", Request::ListResources).await;
        Ok(finish(r, |resp| match resp {
            Response::Resources { resources } => {
                let now = Utc::now();
                let rs: Vec<_> = resources.iter().map(|r| render_resource(r, now)).collect();
                json(serde_json::json!({ "resources": rs }))
            }
            other => error(format!("unexpected reply: {other:?}")),
        }))
    }

    #[tool(
        description = "Define a shared resource (hardware, a test device, anything only so many may use at once), or change an existing one's slots or description."
    )]
    async fn define_resource(
        &self,
        Parameters(a): Parameters<DefineResourceArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = self.actor(None, &ctx);
        let req = Request::DefineResource {
            name: a.name,
            slots: a.slots,
            description: a.description,
        };
        let r = self.call(&actor, req).await;
        Ok(finish(r, |resp| match resp {
            Response::Resources { resources } => {
                let now = Utc::now();
                match resources.first() {
                    Some(r) => json(serde_json::json!({ "resource": render_resource(r, now) })),
                    None => error("no resource in reply".into()),
                }
            }
            other => error(format!("unexpected reply: {other:?}")),
        }))
    }

    #[tool(
        description = "Acquire a shared resource before using it. Returns held, or queued with your position and who holds it; when queued, do other work: a 'tuido:' notice tells you when it's yours. Release it as soon as you're done."
    )]
    async fn acquire_resource(
        &self,
        Parameters(a): Parameters<AcquireResourceArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = self.actor(None, &ctx);
        let req = Request::AcquireResource {
            name: a.name,
            purpose: a.purpose,
        };
        let r = self.call(&actor, req).await;
        Ok(finish(r, |resp| match resp {
            Response::Acquired {
                held,
                position,
                held_by,
            } => render_acquired(held, position, &held_by),
            other => error(format!("unexpected reply: {other:?}")),
        }))
    }

    #[tool(
        description = "Brainstorming agents only: you're done planning. Archives the user's ideas and tells one idle agent about the new tasks. Pass a one-line summary."
    )]
    async fn finish_ideas(
        &self,
        Parameters(a): Parameters<FinishIdeasArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = self.actor(None, &ctx);
        let r = self
            .call(&actor, Request::FinishIdeas { summary: a.summary })
            .await;
        Ok(finish(r, |resp| match resp {
            Response::IdeasFinished { tasks } => json(serde_json::json!({ "tasks": tasks })),
            other => error(format!("unexpected reply: {other:?}")),
        }))
    }

    #[tool(
        description = "Release a shared resource you hold (the next in line gets it), or leave its queue."
    )]
    async fn release_resource(
        &self,
        Parameters(a): Parameters<ReleaseResourceArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = self.actor(None, &ctx);
        let name = a.name;
        let req = Request::ReleaseResource {
            name: name.clone(),
            holder: None,
        };
        let r = self.call(&actor, req).await;
        Ok(finish(r, |resp| match resp {
            Response::Ok => json(serde_json::json!({ "released": name })),
            other => error(format!("unexpected reply: {other:?}")),
        }))
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for TuidoMcp {
    fn get_info(&self) -> ServerConfig {
        let text = if self.helper {
            HELPER_INSTRUCTIONS
        } else {
            INSTRUCTIONS
        };
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_instructions(text)
    }

    /// Records the client's name (for the actor of lifecycle requests) as
    /// soon as it is known, then answers as the default does: mirrors
    /// rmcp's `ServerHandler::initialize` (set the peer info, then negotiate
    /// the protocol version).
    async fn initialize(
        &self,
        request: rmcp::model::InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::InitializeResult, ErrorData> {
        context.peer.set_peer_info(request.clone());
        self.remember_actor(Some(&request.client_info.name));
        self.client_known.notify_one();
        self.negotiate_initialize(&request)
    }

    /// Runs the tool inside a `tool_call` span (so `ServiceClient` propagates
    /// its traceparent) and counts it. Only the tool name and outcome are
    /// recorded: never the arguments or any result text.
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        // Names the router doesn't know collapse to one value, so a client
        // can't create unbounded span names or metric series.
        let name = if self.tool_router.has_route(&request.name) {
            request.name.to_string()
        } else {
            "unknown".to_string()
        };
        let span = tracing::info_span!(
            "tool_call",
            otel.name = %name,
            tool = %name,
            outcome = Empty,
        );
        self.note_actor(&context);
        let tcc = ToolCallContext::new(self, request, context);
        let result = self.tool_router.call(tcc).instrument(span.clone()).await;
        let outcome = tool_outcome(&result);
        span.record("outcome", outcome);
        self.tool_calls.add(
            1,
            &[
                KeyValue::new("tool", name),
                KeyValue::new("outcome", outcome),
            ],
        );
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tuido_core::model::Todo;

    #[test]
    fn footer_joins_notices() {
        assert_eq!(footer(&[]), None);
        assert_eq!(
            footer(&["tuido: one".into()]).as_deref(),
            Some("tuido: one")
        );
        assert_eq!(
            footer(&["tuido: one".into(), "tuido: two".into(), "other".into()]).as_deref(),
            Some("tuido: one · two · other")
        );
    }

    fn todo(id: &str, parent: Option<&str>) -> Todo {
        Todo {
            id: id.into(),
            list_id: "l".into(),
            parent_id: parent.map(Into::into),
            title: format!("t-{id}"),
            note: None,
            status: Status::InProgress,
            position: 0,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            created_by: "a".into(),
            updated_by: "b".into(),
            url: None,
            description: None,
            blocked_by: Vec::new(),
            waiting_on: Vec::new(),
            claimed_by: None,
        }
    }

    fn holder(label: &str, purpose: Option<&str>, mins: i64) -> ResourceHolder {
        ResourceHolder {
            holder: format!("id-{label}"),
            label: label.into(),
            purpose: purpose.map(Into::into),
            since: Utc::now() - chrono::Duration::minutes(mins),
        }
    }

    #[test]
    fn holder_line_has_label_purpose_and_age() {
        let h = holder("tuido / 3", Some("running smoke tests"), 4);
        let now = h.since + chrono::Duration::minutes(4);
        assert_eq!(holder_line(&h, now), "tuido / 3: running smoke tests (4m)");
        let h = holder("you", None, 0);
        assert_eq!(holder_line(&h, h.since), "you (0s)");
    }

    #[test]
    fn user_hold_shows_as_user_not_you() {
        let mut h = holder("you", Some("manual test"), 0);
        h.holder = "user".into();
        assert_eq!(holder_line(&h, h.since), "user: manual test (0s)");
    }

    #[test]
    fn acquired_renders_held_or_queued() {
        let r = render_acquired(true, None, &[]);
        assert_eq!(r.content[0].as_text().unwrap().text, r#"{"held":true}"#);
        assert_eq!(r.content.len(), 1);
        let r = render_acquired(false, Some(2), &[holder("tuido / 3", Some("x"), 1)]);
        let v: serde_json::Value =
            serde_json::from_str(&r.content[0].as_text().unwrap().text).unwrap();
        assert_eq!(v["queued"], 2);
        assert_eq!(v["held_by"][0], "tuido / 3: x (1m)");
        assert_eq!(
            r.content[1].as_text().unwrap().text,
            "you'll get a 'tuido:' notice when it's yours"
        );
    }

    #[test]
    fn agents_show_nudged_as_working() {
        let now = Utc::now();
        let a = Agent {
            id: "me".into(),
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
        assert_eq!(render_agents(&[a], "me")[0]["state"], "working");
    }

    #[test]
    fn instructions_mention_resources() {
        assert!(INSTRUCTIONS.contains("Before using shared hardware or another exclusive resource, acquire_resource it; if queued, do other work until a 'tuido:' notice says it's yours. Release it as soon as you're done."));
    }

    #[test]
    fn unknown_agent_is_the_exact_not_found() {
        let nf = |m: &str| ErrorBody {
            code: ErrorCode::NotFound,
            message: m.into(),
        };
        assert!(is_unknown_agent(&nf("not found: agent")));
        assert!(!is_unknown_agent(&nf(
            "not found: agent:3f2a neither holds nor waits for resource pi"
        )));
    }

    #[test]
    fn instructions_mention_notes() {
        let want = "The user's draft ideas live in get_notes (read-only for you); a brainstorming agent turns them into tasks, so don't act on them directly unless the user asks.";
        assert!(INSTRUCTIONS.contains(want));
        assert!(HELPER_INSTRUCTIONS.contains(want));
    }

    #[test]
    fn list_render_is_compact() {
        let r = render(Response::List {
            list: None,
            todos: vec![todo("p", None), todo("c", Some("p"))],
        });
        let text = r.content[0].as_text().unwrap().text.clone();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        let p = &v["todos"][0];
        assert_eq!(p["id"], "p");
        assert_eq!(p["status"], "in_progress");
        assert_eq!(p["updated_by"], "b");
        assert_eq!(p["children"][0]["id"], "c");
        assert!(
            p.get("list_id").is_none() && p.get("created_at").is_none(),
            "{p}"
        );
        assert!(
            p["children"][0].get("children").is_none(),
            "leaf nodes omit empty children"
        );
        assert!(p.get("note").is_none(), "null notes omitted");
    }

    #[test]
    fn compact_shows_effective_status_and_new_fields() {
        let mut t = todo("a", None);
        t.status = Status::Pending;
        t.waiting_on = vec!["b".into()];
        t.blocked_by = vec!["b".into()];
        t.url = Some("https://x.test/1".into());
        t.description = Some("long".into());
        let v = compact_todo(&t);
        assert_eq!(v["status"], "blocked");
        assert_eq!(v["waiting_on"][0], "b");
        assert_eq!(v["blocked_by"][0], "b");
        assert_eq!(v["url"], "https://x.test/1");
        assert_eq!(v["has_description"], true);
        assert!(v.get("description").is_none());
        assert!(v.get("list_id").is_none() && v.get("created_at").is_none());
    }

    #[test]
    fn compact_carries_claimed_by_only_when_set() {
        let mut t = todo("a", None);
        assert!(compact_todo(&t).get("claimed_by").is_none());
        t.claimed_by = Some("claude:x".into());
        assert_eq!(compact_todo(&t)["claimed_by"], "claude:x");
    }

    #[test]
    fn write_tools_return_compact_todo() {
        let r = render(Response::Todo {
            todo: todo("p", None),
        });
        let text = r.content[0].as_text().unwrap().text.clone();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["todo"]["id"], "p");
        assert!(v["todo"].get("list_id").is_none());
        assert!(v["todo"].get("created_at").is_none());
        assert!(v["todo"].get("has_description").is_none());
    }

    #[test]
    fn todo_detail_lists_waits_on_and_blocks_with_titles() {
        let mut a = todo("a", None);
        a.blocked_by = vec!["b".into()];
        a.waiting_on = vec!["b".into()];
        a.description = Some("full text".into());
        let b = todo("b", None);
        let mut c = todo("c", None);
        c.blocked_by = vec!["a".into()];
        let todos = vec![a, b, c];
        let v = todo_detail(&todos, "a").unwrap();
        assert_eq!(v["waits_on"][0]["id"], "b");
        assert_eq!(v["waits_on"][0]["title"], "t-b");
        assert_eq!(v["blocks"][0]["id"], "c");
        assert_eq!(v["description"], "full text");
        assert_eq!(v["status"], "blocked");
        assert!(todo_detail(&todos, "zz").is_none());
    }

    #[test]
    fn tool_outcome_classifies() {
        let ok: Result<CallToolResponse, ErrorData> =
            Ok(CallToolResult::success(vec![ContentBlock::text("x")]).into());
        let tool_err: Result<CallToolResponse, ErrorData> =
            Ok(CallToolResult::error(vec![ContentBlock::text("x")]).into());
        let proto_err: Result<CallToolResponse, ErrorData> =
            Err(ErrorData::internal_error("x", None));
        assert_eq!(tool_outcome(&ok), "ok");
        assert_eq!(tool_outcome(&tool_err), "error");
        assert_eq!(tool_outcome(&proto_err), "error");
    }

    #[test]
    fn status_arg_rejects_blocked() {
        assert!(serde_json::from_str::<StatusArg>(r#""blocked""#).is_err());
        assert!(serde_json::from_str::<StatusArg>(r#""done""#).is_ok());
    }
}
