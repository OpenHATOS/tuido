# CLI and TUI

Binary: `tuido` (`crates/tuido-cli`). Everything acts on the list for the
current directory's repository and branch; `-b/--branch <name>` (any
position) picks another branch of the same repository.

## Commands

| Command | Does |
|---|---|
| `tuido` | open the TUI |
| `tuido init` | create `~/.tuido` (or `$TUIDO_HOME`) and default config; print paths |
| `tuido ls` | print the tree: `[~] title  <short id>`, plus `waiting on: …` on blocked todos, the url, and `⚑ <label>` after a todo an agent has claimed |
| `tuido add <title> [--parent <id>] [--blocks <id>] [--url <url>] [--description <text>]` | add a todo, optionally nested; `--blocks` makes that todo wait on the new one |
| `tuido show <id>` | every field, what it waits on and blocks, then the description |
| `tuido describe <id> [text]` | set the description: from `text`, else from stdin when piped, else in `$EDITOR` (default `vi`); empty clears. If the save fails, the text is kept in a 0600 temp file and the error names it (the TUI's description editor does the same in its footer) |
| `tuido block <id> <blocker>` / `tuido unblock <id> <blocker>` | make a todo wait on another, or stop |
| `tuido search <words…> [--all] [--done]` | full-text search: open todos in this list, or every list with `--all`, done ones too with `--done` |
| `tuido done <id>` | mark done |
| `tuido rm <id>` | delete (with children) |
| `tuido move-list <from> <to>` | re-key a list from one branch name to another in this repo, e.g. after `git branch -m` |
| `tuido agents [--all]` | one line per agent working in this list: `<label>  <actor>  <state or ->  <branch>  seen 12s ago` (`no agents` when none); `--all` includes agents that are gone |
| `tuido unclaim <id>` | release an agent's claim on a todo (the status stays); prints `unclaimed <short id>  <title>` |
| `tuido ideas` (alias `notes`) | print this branch's ideas draft (the notes document); while a brainstorm is running, a last line `brainstorming in <where>` |
| `tuido ideas edit` | open the draft in `$EDITOR`; prints `notes saved` if changed. While a brainstorm runs it stops before opening the editor with `ideas are being brainstormed in <where>`; if saving fails after editing, the text is kept in a file and its path is in the error |
| `tuido ideas send` | send the draft to a new brainstorming agent started in the current directory (needs hc); prints `sent to a brainstorming agent in <where>; hc attach <name>`. Fails with `tuido: … sending ideas needs hc` without hc, `nothing to send` for a blank draft, `send ideas from a checkout of <branch>` when the current directory is on another list than the draft's. Prints `brainstorm ended right away — draft unlocked` if the helper was already gone |
| `tuido ideas cancel` | abandon the running brainstorm; the draft is unlocked unchanged (`brainstorm cancelled; draft unlocked`) |
| `tuido ideas history [-n N]` | past brainstorms, newest first (default 10): `<time>  <archived\|abandoned>  <summary>  (N tasks)`, or `no past ideas` |
| `tuido resources` | shared resources (global, not per list), one line each: `<name>  <held>/<slots>  <holders>  [N queued]`, holders as `<label>: <purpose> (<age>)` or `free` (`no resources` when none) |
| `tuido resources define <name> [--slots N] [--description <text>]` | create a resource or change it; prints `defined <name> (N slots)` |
| `tuido resources acquire <name> [--purpose <text>]` | hold it yourself (as `user`, never garbage-collected): `acquired <name>`, or `queued for <name> (position N, held by …)` |
| `tuido resources release <name> [--holder <label-or-id>]` | give back your hold or leave the queue; `--holder` force-releases an agent's hold (its label as shown, or its id; a label two entries share is refused as ambiguous: use the id): `released <name> from <label>` |
| `tuido resources rm <name>` | delete it (refused while held) |
| `tuido resources log` | resource activity, newest first: `<age>  <summary>` |

`<id>` accepts a full id, the 8-character short id that `ls` prints (the id's
last 8 characters), or any unique prefix or suffix of an id; a prefix or suffix needs at least
4 characters (shorter is `not found`; one that fits two todos is `ambiguous id`). Changes from the
CLI and TUI are attributed to `user`.

Errors print `tuido: <message>` to stderr and exit 1. The message is the
service's own, without an `invalid request:` prefix (`not found:` and
`conflict:` stay). Outside a git repository the TUI shows the list for the
directory and says so when it is empty.

## TUI

```
 tuido · hatos/tuido @ feat/auth  [Todos] Ideas        [/ search] ● live
 pi ■ tuido / 3 (+2) · phones □□
 ─────────────────────────────────────────────────────────
 ▾ [~] Implement auth flow
     [x] Add users table migration
   ▾ [~] Login endpoint
       [ ] Rate limiting
     [!] OAuth callback ⧗ waiting on: Get OAuth client secret
     [ ] Get OAuth client secret ≡
 ▸ [ ] Write docs ↗ (2)
 ─────────────────────────────────────────────────────────
 14:02 claude-code:3f2a9c1e  status → done: "Add users table migration"
 q quit  j/k move  space status  a add  b blocker  / search  v open  A child  e edit  d del  C unclaim  R resources  ⏎ fold
```

- Header: repository (last two path parts) and branch, then the tabs
  (`[Todos] Ideas`, the active one bracketed); `[/ search]` and `● live` while
  subscribed to the service, `○ offline` otherwise (it retries every second,
  starting the service if needed).
  With agents registered it adds `agents: <label> ●|○ …` after the tabs: `●`
  (green) working, `○` idle or unknown. The strip refreshes on each
  `AgentsChanged` event.
- Resources strip (only when a shared resource exists), under the header:
  `<name>` then `■ <label>` per holder, `□` per free slot and `(+N)` when N
  wait, resources separated by ` · `. It refreshes on each
  `ResourcesChanged` event; if fetching fails, the previous strip stays.
- Tree: `[ ]` pending, `[~]` in progress, `[x]` done, `[!]` blocked (waiting
  on an open todo; `⧗ waiting on:` names them). `≡` marks a description, `↗`
  a url. `▾`/`▸` mark expanded/folded parents; folded parents show their
  descendant count. Notes follow the title after `—`. `⚑ <label>` (dim) marks a todo
  claimed by an agent.
- Activity: the three most recent changes, local time.
- Footer: key hints (most important first, so narrow panes lose the least),
  the input prompt, or the last error.

| Key | Action |
|---|---|
| `j`/`↓`, `k`/`↑` | move |
| `⏎` / `Tab` | fold/unfold |
| `space` | cycle status: pending → in progress → done → pending. On a blocked todo the service refuses and the footer says what it waits on |
| `b` | add a blocker: type the title of a new todo the selected one will wait on (it goes among the selected todo's siblings) |
| `u` | edit the url (empty clears) |
| `o` | open the url (`xdg-open`, or `open` on macOS) |
| `E` | edit the description in `$EDITOR` (default `vi`); the TUI steps aside and comes back when the editor exits |
| `a` | add a sibling of the selected todo (top level on an empty list) |
| `A` | add a child of the selected todo |
| `e` | edit title |
| `d` then `y` | delete (any other key cancels) |
| `C` then `y` | on a claimed todo: `Unclaim from <label>? y/n` releases the claim (any other key cancels; does nothing on an unclaimed todo) |
| `R` | open the resources picker: one row per holder (`pi  ■ tuido / 3: <purpose>`) and per resource with a free slot; `↑`/`↓` move, `⏎` on a holder asks `Force-release pi from tuido / 3? y/n` (on your own hold, `Release your hold on pi? y/n`) (`y` releases it, the next in line gets it; any other key cancels), `Esc` closes |
| `v` | open the detail view of the selected todo |
| `/` | open the search view |
| `2` | switch to the Ideas tab |
| `q` / `Ctrl-C` | quit (`q` only from the main view; `Esc` no longer quits, it cancels input or goes back one view) |

### Ideas tab

`2` shows this branch's ideas draft (the notes document, as `tuido ideas`; agents read it with `get_notes`) in a
vim-style editor ([edtui](https://crates.io/crates/edtui)); `1` goes back to
the todos. The activity pane is hidden on this tab. Until the first answer
from the service arrives the body says `loading…` and only `q`, `1` and `/`
work, so text typed offline can't overwrite saved notes.

The tab label is `Ideas •` while there are unsaved changes, and
`Ideas · saved HH:MM` (local time) after this pane's own save succeeds.

| Key | Action |
|---|---|
| `i`, `a`, `o`, `v`, … | edtui's vim keys: insert, append, open line, visual, motions, `u` undo |
| `Esc` | in insert, visual or search mode: back to normal mode (never sends) |
| `Esc` (normal mode, non-blank draft) | ask `Send to a new brainstorming agent? y/n`; `y` sends the draft, any other key cancels. Without hc: `sending ideas needs hc` |
| `p` (normal mode) | toggle the `past (N)` list |
| `1` (normal mode) | back to the todos; saves unsaved changes first |
| `/` (normal mode) | open the search view |
| `q` (normal mode) / `Ctrl-C` | quit |

In insert, visual or search mode every key except `Ctrl-C` goes to the
editor, so `q`, `1`, `2` and `/` are text. The footer shows the mode:
`NORMAL  i insert  esc send  p past  1 todos  / search  q quit`, or `INSERT  esc normal`.

Autosave: 2 s after the last keystroke that changed the text, the notes are
written to the service (cursor motion doesn't count). A failed save shows
`notes not saved: <error>` and retries 2 s later. When the notes change
elsewhere (`tuido notes edit`, another pane) and this pane has no unsaved
changes, the editor shows the new text, keeping the cursor row; with unsaved
changes, the local text wins and is saved.

**Sending.** The bottom row of the tab has `[ Send ▸ ]` (a click sends
without the confirmation) and `past (N)`. Without hc the button is dim and
reads `[ Send ▸ ] needs hc`; the draft still autosaves and agents can still
read it. Sending first waits for the save of any unsaved text, so the batch
holds what you typed. The service starts the helper (`hc run`, using its
default placement; tuido doesn't pick a space or tab) in the TUI's working
directory; the TUI passes its own `$HC_TERMINAL_ID` along.

**Locked.** While a batch is being brainstormed the draft is read-only, a
banner on top says `brainstorming in <where> — [open] [cancel]` and the
footer hints `o open  c cancel`. `[open]` (or `o`) puts `hc attach <name>`
in the status line (tuido doesn't focus herdr panes itself). `[cancel]` (or
`c`) asks `Cancel the brainstorm? y/n` and abandons the batch; the draft is
unlocked with its text unchanged. When the helper finishes, the draft is
cleared. If the helper went away without finishing, the status line says
`brainstorm ended without finishing — draft unlocked` (or `brainstorm
cancelled — draft unlocked` after a cancel); these and the `[open]` hint are
shown in yellow, not as errors. While locked, autosave is
suspended; text typed but not yet saved when the lock appeared is saved once,
after the batch ends. A save the service refuses with `conflict` (a batch this
pane hadn't heard of yet) is not retried on a timer: it waits for the unlock.
Quitting with such held text says `unsaved ideas can't be saved while
brainstorming — q again quits anyway`, and a self-restart waits until the
text is saved. A confirmation asked before the lock appeared (or about a batch
that has since ended or been replaced) is dropped when the batch changes, so a
stale `y` sends or cancels nothing. From the Send confirmation until the
service answers, the draft is read-only. Both confirmations count as typing
for a deferred restart.

**Past.** `p` or a click on `past (N)` lists archived and abandoned batches,
newest first: `<time>  <status>  <summary>  (N tasks)` (an abandoned batch's
summary is the reason, e.g. `cancelled`, `helper gone`). `j`/`k` move, `⏎`
(or a double-click) opens one read-only: its text, then its tasks as
`added`/`updated` with the title, `(deleted)` for a task since removed.
`Esc` goes back one level; `p` closes the list.

Quitting saves unsaved notes first. If that fails, the pane stays open with
`notes not saved: <error> — q again quits anyway`. Any other key cancels
that: the next quit tries the save again. Saves run one at a time, in order.

### Detail view

`v` opens a full-screen view of one todo: `← back` and the live dot on the
first row, then the title, `status:`, `url:`, and the `waits on:` and
`blocks:` links (one `  [ ] title` line each). Below a rule, a scrolled part
shows `note:` and the description, wrapped.

| Key | Action |
|---|---|
| `Esc` | back one view (`q` does nothing here) |
| `↑`/`↓`, `k`/`j` | move between links |
| `⏎` | open the selected link's detail (stacks; `Esc` pops one) |
| `PgDn`/`PgUp` | scroll the note and description by 10 lines |
| `space`, `e`, `u`, `E`, `o` | act on the shown todo, as in the list |

If the shown todo is deleted, the view says `deleted — esc to go back` and
only `Esc` works. A read-only detail (another branch's todo) refuses the
five edit keys with `read-only: open that branch with tuido -b <branch>`.

### Search view

`/` opens a full-screen search. Row 0 is `← back` and the live dot; row 1 is
the query line, `/ <query>▏` (the cursor shows while it has focus), then
`[this list]` or `[all lists]` and `[open only]` or `[with done]`. Below, one
line per hit: status glyph, title, the snippet dimmed and, with all lists on,
`· <repo> @ <branch>`. `no matches` shows when a search found nothing. The
footer reads `esc back  ⏎ search/open  ↑/↓ hits  tab this list/all  ctrl-d done`.

| Key | Action |
|---|---|
| typing, `Backspace` | edit the query (`q`, `j`, `k` are text); from the hit list they return to the query |
| `⏎` in the query | run the search (blank does nothing) and move focus to the hits |
| `↓` in the query | move focus to the hits |
| `↑`/`↓` on the hits | move, clamped |
| `⏎` on a hit | open its detail. A hit from another list opens a read-only snapshot of that list |
| `Tab` / `Ctrl-D` | toggle this list / all lists, open only / with done; reruns the last search |
| `Esc` | back (`q` does nothing here) |

Results answer the newest search only; older ones are dropped.

### Mouse

The TUI captures the mouse, so **hold Shift while dragging to select terminal
text** (the terminal takes over while Shift is down). Mouse input is ignored
while a prompt, the resources picker, or a delete, unclaim or force-release
confirmation is open.

| Click | Action |
|---|---|
| `Todos` / `Ideas` label | switch tab, as `1` / `2` |
| `[/ search]` | open the search view |
| `← back` | back one view |
| a todo row | select it; a second click on it within 400 ms opens its detail |
| the `▾`/`▸` arrow | select and fold/unfold (never part of a double-click) |
| `url:` line (detail) | open the url |
| a `waits on:` / `blocks:` line (detail) | open that todo's detail |
| a hit (search) | select it; a second click within 400 ms opens it, as `⏎` |
| `[this list]` / `[all lists]`, `[open only]` / `[with done]` | toggle, as `Tab` / `Ctrl-D` |
| the query line | focus the query |
| the ideas editor | move the cursor; dragging selects text (once the notes have loaded; read-only while locked) |
| `[ Send ▸ ]` | send the draft to a brainstorming agent, no confirmation |
| `[open]` / `[cancel]` (banner) | show `hc attach <name>` / ask to cancel the brainstorm |
| `past (N)` / a past row | toggle the list / select it (a second click opens it) |

The wheel moves the selection one row per notch in the list and in the search
hits, and scrolls the detail view's note and description.

The pane is mostly for watching: edits go to the service like anyone else's,
and the view updates from the resulting event.

When a new version is installed, the service restarts itself and tells the
pane, which re-execs its own (new) binary in place: same pid, same pane,
same selected todo; folds and scroll reset, and the footer says
`restarted: new version` once. If a prompt has text in it, an unclaim, force-release, send or cancel-brainstorm confirmation or the
resources picker is open (or `$EDITOR` is open), the footer says `new version installed — restarting after this edit`
and the restart runs as soon as you finish. The same holds while the Ideas
editor is out of normal mode, or while a search query is being typed.
Unsaved notes are saved before the re-exec; if that save fails, the footer
shows `notes not saved: <error>` and the restart waits for your next key. If the exec fails, the pane keeps
running the old version and the footer shows `restart failed: <error>`.

### In a Herdr pane

```sh
hc run --bg --name todo --cwd "$PWD" tuido   # keep it running
hc attach todo                               # Ctrl+\ detaches
```

### Telemetry

With `[otel]` on, each command or TUI action is a span (`tuido <command>`, `tui <action>`) that the service's request span joins; see [config.md](config.md). Nothing is printed to the terminal.
