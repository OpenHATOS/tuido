//! MCP tools over the tuido service.

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, ServerCapabilities, ServerConfig};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use tuido_core::client::ensure_running;
use tuido_core::config::Config;
use tuido_core::model::{ListKey, Status};
use tuido_core::paths::Paths;
use tuido_core::protocol::{Request, Response};
use tuido_core::tree::{TodoNode, build_tree};

use crate::actor::resolve_actor;

const INSTRUCTIONS: &str = "tuido is a shared todo list for the git repository and branch this \
server was started in; the user watches it live in a terminal pane, and the next agent on this \
branch reads it to pick up where you left off. Call get_activity and list_todos when you start or \
resume work. Break work into todos (nest sub-steps with parent_id), mark a todo in_progress before \
you start it and done as soon as it is finished, and mark it blocked with a note explaining why \
when you cannot proceed. Keep the list current; it is how progress is reported.";

/// Status values accepted by the tools.
#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StatusArg {
    Pending,
    InProgress,
    Done,
    Blocked,
}

impl From<StatusArg> for Status {
    fn from(s: StatusArg) -> Status {
        match s {
            StatusArg::Pending => Status::Pending,
            StatusArg::InProgress => Status::InProgress,
            StatusArg::Done => Status::Done,
            StatusArg::Blocked => Status::Blocked,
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
    /// Optional longer detail.
    pub note: Option<String>,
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
    /// New status.
    pub status: Option<StatusArg>,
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

#[derive(Clone)]
pub struct TuidoMcp {
    key: ListKey,
    paths: Paths,
    config: Config,
    proc_id: String,
    #[expect(dead_code, reason = "read by the tool_handler macro")]
    tool_router: ToolRouter<Self>,
}

impl TuidoMcp {
    pub fn new(key: ListKey, paths: Paths, config: Config, proc_id: String) -> TuidoMcp {
        TuidoMcp {
            key,
            paths,
            config,
            proc_id,
            tool_router: Self::tool_router(),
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
        let env_value = self
            .config
            .mcp
            .actor_env
            .as_ref()
            .and_then(|v| std::env::var(v).ok());
        let client = ctx.peer.peer_info().map(|i| i.client_info.name.clone());
        resolve_actor(arg, env_value, client.as_deref(), &self.proc_id)
    }

    /// Send one request, connecting (and starting the service) on demand.
    /// Failures become tool-level errors so the agent sees them as text.
    async fn send(&self, actor: &str, req: Request) -> CallToolResult {
        let result = async {
            let mut client = ensure_running(&self.paths, &self.config).await?;
            client.call(actor, req).await
        }
        .await;
        match result {
            Ok(resp) => render(resp),
            Err(e) => CallToolResult::error(vec![ContentBlock::text(e.to_string())]),
        }
    }
}

fn render(resp: Response) -> CallToolResult {
    let value = match resp {
        Response::List { todos, .. } => {
            let nodes: Vec<_> = build_tree(todos).iter().map(compact).collect();
            serde_json::json!({ "todos": nodes })
        }
        Response::Todo { todo } => serde_json::json!({ "todo": todo }),
        Response::Deleted { id } => serde_json::json!({ "deleted": id }),
        Response::Activity { entries } => serde_json::json!({ "activity": entries }),
        other => serde_json::json!({ "result": format!("{other:?}") }),
    };
    CallToolResult::success(vec![ContentBlock::text(value.to_string())])
}

/// The agent-facing shape of a node: only what an agent acts on.
fn compact(node: &TodoNode) -> serde_json::Value {
    let t = &node.todo;
    let mut v = serde_json::json!({
        "id": t.id,
        "title": t.title,
        "status": t.status,
        "updated_by": t.updated_by,
    });
    if let Some(n) = &t.note {
        v["note"] = n.clone().into();
    }
    if !node.children.is_empty() {
        v["children"] = node.children.iter().map(compact).collect::<Vec<_>>().into();
    }
    v
}

#[tool_router]
impl TuidoMcp {
    #[tool(
        description = "List the todo tree for the current repository and branch. Each todo has id, title, status (pending|in_progress|done|blocked), note and children."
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
        description = "Add a todo, optionally nested under parent_id. Returns the created todo with its id."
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
            url: None,
            description: None,
            blocks: None,
        };
        Ok(self.send(&actor, req).await)
    }

    #[tool(
        description = "Change a todo's title, note or status. Mark in_progress when starting, done when finished, blocked (with a note) when stuck."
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
            url: None,
            description: None,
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
}

#[tool_handler]
impl ServerHandler for TuidoMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_instructions(INSTRUCTIONS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use tuido_core::model::Todo;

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
        }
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
}
