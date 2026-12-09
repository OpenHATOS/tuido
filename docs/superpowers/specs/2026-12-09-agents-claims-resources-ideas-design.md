# tuido — agent registry, task claims, shared resources, and the Ideas tab

Status: draft for user review (2026-12-09). Follows the dependency-links
design (plans A, B, C); delivered as plans D, E, F after C.

## Intent and why

The user runs several coding agents at once in herdr-core (`hc`) terminals,
often more than one on the same branch, sharing one tuido list. Three things
go wrong today:

1. **Agents step on each other's tasks.** Nothing stops two agents starting
   the same todo, or one agent finishing another's.
2. **Agents step on each other's hardware.** Some resources only one agent
   can use at a time — the user's example is a Raspberry Pi used for tests.
   Two agents running tests on it at once break both runs.
3. **Ideas for "the next turn" get lost or interrupt.** While an agent works,
   the user often thinks of what it should do next. Today they type it into
   a text editor and paste it later, or interrupt the agent, or ask it to
   remember. They want to type ideas into tuido, have a fresh agent
   brainstorm them into tasks with them, and have the tasks reach a working
   agent when it next goes idle — without waiting on, or interrupting, the
   agent that's busy.

So this adds:

- An **agent registry**: each MCP connection registers, with its herdr
  terminal, tab and space when it runs in `hc`. Clean shutdown deregisters;
  a garbage collector uses `hc` (and a heartbeat timeout) to find agents
  that vanished.
- **Task claims**: starting a todo claims it for that agent, a hard lock
  while the agent is alive, released when the agent goes away.
- **Shared resources**: named, global semaphores that agents acquire and
  release, with a first-come queue and a nudge when it's your turn.
- An **Ideas tab** (this replaces plan B's Notes tab in purpose, reusing its
  storage and editor): type freely, press Esc or Send, and a *new* `hc`
  agent opens to brainstorm the draft into tasks with the user. When it
  finishes, the draft is archived and cleared, and the first idle working
  agent on the branch is nudged about the new tasks.

## Decisions the user made

- Ideas and the planned Notes tab are the same thing; the idea simply
  wasn't fleshed out when Notes was designed.
- **Delivery to idle agents: nudge via `hc`** (type a short prompt into the
  agent's terminal when it goes idle), **with a tool-reply footer as the
  fallback** for agents not in `hc`. **The first idle agent** gets it.
- **Claims are a hard lock**, refused for other agents, **with a user
  override** (TUI/CLI). **Starting a task claims it.**
- **Shared resources: queue and nudge** — a busy resource queues the
  requester and nudges it when granted.
- **Ideas flow:** type as much or as little as wanted; Esc (or a mouse
  button) sends the draft to a **new** `hc` agent that runs the
  brainstorming process interactively with the user. Brainstorming never
  reuses an existing agent. Once sending starts, the draft is **locked**
  (no edits). When the helper has added/updated tasks and finishes, the
  draft is **archived** (kept in the DB, cleared in the UI) so the user can
  start the next one.
- **Approach 1:** all of this lives in `tuido-service` (state in SQLite, an
  `hc` integration module that shells out to the `hc` CLI), not in a
  separate bridge process and not in each `tuido-mcp`.
- (Process note, not a product rule: in the session that wrote this
  design, the planner appended new plans and left existing todos alone.)

## Goals

- The service knows which agents are connected, on which list, and (in
  `hc`) which terminal, tab and space ("where", e.g. `tuido / 3`).
- An agent's claims and resource holds survive as long as the agent lives,
  however long it goes without calling tuido.
- A vanished agent's claims and holds are released within 5 minutes without
  `hc`, and within seconds with `hc`.
- No two agents can both work a todo; the user can always override.
- An agent waiting for a resource doesn't poll; in `hc` it's told when it
  has it, otherwise it sees it in the footer of its next tool reply.
- The user can capture ideas at any time without touching the busy agent,
  and get them turned into tasks with a fresh agent.
- Everything degrades cleanly without `hc`: registry, claims, resources and
  the footer still work; only nudges, fast GC and Send are unavailable.

## Non-goals

- Scheduling: tuido does not assign tasks to agents. It tells an idle agent
  new tasks exist; the agent picks.
- Detecting a hung-but-alive agent (process running, model stuck). Alive
  means the MCP process is running and heartbeating, or `hc` reports the
  terminal live with the agent in the foreground.
- Resources across machines. One service, one machine (as today).
- Permissions or auth between agents. Any local client may act as `user`.
- Running the brainstorming helper without `hc`.

## Anti-goals (failure even if it works)

- A nudge that types into a terminal while the user is typing there, or
  while the agent is mid-turn. (`hc send --if idle` guarantees idle, and
  `hc send` already waits for a person's unfinished draft.)
- A claim or resource stuck forever because an agent died uncleanly.
- The user losing ideas text: a failed or abandoned brainstorm must leave
  the draft intact and editable.
- Token bloat: footers and new tool replies stay one or two short lines.

## Constraints

- AGENTS.md dependency rules: binaries depend only on `tuido-core`;
  `rusqlite` only in the service; no new crates needed for `hc` (it's a
  subprocess, via `tokio::process`).
- Protocol types only in `tuido_core::protocol`, documented in
  `docs/protocol.md`. New schema is new migration files, numbered after
  whatever plans B and C ship (B reserves `0003_notes.sql`).
- No panics on runtime paths; `hc` failures (missing binary, non-zero exit,
  bad JSON) are logged and treated as "no hc", never fatal.
- Tests never touch the real `~/.tuido` or a real `hc`: the `hc` module sits
  behind a trait with a fake for tests; the binary path comes from config.
- The MCP server opens a connection per request today (no persistent
  connection), so liveness can't come from a socket closing.

## Approaches considered

1. **In `tuido-service` (chosen).** State in SQLite; an `hc` module in the
   service runs `hc events --json`, `hc get --json`, `hc send`, `hc run`.
   The service is the one long-lived process and the single writer, so it's
   the right judge of liveness and leases. Cost: the service knows about
   `hc`, contained in one module and disabled when `hc` is absent.
2. **Separate `tuido-herdr` bridge binary.** Keeps the service unaware of
   `hc`, but adds a third process to supervise; when it isn't running,
   nudges and fast GC silently stop.
3. **Each `tuido-mcp` watches its own terminal.** Rejected: a process can't
   report its own death, and nobody is left to spawn helpers when no agent
   is connected.

## Design

### Agents (plan D)

**Identity.** An agent is one `tuido-mcp` process. Its `agent_id` is the
existing `proc_id` (`actor.rs::new_proc_id`). Its actor string is unchanged
(see the open dogfooding todo about `claude-code:` vs `agent:`). Claims and
holds belong to `agent_id`, not the actor string, so two sessions with the
same configured actor don't share locks.

**One session is one worker (user's decision).** Built-in subagents of an
agent session share its MCP process, so they share its `agent_id`, claims
and holds; coordinating them is the session's job. Subagents started
through `hc` have their own terminal and MCP process, so they are separate
agents and lock against each other. No per-call worker identity.

**Register.** On MCP `initialize`, `tuido-mcp` sends
`RegisterAgent { agent_id, actor, key, pid, host_pid, hc_terminal }`, where
`hc_terminal` is `$HC_TERMINAL_ID` if set (herdr sets it in every terminal,
and the MCP process inherits it from the agent). The service stores the
agent and, if it has a terminal and `hc` is enabled, looks it up with
`hc get <t> --json` to fill `hc_space` (`labels."herdr.space"`), `hc_tab`
(`labels."herdr.tab"`) and `hc_where` (`labels.where`). Re-registering the
same `agent_id` updates it.

**Heartbeat.** `tuido-mcp` runs a background task sending
`Heartbeat { agent_id }` every 60 s for its whole life, independent of tool
calls. Every request from an agent also counts as a heartbeat.

**Deregister.** When the MCP stdio transport closes (clean client exit),
`tuido-mcp` sends `DeregisterAgent { agent_id }` before exiting (best effort,
1 s timeout).

**Garbage collection.** An agent becomes **gone** when any of:

- it deregisters;
- `last_seen` is older than **5 minutes** (a service timer checks every 30 s);
- its **host process** has exited. `RegisterAgent` sends `host_pid`, the
  parent pid of `tuido-mcp` (the agent program, e.g. `claude`); the service
  checks it with `kill(pid, 0)` on each 30 s tick (and checks the pid's
  start time from `/proc/<pid>/stat` so a reused pid isn't mistaken for the
  agent). This works with or without `hc` and isn't fooled by the agent
  opening an editor or shell escape (my call; replaces a "foreground
  changed" rule, which would release live agents);
- `hc` reports its terminal `state != "live"`.

**Suspend and clock gaps (my call).** `last_seen` is wall-clock UTC. If a
GC tick finds more than `timeout_secs` passed since the *previous tick*
(the machine or service was suspended), it treats every agent as seen at
that moment instead of releasing everyone, and checks again next tick.

**Coming back (my call).** A heartbeat or request from a gone agent
re-registers it silently. It does **not** get its claims or holds back;
its next tool reply carries a footer notice: `tuido: you were timed out —
released claim on "X", hold on "pi"`. If it still wants them it claims
or acquires again like anyone else.

On gone, in one transaction: release its claims (todo status back to
`pending`, activity `"claim released: agent t1k gone"`), drop its resource
holds (granting to the next in queue), remove it from all queues, and mark
it gone (kept for activity/history; pruned after 7 days, my call).

**The `hc` watcher.** When `hc` is enabled, the service runs
`hc events --json` as a child for its lifetime (restart with backoff if it
exits). The first line is a snapshot of all terminals; later lines are
JSON-RPC `event` notifications with `terminal` and `type`. The watcher only
acts on terminals of registered agents. On start, and after each restart,
it reconciles: each registered agent with a terminal is checked with
`hc get`; any not live is gone. It also tracks each agent terminal's
`status.state` (`working`, `done`, `idle` — apps differ; `done` and `idle`
both mean idle) to drive nudges.

`hc` is **enabled** when config `hc.enabled` isn't `false` and the `hc`
binary (config `hc.path`, else PATH) answers `hc server status`. The exact
`hc events` event types for state/status/foreground changes must be
confirmed against `hc` during implementation (builder's job); the snapshot
format above was observed.

**Nudges.** A nudge is `hc send --if idle <terminal> "<text>"` with a one-
line text starting `tuido:`. If `hc` refuses because it isn't idle, the
nudge stays pending and is retried on the agent's next transition to idle.
Every pending nudge is also put in the agent's **footer** (below), so an
agent outside `hc` — or one that called tuido before the nudge landed —
still sees it; a footer delivery marks the nudge delivered so it isn't also
typed. Nudges are stored (`nudges` table) so they survive a service
restart.

**Footer.** Every MCP tool reply to an agent gets one extra trailing line
when it has undelivered nudges, e.g.
`tuido: 3 new tasks from ideas (list_todos) · resource "pi" is yours`.
No line when there is nothing. The service returns pending nudges alongside
each response for that agent (`Response` envelope gets an optional
`notices: Vec<String>`); `tuido-mcp` appends them.

**Claims.**

- Setting `in_progress` by an agent claims the todo for that agent. Setting
  `done` or `pending` releases it. If another agent holds the claim, the
  request is refused (`conflict`: `claimed by t1k (tuido / 3) since 22:14`).
- While claimed, other agents are refused: `UpdateTodo` (any field),
  `MoveTodo`, `DeleteTodo` on that todo. Allowed for others: adding children
  under it, adding/removing links on it, reading it. (My call: planners need
  to link and nest around claimed work.)
- **User override:** requests from the CLI/TUI (no `agent_id` on the
  request) are never refused. The override keys off the absence of an
  `agent_id`, not the actor string, so an agent passing `actor: "user"`
  doesn't bypass locks (my call). A user status
  change releases the claim. The TUI also gets an explicit *unclaim* action
  and the CLI `tuido unclaim <id>`.
- The claiming agent going gone releases as above (status → `pending`).
- `list_todos` shows a claim compactly: `claimed_by: "t1k"` (the `hc` where
  if known, else the agent's actor) on claimed todos only.
- Existing `in_progress` todos at migration time have no claim (unclaimed
  in-progress is allowed; the first agent to touch it claims it).
- The TUI shows a marker on claimed todos with where (`⚑ tuido / 3`).

New protocol (names indicative): `RegisterAgent`, `Heartbeat`,
`DeregisterAgent`, `ListAgents { key | all }`, `Unclaim { key, id }`;
`Event::AgentsChanged`, `Event::ClaimChanged`. MCP: no new tool for claims
(they ride on `update_todo`); `list_agents` added so an agent can see who
else is on the branch. CLI: `tuido agents`, `tuido unclaim`. TUI: an agents
strip in the header (`agents: t1k ● working · t1r ○ idle`).

### Shared resources (plan E)

- **Global**, not per list: a Pi doesn't care which repo is testing.
  `resources(name PRIMARY KEY, slots INTEGER NOT NULL DEFAULT 1,
  description, created_at, created_by)`; names are `[a-z0-9-_.]{1,64}`.
- **Define:** agents or the user can define a resource
  (`define_resource(name, slots?, description?)`); defining an existing name
  updates slots/description. Delete is user-only and refused while held.
- **Acquire:** `acquire_resource(name, purpose?)` → either
  `held` or `queued (position 2, held by t1k "running smoke tests" for 4m)`.
  Acquiring one already held by you is a no-op `held`. Queue is FIFO per
  resource; an agent appears at most once per queue.
- **Release:** `release_resource(name)`, or `cancel` if only queued. On
  release (or the holder going gone), the next queued agent is granted
  immediately and gets a nudge (`tuido: resource "pi" is yours now`), via
  `hc` when idle, else the footer.
- **Holds live like claims:** as long as the agent is alive; GC rules
  above. Granted-but-unused holds are the agent's to release; tool
  instructions say "release as soon as you're done with it".
- **User override:** force-release from TUI/CLI. The user can also
  **acquire** a resource (e.g. the Pi for manual testing): holder `user`,
  never garbage-collected, released only by the user; agents queue behind
  it as usual (my call). Holders and queue entries are therefore
  `agent_id` or the literal `user`.
- MCP tools: `list_resources`, `define_resource`, `acquire_resource`,
  `release_resource`. CLI: `tuido resources [define|release|rm]`. TUI: a
  resources strip (`pi ■ t1k (2 waiting)`), force-release action.
- Activity: holds and grants are logged in a global activity stream
  (resources aren't in a list); my call: a `resource_activity` table with
  the same shape, shown in `tuido resources --log`.

### Ideas tab (plan F)

Plan B builds a Notes tab: per-branch document, `edtui` editor, 2 s
autosave, `GetNotes`/`SetNotes`, `get_notes` MCP tool. Plan F **reuses all
of that as the Ideas draft** and changes its behaviour:

- **Rename** the tab to `Ideas` (key `2`). The `notes` table remains the
  current draft.
- **Send:** Esc in normal mode (with a non-empty draft) or a `[ Send ▸ ]`
  button. My call: Esc in *insert* mode still just returns to normal mode
  (vim muscle memory); Esc in normal mode sends after a one-line confirm
  (`Send to a new brainstorming agent? y/n`) so a stray Esc doesn't fire it.
  The mouse button sends without a confirm.
- Send issues `SendIdeas { key, cwd }` (`cwd` is the TUI's working
  directory: the service knows the repo's git dir but not which worktree).
  The service:
  1. creates `idea_batches(id, list_id, body, status, helper_agent_id,
     helper_terminal, started_at, finished_at, summary, started_by)` with
     status `brainstorming` and the draft's body copied in;
  2. writes the body to `~/.tuido/ideas/<batch>.md`;
  3. runs the configured helper: `hc run --bg --name tuido-ideas-<short>
     --cwd <cwd> --no-parent --outlive-parent --label tuido.batch=<id>
     <helper_command>` with env `TUIDO_IDEA_BATCH=<id>`, placed in the same
     herdr space as the TUI's terminal if `hc` allows (builder to confirm how
     `hc run` chooses space/tab; a new tab is the intent);
  4. emits `Event::IdeasChanged`.
- **Locked:** while a batch is `brainstorming`, `SetNotes` is refused
  (`conflict: ideas are being brainstormed in tuido / 6`) and the TUI shows
  the draft read-only with a banner `brainstorming in tuido / 6 — [open]`;
  clicking it runs `hc attach`-equivalent focus if `hc` offers one, else
  shows the terminal id. A `[ Cancel ]` button abandons the batch (asks
  first) and unlocks.
- **The helper** is an ordinary agent whose MCP process sees
  `TUIDO_IDEA_BATCH`; it registers with that batch id and is a **planner**:
  the service refuses it `in_progress`/`done` and resource acquisition. Its
  adds and updates are recorded in `idea_batch_todos(batch_id, todo_id,
  change)`. It gets one extra tool, `finish_ideas(summary)`, and its MCP
  instructions say: read the draft (`get_notes` returns it), brainstorm with
  the user in this terminal, write tasks (append; don't change claimed
  ones), then call `finish_ideas`.
- **Default helper command** (config `ideas.helper_command`):
  `claude "/superpowers:brainstorming Brainstorm the ideas in {file} into tuido tasks for this branch. You are a planner: add and update todos, don't start them. Call finish_ideas when the user is happy."`
  `{file}` is substituted with the batch file path; `{batch}` with its id.
- **Finish:** `finish_ideas` sets the batch `archived` with the summary,
  clears the draft (`notes.body = ''`), unlocks, emits `IdeasChanged`, and,
  if the batch added or changed any todos, queues **one list-level nudge**
  (`tuido: 3 new tasks from your ideas — see list_todos`). It's delivered
  to exactly one non-helper agent on the list and then consumed: whichever
  comes first of an `hc` agent that is idle (now, or the next to go idle —
  `hc send --if idle` must succeed) or any agent's next tool reply
  (footer). If no agent is registered on the list, the nudge waits for the
  next one to register (my call).
  The helper's terminal is left open (the user may want to read it); my
  call.
- **Abandoned:** if the helper goes gone before `finish_ideas`, or the user
  cancels, the batch becomes `abandoned`, the draft is unlocked **with its
  text unchanged**, and the TUI says `brainstorm ended without finishing —
  draft unlocked`. Tasks the helper already wrote stay.
- **History:** the Ideas tab has a `past (4)` toggle listing archived
  batches (time, summary, task count); opening one shows its text and
  links to its tasks, read-only.
- **Without `hc`:** Send is disabled with `needs hc`. The draft still
  autosaves and agents can still read it with `get_notes`.
- `get_notes` instruction changes from "read when you start" to "the user's
  draft ideas; a brainstorming agent turns them into tasks — don't act on
  them directly unless asked".

### Config additions

```toml
[hc]
# enabled = true          # false disables all hc integration
# path = "hc"             # hc binary

[agents]
# heartbeat_secs = 60
# timeout_secs = 300      # gone after this long without a heartbeat

[ideas]
# helper_command = "claude \"/superpowers:brainstorming ... {file} ...\""
```

## Delivery

- **Plan D — agents and claims:** registry, heartbeat, deregister, timeout
  GC, `hc` module (trait + CLI impl + fake), `hc events` watcher and
  reconcile, nudge store + `hc send --if idle` + footer, claims and the hard
  lock with user override, `list_agents`, CLI/TUI surfaces, docs.
- **Plan E — shared resources:** schema, define/acquire/release/queue,
  grant-and-nudge, GC integration, MCP/CLI/TUI, docs.
- **Plan F — Ideas:** builds on plan B's Notes; batches, send/lock/archive/
  abandon, helper spawn and planner role, `finish_ideas`, task nudge,
  history view, docs.

Order: D, then E and F (both need D's registry and nudges; F also needs
plan B). Plan B's Notes work is not wasted: F reuses its storage, editor
and autosave.

## Left to the builder

- Branch switches: `tuido-mcp` keeps resolving its key once at startup, as
  today; an agent that switches branch keeps its original list. Following
  branch switches is out of scope (my call).
- Exact `hc events` event types for status/state/foreground changes, and
  how `hc run` picks space and tab.
- Migration numbering (after B and C).
- Wire names and response shapes, following `docs/protocol.md` style.
- TUI layout details of the agents/resources strips and Ideas banners,
  consistent with plan B's views.
