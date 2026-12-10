# MCP tools

Server: `crates/tuido-mcp/src/server.rs`. Transport: stdio. Start command:
`tuido-mcp` (no arguments).

```sh
claude mcp add --scope user tuido -- tuido-mcp
```

## Which list

`tuido-mcp` resolves the list key once, at startup, from its working
directory (the agent's project). It uses the repo's common git dir plus the
current branch (see [data-model.md](data-model.md#list-keys)). Every tool
also takes an optional `branch` to use another branch of the same repository.

If the agent switches branches mid-session, the server keeps the branch it
started on until it is restarted. Pass `branch` explicitly to follow a switch.

## Tools

All tools return a single JSON text block. Failures, including the service
being unavailable, come back as tool errors (`isError: true`) whose text says
what went wrong. The MCP session itself never fails.

| Tool | Arguments | Returns |
|---|---|---|
| `list_todos` | `branch?` | `{"todos":[{id,title,status,updated_by,note?,url?,waiting_on?,blocked_by?,has_description?,children?}]}`: a compact tree |
| `get_todo` | `id, branch?` | `{"todo":{…}}`: everything, including `description`, timestamps, and `waits_on` / `blocks` as `[{id,title,status}]` |
| `search_todos` | `query, all_lists?, include_done?, limit?, branch?` | `{"hits":[{id,title,status,snippet,list?}]}`; `list` (`"repo @ branch"`) only on hits from other lists |
| `add_todo` | `title, parent_id?, note?, description?, url?, blocks?, branch?, actor?` | `{"todo":{…}}` (compact) with the new `id`; `blocks` makes that existing todo wait on the new one |
| `update_todo` | `id, title?, note?, description?, url?, status?, branch?, actor?` | `{"todo":{…}}` (compact) |
| `add_blocker` | `id, blocker_id, branch?, actor?` | `{"todo":{…}}`: `id` now waits on `blocker_id` |
| `remove_blocker` | `id, blocker_id, branch?, actor?` | `{"todo":{…}}` |
| `move_todo` | `id, parent_id?, position?, branch?, actor?` | `{"todo":{…}}` (compact); omit `parent_id` for top level |
| `delete_todo` | `id, branch?, actor?` | `{"deleted":"<id>"}` (children too) |
| `get_activity` | `limit?, branch?` | `{"activity":[{actor,action,summary,at,…}]}`, newest first |
| `get_notes` | `branch?` | `{"body":"…","updated_at":"<rfc3339> or null"}`; the user's notes for the list (read-only for agents) |

Statuses shown are effective: `pending`, `in_progress`, `done`, or `blocked`
(waiting on an open blocker). `update_todo` accepts only `pending`,
`in_progress` and `done`; starting or finishing a blocked todo is an error
naming its blockers. Write tools return the same compact form as
`list_todos`, not the full stored row.

## Intended use

The server sends these instructions to the agent at initialization:

> Call `get_activity` and `list_todos` when you start or resume work. Break
> work into todos (nest sub-steps with `parent_id`), mark a todo
> `in_progress` before you start it and `done` as soon as it is finished.
> When you can't proceed, add a todo describing what would unblock it, with
> `blocks` set to the stuck todo's id; blocked status comes only from these
> links, and a blocked todo can't be started. Put a todo's detail in
> `description` and keep `note` to one line. Use `search_todos` before adding
> a todo that may already exist. Read `get_notes` when you start; the user
> leaves ideas there. Turn one into a todo when you act on it; don't expect
> to edit notes.

## Attribution

Writes are attributed to the first non-blank of:

1. the tool call's `actor` argument;
2. the value of the environment variable named by `mcp.actor_env` in
   `config.toml` (unset by default);
3. `<client name>:<process id>`, e.g. `claude-code:3f2a9c1e`, from the MCP
   `initialize` handshake plus a random id chosen when `tuido-mcp` starts;
4. `agent:<process id>`.

Each Claude Code session starts its own `tuido-mcp`, so option 3 already tells
sessions apart. It does not link the id to a Claude Code session id.
Whether Claude Code exposes one to MCP servers is still an open question
([roadmap](https://github.com/OpenHATOS/tuido/wiki/Roadmap)).
