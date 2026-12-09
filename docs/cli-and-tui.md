# CLI and TUI

Binary: `tuido` (`crates/tuido-cli`). Everything acts on the list for the
current directory's repository and branch; `-b/--branch <name>` (any
position) picks another branch of the same repository.

## Commands

| Command | Does |
|---|---|
| `tuido` | open the TUI |
| `tuido init` | create `~/.tuido` (or `$TUIDO_HOME`) and default config; print paths |
| `tuido ls` | print the tree: `[~] title  <short id>` |
| `tuido add <title> [--parent <id>]` | add a todo, optionally nested |
| `tuido done <id>` | mark done |
| `tuido rm <id>` | delete (with children) |
| `tuido move-list <from> <to>` | re-key a list from one branch name to another in this repo, e.g. after `git branch -m` |

`<id>` accepts a full id, the 8-character short id that `ls` prints (the id's
last 8 characters), or any unique prefix or suffix of an id. Changes from the
CLI and TUI are attributed to `user`.

Errors print `tuido: <message>` to stderr and exit 1.

## TUI

```
 tuido · hatos/tuido @ feat/auth                    ● live
 ─────────────────────────────────────────────────────────
 ▾ [~] Implement auth flow
     [x] Add users table migration
   ▾ [~] Login endpoint
       [ ] Rate limiting
     [!] OAuth callback — need client secret
 ▸ [ ] Write docs (2)
 ─────────────────────────────────────────────────────────
 14:02 claude-code:3f2a9c1e  status → done: "Add users table migration"
 q quit  j/k move  space status  a add  A child  e edit  d del  b block  ⏎ fold
```

- Header: repository (last two path parts) and branch; `● live` while
  subscribed to the service, `○ offline` otherwise (it retries every second,
  starting the service if needed).
- Tree: `[ ]` pending, `[~]` in progress, `[x]` done, `[!]` blocked. `▾`/`▸`
  mark expanded/folded parents; folded parents show their descendant count.
  Notes follow the title after `—`.
- Activity: the three most recent changes, local time.
- Footer: key hints (most important first, so narrow panes lose the least),
  the input prompt, or the last error.

| Key | Action |
|---|---|
| `j`/`↓`, `k`/`↑` | move |
| `⏎` / `Tab` | fold/unfold |
| `space` | cycle status: pending → in progress → done → pending (blocked → in progress) |
| `b` | toggle blocked |
| `a` | add a sibling of the selected todo (top level on an empty list) |
| `A` | add a child of the selected todo |
| `e` | edit title |
| `d` then `y` | delete (any other key cancels) |
| `q` / `Esc` / `Ctrl-C` | quit (`Esc` cancels input first) |

The pane is mostly for watching: edits go to the service like anyone else's,
and the view updates from the resulting event.

### In a Herdr pane

```sh
hc run --bg --name todo --cwd "$PWD" tuido   # keep it running
hc attach todo                               # Ctrl+\ detaches
```
