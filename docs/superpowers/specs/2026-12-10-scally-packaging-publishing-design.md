# Rename to scally, package, and publish — design

Status: draft for approval.

## Intent

tuido is going to a general public release. People should be able to install it the usual ways:
`cargo install`, `cargo binstall`, a .deb, or an .rpm. The name `tuido` is already taken on
crates.io (an unrelated TUI todo app owned by someone else), so the project gets renamed first.
The new name is **scally**, after the scally (flat) cap, which fits the HATOS hat theme. It's the
working man's hat, and this is a tool where agents put in a shift and hand off to the next one.

Publishing happens in two stages. First, publish by hand with `cargo publish`. Then switch to
crates.io **trusted publishing** from GitHub Actions, so releases need no long-lived API token.

## Decided by the user

- Audience: general public.
- Name: `scally`. Checked on 2026-12-10, it is free on crates.io (`scally`, `scally-core`,
  `scally-cli`, `scally-mcp`, `scally-service`), Debian/Ubuntu, Fedora, Arch/AUR, Homebrew and
  PyPI. On npm the name belongs to an archived Sass framework, which doesn't matter here.
- Ship the three programs as **one installable crate, `scally`**, which builds `scally`,
  `scally-service` and `scally-mcp` (approach A below).
- Publish to crates.io by hand first, then through trusted publishing from Actions.
- Package scripts for .deb, .rpm, and `cargo binstall`.
- `hatrack` (the HATOS package manager) is out of scope. It's not ready yet.
- The author is the only person running tuido today. So the switch from tuido is a **manual
  cutover checklist, not migration code**.
- References to tuido outside this repo (other HATOS repos, herdr mods and layouts, agent skills,
  user-level Claude settings) are **not changed here**. They're listed as follow-ups for the user.

## Goals, non-goals, anti-goals

- Goal: `cargo install scally`, `cargo binstall scally`, `apt install ./scally_*.deb` and
  `dnf install ./scally-*.rpm` each put all three programs side by side, at the same version.
  After that, `scally init` works and `claude mcp add --scope user scally -- scally-mcp` works.
- Goal: a release is one action, pushing a `vX.Y.Z` tag. Everything after that is automated:
  the GitHub release with binaries, .deb, .rpm and checksums, plus every crate on crates.io.
- Goal: no crates.io API token stored in GitHub once trusted publishing is set up.
- Goal: CI on every push and pull request, running the four definition-of-done commands from
  AGENTS.md.
- Non-goal: hosting an apt or dnf repository. The .deb and .rpm live on the GitHub release.
- Non-goal: Homebrew, AUR, Nix, Windows. (Windows isn't supported at all; the tool is Unix-only.)
- Non-goal: hatrack integration.
- Non-goal: changing behaviour. This is a rename plus packaging, not a feature release.
- Anti-goal: a half-renamed repo, where some code, docs, env vars, MCP names or paths still say
  tuido. Exceptions: the older specs and plans under `docs/superpowers/`, which are history; the
  cutover checklist; and old activity rows in the database that name the "tuido" actor.
- Anti-goal: losing the existing todo data in `~/.tuido` during the switch, or splitting it
  across two stores because an old `tuido-mcp` recreated `~/.tuido`.
- Anti-goal: a release where crates.io and the GitHub release disagree on version, or where one
  install method gives programs at mixed versions.
- Anti-goal: Linux binaries that only run on a very recent glibc.

## Constraints (from the project as it is today)

- `scally` finds `scally-service` **next to its own executable**, falling back to `PATH`
  (`tuido-core/src/client.rs`). All three programs must land in the same directory.
- The service restarts itself when its own binary changes on disk
  (`2026-12-09-self-restart-on-upgrade-design.md`, keyed on device, inode, size and mtime).
  Package upgrades replace files by rename, so this keeps working for /usr/bin installs. Nothing
  changes here.
- `rusqlite` is built with `bundled`, so building from source needs a C compiler. Prebuilt
  binaries (binstall, .deb, .rpm) avoid that.
- The code shells out to `git` to work out the repository and branch. Outside git it falls back to
  the directory, so git is recommended, not required.
- Linux and macOS only (Unix sockets, `std::os::unix`).
- crates.io only lets you configure trusted publishing on a crate that **already exists**. That's
  why the by-hand publish has to come first.
- crates.io versions are permanent: they can be yanked but not deleted. Each library crate needs a
  `version` on its path dependencies, plus description, license, repository and readme.
- AGENTS.md dependency rules (each program small and independent; `rusqlite` only in the service,
  `rmcp` only in MCP, `ratatui` only in the CLI) must survive the move to one installable crate.

## Approaches considered (for how the three programs ship)

1. **One `scally` crate with three programs (chosen).** One `cargo install` or `cargo binstall`
   puts all three side by side at one version. The current architecture is kept, including
   service discovery and self-restart. Cost: `cargo install scally` compiles everything, which is
   slow. binstall and the packages skip that.
2. One program with subcommands (`scally service`, `scally mcp`). Rejected: this is a product
   change. It reworks service startup, the self-restart design and every agent's MCP config,
   inside what should be a packaging project.
3. Three separately installed crates, as the README has today. Rejected: three installs, and
   version skew when someone updates only one, which is poor for a public release.

## Design

### 1. Crate layout after the rename

```
crates/scally-core     lib   (was tuido-core)       model, protocol, paths, config, git, client
crates/scally-service  lib   (was tuido-service)    store + socket server, plus `pub fn main()`
crates/scally-mcp      lib   (was tuido-mcp)        MCP server, plus `pub fn main()`
crates/scally-cli      lib   (was tuido-cli)        CLI + TUI, plus `pub fn main()`
crates/scally          bin   the one crate users install
  src/bin/scally.rs          fn main() -> ExitCode { scally_cli::main() }
  src/bin/scally-service.rs  fn main() -> ExitCode { scally_service::main() }
  src/bin/scally-mcp.rs      fn main() -> ExitCode { scally_mcp::main() }
```

- Each program's code stays in its own library crate, so the AGENTS.md import rules are still
  enforced by crate boundaries. The `scally` crate holds only three thin `main`s. The program
  libraries depend on `scally-core` only, never on each other.
  AGENTS.md is updated to say this. Only the `scally` crate depends on all three program
  libraries.
- Each program still links only the code it uses, so `scally` doesn't get bigger because
  `scally-service` uses SQLite.
- Integration tests that need a built program (`CARGO_BIN_EXE_*`) move to `crates/scally/tests/`.
  There, all three programs are built by the same `cargo test`, and the "build the service if
  it's missing" helpers in today's cli and mcp tests go away.
- The library crates get published (crates.io requires it) with a description making clear that
  users want `scally`, not them.

### 2. The rename (everything else that says tuido)

- Programs: `tuido`, `tuido-service`, `tuido-mcp` become `scally`, `scally-service`,
  `scally-mcp`.
- Data dir: `~/.tuido` becomes `~/.scally`. Env: `TUIDO_HOME` becomes `SCALLY_HOME` (and every
  other `TUIDO_*` variable gets the same change). Files inside: `tuido.db`, `tuido.sock`,
  `tuido.log` become `scally.*`.
- MCP server name in docs and examples: `tuido` becomes `scally`. The server's instructions text
  and tool descriptions are updated to match.
- Docs: README, AGENTS.md, `docs/*.md`. The older specs and plans under `docs/superpowers/` are
  history and stay as they are.
- GitHub repo: `OpenHATOS/tuido` becomes `OpenHATOS/scally`. **The user does this** in GitHub
  settings, since it needs admin. It must happen before the trusted-publishing config, which names
  the repo. GitHub redirects the old URL.
- **No migration code.** scally never looks at `~/.tuido` or `TUIDO_*`. The switch from tuido
  is the cutover checklist in section 6.

### 3. Publishing to crates.io by hand (stage 1)

- Manifests: every crate gets `description`, `repository`, `readme`, `keywords` and `categories`,
  shared through `[workspace.package]` where possible. Workspace path dependencies get
  `version = "0.1.0"`.
- First version is **0.1.0** under the new name. Nothing was ever published as tuido.
- **v0.1.0 ships with binaries.** The release workflow (section 4) is built first, with its
  crates.io step turned off. Pushing the `v0.1.0` tag creates the GitHub release with the
  archives, .deb and .rpm. Then the crates are published by hand. This way binstall works from the
  first version, and crates.io never has a version the GitHub release lacks. *(Builder's call,
  made in review.)*
- Release checklist in `docs/releasing.md`: make sure main is green and the `v0.1.0` release
  exists, then run `cargo publish --workspace --dry-run`, then `cargo publish --workspace`. Cargo
  publishes the crates in dependency order, starting with `scally-core` and ending with `scally`.
- Before this step the user needs a crates.io account (GitHub login), a verified email and an API
  token (`cargo login`). These are user actions, listed in the checklist.

### 4. CI and release workflows (stage 2: trusted publishing)

- `.github/workflows/ci.yml` runs on push and pull request: build, test, clippy `-D warnings`, fmt
  check, on Linux and macOS.
- `.github/workflows/release.yml` runs on a `v*` tag push:
  1. Check that the tag matches the workspace version. Fail before building anything if it doesn't.
  2. Build release binaries for `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`,
     `x86_64-apple-darwin` and `aarch64-apple-darwin`. Linux is built **musl static**, so the
     binaries run on any distro regardless of glibc age.
  3. Package `scally-<target>.tar.gz` (a `scally-<target>/` folder with the three programs,
     LICENSE and README), plus the .deb and .rpm for both Linux architectures, plus `SHA256SUMS`.
  4. Create the GitHub release for the tag and upload everything.
  5. Publish to crates.io: get a short-lived token with `rust-lang/crates-io-auth-action`
     (`permissions: id-token: write`), then run `cargo publish --workspace`.
- Trusted-publisher setup is a user action, listed in `docs/releasing.md`. On crates.io, each of
  the five crates gets a trusted publisher of `OpenHATOS/scally`, workflow `release.yml`,
  environment `release`. Then the API token from stage 1 is revoked.
- The `release` GitHub environment can be set to require approval, so a stray tag can't publish
  on its own. Whether to turn that on is the user's choice, and the checklist mentions it.

### 5. Package scripts

- `scripts/package-deb.sh <target>` uses **cargo-deb**, configured in `crates/scally/Cargo.toml`
  under `[package.metadata.deb]`. Package `scally`. It installs the three programs to `/usr/bin`,
  plus LICENSE and README under `/usr/share/doc/scally/`. Recommends `git`. No other dependencies,
  since the binaries are static. No systemd unit, because the service is started per user, on
  demand, by the client.
- `scripts/package-rpm.sh <target>` uses **cargo-generate-rpm**, configured under
  `[package.metadata.generate-rpm]`. It has the same contents and `Recommends: git`.
- Both scripts work on a developer machine (they install their tool if it's missing) and are what
  the release workflow calls. Output goes to `target/dist/`.
- binstall uses `[package.metadata.binstall]` in `crates/scally/Cargo.toml`, pointing at the
  release archive:
  `pkg-url = "{ repo }/releases/download/v{ version }/scally-{ target }.tar.gz"`,
  `bin-dir = "scally-{ target }/{ bin }"`, `pkg-fmt = "tgz"`. binstall installs all three
  programs because they're all declared in the crate. For gnu targets, an override points at the
  musl archive, so users on standard glibc Linux get the static build.

### 6. Cutover from tuido (author's machine only)

This is a checklist in `docs/releasing.md` (or its own short doc), not code. Run it once, after
scally is installed:

1. Quit every open tuido pane. End or `/mcp`-disconnect agent sessions that use the `tuido` MCP
   server, so no old `tuido-mcp` can restart the old service.
2. Stop the old service (`kill $(cat ~/.tuido/serve.lock)`), then confirm it's gone.
3. `cargo uninstall tuido-cli tuido-service tuido-mcp`. Confirm `which tuido-mcp` prints nothing.
4. `mv ~/.tuido ~/.scally`, then rename `tuido.db`, `tuido.db-wal`, `tuido.db-shm` and
   `tuido.log` to the `scally.*` names. Delete any stale socket or lock. If `config.toml` sets a
   `service.path` to a tuido binary, fix or remove it. Unset `TUIDO_HOME` if it's set anywhere.
5. `claude mcp remove tuido`, then `claude mcp add --scope user scally -- scally-mcp`. Replace
   `mcp__tuido__*` entries in Claude permission allowlists with `mcp__scally__*`.
6. Run `scally ls` in a repo with existing todos to confirm the data came across.

### 7. Follow-ups for the user (outside this repo, not done here)

Places that probably still say tuido and should be updated by hand: other HATOS repos; herdr mods
and layouts (for example the `hc run ... tuido` pane); agent skills and memories; user-level Claude
settings and `.mcp.json` files in other projects. Also rename the local checkout folder if you want
it to match.

### Order of work

1. Rename (sections 1–2), with the four definition-of-done commands passing.
2. The user renames the GitHub repo. Manifests are prepared (section 3), and CI, the release
   workflow (crates.io step off) and the package scripts are added (sections 4–5).
3. Tag `v0.1.0`, which creates the GitHub release with binaries. Then publish to crates.io by hand.
4. The user sets up trusted publishers, and the crates.io step is turned on in the workflow.
   This is proven with a `v0.1.1` tag. Then the stage-1 API token is revoked.
5. The user runs the cutover checklist (section 6) and works through the follow-ups (section 7).

## Left to the builder

- How to cross-compile the Linux musl targets in Actions: `cargo-zigbuild`, `cross`, or native
  ARM runners plus musl tools. Pick whatever reliably builds bundled SQLite.
- Keywords and categories wording, and the README install section's wording.
- Whether a failed crates.io step in the release can be re-run safely. Make the workflow handle
  an already-published version gracefully, or document the manual recovery.
