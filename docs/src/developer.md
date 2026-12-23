# Developer guide

This guide covers the day-to-day mtui development workflow: the toolchain, the
quality gates, how the command layer is structured, and how to add a command.
[Architecture](architecture.md) has the higher-level crate map and the data-format
contracts; `AGENTS.md` at the repo root is the authoritative contributor spec and
definition of done.

## Toolchain

mtui uses the standard Rust toolchain — no `rustup` is assumed (the reference
dev box runs a Homebrew `rustc`). Edition 2024, **MSRV 1.96**, pinned via
`rust-version` in `Cargo.toml`.

| Task | Command |
|------|---------|
| Build everything | `cargo build --workspace` (produces both `mtui` and `mtui-mcp`) |
| Run the REPL | `cargo run -p suse-mtui -- --help` |
| Run the MCP server | `cargo run -p suse-mtui --bin mtui-mcp -- --help` |
| Format | `cargo fmt --all` |
| Lint (warnings are errors) | `cargo clippy --workspace --all-targets --all-features -- -D warnings` |
| Docs (broken/private links are errors) | `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --all-features --document-private-items` |
| Test | `cargo test --workspace` |
| Coverage | `cargo llvm-cov --workspace --lcov --output-path lcov.info` |

Repo automation lives in the `xtask` crate, invoked through the alias in
`.cargo/config.toml`:

| Task | Command | Effect |
|------|---------|--------|
| Regenerate packaging artifacts | `cargo xtask gen` | `dist/completions/{bash,zsh,fish}/…` + `dist/man/*.1` |
| Regenerate generated docs | `cargo xtask gen-docs` | `docs/src/cli.md` + `docs/src/invocation.md` |
| Build a release tarball | `cargo xtask package --version <VER> --target <TRIPLE> [--bin-dir <DIR>] [--out-dir <DIR>]` | `dist/release/…tar.gz` (binaries are read from `target/<TRIPLE>/release` unless `--bin-dir` is given) |
| Probe the teregen v1↔v2 corpus | `cargo xtask corpus-survey [--v1-base <URL>] [--v2-base <URL>]` | Read-only 200/404/409-stale/503/other split by RRID kind |
| Check for teregen schema drift | `cargo xtask schema-check [--url <URL>]` | Diffs the live `/api/v2/schema` against the committed copy (`schema-check` still lists every difference; mtui itself tolerates added optional properties, and a server lacking exactly `statistics`, `install.no_targets` or `install.not_composed`, or several of them) |
| Mint/reuse a teregen v2 auth token | `cargo xtask teregen-login [--base <URL>] [--user <NAME>] [--namespace <NS>] [--no-store] [--no-probe]` | Signs teregen's SSH challenge with your oscrc key, caches the bearer token, and probes `GET /schema`; never prints the token |
| Probe the teregen v2 write client | `cargo xtask teregen-put --id <RRID> [--base <URL>] [--user <NAME>] [--file <PATH>] [--if-match <ETAG>\|--create] [--dry-run]` | GETs a document and re-PUTs it with the just-received `ETag` by default; `--file`/`--if-match`/`--create` drive a backfill or a deliberate negative case; `--dry-run` prints the request instead of sending it |

The `.deb`/`.rpm` on the release page have no xtask equivalent — they are built
only by the `package` job in `.github/workflows/release.yml`.

`schema-check` needs `qam.suse.de`, unreachable from GitHub-hosted runners, so
it stays a manual dev tool: run `cargo xtask schema-check` when starting or
resuming report-document work, and treat drift as blocking.

## Quality gates

CI (`.github/workflows/`) mirrors the local gate, plus jobs the local gate does
not run: `msrv`, `macos`, coverage, `typos`, `cargo-deny` (`cargo deny check`
runs locally), `mdbook`,
`packaging`, `container`, `cflite_fuzz`/`cflite_batch`, `codeql`,
`dependency-review`, `scorecard` and `beta`. Run the **whole workspace** before
claiming done:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --all-features --document-private-items
cargo test --workspace                       # default features only
cargo build --workspace --no-default-features # feature matrix (compile-only)
cargo build --workspace --all-features        # feature matrix (compile-only)
```

Notes that save time:

- **The cost is compilation, not test execution.** A cold
  `cargo build --workspace --tests` is ~80 s; the test *run* is ~20-25 s. Give the
  first `cargo test --workspace` of a session a generous timeout (≥5 min) and
  don't treat a cold-cache timeout as a failure.
- **Test default features only while iterating.** On a 10-core, 32 GiB Mac16,10,
  `cargo test --workspace --all-features` took 36 s versus 28 s with default
  features; it adds only `notify-rust` and no extra runtime signal beyond the
  compile-only feature matrix. CI only *compiles* `--all-features`; it does not
  *test* it.
- **Scope tight during dev:** `cargo test -p <crate>` for the crate you're
  touching; reserve `cargo test --workspace` for the final gate.
- `mtui-cli`'s lib suite is the slow one (its `edit`/`shell` tests spawn real
  editor/shell subprocesses) — don't rerun it when working elsewhere.

New or changed code needs **≥80% patch coverage**. For a genuinely un-coverable
best-effort network/error path, add a focused test or a justified `allow` — never
leave coverage silently red.

## Command architecture

Every interactive command implements one `Command` trait
(`crates/mtui-core/src/command.rs`) and is registered into a central registry by an
explicit `register_all()` (`crates/mtui-core/src/registry.rs`). The REPL dispatch,
tab-completion, the generated [command reference](cli.md), and the `mtui-mcp` tool
synthesiser all iterate that **one** registry — so the surfaces can't drift.

The trait has just **two required methods**; everything else has a default:

| Method | Signature | Default |
|--------|-----------|---------|
| `name` | `fn name(&self) -> &'static str` | *(required)* |
| `call` | `async fn call(&self, session: &mut Session, args: &ArgMatches) -> CommandResult` | *(required)* — the per-template command body |
| `aliases` | `fn aliases(&self) -> &'static [&'static str]` | `&[]` |
| `about` | `fn about(&self) -> Option<&'static str>` | `None` |
| `scope` | `fn scope(&self) -> Scope` | `Scope::Active` |
| `invocation_scope` | `fn invocation_scope(&self, args: &ArgMatches) -> Result<Scope, CommandError>` | `Ok(self.scope())` — override when an argument changes the scope |
| `one_template` | `fn one_template(&self, args: &ArgMatches) -> Option<OneTemplate>` | `None` — `Some` pins the invocation to one update and refuses `--all-templates` |
| `requires_canonical_session` | `fn requires_canonical_session(&self, argv: &[String]) -> bool` | `false` — answered per invocation, not per command |
| `reads_resolved_report` | `fn reads_resolved_report(&self) -> bool` | `true` — `false` on a `Scope::Single` command exempts it from the claim refusal and drops `-T` |
| `skip_hostless_templates` | `fn skip_hostless_templates(&self) -> bool` | `true` |
| `includes_detached_hosts` | `fn includes_detached_hosts(&self) -> bool` | `false` — `true` counts retained removed-host logs as ownership of a named `-t` host |
| `unloaded_target` | `fn unloaded_target(&self, args: &ArgMatches) -> Option<String>` | `None` — `Some` names an update the invocation reads without loading it |
| `loaded_target` | `fn loaded_target(&self, args: &ArgMatches) -> Option<String>` | `None` — `Some` names the template the invocation loads; a load of one not loaded yet skips the exclusive MCP gate |
| `reactivates_loaded` | `fn reactivates_loaded(&self, args: &ArgMatches) -> bool` | `false` — `true` lets re-activating an unchanged loaded template skip the exclusive MCP gate |
| `repoints_active` | `fn repoints_active(&self) -> bool` | `false` — `true` keeps the active-template move the body made |
| `configure` | `fn configure(&self, cmd: clap::Command) -> clap::Command` | identity (no args) |
| `complete` | `fn complete(&self, session: &Session, text: &str, line: &str) -> Vec<String>` | `Vec::new()` |

> The command body is **`call()`**, not `run()`. The trait's provided `run()` is
> the fan-out driver that resolves the target template(s) (per
> [Workflow concepts](concepts.md#fan-out-across-templates)) and invokes `call()`
> once per template — commands normally do **not** override `run()`.

Commands operate on an explicit `Session` (config, host targets, loaded templates,
display) passed into each call. There are no hidden globals.

### How to add a command

1. **Implement the trait** in `crates/mtui-core/src/commands/<name>.rs`. A minimal
   command (model: `commands/whoami.rs`):

   ```rust
   use async_trait::async_trait;
   use clap::ArgMatches;

   use crate::command::Command;
   use crate::error::CommandResult;
   use crate::session::Session;

   /// One-line summary shown by `help` and in the generated CLI reference.
   pub struct Foo;

   #[async_trait]
   impl Command for Foo {
       fn name(&self) -> &'static str {
           "foo"
       }

       fn about(&self) -> Option<&'static str> {
           Some("Does the foo thing.")
       }

       async fn call(&self, session: &mut Session, _args: &ArgMatches) -> CommandResult {
           session.display.println("hello, foo");
           Ok(())
       }
   }
   ```

   For a command with arguments, override `configure` to add `clap::Arg`s and read
   them from `args` in `call`; for completion, override `complete`; for a
   non-default fan-out policy, override `scope`. `commands/switch.rs` is a compact
   model that exercises all three (a required positional, `Scope::Single`,
   `requires_canonical_session`, and a prefix completer).

2. **Re-export** the type from `commands/mod.rs` (the `pub use` block).

3. **Register** it with one line in `register_all()`
   (`crates/mtui-core/src/registry.rs`):

   ```rust
   registry.register(Arc::new(commands::Foo));
   ```

   It is now a REPL command **and** an MCP tool automatically.

4. **Decide MCP exposure.** If the command is REPL-only (needs a TTY) or executes
   locally, add it to `MCP_DENYLIST` in `registry.rs`. The deny-list is
   intersected with the live registry and consistency-tested, so a stale entry is
   warned about at boot.

5. **Add tests** (see below) with ≥80% patch coverage, and **snapshot** any new
   text output.

6. **Regenerate the docs:** `cargo xtask gen-docs` picks the new command up into
   [`cli.md`](cli.md) automatically (the drift-guard test fails until you commit
   the regenerated file). Add behavioural prose to
   [Workflow concepts](concepts.md) only if the command introduces cross-cutting
   behaviour the per-command help can't express.

## Testing conventions

- **Unit tests are colocated** in a `#[cfg(test)] mod tests` in the same file
  (see `commands/whoami.rs` and `commands/switch.rs`). Cover arg parsing, `call`
  against a mock session, the error path, and completion.
- **Shared scaffolding** lives in `crates/mtui-core/src/commands/mod.rs`'s
  `testkit` module: `empty_session()`, `session_with_hosts(...)`,
  `session_with_targets(...)`, a `FakeReport` test double, a capturing display
  `Buffer`, and `matches(command, argv)` — the helper that runs a command's own
  clap parser exactly as the engine does.
- **Mock, don't hit the network or real hosts.** SSH goes through
  `MockConnection` (`crates/mtui-hosts/src/connection/mock.rs`, implementing the
  `Connection` trait); HTTP goes through `wiremock`; subprocesses are
  replaced by a stub script (on `PATH`, or named by `$EDITOR`). Real
  hosts/containers are gated behind `#[ignore]` + an env flag and run locally
  only.
- **Real-sshd upload fixture.** `crates/mtui-hosts/tests/remote_upload_safety.rs`
  runs the upload path against a disposable, unprivileged OpenSSH `sshd` on
  loopback (generated keys, a scratch root under the system temp dir, public-key
  login, killed on drop) so symlink/hardlink/rename behaviour is the operating
  system's. It is `#[ignore]`, runs locally only (no workflow sets the flag or
  passes `--ignored`) and needs `MTUI_TEST_REAL_SFTP=1`; if that is set
  and `sshd`, `sftp-server` or `ssh-keygen` is missing it panics rather than
  passing: `MTUI_TEST_REAL_SFTP=1 cargo test -p mtui-hosts --test it
  remote_upload_safety -- --ignored --test-threads=1`. Optional overrides:
  `MTUI_TEST_REAL_SSHD`, `MTUI_TEST_REAL_SFTP_SERVER`,
  `MTUI_TEST_REAL_SFTP_SCRATCH`. It runs as one user, so how a sticky directory
  treats a *different* user's file is not covered.
- **Snapshot text contracts** with `insta` (report document goldens, MCP
  schemas, the lock wire format, display output). Review new
  snapshots with `cargo insta review`.
- **Make sure the test can fail.** A green run means something only if red was
  reachable. Watch for fixtures that quietly disarm the assertion: a
  `MockConnection` answering empty stdout builds no downgrade command, so an
  "assert no `--oldpackage`" passes vacuously; a `with_changing_boot_id()` mock
  passes a skip-the-reboot test even when only the dispatch was skipped. For a
  test written to pin a bug, revert the fix, watch it go red, then restore. The
  same applies to the fix itself — when the leaf you are gating has other callers
  (`Target::reboot` is reached by `close` and the `reboot` command, not just the
  fan-out), gate on the layer that owns the state and probe the sibling paths.
- **A command whose body repoints the active template must be exercised
  through `run`, not `call`.** `Command::run` is what restores the
  pre-dispatch pointer after `call` returns; a `call`-only test cannot observe
  that restore, so it cannot see a body-level pointer move get reverted.

### The one-`it.rs`-per-crate rule

To keep test-compile time down, each crate's integration tests are consolidated
into a **single binary**. A crate using this pattern has, in its `Cargo.toml`:

```toml
autotests = false

[[test]]
name = "it"
path = "tests/it.rs"
```

and `tests/it.rs` pulls each test file in as a module:

```rust
#[path = "gitea.rs"]
mod gitea;
```

So **add a new integration test as a `mod` line in `tests/it.rs`, not as a new
top-level `tests/*.rs`** (a new top-level file would be silently ignored under
`autotests = false`). Because all the crate's integration tests then share one
process, anything touching a process-global (env vars, the spinner sink) must be
serialised with `#[serial(...)]`, and tests must not assume per-binary isolation.
`insta` prefixes each snapshot file with the test-binary name, which is `it` for
these crates: `it__<module>__<name>.snap`.

> **Exceptions.** `mtui-core`, `mtui-config` (a single `tests/load.rs`) and
> `xtask` do *not* use the `it.rs` pattern — their integration tests are
> per-file, and `mtui-core`'s snapshots are named `<module>__<name>.snap` (no
> `it__` prefix). `mtui-cli` has no `tests/` directory. Add an integration test
> to `mtui-core` or `xtask` as a normal top-level `tests/*.rs`; use the `it.rs`
> `mod` convention in root `suse-mtui`, `mtui-types`, `mtui-hosts`,
> `mtui-datasources`, `mtui-testreport`, `mtui-tui`, and `mtui-mcp`.

## Debugging the MCP server

The [MCP server](mcp.md) page is the operator reference; this covers iterating on
the server itself (schema synthesis, the deny-list, a new `report_*` tool).

Start it under HTTP with debug logging:

```sh
cargo run -p suse-mtui --bin mtui-mcp -- --transport http --port 8765 --debug
```

Then drive it with the MCP Inspector without an LLM in the loop:

```sh
npx @modelcontextprotocol/inspector
```

In the UI select **Streamable HTTP**, set the URL to
`http://127.0.0.1:8765/mcp`, connect, and use the *Tools* tab to list every
synthesised tool and call it with hand-crafted arguments. For a stdio smoke-test,
point the Inspector at the binary instead of a URL; it spawns the subprocess and
attaches to its stdio streams.

`whoami` is the cheapest end-to-end check — no loaded report, no hosts — so a
successful `whoami()` confirms schema synthesis, the dispatch wrapper, the session
lock, and the response envelope. The `report_*` tools refuse cleanly with a
"no report document loaded" message until a `load_template` call has run, which is the
correct refusal path.

Release builds unwind on a panic (no `panic = "abort"` in `[profile.release]`)
so the server can contain one to the tool call that raised it
([A call that panics](mcp.md#a-call-that-panics)); a `compile_error!` in
`mtui-mcp` and a test on the root `Cargo.toml` keep it that way. A release `mtui`
REPL still aborts: its panic hook calls `std::process::abort` after the default
report (debug builds unwind, as before).

Common issues:

- **A new command is missing from the tool surface** — check `MCP_DENYLIST`; if it
  isn't denied, confirm it's registered in `register_all()` and re-exported from
  `commands/mod.rs`. Run with `--debug` to see the synthesis loop.
- **Tool calls time out** — network-bound commands run for minutes; either raise
  the client's read timeout or use `background=true` (see
  [Background jobs](mcp.md#background-jobs)). The server emits progress heartbeats
  for clients that supply a `progressToken`.

## Fuzzing

`fuzz/` holds eight cargo-fuzz targets over the untrusted-input parsers, in
`fuzz/fuzz_targets/`. It is a detached workspace that needs nightly:

```sh
cargo +nightly fuzz run <target>
```

CI runs the targets with ClusterFuzzLite on pull requests (docs-only changes are
skipped) and on pushes to `main`, plus a weekly batch.

## Documentation

The book lives under `docs/` (mdBook). Two pages are **generated** — `cli.md` from
the command registry and `invocation.md` from the binary parsers — via
`cargo xtask gen-docs`; a drift-guard test (`cargo test -p xtask`) fails if the
checked-in copies are stale. The same guard covers `dist/completions` and
`dist/man`: run `cargo xtask gen` after a command or flag change. **Never hand-edit those two files** (or the `cli.md`
preamble, which is emitted by the generator). Every other page is hand-written.

Build the book locally (if `mdbook` and `mdbook-linkcheck2` are installed; CI
pins `mdbook-linkcheck2` 0.13.0):

```sh
mdbook build docs
```

## Issue tracking and commits

Work is tracked in the project's issue tracker.

Commits follow **Conventional Commits** (`feat`/`fix`/`docs`/`refactor`/`test`/
`chore`/…), explaining **why** rather than restating the diff. Reference SUSE
Bugzilla as `bsc#NNNN` / `boo#NNNN` where applicable. Only commit when asked;
inspect `git status`/`git diff` first and stage only intended files.
