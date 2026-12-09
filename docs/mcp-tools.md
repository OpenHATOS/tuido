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
| `list_todos` | `branch?` | `{"todos":[{id,title,status,updated_by,note?,children?}]}`: a compact tree |
| `add_todo` | `title, parent_id?, note?, branch?, actor?` | `{"todo":{…}}` with the new `id` |
| `update_todo` | `id, title?, note?, status?, branch?, actor?` | `{"todo":{…}}` |
| `move_todo` | `id, parent_id?, position?, branch?, actor?` | `{"todo":{…}}`; omit `parent_id` for top level |
| `delete_todo` | `id, branch?, actor?` | `{"deleted":"<id>"}` (children too) |
| `get_activity` | `limit?, branch?` | `{"activity":[{actor,action,summary,at,…}]}`, newest first |

`status` is one of `pending`, `in_progress`, `done`, `blocked`.

## Intended use

The server sends these instructions to the agent at initialization:

> Call `get_activity` and `list_todos` when you start or resume work. Break
> work into todos (nest sub-steps with `parent_id`), mark a todo
> `in_progress` before you start it and `done` as soon as it is finished,
> and mark it `blocked` with a note explaining why when you cannot proceed.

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
