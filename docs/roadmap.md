# Roadmap

Done (MVP): data model and schema, git-keyed lists, service with
single-instance lock and auto-start, full CRUD + activity over the socket,
subscriptions, MCP tools, CLI, live TUI with basic editing.

Next, roughly in order. Each item is about one agent task.

1. **Session identity.** Find out what Claude Code (and other harnesses)
   expose to MCP servers that identifies a session (env var, `initialize`
   metadata) and use it as the default actor. Today it's
   `<client name>:<random per-process id>`.
2. **Branch switches.** `tuido-mcp` and the TUI fix their branch at startup.
   Re-resolve the key per call, or on a timer in the TUI, so a `git switch`
   is followed automatically.
3. **TUI: notes and moving.** Edit notes, view a note in full, reorder and
   reparent with keys (`J`/`K`, `>`/`<`).
4. **TUI: list switcher.** Browse other branches' lists for the same repo,
   and recent lists across repos.
5. **Handoff summary.** A `tuido summary` command and MCP tool: open items,
   what changed since a given time, and who was last active, for pasting into
   a new session.
6. **Archiving.** Hide done items (toggle), and archive lists whose branch
   was deleted.
7. **`move-list --project`.** Re-key across projects (repo moved or
   re-cloned); the protocol already takes full keys.
8. **Service lifecycle.** `tuido service status|stop`, and an idle shutdown
   when no clients are connected.
9. **CI.** A GitHub Actions workflow running the four done-commands on Linux
   and macOS.
10. **Config.** Wire `tui.theme`, and settings for activity rows and the
    retry interval.
