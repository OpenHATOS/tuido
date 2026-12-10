# Data model

Types: `crates/tuido-core/src/model.rs`. Schema:
`crates/tuido-service/migrations/` (`0001_init.sql`, then
`0002_links_url_description_search.sql`, `0003_notes.sql`,
`0004_agents_claims.sql`, `0005_resources.sql`, `0006_idea_batches.sql`, `0007_fts_update_only_when_indexed_changes.sql`; the
database is at schema version 7).

## List keys

A list is identified by a `ListKey { project, branch }`, resolved from the
working directory by `tuido_core::context::resolve`:

| Situation | `project` | `branch` |
|---|---|---|
| In a git repo / worktree | canonical path of the repo's **common** git dir (`git rev-parse --git-common-dir`), e.g. `/home/u/src/app/.git` | `git symbolic-ref --short HEAD`, e.g. `feat/auth` |
| Detached HEAD | as above | `detached@<short sha>` |
| Fresh repo, no commits | as above | the unborn branch name |
| Outside git, or `git` unavailable | `path:<canonical cwd>` | none |

All worktrees of a repo share `project`. Two worktrees on the same branch
share a list. Resolution never fails; it falls back to the `path:` key.

Lists are created lazily by the service on the first write. A read of a key
that was never written returns an empty list (`list: null`).

`branch` is SQL `NULL` for `path:` lists. SQLite treats NULLs as distinct
in `UNIQUE (project, branch)`, so the store looks lists up with
`branch IS ?`.

## Todos

| Field | Notes |
|---|---|
| `id` | UUIDv7 string. Time-sortable; the CLI shows the last 8 chars as the short id |
| `list_id` | owning list |
| `parent_id` | `null` for top level; nesting to any depth |
| `title` | required, trimmed, non-empty |
| `note` | optional one-line status; updating with `""` clears it |
| `description` | optional long-form detail, at most 64 KiB; `""` clears it |
| `url` | optional tracker link (issue, ticket): `http://` or `https://`, no whitespace, at most 2048 chars; `""` clears it |
| `status` | stored: `pending` · `in_progress` · `done`. See [Blocked](#blocked) |
| `blocked_by` | ids of every todo this one waits on, done or not, in link order (filled by the service) |
| `waiting_on` | the subset of `blocked_by` that isn't done yet (filled by the service) |
| `position` | order among siblings (same parent), `0..n` |
| `created_at`/`updated_at` | UTC |
| `created_by`/`updated_by` | actor strings (see below) |

- **Deleting** a todo deletes its descendants (`ON DELETE CASCADE`).
- **Ordering:** new todos append to their siblings. A move inserts at the
  requested position (clamped; omitted = append) and renumbers the siblings at
  both the source and the destination to `0..n`.
- **Moving** under itself or a descendant is rejected (`invalid`). A parent
  must be in the same list (`not_found` otherwise).

## Blocked

Nobody sets "blocked". A todo waits on other todos through **links**
(`todo_links`), and its **effective status** is `blocked` while it isn't done
and anything in `waiting_on` isn't done; otherwise it is the stored status
(`Todo::effective_status`). Everything that displays a status shows the
effective one.

- Setting `status: blocked` is refused (`invalid`): add a blocker todo
  instead. When an agent gets stuck it creates a todo saying what would
  unblock it, with `blocks` set to the stuck todo.
- Setting `in_progress` or `done` on a blocked todo is refused (`invalid`:
  `blocked by: "A", "B"; finish or remove those first`). `pending` is always allowed.
- A todo already `in_progress` that gains a blocker shows as blocked and
  returns to in progress when unblocked. Reopening a done blocker blocks its
  dependents again.

Link rules: both todos must be in the same list (`not_found` otherwise); no
self-links and no loops (A waits on B waits on A), both `invalid`; adding a
blocker to a done todo is `invalid` ("set it back to pending first"); adding an existing
link is a no-op. Links ignore the tree: a todo may wait on its parent or
child. Deleting a todo deletes its links, which can unblock its dependents.

Migration 0002 turned every stored `blocked` into `pending`, keeping notes.

## Search

`todos_fts` is an FTS5 index of `title`, `note`, `description` and `url`
(tokenizer `unicode61 remove_diacritics 2`, so `cafe` finds `Café`), kept in
step by triggers. It's a self-contained FTS table keyed by an unindexed `id`
column, not an external-content index: `todos` has a TEXT primary key, so its
implicit rowid can change on `VACUUM`, which would silently break an index
keyed on it. The cost: the triggers find a row's entry with
`DELETE FROM todos_fts WHERE id = old.id`, which scans the FTS table once, so
an edit to the title, note, description or url, and every delete, costs a scan
of the index (fine at todo-list sizes). The update trigger fires only when one
of the four indexed values actually changes, so a status change or a reorder
doesn't scan at all.

Queries are words, not FTS syntax: each word matches as a prefix (`secr`
finds `secret`), all words are required, and quotes, `*`, `AND`/`OR`/`NEAR`
and the like are plain text. Words with no letters or digits are dropped; a
query with no words left is `invalid`. Hits rank by bm25 with title weighted
highest (title 10, note 2, description 1, url 1). Scope is the request's list
unless `all_lists`; done todos are left out unless `include_done`.

## Notes

One free-form document per list (repo + branch), stored in the `notes` table
(`list_id` primary key, `body`, `updated_at`, `updated_by`; removed with the
list). At most 256 KiB (262144 bytes); more is `invalid`. A list without a
row has empty notes. `SetNotes` replaces the whole body and creates the list
if needed; `MoveList` keeps the notes with the list. Agents don't write
notes. Edits log action `notes`, summary `notes updated`, but only once per
five minutes per actor per list, so autosave doesn't flood the log.

## Idea batches

Added in schema version 6 (`0006_idea_batches.sql`). Sending the notes draft
to a brainstorming helper snapshots it as a batch.

| Table | Columns | Notes |
|---|---|---|
| `idea_batches` | `id`, `list_id`, `body`, `status`, `helper_agent_id?`, `helper_terminal?`, `helper_where?`, `summary?`, `started_by`, `started_at`, `finished_at?` | `status` is `brainstorming`, `archived` or `abandoned`; a partial unique index allows one `brainstorming` batch per list. `body` is the draft as sent; `summary` is the helper's summary, or the reason when abandoned (`cancelled`, `helper gone`, `spawn failed`); removed with the list |
| `idea_batch_todos` | `batch_id`, `todo_id`, `change` | `added` or `updated`, one row per todo; `todo_id` is deliberately not a foreign key, so history survives deleting the todo (clients show `(deleted)`) |

While a batch is `brainstorming`, `SetNotes` on its list is `conflict`.
Archiving clears the draft; abandoning leaves it unchanged.

## Agents, claims and nudges

Added in schema version 4 (`0004_agents_claims.sql`).

| Table | Columns | Meaning |
|---|---|---|
| `agents` | `id`, `actor`, `list_id?`, `project`, `branch?`, `pid`, `host_pid`, `host_start?`, `hc_terminal?`, `hc_space?`, `hc_tab?`, `hc_where?`, `hc_state?`, `idle_since?`, `idea_batch?`, `registered_at`, `last_seen`, `gone_at?` | one row per registered MCP process. `project`/`branch` are kept on the row so an agent on a never-written list still has a key; `list_id` is filled once the list exists and goes null if the list is deleted. `host_pid`/`host_start` identify the agent's host process (the harness) for liveness; `hc_*` describe its Herdr terminal; `gone_at` is set when it is released |
| `claims` | `todo_id` (primary key), `agent_id`, `claimed_at` | at most one claim per todo; removed with the todo |
| `nudges` | `id`, `agent_id?`, `project?`, `branch?`, `text`, `created_at`, `delivered_at?`, `delivered_to?` | messages for an agent (`agent_id`) or for a whole list (`project`/`branch`): exactly one of the two is set. `delivered_to` records how it arrived |

An agent is **gone** when its host process has exited, when it deregisters,
or when no heartbeat arrived for 300 s (`[agents] timeout_secs`). Going gone
releases its claims and queues a `tuido: …` notice for it. Gone agents stay
visible to `ListAgents { all: true }` for 7 days, then the GC task deletes
them (and their nudges).

A claim is made when an agent sets a todo `in_progress`; it ends when that
agent sets the todo back to `pending` or to `done`, when the agent goes
gone, or when the user (CLI/TUI, no `agent` on the envelope) edits the todo's
status or runs `Unclaim`. While claimed, other agents' writes to the todo
(including moving or deleting it or an ancestor) are refused with `conflict`.
`Todo.claimed_by` is the claimer's label: `hc_where`, else `hc_terminal`, else
`actor`.

## Shared resources

Added in schema version 5 (`0005_resources.sql`). Resources are **global**,
not per list: a test device doesn't care which repository uses it.

| Table | Columns | Notes |
|---|---|---|
| `resources` | `name` (primary key), `slots` (1–64, default 1), `description?`, `created_at`, `created_by` | `name` matches `[a-z0-9._-]{1,64}`; `description` at most 1 KiB |
| `resource_holds` | `name`, `holder`, `purpose?`, `acquired_at` | one row per held slot; `(name, holder)` is unique |
| `resource_queue` | `name`, `holder`, `purpose?`, `enqueued_at`, `seq` | FIFO by `seq`; a holder appears at most once per resource and never both holds and waits |
| `resource_activity` | `id`, `name`, `actor`, `action`, `summary`, `at` | `defined`, `deleted`, `acquired`, `queued`, `released`, `granted`; summaries never carry purposes or descriptions |

`holder` is an agent id or the literal `user` (the CLI/TUI), so it is not a
foreign key; no agent may register as `user`. `purpose` is at most 1 KiB.
When a hold is released, the freed slot goes to the queue head in the same
transaction (a grant), and so do slots added by `DefineResource`. An agent
going gone loses its holds and queue places (and the next in line is
granted); `user` holds are never garbage-collected and only the user
releases them, or force-releases anyone's. Deleting a resource is user-only
and refused while it is held.

## Activity log

Every write appends `{ actor, action, summary, todo_id, at }` in the same
transaction: actions `add`, `update`, `move`, `delete`, `move_list`,
`linked`, `unlinked`, `notes`. The summary is human-readable (`status → done: "Write
docs"`, `"OAuth callback" now waits on "Get secret"`); a description change
is logged as `description`, never with its text. Reads are not
logged. `GetActivity` returns newest first.

## Actors

A free-form string naming who made a change: `user` for the CLI/TUI; for MCP
see [mcp-tools.md](mcp-tools.md#attribution).
