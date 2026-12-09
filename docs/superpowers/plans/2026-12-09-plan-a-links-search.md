# Plan A — Links, URL, description, full-text search — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Todos can wait on other todos in the same list (and "blocked" comes only from that), carry an optional tracker URL and a long description, and can be found by full-text search — through the service, the MCP tools, the CLI, and the minimal TUI changes those need.

**Architecture:** One new migration adds `url`, `description`, a `todo_links` table and an FTS5 index kept in step by triggers. `tuido-service`'s `Store` enforces the link, status, URL and description rules and fills `blocked_by` / `waiting_on` on every todo it returns. New protocol requests (`AddLink`, `RemoveLink`, `Search`) flow through the existing server dispatch; `tuido-mcp` gains four tools and compact write output; the CLI gains flags and commands; the TUI shows effective status and gains `b`/`u`/`o`/`E`.

**Tech Stack:** existing workspace (Rust 1.100, edition 2024, rusqlite bundled — FTS5 is compiled in — rmcp, ratatui 0.30, clap, tokio). New dependency: `tempfile` becomes a normal (not only dev) dependency of `tuido-cli`, for the `$EDITOR` temp file.

**Spec:** `docs/superpowers/specs/2026-12-09-dependency-links-design.md` — sections Status, Data model, Link rules, URL rules, Description rules, Full-text search, Protocol, MCP, CLI, TUI (not "Views and mouse", "Notes" or "OpenTelemetry", which are plans B and C), Docs. Read it alongside this plan.

## Global Constraints

- All work happens on `main`; commit at the end of every task. End commit messages with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- Done = `cargo build --workspace`, `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all --check` all pass at the end of every task.
- Dependency rules unchanged: `rusqlite` only in `tuido-service`; `rmcp`/`schemars` only in `tuido-mcp`; `ratatui` only in `tuido-cli`; protocol types only in `tuido-core::protocol`; binaries depend only on `tuido-core`.
- Schema changes go in a new numbered migration; never edit `0001_init.sql`.
- Tests never mutate process env and never touch the real `~/.tuido`: use `TUIDO_HOME` on spawned children and temp dirs.
- `tuido-mcp` writes nothing to stdout except MCP frames.
- Links only within one list. Stored statuses: `pending`, `in_progress`, `done`. `blocked` is effective only.
- Limits: URL must start with `http://` or `https://`, contain no whitespace, at most 2048 chars. Description at most 64 KiB (65536 bytes). Search limit default 20, max 100.
- Search indexes `title`, `note`, `description`, `url`; tokenizer `unicode61 remove_diacritics 2`; bm25 weights title 10, note 2, description 1, url 1; snippet about 12 tokens.
- Empty string clears `note`, `url` and `description` on update.

## Review Focus

1. **Existing database upgrade** — a real v1 `~/.tuido/tuido.db` with todos (some `blocked`, with notes) must open, keep every row and note, turn `blocked` into `pending`, and have its old todos findable by search. (Task 2: `migrates_v1_blocked_and_indexes_existing`.)
2. **Search input that looks like FTS syntax** — quotes, `*`, `-`, `:`, parentheses, `AND`/`OR`/`NOT`/`NEAR` typed by a person must never error; they're plain words. Accents fold (`café` finds `cafe`). (Task 4: `search_treats_syntax_as_words`, `search_folds_diacritics`.)
3. **Cascaded delete** — deleting a parent removes its children from search results and from every other todo's `blocked_by`, so nothing points at a deleted todo and its dependents unblock. (Task 3: `deleting_blocker_unblocks_and_cascades_links`; Task 4: `search_forgets_deleted_and_updated`.)
4. **Reopening a blocker** — setting a done blocker back to pending must block its dependents again, and refuse starting them. (Task 3: `reopening_blocker_blocks_again`.)
5. **`add_todo` with a refused `blocks`** — when the link would be refused (target missing, target done, would loop), no todo is created. (Task 3: `add_with_refused_blocks_creates_nothing`.)

---

### Task 1: Model and protocol types

**Files:**
- Modify: `crates/tuido-core/src/model.rs`, `crates/tuido-core/src/protocol.rs`, `crates/tuido-core/src/tree.rs` (fixture only)
- Modify (compile only, pass `None`/empty for new fields): `crates/tuido-service/src/{store.rs,server.rs}`, `crates/tuido-service/tests/server.rs`, `crates/tuido-mcp/src/server.rs`, `crates/tuido-cli/src/{commands.rs,tui/mod.rs,tui/app.rs}`

**Interfaces:**
- Produces:
  - `Todo` gains `#[serde(default)] pub url: Option<String>`, `#[serde(default)] pub description: Option<String>`, `#[serde(default)] pub blocked_by: Vec<String>`, `#[serde(default)] pub waiting_on: Vec<String>`.
  - `impl Todo { pub fn effective_status(&self) -> Status }` — `Blocked` iff `status != Done && !waiting_on.is_empty()`, else `status`.
  - `pub fn dependents<'a>(todos: &'a [Todo], id: &str) -> Vec<&'a Todo>` in `model.rs`: todos whose `blocked_by` contains `id`, in input order.
  - `Request::AddTodo` gains `#[serde(default)] url: Option<String>`, `#[serde(default)] description: Option<String>`, `#[serde(default)] blocks: Option<String>`.
  - `Request::UpdateTodo` gains `#[serde(default)] url: Option<String>`, `#[serde(default)] description: Option<String>`.
  - `Request::AddLink { key: ListKey, id: String, blocker_id: String }`, `Request::RemoveLink { key: ListKey, id: String, blocker_id: String }`.
  - `Request::Search { key: ListKey, query: String, #[serde(default)] all_lists: bool, #[serde(default)] include_done: bool, #[serde(default)] limit: Option<u32> }`.
  - `Response::SearchResults { hits: Vec<SearchHit> }`; `pub struct SearchHit { pub key: ListKey, pub id: String, pub title: String, pub status: Status, pub snippet: String }` (in `protocol.rs`; `status` is effective).

- [ ] **Step 1: Write the failing tests** in `model.rs` / `protocol.rs` test modules:

```rust
#[test]
fn effective_status_follows_open_blockers() {
    let mut t = sample_todo(); // status Pending, empty lists
    assert_eq!(t.effective_status(), Status::Pending);
    t.waiting_on = vec!["b".into()];
    assert_eq!(t.effective_status(), Status::Blocked);
    t.status = Status::InProgress;
    assert_eq!(t.effective_status(), Status::Blocked);
    t.status = Status::Done;
    assert_eq!(t.effective_status(), Status::Done);
}

#[test]
fn dependents_lists_todos_waiting_on_id() {
    // a.blocked_by = ["x"], b.blocked_by = [], c.blocked_by = ["y","x"]
    assert_eq!(ids(dependents(&[a, b, c], "x")), ["a", "c"]);
}

#[test]
fn old_todo_json_parses_with_defaults() {
    // JSON of a Todo without url/description/blocked_by/waiting_on
    let t: Todo = serde_json::from_str(OLD_TODO_JSON).unwrap();
    assert!(t.url.is_none() && t.description.is_none());
    assert!(t.blocked_by.is_empty() && t.waiting_on.is_empty());
}

#[test]
fn search_and_link_wire() {
    let e: Envelope = serde_json::from_str(
        r#"{"id":1,"actor":"u","req":{"type":"Search","key":{"project":"p","branch":"main"},"query":"oauth"}}"#,
    ).unwrap();
    assert!(matches!(e.req, Request::Search { all_lists: false, include_done: false, limit: None, .. }));
    let add_link = Request::AddLink { key: key(), id: "a".into(), blocker_id: "b".into() };
    let json = serde_json::to_value(&add_link).unwrap();
    assert_eq!(json["type"], "AddLink");
    assert_eq!(json["blocker_id"], "b");
    // an old AddTodo without url/description/blocks still parses
    let old: Request = serde_json::from_str(
        r#"{"type":"AddTodo","key":{"project":"p","branch":null},"parent_id":null,"title":"t","note":null}"#,
    ).unwrap();
    assert!(matches!(old, Request::AddTodo { blocks: None, url: None, description: None, .. }));
}
```

- [ ] **Step 2: Run** `cargo test -p tuido-core` — Expected: compile errors (fields, variants, functions missing).
- [ ] **Step 3: Implement** the Interfaces above. Then fix every `Todo { .. }` literal and every `Request::AddTodo`/`UpdateTodo` construction across the workspace (`grep -rn "Todo {$\|Request::AddTodo\|Request::UpdateTodo" crates`) by adding the new fields as `None` / `Vec::new()`. In `tuido-service/src/server.rs` `execute`, bind the new fields with `..` for now and return `ServiceError::Invalid("not yet supported")` for `AddLink`, `RemoveLink`, `Search` (Task 5 replaces these). No behavior change elsewhere.
- [ ] **Step 4: Run** the four done-commands — Expected: all pass.
- [ ] **Step 5: Commit** `feat(core): link, url, description and search types in model and protocol`.

---

### Task 2: Migration 0002, URL and description in the store

**Files:**
- Create: `crates/tuido-service/migrations/0002_links_url_description_search.sql`
- Modify: `crates/tuido-service/src/store.rs`

**Interfaces:**
- Consumes: Task 1 `Todo` fields.
- Produces:
  - `MIGRATIONS` has two entries; `schema_version()` returns 2.
  - `Store::add_todo(&mut self, key: &ListKey, new: NewTodo<'_>, actor: &str) -> Result<Todo>` with `pub struct NewTodo<'a> { pub parent_id: Option<&'a str>, pub title: &'a str, pub note: Option<&'a str>, pub url: Option<&'a str>, pub description: Option<&'a str>, pub blocks: Option<&'a str> }` (`blocks` is ignored until Task 3). Replaces the old positional signature; update callers.
  - `Store::update_todo(&mut self, key: &ListKey, id: &str, ch: TodoChanges<'_>, actor: &str) -> Result<Todo>` with `pub struct TodoChanges<'a> { pub title: Option<&'a str>, pub note: Option<&'a str>, pub status: Option<Status>, pub url: Option<&'a str>, pub description: Option<&'a str> }`, `#[derive(Default)]`.
  - `fn clean_url(u: &str) -> Result<Option<String>>` and `fn clean_description(d: &str) -> Result<Option<String>>` (empty → `None`).
  - `TODO_COLS` includes `url, description`; `todo_from_row` reads them.

The migration, exactly (my call over the spec's "external content" phrasing: a self-contained FTS5 table keyed by an `id UNINDEXED` column, because `todos` has a TEXT primary key and its implicit rowid may change on `VACUUM`, which would silently corrupt an external-content index):

```sql
ALTER TABLE todos ADD COLUMN url TEXT;
ALTER TABLE todos ADD COLUMN description TEXT;
UPDATE todos SET status = 'pending' WHERE status = 'blocked';

CREATE TABLE todo_links (
  blocked_id TEXT NOT NULL REFERENCES todos(id) ON DELETE CASCADE,
  blocker_id TEXT NOT NULL REFERENCES todos(id) ON DELETE CASCADE,
  created_at TEXT NOT NULL,
  created_by TEXT NOT NULL,
  PRIMARY KEY (blocked_id, blocker_id)
);
CREATE INDEX todo_links_blocker ON todo_links(blocker_id);

CREATE VIRTUAL TABLE todos_fts USING fts5(
  id UNINDEXED, title, note, description, url,
  tokenize = 'unicode61 remove_diacritics 2'
);
CREATE TRIGGER todos_fts_insert AFTER INSERT ON todos BEGIN
  INSERT INTO todos_fts (id, title, note, description, url)
  VALUES (new.id, new.title, new.note, new.description, new.url);
END;
CREATE TRIGGER todos_fts_delete AFTER DELETE ON todos BEGIN
  DELETE FROM todos_fts WHERE id = old.id;
END;
CREATE TRIGGER todos_fts_update AFTER UPDATE OF title, note, description, url ON todos BEGIN
  DELETE FROM todos_fts WHERE id = old.id;
  INSERT INTO todos_fts (id, title, note, description, url)
  VALUES (new.id, new.title, new.note, new.description, new.url);
END;
INSERT INTO todos_fts (id, title, note, description, url)
  SELECT id, title, note, description, url FROM todos;
```

- [ ] **Step 1: Write the failing tests** in `store.rs` tests:

```rust
#[test]
fn migrates_v1_blocked_and_indexes_existing() {
    // Build a v1 db by hand: execute 0001_init.sql, set user_version 1,
    // insert a list and a todo with status 'blocked', note 'need secret',
    // title 'OAuth callback'. Then Store::open it.
    assert_eq!(store.schema_version().unwrap(), 2);
    let (_, todos) = store.get_list(&key).unwrap();
    assert_eq!(todos[0].status, Status::Pending);
    assert_eq!(todos[0].note.as_deref(), Some("need secret"));
    let n: i64 = store.conn.query_row(
        "SELECT count(*) FROM todos_fts WHERE todos_fts MATCH 'oauth'", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 1);
}

#[test]
fn url_and_description_round_trip_and_clear() {
    let t = add(&mut s, NewTodo { title: "x", url: Some("https://github.com/o/r/issues/1"),
                                  description: Some("long text"), ..NewTodo::default() });
    assert_eq!(t.url.as_deref(), Some("https://github.com/o/r/issues/1"));
    let t = s.update_todo(&k, &t.id, TodoChanges { url: Some(""), description: Some(""), ..Default::default() }, "a").unwrap();
    assert!(t.url.is_none() && t.description.is_none());
    // and get_list agrees
}

#[test]
fn bad_url_and_oversized_description_are_invalid() {
    for bad in ["ftp://x", "github.com/x", "https://a b", &format!("https://{}", "a".repeat(2048))] {
        assert!(matches!(add_url(&mut s, bad), Err(ServiceError::Invalid(_))), "{bad}");
    }
    let big = "a".repeat(65537);
    assert!(matches!(add_desc(&mut s, &big), Err(ServiceError::Invalid(_))));
    assert!(add_desc(&mut s, &"a".repeat(65536)).is_ok());
}

#[test]
fn setting_blocked_is_refused() {
    let e = s.update_todo(&k, &t.id, TodoChanges { status: Some(Status::Blocked), ..Default::default() }, "a");
    assert!(matches!(e, Err(ServiceError::Invalid(m)) if m.contains("blocker")));
}

#[test]
fn description_change_logs_without_text() {
    // update description to "secret plan"; latest activity summary
    // contains "description" and does not contain "secret plan".
}
```

Give `NewTodo` `#[derive(Default)]` (title defaults to `""`, which `clean_title` rejects, so tests always set it). Update the existing store tests to the new signatures.

- [ ] **Step 2: Run** `cargo test -p tuido-service --lib` — Expected: compile errors, then (after stubbing signatures) the new tests fail.
- [ ] **Step 3: Implement** the migration file, `MIGRATIONS` entry, new signatures, URL/description validation, the `Blocked` refusal (message: `blocked comes from links: add a blocker todo instead`), and activity summaries that name `url` / `description` as changed fields without their text. Update `server.rs` call sites to build `NewTodo` / `TodoChanges` from the request.
- [ ] **Step 4: Run** the four done-commands — Expected: all pass.
- [ ] **Step 5: Commit** `feat(service): migration 0002, url and description fields`.

---

### Task 3: Links and effective status in the store

**Files:**
- Modify: `crates/tuido-service/src/store.rs`

**Interfaces:**
- Consumes: Task 2 `NewTodo.blocks`, `todo_links` table.
- Produces:
  - `Store::add_link(&mut self, key: &ListKey, id: &str, blocker_id: &str, actor: &str) -> Result<Todo>` — returns the blocked todo, hydrated.
  - `Store::remove_link(&mut self, key: &ListKey, id: &str, blocker_id: &str, actor: &str) -> Result<Todo>`.
  - `fn hydrate(conn: &Connection, todos: &mut [Todo]) -> Result<()>` — fills `blocked_by` (link `created_at` order, then `blocker_id`) and `waiting_on` (those whose blocker's stored status ≠ `done`). Every `Todo` the store returns goes through it (`get_list`, `add_todo`, `update_todo`, `move_todo`, `add_link`, `remove_link`).
  - `fn link(tx: &Connection, list_id: &str, id: &str, blocker_id: &str, actor: &str) -> Result<bool>` — shared by `add_link` and `add_todo { blocks }`; `Ok(false)` when the link already existed. Rules, in this order: both exist in `list_id` else `NotFound`; `id == blocker_id` → `Invalid`; blocked todo stored `done` → `Invalid` ("reopen it first"); a path of existing links from `blocker_id` reaches `id` (DFS over `todo_links` within the list) → `Invalid` ("would create a loop"); existing row → no-op; else insert and log `linked` on `id`: `"<blocked title>" now waits on "<blocker title>"`.
  - `update_todo` refuses `status` `InProgress` or `Done` when the todo's `waiting_on` is non-empty: `Invalid("waiting on: \"<title>\", \"<title>\"")`. `Pending` is always allowed.
  - `add_todo` with `blocks: Some(target)`: inserts the new todo and calls `link(target, new.id)` in the same transaction; any error rolls back both.
  - `remove_link` on a missing link → `NotFound`; logs `unlinked`: `"<blocked>" no longer waits on "<blocker>"`.

- [ ] **Step 1: Write the failing tests**:

```rust
#[test]
fn link_blocks_until_blocker_done() {
    let (a, b) = (add(&mut s, "A"), add(&mut s, "B"));
    let a2 = s.add_link(&k, &a.id, &b.id, "x").unwrap();
    assert_eq!(a2.blocked_by, [b.id.clone()]);
    assert_eq!(a2.waiting_on, [b.id.clone()]);
    assert_eq!(a2.effective_status(), Status::Blocked);
    set_status(&mut s, &b.id, Status::Done);
    let a3 = find(&s, &a.id);
    assert_eq!(a3.blocked_by, [b.id.clone()]);
    assert!(a3.waiting_on.is_empty());
    assert_eq!(a3.effective_status(), Status::Pending);
}

#[test]
fn starting_or_finishing_blocked_todo_is_refused() {
    // a waits on b ("Get secret"); InProgress and Done refused with message
    // containing "Get secret"; Pending accepted.
}

#[test]
fn in_progress_todo_gaining_blocker_resumes_after() {
    // a in_progress; link a→b; effective Blocked, stored InProgress;
    // b done → effective InProgress.
}

#[test]
fn reopening_blocker_blocks_again() {
    // a waits on b; b done; b back to pending → a effective Blocked,
    // and setting a InProgress is refused again.
}

#[test]
fn link_rules() {
    // self → Invalid; a→b then b→a → Invalid (loop); a→b, b→c, c→a → Invalid;
    // duplicate a→b → Ok, blocked_by still len 1, only one "linked" activity;
    // done a gaining a blocker → Invalid; blocker in another list → NotFound;
    // parent waiting on its own child → Ok (links ignore the tree).
}

#[test]
fn remove_link_unblocks_and_missing_is_not_found() {}

#[test]
fn deleting_blocker_unblocks_and_cascades_links() {
    // p has child c; a waits on c; delete p → a.blocked_by empty, a Pending;
    // SELECT count(*) FROM todo_links = 0.
}

#[test]
fn add_with_blocks_creates_and_links() {
    // stuck = add "OAuth callback"; new = add_todo(NewTodo{title:"Get secret", blocks: Some(stuck.id)})
    // find(stuck).waiting_on == [new.id]
}

#[test]
fn add_with_refused_blocks_creates_nothing() {
    // blocks = missing id → NotFound; blocks = done todo → Invalid;
    // in both cases the list's todo count is unchanged.
}

#[test]
fn link_activity_names_both_titles() {}
```

- [ ] **Step 2: Run** `cargo test -p tuido-service --lib` — Expected: the new tests fail (functions missing / assertions).
- [ ] **Step 3: Implement** the Interfaces above.
- [ ] **Step 4: Run** the four done-commands — Expected: all pass.
- [ ] **Step 5: Commit** `feat(service): blocked-by links with loop checks; blocked status derived from links`.

---

### Task 4: Full-text search in the store

**Files:**
- Modify: `crates/tuido-service/src/store.rs`

**Interfaces:**
- Consumes: Task 2 `todos_fts`, Task 3 `hydrate`.
- Produces:
  - `pub fn fts_query(input: &str) -> Option<String>` — split on Unicode whitespace; skip words with no alphanumeric character (they produce no tokens, and an empty phrase is an FTS5 error); for each remaining word, double every `"` and emit `"word"*`; join with ` AND `; `None` when no words remain.
  - `Store::search(&self, key: &ListKey, query: &str, all_lists: bool, include_done: bool, limit: u32) -> Result<Vec<SearchHit>>` — `Invalid("search query is empty")` when `fts_query` is `None`. SQL shape: `todos_fts` joined to `todos` on `id` and `lists` on `list_id`; `WHERE todos_fts MATCH ?`; when not `all_lists`, `AND lists.project = ? AND lists.branch IS ?` (no list yet → empty result); when not `include_done`, `AND todos.status != 'done'`; `ORDER BY bm25(todos_fts, 0.0, 10.0, 2.0, 1.0, 1.0)`; `LIMIT ?`. Snippet: `snippet(todos_fts, -1, '[', ']', '…', 12)`. `status` in each hit is effective (hydrate the matched todos).

- [ ] **Step 1: Write the failing tests**:

```rust
#[test]
fn fts_query_quotes_and_prefixes() {
    assert_eq!(fts_query("oauth secr").as_deref(), Some(r#""oauth"* AND "secr"*"#));
    assert_eq!(fts_query(r#"say "hi""#).as_deref(), Some(r#""say"* AND """hi"""*"#));
    assert_eq!(fts_query("   "), None);
    assert_eq!(fts_query("\" * -"), None);
}

#[test]
fn search_matches_every_field_by_prefix() {
    // todos: title "OAuth callback"; note "needs secret"; description "rotate tokens";
    // url "https://github.com/o/r/issues/42". Queries "oauth", "secr", "rotat",
    // "issues 42" each return exactly the matching todo.
}

#[test]
fn search_ranks_title_over_description() {
    // A title "deploy pipeline"; B description "deploy" (title "other").
    // search("deploy")[0].id == A.id
}

#[test]
fn search_scope_and_done_filter() {
    // main: open "alpha one", done "alpha two"; feature: open "alpha three".
    // this list, default → ["alpha one"]; include_done → both main hits;
    // all_lists → "alpha one" and "alpha three", each hit.key is its own list.
}

#[test]
fn search_treats_syntax_as_words() {
    for q in [r#"""#, "*", "-x", "a:b", "(x", "AND", "OR NOT", "NEAR(a b)", r#"title:"x"#] {
        // Never a SQLite error: results, or Invalid when no words remain.
        let r = s.search(&k, q, false, false, 20);
        assert!(!matches!(r, Err(ServiceError::Sqlite(_))), "{q}: {r:?}");
    }
    assert!(s.search(&k, "-x", false, false, 20).is_ok());
    assert!(matches!(s.search(&k, "  ", false, false, 20), Err(ServiceError::Invalid(_))));
}

#[test]
fn search_folds_diacritics() {
    // title "Café menu" found by "cafe"; title "naive" found by "naïve".
}

#[test]
fn search_forgets_deleted_and_updated() {
    // rename "alpha" → "beta": "alpha" no hits, "beta" one hit;
    // parent "gamma" with child "gamma child": delete parent → "gamma" no hits.
}

#[test]
fn search_hit_shows_snippet_and_effective_status() {
    // a "OAuth callback" waits on b; hit for "oauth": status Blocked,
    // snippet contains "[OAuth]".
}

#[test]
fn search_respects_limit() {}
```

- [ ] **Step 2: Run** `cargo test -p tuido-service --lib` — Expected: the new tests fail.
- [ ] **Step 3: Implement** the Interfaces above.
- [ ] **Step 4: Run** the four done-commands — Expected: all pass.
- [ ] **Step 5: Commit** `feat(service): full-text search over title, note, description and url`.

---

### Task 5: Server dispatch for links and search

**Files:**
- Modify: `crates/tuido-service/src/server.rs`, `crates/tuido-service/tests/server.rs`

**Interfaces:**
- Consumes: Tasks 2–4 store API.
- Produces: `execute` handles `AddLink`/`RemoveLink` → `changed(key, todo)` (`Response::Todo` + `Event::TodoChanged` for the blocked todo); `Search` → `Response::SearchResults`, no event; `limit.unwrap_or(SEARCH_DEFAULT).min(SEARCH_MAX)` with `const SEARCH_DEFAULT: u32 = 20; const SEARCH_MAX: u32 = 100;`. `AddTodo`/`UpdateTodo` pass the new fields through.

- [ ] **Step 1: Write the failing tests** in `tests/server.rs`, using the existing harness:

```rust
#[tokio::test]
async fn links_and_search_over_the_socket() {
    // add "OAuth callback" (a), then AddTodo{title:"Get secret", blocks: Some(a.id)}
    // GetList: a.waiting_on == [b.id]; a.effective_status() == Blocked
    // UpdateTodo a status InProgress → Err code Invalid
    // Search{query:"secret"} → one hit, title "Get secret"
    // RemoveLink a←b → Todo with empty blocked_by
    // RemoveLink again → Err code NotFound
}

#[tokio::test]
async fn subscriber_sees_link_change() {
    // subscribe; AddLink → TodoChanged whose todo.id == blocked id and
    // todo.blocked_by contains the blocker
}

#[tokio::test]
async fn search_limit_is_capped() {
    // add 105 todos titled "item N"; Search{limit: Some(1000)} → 100 hits;
    // Search{limit: None} → 20 hits
}
```

- [ ] **Step 2: Run** `cargo test -p tuido-service --test server` — Expected: FAIL ("not yet supported").
- [ ] **Step 3: Implement** the Interfaces above (remove Task 1's placeholders).
- [ ] **Step 4: Run** the four done-commands — Expected: all pass.
- [ ] **Step 5: Commit** `feat(service): serve links and search`.

---

### Task 6: MCP tools

**Files:**
- Modify: `crates/tuido-mcp/src/server.rs`, `crates/tuido-mcp/tests/stdio.rs`

**Interfaces:**
- Consumes: Task 1 protocol, `dependents`, `effective_status`.
- Produces:
  - `StatusArg` drops `Blocked` (accepts `pending`, `in_progress`, `done`).
  - `AddArgs` gains `url`, `description`, `blocks` (doc: "Id of an existing todo that must wait for this new one. Use this when you are stuck: describe what would unblock the stuck todo as the new todo."). `UpdateArgs` gains `url`, `description` (empty clears).
  - Tools `add_blocker(id, blocker_id, branch?, actor?)`, `remove_blocker(id, blocker_id, branch?, actor?)` → `AddLink`/`RemoveLink`.
  - Tool `get_todo(id, branch?)`: `GetList`, then one todo as JSON: every compact field plus `note`, `description`, `url`, `created_by`, `created_at`, `updated_at`, `waits_on: [{id, title, status}]` (from `blocked_by`, effective status) and `blocks: [{id, title, status}]` (from `dependents`). Unknown id → tool error `no todo <id> in this list`.
  - Tool `search_todos(query, all_lists?, include_done?, limit?, branch?)` → `Search`; output `{"hits":[{id,title,status,snippet, list?}]}` where `list` is `"<display_name> @ <branch>"` only for hits whose key differs from the request's key.
  - `fn compact_todo(t: &Todo) -> serde_json::Value`: `id`, `title`, `status` (effective), `updated_by`, and when present `note`, `url`, `waiting_on`, `blocked_by`, `has_description: true`. `compact(node)` = `compact_todo` + `children`. `render(Response::Todo)` uses `{"todo": compact_todo(..)}`.
  - Instructions text replaces "and mark it blocked with a note explaining why when you cannot proceed." with: "When you can't proceed, add a todo describing what would unblock it, with blocks set to the stuck todo's id; blocked status comes only from these links, and a blocked todo can't be started. Put a todo's detail in description and keep note to one line. Use search_todos before adding a todo that may already exist."
  - `update_todo` description: "Change a todo's title, note, description, url or status. Mark in_progress when starting and done when finished. You can't set blocked; add a blocker instead."
  - `list_todos` description mentions `waiting_on`, `blocked_by`, `url`, `has_description`, and `get_todo` for the full description.

- [ ] **Step 1: Write the failing tests**: in `server.rs` tests —

```rust
#[test]
fn compact_shows_effective_status_and_new_fields() {
    // todo stored Pending, waiting_on ["b"], blocked_by ["b"], url Some, description Some("long")
    // compact_todo: status "blocked", waiting_on ["b"], blocked_by ["b"], url present,
    // has_description true, no "description" key, no list_id/created_at.
}

#[test]
fn write_tools_return_compact_todo() {
    let r = render(Response::Todo { todo: todo("p", None) });
    // v["todo"]["id"] == "p"; v["todo"].get("list_id").is_none(); no "created_at"
}

#[test]
fn todo_detail_lists_waits_on_and_blocks_with_titles() {
    // a waits on b; c waits on a. detail(a): waits_on [{id:"b",title:"t-b",..}],
    // blocks [{id:"c",..}], description present.
}

#[test]
fn status_arg_rejects_blocked() {
    assert!(serde_json::from_str::<StatusArg>(r#""blocked""#).is_err());
}
```

  In `tests/stdio.rs`, the expected names become `["add_blocker","add_todo","delete_todo","get_activity","get_todo","list_todos","move_todo","remove_blocker","search_todos","update_todo"]`, and the instructions check also asserts `contains("blocks")`.

- [ ] **Step 2: Run** `cargo test -p tuido-mcp` — Expected: FAIL.
- [ ] **Step 3: Implement** the Interfaces above; pull the `get_todo` JSON into `fn todo_detail(todos: &[Todo], id: &str) -> Option<serde_json::Value>` so it is unit-tested without a service.
- [ ] **Step 4: Run** the four done-commands — Expected: all pass.
- [ ] **Step 5: Commit** `feat(mcp): blocker, detail and search tools; compact write output`.

---

### Task 7: CLI commands and the editor helper

**Files:**
- Create: `crates/tuido-cli/src/editor.rs`
- Modify: `crates/tuido-cli/Cargo.toml` (`tempfile = { workspace = true }` under `[dependencies]`), `crates/tuido-cli/src/{main.rs,cli.rs,commands.rs}`, `crates/tuido-cli/tests/cli.rs`

**Interfaces:**
- Consumes: Task 1 protocol, `dependents`, `effective_status`.
- Produces:
  - `editor::edit_with(editor: &str, initial: &str) -> anyhow::Result<Option<String>>` — writes `initial` to a `tempfile` with suffix `.md`, runs `editor` split on whitespace with the file path appended (stdio inherited), fails if it exits non-zero, returns `None` if the content is unchanged, else `Some(new)` with one trailing newline trimmed. `editor::edit(initial) -> Result<Option<String>>` calls it with `$EDITOR` or `vi`.
  - `Command::Add` gains `--blocks <ID>`, `--url <URL>`, `--description <TEXT>`.
  - `Command::Block { id: String, blocker: String }`, `Command::Unblock { id, blocker }` (both resolved with `resolve_id`) → `AddLink`/`RemoveLink`; print `"<title>" now waits on "<title>"` / `no longer waits on`.
  - `Command::Show { id }` → `render_show(todos: &[Todo], id: &str) -> String`: lines `title`, `status: <effective>`, `id: <full id>`, `url:` (if any), `waits on:` (titles with glyphs, if any), `blocks:` (titles, if any), `note:` (if any), a blank line, then the description (if any).
  - `Command::Describe { id, text: Option<String> }`: with text → set it; else when stdin is not a terminal (`std::io::IsTerminal`) read all of stdin; else `editor::edit(current)`, and `None` from the editor prints `unchanged` and sends nothing.
  - `Command::Search { words: Vec<String> (required, num_args 1..), #[arg(long)] all: bool, #[arg(long)] done: bool }` → `render_hits(hits: &[SearchHit], current: &ListKey) -> String`: `<glyph> <title>  <short id>  <snippet>`, plus `  (<display_name> @ <branch>)` when the hit's key ≠ `current`. No hits prints `no matches`.
  - `render_ls`: glyph from `effective_status()`; blocked rows append `  waiting on: <title>, <title>`; rows with a URL append `  <url>`.

- [ ] **Step 1: Write the failing tests** (unit tests in `commands.rs`, `editor.rs`, `cli.rs`):

```rust
#[test]
fn edit_with_runs_editor_and_detects_change() {
    assert_eq!(edit_with("sed -i s/old/new/", "old text\n").unwrap().as_deref(), Some("new text"));
    assert_eq!(edit_with("true", "same").unwrap(), None);
    assert!(edit_with("false", "x").is_err());
}

#[test]
fn ls_shows_blocked_with_waiting_on_and_url() {
    // a waits on b ("Get secret", pending); a has url
    // line for a: starts "[!] ", contains "waiting on: Get secret", ends with the url
}

#[test]
fn show_lists_relations_and_description() {}

#[test]
fn hits_mark_other_lists() {}

#[test]
fn parses_new_commands() {
    // add x --blocks a --url https://e.x --description d; block a b; unblock a b;
    // show a; describe a; describe a "text"; search oauth secret --all --done
}
```

  In `tests/cli.rs` (real binaries, `TUIDO_HOME` temp dir, service auto-started by the CLI; kill it at the end via the pid in `serve.lock` as `tests/autostart.rs` does):

```rust
#[test]
fn block_search_describe_end_to_end() {
    // tuido add "OAuth callback"; tuido add "Get secret" --blocks <id>;
    // tuido ls contains "[!] OAuth callback" and "waiting on: Get secret";
    // tuido done <oauth id> fails with "waiting on";
    // echo "rotate keys" | tuido describe <secret id>;  tuido search rotate → contains "Get secret";
    // tuido show <secret id> contains "rotate keys" and "blocks:"
}
```

- [ ] **Step 2: Run** `cargo test -p tuido-cli` — Expected: FAIL.
- [ ] **Step 3: Implement** the Interfaces above.
- [ ] **Step 4: Run** the four done-commands — Expected: all pass.
- [ ] **Step 5: Commit** `feat(cli): block, unblock, show, describe, search; ls shows waiting on`.

---

### Task 8: TUI changes for links, URL and description

**Files:**
- Modify: `crates/tuido-cli/src/tui/{app.rs,ui.rs,mod.rs}`

**Interfaces:**
- Consumes: Task 7 `editor::edit`; Task 1 fields.
- Produces:
  - `InputPurpose` gains `AddBlocker { blocks: String, parent_id: Option<String> }` and `EditUrl { id: String }`.
  - `Action` gains `AddBlocker { blocks: String, parent_id: Option<String>, title: String }`, `SetUrl { id: String, url: String }` (empty allowed: clears), `OpenUrl { url: String }`, `EditDescription { id: String, current: String }`.
  - Keys (normal mode): `b` → `Input AddBlocker` with `blocks` = selected id and `parent_id` = selected's parent; `u` → `Input EditUrl` prefilled with the current URL; Enter on `EditUrl` emits `SetUrl` even when the buffer is empty; `o` → `OpenUrl` or, with no URL, `message = "no url on this todo"`; `E` → `EditDescription`.
  - `next_status` unchanged; `space` still sends the next stored status (the service refuses it for blocked todos and the footer shows the error).
  - `ui::row`: glyph and colour from `effective_status()`; after the title, `≡` if description, `↗` if URL, then for blocked rows ` ⧗ waiting on: <titles>` (dim). The tree passes the titles via a lookup the row can use (`App` builds `HashMap<String, String>` of id → title in `set_snapshot`).
  - `KEYS = "q quit  j/k move  space status  a add  b blocker  A child  e edit  d del  ⏎ fold"`.
  - `mod.rs`: `perform` maps `AddBlocker` → `AddTodo { blocks: Some(..), parent_id, title, .. }` and `SetUrl` → `UpdateTodo { url: Some(..) }`. `OpenUrl` is handled in the main loop: spawn `xdg-open` (Linux) / `open` (macOS) with null stdio and reap it on a thread. `EditDescription` is handled in the main loop: set a shared `Arc<AtomicBool>` that pauses the input thread (the input thread uses `event::poll(Duration::from_millis(50))` before `event::read()` and skips reading while paused), `ratatui::restore()`, `editor::edit(&current)` on `spawn_blocking`, `ratatui::init()` again, clear the pause, then send `UpdateTodo { description: Some(new) }` when it changed; errors go to the footer.

- [ ] **Step 1: Write the failing tests** in `app.rs` tests (extend the `sample()` fixture with one todo waiting on another and one with a URL):

```rust
#[test]
fn b_adds_blocker_for_selected() {
    // select "OAuth callback" (parent p); press b, type "Get secret", Enter →
    // Action::AddBlocker { blocks: oauth_id, parent_id: Some("p"), title: "Get secret" }
}

#[test]
fn u_edits_url_and_empty_clears() {
    // select todo with url U: press u → Input EditUrl with buffer U;
    // clear the buffer, Enter → Action::SetUrl { id, url: "" }
}

#[test]
fn o_opens_url_or_says_none() {}

#[test]
fn shift_e_edits_description() {
    // → Action::EditDescription { id, current: "" } for a todo without description
}

#[test]
fn snapshot_builds_title_lookup() {}
```

  In `ui.rs`, add a render test with `ratatui::backend::TestBackend` (80×12) asserting the buffer contains `[!] OAuth callback`, `⧗ waiting on: Get secret`, and `↗`.

- [ ] **Step 2: Run** `cargo test -p tuido-cli` — Expected: FAIL.
- [ ] **Step 3: Implement** the Interfaces above.
- [ ] **Step 4: Run** the four done-commands — Expected: all pass. Then a manual check in an `hc` terminal with a temp `TUIDO_HOME`: `b` creates a blocker and the row turns red with "waiting on"; `E` opens `$EDITOR` and the TUI comes back intact with keys working; `o` opens a URL.
- [ ] **Step 5: Commit** `feat(tui): blocked rows, url and description markers, b/u/o/E keys`.

---

### Task 9: Docs and roadmap

**Files:**
- Modify: `docs/data-model.md`, `docs/protocol.md`, `docs/mcp-tools.md`, `docs/cli-and-tui.md`, `AGENTS.md`, `README.md` (feature list, if it lists features)
- External: wiki `Roadmap.md` (https://github.com/OpenHATOS/tuido.wiki.git)

- [ ] **Step 1:** Update the docs to the spec's rules as built: schema v2 (`url`, `description`, `todo_links`, `todos_fts` and why it's not external-content), effective vs stored status, link rules, URL/description limits, search syntax (words, prefix, all required, scope, done filter), the new requests/responses with JSON examples, the 10 MCP tools and the new instructions, CLI commands, TUI keys (`b`, `u`, `o`, `E`) and markers. `AGENTS.md` "Using tuido while you work": replace "mark blocked with a note" with the blocker-todo rule, add description/search guidance.
- [ ] **Step 2:** Clone the wiki into the scratchpad, add to `Roadmap.md` "TUI: link picker (link and unlink existing todos)" and "TUI: help screen listing every key", commit, push.
- [ ] **Step 3: Run** the four done-commands — Expected: all pass. Check every doc link resolves (`grep -o '](docs/[^)]*)' README.md` and each file exists).
- [ ] **Step 4: Commit** `docs: links, url, description and search`.
