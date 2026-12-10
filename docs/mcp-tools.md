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

All tools return a single JSON text block (`acquire_resource` adds a second
when queued; a notices footer may follow, see below). Failures, including the service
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
| `get_notes` | `branch?` | `{"body":"…","updated_at":"<rfc3339> or null"}`; the user's draft ideas for the list (read-only for agents); a brainstorming agent turns them into tasks, others don't act on them unless the user asks |
| `list_agents` | `all?` | `[{agent,actor,state,you}]`: agents working in this list. `agent` is where it runs (`hc_where`, else the terminal, else the actor), `state` the hc state if known (`working`, `idle`, `done`, …; just after a nudge was typed it shows `working`), `you` true for this session; gone agents only with `all: true` |
| `list_resources` | — | `{"resources":[{name,slots,description?,held_by,queue}]}`: shared resources (global, not per list). `held_by` and `queue` are lines like `"tuido / 3: running smoke tests (4m)"` (`who: purpose (how long)`) |
| `define_resource` | `name, slots?, description?` | `{"resource":{…}}`; creates or updates. `name` is `[a-z0-9._-]{1,64}`, `slots` 1–64 (default 1) |
| `acquire_resource` | `name, purpose?` | `{"held":true}`, or `{"queued":2,"held_by":["tuido / 3: running smoke tests (4m)"]}` followed by the text `you'll get a 'tuido:' notice when it's yours` |
| `finish_ideas` | `summary` | `{"tasks":N}`. Listed only for a brainstorming helper (a process started with `TUIDO_IDEA_BATCH`); archives the user's ideas and nudges one idle agent if `N` > 0. Helpers can't set `in_progress`/`done` or acquire resources |
| `release_resource` | `name` | `{"released":"<name>"}`; gives back your hold (the next in line gets it) or leaves the queue |

Statuses shown are effective: `pending`, `in_progress`, `done`, or `blocked`
(waiting on an open blocker). `update_todo` accepts only `pending`,
`in_progress` and `done`; starting or finishing a blocked todo is an error
(`blocked by: <titles>; finish or remove those first`). Write tools return the same compact form as
`list_todos`, not the full stored row.

Every todo id argument (`id`, `parent_id`, `blocks`, `blocker_id`) accepts the
8-character short id `tuido ls` prints, or any unique prefix or suffix of an
id. A prefix or suffix needs at least 4 characters (`tuido_core::model::match_id`);
an ambiguous one is refused with `ambiguous id`.

## Claims and notices

Setting a todo `in_progress` **claims** it for the calling agent (one MCP
process is one agent; built-in subagents of a session share it). While
claimed, other agents' writes to that todo, including moving or deleting it
or an ancestor, fail with a `conflict` error naming the todo and its claimer.
The claim ends when the agent sets the todo to `pending` or `done`, when the
agent goes gone (host exited, deregistered, or no heartbeat for 300 s), or when
the user changes it from the CLI/TUI (`tuido unclaim`, `C`). Compact todos
carry `claimed_by` while claimed.

**Footer.** Every successful reply may end with a final text block of lines
beginning `tuido: `: notices for this agent, joined with ` · `. Today these
are release notices (`tuido: released (timed out): claim on "…", hold on
"pi"; claim and acquire again before resuming`), resource grants
(`tuido: resource "pi" is yours now`) and nudges queued for this agent;
list-wide nudges arrive with later features. They are delivered once, are
also typed into an idle agent's terminal when `hc` is available, and an error
reply carries none (they stay pending until the next success).

## Shared resources

Resources are named, global semaphores (a Raspberry Pi, test phones): `slots`
agents may hold one at once, the rest queue first come, first served. An
agent appears at most once per queue. When a slot frees up the queue head
gets it at once, and the footer (or its idle terminal) says
`tuido: resource "pi" is yours now`. Holds end with `release_resource`, when
the agent goes gone, or when the user force-releases them (`tuido resources
release <name> --holder …`, `R` in the TUI); then the footer says
`tuido: the user released your hold on "pi"; acquire again before using it`
(or, taken out of a queue, `tuido: the user removed you from the queue for
"pi"`). Only the user deletes resources.
The user can also hold a resource (shown as `user` in `held_by` and `queue`); agents queue behind it.

## Intended use

The server sends these instructions to the agent at initialization:

> Call `get_activity` and `list_todos` when you start or resume work. Break
> work into todos (nest sub-steps with `parent_id`). Mark a todo
> `in_progress` before you start it and `done` as soon as it is finished.
> When you can't proceed, add a todo describing what would unblock it, with
> `blocks` set to the stuck todo's id; blocked status comes only from these
> links, and a blocked todo can't be started. Put a todo's detail in
> `description` and keep `note` to one line. Use `search_todos` before adding
> a todo that may already exist. Keep the list current; it is how progress is
> reported. The user's draft ideas live in `get_notes` (read-only for you); a
> brainstorming agent turns them into tasks, so don't act on them directly
> unless the user asks. Starting a todo (`in_progress`) claims it for you
> until you finish it or set it back to `pending`; other agents can't change
> a todo you've claimed. Lines starting `tuido:` at the end of a reply are
> notices for you. Before using shared hardware or another exclusive
> resource, `acquire_resource` it; if queued, do other work until a `tuido:`
> notice says it's yours. Release it as soon as you're done.

A brainstorming helper (`TUIDO_IDEA_BATCH` set) gets its own text instead: it
starts with "You were started to brainstorm the user's ideas (read them with
get_notes) into tasks on this branch, interactively with the user in this
terminal. Add and update todos; don't start or finish any, and don't change
todos another agent has claimed. Call finish_ideas with a one-line summary
when the user is satisfied.", followed by the general guidance above without
the sentences about marking todos `in_progress`/`done`, claims and
resources.

The planner role lasts as long as the agent does. Sub-agents the helper
starts inherit `TUIDO_IDEA_BATCH`, so their `tuido-mcp` lists `finish_ideas`
and shows the helper text too. The service treats every agent registered with
a batch as a planner, bound or not, and even after the batch finished or was
cancelled: it refuses `in_progress`/`done` and `acquire_resource` (`invalid`).
Only the agent bound to the batch (the first to register) can call
`finish_ideas`; a call after the batch ended gets `this brainstorm was
cancelled by the user` or `this brainstorm already ended`.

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
