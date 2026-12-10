# Rename to scally, package, and publish — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The project becomes **scally**. It installs as one `scally` crate (programs `scally`, `scally-service`, `scally-mcp`) through `cargo install`, `cargo binstall`, .deb and .rpm. It's published to crates.io first by hand, then by tag-triggered trusted publishing from GitHub Actions.

**Architecture:** A mechanical rename first (crates, programs, paths, env vars, MCP name, docs). Then every program's code becomes a library crate with a `pub fn main() -> ExitCode`, and a thin `crates/scally` package declares three `[[bin]]` targets that call them. Packaging is driven from `crates/scally/Cargo.toml` metadata (`cargo-deb`, `cargo-generate-rpm`, binstall). Shell scripts under `scripts/` build the release artifacts, and both developers and `release.yml` call them. Linux is built musl static with `cargo-zigbuild`.

**Tech Stack:** Rust 2024 (stable, cargo 1.100), cargo-zigbuild + zig, cargo-deb, cargo-generate-rpm, cargo-binstall metadata, GitHub Actions, `rust-lang/crates-io-auth-action@v1`.

**Spec:** `docs/superpowers/specs/2026-12-10-scally-packaging-publishing-design.md`

## Global Constraints

- Names: crates `scally` (bin), `scally-core`, `scally-service`, `scally-mcp`, `scally-cli` (libs). Programs `scally`, `scally-service`, `scally-mcp`. Data dir `~/.scally`. Env `SCALLY_HOME`, `SCALLY_LOG`, `SCALLY_HEARTBEAT_MS`, `SCALLY_IDEA_BATCH`. Files `scally.db`, `scally.sock`, `scally.log`. MCP server name `scally`. System actor and notice prefix `scally` / `scally: `. Metric names `scally.*`.
- **No migration code**: nothing reads `~/.tuido` or `TUIDO_*`.
- After Task 1, `tuido` may appear only in: `docs/superpowers/` (history) and `docs/cutover-from-tuido.md` (Task 3). Not in code, tests, README, AGENTS.md or `docs/*.md`.
- Program libraries depend on `scally-core` only, never on each other. Only `crates/scally` depends on all three. `rusqlite` only in `scally-service`, `rmcp`/`schemars` only in `scally-mcp`, `ratatui` only in `scally-cli`.
- First version **0.1.0**. All crates share `[workspace.package] version`, and workspace path dependencies carry `version = "0.1.0"`.
- Release targets: `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`, `x86_64-apple-darwin`, `aarch64-apple-darwin`.
- Archive: `scally-<target>.tar.gz` containing the folder `scally-<target>/` with `scally`, `scally-service`, `scally-mcp`, `LICENSE`, `README.md`. Plus `SHA256SUMS` over every uploaded file.
- .deb and .rpm: package `scally`, programs in `/usr/bin`, LICENSE and README in `/usr/share/doc/scally/`, Recommends `git`, no other dependencies, no systemd unit.
- Release trigger: push of tag `v*`. The tag must equal `v` + workspace version, or the workflow fails before building.
- crates.io step gated by repository variable `PUBLISH_CRATES == 'true'` (off until Task 8). Trusted publisher: repo `OpenHATOS/scally`, workflow `release.yml`, environment `release`.
- Definition of done for every task touching Rust (from AGENTS.md): `cargo build --workspace`, `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all --check`.
- Work on `main`, one commit per task, each ending with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. Push only when the user says to.
- Tests never touch the real `~/.scally` or `~/.tuido`. Use `SCALLY_HOME` temp dirs set on the child `Command`.

## Review Focus

1. **A binstall or archive install that doesn't put all three programs side by side.** Expected: `scally` finds `scally-service` next to itself. Test: Task 5 `scripts/check-archive.sh` asserts the layout, and Task 2 asserts `cargo install` yields all three.
2. **Linux release binaries that are dynamically linked to the build host's glibc.** Expected: they run on Debian 12 and RHEL 9. Test: Task 5 `check-archive.sh` asserts `file` reports "statically linked" for every Linux binary.
3. **A leftover `tuido` in code, help text, env vars, metric names or the MCP name.** Expected: none outside the allowed paths. Test: Task 1 `scripts/check-no-tuido.sh`, run in CI (Task 4).
4. **A tag that doesn't match the crate version, publishing anyway.** Expected: the workflow fails before building or publishing. Test: Task 6 `scripts/check-tag-version.sh` cases.
5. **Upgrading a /usr/bin install with a newer .deb leaves the old service running.** Expected: self-restart within about 15 s, because dpkg replaces by rename. Manual check: Task 8, step 6 (0.1.0 deb, then the 0.1.1 deb).

Not tested, for the reviewer:
- `cargo install scally` from crates.io (as opposed to `--path`) needs a C compiler for bundled SQLite. The README says so.
- A failed `cargo publish --workspace` midway through leaves some crates at the new version. Recovery is documented in `docs/releasing.md` (Task 6): publish the remaining crates with `-p`, in dependency order. Don't assume re-running the job skips the ones already published.

## Preconditions

- The working tree is clean (`git status --short` prints nothing), and **no other session is editing this repo** while Tasks 1–2 run. The rename touches every crate. When this plan was written, `crates/tuido-service/src/{main.rs,server.rs}` and `tests/upgrade.rs` had uncommitted debugging changes (`DBG` logs) from another session. Those must be committed or discarded by their owner first.

---

### Task 1: Rename tuido → scally (mechanical)

**Files:**
- Rename dirs: `crates/tuido-{core,service,mcp,cli}` → `crates/scally-{core,service,mcp,cli}` (`git mv`)
- Modify: root `Cargo.toml` (`[workspace.dependencies] tuido-core` → `scally-core`), every crate `Cargo.toml` (`name`, `[[bin]] name = "scally"` in cli for now), all `*.rs` under `crates/`, `README.md`, `AGENTS.md`, `docs/*.md`
- Create: `scripts/check-no-tuido.sh`
- Test: existing tests, updated; `crates/scally-core/src/paths.rs` tests

**Interfaces:**
- Produces: crate idents `scally_core`, `scally_service`, `scally_mcp`; MCP server type `ScallyMcp` (was `TuidoMcp`); `scally_core::client::SERVICE_BIN = "scally-service"`; `Paths::from_home` builds `scally.db`, `scally.sock`, `scally.log`; `Paths::resolve` reads `SCALLY_HOME`, default `~/.scally`; `resolve_from(scally_home: Option<OsString>, user_home: Option<PathBuf>)`.

- [ ] **Step 1: Write `scripts/check-no-tuido.sh`**

It runs `git grep -n -i tuido -- . ':!docs/superpowers/' ':!docs/cutover-from-tuido.md' ':!scripts/check-no-tuido.sh'`. It exits 1 and prints the matches if there are any, and prints `no tuido references` and exits 0 otherwise. Make it executable.

- [ ] **Step 2: Run it to see it fail**

Run: `scripts/check-no-tuido.sh`
Expected: exit 1, with hundreds of matches.

- [ ] **Step 3: Update the paths test first**

In `paths.rs` tests, rename `resolve_prefers_tuido_home` → `resolve_prefers_scally_home`, and add the assertions:

```rust
let p = resolve_from(None, Some("/home/u".into())).unwrap();
assert_eq!(p.home, PathBuf::from("/home/u/.scally"));
assert_eq!(p.db, PathBuf::from("/home/u/.scally/scally.db"));
assert_eq!(p.socket, PathBuf::from("/home/u/.scally/scally.sock"));
```

- [ ] **Step 4: Do the rename**

`git mv` the four crate dirs. Then replace throughout `crates/`, root `Cargo.toml`, `README.md`, `AGENTS.md` and `docs/*.md` (not `docs/superpowers/`), in this order: `tuido_core`→`scally_core`, `tuido_service`→`scally_service`, `tuido_mcp`→`scally_mcp`, `TuidoMcp`→`ScallyMcp`, `TUIDO_`→`SCALLY_`, `.tuido`→`.scally`, `Tuido`→`Scally`, `tuido`→`scally`. Then read the diff of user-facing strings (clap `about`, error prefixes like `scally-service: `, notices `scally: `, MCP instructions and tool descriptions, README prose) and fix grammar the replacement broke. `Cargo.lock` regenerates on build.

- [ ] **Step 5: Run the checks**

Run: `scripts/check-no-tuido.sh && cargo build --workspace && cargo test --workspace && cargo clippy --workspace --all-targets -- -D warnings && cargo fmt --all --check`
Expected: `no tuido references`, and all pass.

- [ ] **Step 6: Commit**

```bash
git add -A
git commit -m "refactor!: rename tuido to scally

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 2: One `scally` crate with three programs

**Files:**
- Create: `crates/scally/Cargo.toml`, `crates/scally/src/bin/scally.rs`, `crates/scally/src/bin/scally-service.rs`, `crates/scally/src/bin/scally-mcp.rs`
- Create: `crates/scally-cli/src/lib.rs` (from `main.rs`); delete `crates/scally-cli/src/main.rs`, `crates/scally-service/src/main.rs`, `crates/scally-mcp/src/main.rs`
- Modify: `crates/scally-service/src/lib.rs`, `crates/scally-mcp/src/lib.rs` (add `pub fn main`), the cli/service/mcp `Cargo.toml` (drop `[[bin]]`; `clap` moves to whichever lib parses args), root `Cargo.toml` (`[workspace.dependencies]` entries for `scally-cli`, `scally-service`, `scally-mcp`)
- Move: every integration test that uses `CARGO_BIN_EXE_*`, from `crates/scally-{cli,service,mcp}/tests/` → `crates/scally/tests/` (`git mv`). Plus any dev-dependencies they need into `crates/scally/Cargo.toml`.
- Modify: `AGENTS.md` (Layout and Dependency rules)

**Interfaces:**
- Consumes: Task 1 crate names.
- Produces: `scally_cli::main() -> std::process::ExitCode`, `scally_service::main() -> ExitCode`, `scally_mcp::main() -> ExitCode`. Each `crates/scally/src/bin/*.rs` is exactly `fn main() -> std::process::ExitCode { <lib>::main() }`. Binary target names `scally`, `scally-service`, `scally-mcp` (so `CARGO_BIN_EXE_scally`, `CARGO_BIN_EXE_scally-service`, `CARGO_BIN_EXE_scally-mcp`).

- [ ] **Step 1: Write the failing install check**

Run: `cargo install --path crates/scally --root "$SCRATCH/inst" --locked && ls "$SCRATCH/inst/bin"`, where `SCRATCH` is a fresh temp dir.
Expected now: FAIL (no `crates/scally`).

- [ ] **Step 2: Move the code**

- **`scally-cli`:** becomes a library. Its `main`/`run` move into `lib.rs` as `pub fn main() -> ExitCode`, and the modules stay private.
- **`scally-mcp`:** `main()` moves into `lib.rs` as `pub fn main() -> ExitCode`. It returns `ExitCode::FAILURE` after printing `scally-mcp: {e:#}`, instead of calling `process::exit(1)`.
- **`scally-service`:** `main`, `run` and `Args` move into `lib.rs` (or a new `cli.rs` module), with `pub fn main() -> ExitCode`.
- **Behaviour must not change.** In particular, the service still captures `current_exe()` before anything else, and clap's `version` still reports the workspace version.

- [ ] **Step 3: Move the binary-using tests**

Move the binary-using tests into `crates/scally/tests/`. Delete their "build `scally-service` if it's missing" helpers (`cli.rs` around old line 49, `stdio.rs` around old line 298). All three programs are now built for `crates/scally`'s tests, so a sibling path like `Path::new(env!("CARGO_BIN_EXE_scally")).with_file_name("scally-service")` exists. Add an assertion test to `crates/scally/tests/cli.rs`:

```rust
#[test]
fn all_three_programs_are_built_side_by_side() {
    let dir = Path::new(env!("CARGO_BIN_EXE_scally")).parent().unwrap();
    for b in ["scally", "scally-service", "scally-mcp"] {
        assert!(dir.join(b).is_file(), "{b} missing in {}", dir.display());
    }
}
```

- [ ] **Step 4: Update AGENTS.md**

The layout block lists the five crates, matching the spec's section 1 table. The dependency rules say: program libraries depend on `scally-core` only; only `crates/scally` depends on the three program libraries, and it contains nothing but the three `main`s.

- [ ] **Step 5: Run the checks**

Run: the Step 1 command. Expected: `scally  scally-mcp  scally-service`. Also run `"$SCRATCH/inst/bin/scally" --version`, expected `scally 0.1.0`. Then run the four definition-of-done commands and `scripts/check-no-tuido.sh`. Expected: all pass.

- [ ] **Step 6: Commit**

```bash
git add -A
git commit -m "refactor: one scally crate builds all three programs

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 3: crates.io metadata, release and cutover docs

**Files:**
- Modify: root `Cargo.toml` `[workspace.package]` (add `repository = "https://github.com/OpenHATOS/scally"`, `homepage` the same, `rust-version` = the current stable minor that builds it, `keywords = ["todo", "tui", "mcp", "agents", "cli"]`, `categories = ["command-line-utilities", "development-tools"]`). Every crate `Cargo.toml` inherits those with `.workspace = true`, and gets its own `description` and `readme`. Workspace path deps get `version = "0.1.0"`.
- Create: `docs/releasing.md`, `docs/cutover-from-tuido.md`
- Modify: `README.md` (Install section)

**Interfaces:**
- Produces: `docs/releasing.md` with the headings `## One-time setup`, `## Stage 1: publish by hand (v0.1.0)` and `## Stage 2: trusted publishing`. Later tasks fill in the stage-2 steps and the recovery section. `docs/cutover-from-tuido.md` is the spec's section 6 checklist (steps 1–6 verbatim in substance) plus the spec's section 7 follow-up list.

- [ ] **Step 1: Run the dry run to see it fail**

Run: `cargo publish --workspace --dry-run --allow-dirty`
Expected: FAIL (missing description / path dependency without version).

- [ ] **Step 2: Add the metadata**

Descriptions:
- `scally`: "Shared, live todo list for coding agents and you, per git repo and branch: TUI, CLI, and MCP server."
- Each library: "Internal library of scally. Install the `scally` crate instead."

`crates/scally` uses `readme = "../../README.md"`; cargo copies it into the package. Each library gets its own one-paragraph `README.md` saying to install `scally`.

- [ ] **Step 3: Run the dry run to see it pass**

Run: `cargo publish --workspace --dry-run --allow-dirty`
Expected: packages and verifies all five crates, in order, `scally-core` first and `scally` last, with no errors.

- [ ] **Step 4: Write the docs**

- **`docs/releasing.md` one-time setup:** a crates.io account through GitHub login, a verified email, `cargo login` with a token scoped to publish-new and publish-update, and renaming the GitHub repo to `OpenHATOS/scally` (Settings → General) followed by `git remote set-url origin https://github.com/OpenHATOS/scally.git`.
- **Stage 1:** main is green, the `v0.1.0` GitHub release exists (Task 7), then `cargo publish --workspace --dry-run`, then `cargo publish --workspace`.
- **Cutover doc:** the spec's section 6 checklist and its section 7 follow-ups.
- **README install section:**
  - `cargo binstall scally` (prebuilt).
  - `cargo install scally` (needs a C compiler).
  - The `.deb` and `.rpm` from the GitHub releases page: `sudo apt install ./scally_*.deb`, `sudo dnf install ./scally-*.rpm`.
  - `claude mcp add --scope user scally -- scally-mcp`.

- [ ] **Step 5: Run the checks**

Run: the four definition-of-done commands and `scripts/check-no-tuido.sh`. Expected: all pass, since `docs/cutover-from-tuido.md` is allowed.

- [ ] **Step 6: Commit**

```bash
git add -A
git commit -m "docs: crates.io metadata, releasing and cutover guides

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 4: CI workflow

**Files:**
- Create: `.github/workflows/ci.yml`

- [ ] **Step 1: Write `ci.yml`**

- **Triggers:** `push` to `main` and `pull_request`.
- **Matrix:** `os: [ubuntu-24.04, macos-14]`.
- **Steps:** checkout, then `dtolnay/rust-toolchain@stable` with `components: rustfmt, clippy` (the repo's `rust-toolchain.toml` pins stable), then `Swatinem/rust-cache@v2`, then the four definition-of-done commands. On ubuntu only, also run `scripts/check-no-tuido.sh`.
- `permissions: contents: read`.

- [ ] **Step 2: Lint it**

Run: `actionlint .github/workflows/ci.yml`. If it isn't installed, use `go run github.com/rhysd/actionlint/cmd/actionlint@latest`, or download the release binary into the scratch dir.
Expected: no output, exit 0.

- [ ] **Step 3: Commit**

```bash
git add .github/workflows/ci.yml
git commit -m "ci: build, test, clippy, fmt on Linux and macOS

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

Proving it on GitHub waits until the user pushes. Note that in the task report.

---

### Task 5: Release build, archive, .deb, .rpm and binstall

**Files:**
- Create: `scripts/build-release.sh`, `scripts/package-archive.sh`, `scripts/package-deb.sh`, `scripts/package-rpm.sh`, `scripts/check-archive.sh`
- Modify: `crates/scally/Cargo.toml` (`[package.metadata.deb]`, `[package.metadata.generate-rpm]`, `[package.metadata.binstall]` with overrides)

**Interfaces:**
- Produces (used by Task 6): each script takes one argument, `<target>`, run from the repo root, writing to `target/dist/`:
  - `build-release.sh <target>`: `cargo zigbuild --release --locked -p scally --target <target>` for `*-linux-musl`, and `cargo build --release --locked -p scally --target <target>` otherwise. Installs the rustup target, and for musl `cargo-zigbuild` plus zig (`pip install ziglang` if `zig` is missing), when absent.
  - `package-archive.sh <target>` → `target/dist/scally-<target>.tar.gz`.
  - `package-deb.sh <target>` → `target/dist/scally_<ver>-1_<amd64|arm64>.deb`, via `cargo deb -p scally --no-build --target <target> --output target/dist/`.
  - `package-rpm.sh <target>` → `target/dist/scally-<ver>-1.<x86_64|aarch64>.rpm`, via `cargo generate-rpm -p crates/scally --target <target> -o target/dist/`.
  - `check-archive.sh <tar.gz>` exits 0 only if the layout is right.
  - The deb and rpm scripts reject non-Linux targets with a clear message. Every script installs its cargo tool with `cargo install --locked` when missing.

- [ ] **Step 1: Write `check-archive.sh` (the test)**

It extracts to a temp dir and asserts all of the following:
- exactly one top folder named `scally-<target>`;
- it contains `scally`, `scally-service`, `scally-mcp` (executable), `LICENSE` and `README.md`;
- for `*linux*` targets, `file` on each program contains `statically linked`;
- `scally-<target>/scally --version` prints `scally <workspace version>` when the target matches the host.

- [ ] **Step 2: Run it to see it fail**

Run: `scripts/check-archive.sh target/dist/scally-x86_64-unknown-linux-musl.tar.gz`
Expected: FAIL (no such file).

- [ ] **Step 3: Write `build-release.sh`, `package-archive.sh` and the metadata**

`[package.metadata.deb]`:
- `maintainer = "OpenHATOS"`;
- `depends = ""`, so cargo-deb's `$auto` isn't used for static binaries;
- `recommends = "git"`;
- `section = "utils"`;
- `assets`: the three `target/release/<bin>` → `usr/bin/` at mode `755`, `../../LICENSE` → `usr/share/doc/scally/copyright` at `644`, and `../../README.md` → `usr/share/doc/scally/README.md` at `644`.

`[package.metadata.generate-rpm]`:
- the same assets, with `dest = "/usr/bin/<bin>"` and `mode = "755"`, plus `doc = true` for the docs;
- `auto-req = "disabled"`;
- `[package.metadata.generate-rpm.recommends] git = "*"`.

`[package.metadata.binstall]`:
- `pkg-url = "{ repo }/releases/download/v{ version }/scally-{ target }.tar.gz"`;
- `bin-dir = "scally-{ target }/{ bin }{ binary-ext }"`;
- `pkg-fmt = "tgz"`;
- overrides for `x86_64-unknown-linux-gnu` and `aarch64-unknown-linux-gnu` that set `pkg-url` and `bin-dir` with the literal musl target name in place of `{ target }`.

- [ ] **Step 4: Build and check the archive**

Run: `scripts/build-release.sh x86_64-unknown-linux-musl && scripts/package-archive.sh x86_64-unknown-linux-musl && scripts/check-archive.sh target/dist/scally-x86_64-unknown-linux-musl.tar.gz`
Expected: PASS. If bundled SQLite fails to build under zig, fix it in `build-release.sh` (for example with `CC`/`AR` env for the target) and note what was needed.

- [ ] **Step 5: Write `package-deb.sh` and `package-rpm.sh`, then check them**

Run: `scripts/package-deb.sh x86_64-unknown-linux-musl && dpkg-deb -I target/dist/scally_0.1.0-1_amd64.deb && dpkg-deb -c target/dist/scally_0.1.0-1_amd64.deb`
Expected: `Package: scally`, `Recommends: git`, no `Depends:` line, and the contents are `./usr/bin/scally`, `./usr/bin/scally-service`, `./usr/bin/scally-mcp` and the two doc files.

Run: `scripts/package-rpm.sh x86_64-unknown-linux-musl && (rpm -qilp target/dist/scally-0.1.0-1.x86_64.rpm || bsdtar -tvf target/dist/scally-0.1.0-1.x86_64.rpm)`
Expected: the same five paths. If `rpm` is available, it also shows `Recommends: git`.

- [ ] **Step 6: Check binstall resolution**

Run: `cargo binstall --dry-run --manifest-path crates/scally --no-confirm scally 2>&1 | head -20`, installing `cargo-binstall` if it's missing.
Expected: it resolves the musl `pkg-url` for this host, `https://github.com/OpenHATOS/scally/releases/download/v0.1.0/scally-x86_64-unknown-linux-musl.tar.gz`. The download itself failing (404) before Task 7 is expected.

- [ ] **Step 7: Run the checks**

Run: the four definition-of-done commands. Also run `cargo publish --workspace --dry-run --allow-dirty`, which must still pass with the metadata added. Expected: all pass.

- [ ] **Step 8: Commit**

```bash
git add scripts crates/scally/Cargo.toml
git commit -m "build: release, archive, deb, rpm scripts and binstall metadata

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 6: Release workflow (crates.io step off)

**Files:**
- Create: `scripts/check-tag-version.sh`, `.github/workflows/release.yml`
- Modify: `docs/releasing.md` (how a release runs, plus `## If publishing fails partway`)

**Interfaces:**
- Consumes: the Task 5 scripts.
- Produces: `check-tag-version.sh <tag>` exits 0 if `<tag>` == `v` + the version of package `scally` from `cargo metadata --no-deps --format-version 1`. Otherwise it exits 1 with `tag <tag> does not match crate version <ver>`.

- [ ] **Step 1: Test the tag check**

Run, after writing the script:
`scripts/check-tag-version.sh v0.1.0; echo $?` → `0`
`scripts/check-tag-version.sh v0.1.1; echo $?` → the message, then `1`
`scripts/check-tag-version.sh 0.1.0; echo $?` → the message, then `1`

- [ ] **Step 2: Write `release.yml`**

- **Trigger:** `on: push: tags: ['v*']`. Top-level `permissions: contents: read`.
- **Job `check`** (ubuntu-24.04): runs `scripts/check-tag-version.sh "$GITHUB_REF_NAME"`.
- **Job `build`** (needs `check`): matrix of `{target, os}`:
  - `x86_64-unknown-linux-musl` / `ubuntu-24.04`
  - `aarch64-unknown-linux-musl` / `ubuntu-24.04`
  - `x86_64-apple-darwin` / `macos-14`
  - `aarch64-apple-darwin` / `macos-14`

  Steps: toolchain, rust-cache keyed by target, then `build-release.sh`, `package-archive.sh` and `check-archive.sh`. On Linux it also runs `package-deb.sh` and `package-rpm.sh` (installing `cargo-deb` and `cargo-generate-rpm`). It uploads `target/dist/*` as artifact `dist-<target>`.
- **Job `release`** (needs `build`, `permissions: contents: write`): downloads all artifacts into `dist/`, runs `sha256sum * > SHA256SUMS` inside it, then `gh release create "$GITHUB_REF_NAME" dist/* --title "$GITHUB_REF_NAME" --generate-notes` with `GH_TOKEN: ${{ github.token }}`.
- **Job `publish`** (needs `release`): `if: vars.PUBLISH_CRATES == 'true'`, `environment: release`, `permissions: id-token: write, contents: read`. Steps: checkout, toolchain, `rust-lang/crates-io-auth-action@v1` (id `auth`), then `cargo publish --workspace --locked` with `CARGO_REGISTRY_TOKEN: ${{ steps.auth.outputs.token }}`.

- [ ] **Step 3: Lint it**

Run: `actionlint .github/workflows/release.yml`
Expected: exit 0.

- [ ] **Step 4: Document the release flow**

Add to `docs/releasing.md`:
- **How a release runs:** bump `[workspace.package] version`, commit, run `git tag vX.Y.Z`, and push main and the tag.
- **Stage 2:** on crates.io, add a trusted publisher to each of the five crates (repo `OpenHATOS/scally`, workflow `release.yml`, environment `release`). Create the `release` environment in GitHub, optionally with required reviewers. Set the repository variable `PUBLISH_CRATES=true`. After the first trusted release, revoke the stage-1 token.
- **If publishing fails partway:** check which crates have the version on crates.io, then run `cargo publish -p <crate>` locally for the rest, in the order `scally-core`, `scally-service`, `scally-mcp`, `scally-cli`, `scally`.

- [ ] **Step 5: Commit**

```bash
git add scripts/check-tag-version.sh .github/workflows/release.yml docs/releasing.md
git commit -m "ci: tag-triggered release with binaries, deb, rpm; gated crates.io publish

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 7: v0.1.0, first release and publish by hand (user-gated)

Every step here is an outward-facing action. **Confirm each with the user before running it.**

- [ ] **Step 1 (user):** Rename the GitHub repo to `OpenHATOS/scally`. Then run `git remote set-url origin https://github.com/OpenHATOS/scally.git`. Verify with `git remote -v`.
- [ ] **Step 2:** With the user's go-ahead, push `main`. Check that the CI run succeeds: `gh run list --workflow ci.yml --limit 1` shows `completed success`.
- [ ] **Step 3:** With the user's go-ahead, run `git tag v0.1.0 && git push origin v0.1.0`. Watch it: `gh run watch` on the release run. Expected: `check`, `build` (×4) and `release` succeed, and `publish` is skipped.
- [ ] **Step 4:** Verify the assets. `gh release view v0.1.0` lists 4 `.tar.gz`, 2 `.deb`, 2 `.rpm` and `SHA256SUMS`. Download the x86_64 musl archive and run `scripts/check-archive.sh` on it.
- [ ] **Step 5 (user):** Run `cargo login`, following `docs/releasing.md` one-time setup.
- [ ] **Step 6:** Run `cargo publish --workspace --dry-run`, then, after the user confirms (this is permanent), `cargo publish --workspace`. Verify: `https://crates.io/api/v1/crates/scally` returns `max_version` `0.1.0`.
- [ ] **Step 7:** Verify binstall end to end: `cargo binstall --no-confirm --root "$SCRATCH/b" scally` installs all three programs from the release archive, not by compiling. Then `"$SCRATCH/b/bin/scally" --version` prints `scally 0.1.0`.

---

### Task 8: Trusted publishing, v0.1.1 (user-gated)

- [ ] **Step 1 (user):** On crates.io, add the trusted publisher to all five crates, following `docs/releasing.md` stage 2. Create the GitHub environment `release`, and set the repository variable `PUBLISH_CRATES` to `true`.
- [ ] **Step 2:** Bump `[workspace.package] version` and the five path-dep versions to `0.1.1`. Run the four definition-of-done commands and `scripts/check-tag-version.sh v0.1.1`, then commit with `chore: release 0.1.1`.
- [ ] **Step 3:** With the user's go-ahead, push main and tag `v0.1.1`. Watch the run. Expected: every job, including `publish`, succeeds.
- [ ] **Step 4:** Verify: crates.io `max_version` is `0.1.1` for all five crates, and the publish job log shows the token came from `crates-io-auth-action`.
- [ ] **Step 5 (user):** Revoke the stage-1 API token on crates.io.
- [ ] **Step 6:** Do a manual upgrade check (Review Focus 5) in a throwaway VM or container with a user session:
  1. Install the `v0.1.0` .deb and run `scally init`.
  2. Run `scally add test`, then `scally ls`.
  3. Install the `v0.1.1` .deb.
  4. Within about 20 s, `scally-service --version` and `ps -o lstart= -p $(cat ~/.scally/serve.lock)` show the restarted service, and `scally ls` still lists `test`.

---

### After the plan

The user runs `docs/cutover-from-tuido.md` on their machine and works through its follow-ups list. Neither is an agent task.
