# Architecture

This page is a map, not a deep dive: it sketches how mtui is put together so
the rest of the book (and the source) is easier to navigate. For the day-to-day
contributor workflow — toolchain, quality gates, adding a command, testing — see
the [Developer guide](developer.md). For the authoritative contributor spec and
definition of done see `AGENTS.md`, which lives in the repository root.

## Workspace layout

mtui is a Cargo workspace of single-purpose crates. Lower crates never depend on
higher ones; `mtui-core` is the composition root that wires everything together.

| Crate | Job |
|-------|-----|
| `mtui-types` | Domain types + the error hierarchy. Pure, sync, no I/O. Includes the typed `report_document` model of the JSON-native TeReGen report (schema v1.0). |
| `mtui-config` | TOML config + XDG path resolution. |
| `mtui-hosts` | SSH/SFTP (russh), the `Target`/`HostsGroup` model, locks, the pool arbiter. Async. |
| `mtui-datasources` | Shared HTTP; refhosts resolve/search/verify; the openQA/QEM/Gitea/OBS/oqa-search/TeReGen/Slack clients. Async. |
| `mtui-testreport` | Testreport lifecycle (TeReGen v2 document ingest/upload) and the update workflow (actions/checks/export). |
| `mtui-core` | The `Command` trait + registry, `Session`, the dispatch engine, and the wiring that ties the crates together. |
| `suse-mtui` (root) | Facade package (binaries `mtui` and `mtui-mcp`) owning `src/bin/{mtui,mtui-mcp}.rs` behind the `cli`/`mcp` features; its integration tests are in `tests/it.rs`. |
| `mtui-tui` | The report-document editor: a walker over the report JSON Schema, the form model built on it, and the ratatui screen. Pure and sync; depends only on `mtui-types`, so neither the MCP server nor a `--no-default-features` build compiles ratatui. |
| `mtui-cli` | The reedline REPL library, including the terminal handover around the `mtui-tui` editor. |
| `mtui-mcp` | The rmcp server library. |
| `xtask` | Developer tasks run as `cargo xtask`: generated docs, completions and man pages, release tarballs, and the TeReGen corpus survey, schema check, login and write probes. Not published. |
| `fuzz/` | cargo-fuzz harness over the untrusted-input parsers. A detached workspace that needs nightly, so it never affects the MSRV, `Cargo.lock` or stable CI. |

## The command registry is the single source of truth

Every command implements one `Command` trait and is registered into a central
registry by an explicit `register_all()` (no auto-registration magic). Three
consumers iterate that **one** registry:

- the REPL's command dispatch and tab-completion;
- the generated [command reference](cli.md);
- the `mtui-mcp` tool synthesiser, which turns each non-denied command's `clap`
  arg spec into a JSON tool schema.

So adding, renaming, or removing a command updates the REPL, the docs, and the MCP
tool surface together — they cannot drift. See [MCP server](mcp.md) for the
deny-list that keeps REPL-only commands, `config_set` and `teregen_login` off
the wire; `get` and `put` are re-served as in-band transfer tools.

## Session state, not globals

Commands operate on an explicit `Session` (config, the `HostsGroup` targets, the
loaded templates/metadata, the display) passed into each call — there are no
hidden globals.

## Trait injection and the no-cycles rule

The update-workflow doer/check registries live in `mtui-testreport`, but the
install/uninstall template that needs them lives in `mtui-hosts` — the lower
crate. `mtui-hosts` therefore declares a `PlanProvider` trait in terms of its own
types, and `mtui-testreport`'s `WorkflowRegistry` implements it. The rule when
two crates need to cooperate across that boundary: **define a trait in the lower
crate and inject an implementation from the higher one — never introduce a crate
cycle.**

**Inject at the point of use.** `update_flow::perform_install` /
`perform_uninstall` install the provider on the `HostsGroup` immediately before
driving the template. `OperationGroup::plans` has exactly one consumer, so there
is exactly one site that cannot forget. Injecting where the group is *built*
looks tidier but is not equivalent: an earlier design that wired one central
spot was never called at all, leaving `install` and `uninstall` running no
command while still reporting success.

## Contracts

These data-format and workflow contracts keep mtui interoperable with the SUSE
maintenance ecosystem. Each is owed to something live: the RRID grammar to
OBS/IBS/QEM, the `refhosts.yml` schema to the qam-metadata fleet database, the
report document schema to TeReGen, the MCP tool surface to downstream
LLM clients, and the on-host formats to **other mtui processes sharing a fleet**
— including older releases, which is why they are a wire format and not an
implementation detail. The `crates/*/tests/` fixtures are the authority.

- **RRID grammar** — `project:kind:maintenance_id:review_id` and its parse errors
  (see the [FAQ](faq.md#what-is-an-rrid)).
- **`refhosts.yml` schema** — location-grouped on disk, but rows are
  merged/flattened/de-duplicated at load; parses identically to the golden
  fixtures.
- **Report document schema v1** — the JSON schema TeReGen serves
  (`report_document::SCHEMA_JSON`); drift from the live schema is checked at
  load: writes are refused unless every difference is an added optional
  property outside `new_issues` items, a new `$defs` entry without an
  `$anchor`/`$id`/`$recursiveAnchor`, or an annotation (`description`, `title`,
  `$comment`, `examples`, `default`, `deprecated`). Unknown keys are kept
  where they can be paired with the typed model and sent back; an explicit
  `null` on a key the model omits is not resent. A live schema lacking
  exactly the optional `statistics` section and its `$defs` (a rollback or
  staging server) is not drift; mtui records it as not served. Likewise a live
  schema lacking exactly `install.no_targets` (no such property, and
  `minItems: 1` still on `install.targets` and `update.products`): a server
  not yet upgraded. Any part of that change without the rest is drift. A live
  schema lacking `install.not_composed` is not drift either, alone or beside
  those gaps.
- **Remote-lock wire format** — one line, `timestamp:user:pid[:comment]`, shared
  by the operation lock and the pool-claim lock (see
  [Workflow concepts](concepts.md#locking)).
- **Remote history format** — one `timestamp:user:field1[:field2…]` line
  appended to `/var/log/mtui.log` on each enabled host with `sftp_append`
  (append-only, so concurrent testers on one host never clobber one another),
  and read back by `list_history` and the connect-time history check. A
  workflow row is `verb[:RRID]:packages`; `downgrade-sent` records a sent
  rollback and `downgrade` a verified one; `uninstall-sent` a sent
  uninstall and `uninstall` one whose check and reboot passed; and a
  `prepare` row names the RRID unless it ran with `--installed`. The bytes
  of every row are snapshot-tested
  (`crates/mtui-hosts/tests/history_format.rs`).
- **MCP tool names/schemas** — downstream LLM configs depend on them; the
  synthesised, slimmed schemas are snapshot-tested.
- **openQA `BUILD` query string** — `:{type}:{number}:{package}`
  (`crates/mtui-datasources/src/openqa/base.rs::OpenQABase::new`), owed to
  **openSUSE/qem-bot**, which writes it (`types/submissions.py:236`), not to
  TeReGen. Each component is qem-bot's own: `type` mirrors
  qem-dashboard's `incidents.type` column (`git`/`smelt`,
  `mtui_types::UpdateSource`); `number` is the dashboard's own incident
  number, which for **every** SLFO update (all of them Gitea PRs) is the
  review id, not the maintenance id
  (`crates/mtui-datasources/src/qem_dashboard/incident.rs::QemIncident::incident_number`);
  `package` is chosen by qem-bot's `sort_packages` ordering (demote
  arch-suffixed/`-livepatch-` names, then shortest, then alphabetical), not
  plain shortest-by-length. A Product Increment is connected to **neither**
  qem-dashboard nor openQA, so mtui skips the dashboard fetch for PI outright
  rather than querying a service that was never going to answer.

## Deliberate design choices

- **TOML config.**
- **Native OBS/IBS API** for the QAM review workflow, not an `osc` subprocess.
- **Two static binaries** (`mtui`, `mtui-mcp`), no runtime interpreter to
  install.
- **Async I/O** (`tokio`) with true parallel host fan-out.
- **Git-vs-OBS is decided per update, from the report document, not from the RRID.**
  The RRID's shape cannot tell an IBS request number from a Gitea PR number.
  `mtui_types::UpdateSource` is `Git` when the report document's `workflow` is
  `gitea`, `Obs` otherwise, resolved once at load. Every SLFO update is a Gitea
  PR, so a `kind: slfo` document with `workflow: obs` is refused at load. Both
  SLFO kinds (`SLFO`, `SLFO_Kernel`) are Gitea PRs; an `SLFO_Kernel` document
  still has `kind: slfo` (the schema's `kind` enum is closed), and the
  repository is the one the document's PR URL names, not a per-kind setting.
