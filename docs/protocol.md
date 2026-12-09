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
- A line that doesn't parse gets `{"id":0,"err":{"code":"invalid",…}}` and the
  connection stays open.

## Requests

Every request except `Ping` carries a `ListKey`
(`{"project":"…","branch":"…"|null}`, see [data-model.md](data-model.md)).

| `type` | Fields | `ok` response |
|---|---|---|
| `Ping` | — | `Pong` |
| `GetList` | `key` | `List { list: TodoList\|null, todos: [Todo] }`: flat, ordered by parent then position |
| `AddTodo` | `key, parent_id?, title, note?` | `Todo { todo }` |
| `UpdateTodo` | `key, id, title?, note?, status?` | `Todo { todo }`; `note: ""` clears |
| `MoveTodo` | `key, id, parent_id?, position?` | `Todo { todo }`; `parent_id: null` = top level, `position: null` = append |
| `DeleteTodo` | `key, id` | `Deleted { id }` (descendants go too) |
| `GetActivity` | `key, limit?` | `Activity { entries }`, newest first; default 20, max 500 |
| `MoveList` | `from, to` (both `ListKey`) | `ListMoved`; `to` must not exist |
| `Subscribe` | `key` | `Subscribed`, then events (below) |

Optional fields may be omitted or `null`.

## Events

After `Subscribe` the connection carries only event lines; further input is
ignored, and closing the connection ends the subscription.

```json
{"event":{"type":"TodoChanged","key":{…},"todo":{…}}}
{"event":{"type":"TodoDeleted","key":{…},"id":"…"}}
{"event":{"type":"ListMoved","from":{…},"to":{…}}}
```

A subscriber receives events whose `key` equals its own (for `ListMoved`:
`from` or `to`). A slow subscriber can miss events. Clients therefore treat
any event as "refetch", as the TUI does, rather than applying deltas.

## Error codes

| `code` | Meaning |
|---|---|
| `not_found` | list or todo doesn't exist (or isn't in that list) |
| `invalid` | bad input: blank title, cycle, target list exists, malformed line |
| `already_running` | reserved (a second service exits rather than replying) |
| `not_implemented` | reserved for requests a service version doesn't support |
| `internal` | database or other unexpected failure |
