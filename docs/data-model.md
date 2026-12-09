# Data model

Types: `crates/tuido-core/src/model.rs`. Schema:
`crates/tuido-service/migrations/0001_init.sql`.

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
| `note` | optional; updating with `""` clears it |
| `status` | `pending` · `in_progress` · `done` · `blocked` |
| `position` | order among siblings (same parent), `0..n` |
| `created_at`/`updated_at` | UTC |
| `created_by`/`updated_by` | actor strings (see below) |

- **Deleting** a todo deletes its descendants (`ON DELETE CASCADE`).
- **Ordering:** new todos append to their siblings. A move inserts at the
  requested position (clamped; omitted = append) and renumbers the siblings at
  both the source and the destination to `0..n`.
- **Moving** under itself or a descendant is rejected (`invalid`). A parent
  must be in the same list (`not_found` otherwise).

## Activity log

Every write appends `{ actor, action, summary, todo_id, at }` in the same
transaction: actions `add`, `update`, `move`, `delete`, `move_list`. The
summary is human-readable (`status → done: "Write docs"`). Reads are not
logged. `GetActivity` returns newest first.

## Actors

A free-form string naming who made a change: `user` for the CLI/TUI; for MCP
see [mcp-tools.md](mcp-tools.md#attribution).
