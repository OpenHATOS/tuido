# Service protocol

Types: `crates/tuido-core/src/protocol.rs` (the source of truth; this page
must match it). Server: `crates/tuido-service/src/server.rs`.

## Framing

Newline-delimited JSON over the Unix socket `~/.tuido/tuido.sock`. The client
sends one `Envelope` per line; the service answers each with one `Reply`
line, in order. One connection can carry any number of requests.

```json
{"id":1,"actor":"user","req":{"type":"Ping"}}
{"id":1,"ok":{"type":"Pong"}}
```

```json
{"id":7,"err":{"code":"not_found","message":"not found: todo 01a2…"}}
```

- `id` is chosen by the client and echoed back.
- `actor` is recorded in the activity log for writes.
- `traceparent` (optional) is the caller's W3C trace context,
  `00-<trace-id>-<span-id>-<flags>`. It is omitted when the caller has no
  active trace, and ignored when absent or malformed. It is additive, so
  `PROTOCOL_VERSION` is unchanged.
- `agent` (optional) is the id of the calling registered agent (the MCP
  process). CLI and TUI requests omit it, which is how the service tells the
  user from an agent; the actor string is never used for that.
- A `Reply` may carry `notices` (optional array of strings, omitted when
  empty): messages for the caller. Clients that don't know it ignore it.
- A line that doesn't parse gets `{"id":0,"err":{"code":"invalid",…}}` and the
  connection stays open.

## Requests

Every request except `Ping`, `Version`, `Heartbeat`, `DeregisterAgent` and
the resource requests (resources are global) carries a `ListKey` (`{"project":"…","branch":"…"|null}`, see
[data-model.md](data-model.md)).

| `type` | Fields | `ok` response |
|---|---|---|
| `Ping` | — | `Pong` |
| `Version` | — | `Version { protocol }` (currently 6). Services before protocol 2 answer with an error; `ensure_running` then refuses the service, because an older service silently drops fields it doesn't know |
| `GetList` | `key` | `List { list: TodoList\|null, todos: [Todo] }`: flat, ordered by parent then position |
| `AddTodo` | `key, parent_id?, title, note?, url?, description?, blocks?` | `Todo { todo }`; with `blocks`, that existing todo now waits on the new one (one transaction: if the link is refused, nothing is created) |
| `UpdateTodo` | `key, id, title?, note?, status?, url?, description?` | `Todo { todo }`; `""` clears `note`, `url`, `description`; `status: blocked` is refused |
| `MoveTodo` | `key, id, parent_id?, position?` | `Todo { todo }`; `parent_id: null` = top level, `position: null` = append |
| `DeleteTodo` | `key, id` | `Deleted { id }` (descendants go too) |
| `GetActivity` | `key, limit?` | `Activity { entries }`, newest first; default 20, max 500 |
| `MoveList` | `from, to` (both `ListKey`) | `ListMoved`; `to` must not exist |
| `Subscribe` | `key` | `Subscribed`, then events (below) |
| `AddLink` | `key, id, blocker_id` | `Todo { todo }`: the todo that now waits |
| `RemoveLink` | `key, id, blocker_id` | `Todo { todo }`; `not_found` if there was no such link |
| `Search` | `key, query, all_lists?, include_done?, limit?` | `SearchResults { hits: [{key, id, title, status, snippet}] }`; default 20, max 100 |
| `GetNotes` | `key` | `Notes { body, updated_at?, updated_by? }`; empty `body` and null `updated_*` before the first write. Never creates the list |
| `SetNotes` | `key, body` | `Notes { … }` as saved; replaces the whole document, creating the list if needed. `body` over 256 KiB (262144 bytes) is `invalid` |
| `RegisterAgent` | `key, agent_id, pid, host_pid, hc_terminal?, idea_batch?` | `Ok`; re-registering updates the agent and brings a gone one back |
| `Heartbeat` | `agent_id` | `Ok`; `not_found` for an agent the service doesn't know (register again). A gone agent comes back; the reply carries no notices, and the "claims released" notice rides on its next successful reply |
| `DeregisterAgent` | `agent_id` | `Ok`; the agent is gone and its claims are released |
| `ListAgents` | `key, all?` | `Agents { agents: [Agent] }`; `all` includes agents that are gone |
| `Unclaim` | `key, id` | `Todo { todo }`; releases the claim on the todo, leaving its status. The user override: refused (`invalid`) when the envelope carries `agent` |
| `DefineResource` | `name, slots?, description?` | `Resources { resources: [Resource] }` (the one defined). Creates or updates; omitted fields keep their value (new: 1 slot), `""` clears the description. `name` matches `[a-z0-9._-]{1,64}`, `slots` is 1..=64, `description` at most 1 KiB; otherwise `invalid`. More slots go to the queue at once |
| `DeleteResource` | `name` | `Ok`. User only (`invalid` with `agent`); `invalid` while anyone holds it; its queue goes too |
| `AcquireResource` | `name, purpose?` | `Acquired { held: true, position: null, held_by: [] }`, or `Acquired { held: false, position, held_by: [ResourceHolder] }` when queued (`position` 1 = next). The holder is the envelope's `agent` (`not_found: agent` if the service doesn't know it), else `user`. Idempotent: a holder gets `held` again, a waiter its position. `purpose` at most 1 KiB |
| `ReleaseResource` | `name, holder?` | `Ok`: gives back the hold, or leaves the queue; a free slot goes to the queue head in the same transaction. `holder` (an agent id, or `user`) names whose hold to release: an agent may name itself; any other holder needs a request without `agent` (the user's force-release, logged with actor `user`; the evicted agent gets a nudge saying the user released its hold or removed it from the queue), else `invalid`. `not_found` if the holder neither holds nor waits |
| `ListResources` | — | `Resources { resources: [Resource] }`, by name |
| `ResourceActivity` | `limit?` | `ResourceActivity { entries: [ResourceActivity] }`, newest first; default 20, max 500 |
| `SendIdeas` | `key, cwd, hc_terminal?` | `Ideas { active, history, hc }`. User only (`invalid` with `agent`). Snapshots the notes draft into a batch, writes it to `<home>/ideas/<batch id>.md` (directory `0700`, file `0600`) and starts a helper agent with `hc run` (name `tuido-ideas-<last 6 of the batch id>`, label `tuido.batch=<id>`, env `TUIDO_IDEA_BATCH=<id>`, `--no-parent --outlive-parent`, working directory `cwd`; command from `[ideas] helper_command`). `invalid` without hc (`sending ideas needs hc`), when `cwd` resolves to another list than `key` (`send ideas from a checkout of <branch>`; checked before anything is created, so the helper reads the draft it was sent),  for a blank draft (`nothing to send`) and for a `helper_command` that does not parse (e.g. an unbalanced quote; no batch is created); `conflict` while the list has an active batch. If hc fails or times out, the batch is abandoned with the reason `spawn failed`, the file is removed, and the error is `internal` (hc may have created the terminal before timing out, so one may be left running). `hc_terminal` (the sender's `$HC_TERMINAL_ID`) is accepted but unused: `hc run` has no space or tab option |
| `CancelIdeas` | `key` | `Ideas { … }` after abandoning the active batch with the reason `cancelled`; the draft is unlocked and unchanged, the helper keeps running. User only (`invalid` with `agent`); `not_found` without an active batch |
| `GetIdeas` | `key, history?` | `Ideas { active: IdeaBatch\|null, history: [IdeaBatch], hc }`: the brainstorming batch, the finished ones (archived or abandoned) newest first (default 10, max 100), and whether the service has hc (so `SendIdeas` can work) |
| `FinishIdeas` | `summary` | `IdeasFinished { tasks }`. Helper only: the batch comes from the envelope's `agent` (`invalid` for anyone else, or when that agent's batch is no longer brainstorming). Archives the batch with `summary`, clears the notes draft, deletes the batch file, and publishes `IdeasChanged` and `NotesChanged`. `tasks` is the number of distinct todos the batch added or updated; if above 0, the list-level nudge `tuido: <tasks> new tasks from your ideas — see list_todos` goes to one idle non-helper agent on the list (longest idle first, falling through when one answers not idle; typed with the `nudged` sentinel), else waits for the first to go idle or make a request. The summary is stored, never logged |

Helpers (an agent bound to a brainstorming batch) are planners: their
`UpdateTodo` with status `in_progress` or `done`, and their `AcquireResource`,
answer `invalid` (`brainstorming agents plan; they don't start or finish
todos` / `…don't acquire resources`). Their `AddTodo` is recorded in the batch
as `added`, and their `UpdateTodo`, `MoveTodo` and `AddLink` as `updated`. Only
the first live agent registering with a batch id is bound to it; a later
agent with the same `idea_batch` (the helper's own sub-agent) is not bound,
but is still a planner (the restrictions follow the agent's registered
`idea_batch`, for life, even after the batch ended) and is excluded from
list-level nudges. `FinishIdeas` from an agent whose batch is abandoned answers
`invalid` (`this brainstorm was cancelled by the user`, or `this brainstorm
already ended`). At startup, brainstorming batches that have neither a helper
terminal nor a helper agent and are older than 60 s are abandoned (`spawn
failed`) and their files removed. The batch file is also deleted when a
batch is cancelled, or abandoned because its helper is gone. `Ideas.hc` is
true only when the service has hc and the ideas directory.

Requests carrying `agent`:

- Any request other than `RegisterAgent`, `Heartbeat` and `DeregisterAgent`
  also counts as a heartbeat for that agent (an unknown agent is ignored; a
  gone one comes back).
- On success, the reply's `notices` carry the agent's pending nudges (its
  own, including any "claims released" notice, and its list's unless it is
  an ideas helper), each starting `tuido: `; they are then delivered and not
  sent again, nor typed into its terminal. An error reply carries none, and
  they stay pending.
- Setting a todo `in_progress` claims it for the agent; for an agent the
  service doesn't know this is `not_found` (`not found: agent`), so the
  client registers again.

A `Todo` may also carry `claimed_by` (the claiming agent's label; omitted when unclaimed).

A `Resource` is `{name, slots, description?, holders, queue}`; `holders` (in
grant order) and `queue` (FIFO) are `ResourceHolder`s:
`{holder, label, purpose?, since}`, where `holder` is an agent id or `user`
and `label` is how it is shown (the agent's label, or `you`). When a queued
agent is granted a slot it gets the nudge `tuido: resource "<name>" is yours
now` (typed when it is idle, else on its next successful reply). An agent
can't register with the id `user` (`invalid`).

Every `Todo` in a response carries `blocked_by` and `waiting_on` (see
[data-model.md](data-model.md#blocked)); its `status` is the stored one, and
clients show `effective_status()`. A search hit's `status` is already
effective; its `snippet` marks matches with `[` `]`.

```json
{"id":3,"actor":"claude-code:3f2a9c1e","req":{"type":"AddTodo","key":{"project":"/home/u/src/app/.git","branch":"main"},"title":"Get the OAuth client secret","blocks":"01a2…"}}
{"id":4,"actor":"user","req":{"type":"Search","key":{"project":"/home/u/src/app/.git","branch":"main"},"query":"oauth secr"}}
{"id":4,"ok":{"type":"SearchResults","hits":[{"key":{…},"id":"01a2…","title":"Get the OAuth client secret","status":"pending","snippet":"Get the [OAuth] client [secret]"}]}}
```

Optional fields may be omitted or `null`.

## Events

After `Subscribe` the connection carries only event lines; further input is
ignored, and closing the connection ends the subscription.

```json
{"event":{"type":"TodoChanged","key":{…},"todo":{…}}}
{"event":{"type":"TodoDeleted","key":{…},"id":"…"}}
{"event":{"type":"ListMoved","from":{…},"to":{…}}}
{"event":{"type":"NotesChanged","key":{…}}}
{"event":{"type":"AgentsChanged","key":{…}}}
{"event":{"type":"IdeasChanged","key":{…}}}
{"event":{"type":"ResourcesChanged"}}
{"event":{"type":"Restarting"}}
```

`AgentsChanged` carries only the key; clients refetch with `ListAgents`.

`NotesChanged` carries only the key; clients refetch with `GetNotes`.

`IdeasChanged` carries only the key; clients refetch with `GetIdeas`. It is
sent whenever a batch starts, is cancelled, is abandoned or is finished, together with
`NotesChanged` (the draft locks or unlocks).

While a batch is `brainstorming`, `SetNotes` on its list answers `conflict`
(`ideas are being brainstormed in <where>`). A batch is abandoned (reason
`helper gone`) when its helper agent is marked gone, or when its helper
terminal ends (whether or not an agent ever registered). An `IdeaBatch` is `{ id, key, body, status
(brainstorming|archived|abandoned), helper_where?, summary?, started_at,
finished_at?, todos: [{ todo_id, title?, change (added|updated) }] }`;
`summary` is the helper's summary when archived and the abandon reason when
abandoned.

`ResourcesChanged` has no key: resources are global, so every subscriber gets
it, whatever list it subscribed to. It is sent after every `DefineResource`,
`DeleteResource`, `AcquireResource` and `ReleaseResource`, and when an agent
goes away and its holds or queue places are released (and handed to the next
in line). Clients refetch with `ListResources`.

Link changes emit `TodoChanged` for the todo that waits. A status change can
change other todos' effective status too; since clients refetch on any
event, no separate event is sent for them.

`Restarting` means a new service binary was installed and the service is about
to restart. Every subscriber receives it. Clients reconnect, and the TUI
re-execs itself.

Apart from `ResourcesChanged` and `Restarting`, which every subscriber
receives, a subscriber receives events whose `key` equals its own (for `ListMoved`: `from` or `to`).
A slow subscriber can miss events. Clients therefore treat any event as
"refetch", as the TUI does, rather than applying deltas.

## Error codes

| `code` | Meaning |
|---|---|
| `not_found` | list, todo, resource or (for an agent's request) the agent doesn't exist, or the holder neither holds nor waits for the resource |
| `invalid` | bad input: blank title, cycle or link loop, target list exists, bad url, oversized description, purpose or notes, setting `blocked`, starting a blocked todo, empty search, malformed line, bad resource name or slots, deleting a held resource, a user-only request from an agent |
| `already_running` | reserved (a second service exits rather than replying) |
| `not_implemented` | reserved for requests a service version doesn't support |
| `conflict` | the request clashes with current state (a todo claimed by another agent) |
| `internal` | database or other unexpected failure |
