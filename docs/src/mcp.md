# MCP server

`mtui-mcp` is a [Model Context Protocol](https://modelcontextprotocol.io) server
that exposes mtui's functionality as tools an LLM client can call. Its tool
surface is *synthesised from the same command registry* the `mtui` REPL uses:
each non-denied command becomes one tool, with a JSON input schema derived from
the command's `clap` argument spec, dispatched through the same engine as the
REPL. Adding, renaming, or removing a command changes the MCP tools
automatically. Two commands, `get` and `put`, are denied synthesis and
re-served under the same names as hand-written tools that carry file content
in-band (see [File transfer tools](#file-transfer-tools)) — a path on the
server's filesystem would be meaningless to a remote `--transport http` client.
`put` can still upload a file that already sits on the server, by `source=`, on
either transport, gated by `[mcp] put_dirs`. The underlying semantics of each tool are the command semantics in
the [Command reference](cli.md).

## Building and running

The server lives behind the `mcp` feature, enabled by default alongside the
`mtui` REPL's `cli` feature (see [Installation](installation.md)):

```sh
cargo run -p suse-mtui --bin mtui-mcp -- --help
```

Two transports are served:

- **stdio** (default) — one process == one client. Use this for a local LLM
  client that spawns the server as a subprocess.

  ```sh
  mtui-mcp                       # stdio
  ```

- **streamable HTTP** — many clients, with per-session isolation.

  ```sh
  mtui-mcp --transport http --host 127.0.0.1 --port 8000
  ```

  `--host`/`--port` bind the HTTP listener and are ignored under stdio. The bind
  address is not restricted, but rmcp's DNS-rebinding guard checks each
  request's `Host` header, which must be `localhost`, `127.0.0.1` or `::1`;
  anything else gets a 403. Keep the listener on loopback or behind an
  authenticated boundary (see [Security boundary](#security-boundary)).

Logs go to **stderr**; **stdout** is the transport, so never write to it.
`set_log_level` changes the level of that log, which belongs to the server: under
`--transport http` a call from any client changes it for every session, and none
of it reaches the client. A runtime level replaces the whole startup filter,
per-target `RUST_LOG` directives included. The OTLP tracing diagnostics keep
the startup level.

## Tool profiles

The advertised tool surface can be narrowed with `[mcp] profile`:

- **`full`** (default) — every synthesised tool.
- **`core`** — a curated everyday subset; the rest are filtered out before they
  reach the wire.

Fine-tune with `[mcp] tools_allow` (add specific tools on top of the profile) and
`[mcp] tools_deny` (remove specific tools; deny wins last). See the `[mcp]` table
in [Configuration](configuration.md) for these and the resource caps
(`max_output_bytes`, `max_active_jobs`, session budget, …).

Agent clients should prefer **`core`**: the full surface (90 tools) is sent on
every request, while `core` (56 tools) covers the everyday flow — load →
inspect → run/install → fill the report → approve/reject — without the host
bookkeeping and server-tuning tail. If a workflow never lists the queue or
polls openQA, deny those on top:

```toml
[mcp]
profile = "core"
tools_deny = ["updates", "openqa_overview"]
```

## Security boundary

**Profiles are not authentication or authorization.** They reduce the advertised
tool surface; they do not gate callers. HTTP session isolation is likewise not
caller authentication. Keep the HTTP transport on its default loopback interface,
or place it behind an authenticated boundary you trust to operate the remaining
maintenance tools. Audit records attribute to a session, not a person (see
[Audit log](#audit-log)). The audit trail such a deployment leaves is
local-only unless shipped: see [Shipping the audit
log](#shipping-the-audit-log).

### Permanent deny-list

Some commands are **never** synthesised into MCP tools, under every profile — this
cannot be re-enabled with `[mcp] tools_allow`. The permanent-deny criterion is
stated once, beside the list it governs — see the `MCP_DENYLIST` docs in
`crates/mtui-core/src/registry.rs` — and each entry below names the reason it
meets it.

- The interactive/REPL-only commands, which require a controlling terminal or
  have no headless meaning: `quit`, `exit`, `EOF`, `switch`, `shell`, `help`,
  `edit`.
- `config_set`: it writes operator config — endpoints, credentials, identity,
  timeouts — retargeting the infrastructure the session trusts, with no
  operator-visible artifact. `config_show` stays exposed, so a client can still
  verify the posture it operates under. A `config_set` call is refused as an
  unknown tool.
- The path-based transfer commands `get` and `put`, replaced by the
  hand-written in-band tools of the same names (#434): their synthesized forms
  exchanged server-local paths a remote client cannot read or create. (Only
  the synthesized command forms are permanently gone; the replacement
  hand-written `get`/`put` are ordinary tools — present in `full`, restorable
  under `core` via `tools_allow`, removable via `tools_deny`.)
- `teregen_login`: every call spends one of ~20 challenges/60s for the
  principal, so a looping client would lock the tester out of `commit` and
  `approve`. REPL-only; the REPL operator runs the check deliberately.

Local process execution and terminal launching are not on this list because they
are not in mtui at all. The former `lrun` (run a command as the local process
user) was removed outright — an MCP client already has its own local execution,
and a REPL user is already at a shell. The former `terms` (spawn a terminal
emulator per refhost) went the same way: it duplicated `shell` (#566).

The deny-list is intersected with the live registry and consistency-tested; a
renamed or removed command that leaves a stale deny-list entry is warned about at
boot, so the boundary cannot drift silently.

### `config_show` filtering

`config_show` prints less over MCP than at the REPL (#410). The REPL operator
owns the machine and can read `mtui.toml` directly, so it prints every resolved
value verbatim (secrets as `<set>`). A headless client gets only what it needs
to operate the session: endpoint URLs with embedded userinfo stripped and the
operational tunables/flags. The no-argument bulk dump is refused headlessly —
name the attribute(s) explicitly — as are the operator-local values
(`session_user`, `template_dir`, `refhosts_path`, and a `ssl_verify` CA-bundle
path; its `true`/`false` form is shown). Values `config show` never lists
(the oscrc location, the OBS API URL, lock/history paths) reach neither surface
through this tool.

`whoami` prints the oscrc principal and signing-key fingerprint on both
surfaces by design: it is the remote auth identity the server sees (not
operator-local paths), and a refused `assign` or `commit` is triaged against
it. Key/oscrc/store file paths stay REPL-only. It also prints the process's
instance id and start time (`instance: k7f2ab, started 2026-12-09T13:19:02Z`),
the same values as `session_info`'s `instance` and `instance_started`.

## Session state and isolation

Session state is isolated per session. Under **stdio** one process serves one
client, so there is exactly one config / loaded template set / group of connected
hosts. Under **HTTP** each legacy connection, and each session a client opens with
`session_open`, gets its own isolated session (its own config view, loaded
templates, and hosts), so concurrent sessions never see each other's state. A
handle session belongs to whoever holds its handle, not to a connection (see
[Session handles](#session-handles)). Clients load their own state at runtime via the `load_template` and
`add_host` tools — `mtui-mcp` takes no boot-time update/host flags (see
[Invocation](invocation.md)). `load_template` connects reference hosts only for
an automatic-workflow load (`auto`, not `kernel`) that gets no openQA install
results, and draws them from the report's test platforms, never from the hosts
its installation checks name; `add_host` with `target` asks for a specific one.
See [pool selection](concepts.md#reference-host-pool-selection).

The HTTP registry refuses to create more than `[mcp] session_cap` concurrent
sessions and reaps a session after `[mcp] session_idle_timeout` seconds of
inactivity (disconnecting its hosts, for a client that vanished without ending
its session).

A session's teardown releases its pool claims, removes its operation locks
(with or without a `lock -c` comment) and disconnects its hosts. It runs when
the session ends: on stdin EOF, `SIGINT`, `SIGTERM` or `SIGHUP` under stdio;
under HTTP when the client ends the session (`DELETE`, or `session_close` for a
handle session), when the transport's keep-alive gives up on it, at the idle sweep, and for every session at server
shutdown on the same signals. Under either transport, every session is also
torn down at a shutdown a failed server task starts (see [Shutdown](#shutdown)). A teardown other than a shutdown gives up after 45
seconds; a shutdown has its own budget (see [Shutdown](#shutdown)). None of these is ever refused. Every
teardown logs at WARN, prefixed `close:` or `shutdown:`, what it left on a host
and each template with uncommitted document edits: where the saved copy is, or
that they were never saved and are lost. Nothing runs
on `SIGKILL` or a crash: those holds stay until a later session reaps them
past `[lock] stale_age` / `pool_stale_age` (one day by default) or someone runs
`unlock -t <host> -f` / `unlock -t <host> -p -f` on the attached host
(`add_host -t <host>` with no update loaded), or the hold's lease
expires (`[lock] lease_age`, 15 minutes by default) and a later session of the
same user reaps it. A live lease is never reaped by a release that reads leases; older
releases still reap by timestamp past `stale_age`.
`list_refhosts --free` names the holder, start time, comment and lease of every
lock it finds, without attaching or reaping: each holder object gains `lease`
(`"live"`, `"expired"`, `"unknown"`, or `null` for an unleased line),
`renewed_secs_ago`, `instance`, `mine` (held by the session user) and
`this_process`. A host held only inside this process has no line at all: `since`
is `"unknown"`, the lease fields are `null` and `this_process` is `true`. The
JSON does not tell sessions apart: `pool` is the holding RRID also when another
session has loaded the same update and holds the host.
`list_refhosts` with `mine: true` keeps only the hosts the
session user holds, and `unlock` with `expired: true` removes the session
user's expired leases on the named hosts, or on every refhost.
`list_refhosts` with `summary: true` answers "is there a free host for this
product, version and arch" per slot instead of per host: with `testplatform`
and `free: true` each requested arch gets one row with its free hosts and a
`free`/`busy`/`unknown`/`none` verdict, `none` naming an arch the inventory has
no host for. With `json: true` each row is

```json
{"slot": {"product": "sles", "version": "15-SP6", "arch": "x86_64", "addons": []},
 "hosts": 2, "free": ["host-a"], "locked": 0, "pool": 1, "unreachable": 0,
 "verdict": "free"}
```

Every key is always present: without `free: true`, `free`, `locked`, `pool`
and `unreachable` are `null` and `verdict` is `"none"` or `null`. The counts
never overlap: an operation-locked host counts as `locked` even when also
pool-claimed. The reply is a bare array unless rows were cut; then it is
`{"rows": [...]}` plus `"window": {"kept", "total"}` for `limit`/`offset`,
`"truncation"` for the row budget, and `"probe": {"probed", "total"}` when
`free` left hosts unprobed. A verdict is a snapshot of one testplatform: it
does not reserve the host, a host your own update pool-claimed shows as taken,
and one host can be the only free candidate for slots of two testplatforms.

A session is addressed one of two ways, by protocol revision:

- **stdio, and a legacy HTTP connection** (`initialize`, revisions `2024-11-05`
  through `2025-11-25`): the connection *is* the session. Tool calls need no
  extra argument; over HTTP rmcp keys the connection by `Mcp-Session-Id`, and
  the session ends with it.
- **a stateless HTTP request** (`2026-07-28`, which has no protocol-level
  session): each request stands alone, so the client opens a session with
  `session_open` and passes the handle it returns on every later call. See
  [Session handles](#session-handles).

`mtui-mcp` advertises `2024-11-05` through `2026-07-28` on both transports. A
stateless request that carries no handle is refused, never served on a session
of its own: the SSH connections, pool claims and loaded templates of a session
only exist for as long as something holds it.

### Shutdown

A shutdown starts on stdin EOF, `SIGINT`, `SIGTERM` or `SIGHUP`, or when a
task the server cannot run without ends: the service loop (under HTTP, the
HTTP server) failing, or the signal forwarder or the idle-session sweeper
panicking. It has `[mcp] shutdown_timeout` seconds (default 8) in all:

- From its start every tool call is refused with `server shutting down; the
  call was not started`, no job starts and no new HTTP session opens.
- Every running background job, one a `job_cancel` is already stopping
  included, and every foreground call in flight gets at most
  `min(1 s, shutdown_timeout / 4)` to stop at a checkpoint and is then aborted;
  a foreground call is cancelled as if its client had cancelled it, and answers
  as cancelled.
- Every session and template is then torn down at once against one deadline:
  pool claims released, operation locks removed, hosts disconnected. One hung
  host does not cost another template its release. The interrupted jobs' audit
  records are written alongside, against the same deadline, so a slow audit
  disk does not hold the release.
- The OTLP flush runs last, for what remains of the budget and at least one
  second.

A repeat of the signal that started the shutdown, at least 500 ms after it,
exits at once with status 128 plus the signal number (130, 143, 129) and a
warning that operation locks and pool claims may be left on the hosts. Any
other signal, and any signal after a shutdown stdin EOF or a failed task
started, is logged and the shutdown continues. Under stdio, a signal that arrives before the client
has sent `initialize` exits at once with that status: nothing is loaded yet.
A shutdown a failed task started exits with status 1 once it is done.

The shutdown logs at WARN, prefixed `shutdown:`, each job it interrupted (id,
tool, templates, hosts, and whether it finished, failed, panicked, stopped at a
checkpoint or was aborted mid-operation, when its command may still be running
on the hosts), each job a `job_cancel` was already stopping or releasing the
locks of (id, tool and the state it ended in), each job refused before it
started (id and tool), the calls it interrupted, each host's leftovers,
discarded document edits, and every template or session it could not release in
time, with how the locks it left are reaped: once their lease expires (`[lock]
lease_age`, 15 minutes by default) a later session of the same user reaps them,
and past `[lock] stale_age` / `pool_stale_age` where they are unleased (leasing
off). Keep `shutdown_timeout` below the stop grace of whatever supervises the
server: podman and docker send `SIGKILL` 10 seconds after `SIGTERM`.

## Session handles

The three lifecycle tools are always part of the `core` profile.

- **`session_open`** returns `{"session": "<handle>", "idle_timeout_s": n}`. On
  a stateless HTTP request it mints a new session. Over stdio or a legacy
  connection there is already exactly one, so it returns that session's own
  handle, the same one every time, and mints nothing.
- **`session_close`** releases the session's pool claims, disconnects its hosts
  and invalidates the handle. A stdio process's session and a legacy
  connection's session end with the connection, so closing them is refused.
- **`session_info`** (read-only) reports the `mtui-mcp` process's `instance`
  id and `instance_started` time (RFC 3339 UTC; a changed `instance` means the
  server restarted, see [Instance ids](#instance-ids)), the session's `kind`
  (`process`, `connection` or `handle`), `transport`, `idle_timeout_s`, `idle_remaining_s`
  (`null` on stdio, where nothing sweeps), the loaded `templates`, the
  `active` one, `reports`, `jobs_running`, `locks`, `waiting_exclusive` and
  `faults`.
  `templates`, `active` and `reports` are
  `null` while an exclusive call holds the session. `reports` has one row
  per loaded template: its `rrid`, the `revision` of its report document as
  the `report_*` reads return it (`null` when the template has no document;
  see [`revision` and
  `if_revision`](#several-clients-on-one-report-revision-and-if_revision)),
  `dirty` (whether the document holds uncommitted edits), `busy` and
  `writer`, the [writer tag](#the-writer-tag-writer-and-takeover) holding
  the template's report writes, or `null`. A
  template a running call holds is listed with `busy` `true` and `revision`
  and `dirty` `null`, since reading them would mean waiting for that call;
  its `writer` is still shown.
  That call is one of the `locks` rows. `locks` lists every call
  holding or waiting on this session's registry gate, a template lock or the
  session itself, oldest first: its `tool`, `rrid` (`null` for a gate-only
  request), `job` (a background job's id, else `null`), `gate` (`shared` or
  `exclusive`), `state` (`waiting_resolve`, `waiting_template`,
  `waiting_gate`, `waiting_session` or `holding`; a `waiting_resolve` call
  waits for the session to work out which locks it needs, so its `gate` and
  `rrid` are still `null`), `started_ms` (Unix milliseconds) and `elapsed_s`.
  A call holding several templates' locks is listed once per template, and
  a read waiting for one of them in sorted order (see
  [Locking](#locking-and-busy-sessions)) is also listed `holding` on each it
  has taken; one whose template did not resolve holds no lock and is
  listed `holding` with `gate` `null`.
  `waiting_exclusive` lists each exclusive call waiting for the session's
  registry gate, oldest first: its `tool`, `rrid` (`null` when it acts on no
  one template), `job` (as in `locks`) and `waited_s`, how long it has
  waited. A call leaves the list
  once it holds the gate, is refused or is cancelled; while one is listed,
  shared calls that arrived after it wait for it (see
  [Locking](#locking-and-busy-sessions)).
  `faults` lists each template a non-read-only tool panicked on (`rrid`,
  `tool`, `location`; see [A call that panics](#a-call-that-panics)).
  `session_info` waits for none of them, so it answers while the session is
  stuck. See
  [Locking](#locking-and-busy-sessions).
- **`call_log`** (read-only) renders the session's in-memory log of its tool
  calls since the session opened, keyed per template: each entry's `tool`
  (capped, `"<unknown>"` for an unrecognised tool), `started` (RFC 3339 UTC),
  `duration_ms`, `queued_ms` (how long the call waited to hold the session's
  locks: `0` when it never waited, its wait until refusal when refused),
  `result_bytes` (`null` for a protocol error), `refused` (the call was refused
  as `session busy` or `template busy` and never ran), `outcome`, plus
  `job_id`; a background job also appends a terminal entry (`"terminal":
  true`) with the whole job's duration and its worker's wait. `fanout` marks a
  call that addressed several templates. Without `template`, a per-tool
  summary of every template (`calls`, errors, durations and `queued_ms`
  counting foreground entries only, the `fanout` copy count, and background
  finishes under `jobs`). A template's `queued_ms` plus its `jobs.queued_ms`
  is the time its calls lost to a busy session. Across templates there is no
  exact total: a call over several templates is filed only as `fanout` copies,
  each carrying the call's whole `queued_ms`, and no field joins the copies,
  so summing every template's figures counts such a call once per template
  (an upper bound) and summing the entries without `fanout` leaves it out (a
  lower bound). `refused` stays the count of calls that gave up. With
  it, that template's calls oldest first in absolute `[offset, offset +
  limit)` position (`next_offset`, an absolute position, continues the page;
  a page starting past dropped entries carries `"gap": true`) or its summary with `summary`. `template: ""` shows the calls that resolved
  no template, and an unknown template is an empty ring, not an error — the
  name is echoed canonicalised and capped. The log keeps each template's last
  2048 calls and survives `unload`. Each ring's `dropped` counts the calls it
  has discarded: summaries cover only the kept calls, and offsets count from
  the first discarded call. `evicted_templates` counts whole template rings
  discarded past 64 templates, least recently written first; the `call_log` tool itself is never
  recorded, so polling it does not pollute the data. Like `session_info`, it
  waits for nothing.

Every other tool takes an optional **`session`** argument. A client that cannot
add a tool argument may send the handle in the request's `_meta` under
`org.opensuse.mtui/session`; when both are present the tool argument wins. With
neither, a stdio or legacy-connection call runs on the connection's own session,
and a stateless call is refused with a tool error that names `session_open`. A
handle the server does not know, or that has been closed or swept, is refused
too. On HTTP a handle always resolves, whichever revision presents it: a
stateless request may address a legacy connection's session by its handle. On
stdio only the process's own handle is valid.

The handle is a bearer secret: 256 bits from a CSPRNG seeded by the operating
system, and whoever holds it drives that session's loaded template and its root
SSH access. It reaches the model by design, so treat the transcript like a
credential; the server never writes it to the [audit log](#audit-log), to
OTLP or to its own log at the default levels (raising `rmcp::service` to debug
through `RUST_LOG` makes rmcp log request arguments, handle included), and keeps
only a digest to look it up. Handles do not
survive a restart of `mtui-mcp`, since the sessions they name do not: a handle
has the form `mtui_s_<instance>.<secret>`, and one from another instance (an
earlier process, or another `mtui-mcp` running alongside) is refused with a
message naming that instance and the current one, saying its templates, hosts
and jobs are not reachable here. Adding the
`session` argument grows the tool list by about 70 bytes per tool.

Handle sessions count towards `[mcp] session_cap` with connection sessions, and
the idle sweep (`[mcp] session_idle_timeout`) closes either kind; every call that
resolves to a session restarts its clock. A client that abandons a handle
session without `session_close` holds its pool claims and host connections until
that sweep or until shutdown; the cap bounds how many it can hold.

`session_close` stops the handle from addressing anything at once. If a running
call or background job still holds the session, or a host did not disconnect
in time, the close is incomplete: the reply is `{"closed": false, …}` and the
session keeps its `session_cap` slot. A foreground call that was running closes
the session again when it ends. A background job does not: the session is
retried at the next idle sweep that finds nothing holding it, which can be
well after the job ended, and once at shutdown. The job's result cannot be read
meanwhile, since the handle no longer resolves. A lock release that did
not finish, or that failed on a host an unfinished `add_host` or load left, also
makes the close incomplete. The reply does not name the host, the server's log
does. A host left by an unfinished `add_host` or load is given up then: a lock
still on it stays until it is reaped as stale or removed by hand. An attached
host is tried again only while it is still connected.

## Multiple templates: scoping and fan-out

A session can hold several loaded templates at once (call `load_template` more
than once; loading an already-loaded RRID reloads it, or only makes it active
again when its server copy is unchanged). `list_templates` lists the
set, and each template keeps its own test report and SSH host group.

Every command that acts on a loaded template carries the shared `-T/--template`
and `--all-templates` flags, so its synthesised tool exposes two optional
parameters. The session-level tools — `load_template`, `unload`,
`list_templates`, `list_refhosts`, `updates`, `review_state`, `config_show`,
`whoami`, `set_log_level` — expose neither, and `regenerate` and
`report_artifact_put` expose only `template`:

- **`template="<RRID>"`** — scope this one call to a single loaded template (the
  analogue of the REPL `-T` flag). An unknown RRID returns a clean error.
- **`all_templates=true`** — force fan-out across every loaded template.
- **`all_templates=false`** — suppress fan-out on a tool whose command fans out
  by default, narrowing it to one template instead.

A client still sending `template`/`all_templates` to `unload`, `list_templates`,
`list_refhosts`, `updates`, `whoami` or `set_log_level`, or `all_templates` to
`regenerate`, has the call refused with `unknown argument(s): …` (they were
ignored with a server-log warning in 26.4).
`load_template` never accepted them; `config_show` never took them.

Omitting both parameters resolves per command: a read/annotate tool
(`list_*` other than the session-level ones above, `show_*`, `openqa_*`,
`check_hosts`, `checkers`, `checkout`, `coverage`, `report_check`, `export`,
`set_workflow`, `comment`, `analyze_diff`, `package_diff`, `reload_openqa`, `reload_products`, `set_host_state`,
`set_timeout`) fans out across every loaded template, prefixing each template's
output with an `=== <RRID> ===` banner. A host-mutating or remote-write tool
(`update`, `prepare`, `downgrade`, `install`, `uninstall`, `set_repo`, `run`,
`reboot`, `lock`, `unlock`, `add_host`, `remove_host`, `approve`, `reject`,
`assign`, `unassign`, `request_review`, `commit`, `report_artifact_put`,
`regenerate` without an `rrid`, plus the hand-written `get`/`put` transfer
tools) **never implicitly fans out**: with several templates loaded and neither parameter set, the call
is refused rather than guessed at — the error names the loaded RRIDs and the
`template=` escape hatch, and `all_templates=true` for a call that accepts it
(not `regenerate`, `report_artifact_put`, `get` or `put`, nor a call with an
argument that acts on one template: `json=true`, `timing=true`,
`if_revision=`). This is the same rule the `report_*` tools use for their own
required-with-several-loaded `template` parameter (below).

A fanned-out call that fails on one template keeps running on the others and
reports an aggregate failure at the end.

> `switch` is **not** an MCP tool (moving the active-template pointer is REPL-only
> navigation): over MCP you target a template per call with `template=`.
> `load_template` and `unload <rrid>` **are** exposed — each names its own RRID.
> `list_templates` is available as a read-only listing.

## Locking and busy sessions

Each session serialises its calls with two kinds of lock. A call on one
template takes that template's lock, then the session's registry gate shared:
calls on different templates run in parallel, calls on the same template run
one after another. A call that addresses no template takes the gate shared
only. A read-only tool that fans out over several templates takes each of
their locks, then the gate shared, and runs alongside calls on other
templates. While a call runs on one of them, however long, it waits holding
none of their locks. Only when, 60 s or more after it started, it takes one
and finds another busy (as when they are kept busy in turn) does it take them
one by one in sorted order, holding those it has taken and listing them in
`session_info`'s `locks`; two such reads cannot deadlock because both take the
locks in that order. A call whose template does not resolve (`template=`
naming one that is not loaded, or no `template=` for a tool that acts on one
template while several are loaded, `regenerate` without an `rrid` included)
takes no template lock and no gate, and fails with its own error. Such a
`regenerate` does so only when no other call is using the session at that
instant: otherwise it waits for the gate exclusively, like any `regenerate`,
and is then refused the same way, or with `session busy` if it does not get
it. A forced or
changed reload of a loaded template, `unload`, `regenerate` (with an `rrid`,
or a template it resolves to), the setters, a write that fans out over several
templates and a call with nothing loaded take the gate exclusively, so they
wait for every running call on the session to end.

- `load_template` of a template the session does not hold yet takes that
  template's lock, then the gate shared, so it runs alongside every other
  call, background jobs included; like any shared call, it first waits for an
  exclusive call that was already waiting when it arrived (below). A running
  exclusive call holds the whole
  session, so the load waits for it at most 60 seconds and is then refused
  with `session busy: the session stayed held for 60s; held by: …`. The
  template joins the session once TeReGen has sent it, before its hosts
  connect; a call on it waits for the load to end. A second load of the same
  template waits for the first and then handles it as a reload. If the
  session begins to close while the load runs, the load fails with `the
  session closed while loading <RRID>`, as cancelled where a cancel or the
  server's shutdown stopped it: before the template joins the
  session it connects no host, and after that it releases the pool claims
  and disconnects the hosts it attached.
- `load_template` of a loaded template without `reload`, `force_continue`,
  `discard_authored` or `restore_uncommitted` takes that template's lock,
  then the gate shared, and asks TeReGen whether its copy changed (a
  conditional fetch on the stored `ETag`). When it has not, the template is
  on the kernel workflow exactly when `-k` is asked for (a manual template
  with openQA results, such as one `add_host` switched to manual, is
  reactivated by `-a` and stays manual; a manual template with no openQA
  results is reloaded in full under `-a`, asking openQA again) and the
  template hash still holds, the call only makes
  the template active again, keeping its hosts, logs and document edits, and
  replies `activated <RRID>, already loaded and unchanged on the server (N
  hosts connected); openQA and QEM results and the review state were not
  re-read, --reload re-reads them`; arch notes are not re-read either, and
  `reload` forces the full reload. A `job_cancel` while TeReGen or Gitea is
  still answering stops the call as cancelled, activating nothing. A
  background job on another template does not hold it up; one on the same
  template makes it wait. Otherwise it runs again as a
  full reload under the exclusive gate, refused as below while another call
  holds the session; with document edits not yet committed that reload is
  refused unless `discard_authored` is passed.
- A call waiting for a busy template holds no gate while it waits.
- An exclusive call waits for the calls already running on the session to
  end, for at most 60 seconds, and is then refused with `session busy: …
  held by: …`, naming the calls it waited for. While it waits, a call that
  needs the gate shared and arrived after it, background job included, waits
  too, so the running calls drain and the exclusive call gets its turn. Such
  a call waits only for exclusive calls that were already waiting when it
  arrived: at most 60 seconds before they are admitted, then for as long as
  they hold the gate. It goes on once they have released the gate, are
  refused or are cancelled. Calls that arrived before the exclusive call are
  not held back. The release of host locks after an aborted call (see
  [Cancelling a call](#cancelling-a-foreground-call)) does not yield to a
  waiting exclusive call itself, but it still waits for a same-template call
  that holds the template's lock. `session_info` lists the exclusive
  calls waiting under `waiting_exclusive`; while a call waits for one, the
  `lock wait over 30s` warning names it.
- A background `run`, `update` or `downgrade` holds the gate for its whole
  run, so an exclusive call refuses at once while one runs, naming the job
  and how long it has held the session, as in `session busy: background jobs
  hold the session: update (<RRID>, job <id>, holding 697s)`: wait for it
  (`job_status`) or stop it with `job_cancel`, then retry.
- A `held by: …` or job list in a refusal names each call by its tool, then
  its RRID and job id when it has them, its state and a time in whole
  seconds: how long it has held the session, or for a call still waiting, how
  long it has waited. At most five are named, then `and N more`.
- A background job whose template does not resolve is refused when it is
  called, and no job id is minted. Such a job would fail at once anyway;
  refusing it up front returns the real error synchronously, where a job
  minted while another background job holds the session would instead get
  `session busy: background jobs hold the session: …`. It is refused with
  `not started: template <RRID> is not loaded; …` when the template it names
  is not loaded (or its load failed), and with ``not started: several
  templates are loaded and `<tool>` acts on one template; …`` when it names
  none, several are loaded and the call does not fan out on its own: a tool that [never
  implicitly fans out](#multiple-templates-scoping-and-fan-out) (`run`,
  `update`, `downgrade`, `prepare`, `install`, `uninstall`, `set_repo`,
  `reboot`, `add_host`, `request_review`, `regenerate` without an `rrid`),
  `check_hosts` with `json=true`, or any tool given `all_templates=false`. A
  plain `check_hosts` fans out instead, one job per template. Pass `template=`
  a loaded RRID, or `all_templates=true` where the refusal names it: it does
  not for `regenerate`, nor for `check_hosts` with `json=true` or
  `request_review` with `if_revision`, which given `all_templates=true` are
  refused with `not started: json reports one template; …` and `not started:
  if_revision names one template's document; …`. This is not a `session busy`
  refusal: the same call is refused again until the template is loaded.
  Foreground calls are not checked. With nothing loaded, a background job
  still starts and runs on the hosts added with `add_host`, holding the
  session exclusively while it runs.
- `unload`, `load_template`, `regenerate`, `checkout`, `approve` and `reject`
  on a template another call holds are refused with `template busy: <RRID>`,
  naming the holder when the lock view knows it. Their check for uncommitted
  edits refuses at once, and so does the check of `unload` and a reload for an
  update this session did not roll back (`unload`, `remove_host` and
  `load_template` take `force=true`, `regenerate` `force_reload=true`, to go on
  anyway; see [Locking](concepts.md#locking)); with `discard_authored` and that
  override, or when the template is taken after those checks, `unload` and a
  reload wait at most the host-close budget (45 seconds) for it. Either way a
  refused template stays loaded with its hosts and locks as they were; a
  `regenerate` refused this way after TeReGen rebuilt the template says so
  first (`regenerated <RRID>, but another call holds it, …`). Once they have
  the template, releasing its pool claims and closing its hosts get 45 seconds
  each, so their exclusive hold can last up to 135 seconds, and every other
  call on the session waits with it.
- How long each call waited for the session is its `call_log` entry's
  `queued_ms`.
- A call refused as `session busy` or `template busy` is counted in the
  `call_log` tool's `refused` count under the template it resolved to, or
  under `template: ""` when it resolved none: a call that names no template,
  a session-level tool, or a template neither loaded nor already logged.
- Any wait for the gate, a template lock or the session that passes 30
  seconds is logged at WARN: `lock wait over 30s: <waiter> waits for <lock>,
  held by: <holders>` (at most five holders, then `and N more`).
  `session_info`'s `locks` shows the same calls on demand, including the
  RRID an exclusive call acts on.
- A wait for a busy template is not bounded: it lasts as long as the call
  before it on that template.
- The locks order two clients' writes to one report but do not stop the
  second from overwriting the first; `if_revision` does (see [Several
  clients on one report](#several-clients-on-one-report-revision-and-if_revision)).

### A call that panics

A panic inside one tool call ends that call only; the server and its other
sessions keep running. The call fails with ``internal error: `<tool>` panicked
at <file:line:col>; the call did not complete (<release>). Check the hosts
with `list_locks` before retrying``. The panic's own message stays in the
server log and never reaches the reply, a job record or the audit log, since
it can quote client text.

A panic is handled like a forced [`job_cancel`](#background-jobs): before the
call's locks are given up, the operation locks the call held on its own hosts
are released and named in `(<release>)`, as `unlocked: <hosts>` or the
`still locked`/`unlock FAILED`/`lock state unknown`/`attached without a
confirmed testing lock` clauses a forced cancel uses. For a `load_template` that
panics, these are the hosts of the template it was loading, or, for a full
reload of a loaded one, of every loaded template and those added with none
loaded. Pool claims, connections and history stay as they are, and a call
interrupted by the server's shutdown leaves the release to the shutdown. A
background job that panics ends `failed` with the same text. The audit
record's `outcome` is `panic`, for a call and for a job's `terminal` record.

A tool that is not read-only and panics may leave its templates half-changed,
so they are quarantined. Until a template is unloaded or loaded again with
`load_template`, every other tool that changes it is refused with
``template <RRID> is quarantined: `<tool>` panicked on it at
<file:line:col>, …``, a background job included. Read-only tools, `unlock` and
`unload` still run, and other templates are not affected. A read-only tool's
panic, or one that happened before the call knew its templates, quarantines
nothing. `session_info` lists the quarantined templates under `faults`.

A panic cannot always be contained: a stack overflow or running out of memory
still end the process at once, and a lock taken on a host in the instant
before the panic may not be known yet; `list_locks` shows it. A panic that
ends the server's own transport, signal forwarder or idle-session sweeper
ends the process too, but only after the [shutdown](#shutdown) has torn every
session down, with status 1.

### Diagnosing a stuck process

`session_info` (`locks`) and the WARN lines above are the supported tools. Two
deeper aids are not built in:

- **Task dump or `tokio-console`.** Both `tokio::runtime::Handle::dump` and
  `console-subscriber` need the whole build compiled with
  `RUSTFLAGS="--cfg tokio_unstable"` (the dump also `--cfg tokio_taskdump`,
  Linux x86_64, aarch64 and i686 only), so they cannot be switched on by a
  cargo feature or an environment variable in a release build.
- **Debug symbols.** `[profile.release]` sets `strip = true`, so the binaries
  the RPM spec (`%{cargo_build}`), the `Dockerfile` and the release workflow
  ship carry no symbols and `eu-stack` shows little. Shipping them would mean
  `strip = false` with `debug = "line-tables-only"` (or `split-debuginfo =
  "packed"`) in the release profile, letting the RPM build split a
  `-debuginfo` package, and stripping the tarball and container binaries in
  `cargo xtask package` and the `Dockerfile` separately.

## What `approve` reports on OBS

After an OBS approval (maintenance and PI requests) succeeds, `approve` reads
the request again and, below `approved <rrid>`, prints one line per review
still `new` that belongs to a QA group (a group whose name starts with `qam`)
or to the acting user: `still open: review by group <group>`, or
`still open: review by user <user>`. A group you belong to (read from OBS's
group directory with the request) reads
`still open: review by group <group> (yours: assign -g <group>, then approve again)`:
`assign -g` takes it, and the next `approve` closes it. The automation groups `qam-auto` and
`qam-openqa` are named too, as `still open: review by group <group> (automated)`,
because an open automated review also keeps the request from releasing. At most
ten are named; a `still open: <n> more` line counts the rest. Only when none is
open does it print `no QA review left open on <rrid>`. The read waits at most
10 seconds. If it fails or times out, the one line is
`approved <rrid>; could not re-read its reviews (<cause>), check them`: the
approval stands and the call succeeds, but never with the all-clear line. A
refused or failed approval makes no read. The Gitea path prints only
`approved <rrid>`, since its bot posts the official review asynchronously.
The reply is text only: a command tool returns one text block, so there is no
structured `open_reviews` field. The REPL prints the same lines.

`approve -g` stays refused on OBS. One approval closes every group review
assigned to you, because each `assign` puts the group on your one user review.
To approve several groups, take them first (`assign --all-groups`, or
`assign -g <group>` for each), then call `approve` once without `-g`.

## `assign --all-groups` on OBS

`assign` with `all_groups` takes every open qam group review of a group you
belong to, in one call. It prints `took: <group>, ...` first, then TeReGen's
context lines, then the `open QAM reviews:` line below, and `assigned <rrid>`
last. Run again, it takes only what is still open; when nothing is left but you
hold a group, it prints
`nothing to take: no open qam group review of yours is left; you hold <group>`,
succeeds without posting, and ends with `already assigned <rrid>`. With nothing open and nothing held it is refused,
naming the open qam groups. The groups are posted one at a time: if one fails
after others were taken, the error names the groups taken (they stay
assigned), the one that failed, and the remedy (re-run `assign`, or `unassign`
to hand them back). Nothing is rolled back. A cancel between two posts stops
there and names both sets. Without `all_groups`, `assign` still takes the one
group it can infer, and a request with several open groups of yours is refused
with a hint to pass `-g <group>` or `--all-groups`. `all_groups` conflicts
with `group`. On Gitea it has no effect, and `assign` says so in a `note:`
line.

## The `open QAM reviews:` line

On a maintenance or PI request handled on OBS, `load_template` reads the
request's reviews from OBS while the template loads, and prints before the
`loaded ...` line:

```text
open QAM reviews: qam-sle (you), qam-teradata (unassigned)
```

It names each qam group whose verdict is still owed (automation groups and
accepted groups are left out): `(you)`, `(<login>)` for another holder,
`(holder unclear)` when OBS's records disagree, `(unassigned)`, or
`(unassigned, not your group)`. At most ten are named, then `, N more`; with
none owed it reads `open QAM reviews: none`. If your OBS groups could not be
read, a `note:` says unassigned groups are listed whether or not they are
yours. When two or more of your groups are unassigned, or one is beside a group
you hold, a `hint: assign --all-groups takes <groups>` line follows.

The read waits at most 10 seconds and never fails the load: a failure or a
timeout prints `open QAM reviews: not read (<cause>)`. With no OBS credentials
configured (no oscrc, or no section, `user` or `sshkey` for the API) nothing is
printed; a configured key or ssh-agent that fails is a `not read` line. A load
that fails or is cancelled does not wait for the read. `assign` and `unassign`
read it again; `approve` and a failed `assign` drop it, since the reviews it
names have changed. `report_check` (text output) repeats the last read, without contacting
OBS, as `note: open QAM reviews (read N min ago): ...` below its summary line;
its `--json` output is unchanged.

## Non-interactive prompt behaviour

MCP sessions run with no interactive prompter installed, so a command that would
prompt at the REPL never blocks waiting for input:

- **`approve`** refuses non-interactively on a Gitea checkout-hash mismatch
  (at the REPL it prompts for confirmation, default no) unless `accept_head`
  names the PR head as Gitea reports it now — the refusal prints that head. The
  value is a pin, checked even when the report is not stale, and the LGTM is
  refused again if the head moves before it is posted. A missing Gitea token or
  a failed Gitea call refuses on every surface, since the check never produced
  a verdict to confirm. The reviewer and document checks, the Slack gate and the
  backend's own checks (Gitea: hash gate, assignment, already decided; OBS: `-g`,
  assignment) all run before `reviewer` records or uploads anything, so a
  refusal from them publishes nothing. The verdict check, on OBS and Gitea
  alike, cannot: it reads TeReGen's copy of the document after the upload,
  immediately before posting (`approve` needs `PASSED`; `reject` needs
  `FAILED` and a non-blank top `comment`; an unreadable document refuses), and
  a Gitea head that moves during the upload is refused at the LGTM with the
  reviewer already stored. A document changed on TeReGen after that read is
  not noticed. On Gitea a `job_cancel` that lands during the read stops the
  call with nothing posted. Without `reviewer`, both refuse while the loaded
  document has uncommitted edits. PI requests skip the verdict check.
- **`load_template`**'s interactive "Force continue loading template ?"
  fallback — for a stale checkout hash that TeReGen also refuses to
  regenerate (already hand-edited) — is exposed as the `--force-continue`
  argument; without it the load is unconditionally abandoned, since the
  question's non-interactive default is "no" (openSUSE/mtui#517). A
  force-continued load neither repairs nor bypasses the recorded
  mismatch, so it does not touch `approve`'s refusal above —
  and `commit`, `export`, `reject --reviewer` and `request_review` refuse the
  same way, unless given their own `--allow-stale`, so a stale-loaded report
  cannot be published or overwritten non-interactively either. `approve`'s
  `check_hash()` re-query is live (asks Gitea again, every call) and replaces
  that load-time verdict for `approve -r`; the others instead read whether
  *the load itself* saw a mismatch, so a report that loaded clean and only
  goes stale once the session is already open (a maintainer pushes to the PR
  while `mtui-mcp` still holds it loaded) passes them silently — `commit` is
  the one where that gap is most likely to matter, since it is the publish
  step.
- **Uncommitted edits are saved to disk.** Each `report_*` write saves the
  whole document, the ETag it was made on, the time and the writing process
  (pid, host) to `<template_dir>/<RRID>/document.uncommitted.json` (atomic,
  mode 0600). The save runs after the session lock is released, and the
  reply is sent only once it finished: a reply without `unsaved` means a
  document holding that edit was fsynced and renamed into place, so after a
  panic or `SIGKILL` the file holds every acknowledged edit (and perhaps a
  later one whose reply was never sent), and is never torn. The directory is
  not fsynced, so a power loss can lose the last rename and leave the
  previous complete version. A write that cannot be saved still applies in
  memory, and its reply carries `unsaved` with the reason: the directory is
  owned by another user, or another running mtui owns the copy. mtui clears
  the group and other write bits of a report directory it owns before
  saving, so a umask of 002 does not stop the save. A saved copy (or its
  directory) that is group- or world-writable, or another user's, is not
  read back. Temp files a writer killed mid-save left beside the copy are
  removed by the next process that takes its lock.
- **One owner per saved copy.** The process that writes or restores a copy
  holds an advisory lock on `document.uncommitted.lock` beside it, which the
  kernel releases when the process ends; this also separates two sessions of
  one server. A copy whose owner is still running is never overwritten or
  deleted by anyone else, and `load_template` names it (`belong to another
  running mtui by pid …`) instead of offering it; edits made meanwhile carry
  `unsaved`. On a filesystem without `flock` the lock is skipped, with one
  warning, and two writers can overwrite each other's copy; any other
  locking failure fails that save or discard instead. `regenerate` with
  `discard_authored` never deletes a copy another running mtui owns: it
  says so and wipes the rest of the report directory around it.
- **Restoring after a restart.** A successful `commit`, and `checkout`,
  `unload`, `regenerate` (waiting or `--no-wait`) or `load_template` with
  `discard_authored`, delete the copy this process owns. After a restart,
  `load_template` of that RRID says `uncommitted edits from <time> by <pid …>
  found (<n> sections: …)`, and the report reads as uncommitted, so
  `approve`, `reject` and `commit` refuse, until `restore_uncommitted=true`
  restores the saved document (still uncommitted; `commit` uploads it) or
  `discard_authored=true` deletes it. Meanwhile every `report_*` write, the
  REPL `edit`, `export`, `openqa_overview --export` and a `reviewer` record
  are refused, `request_review` is refused before anything is posted to
  Slack, and `regenerate` refuses the RRID unless `discard_authored`.
  The REPL's `mtui -a/-k` startup load prints the same notice as
  `load_template`. Edits made on a
  server copy that has changed since (another ETag, or none) are never
  restored: `restore_uncommitted=true` then fails with `loaded <RRID>, but
  not restored: …`, naming the sections that differ. Read the saved values
  first with `report_section_read` or `report_issue_read` and
  `source: "uncommitted"`, then `discard_authored=true` deletes the copy, and
  they can be re-applied by hand; the read serves the copy checked at load,
  takes no lock and changes nothing, and refuses a copy another running mtui
  owns. The restore fails the same way when there is nothing to restore or
  the copy cannot be read. A copy is read like a
  server document (its schema errors name the pointer), at most 8 MiB. The
  MCP close logs each template it leaves with uncommitted edits, with the
  saved path when this process's last save of them reached the disk, and
  otherwise that they were never saved and are lost.
- A **command timeout** aborts immediately instead of offering the REPL's
  wait/retry prompt.
- **`comment`** and **`commit`** take their text/message as a required argument
  (no editor/stdin prompt), and **`regenerate`** gates overwrite on the `--force`
  flag rather than a prompt.
- On a Gitea pull request, **`comment`** refuses text containing
  `@<group>-review:` (anywhere in the text, any letter case) before sending
  it: the review bot ([`group-review`](https://src.opensuse.org/git-workflow/autogits/src/branch/main/group-review/main.go#L33-L79))
  reads such a line as an approval or, whatever else follows the colon, a
  decline, and a decision goes through `approve` / `reject` and their checks.
  **`reject`** refuses the same in its `message`, before the reviewer upload.
- On a Gitea pull request, **`assign`** / **`unassign`** accept a `user` override
  only if it is a Gitea login (letters, digits, `-`, `_`, `.`, starting with a
  letter or digit), since it is written into the assignment comment.

SSH authentication is public-key only in every surface. A failed key auth reports
the host as unreachable; `mtui-mcp` never falls back to a password prompt.

## File transfer tools

The hand-written `get` and `put` tools replace the synthesized commands of the
same names (#434), carrying content in-band in both directions. The REPL
`get`/`put` commands work on literal paths instead, with downloads landing in
`{report_wd}/downloads/{name}.{host}`.

With no template loaded, both tools act on the hosts added with `add_host`, as
the REPL `put` does, so a fleet pass needs no update loaded. A `template` that
is not loaded is still refused. Such a transfer runs on the session itself, so
it first waits for every call already running, such as a `list_refhosts --free`
or `updates`, and holds new calls back until it finishes. A slow reply is that
wait, not a lost call; do not send the transfer again.

### `get` (read-only)

Downloads `remote` (an absolute file path; folders are not supported in-band)
from every enabled host and returns, per host, the remote `size`, a
`truncated` flag, and the content: UTF-8 as `content`, binary as `content_b64`
(standard base64). Reads are capped per host at `[mcp] max_input_bytes`,
enforced while reading — a host never buffers more than the cap (`0` disables
it and reads the whole file) — and each host gets an equal share of the
`[mcp] max_output_bytes` wire budget. The read itself stops at that share (plus
one UTF-8 code point), so a file is classified as text or binary only by the
bytes that can be returned: a file whose first non-UTF-8 byte lies beyond the
returned window comes back as `content`. With a cap set, `size` is the file size
the server reports when the file is opened, so it can differ from the returned
bytes if the file changes during the read; a server that reports no size fails
the call, naming the host, rather than being read without a bound. Without a
cap, `size` is the number of bytes read. Truncation never splices a notice into
the content: the `truncated` flag and `size` are the signal. Pass `hosts` (a
list of connected hostnames) to retry or page a subset when one host's file was
truncated; unknown or disabled names refuse the call. Any host failure fails the whole
call with the host named — partial content is never returned as success.

### `put`

Uploads a payload — `content` (UTF-8), `content_b64` or `source`, exactly one
of the three — to `<target tempdir>/<filename>` on every enabled host, the same
destination the REPL `put` uses. `filename` must be a bare name (no path
separators); with `source` it defaults to the basename of the path you named.
A payload above `[mcp] max_input_bytes` is refused outright: truncating an
upload would corrupt it. Any host failure fails the call with the host named.
Pass `hosts` (a list of connected hostnames) to write to a subset; unknown or
disabled names refuse the call before anything is written, and the reply lists
only the hosts written. Each host written records the upload in its command
log, so a report can quote it with `{{file:}}` (see
[Quoting the command log](#quoting-the-command-log)).

`put` neither takes nor checks the operation lock (`/var/lock/mtui.lock`): it
writes to a host even when another owner holds that host's lock, because an
upload is not a zypper transaction. To leave such a host out, name the others
in `hosts`, or disable it with `set_host_state` first.

`source` is an absolute path of a file on the machine running `mtui-mcp`, so the
bytes never pass through the model. It works on both transports and is off
until the operator lists directories in `[mcp] put_dirs`; without it the call
is refused. The file must be a regular file whose resolved path (symlinks
followed) lies strictly inside a listed directory, in any depth; anything else
is refused before a lock is taken or a byte is sent, and a path outside every
listed directory is refused the same way whether or not it exists. The refusal
lists `put_dirs`. The file is read once, so the bytes that are size-checked,
hashed and uploaded are the same buffer. The reply gains
`source: {path, bytes, sha256}` — the resolved path, the byte count and the
SHA-256 of what was uploaded.

> **List only directories whose contents may leave the machine and that only
> the operator can write.** A file that someone else can place or swap in a
> listed directory (or in one of its parents) is uploaded to every host. Final
> symlinks are refused at open, but a directory component swapped between the
> check and the read is not defended against.

The destination path is unchanged, but a file is
published atomically (see [Uploads](configuration.md#remote-uploads)): readers
of `<filename>` see the whole old file or the whole new one, an existing
symlink or hardlink at that name is replaced rather than written through, and
the file ends up mode `0770`. A host whose server lacks `posix-rename@openssh.com`,
or whose destination directories other users could swap, is refused by name
and nothing is written there.

## Command behaviour notes

- Every tool schema sets `additionalProperties: false`, so an argument the tool
  does not declare is refused with `unknown argument(s): …`.
- `review_state` (read-only) takes one or more RRIDs or Gitea pull request
  URLs in `update` and needs no loaded template. It only reads: no assign, no
  lock, no regeneration, no load. Each row names the holder of each QA
  group's review (`owner`), the state of that review (`gate`), when it got
  there (`since`), when the update was created, the pull request head and
  base branch, and the template (`current`, `stale`, `generating`,
  `missing (<code>): <first error line>`, the code and the error each only
  when TeReGen gave it, or `n/a` for a bare pull request URL, which names no
  RRID).
  - `<code>` is TeReGen's code for the failed generation job (`no_qa_rpms`,
    …), passed on whatever it is and cut after 80 characters; mtui never
    derives one from the error text. `--json` has it as the `template`
    object's `code`, left out when there is none. For `no_qa_rpms` (none of
    the update's RPMs is in its QA repositories) the object also has
    `searched`, the repositories TeReGen looked in, and, when TeReGen names
    them, `binaries` and `src_rpms`, the packages built. A list that is left
    out is unknown, `[]` is empty. `searched` lists at most ten, without URL
    userinfo and each cut after 200 characters; `searched_omitted` counts the
    rest and is left out when there is none. The text adds a `no_qa_rpms:
    <update>: TeReGen searched <repositories>` line under the `composed:`
    lines and their note, followed by `; binaries <names>` and `; source
    packages <names>` when TeReGen names them (`no binaries`, `no source
    packages` for an empty list), with at most ten of each list and `, and
    <n> more`, each name cut after 80 characters. An empty or unsent
    `searched` is left out of the line, and when no list of packages was sent
    either there is no line. `--json` lists every name, each cut after 300 characters.
  - SLFO: the gate comes from the group's latest review on the pull request
    that carries a verdict and is not dismissed — a later comment or draft
    does not count: `owed` (review requested, or the group only commented,
    which carries no verdict but clears Gitea's request), `approved`,
    `changes-requested`, `…, stale` after a push, `closed` when the pull
    request was closed with the review owed, `-` when the group has no
    review. A review whose state, reviewer, `dismissed` or `stale` cannot be
    read makes the gate `?` with the reason; a team review request is not the
    group's and is skipped. `approve`, `reject` and `assign` count a
    decision comment as "already decided" only while these reviews do not
    show the group's review owed again, yet the two can still disagree: a
    pull request approved with no decision comment is `approved` here but
    still open to `approve`, and `assign`'s review-requested guard reads the
    requested reviewers.
  - OBS: per qam group `new`, `new (assigned)` (an assign accepted the group
    review and its user review is open) or `accepted`, or the request's own
    state once it left review. Automation groups (`qam-auto`, `qam-openqa`)
    are in `--json` with `"automated": true` and left out of the table.
  - An SLFO or SLFO_Kernel RRID's pull request is the one its published
    document names (its number must be the RRID's); without that document the
    row fails and asks for the URL. Its base branch must be `slfo-<codestream>`
    (`slfo-1.2` for `SUSE:SLFO:1.2:<n>`), and an SLFO_Kernel RRID's
    `slfo-kernel-<codestream>` (`slfo-kernel-1.0` for
    `SUSE:SLFO_Kernel:1.0:<n>`); any other, or none, fails the row
    with the reason under the table and leaves its cells `?`. A bare pull
    request URL names no RRID, so its base branch is shown, not judged.
  - A value that cannot be read is `?`, `-` means nothing (nobody, no
    review), `n/a` does not apply. A source that fails is named under the
    table (`gitea`, `obs`, `teregen`, `document`, `composer`) and the call is then a tool
    error carrying the partial table; a cancel prints the rows already read
    and fails `read N of M updates` (`read the routes of N of M updates` when
    every update was read and only the `route` read was cut short: a row
    whose route was read carries it, the others carry none) — unless a
    lookup of a row or route already read had failed, which the error then
    names first. An owner the open reviews and the
    review history disagree on is `?` with a `note:`, and `--mine` is then
    `?` too.
  - `--json` prints `{"rows", "failed", "notes"}`; each row's values are
    typed objects (`{"status": "known", "value": …}`, `{"status":
    "unknown"}`, …), so a client never parses `?` or `approved, stale`.
  - For an SLFO pull request, each row's `composition` names the products
    composing each binary, read from the published document's
    `install.targets`: `{"status": "known", "groups": [{"binaries":
    ["<binary>"], "on": [{"product", "version", "archs"}]}], "not_composed":
    {"status": "known", "value": ["<binary>"]}}`. Binaries composed by the
    same products, versions and architectures share one group, so each name
    and each product list is sent once. `not_composed` names the built
    binaries the document's `install.not_composed` lists: those no product
    repository of the update lists on any architecture, names only (the
    versions and architectures built are in `report_section_read`). It is
    `{"status": "known", "value": []}` when the document says there are none,
    and `{"status": "unknown"}` when it does not say, as for an SLFO report
    from before TeReGen served the key; then `groups` may not hold all of the
    update's binaries. The
    text adds one `composed: <update>: <products>` line per row
    (`SLES-SAP 16.0 only` for one product, `(not every binary on each)` when
    the binaries' products differ; `no install targets in the document` when
    it lists none), followed, when `not_composed` is known, by `not composed:
    <update>: <binaries>` (`none` when empty; ten names, then `, and <n>
    more`; the JSON has them all), a minimal report's row included. When any
    row's composition is known, not a minimal report's, and its
    `not_composed` unknown, one `note:` line says that for such an update the
    report does not say which built binaries no product composes. The text
    summary ignores architectures; the JSON has them. Product, version,
    architecture and binary name are sanitised like the row's other text.
    The document counts only when its `update.origin.commit`
    is the pull request head, whatever TeReGen's template status says.
    When that document is a minimal report (`install.no_targets` and no
    install target), the
    row's `composition` stays `known` with empty `groups`, and that row
    alone also has `nothing_to_install: {"reason", "searched",
    "searched_omitted"?}`: TeReGen's reason and the repositories it searched,
    without URL userinfo: of a value that holds an `@`, only `***@` and what
    follows its last `@` is shown, so a mail address, or an `@` in a URL's
    path, hides the text before it too. `report_section_read` and
    `report_field_read` still return the document as it is. `searched` lists at most ten;
    `searched_omitted` counts the rest and is left out when there is none (the
    text ends `, and <n> more`). A reason is cut after 80 characters and a
    repository after 200, marked `…[truncated]`. `reason` is `not_composed`
    only when TeReGen sent exactly that: a value that merely reads so once
    its invisible characters are dropped is given with them escaped
    (`not_composed\u{200b}`). Its line is `composed: <update>: none (minimal
    report with nothing to install: no product composes this update; TeReGen
    searched <repositories>)`, with `TeReGen gave the reason "<reason>"` for
    another reason and no `; TeReGen searched …` when none is named. The row
    costs no request more than a full one.
    Without a document, with one TeReGen flags stale or generated from
    another commit, or when the commit or the head cannot be read, it is
    `{"status": "unknown", "reason"}` (`composed: <update>: unknown:
    <reason>`), never "composed nowhere"; another commit leaves the row
    unfailed, as the `template` column already says `stale`. A pull request
    URL names no RRID, so no document is read and its composition is unknown
    too. A maintenance or PI update is `not_applicable` and prints no line.
  - `route` (or any `binary`) adds where each binary of an SLFO update ships,
    read from the product-composer files of the products its codestream
    feeds (`[composer] products`; for a pull request URL the codestream of
    its `slfo-<codestream>` base): per binary and product the top-level
    `groups.yml` groups listing it, the media composing it on at least one
    architecture (a flavor's `product_directory_name`, such as
    `SLES-HA-16.0`, else its `name`, else its key in `flavors`, a value the
    flavor leaves unset being the file's; a file
    without flavors is one medium, named by its own `product_directory_name`,
    else its `name`, else its path), and one
    class:
    `composed`, `listed_not_composed` (in `groups.yml`, on no medium of
    `default.productcompose`), `package_hub`, `unsorted` (in
    `unsorted.yml`) or `not_found`. The binary's own class is the strongest
    over its products. `not_found` never means "not shipped": binary names
    differ from source names. The names are `binary`'s, which are not
    checked against the update, else the published
    document's `install.targets` and `install.not_composed` while the
    template is `current`; otherwise
    the route is `unknown` with the reason, as for a bare pull request URL
    without `binary`. Maintenance, PI, SLFO_Kernel and a codestream without
    data (`1.0`) are `n/a`. Without `binary`, no composer file is read for a
    row with `nothing_to_install` whose template is `current`, whose
    codestream has data and whose `install.not_composed` is absent or empty:
    its line is
    `route: <update>: none (minimal report with nothing to install: <reason>)`,
    and its JSON `route` is `known`, `from` the `document`, with empty
    `products_read` and `binaries`. Once read, the files of a product branch are
    kept for the session, so a later change to them is seen only by a new
    session. A failed read (auth, timeout, 5xx, a 404 for `groups.yml` or
    `default.productcompose`) makes the route `unknown`, is named under the
    table as `composer`, and fails the call; it is not kept, so the next
    call reads again. A 404 for
    `PackageHub.productcompose` or `unsorted.yml` means the product lacks
    the file. An empty `unsorted.yml` holds no entry; an empty `groups.yml`
    fails the read. A composer file product-composer itself would refuse (a cyclic
    or undefined package set, a set defined twice for one flavor and
    architecture, a list holding something other than a name) fails the same
    way, as does one using `__all__` (every built binary, which the files
    alone cannot list) or nesting package sets more than 100 deep. Package
    sets are compared by package name only: a versioned `sub` or `intersect`
    removes or keeps the package whatever its version. An empty `binary`,
    or one holding whitespace or a control character, is
    refused. `--json` carries it as the row's `route`
    (`{"status": "known", "codestream", "products_read": ["owner/repo#branch"],
    "from": "given"|"document",
    "binaries": [{"binary", "class", "products": [{"product", "class",
    "groups", "media"}]}]}`). The text prints the rows, then the `composed:`
    lines and their note, then the `no_qa_rpms:` lines, then the `route:`
    lines, then `could not read:`, then the other notes. `composition` is the
    report document's view and `route` the composer files' at the branch
    head, so the two can differ for one binary: one that `not_composed`
    lists may route as `composed`.
    `products_read` names every product of the codestream, and a
    `known` route has read them all, so a product absent from a binary's
    `products` was read and does not hold it. Where `products_read` is empty,
    as above, no composer file was read. The `route` value is bounded
    per update and per call; the row's `composition` lists every composed
    binary of the document. A route shows at most 20 binaries, the weakest
    class first (`not_found`, `unsorted`, `listed_not_composed`,
    `package_hub`, `composed`) and by name within a class, so a binary no
    composer file composes is shown before a composed one; the rest are counted
    by class in `binaries_omitted` (`{"listed_not_composed": 2,
    "composed": 38}`; `and 40 more (2 listed, not composed, 38
    composed)` in text). The names of the counted ones are not printed:
    passing some as `binary` routes exactly those. The routes of one call show at most 40
    binaries between them, taken in the order the updates are named: a
    route past that has fewer `binaries` than it could show (none, once the
    40 are spent) and counts the others in `binaries_omitted`, and a `note`
    says how many routes were cut, so route such an update in a call of its
    own. The number of updates in a call is not bounded, and each adds its
    row to the reply. An answer lists at
    most 10 groups and 10 media and counts the rest (`groups_omitted`,
    `media_omitted`). `products` holds only the products whose files hold
    the binary, so it is empty for a `not_found` one; `groups`, `media`,
    their `_omitted` counts and `binaries_omitted` are left out when empty
    or zero. A name from the composer files or the
    document, like a failure's reason, is printed as one line without
    control characters, cut to its first 300 characters and then marked
    `…[truncated]`; two names that differ only in what that removes print
    alike, as two entries.
    A route that is `unknown` because the template is not current quotes the
    `template` cell in its reason, the failure's code included.

- `coverage` (read-only) answers, per declared test-platform slot of each
  loaded report (a platform in `install.test_platforms` and one of its archs),
  whether `testing.install.checks` holds a check from a host the refhosts
  inventory resolves for that slot with the testplatform query `add_host`
  builds: `checked` (with the host), `no-refhost`, `owed`, `not expected` (an
  uncovered slot in the kernel workflow, which records no install check) or
  `unreadable` (the platform's base, addon or archs could not be read back, so
  nothing is matched against it; a warning line comes first). Unlike
  `add_host`, which draws one host for identical queries, every declared
  platform and arch gets its own row. A check counts for one slot at most; the
  checks that count for none are listed with the reason: the inventory is
  unavailable, the host is not in it, the host serves no declared slot, or
  every slot it serves is counted for another check. It contacts no host and
  does not judge what a check shows. A report with no declared platforms is an
  error, never "nothing owed"; when the inventory cannot be read or holds no
  hosts, the first line says so and no slot is `checked` or `no-refhost`. In
  the auto workflow openQA install jobs are not counted against the slots.

- `list_metadata` and `updates` show the QEM Dashboard's embargo flag,
  read from its incident list (`/api/incidents`): `yes`, `no`, or `unknown`
  with a reason. `no` comes only from an incident that was read, paired with
  the update and carries `embargoed: false`; no paired incident, a missing or
  non-boolean flag, a failed read and a cancel are all `unknown`, never
  `no`. An incident is paired by its dashboard number (the review id for
  SLFO, the maintenance id otherwise), its type, and its project when that
  can be derived: always for a classic update, and for a git one from a pull
  request URL that names the update's own pull number (`openqa_jobs` and
  `openqa_overview` take the project from any pull request URL). Without a
  project the number and type must match exactly one incident, and since
  pull request numbers repeat across repositories that incident must also
  share a source package with the update, or the state is `unknown`; when
  the URL names another pull number the reason says so (`its pull request
  URL names another pull request, …`). A Product Increment has no incident
  and is always `unknown`.
  - `list_metadata` then shows `Composed`, the products composing the loaded
    SLFO update's binaries as `review_state` summarises them, from the
    template as it was loaded (a push since is not seen until it is loaded
    again): `unknown (<reason>)` without a document or when the load
    proceeded on a stale one, `n/a` for a maintenance or PI update;
    `--json` carries it as the first `metadata` row. A known value ends
    `(not composed: <binaries>)` with the binaries the document's
    `install.not_composed` lists (ten names, then `, and <n> more`),
    `(every built binary is composed)` when it lists none, and
    `(built set unknown: binaries no product composes are not shown)` when
    the document does not say, except for a minimal report not loaded stale:
    that is `none (minimal report with nothing to install: …)` as
    `review_state` words it, followed by `(not composed: <binaries>)` when it
    names any or `(every built binary is composed)` when it lists none, and
    nothing when it does not say; `--json` then also has `review_state`'s
    `nothing_to_install`.
  - `list_metadata` puts `Embargoed` first and reads the dashboard once per
    template; a failed read shows `unknown (<reason>)` and the call still
    succeeds. `list_metadata --json` prints `{"rrid", "embargoed",
    "embargoed_reason", "metadata": [{"label", "value"}]}` for one template
    (it never fans out: pass `template` with several loaded);
    `embargoed_reason` is `null` unless the state is `unknown`. A git
    update without a pull request URL of its own pull number is `unknown`:
    with no repository to check, the incident cannot be confirmed as its
    own.
  - `list_metadata` shows each value as one line without terminal escapes or
    invisible characters, and as `?` when nothing printable is left of it.
    The category, rating, packager, reviewer, Slack review, product and test
    platform are cut at 300 characters, marked `…[truncated]`; the repository,
    pull request, build check and test report URLs, the lists of packages,
    bugs and Jira issues and the reason beside `Embargoed` are never cut. A
    user name and password in those URLs are shown as `***`. The `metadata`
    rows of `--json` keep the report's text as it came, except `Composed`,
    which mtui cleans and cuts in both forms.
  - `updates` reads the dashboard only when asked, with `field:
    ["Embargoed"]` or `embargoed`, and then once for the whole queue, never
    per row. `embargoed` (`yes`, `no`, `unknown`, `all`) filters before
    `limit`/`offset`; `no` never matches an unknown row, `unknown` matches
    every row whose state could not be read, `all` keeps every row and only
    adds the state. Every row shows the state: the default layout appends
    `embargoed=<state>`, and a `field` list without `Embargoed` gets it added
    last. With `json`, rows gain `qem_embargoed` and
    `qem_embargoed_reason` whenever the dashboard is read, which with `json`
    means `embargoed` was passed (`field` cannot be combined with `json`); a
    row without them means the dashboard was not asked. A queue row names no
    workflow, so its RRID kind stands in: a Maintenance id is paired as a
    classic incident, an SLFO review id as a git pull request number. An
    SLFO row whose `url` is a pull request URL of that number on the
    configured Gitea origin (`[gitea] url`) is paired within the repository
    the URL names, as a loaded git update is; a missing `url`, one that is
    not such a URL, one on another origin, or one naming another pull number
    leaves the row unpaired by repository, and then the number must be
    unique and share a package with the row's `srcrpms`. When the dashboard
    cannot be read (or no HTTP client can be built for it) every state is
    `unknown`, the text listing opens with a `warning:` line, and the call
    fails after the listing.

- `updates` with `live: true` reads each shown row's review gate, owner and
  template as `review_state` does, after `limit`/`offset`. `review_group`
  lists a row in any of its groups, so a row is judged on the `review_group`
  groups its own review groups also name (all of them when the row names
  none); without `review_group`, on the qam groups TeReGen lists it for.
  Automation groups (`qam-auto`, `qam-openqa`) never count, and the call is
  refused, before any request, when `review_group` names one. The output
  starts with the summary (`live: read N of M shown rows: …`), the `dropped N
  rows whose verdict is no longer owed: …` line in the unassigned and `mine`
  views, and the untracked list's line (not read without `[gitea] pulls_repo`,
  `PARTIAL` with the reason when cut short, unknown when it failed), then,
  with `[gitea] kernel_pulls_repo` set, the kernel queue's `untracked kernel
  list` line, so a
  capped reply keeps them; each row's live cells are one bounded line. Rows
  held by someone the view does not admit, rows not concluded (no review of a
  group, or groups that disagree) and rows whose read failed are listed apart;
  a failed read makes the call a tool error carrying the listing and naming
  those rows. With `json: true` it is one document, `{"summary", "rows",
  "held", "unsettled", "live_failed", "dropped", "untracked",
  "untracked_kernel", "notes", "truncation"?}` (`untracked` is an object with
  its `status`, counts, `rows` and `dropped`; `untracked_kernel` is the same
  for the kernel queue, `not_read` while its key is unset); each row's `live` object carries `standing`, `owner`,
  `gate`, `since`, `created`, `template` and `composed` (`review_state`'s
  composition summary) as the row shows them (unknown is `null`) and the
  typed read under `review`, whose `composition` keeps its `status` (and
  `reason`) but not its `groups`, and whose known `not_composed` has a
  `count` in place of its `value`: ask `review_state` for those. When the
  document lists, in `install.not_composed`, binaries no product composes,
  `composed` ends `(<n> built binaries not composed)` (`(1 built binary not
  composed)` for one, `(every built binary composed)` when it lists none),
  a minimal report's cell included; a known cell with neither is a report that
  does not say. A missing
  template reads `missing (<code>): <first error line>` as in `review_state`,
  and `review.template` has its `code` but none of the lists beside it. For a
  minimal report at the pull request head `composed` is `none (minimal
  report with nothing to install: no product composes this update)`, or
  `TeReGen gave the reason "<reason>"` there, and `review` has
  `review_state`'s `nothing_to_install` with its `reason` alone: ask
  `review_state` for the repositories. When any row's composition is known,
  not a minimal report's, and its `not_composed` unknown, `notes` (a `note:`
  line in the text) says that for such an update the report does not say
  which built binaries no product composes. It fails the same way. Without
  `live` the tool's output and cost are unchanged. The tool is still
  advertised `read_only: false`; `live` adds only reads.
  - Together with `embargoed` (or `field: ["Embargoed"]`) the embargo filter
    runs first, before `limit`/`offset` and the row budget, so a row it drops
    costs no live read. The default layout shows `embargoed=<state>` before
    the live cells; a filter that leaves no row gives its message (or a
    document with no rows, with `json`) and still reads the untracked list; a
    dashboard that cannot be read fails the call after the listing, named
    ahead of any live failure and outranking a cancel. An untracked pull
    request has no queue row to pair with a dashboard incident, so its state
    is `unknown`: `embargoed` `yes` or `no` leaves the untracked list unread
    and says why, `unknown` and `all` read it and show that state.

- The `openqa_overview` and `openqa_jobs` tools hide their operator override
  flags (`--url-openqa`, `--url-dashboard-qam`, `--url-qam`, `--test-pattern`,
  `--no-fetch`, #410): a headless client uses the operator's configured
  endpoints, and a sent one is refused as an unknown argument.
  The REPL keeps every flag.
- `openqa_jobs` ends each red row with its failed modules from the listing it
  already reads. Its `history` (0-50, default 0) costs one or more openQA
  requests per distinct red scenario among the rows it prints (at most 100
  scenarios, up to 51 pages each, four at a time, two minutes in all): a
  failed or timed-out lookup is named on its row and in a `warning:` line
  ahead of the summary, and fails the call after the listing, so a missing
  history never reads as "fails nowhere else". A `job_cancel` keeps the
  listing printed and marks the unread scenarios `not read: cancelled`.
- `openqa_jobs` with `summary: true` returns, instead of the rows, one
  `result (n): id, id, …` line per result and a `still pending (n): …` line;
  `n` is always the number of ids on its line. It is refused with a non-zero
  `limit`, `offset` or `history`. `softfailed` is not a failure, so its line
  needs a call without `failed`.
- `install`, `uninstall`, `prepare` and `downgrade` resolve each checked
  host's transaction with a dry run first and fail by name a host where it
  would remove a protected package the call did not name, or where the dry run
  fails (a `104` "not found" dry run is not a failure; see [Removal
  guard](concepts.md#removal-guard)); `downgrade` also fails a host where it
  would remove any package outside the update's package list, while
  `install`, `uninstall` and `prepare` only report those. `downgrade` sends
  each host one transaction over exactly the `name=version` set its dry run
  judged, without `--force-resolution`, so a dry run stopped at a solver
  problem fails the host as `<host>: the rollback's dry run stops at a
  dependency problem that only --force-resolution resolves …`; a cancel
  before that transaction stops it on every host. Other removals come
  back as `<host>: the transaction also removes …`. `update` does the same in
  both its prepares: a host its first prepare refuses is left out of the patch,
  its reason comes back once as `<host>: its prepare was refused: …` however
  the update ends, and the failed result names the host; a host its
  `--newpackage` prepare refuses comes back in a `newpackage prepare after
  update failed (…)` warning while the update stands. SLE 11 and `YUM` hosts
  are not checked. A transactional host is checked in `install` and
  `uninstall` only when its booted snapshot is the btrfs default one, and in
  `prepare`, `downgrade` and `update` only when the default snapshot holds the
  booted one's packages; each unchecked host comes back once as `<host>:
  <reason>, so what the transaction removes was not checked`. So does a
  transactional `install` whose dry run fails without a solver problem or
  cannot be read, as it resolves against cached repository metadata.
  `allow_removal: true` skips the check (on `downgrade`, and on the rollback of
  a failed `update`, it also puts `--force-resolution` back). `run` is not
  checked.
- `update`, `prepare`, `install`, `downgrade` and `add_host` on a loaded
  update first read who holds its review and refuse, before any host is
  touched, when you do not hold it: nobody holds it (`assign it first`),
  another user does (`held by <user>`), or the read failed, which never counts
  as held (see [Review hold check](concepts.md#review-hold-check)).
  `allow_unassigned: true` skips the read; its use is in the audit record's
  `args`. With `background: true` the refusal fails the job, not the
  dispatch. `uninstall` and `add_host` with nothing loaded are not checked.
- `check_hosts` runs up to seven root commands per host (`rpm -q`, `df -Pk /`,
  `systemctl --failed`, a `grep` of the section headers of
  `/etc/zypp/repos.d/*.repo`, then `zypper -n --no-refresh verify --dry-run`,
  `zypper -n --no-refresh lp` and `zypper -n needs-rebooting`, on a read-only
  root together with `/`'s `subvolid=` from `/proc/self/mounts` and `btrfs
  subvolume get-default /`), so it is **not** advertised `readOnlyHint` and
  writes an audit `intent` record. It takes neither the operation lock nor a
  pool claim, writes no history row, keeps its probes out of the host log
  (`show_log` and `export` never see them) and changes no package or
  repository. The three zypper probes take the ZYpp lock while they run, and
  mtui's update script does not wait for that lock. Before each of them it
  reads the operation lock `/var/lock/mtui.lock` (never taking, writing or
  reaping it): on a host where another session holds it, or the file is
  unreadable, that probe is not sent and its check is `unknown`, naming the
  holder and the time the lock was taken and saying that, if no other mtui is
  claiming it, `unlock -t <host> --force` removes it, or it is reaped once
  older than `[lock] stale_age`. Each zypper probe runs under the host's
  `timeout --kill-after=5 50`, which sends zypper SIGTERM after 50 s and
  SIGKILL 5 s later, before
  mtui stops waiting at 60 s; that the ZYpp lock is free afterwards is not
  verified on a host. GNU `timeout` was captured on SLES 11-SP4 (coreutils
  8.12) as well; on a host without one the probe falls back to plain,
  unbounded zypper. A lock read that gives no answer within 60 s stops the
  host; one that fails is tried again before the next zypper probe.
  That keeps them off a transaction already under way; a zypper of another
  tester's `update` or `prepare` that starts within one probe's window still
  exits `7` and fails their run. A ZYpp lock held by anything else makes
  those checks `unknown` too. On SLE 11, whose zypper has no
  `needs-rebooting`, `reboot` is not sent and is listed in the host's
  `not_checked`. `dependencies` is `ok` only on zypper's "satisfied" answer;
  any other answer is `unknown`, not `fail`, since no broken-dependency output
  has been captured. `patches` warns with the count of needed patches; exit
  `106` (a repository skipped) is `unknown`. `reboot` warns on
  `needs-rebooting` exit `102`, zypper's documented code for a needed reboot
  (no host needing one was captured), and on a read-only root when the default
  snapshot is not the booted one; it does not compare the running kernel with
  the installed ones. The probes run in parallel across hosts and one after
  another on each host, each bounded to 60 s. It fails when any host's verdict
  is `fail` or `unknown`, after printing every host. After a cancel it still
  fails, naming the hosts, rather than reporting a cancel, when any host could
  not be checked (disabled, unconnected, YUM) or any check that ran ended
  `fail` or `unknown`; only the checks the cancel stopped are left out. In text
  output the first line is the overall verdict, so it survives truncation;
  `--json` is one document (`summary`, the `checks` it ran, and `unchecked`,
  kept for JSON compatibility and always empty), and a truncated JSON
  reply is not valid JSON — raise `[mcp] max_output_bytes` or narrow with
  `hosts`. With `json` the tool never fans out: it covers the `template`
  named, or the only template loaded; with several loaded and no `template`
  it is refused as ambiguous rather than reporting on one the client cannot
  see, and `all_templates` is refused, so a reply is always one document. `failed_units` does not apply to SLE 11
  and is listed in that host's `not_checked` with a reason, without making it
  `unknown`; a YUM-family, disabled or unconnected host is `unknown` with a
  `reason`. With a report loaded, its own test repositories are not reported
  as left over. The first four probes' outputs are verified on SLES 15-SP6,
  12-SP5 and 16.0 x86_64 hosts; the zypper and snapshot probes' on SLES
  15-SP6, 16.0, 16.1 with a read-only root and SL Micro 6.1; `verify` and
  `needs-rebooting` also on 12-SP5, `verify` and the `lp` table on 11-SP4,
  where `needs-rebooting` was captured as an unknown command (exit `2`); all
  x86_64. Other architectures are not yet.
- The `prepare` tool fails — instead of reporting success — when the loaded
  report's metadata names no package versions, and when no prepare command
  could be built for a connected host (#396), so automation keying on
  `prepare`'s success does not see a false positive on a metadata-empty report.
  `downgrade` fails the same way on a report naming no package versions.
- A minimal report (TeReGen's `install.no_targets`: no product composes the
  update, so it has no install targets or products, and no test platform
  unless it names one) loads, and `load_template` adds a `note:` line naming
  the repositories TeReGen searched, also when it only activates an unchanged
  copy, as does `regenerate`'s reload when it loaded the report. `prepare`,
  `update` and `downgrade` then fail with `<RRID> is a minimal report: no
  product composes this update, so there is nothing to install; <tool> ran
  nothing on any host`, and send no host a command. `add_host` without
  `target` fails before it switches the workflow, unless the report names a
  test platform, and `add_host` with `target` still attaches the host.
  `export` on a manual template with no host and no openQA results stays a
  skip and gives this reason; `list_packages` without `package` fails with it, and with
  `wanted`, like `list_versions`, `show_update_repos` (with `check` too) and
  `coverage`, appends it in brackets to its usual line or error. `set_repo`
  with `add` still fails with `set_repo added no repository to any selected
  host (<hosts>)`, now followed by the reason in brackets; with `remove` it
  succeeds as before, and a host's line reads `this update has no repository
  to remove` where it read `ok`. With no host to run on, both fail with
  `No refhosts defined`, followed by the reason in brackets. A call that
  fans out over several templates skips a minimal template that has no host
  like any other host-less one, and its reply does not give the reason.
- TeReGen replaces a minimal report with the full one once a product
  composes the update, but only until an upload changes it, so mtui
  uploads to a minimal report only when the tester asked. While the
  loaded copy holds no tester content (such as a verdict, a comment, testers,
  issue answers, a regression result), `approve` with `reviewer` or `override`,
  `reject` with `reviewer` and `request_review` fail before any request,
  Slack post or edit with ``<tool> refused: <RRID> is a minimal report: …, and
  the loaded copy holds no tester content yet; recording <the reviewer|the
  override|the request> would upload it, … Set the verdict and `commit`
  first, or reload the template if it was committed elsewhere``. With
  uncommitted edits that hold no tester content the text reads `holds
  uncommitted edits but no tester content` and ends at ``Set the verdict and
  `commit` first``; while a saved copy is pending, the call fails with the
  saved-copy refusal (`… load_template --restore-uncommitted restores them,
  --discard-authored deletes them`) instead. A verdict
  written locally and not yet committed counts as content: with `reviewer`,
  and on `request_review`, the record then uploads it, as on any report.
  A `commit` with `all_templates` over several templates skips a minimal
  report with no tester content when it has no uncommitted edit and no
  artifact to upload either,
  with the line ``skipped: the loaded copy holds no tester content and there
  is no artifact to upload, and an upload that changes it stops TeReGen
  replacing a minimal report with the full one; a `commit` of this template
  alone uploads it (<RRID> is a minimal report: …)``; a `commit` of one
  template uploads.
  `report_statistics_sync` skips a minimal report whose TeReGen copy holds no
  tester content (see below). Every upload that stored an artifact or
  a changed document on a minimal report
  (`commit`, `report_artifact_put`, and the records of `approve`, `reject`
  and `request_review`) adds `note: <RRID> is a minimal report that was
  written to, so TeReGen keeps it and will not replace it with the full
  report when a product composes the update; …`. The note ends in
  `` `regenerate --force` asks for the full report ``, or in
  `` `regenerate --force --discard-authored` asks for the full report and
  discards what this one holds `` when the loaded copy holds no verdict,
  tester or tester-filed issue but has other tester content or a pending
  saved copy, or in ``TeReGen refuses `regenerate` once its copy holds a
  verdict, a tester or a tester-filed issue`` when it holds one of those
  three. With uncommitted edits and no saved copy pending mtui cannot tell
  whether TeReGen's copy holds one, so the `--discard-authored` ending goes
  on `, but TeReGen refuses it if its copy already holds a verdict, a tester
  or a tester-filed issue`.
- `report_check` does not report `/testing/install` as a `missing-section`
  on a minimal report under the manual workflow, as there is nothing to
  install; `/testing/regression` stays owed. With `[report] approve_check`
  on, `approve` of a finished minimal report therefore needs no `override`.
- On a report whose metadata carries a `binaries` block, `prepare` narrows the
  package list per host to what that host's products compose, and fails by name
  a host whose products compose none of it — rather than sending a list zypper
  refuses with "capability not found" (104). An architecture a product
  declares but the metadata never mentions composes nothing, not the full
  list, so it gets the same named refusal. `update` excludes such a host from
  its patch, scopes its own lock/repository/package-check to the hosts that do
  compose it, and reports a failure naming it, instead of patching a host its
  own prepare established no baseline on. On every report kind, `update` also
  excludes by name, before anything runs on it, a host the update's
  repositories do not reach (`no repository of this update matches the host's
  products (…); it was excluded from the update`, `its products could not be
  read; …` for a host whose system was never read, or `this update has no
  repository to add; …` when the update has none): the patch would find
  nothing to install there and pass. A host either exclusion leaves out is
  left out of the automatic rollback too: when a patched peer fails its check,
  the rollback reaches only the hosts the patch was dispatched to. `prepare`
  with `update` set fails such a host by name the same way (`…; nothing was
  installed`), before anything runs on it, instead of installing from the
  repositories it already had; the other hosts are prepared. The refusal is
  in the tool's error, once, also when a peer stops the prepare before its
  verdict: then one `prepare failed on <hosts> (…)` summary carries both.
- `update`'s tool result carries diagnostics for every non-fatal degradation of
  the run — a composition refusal, a host excluded because its test update
  repository genuinely failed to register, or because its refresh failed on a
  read-only root (its partial add is undone and its lock released before the
  patch reaches its peers; when that undo fails too, the entry adds `undoing
  the add failed too (…)`, on a read-only root what `transactional-update -n
  rollback` did: `…: staged snapshot dropped`, `…: nothing was staged`, or that
  it failed and a staged snapshot could remain, and the update's repositories
  when they are or may be still configured), a host excluded because the
  update's repositories do not reach it, a host that may still have the
  update's repositories, or on a read-only root a staged snapshot with them,
  after an update stopped between their add and the patch, a repository
  refresh that may have left stale metadata (after an add also that of the
  update's repository) on a read-write host that still gets prepared, patched
  or rolled back, or on any host after the final repository removal (on a
  read-only root after a failed `--newpackage` step, with the staged snapshot
  that could still have the repositories), a prepare
  host failure it continues past, a failed `--newpackage` step, a failed
  update naming the hosts it did not complete on and whether it rolls back or
  leaves their test repositories configured, a read-only-root host the
  rollback left out because its refresh failed while its repository removal
  succeeded, and which the reset put back (`<host>: refreshing repos failed:
  …; no downgrade was run: staged snapshot dropped`, or `…: nothing was
  staged`), a failed automatic
  rollback, a lock or removal failure in the post-update test-repo cleanup, and
  each host the run leaves with its operation lock — on
  both the success and the failure path. The server's tracing goes to its own
  stderr, not the tool result, so a `tracing::warn!` alone would never reach an
  MCP client.
- On each host `update` completed on, it also names every tracked package that
  did not end at the update's version, one degradation each, from the version
  queries made before the patch and after it (on a transactional host, after
  its reboot). The state after the patch decides the finding: unchanged
  (including a package already at or above the update's version before the
  patch), lower than before, raised but still below the update's version,
  raised above it, no longer installed, or a version query before or after the
  patch that did not answer. Each line names what was observed and all three
  versions: `<host>: pkg was already above the update's version before the
  patch, which did not change it (before the patch: 2.1-1; after it: 2.1-1;
  the update's version: 2.0-1)`. When the update's version of a package could
  not be read from its metadata, the package is still judged unchanged, lower
  or removed (`the update's version: could not be read`), but not as below or
  above it. A package with several installed copies (a kernel) is judged on
  its newest copy. Not judged: a package not installed before the patch (one
  new to the host) unless the query after the patch did not answer, one the
  host does not track, one the update does not compose for the host's
  products, and disabled, excluded or refused hosts. At most ten packages are
  listed per host, then ``<host>: N more tracked packages with a version
  finding, not listed here (see `list_packages`)``, which counts as one
  degradation. These qualify the confirmation like any other degradation; the
  update still counts as completed on the host.
- Every workflow fan-out (`install`, `uninstall`, `prepare`, `downgrade`,
  `update`) confirms success as `<verb> completed on <hosts>`, so a clean run is
  never an empty tool result. `update`'s confirmation is printed *above* its
  diagnostics — the head of the buffer is what survives `max_output_bytes` — and
  is qualified whenever the run recorded a *degradation*: `update completed on
  h1: the patch passed its checks, with 2 degradations reported below`. The
  count is of degradations only; a check's own recognised sections (the
  vendor-support notice, extra rpm output) ride in the same diagnostics and are
  routine on a healthy update, so they leave the confirmation bare. A partial
  run — one that failed on some hosts and completed on the rest, with nothing
  rolled back — still fails, naming the hosts it failed on, but first prints
  the confirmation for the hosts it completed on, so they need no second run.
  A host counts as completed only when it passed its check and, if
  transactional, came back from its reboot with the new snapshot active. An
  `update` is partial when it excluded a host (its products compose none of
  the update's packages, or its test update repository failed to register),
  or when a peer's patch never ran, could not work out what to patch, or did
  not come back from its reboot. On the last three it first finishes the peers
  whose patch passed as a successful run would: it reboots the transactional
  ones, then runs the `--newpackage` step, records the post-update package
  versions and removes the test update repositories on every host it
  completed on. Its degradation names the hosts it did not complete on, and
  for each says what the host's record shows about the test update
  repositories: "still configured on <hosts>" (the script stopped before its
  cleanup, reported a failed removal, or has none, as on yum), "may still be
  configured on <hosts>" (the removal is not confirmed: nothing reported it,
  or the host is transactional and its staged snapshot may still list them),
  or nothing when the script reported them removed or this
  session added none. A rollback leaves out a peer that could not work out
  what to patch, since no patch ran there, and a peer whose patch never ran to
  completion, which it may be unable to reach or would hit with a second
  transaction; the degradation names each with its reason. The hosts the
  rollback reverts are named, from the same record, in a separate
  `after the rollback, …` degradation once it has run. A patch that
  failed its check rolls back the patched hosts, those two kinds of peer apart,
  and names no host as completed. So does a reboot that did not take on a
  reachable host, but only when every reboot that failed is on a reachable
  host and no peer's patch never ran: the rollback cannot reach a peer lost to
  its reboot, and would start a second transaction on a peer whose first was
  never observed to end. Otherwise nothing is rolled back and the hosts whose
  reboot failed are named among the failures. A cancelled run names none as
  completed either. A rollback that fails itself names the hosts it did not
  restore, among them a host whose rollback the removal guard refused, with its
  removals; that host stays on the update.
- `add_host` without `-t` follows `added <hosts>` (or `no reference hosts
  resolved/connected`) with one line per test-target slot or testplatform it
  left without a host and why: no matching refhost, an arch of the testplatform
  no reference host covers, every candidate claimed by another RRID, every
  candidate already serving another slot of the update, or a mix of the two,
  no candidate connected (unreachable, `products unreadable: <error>` for a
  host that accepts SSH but whose products or root mode cannot be read,
  claimed remotely, claimed by a template of the same process (`claimed by
  <RRID> in this mtui process, freed by remove_host or unload there`, with
  `another session's <RRID>` for a template of another session),
  `operation lock held by <user> since <time>` for another
  owner's live operation lock, or refused because the update workflow cannot
  drive it: `no command set for <Product version>, <root mode>` with the root mode as
  detected, such as `transactional` or
  `transactional-update.conf but root mode unknown`, an
  unrecognised product, or an unreadable base product), the retry budget
  spent, or the refhosts inventory unavailable. The call still
  returns `Ok` in that case, so these lines are the signal to check. A cancel
  that leaves a slot without a host fails the call as cancelled instead,
  naming the hosts it added, if any; with `-t` it names the hosts it did not attach
  too.
- With an update loaded, `add_host -t` refuses a host the update workflow
  cannot drive: `could not attach any requested host: <host> (<reason>)` when
  none attached. With nothing loaded it attaches such a host for `run`, `get`
  and `put`. A host whose products or root mode cannot be read (`products
  unreadable: <error>`) is refused in both cases. `load_template` prints
  no unserved-slot lines, but prints `skipped <host>: <reason>` for each host
  it refused this way or skipped for another owner's operation lock, including a pool host
  whose slot a sibling then served. `add_host` prints the same line
  for a refused host whose reason no unserved-slot line gives.
- `export` emits one `WARNING:` line per host whose install-result block it
  left unverified in the report: `WARNING: no package of this update is
  tracked for <host>...` when the host tracks none (for example, the update
  ships packages for none of its products), and `WARNING: no package version
  data recorded for <host>...` when the host's tracked packages were never
  checked (no `update` ran in this session). `WARNING: <host> reported a
  version with an empty version part, or one with a control or invisible
  format character or over 300 characters, for: <packages>...` names the
  packages with such a version before or after the update: that version is
  left out of the host's row, so there a package missing from `before` or
  `after` may be installed, and the row's verdict is `FAILED` when a version
  did not rise and undecided otherwise. `report_check` takes a package missing
  from `before` as added by the update only in a `PASSED` row, also one whose
  verdict a tester set to `PASSED`, as the row no longer shows that a version
  was not recorded; in any other row, unless a `PASSED` row of the host has it
  so too, it asks for no proof that the package is gone and judges its
  rollback by the version in `after`. A package missing from `after` in such a
  row is named by `rollback-unshown` as not judged, on a host that quotes a
  rollback and a cleanup and when no other row of the host has it in `after`
  and no `PASSED` row of the host has it in `before`. One missing from both is
  not named.
- `export` names the `testing.install.checks` rows it did not rewrite. With
  `-t` it rewrites the selected hosts' rows only and keeps every other row,
  including that of a host no longer connected:
  `testing.install.checks: kept the rows of the hosts not selected: <hosts>`.
  Without `-t` it rewrites the checks from the connected hosts:
  `testing.install.checks: dropped the rows of the hosts not connected:
  <hosts>`. The rows are ordered by host.
- `export` prints `report_check: <n> errors, <m> warnings` for the document
  as exported, as `commit` does, or `report_check: could not run (<why>)`;
  it succeeds whatever the count. Run `report_check` for the findings.
- `reload_products` follows `<host>: reloaded products (<base>)`, for a host
  whose products changed, with `<host>: tracked packages: +crmsh, ~smc-tools
  (required 1.0-1 -> 1.2-1), -foo (kept for their recorded checks: bar)` —
  `unchanged` when nothing was gained, lost or required at a new version, and
  `; no package of this update is tracked there now` when the host tracks none
  — then `` <host>: N newly tracked packages were never checked;
  run `update` before `export` ``. Until `update` checks them, `export` leaves
  that host's verdict undecided without a warning of its own.
- `run` prints its own verdict above its per-host output, for the same
  head-survives-`max_output_bytes` reason: `run completed on h1 (exit 0), h2
  (exit 1)` names every host it ran on with its exit code, followed by `FAILED
  on h2 (exit 1)` when any host exited non-zero. `run` returns `Ok` on a
  non-zero remote exit — a non-zero exit is often expected — so this verdict,
  not the tool's success/failure status, is the signal to check. Each host
  whose operation lock did not release afterwards is named on a line of its own
  below it: ``the run operation lock did not release on h2: <reason> (check
  with `list_locks` and retry `unlock -t <host>` once the host is reachable)``.
  Without `-t`, `unlock` acts on every enabled host of the template and also
  removes the reservations and testing locks this session took there. A lock left
  behind does not fail `run` either. `set_repo` prints the same line below its per-host
  lines, and `update`, `prepare`, `downgrade`, `install` and `uninstall` report
  it as a degradation, on success, failure and cancel. When `run` gives up
  because another host could not be locked, the same line follows the `skipped`
  and `lock FAILED` lines. A lock created on a host that then reports `lock
  FAILED` is released too, where the host can still be read; if the release
  fails, the `lock FAILED` line itself says so.
- The `run` tool's `command` is **argv tokens, not a shell line**: the tokens
  are re-quoted before dispatch, so `["cat /etc/os-release"]` reaches the host
  as one quoted word (exit 127) and `["zypper","lr","|","grep","x"]` passes a
  literal `|` as an argument. Split the words yourself
  (`["cat","/etc/os-release"]`), and for anything needing a shell — pipes,
  redirection, `;` — ask for one explicitly: `["sh","-c","zypper lr | grep x"]`.
- `checkers` lists the checker runs TeReGen holds for the update, not the
  report's `build_checks/` logs, which `report_files` lists. TeReGen serves
  checker results for SLFO ids only, so for any other id the tool does not
  ask it and answers `No checker results for <id> (TeReGen serves checker
  results for SLFO ids only)`. For an SLFO id, `No checker results for <id>`
  means TeReGen answered with an empty list. A lookup that failed fails the
  tool with `Checker lookup for <id>: TeReGen …`, naming the cause: TeReGen
  unreachable, a body that is not JSON or carries no `checkers` array, or an
  error status with TeReGen's own reason, as in `TeReGen answered 404 Not
  Found: SMELT does not know update …`. A 404 is TeReGen's "nothing to give";
  a 502 or 504 means SMELT failed or timed out, so the results are unknown.
  TeReGen's text is stripped of terminal control sequences and cut to 500
  characters. `rrid="<RRID>"` reads the checker runs of an update that is not
  loaded: it runs once whatever is loaded, loads nothing and touches no host,
  takes no template lock: like a session-level command it takes the registry
  gate shared, so a call scoped to one loaded template does not hold it up,
  but a call that holds the session exclusively, or is queued to — a fan-out
  `update` over several loaded templates, a reload of a loaded template,
  `add_host` with nothing loaded — delays it. It is audited under the RRID it reads, and
  refuses `template`/`all_templates` alongside it. The id must parse as an
  RRID whose maintenance component is letters, digits, `.`, `_` and `-` only.
- `show_update_repos` with `check: true` fetches the repository of each of
  the report's install targets (`repodata/repomd.xml`, then its primary
  metadata, gzip or zstd) from the server mtui runs on — no refhost is needed
  — and gives each a status: `ok`, `missing`, `empty`, `not published` (a 404
  on `repomd.xml`) or `no answer` (anything else that stopped the metadata
  being fetched or fully read, with the reason). A repository that could not
  be read is never reported as `empty` or `missing`, and only redirects that
  stay inside the repository are followed. The tool fails when any repository
  is not `ok`, after listing all of them, and when there is nothing to check.
  A cancel lists only the repositories already checked: the tool then fails
  with an ordinary error ending "; stopped after K of M" when one of them was
  not `ok`, and as cancelled otherwise.
  With `json: true` as well the reply's first content block starts with one
  JSON object on one line:

  ```json
  {"source": "install.targets", "total": 2, "checked": 2, "not_ok": 1, "ok": false,
   "repositories": [{"product": "SLES", "version": "15.5", "arch": "x86_64",
     "repository": "https://***@host/path/", "status": "missing", "packages": 12,
     "missing": ["foo"], "reason": "12 packages; not published at …: foo"}]}
  ```

  `source` is `update_repos` when the report has no install targets (each is
  then checked for being published and non-empty only); `checked` is below
  `total` after a cancel; `packages` is `null` when the metadata was not read.
  On failure the error summary follows the object on the next line. `json`
  never fans out: with several templates loaded, pass `template`; with
  `all_templates: true` the call is refused. Repository URLs are masked like
  every other URL mtui prints, and reasons and names are reduced to one
  printable line.
- `report_check` (read-only) lists what the report document still owes
  before it can be approved. `source` is `local` (default: the loaded
  document, uncommitted edits included) or `server` (TeReGen's stored copy,
  the one `approve` reads, fetched without credentials). Errors: `unanswered`
  (an owed field that is `null`, or a string that is empty or only
  whitespace: `verdict`; each issue's `reproducer`, `status` and `comment`
  unless a tester filed it; with `review`, its three source questions, the
  build-log `test_suite_present`, `test_suite_sufficient` and both comments,
  and `test_suite_passed` only while `test_suite_present` is true; `verdict`
  and `comment` of `testing.install` and `testing.regression` where present),
  `missing-section` (`testing.install`, except on a minimal report, and
  `testing.regression` on the manual workflow, `testing.regression` on the
  kernel workflow, nothing on auto; and,
  under any workflow, `review` on a maintenance or SLFO report, which the
  schema requires and only a PI report lacks),
  `contradiction` (a `PASSED` report over a `FAILED` install or regression
  verdict), `reject-reason` (a `FAILED` report with no comment) and
  `control-character` (tester-writable text holding a C0 control other than
  tab, newline and carriage return, which TeReGen cannot read back; one per
  string, a bug you filed named by its `new_issues` pointer). Warnings:
  `install-row` (a row whose verdict is not `PASSED`, that lists no package,
  changes no version or loses a package), `export-only` (a regression comment
  holding only the kernel export's block), `openqa-running` (one finding for
  a `PASSED` report over exported `openqa_overview` rows still `running`,
  naming how many and the first three), `no-install-log` (install checks
  but no install log) and, on the manual workflow and the `local` copy only,
  `host-unaccounted` (an install log `<host>.log` in the report directory's
  install logs directory, which `commit` uploads, for a host that no
  `testing.install.checks` row and no tester-written field names: a string
  the report editor lets the tester edit, such as a comment, or the title of
  an issue the tester filed; a name counts as a whole word, ignoring case,
  and a short name without a dot matches the full name it begins),
  `pipeline-control-character` (the same in pipeline-owned text, such as
  `update` or an issue title, which no mtui write changes: report it to
  TeReGen; it blocks neither `commit` nor `approve`; an unknown key under
  `testing` or `testing.openqa` is kept in the document and checked like
  its section, while any other unknown key, which `commit` grafts back as
  TeReGen served it, is not checked) and `statistics-malformed` (one per
  part of the `statistics` section mtui leaves out of what it reads, other
  than a key it does not model or an empty object the schema accepts, with
  its pointer and the reason, or one for a section that is not JSON mtui can read; a part the report schema accepts
  can be among them, such as a list holding a count written as a float
  (`2.0`) or too large (`1e30`), or a `harness` holding a character
  `report_statistics_write` drops a text for;
  `commit` sends such a part back as it came, unless a part the client wrote
  or mtui measured replaces it; a key mtui does not model is not malformed
  and gets no line, whatever its depth, and the values beside it are still
  read; the `local`
  copy's are those of the section as TeReGen last sent it, at the load, a
  refresh, a `commit` or a `report_statistics_sync` that stored something,
  so `commit`'s count is of the copy held before its upload; never an
  error, and a report without the section, or with one read whole, gets no
  line; listed after the other warnings). Rows and
  names are read, not judged: a mention in any comment accounts for the
  host. The `server` copy cannot see those logs, so with `source: "server"`
  on the manual workflow the reply lists `host-unaccounted` in
  `not_evaluated` and prints `note: host-unaccounted not evaluated: …`
  instead of reading silence as accounted; `commit` prints each
  `host-unaccounted` warning of the copy it uploads first. The top
  `comment`, the reviewer and `new_issues` are not owed, and nothing judges
  whether an answer is right.

  The evidence rules read the fenced blocks a log reference wrote (see
  [Quoting the command log](#quoting-the-command-log)): a block whose first
  line is `<host> (log:<host>:<n>)` and whose second starts with `$ `. Only
  on the `local` copy, each such block is compared with entry `<n>` of the
  loaded template's command protocol for that host (a disabled or removed
  host's too; a short host name without a dot finds the full name it
  begins, while two dotted names or IP addresses must be equal): `log-mismatch` (an
  **error**: the block's `$` line is not the entry's command, or its output,
  stderr, exit code, runtime or start time differ from the entry under every trim its own
  `[... <n> lines cut by mtui ...]` markers describe; a block without a start time, as written before mtui recorded one, is compared without it) and `log-unverified` (a
  warning: the host's protocol holds no such entry, or one that records no
  command, as a disabled host ran nothing; or, once the template
  has a host or a kept log at all, the host is none of them, never
  attached and with no kept log, so a header nobody can check is never
  read as clean: one finding per such host, counting its blocks). Each
  block is tried against the host's live log first, then against the logs
  kept from its earlier attachments and sessions (see
  [Quoting the command log](#quoting-the-command-log)), newest first; the
  first that holds it as quoted decides, and its build counts for
  `fix-evidence-one-build`. The blocks of a host with no log at all, every
  block while the template has no host and no kept log yet, and every
  block of a host none of whose logs holds any of them, are not compared;
  once one block of a host matches, every other block of that host is
  judged as above, against the host's live log (its newest kept one when
  it is not attached). Each host
  whose blocks are not compared is one `log-unverified` warning per reason,
  naming the host, the reason and how many blocks, so `commit`'s count
  shows it. The `server` copy is not compared with a protocol: a block whose
  footer carries a seal (see [Quoting the command log](#quoting-the-command-log))
  is judged by it, and a block with no seal, written by an older mtui,
  typed, or with its seal clause deleted, is not compared: one `log-unverified` warning per host, counting its
  blocks. On either copy, a block whose seal does not match its text is a
  `log-mismatch` error saying it was changed after mtui wrote it, and the
  local comparison adds no second error for it. The reply says how many
  blocks were not compared and why, and never reads that as clean.
  A block a `{{file:}}` reference wrote (first line
  `<host> (file:<host>:<path>:upload=<k>)`) is a `file-mismatch` **error**
  on either copy when its seal does not match its text, when it carries no
  seal (mtui seals every file block it writes), when its content does not
  have the sha256 and size its footer states, or when a sealed block has
  lost that header line; on the `local` copy also when the host's logs
  record upload `<k>` of `<path>` with another sha256. On the `local` copy a
  sealed block whose upload none of its host's logs records is a
  `log-unverified` warning; on the `server` copy it is judged by its seal
  alone. A file block is never
  `unreferenced-evidence`, and its content is not read as commands run.
  `fix-evidence-one-build` (a warning, local copy only) reads which build
  each compared block ran on: mtui records in each host's log where its
  `update` ran the patch and where a `downgrade`, the update's rollback
  included, succeeded (a patch that timed out, lost the host or found nothing
  to patch, and a failed downgrade, move no host to another build, though a
  patch that failed its check still counts as run until the rollback). A
  transactional host changes build only with the reboot into the new snapshot
  (one whose boot id could not be read counts as taken). If it did not reboot,
  it stays on the build it was on, but the new snapshot may still be staged:
  after the next reboot by the `reboot` command, `install` or `uninstall` its
  build is unknown, unless the patch never ran because its probe failed, or
  mtui dropped the staged snapshot first. A repository refresh that passed
  drops it (`set_repo` and `prepare` run one), and so does making the booted
  snapshot the default again. A reboot mtui does not see as one, such as a
  `run` of `systemctl reboot`, changes no build. If it did not come back, or
  the command was aborted during the reboot, its build is unknown at once. An
  unknown build stays so until an `update` or `downgrade` of the host
  completes. So an entry before the host's first update
  (or on a host this session never updated) ran on the released build, one
  after it on the update, and one after a downgrade on the rolled-back build,
  until a later update. It warns on an issue with status `FIXED` whose
  comment quotes blocks none of which ran on the update, or all of which did,
  so no released and update pair is quoted. An issue quoting a block that was
  not compared or did not match its entry, that ran on an unknown build, or
  any block on the `server` copy, is not judged.
  `leftover-mark-after-prepare` (a warning) judges each
  compared block that matches its entry and whose entry holds a
  `host_baseline_check.sh --leftover` run (a stdout line starting
  `leftover since the mark`): mtui records in each enabled host's log
  where and when, by this machine's clock, it dispatched the host's first
  `prepare` or `update` that applied (a prepare whose command and check
  passed, not one with `--installed`, which adds no package; an update
  whose patch ran, not one that ended `-1` or failed its probe), and a
  later one leaves it in place. A mark taken after that cannot show the
  packages they installed gone. The rule reads
  the protocol entry's full stdout, not the quoted block, so a quote
  trimmed to start at `leftover since the mark` is still judged. If the log
  holds a `--mark` run of the file the check's command names after
  `--leftover` (a stdout line `leftover mark: <n> lines in <file>`) before
  the check, the last such run decides by entry order and the clocks are
  not read; mark runs of other files are ignored. Otherwise the check's
  `mark taken <time>` line, the host's clock, in the helper's
  `%Y-%m-%dT%H:%M:%SZ` form or any RFC 3339 time, is compared with the end
  of the recorded entry (its time plus its runtime), warning only past 60
  seconds of slack. A `mark taken unknown` or unparsable time with no mark
  run in the log, and a host with no `prepare` or `update` dispatched in
  this session (as after a restart, or when this machine's clock reads
  before 1970), are not judged.
  `leftover-vacuous` (a warning, on the same blocks and read the same
  way) flags a leftover check whose mark run of the same file is the
  entry right before it, or whose own command wrote the mark (its
  `leftover mark: … lines in <file>` line printed before
  `leftover since the mark`): nothing ran in between, so the check shows
  nothing. A block that trips both rules gets both findings.
  Where this session's protocol cannot judge a block (every block of the
  `server` copy, a sealed one included: its seal is compared with its own
  text, not with a protocol; and on the `local` copy each block of a host whose log
  matches none of its blocks or is empty, as after a restart), both rules
  are judged from the document alone, by the quoted `(log:<host>:<n>)`
  entry numbers of the host's blocks (a short and a full name as one host),
  and the message ends `(judged from the quoted entry numbers: this copy's
  host log is not in this session)`. A `--leftover` block is vacuous when
  its own output holds the `leftover mark:` line of its file before
  `leftover since the mark`, or the block quoted as entry n-1 of that host
  holds it. Its mark is late when the last quoted mark run of its file
  before it has a higher entry number than a quoted block of that host
  that patches (`zypper patch`/`up`/`dup`, an install of `-t patch`,
  `transactional-update patch`/`up`/`dup`), or that installs a package of
  `install.targets[].binaries` with `zypper in` or `transactional-update
  pkg in` (by name or `name=<version>`; not with `--oldpackage`). Such an
  install counts even when it came from `prepare --installed`, which the
  protocol path does not count: its quote cannot be told from a plain
  prepare's. On either copy only a prepare or update that applied counts: a command with `--dry-run` or `-D` is not one, whatever
  it runs, and neither is a block whose quoted exit code is a failure
  (zypper's `0`, `102` and `103` are success). A mark run or install that
  is not quoted is not guessed at, and the `mark taken` time is not read. A block of a host the
  protocol compared is judged from the protocol only; one there whose seal
  broke is its `log-mismatch` alone, until it is quoted again.
  Warnings on either copy, in the evidence fields, which are each issue's
  `comment` and the `comment` of `testing.install` and `testing.regression`
  (the kernel export's block left out): `run-order` (one host's blocks
  quoted out of entry order within a field), `borrowed-evidence` (a prose
  line saying `same as`, `identical to`, `identical on` or `as on`, followed
  within three words by a host or architecture the report names, or by
  `other host(s)` or `other arch(es)`). An **error** on either copy, in the
  same fields: `unreferenced-evidence` (a fenced block with a command line,
  a `$ ` line, a shell prompt or `run`'s `<host>:-> cmd [n]`, but no log
  reference; one per field, quoting its first command). A block that is no run on a reference host,
  such as a command run off-host, says so on its first line inside the
  fence, `[not from the mtui log: <why>]` with a non-empty reason, and is
  then not judged by it. The top-level and review comments are not judged.
  Over the whole document: `teardown-evidence` (a host of
  `testing.install.checks` with no quoted rollback or no quoted cleanup
  block of its own) and `no-final-health-check` (a host with a quoted
  rollback or cleanup whose highest-numbered quoted entry is not a health
  check); both take a short host name and its full one as one host, by the
  same rule. `rollback-unshown` (a warning) and `rollback-incomplete` (an
  **error**) judge a host of `testing.install.checks` that quotes both a
  rollback and a cleanup, by the same host rule, on the packages its rows
  changed: one in a row's `after` that is not in that row's `before`, or
  whose `after` is above its `before` by rpm's version comparison. Only that
  host's blocks after its last rollback or package removal (a
  cleanup other than `zypper rr`, which changes no installed package) count,
  and of those, for each package, the latest block that answers
  for it: an `rpm -q` (or `--query`) not redirecting its stdout, with no
  option but `--queryformat`/`--qf` set to `%{Name} %{Version}-%{Release}\n`
  (the version query mtui runs after `downgrade`'s rollback, whose `$` line
  its newline splits), naming the package or it with an architecture
  suffix, whose stdout holds `<name>-<version>-<release>[.<arch>]` (rpm's
  default format, read from its documented shape: no capture of it is kept)
  or, with that query format, `<name> <version>-<release>`; or any block
  `leftover-unchecked` reads as showing the package gone, such as `package
  <name> is not installed`. `rollback-unshown` names each package no such
  block answers for and, in a finding of its own, each package in the
  `before` of a row that is not `PASSED`, in no row's `after` and in no
  `PASSED` row's `before`: its rollback is not judged. Blocks are ordered by
  start time and then entry number. Unstamped blocks precede stamped blocks
  and are ordered by entry number. `rollback-incomplete` names each package
  such a block shows installed at or above the lowest version the host's rows
  installed, or installed at all when a `PASSED` row has it in `after` and no
  row of the host records it before; a package that was installed before and is shown not installed is not judged, and a
  version below the update's need not be the `before` one, since `downgrade`
  goes back to the highest released version. A multiversion package such as
  the kernel, whose update stays installed beside the old one, is one too,
  as `downgrade` itself reports it. A package in the `after` and not
  the `before` of a row that is not `PASSED` is also reported when the update
  did not change it and the rollback left it at that version, or when the row
  was exported after a `downgrade` and holds the version it left: the row
  cannot show either, and another row with the same version before and after
  does not settle it, since an update run again on the host gives such a row.
  Unless another row shows that the update raised the package, the finding says
  that the row has no earlier version. Any other query, such as `rpm -qa |
  grep`, `zypper info` or `rpm -qi`, shows no version. The
  command class of a block is read from its `$` line only, never its output,
  each command between unquoted `;`, `|` and `&` and the script of `sh -c`
  or `bash -c` read on its own, the strongest first: a rollback (`--oldpackage`, `transactional-update
  rollback`, `snapper rollback`, `yum`/`dnf downgrade`), an update (`zypper
  patch`/`up`/`update`/`dup`/`dist-upgrade` or `in -t patch`, the
  `transactional-update` equivalents, `yum`/`dnf update`/`upgrade`), a
  cleanup (`zypper rm`/`rr` without `--dry-run`, `rpm -e`,
  `transactional-update pkg rm`, `yum`/`dnf remove`) or a health check
  (`zypper verify`, `rpm -V`, `systemctl --failed` or `is-system-running`,
  or a script whose name holds `health` or `baseline`). `slot-owed` (a
  warning) is a slot of `install.test_platforms`, by version digits and
  architecture, that a `PASSED` report recording `testing.install` covers
  with neither an install check row nor a line `Not on host: <product>
  <version> <arch> — <why>; cover: <none | openQA <job id>[, <job id>…] |
  install-only <job id>[, <job id>…]>`;
  on an architecture listed in `[lint] accepted_gap_arches` it is a
  `slot-gap-accepted` **note** instead, which counts as neither a warning
  nor an error, unless an install check row names a reference host on that
  architecture, for another version, which keeps the slot owed. A report
  without `testing.install`, or a kernel report with no install check row,
  owes no slot. `arch-not-in-template` (a warning) is an architecture an
  entry of `install.targets` or a row of `review.build_log.results` names
  while no entry of `install.test_platforms` lists it, one per
  architecture, pointing at its first target, else its first build row,
  whatever the verdict; an install check row or a `Not on host:` line on
  that architecture, for any version, clears it. `noarch`, `src` and
  `nosrc` are no architecture, `i586` and `i686` count as `x86_64`, and a
  document with no test platform, or whose targets carry only `noarch`
  binaries, is not judged. `[lint] accepted_gap_arches` does not apply.
  `load_template` prints each as a `note:` line, and `review_state` adds
  it to an SLFO update's notes. `flag-conflict` (a warning) is `test_suite_sufficient` true
  while `test_suite_present` is false; `test_suite_passed` is not judged,
  since generated documents set it `true` with no suite present. These rules
  read text: they say a block or line is missing or out of place, never that
  one is true.

  `report_check` also judges each `Not on host:` line's reason against the
  refhost inventory and the hosts' locks now, on the copy it checks, local
  or server. It reads four forms, each optionally followed by `, <text>`:
  `no host`, `busy: <host> (<holder>)`, `locked: <host>` and `down:
  <host>`. `no host` reads the inventory only and warns when it serves the
  slot. For the others, every inventory host of the slot is probed for its
  operation lock and pool claim the way `list_refhosts --free` probes, read
  only and without reaping, which can add up to `[connection]
  probe_timeout` seconds to the call. `busy` holds on an operation lock or a
  pool claim, also one that another template of this process holds without a
  claim on the host, `locked` on an operation lock only, `down` while the host
  does not answer and another probed host does; `<holder>` is not compared.
  A host name matches an inventory host ignoring case, and a short name
  matches its FQDN. The line's product is matched to an entry's
  `base.class` ignoring case, so `SLES` is `sles`. A reason that does not hold,
  or a slot with another free host, is a `not-on-host-reason` warning
  naming the host. A reason not checked is never read as fine: free text,
  an inventory that cannot be read or holds no hosts, a slot no
  `install.test_platforms` entry declares or two entries declare, a host that is not an inventory
  host of the slot (never contacted), and a host that does not answer or
  is unresolved at the deadline, unless another host of the slot is free,
  and a `down` host when no probed host answers, since the failure may be
  on this side.
  Each is listed in `json`'s `gap_reasons: {stated, checked, not_checked:
  [{slot, why}]}` and on one `note:` line; they change neither the counts
  nor `ok`. A cancel during the probe fails the call as cancelled. `commit`,
  `export` and the `approve` gate do not run this step.

  `report_check` fails when the copy it checked owes an error (`ok` is
  `false`): it prints the whole report first, then fails with
  `report_check: the copy checked owes <n> errors`, so the call is an error
  result holding the report, and with `json` the whole object, followed by
  that line. Warnings and notes alone keep it successful. `commit` and
  `export` print the local copy's count as `report_check: <n> errors, <m>
  warnings` (or `report_check: could not run (<why>)`) and succeed whatever
  it counts — except that `commit` first refuses a copy whose
  tester-writable text holds a C0 control other than tab, newline and
  carriage return, and sends nothing; `export` counts the document as it
  exported it. `approve`'s
  `[report] approve_check` gate reads the server copy with its own check and
  is unchanged by these rules: none of them, `log-mismatch`,
  `unreferenced-evidence`, `rollback-incomplete` and `reproducer-unshown`
  included, refuses an approval; it refuses exactly the
  errors `report_check --source server` reports. `approve` with `override: "<reason>"` approves over them,
  but only where the operator set `[report] approve_override_mcp = true`:
  with that key off (the default) an MCP session's `override` is refused
  before anything is sent, with a message naming the key, so a client cannot
  approve over the content check unattended unless the operator opted in.
  The REPL needs no key. Only when that check is what refuses, it appends
  `approve --override via mcp by <user> on <UTC time>: approving over <n>
  report_check errors (<code> <pointer>, ...): <reason>`, naming the session
  user (operator configuration, not an authenticated person, hence `via
  mcp`; the REPL writes `approve --override by <user>`) and the errors of
  the loaded document it uploads, to the report's top `comment` and commits
  it, then posts. A failed record, or a cancel after it, posts nothing; a
  post that fails after it leaves the line. A re-run appends the line again
  only when the user, the surface, the reason or the errors changed, not for
  its time; otherwise it reports `approve_check override already recorded:
  <stored line>` and, when TeReGen still holds the loaded copy and the
  report directory holds no artifact, uploads nothing; otherwise it uploads
  the copy and every artifact again, as `commit` does, and approves only
  once all are stored, so a re-run after a failed artifact upload retries
  it. A recorded override (new or already stored) applies only to the report
  representation TeReGen named with one strong ETag: the one the record's
  upload returned, or the one that confirmed the stored line. The verdict
  gate's read must carry the same tag. If the report changed, even by an edit
  unrelated to the findings, or either tag is missing, weak or otherwise
  unusable, no approval is posted; reload the template and review the report
  before approving again. The recorded line can stay on the report when the
  approval is refused. This compares against that one read only: it is not
  atomic with the post to OBS or Gitea. When the content check is not what
  refuses, nothing is recorded and the check runs as usual; an approval
  without a recorded override needs no ETag. `override` is refused before
  anything is sent with
  `approve_check` off, with a reason of fewer than 10 non-space characters
  or over 500 characters, or one holding `{{log:`, and on a Product
  Increment.

  Policy warnings, on either copy: `fixed-without-before-after` (on an
  update whose `category` is `security`, an issue the pipeline filed with
  status `FIXED` whose comment quotes no command twice, as a run on the
  released build and one on the update would, and has no `Blocker:` line
  beside at least one quoted command), `reproducer-unclaimed` (an issue's
  `reproducer` `false` while its L3 record names a reproducer; nothing is
  fetched, so a trigger described only in the bug tracker goes unseen),
  `trigger-without-reproducer` (an issue's `reproducer` `false`, where
  `reproducer-unclaimed` does not apply, while its title or L3 summary
  holds the word `when`, `whenever` or `upon`, or `triggered by`; the
  document holds no bug description, so only those two are read),
  `not-on-host-form` (a line starting `Not on host` that is not the fixed
  form above), `not-on-host-ran` (a gap line on a version and architecture
  an install check row ran on), `not-on-host-reason` (a gap line whose
  reason the inventory or the hosts' locks contradict now; see above),
  `install-only-cover` (a gap line whose
  `openQA` cover is one of the jobs in `testing.openqa.install`, which
  install and test nothing; any other job is not judged, since the document
  records no test name that would tell an install-only job apart; name an
  install job as `cover: install-only <job id>` or in the reason instead),
  `install-only-unlisted` (a gap line whose `install-only` cover names a
  job that is not one of `testing.openqa.install`'s on the line's version
  and architecture), `cover-unnamed-install-job` (a gap line with `cover:
  none` whose version and architecture a `testing.openqa.install` job ran
  on, and no install check row did, while its reason holds none of those
  jobs' ids as a run of digits, as in `job <n>` or a `/tests/<n>` URL;
  a job's version and architecture are read from its
  scenario, `<distri>_<version>_<arch>[_<flavor>]`, the version compared
  by its digits, and a scenario not in that shape, or whose version has
  no digits, matches no slot, so `install-only-unlisted` does not call a
  job listed only under such scenarios another slot's),
  `openqa-claim-without-job` (a prose line in an evidence
  field that says openQA `passed`, `green`, `covered`, `covers` or
  `succeeded` while neither it nor another line of its paragraph, up to a
  blank line, names a job: a `/tests/<n>` URL, a `t<n>` word, or `job`,
  `jobs`, `job id` or `openQA` followed by `<n>` or `#<n>`; a bare number,
  such as a date, a build or a `bsc#` id, is none), `softfail-unexplained`
  (a paragraph of an evidence field, its prose lines up to a blank line or
  a block, with a word starting `softfail` or `soft-fail`, or `soft`
  followed by a word starting `fail`, that in its clause (up to a `,`,
  `;`, `.`, `!` or `?`) none of `no`, `0`, `zero`, `not` or `without`
  precedes within three words, none of `0`, `zero` or `none` follows
  within two and no `no` is all that follows (`softfails: no`), neither
  window reaching past `and`, `but` or `also`, nor the one before past
  a `(`, `:` or standalone `-`, that does not name both
  the module, as a word (once trimmed at both ends of all but ASCII
  letters, digits, `_`, `/` and `$`, a leading `-` kept, and of a
  trailing `'s`, so `**x**`,
  `<x>`, `“x”` and `x’s` read as `x`; of a `[x](url)` link, its text) of
  only lower-case letters, digits, `_` and `/` holding `_` such as
  `zypper_lr`, or with `/` whose last part holds `_` such as
  `console/zypper_ref` (the part before a `/` is not checked
  against openQA's test categories; not an absolute path or architecture,
  nor a word with a part starting with a digit such as `x86_64` or
  `tests/1234568`, so platform names such as `SLE_15-SP6` or `SLE_Micro`
  and pairs such as `yes/no` are none, though an all-lower-case name such
  as `http_proxy` still reads as one), or
  as `module` or `modules` next to a word holding `-` or a digit or next to
  a `:`, and the reason, as `because`,
  `reason`, `due to`, `caused by`, `known issue` or a `bsc#`, `boo#`,
  `bnc#`, `bug#` or `poo#` id that is a non-zero number),
  `leftover-unchecked` (a host with an install check row that quotes a
  package removal, any cleanup but `zypper rr`, where a package in the
  `after` and not the `before` of one of the host's `PASSED` rows, one the
  update added, is not shown gone by a block of that host after its last removal:
  an `rpm` command, such as `rpm -q`, not redirecting its stdout, naming
  it, or it with an architecture suffix such as `.x86_64`, or with
  `-<version>` or
  `-<version>-<release>` of the version the row recorded, that prints
  `package <name> is not installed`; a `zypper search` (or `se`) with `-i`
  or `--installed-only`, not redirecting its stdout, naming it, a
  `--root`/`-R` directory before the verb allowed, that prints
  `No matching items found`; an `rpm -qa | grep
  <name>`, not `-q`, `--quiet` or `--silent` and neither command
  redirecting its stdout (`>`, `>>`, `1>`, `&>`, `>|`), that exited 1 with
  no output,
  or that is followed by `echo` commands (not piped from it) and printed
  only what they echo, and some of it; or a
  script whose name holds `leftover` or `baseline`, which counts for every
  package; not read: other zypper global options that take a value, such
  as `--config <file>`, a grep pattern that is no package name, and any
  other query, such as `zypper info` or `rpm -q --whatprovides`),
  `unshown-script` (a quoted
  command that runs a file under `/tmp/` or `/var/tmp/`, directly or
  through `sh`, `bash`, `python*`, `perl`, `ruby` or `source`, or gives one
  as a source to `cc`, `gcc`, `g++`, `c++`, `clang`, `clang++`, `gfortran`
  or `gccgo`, each also with a `-<n>` version suffix such as `gcc-7` but not
  a tool such as `gcc-ar` (never the `-o` or `--output` output, nor the
  value of `-I`, `-isystem`, `-iquote`, `-idirafter`, `-L`, `-MF`, `-MT`,
  `-MQ`, `-imacros`, `-x`, `-D`, `-U`, `-Xlinker`, `-isysroot`, `--sysroot`,
  `-Xassembler`, `-Xpreprocessor`, `-T`, `-B`, `-iprefix`, `-iwithprefix`,
  `-iwithprefixbefore`, `-imultilib`, `-aux-info`, `-MJ`, `-rpath` or
  `-Xclang`, given apart or joined, nor a redirection's target, while a header
  `-include` pulls in is owed; a program a quoted compile built owes only its
  sources, and a reproducer that runs it owes them, through any chain of
  compiles, as its own; a relative
  output, source, script or path-like command word (`./repro.sh`) is read
  against a `cd <dir>` earlier in the same command line, `sh -c` scripts
  included (a `cd` inside one ends with that script), and is not judged
  with no `cd` before it or after any other (`cd`, `cd -` or another
  option, `sudo cd` or `env cd`, a directory the shell expands, or a
  relative one with no directory known), a `cd` in a pipeline changing
  nothing, nor when the
  word itself expands (`~`, `$`, a backtick, a glob or brace), while such an
  absolute word is judged as typed; a bare command word such as `make` is
  never a path, nor is a `source` or `.` name without a `/`; an
  interpreter's script is its first operand, past `--` and the values of
  `sh`/`bash` `-o`, `+o`, `-O` and `+O`, `perl -I`/`-M`/`-m`, `ruby
  -I`/`-r`/`-E`/`-C` and `python -W`/`-X`, and there is none after `sh`/`bash
  -c`, `-s` or `-`, `python -c`, `-m` or `-`, `perl -e`/`-E` or `ruby -e`, each also
  inside a cluster such as `-ne` or joined such as `-e'print'`; a compiler
  run through a wrapper such as `time` or `ccache`
  (`sudo` and `env` are skipped), or named with a cross prefix such as
  `aarch64-linux-gnu-gcc`, is not recognised), with no quoted `cat` of a
  file of that name, no quoted `cat` heredoc writing a file of that name on
  its stdout (`cat > /tmp/x.sh <<EOF`, `>|` or glued operators too), no
  fenced listing under a line naming it, no `{{file:}}` block of a path of
  that name, no `{{file:}}` block whose sha256 a quoted `sha256sum` on the
  same host prints for a file of that name (a renamed copy of the upload),
  and no reproducer of that basename
  attached with `report_artifact_put`), `secret-in-text` (best effort, so a
  secret in another form
  goes unseen: a `password`, `passwd`, `secret`, `token`, `api_key`,
  `apikey` or `api-key` (so `X-Api-Key:` too) followed by `:` or `=`, or
  as a `--<key>` option followed by a space, and a value of four or more
  characters that is not a placeholder such as `<set>`; an upper-case
  `<NAME>=` whose `SECRET` part is followed only by `_ACCESS` and `_KEY`
  parts, such as `AWS_SECRET_ACCESS_KEY=` (a name such as
  `TOKEN_FILE=` names a path and is not read); an `Authorization:
  Bearer` or `Basic` value; a URL password other than `***`; or a
  `-----BEGIN … PRIVATE KEY-----` line; the message masks the whole value,
  up to its closing quote when it opened with one (a `\"` does not close a
  double-quoted value) and up to the next space when not; a single-letter
  flag such as `curl -u user:pass`, `sshpass -p pass` or `mysql -ppass` is
  not read) and `placeholder-bug-id` (an issue key
  or a `bsc#`, `boo#`, `bnc#`, `bug#` or `poo#` id in the tester's text
  that is not a non-zero number, such as `bsc#TBD`). Every finding that
  quotes a line of the report masks such values the same way.
  One policy finding is an **error**: `reproducer-unshown`, an
  `unshown-script` run quoted in a reproducer, the `comment` of an issue
  whose `reproducer` is true or that the tester filed (a `new_issues`
  entry). A file is one finding, the error when any of its runs is in a
  reproducer, never a warning beside it. An attached reproducer is, on the
  `server` copy, a `reproducers__` upload in TeReGen's listing and, on the
  `local` copy, the copy `report_artifact_put` keeps in the report's
  `results/`; the local check reads nothing from the server, so an upload
  made from another machine counts on the `server` copy only, and each such
  finding on the `local` copy says so. An attachment shows a run of its own
  basename and, unless it is a `capture`, of `<slug>.<ext>`: a scratch run
  of `/tmp/chain.c` is shown by `bsc1234567-repro-chain.c`, so name the slug
  after the script; a script with `-` or upper case before its first dot, or
  with no dot, has no such name and can be shown only another way. Files
  are matched by basename only, so a shown or attached file of the same name
  counts for another one. Every check reads the attachments (the listing on
  `server`, `results/` on `local`, where an unreadable directory fails the
  check) and adds one `reproducer-name` **warning** per attachment whose name
  breaks the `report_artifact_put` name standard or whose bug is not one of
  the report's, naming the rule; there is no way to delete an attachment, so
  attach it again under a conforming name. On the `server` copy, a bug the
  loaded copy has but the server's lacks (filed, not yet committed) is
  cleared by `commit`, and the warning says so.

  The workflow is the loaded template's, set at load: auto for `load_template
  -a`, switched to manual when the QEM Dashboard has no install results (or
  cannot be read); kernel for `-k`; `set_workflow` changes it (it is in the
  `core` profile). The document does not store it, so the same copy can owe
  sections under one workflow and none under another; each `testing`
  `missing-section` message names the workflow it was judged under, and so
  does `approve`'s refusal when one of its findings is one, even past the five
  it lists. A missing `review` does not depend on the workflow, and `commit`
  cannot add it: the refusal says to regenerate the document or report it to
  TeReGen. An install log is a `*.log` file other than `checkers.log`: locally
  in the install logs directory, read as `commit` collects it (absent or not a
  directory holds none); on the server in `install_logs/` or `uploads/`, or,
  from a server that names no directory, an uploaded one. `uploads/` also
  holds the committed `results/` files, so a `.log` among those counts as
  well: the warning can miss a report whose only logs are results, never the
  other way round. The local directory is read when install checks are
  recorded or the workflow is manual, so on the manual workflow a directory
  `commit` cannot collect (unreadable, or a file name it refuses) fails the
  check even without install checks.

  With `json: true` the reply is one JSON object, counts first:

  ```json
  {"ok": false, "errors": 1, "warnings": 0, "notes": 0,
   "id": "SUSE:Maintenance:1:2", "source": "server", "workflow": "manual",
   "verdict": "PASSED", "etag": "\"abc\"", "dirty": false,
   "log_blocks": {"quoted": 2, "sealed": 0, "compared": 0, "from_kept": 0,
     "not_compared": 2, "reasons": ["server-copy"]},
   "not_evaluated": ["host-unaccounted"],
   "gap_reasons": {"stated": 2, "checked": 1, "not_checked":
     [{"slot": "SLES 15-SP5 s390x", "why": "no entry of install.test_platforms declares the slot"}]},
   "listed": 1, "omitted": {"errors": 0, "warnings": 0, "notes": 0},
   "findings": [{"code": "unanswered", "severity": "error",
     "pointer": "/testing/regression/comment", "message": "not answered"}]}
  ```

  `ok` is true only when the check ran and found no error. `log_blocks`
  counts the blocks a log reference wrote, how many carry a seal that
  matches them, and how many were compared (on the `server` copy, by their
  seal); `from_kept` how many of those matched a kept log rather than a
  live one; `reasons` lists why the others were not: `server-copy` (no
  seal), `no-session-log` (the host has no log, live or kept, or the
  template has no host yet), `other-session` (none of the host's logs, live
  or kept, holds any of its blocks) and `unknown-host` (the host is not one
  of the template's); each host skipped for any of them is also one
  `log-unverified`
  warning. It is empty when
  every block was compared (or there is none), and the text form says the
  same on the line after the summary. `not_evaluated` lists the codes of
  the rules this copy could not judge: `host-unaccounted` on the `server`
  copy of a manual report, and nothing otherwise. `gap_reasons` counts the
  `Not on host:` lines in the fixed form (`stated`) and those whose reason
  was judged (`checked`), and lists each one not judged as its `slot` and
  `why`. At most 50
  findings are listed, every error before any warning and every warning
  before any note; `listed` says how
  many and `omitted` how many of each were left out, and the counts cover
  all. `etag` is the server copy's, or for `local` the one the loaded copy
  was read or committed at, and `null` while the loaded copy has uncommitted
  edits. A server read that fails (a 404, an error status, a transport error,
  a body that does not parse, or a failed artifact listing, read on every
  `server` check) fails the tool
  naming the cause; it never answers `ok`. Without `json` the reply is the
  same as text, the summary first, as for `show_update_repos`. `json` never
  fans out, as for `show_update_repos`. With no document loaded it refuses
  like the report tools.

- `report_artifact_put` attaches a file to the report on TeReGen as a
  reproducer, such as a crafted input or the source of a probe compiled on a
  reference host. `name` is the file's path under `reproducers/`, which it may
  begin with, in the name standard
  `<bug>/<bug>-<kind>-<slug>[-<build>][-<arch>].<ext>`:
  `bsc1234567/bsc1234567-repro-probe.c` and
  `reproducers/bsc1234567/bsc1234567-repro-probe.c` are one file. `bug` is
  `bsc`, `boo` or `bnc` and digits, or `jsc` or `ijsc`, the Jira key, `_` and
  its number (`jsc#PED-1234` is `jscPED_1234`), and must be one of the loaded
  report's `issues` or `new_issues` (file a new bug with
  `report_new_issue_write` first); the directory repeats it. `kind` is
  `repro`, `input`, `config`, `capture` or `patch`; `slug` holds `a-z`, `0-9`
  and `_`; `build` (`released` or `update`) is required on a `capture` and
  refused on any other kind; `arch` (`x86_64`, `aarch64`, `ppc64le` or
  `s390x`) is optional; `ext` is dot-separated letters and digits, and
  required. No `__` may appear anywhere. A name that breaks a rule is refused,
  naming the first rule it breaks and the standard, before anything is read;
  so is one whose bug is not the report's, listing the report's ids, and
  every name when no document is loaded. TeReGen keeps a report's uploads in
  one flat directory, so the file is stored as
  `reproducers__bsc1234567__bsc1234567-repro-probe.c`. The source is exactly one of `content` (the file's
  text) or `host` with `path` (an absolute path on that reference host, read
  over SFTP as `get` reads it, as the SSH user, often root; an unknown or
  disabled host is refused). From an MCP session the `host` source is refused
  before anything is read unless the operator set `[report]
  artifact_put_host_mcp = true`; either source is also capped by `[mcp]
  max_input_bytes`, and `content` needs no key. The key closes only this
  route: a client with `run` (in the `core` and `full` profiles) or `get` can
  still read a text file from a host with `run cat` or `get` and publish it as
  `content`. A file above TeReGen's 16 MiB
  artifact cap (or the smaller MCP read cap) is refused before anything is
  sent, without a size when the host cannot report one, and nothing is sent
  after a cancel. The command uploads the file, keeps a copy in the report's
  `results/`, which `commit` uploads again and the local `report_check` reads,
  then prints the artifact's URL as its first line,
  `<teregen_api_v2>/reports/<RRID>/artifacts/uploads/<stored-name>`, which
  TeReGen serves to anyone without credentials, for the issue comment and the
  bug; the second line says what was stored and whether it was `new` or
  `replaced`. `report_files` and `report_file_read` list and read it as
  `results/<stored-name>` like the other files. The copy is staged beside
  `results/` and moved in only after the upload, so a refused upload keeps no
  new copy and leaves an earlier one as it was. `report_file_read` reads text,
  so a binary attachment is listed but not usefully read there; fetch it from
  its URL. It is a remote write to one report: with several templates loaded
  pass `template`, and `--all-templates` is refused (the tool has no
  `all_templates`); it is in the `core` profile.

## Report document tools

Sixteen hand-written tools work on the loaded report as a **document**: eleven
read and edit it as named sections and issues rather than lines of text, two
list and read its files, and three write, read and back-fill its
`statistics`. Each but `report_statistics_sync`, which covers every loaded
template, accepts an optional **`template="<RRID>"`** selecting which one to
act on; with more than one template loaded an unscoped call is refused before
it takes a template lock — the same "one template, or refuse" rule described
under [Multiple templates: scoping and
fan-out](#multiple-templates-scoping-and-fan-out) — and with zero or one
loaded it may be omitted. All refuse cleanly when no report is loaded.

The sections are `verdict`, `comment`, `people`, `update`, `install`, `issues`,
`new_issues`, `testing` and `review`; `review` is absent from a PI report, and
`new_issues` from a report whose teregen predates it. Reads never change
the report.

Keys the server sends that this mtui does not model are kept where they
can be paired with the typed model and sent back on `commit`; an explicit
`null` on a key the model omits is not resent. The `report_*` tools neither
show nor write them.

### Several clients on one report: `revision` and `if_revision`

Two clients of one session can edit the same template: over stdio every
client shares the session. Every `report_*` read of the document
(`report_sections`, `report_section_read`, `report_issue_read`,
`report_field_read`, on every page) returns `revision`, a token naming the
loaded document's content, such as `r3f9c2a1b77d0`. Every write
(`report_section_write`, `report_section_clear`, `report_field_write`,
`report_field_patch`, `report_issue_write`, `report_new_issue_write`,
`report_new_issue_delete`) takes an optional `if_revision` and returns the
document's new `revision`. `session_info` lists each loaded template's
current `revision` under `reports`, so a client can tell that its read is
stale without reading the report again.

- With `if_revision`, a write is checked before anything else, under the
  template's lock, and refused when the document is no longer the one that
  revision names: `the report changed since you read it (revision <given>,
  now <current>); nothing was written. Read the current content again and
  retry with its revision`. Nothing is written or saved. Of two writes made
  from one read, only the first lands.
- The token names the whole document's content, not a count of writes: a
  change made by any command (`export`, `regenerate`, a reload, the reviewer
  `approve -r` or `reject --reviewer` records, the reason `approve --override`
  records, the marker `request_review` records) moves it, and
  a document edited back to what it was gets its old token back. It
  survives a restart and a restored uncommitted copy unchanged. Keys the
  server sends that mtui does not model are not part of it, as no
  `report_*` tool shows them.
- Without `if_revision` a write applies to whatever the document holds, as
  before. Leave it out when two clients write disjoint fields on purpose:
  with it, each write moves the token and refuses the other client's next
  write until it reads again.
- `commit`, `approve`, `reject`, `request_review` and `export` take
  `if_revision` too, and refuse on a mismatch, or with no document loaded,
  before anything is uploaded, posted or written. On a mismatch the refusal
  says what was left undone: `…; nothing was uploaded. Read it again and retry with its
  revision` from `commit`, `nothing was uploaded or posted` from `approve`
  and `reject`, `nothing was posted to Slack or uploaded` from
  `request_review`, `nothing was written` from `export`. A revision names
  one template's document, so with `if_revision` only `template` applies:
  `all_templates=true` is refused by all five (`if_revision names one
  template's document; drop all_templates and pick one with
  template=<RRID>`), and with several templates loaded the call needs
  `template`, the only argument the ambiguity error then offers.
  A `request_review` started with `background: true` and refused for
  `all_templates=true`, or for naming no template while several are loaded,
  is `not started: …` with no job id. A mismatch is found by the job: the
  call answers with a job id first, and the refusal is that job's failure,
  seen as `failed` in `job_status`, its text returned by `job_result`.
- `export` is a write of the loaded document, not a publish: it uploads
  nothing, and its `if_revision` keeps it from overwriting `testing.install`,
  `testing.openqa` and `people.testers` under another client's edits.
- The check compares the copy this session has loaded. A change another
  session made on TeReGen is not seen by it.
- Given `if_revision`, `approve`, `reject`, `request_review` and `export`
  also answer with the revision the document then has, on a line
  `document revision: <revision>`, as each of them can change it, and
  `export` also when it skipped a template and wrote nothing. `approve` and
  `reject` print it once their records are done and before the backend
  post, and also when a record, a cancel or the post then fails: a reviewer
  or an override reason stored before the failure has moved the revision,
  so retry with the printed one.
  `request_review` prints it before a watch starts, and also after the
  warning that recording the marker failed.
- `report_files`, `report_file_read` and the `published_*` tools carry no
  `revision`, nor does a `source: "uncommitted"` read: the token names the
  loaded document, not the saved copy that read returns.

### The writer tag: `writer` and `takeover`

`if_revision` stops a write made from a stale read; it does not say who is
editing. The same seven write tools take an optional `writer`, a tag a
client picks for itself, and `takeover`:

- A write with `writer` to a template nobody holds takes the hold once it
  has been applied. From then on only that tag writes the template's
  document: a write with another tag, or with none, is refused with
  ``template <rrid> is held by writer `<tag>`; nothing was written. To
  replace that writer, repeat the write with your own `writer` and
  `takeover="<tag>"` ``.
- `takeover` names the holder being replaced and needs `writer`. The write
  goes through when the holder is that tag, and `writer` holds the template
  afterwards. It is refused, naming the holder, when a third tag holds the
  template by then, so two clients cannot displace each other blindly. On a
  template nobody holds, or one `writer` already holds, `takeover` changes
  nothing and the write is treated as one with `writer` alone, so a repeated
  takeover is safe.
- The holder is checked first, under the template's lock, then
  `if_revision`. Only an applied write takes or moves the hold: one refused
  for its tag, a stale `if_revision`, its value or any other reason leaves
  the holder as it was.
- A tag is 1 to 64 ASCII letters, digits or `._:@-`; a string outside that
  set is refused without being echoed. The two schemas say the same with
  `minLength`, `maxLength` and `pattern`.
- Until some client sends `writer`, nothing changes: untagged writes go
  through as before.
- The hold lives in the MCP session, per template, and goes with the loaded
  copy: it is dropped when that copy is unloaded (`unload`) or replaced, by
  a `load_template` that reloads in full (`reload` or another forcing flag,
  or a copy that changed on the server) or by `regenerate` once it has
  reloaded. A `load_template` that only makes an unchanged template active
  again keeps it, as does `checkout`. There is no release; hand over with
  `takeover`. `session_info` shows each template's holder as `writer` under
  `reports`.
- The tag is self-declared and not a security boundary: any client can send
  any tag or take over. It gates these seven write tools only, and only
  they take `writer` and `takeover`: every other tool refuses them as
  unknown arguments (`unknown argument(s): writer`) and is called without
  them.
  `report_statistics_write` and `report_statistics_sync` write the
  statistics beside the document whoever holds it, and `commit`, `export`
  and the review commands run on a held template as on any other; guard
  `commit` with `if_revision`. These change a held template's document
  whoever holds it: `openqa_overview` with `export` writes its rows into
  it, `checkout` with `discard_authored` replaces it with the server's copy
  and leaves the hold in place, and `load_template` with
  `discard_authored`, or `regenerate` with it once it has reloaded, drops
  the edits along with the hold. `report_artifact_put` uploads a file
  beside the document whoever holds it.

### Quoting the command log

`report_section_write`, `report_field_write`, `report_field_patch`
(in `new_text` only), `report_issue_write` and
`report_new_issue_write` replace a log reference in a comment field with the
recorded protocol entry, so evidence is never retyped. The comment fields are
`/comment`, `/issues/*/comment`, `/new_issues/*/comment`,
`/testing/install/comment`, `/testing/regression/comment`,
`/review/source/comment` and `/review/build_log/comment`; every other string
is one line or a fixed word, and a reference there refuses the write. `show_log` ends each command line with the entry's reference,
`(log:<host>:<n>)`; `<n>` counts the host's whole log from 1, the number
`--offset` takes. `show_log --timing` prints the entries' host, number,
command, start time, runtime, exit code and `timed_out`/`truncated` flags
as JSON, without output, plus each entry's `via` (the mtui command that ran
it) and `phase`, and a per-host `host_time`: seconds summed by phase over the
whole log. `host_time` is logged-command busy time in whole seconds, floored
per entry; a timed-out entry counts its wait, since the host was held, while
SFTP transfers, boot-id probes and connects are not counted. Phase judgment
calls: `run` is test even for a setup command, `install` is install while
`uninstall` is cleanup, and `set_repo --remove` stays install. The `reboot`
phase counts only an explicit `reboot` command: the transactional reboot
after `prepare`, `install`, `update`, `downgrade` or `uninstall` (every reboot
on SLE Micro) and the rollback inside a failed `update` count with that
command, under install, update or cleanup, so `reboot: 0` does not mean the
host spent no time rebooting. The reference is in the text output. A null exit with `timed_out`
is a timeout whose runtime is the wait; without it, a transport failure. On a
reboot entry a null exit means the reboot was not confirmed: it could not be
sent, the host never reconnected, or it came back with an unchanged boot id.
A reply that would
pass `[mcp] max_output_bytes` stays valid JSON: it keeps `host_time` and the
entries that fit and adds `truncated: true` and `next`, the `{host, offset}`
each cut host resumes at with `-t`/`--offset`. Narrow a large log with
`--offset`/`--limit`. The placeholder is that reference in double braces:

```
{{log:h1:3}}                 entry 3 of h1, as recorded
{{log:h1:3:tail=20}}         only the last 20 lines of its stdout
{{log:h1:3:head=20}}         only the first 20 lines
{{log:h1:3:lines=10-40}}     lines 10 to 40 (40 past the end stops at the end)
```

- The placeholder becomes a fenced `text` block, on lines of its own: the host
  and reference, `$ ` and the command as mtui issued it, stdout, a `[stderr]`
  section when stderr is not empty, and a closing
  `[exit code <n>, runtime <s> s, started <UTC, RFC 3339 with milliseconds>,
  seal <hex>]` line with the code mtui recorded (the `started` part is
  present when mtui recorded it), or `[no exit code recorded, runtime <s> s,
  started <UTC, RFC 3339 with milliseconds>, seal <hex>]` when the exit
  status never arrived (`show_log` prints that as `[-1]`), plus `timed
  out`, or `output capped by mtui's capture limit`, before the seal when the
  record says so. The seal is the first 16 hex digits of the SHA-256 of the
  block's text between the fences without the `, seal <hex>` clause, the
  start time included, so `report_check` sees an edited block, an edited
  start time too, on any copy; a footer without a start time is sealed as
  it stands, and its block still verifies. Anyone can
  compute the seal, so it catches edits, not forgery. A block whose `, seal <hex>`
  clause was deleted is an unsealed block: the `server` copy gives it only
  the `log-unverified` warning, and only the `local` copy's protocol
  comparison still sees an edit to it. Output may itself hold lines that look
  like these markers; only the footer line before the closing fence is
  mtui's statement of exit code, runtime and start time. Without a trim, stdout and stderr are
  the recorded bytes, plus a final newline where one is missing; a trim
  cuts stdout only and writes a `[... <n> lines cut by mtui ...]` line
  wherever it cut. A C0 control other than tab, newline and carriage return,
  in the command, stdout or stderr, is shown as `\xNN` (`\x00` for NUL), and
  `report_check` compares the block the same way. The fence is one
  backtick longer than any backtick run in the entry, so the output cannot
  close it. A successful zypper dry run's XML, which `show_log` omits, is
  quoted in full; trim it.
- Each placeholder is expanded on its own, in the order written; blocks from
  different hosts are never merged. Expanded text is not scanned again.
- The command and output are quoted as recorded: the protocol already masks
  the credentials of `scheme://` URLs, and nothing else is masked.
- Hosts resolve as `show_log` reads them, in the template written to (the
  `template` argument): an attached host from its log, a host that is not
  attached from the newest log kept for it. A host of another loaded
  template does not resolve. A host removed and added again starts a new log
  numbered from 1, and a reference then names that log's entry.
- Command logs are kept per update in `command_logs/<RRID>.jsonl` under the
  [data directory](configuration.md#file-resolution) (mode 0600), appended
  after each command and read back when the update is loaded, so a removed
  host, `unload`, a reload, `regenerate` and a restart lose nothing. Each
  attachment of a host is one log (a *generation*); the earlier ones are
  read-only. `show_log` and references read the newest kept one while the
  host is not attached; `report_check` compares against all of them. A file
  untouched for 90 days is deleted. Where the directory cannot be written,
  mtui warns once and keeps the logs in memory only, until `unload` or exit.
- `report_section_write` and `report_issue_write` read only text that
  differs from the value stored at its place: a string sent back as stored
  (a pipeline title holding `{{log:`, say) is kept as it is, neither
  expanded nor refused. A `new_issues` entry is compared with the
  stored entry of the same `id`, so removing one leaves the rest as stored; an
  entry whose `id` is not stored is read as new. `report_field_write` names
  one field, and `report_new_issue_write` one filed bug, so their values are
  always read: a stored placeholder sent back is expanded in a comment field
  and refused anywhere else.
- The REPL `edit` editor does not expand references, and refuses to save
  one typed into a field, naming it. `commit`, and the uploads of
  `approve --reviewer` and `request_review`, refuse a document whose comment
  field still holds `{{log:`, naming its pointer, and send nothing. `commit`
  and those uploads also refuse a document whose tester-writable text holds
  a C0 control other than tab, newline and carriage return, naming its
  pointer, line and code point, send nothing and keep the saved edits; one
  in pipeline-owned text does not stop them. Ownership follows the report's
  sections rather than who wrote the text: pipeline pre-filled text in a
  tester-writable section (such as `testing.openqa` or `review`) still
  counts as tester text and is fixed with a section write that drops it.
- The write is refused, naming the reference or the pointer, and nothing is
  written when any reference does not resolve: a `{{log:` outside a comment
  field (a title, a name or a fixed word, `report_new_issue_write`'s `title`
  included), text that starts `{{log:` but is not a reference, an unknown or
  disabled host, an entry or `lines=` start past the end, an entry that
  records no command (a disabled host's placeholder: nothing was run), an
  entry whose quoted part itself contains `{{log:` (a later write would read
  it as a reference: trim it out of stdout; in the command or stderr the
  entry cannot be quoted), an object key holding `{{log:`, or blocks that
  together exceed `[mcp] max_input_bytes` (trim the entry). A placeholder a
  write adds is never written through.
- Only string values are expanded; booleans and numbers are kept as given.

`put` (and the MCP `put` tool) records each upload it sent in the host's
command log: an entry `put <remote path>` whose output is the size and
sha256 of the bytes sent, numbered like any other. The content is kept when
the file is UTF-8 text of at most 256 KiB with no control character other
than tab and newline and no `scheme://` URL with credentials; a file over
8 MiB is not recorded at all. Heredocs a `run` command writes are not
recorded: `{{log:}}` already quotes them. A file reference quotes an upload:

```
{{file:h1:/tmp/mtui/repro.sh}}            the last upload of that path to h1
{{file:h1:/tmp/mtui/repro.sh:upload=1}}   the first one
```

- It becomes a fenced `text` block: `<host> (file:<host>:<path>:upload=<k>)`,
  the content as sent, and a closing `[sha256 <hex>, <n> bytes, seal <hex>]`
  line (`, no newline at end` before the seal when the content has none),
  the seal made as for a log block.
- Hosts resolve as for `{{log:}}`, and the uploads are counted per path in
  that host's log from 1. The write is refused, naming the reason, for a
  path not uploaded to that host in the session, an `upload=` past the
  last upload, an upload whose content was not kept (not text, over
  256 KiB, or holding a URL with credentials), content holding `{{log:` or
  `{{file:`, a path holding whitespace or braces, which no reference can
  name, or a malformed reference (the path must be absolute). A C0 control
  character other than tab, newline and carriage return in the path is
  shown as `\xNN` in the block's first line.

### `report_sections` (read-only)

- Parameters: `template` (optional).
- Returns `{ "id", "dirty", "sections": [{"name","size","has_unanswered"}],
  "complete", "unfilled": [...] }`. `size` is the byte length of the section's
  compact JSON (advisory). `unfilled` holds the RFC 6901 pointer of every
  `null` leaf in the whole document, in sorted key order, leaving out
  tester-filed (`new: true`) issues, which start out unanswered by design;
  `complete` is true when there is none. `dirty` is true while edits await `commit`.
- Also returns `revision`; see [Several clients on one
  report](#several-clients-on-one-report-revision-and-if_revision).

### `report_section_read` (read-only)

- Parameters (required): `section`. Plus optional `source` and `template`.
- Returns `{ "id", "section", "data", "revision" }`. A section the report
  lacks refuses.
- `install` holds `not_composed` when TeReGen served it: each package the
  update built that no product repository of the update lists, on any
  architecture, with every `version-release.arch` built for it. `{}` means
  there is no such package; without the key it is unknown. A package listed
  for only some architectures is not named, and source, debuginfo and
  debugsource packages never are. A minimal report may come with or without
  the key.
- `source` is `local` (the default, the loaded document) or `uncommitted`:
  the edits an earlier run saved, while `load_template` reports them waiting
  (see *Restoring after a restart*). That reply adds `"source":
  "uncommitted"`, `differs` (this section differs from the loaded
  document's), `differing` (every section that does), `saved_at`, and
  `restorable` (whether `restore_uncommitted` would take it), and carries no
  `revision`, which names the loaded document. It refuses when
  no copy is waiting, when the copy cannot be read (with the reason), and
  when another running mtui owns it. Its over-budget reply is elided as
  below, and each stub also carries `"source": "uncommitted"`: pass it to
  `report_field_read` with the stub's `pointer` to read the saved text.
- A reply over `[mcp] max_output_bytes` keeps this shape. Its largest text
  fields, largest first, are replaced by stubs
  `{"elided": true, "pointer", "bytes", "lines"}` until it fits, and it gains
  `"truncated": true`, `size` (the full reply's bytes), `elided` (the stubs'
  pointers) and a `note`. Read each elided field with `report_field_read`, and
  change part of one with `report_field_patch`. A stub sent back to `report_section_write` or `report_issue_write` is refused,
  naming its pointer. Only when no stub can make the reply fit is it cut into
  `{ "truncated": true, "size", "content" }`, which keeps the reply's `id`,
  `revision`, `source` and `differs`; the notice of a cut `uncommitted` reply
  names `report_field_read with source "uncommitted"`.

### `report_section_write`

Replaces one tester section with `value`.

- Parameters (required): `section` (`verdict`, `comment`, `people`, `issues`,
  `new_issues`, `testing` or `review`), `value` (declared as an object, array
  or string). Plus optional `template`. A
  string holding a JSON object or array is decoded for every section except
  `verdict` and `comment`, whose strings are always taken literally. Any
  other string for those sections is refused without echoing it: one that is
  not valid JSON names the parse error and its position (`trailing characters
  at line 1 column 572`), and one holding a JSON scalar names its kind.
- No string sets `verdict` or `comment` back to unanswered: `"null"` is not a
  verdict and is refused, and `"null"` or `""` is stored as the comment's
  text. Use `report_section_clear` for that. A JSON `null` `value` is still
  accepted for these two, but the declared schema has no null arm, so a client
  that builds its call from the schema cannot send one.
- `update` and `install` are pipeline-owned and refused. A section the report
  lacks refuses. An `issues` write must keep exactly the same issue keys; use
  `report_issue_write` for one entry. A `new_issues` write replaces the whole
  list of tester-filed bugs (`[{"id","title","comment"?}]`); an id that
  clashes with a pipeline issue or repeats is refused, and so is a newly
  filed id that is not a bug number after `bsc#`/`bnc#`/`boo#` or a Jira key
  after `jsc#`/`ijsc#` (`bsc#pending`, `bsc#0`), naming it.
- The whole candidate document is re-parsed against the typed schema, and a
  value carrying a key the schema would drop (an unknown key in a closed
  object, or `null` on an optional field) is refused. A refusal lists the
  offending pointers and leaves the report untouched. Text that newly holds
  a C0 control other than tab, newline and carriage return is refused,
  naming its pointer, line and code point (`/comment line 1: U+0000`); text
  sent back as stored is not judged. String patterns and
  array minimums are **not** checked locally, so the server can still refuse
  at `commit`.
- A write changes local state only and marks the report dirty; `commit`
  uploads it. A later `export` overwrites the checks in `testing.install`
  (with `-t`, only the selected hosts' rows), `testing.openqa` and
  `people.testers`.
- Optional `if_revision` refuses the write when the document changed since
  that read; the refusal names the current revision. A write that lands
  replies with the new `revision`.
- Optional `writer` and `takeover`: see [The writer
  tag](#the-writer-tag-writer-and-takeover).
- Returns `{ "id", "section", "dirty": true, "size", "revision" }`.
- To set one field without sending the rest of its section back, such as
  `testing.regression.comment` next to the check rows `export` wrote, use
  `report_field_write`.

### `report_section_clear`

Sets `verdict` or `comment` back to unanswered (`null`), so `report_sections`
lists it in `unfilled` again.

- Parameters (required): `section` (`verdict` or `comment`). Plus optional
  `template`. It takes no `value`.
- Any other section is refused, as none of them can be unanswered as a whole.
  A `null` inside one, such as `testing.regression.verdict`, is written with
  `report_section_write`.
- Applied to local state like `report_section_write`: it marks the report
  dirty, and `commit` uploads it. Takes `if_revision`, `writer` and
  `takeover` like `report_section_write`.
- Returns `{ "id", "section", "dirty": true, "size", "revision" }`.

### `report_field_write`

Sets one field of the report document, addressed by its RFC 6901 pointer as
`report_sections` lists it under `unfilled`, and keeps the rest of its section
as it is. A product increment's `testing.install.checks` can run to tens of
kilobytes; this tool never sends them.

```
report_field_write pointer=/testing/regression/comment value="zypper ps clean"
report_field_write pointer=/testing/install/verdict value="PASSED"
report_field_write pointer=/testing/install/checks/1/verdict value="PASSED"
```

- Parameters (required): `pointer`, `value` (declared as a string or a
  boolean). Plus optional `template`. `value` replaces the field as given: a
  string is stored literally, so `"null"` or `"{}"` is text (log references
  in a comment field are expanded first, see
  [Quoting the command log](#quoting-the-command-log)),
  and a JSON `null`
  clears the field back to unanswered, but the declared schema has no null
  arm, so a client that builds its call from the schema cannot send one: such
  a client clears a nested field with `report_section_write`, where the `null`
  travels inside the section's value, and `verdict` or `comment` with
  `report_section_clear`. A yes/no field, such as
  `/issues/<key>/reproducer` or `/review/build_log/test_suite_passed`, takes
  `true` or `false`.
- Only the fields the REPL report editor (`edit`) lets a tester change are
  accepted, from one shared list: `verdict`, `comment`,
  `people.reviewer.name`, an issue's `reproducer`/`status`/`comment`, a
  tester-filed bug's `title`/`comment` under `new_issues`, the `verdict` and
  `comment` of `testing.install` and `testing.regression`, a check row's
  `verdict`, and the `review` answers and comments. Anything else is refused
  as read-only, notably a check row's `refhost`, `before` and `after`, and all
  of `testing.openqa`: those are `export`'s. The next `export` rewrites every
  covered host's check row, its `verdict` included. When the report has a
  `new_issues` list, a tester-filed bug is changed there, not under `issues`.
  A pointer to an object or list that holds such fields, such as
  `/testing/regression`, is refused as not a field.
- A pointer under an absent `testing.regression` creates it with its keys
  `null`, then sets the field. An absent `testing.install` cannot be created
  this way, as its `checks` come from `export`.
- The changed section goes through the same validation as
  `report_section_write`, and the write likewise changes local state only and
  marks the report dirty; `commit` uploads it. Takes `if_revision`,
  `writer` and `takeover` like `report_section_write`.
- Returns `{ "id", "pointer", "section", "dirty": true, "revision" }`.

### `report_field_read` (read-only)

Reads one field of the report document by its RFC 6901 pointer, such as one an
over-budget `report_section_read` or `report_issue_read` reply lists under
`elided`.

```
report_field_read pointer=/testing/regression/comment
report_field_read pointer=/testing/regression/comment offset=1201 limit=400
```

- Parameters (required): `pointer`. Optional: `offset` (1-based first line,
  default 1), `byte` (the byte inside line `offset` to start at, default 0),
  `limit` (most lines to return), `source`, `template`.
- `source` is `local` (the default, the loaded document) or `uncommitted`,
  the saved copy `report_section_read` reads, with the same refusals. Every
  page and value of it adds `"source": "uncommitted"` and `differs` (whether
  the loaded document holds something else at `pointer`), counted in the
  budget, and carries no `revision`; a pointer missing from it refuses with
  `no value at <pointer> in the saved copy`. Its stubs carry `source` too.
- A text field returns `{ "id", "pointer", "size", "total_lines", "offset",
  "returned_lines", "content" }`. `size` is the field's byte length, lines
  end after each `\n`, and `content` is the stored text exactly, with no
  notice appended. The window stops at `limit` or at the last whole line
  whose JSON-escaped text fits `[mcp] max_output_bytes` less the reply's
  other keys (measured with every paging key present); a reply that stops before the last line carries `next_offset`, so pages read
  from `offset=1` concatenate to the field byte for byte. A line over that
  budget is cut at a character boundary and flagged with `"cut_line": <n>`
  and `"truncated": true`; the reply's `next_offset` is that same line and
  `next_byte` the byte to resume it at, so the next call passes both back
  (`offset=<n> byte=<b>`) and a field that is one long line still reads
  whole. A page starting at `byte` returns the rest of that line, then whole
  lines as usual; a reply that ends at a line end carries no `next_byte`.
  An `offset` past the end returns empty `content` and `returned_lines: 0`.
  Every page also carries `revision`, counted in the budget.
- Any other field returns `{ "id", "pointer", "value", "revision" }`. A container (such
  as `/review` or `/issues`) over `[mcp] max_output_bytes` has its largest
  text fields replaced by stubs, as for `report_section_read`; each stub's
  `pointer` is read with this tool.
- A pointer that does not start with `/` (the empty pointer included) is
  refused as not a field pointer, and one that names nothing with `no value
  at <pointer> in this report`. `offset=0` and `limit=0` refuse, and so does
  a `byte` inside a multi-byte character (`byte <n> is not on a character
  boundary of line <offset>`) or at or past the line's end (`byte <n> is at
  or past the end of line <offset> (<len> bytes)`). A cap too small to hold
  the reply's other keys and one character refuses with
  `max_output_bytes=<cap> cannot hold a page of <pointer>; raise [mcp]
  max_output_bytes` rather than lose its paging keys.

### `report_field_patch`

Changes part of one text field without sending the rest of it, so a
one-sentence fix in a field larger than a client can send whole is a call of
a few hundred bytes.

```
report_field_patch pointer=/testing/regression/comment old_text="rebuilt before the run" new_text="rebuilt after the run"
report_field_patch pointer=/testing/regression/comment old_block=h1:3 new_text="{{log:h1:5}}"
report_field_patch pointer=/testing/regression/comment old_text="n/a" new_text="none" expected_occurrences=4
```

- Parameters (required): `pointer`, `new_text` (empty deletes). Exactly one
  of `old_text` and `old_block`. Optional: `expected_occurrences` (default
  1), `template`.
- `old_text` is matched byte for byte, spaces and line ends included: read
  the lines with `report_field_read` first. `old_block` is `<host>:<n>` and
  names a block a log reference quoted, as its header line
  `<host> (log:<host>:<n>)` does, fences included; an `old_block` replaced by
  an empty `new_text` takes its line break with it.
- What is named must occur exactly `expected_occurrences` times; each
  occurrence is replaced. Otherwise the call refuses and nothing changes:
  `old_text does not occur in <pointer> (<bytes> bytes, <lines> lines)`,
  `old_text occurs <found> times in <pointer>, at lines <l1, l2, …>, not
  <expected>` (at most ten lines listed; set `expected_occurrences` to
  `<found>` to replace every one), or `<pointer> quotes no block of <host>
  entry <n>; it quotes: <h:n, …>`. An empty `old_text`, one equal to
  `new_text`, and a field that holds no text (unanswered, or not a string)
  refuse too; `report_field_write` sets those. A result over `[mcp]
  max_input_bytes` (64 MiB when that is `0`) refuses unless it is no larger
  than the stored field, and the size is checked before the result is built.
- The call is not idempotent. Retried after a lost reply, it applies again
  wherever `old_text` still occurs: replacing `foo` with `foo bar` twice gives
  `foo bar bar`. Anchor `old_text` with context the replacement removes, or
  read the field (its `size`) before retrying.
- Only `new_text` is read for log references, as `report_field_write` reads
  `value`; `old_text` and the rest of the field are taken literally, so
  quoted blocks of hosts no longer attached stay as they are. A reference
  opening or closing `new_text` gets a line of its own where the
  neighbouring text does not already end the line.
- The field must be one `report_field_write` accepts, and the patched
  document is validated the same way. Takes `if_revision`, `writer` and
  `takeover` like `report_section_write`, and the reply carries `revision`. The patched field
  is judged whole: one holding a C0 control other than tab, newline and
  carriage return is refused, even a control stored before, until a patch
  takes it out.
- Returns `{ "id", "pointer", "section", "dirty": true, "replaced",
  "at_lines", "size", "total_lines", "blocks_removed", "blocks_added" }`:
  `at_lines` is the line of the new text where each replacement starts (the
  first 100; `"at_lines_truncated": true` is added when there are more),
  `size` and `total_lines` are the whole field's, and the two block lists
  name, as `<host>:<n>`, the quoted blocks a replacement touched before and
  after it, so a block edited in place is in both.

### `report_issue_read` (read-only)

- Parameters (all optional): `issue_id` (such as `bsc#1234567`), `source`,
  `template`.
- Without `issue_id`, returns `{ "id", "revision", "issues": [{"id","title","status",
  "severity","new"}] }`, where `new` is `true` for a bug a tester filed and
  `null` otherwise; with it, `{ "id", "issue_id", "issue", "revision" }`. A single issue
  over `[mcp] max_output_bytes` has its largest text fields replaced by
  stubs, as for `report_section_read`.
- `source: "uncommitted"` reads the saved copy as `report_section_read`
  does, with the same refusals. The listing then holds the saved issues,
  each with `differs` against the loaded document's issue of that key (true
  when it has none), and adds `source` and `saved_at`; a single issue adds
  `source`, `differs` and `saved_at`, and one missing from the saved copy
  refuses. Neither form carries `revision`.

### `report_issue_write`

Replaces one **existing** issue with `value`; the set of issues cannot grow or
shrink. Validated and applied exactly like `report_section_write`. `value` is
declared as an object; a string holding a JSON object is decoded. A
tester-filed bug stays filed (`new: true`) when `value` leaves `new` out.

- Parameters (required): `issue_id`, `value`. Plus optional `if_revision`,
  `writer`, `takeover` and `template`.
- Returns `{ "id", "issue_id", "dirty": true, "revision" }`.

### `report_new_issue_write`

Files a bug found while testing, or updates one already filed. teregen keeps
such a bug as an issue with `new: true`, so it also shows in `report_issue_read`.

- Parameters (required): `issue_id` (`bsc#…`, `bnc#…`, `boo#…`, `jsc#…` or
  `ijsc#…`), `title`. Optional: `comment`, `if_revision`, `writer`, `takeover`,
  `template`.
- A new bug's id must be a bug number (no leading zero) after `bsc#`, `bnc#`
  or `boo#`, a Jira key such as `PED-1234` after `jsc#` or `ijsc#`; a
  placeholder such as `bsc#pending` or `bsc#0` is refused, naming it.
- An existing tester-filed bug gets the new `title`/`comment` and keeps its
  reproducer and status (answer those with `report_issue_write`); an empty
  `comment` clears it. A pipeline issue is refused.
- Applied to local state like `report_issue_write`; `commit` uploads it.
- Returns `{ "id", "issue_id", "dirty": true, "revision" }`.

### `report_new_issue_delete`

Removes a bug filed with `report_new_issue_write`.

- Parameters (required): `issue_id`. Plus optional `if_revision`, `writer`,
  `takeover` and `template`.
- A pipeline issue, or an id the report does not have, is refused.
- Returns `{ "id", "issue_id", "dirty": true, "revision" }`.

### `report_files` (read-only)

Lists the report directory's files — `build_checks/`, the `install_logs`
directory, `results/` and `checkers.log` — matched with the files teregen holds for the
report, by name and server directory.

- Parameters: `template` (optional).
- Returns `{ "id", "files": [{"path","name","size","server"}], "server_only":
  [{"name","dir","path","origin","size","at"}] }`, plus `"server_error"` when the
  server listing failed. `files` are the local regular files, sorted by `path`
  (report-directory-relative; subdirectories and symlinks are skipped).
  `server` is `{ "dir", "origin", "size", "at" }` for the server copy
  `report_file_read` would read for that path (`origin` is `pipeline` or
  `uploaded`; `dir` is `uploads`, `install_logs` or `build_checks`, `null` from
  a server that does not say), or `null` when it has none; sizes differ until
  `commit` uploads. `server_only` lists server files with no local copy, one per
  `dir` when several directories hold the same name. `path` is the path
  `report_file_read` reads that copy from, or `null` when no path does: a
  same-named copy in `uploads` is read in place of the `install_logs` one, and
  a copy whose `dir` is missing or is not `build_checks`, `install_logs` or
  `uploads`, or whose name is not a plain file name, cannot be read on its own.
- A gzip-packed file (`<name>.log.gz`, which `commit` and `export` write for
  a `.log` over TeReGen's 16 MiB artifact cap) carries `"encoding": "gzip"`
  in its `files` entry, its `server` object and its `server_only` entry.
- A failed server listing (not found, still generating, unreachable) never
  fails the call: the local list is returned with `server_error` set.

### `report_file_read` (read-only)

Reads one of those files as text.

- Parameters (required): `path`, relative to the report directory — either
  `checkers.log` or a file directly inside `build_checks/`, the `install_logs`
  directory or `results/`. Optional: `offset` (1-based first line, default 1),
  `limit` (maximum lines), `template`.
- Returns `{ "id", "path", "total_lines", "content" }`; a windowed read also
  carries `offset` and `returned_lines`. `content` is bounded by
  `[mcp] max_output_bytes`, and the read stops at `[mcp] max_input_bytes`
  (`0` disables the cap), cutting a line that crosses it. A capped read ends
  with a notice, and `total_lines` then counts only the lines read up to the
  cap; the size of the unread rest is unknown.
- A file whose content starts with the gzip magic is read decompressed,
  whatever its name, and the caps count decoded bytes. A gzip stream cut by
  the ranged server fetch returns what it decoded, with the same notice; one
  that ends early otherwise, a torn file, returns what it decoded with a
  notice of its own.
  `<name>.log` with no plain file is read from its packed `<name>.log.gz`;
  locally a plain file wins. On the server, where an upload never deletes the
  other name, the first directory listing either name is used, and the newer
  copy by `at` when that directory lists both.
- A file the report directory lacks is read from the server instead, and the
  result then carries `"source": "server"` (a local read has no `source` key).
  The listing decides where the file is: mtui takes the first of these server
  directories that lists the file's name.

  | Local path | Server directories, in order |
  |---|---|
  | `build_checks/<name>` | `build_checks` |
  | `<install_logs>/<name>` | `uploads`, then `install_logs` |
  | `results/<name>` | `uploads` |
  | `checkers.log` | `uploads` |

  The tester's committed copy in `uploads` wins over the pipeline's
  `install_logs` file of the same name. With `[mcp] max_input_bytes` set, mtui
  sends `Range: bytes=0-<cap>` and so fetches at most one byte past the cap,
  which makes the usual capped-read notice appear; with `0` the whole file is
  fetched. The fetch is anonymous, like the listing.
- Refuses a path that escapes the report directory (`..`, an absolute path, a
  symlink out), one outside the readable set, and a file that is neither local
  nor listed by the server. A server that lists the file but does not tag it
  with a directory (a teregen without artifact download) is refused with a
  message saying so; a report that is still generating is refused with a
  retry hint.

A result larger than `[mcp] max_output_bytes` comes back as `{ "truncated":
true, "size", "content" }`, where `content` is the capped JSON text, rather than
as clipped (invalid) JSON.

### `report_statistics_write`

`report_statistics_write(statistics={...})` merges parts of the report's
optional `statistics` section (where the validation's time and model tokens
went) into this session's copy for the template. The copy lives in memory
while the template is loaded; it is not part of the document the other tools
edit and is not saved to disk.

- **Merge:** a value written here wins over an earlier write and over
  TeReGen's copy, object by object; a list (`rounds`, `by_tool`) or `model` is
  one part. A part only TeReGen holds is kept.
- **Leniency:** a key mtui does not model is dropped alone, at its own
  pointer and whatever its depth, and the keys beside it are read. Each part
  of `time` and `tokens` is then read on its own. A
  `null` at any depth, a value that is no object where the report schema asks
  for one (a list included: it is not read by position), a part that cannot be
  read, or one that the report schema would refuse (a bad name, a
  negative duration, a timestamp that is not RFC 3339, past a 256-entry cap),
  is dropped and named in `dropped` as `{pointer, reason}`, where an item's
  pointer holds its place in the list as it was sent. A value that is no
  object where one is asked for goes alone, as does a `null`, unless an item
  needs it (a round's `kind` or `n`, a `by_tool` item's `tool`): the list then
  cannot be read. A round of `tokens` whose `counts` was one of the two keeps
  empty `counts`.
  Also dropped and named is a text
  (`harness`, a `model` name, a `by_tool` name) holding a control character
  other than tab, newline and carriage return, an invisible format character
  (a bidi control or a zero-width character, say) or a line or paragraph
  separator (U+2028, U+2029). With a `by_tool` name goes its item. A
  `rounds` or `by_tool` list whose items were all dropped is not written; one
  sent empty is. An object the schema accepts, outside a list, counts as
  nothing when it holds nothing, and the call is refused only when nothing
  fits.
- **What mtui adds:** `time.waits.session_busy`, the seconds this session's
  calls on the template queued for their locks (from `call_log`), and
  `time.host_time`, each host's logged seconds per step: `install` (prepare,
  install, set_repo), `update`, `test` (run), `cleanup` (downgrade,
  uninstall) and `reboot`. A value the client writes for the same part wins.
  The waits are the calls logged before the call that sends them: `commit`
  and `report_statistics_sync` each measure them again as they start, so a
  call's own wait is counted by the next one.
  `tokens.by_tool` is left to the client.
- **Not served:** while TeReGen's schema is not confirmed to serve the
  section (it lacks it, could not be fetched, or there is no document), the
  call is refused and nothing is stored; like the rest of the report,
  statistics that cannot be posted are not kept, and `commit` writes none of
  mtui's.
- **On upload:** `commit` writes mtui's parts into TeReGen's section; every
  other part of it, keys mtui does not model included, goes back as it came.
  A list the client wrote differently from what mtui read of TeReGen's
  replaces that list, so a key mtui does not model inside one of TeReGen's
  items is not sent back, nor is an item, a value in an item or a `model`
  name mtui left out of that list.
  A section mtui cannot read goes back unchanged without mtui's parts, and
  `commit` says so. A statistics part TeReGen refuses with a 422 is not
  stored: the document is stored with TeReGen's own section and `commit`
  names the refused pointers.

### `report_statistics_read` (read-only)

`report_statistics_read()` returns `{id, served, statistics}`: the parts mtui
reads of the section as `commit` would send it now, which is
`report_statistics_write`'s parts laid over what mtui measured, laid over
TeReGen's copy as loaded or last stored. `statistics` is null when mtui has
nothing to add and read nothing. It reads this session's state and sends no
request; a `commit` refused for schema drift sends none of it.

- **Not shown:** parts of TeReGen's section mtui does not model or cannot
  read, and a `harness`, a `model` name or a `by_tool` item (its counts too)
  holding a character `report_statistics_write` drops a text for, and,
  outside a list, an empty object; `commit` still sends them back
  as they came, unless a part the client wrote or mtui measured replaces one.
- **Waits:** `time.waits.session_busy` is the value last measured by
  `report_statistics_write`, `report_statistics_sync` or `commit`; the read
  does not measure it again.
- **Not input for a write:** pass `report_statistics_write` only the parts
  the client owns, because a written-back `waits` or `host_time` replaces
  what mtui measures later, and a list written back with a change replaces
  TeReGen's list, so the keys mtui does not model inside TeReGen's items,
  and the items, values in items and `model` names mtui left out of the
  list, none of which the reply shows, are not sent back.
- **Not served:** `served` is false, `statistics` is what mtui read of
  TeReGen's copy alone, and `not_served` says so.

### `report_statistics_sync`

`report_statistics_sync()` writes the statistics of every loaded template
whose section TeReGen serves, decided reports included, on each call
when there is something to send: what mtui measured with
`report_statistics_write`'s parts laid over it. Each is
written onto TeReGen's current copy under that copy's `ETag`, so uncommitted
document edits are not sent, and parts of the section mtui does not model go
back as TeReGen holds them; when the write was stored and answered and the
loaded copy was the current one, the next `commit` writes against the stored
copy, and the saved copy of uncommitted edits moves to its `ETag` (one an
earlier run saved only if it was made on that copy; a failed save is only
logged). After a write whose answer was lost the saved edits stay on the
older `ETag`, so if it was stored they do not restore after a restart.
`results` maps each template to
`stored`, `nothing to send` (nothing measured or written, or TeReGen's copy
already holds it, which is not written again so its `ETag` stays), or why it
was refused (schema drift, a busy
template, a section TeReGen holds that is not an object mtui can write
into, a failed write); a refused template keeps its copy. A minimal report
(`install.no_targets`) whose TeReGen copy holds no tester content is not
written either, since the write would stop TeReGen replacing it with the
full report: when there is something to send, its result is ``skipped: a
minimal report with no tester content yet, which this write would stop
TeReGen replacing with the full report; the statistics go with the next
`commit` of this report, do not commit for them alone``. Do not call `commit` to deliver them.
`not_served`
names the templates whose schema was not confirmed to serve the section, and
nothing is uploaded for them. Each template's round trip runs under its own
lock, not the session's, so calls on other templates go on meanwhile. A
cancel stops the call before its next template; a template already being
written is finished. An MCP client that cancels the call gets no reply to it,
so `"cancelled": true` with the results so far is seen only when the call
ended as the cancel landed. Refused when no report is loaded.

### `decided_at`, stamped by `approve` and `reject`

Once the backend has accepted an approval or a rejection, `approve` and
`reject` record the time as `statistics.time.timeline.decided_at`, in UTC to
the second (`2026-12-19T10:00:00Z`). A refused, failed or cancelled decision
is not stamped.

- **The latest accepted decision wins:** the stamp replaces a `decided_at`
  TeReGen's copy holds, so a rejection followed by an approval, or a second
  group's approval on OBS, leaves the later time.
- **Only this session's client value outranks it:** nothing is stamped, and
  nothing sent, once a `decided_at` was written with
  `report_statistics_write` in this session, whether `commit` or
  `report_statistics_sync` has sent it or not; the client's value stands
  until the template is reloaded. A value written in another session, or
  before a reload, is replaced like any other.
- **What is sent:** one more upload, as `report_statistics_sync` makes it:
  TeReGen's current copy with only `decided_at` set, under that copy's
  `ETag`; the other keys of its `timeline`, modelled or not, go back as they
  came. An explicit `null` on a key mtui's model omits is not sent back,
  as in every upload of the document. Uncommitted edits and statistics not
  yet sent stay in the session. Once the stamp was stored and answered on
  the copy the session holds, the saved copy of uncommitted edits moves to
  the stored copy's `ETag` and still restores after a restart (one an
  earlier run saved only if it was made on that copy; a failed save is only
  logged and prints no line); after another client's change it stays, and
  `commit` or a restore still reports the conflict.
  With `all_templates` each template is stamped after its own decision.
- **Best effort:** the decision is already posted, so the stamp never fails
  the call. A stamp that is stored prints nothing. One that is not (schema
  drift, a refused upload, a cancel that landed before the stamp started)
  prints one last line, `note: decided_at <time> was not recorded in the
  report's statistics: <cause>`, with the time to write by hand. While the
  section is not served, or when no report document is loaded, nothing is
  sent and nothing printed.
- **Given up, not recalled:** the stamp is given up after 15 seconds without
  an answer, or when a cancel lands during it, and it can fail in a way that
  does not show the upload was refused: an unexpected status, an answer that
  cannot be read, a connection error. An upload already sent may still be
  stored, so the line then reads `note: decided_at <time> may not have been
  recorded in the report's statistics: <cause>; if the next commit of this
  template is refused as changed, reload it`: if it was stored, the session
  and the saved copy of uncommitted edits still hold the older `ETag`. With
  uncommitted edits the reload needs `discard_authored`, which deletes them,
  so read them first and write them again after it: in the same session they
  are the loaded document (`source: "local"`); after a restart they do not
  restore and are read with `source: "uncommitted"`. A reload also drops
  statistics written with `report_statistics_write` and not yet sent
  (`report_statistics_sync` still sends them first, as it reads TeReGen's
  copy itself). The 15
  seconds are per template, so with `all_templates` a TeReGen that does not
  answer delays each later template's decision by that long. The save to disk
  of the uncommitted edits after a stored stamp is outside the 15 seconds and
  does not watch a cancel, so a stalling disk holds the call until it ends or,
  after a cancel over MCP, is force-aborted. An MCP client
  that cancels its own call gets no reply, so it sees neither line; the REPL
  and a job stopped with `job_cancel` do.
- **`revision`:** unchanged by the stamp, as statistics are not part of the
  document it names; the `document revision:` line `if_revision` printed
  before the post still holds.

## Published report tools

Four hand-written read-only tools read TeReGen's published copy of a report,
and its SVN mirror state, by **`rrid`**, with nothing loaded (`published_status`
also defaults to the active template's): a status table over several updates, a
second tester reviewing a colleague's report, a look before picking an update
up. They are not in the `core` profile; `[mcp] tools_allow` adds them. They
never touch the loaded templates, the active template or a host, and
send only anonymous `GET` requests to `[url] teregen_api_v2`. An `rrid` is
refused before any request unless it parses and its maintenance component is
letters, digits, `.`, `_` and `-` only; a short spelling (`S:M:…`) reads the
canonical id, which every result carries as `rrid`.

Every result also carries `"source": "published"`. When this session has the
same update loaded with report-document edits not yet uploaded by `commit`, it
adds a `note` saying the published copy does not include them (or, when the
loaded report is busy, that this is unknown); local files not yet uploaded are
not tracked. A client cancel stops the call at its next request. Each call
briefly locks the session to read its config and that flag, so a call that
holds the session exclusively (a fan-out `update`, a reload of a loaded
template, `add_host` with nothing loaded) delays it until it ends. These tools take no
registry gate. Short server strings (`id`, `kind`,
`workflow`, `generated_at`, a file's `name` and `dir`) come back as one printable line, as error text does;
section `data` and file `content` are returned as stored and may contain
control characters, exactly as `report_section_read` and `report_file_read`
return the loaded copy's.

### `published_report` (read-only)

- Parameters: `rrid` (required), `section` (optional, one of the section names
  above).
- Without `section`, returns `{ "rrid", "published": true, "id", "kind",
  "workflow", "generated_at", "sections": [{"name","size","has_unanswered"}],
  "complete", "unfilled": [...] }`, the fields as `report_sections` gives them
  (there is no `dirty`). With it, `{ "rrid", "published": true, "id", "section",
  "data" }`; a section the report lacks is refused.
- TeReGen's 404 on the document is an answer, not an error: `{ "rrid",
  "published": false, "message": "No report is published for <RRID>" }`. Every
  other outcome is an error naming its cause: still generating, committing an
  earlier upload, stale, the id rejected, a transport failure or other status,
  a body that is not a report document (or a schema version this mtui does not
  read), or a document filed under another id.

### `published_files` (read-only)

- Parameters: `rrid` (required).
- Returns `{ "rrid", "source", "count", "files": [{"name","dir","path","origin","size","at"}] }`
  in the server's order. `path` is what `published_file_read` reads the file
  from, by the table under `report_file_read`; it is null when a same-named
  copy in a preferred directory answers every such path, the `dir` is missing
  or not one of `build_checks`, `install_logs` and `uploads`, or the name is not
  a plain, printable file name. A gzip-packed file also carries
  `"encoding": "gzip"`. A failed listing is an error, never an empty list; whether
  a 404 here means no report is published is not established, so it is an
  error naming the 404.

### `published_file_read` (read-only)

- Parameters (required): `rrid`, `path` (`checkers.log`, or one plain file
  name directly under `build_checks/`, the `install_logs` directory or
  `results/`). Optional: `offset`, `limit`, as for `report_file_read`.
- Returns `{ "rrid", "source", "path", "dir", "total_lines", "content" }`, plus
  `offset` and `returned_lines` for a window. The path rules, the server
  directories, the byte caps and the decoding are `report_file_read`'s: the
  fetch asks for one byte past `[mcp] max_input_bytes` and ends a cut read with
  the same notice, and `content` is cut so the whole result fits
  `[mcp] max_output_bytes` with every other field kept. A gzip file is read
  decompressed, and a `.log` path also finds its packed `.log.gz`, as
  `report_file_read` finds it on the server.
- Only a name the server's listing holds is fetched; any other path is refused
  after the listing and before any file request. A path with `.`, `..`, an
  empty or absolute component, or outside the readable set is refused before
  any request. A file listed without a `dir` is refused with a message saying
  so.
- An empty file has `"total_lines": 0`, `"empty": true` and a `message` saying
  it is empty. Bytes are decoded as lossy UTF-8, as `report_file_read` decodes
  them.

### `published_status` (read-only)

- Parameters: `rrid` (optional; defaults to the active template's, and is
  refused with nothing loaded).
- Returns TeReGen's SVN mirror state of the report (`GET
  /reports/{id}/mirror`): `{ "rrid", "source", "available": true, "state",
  "document_etag", "job", "last_failure", "last_success", "queue_degraded" }`.
  `state` is `published`, `pending`, `failed`, `disabled` or `unknown` (also
  for a state this mtui does not know). `job` is `{id, state, created,
  finished, retries, attempts, result}` (`attempts` counts the attempts left),
  `last_failure` `{job, error, finished}`, `last_success` `{job, finished}`;
  each may be null. `result` and `error` are cut to one printable line of 300
  characters.
- This is how an MCP client follows the mirror after `commit`: the `commit`
  tool does not offer the REPL's `wait_published`/`publish_timeout`, because
  a call holds its template's lock until it returns.
- `published` describes an upload only when `document_etag` is that upload's
  ETag. With the update loaded, `loaded_etag_matches` says whether it is the
  loaded document's.
- A 404 (no report on disk, or a TeReGen without the endpoint) and a 503
  (TeReGen busy with the report) answer `{ "available": false, "message" }`.
  Any other failure is an error.

Like the report document tools, a `published_report` or `published_files`
result larger than `[mcp] max_output_bytes` comes back as `{ "truncated": true,
"size", "content" }`, keeping its `"source": "published"`.

## Background jobs

Long-running commands run as background jobs so a tool call returns promptly with
a job id you can poll. The slow host commands — `run`, `check_hosts`, `update`,
`downgrade`, `prepare`, `install`, `uninstall`, `set_repo`, `reboot`, `regenerate`,
`add_host`, `load_template` and `request_review` — accept a **`background=true`** parameter. Instead of
holding the request open for the minutes the operation takes, the call returns
immediately with the job id(s); when the command fans out across several
templates it mints **one job per template**, each independently pollable and
cancellable. A server shutdown stops every running job; see
[Shutdown](#shutdown).

`add_host` and `load_template -a` connect to a whole batch of reference hosts, and
one unreachable candidate among them can hold the call open far past any client's
patience — backgrounding is the only way to keep such a call cancellable via
`job_cancel`.

Four job-control tools manage them:

- **`job_list`** (read-only) — every job in the session and its state.
- **`job_status(job_id, wait_seconds=0)`** (read-only) — one job's state
  (`running` / `done` / `failed` / `cancelled`) and elapsed time; `wait_seconds`
  blocks for a terminal state first.
- **`job_result(job_id, wait_seconds=0)`** (read-only) — a finished job's captured
  output; it errors while the job is still running (or wait for it with
  `wait_seconds`) and surfaces the command's failure envelope if it failed.
- **`job_cancel(job_id)`** — cancel a running job. (A command already executing on
  a host may run to completion there even after cancel returns — the same caveat as
  Ctrl-C on a foreground `run`.) Two commands treat a cancel as a normal ending
  rather than a failure: `request_review --watch` stops watching (the request
  stays posted) and `regenerate` stops waiting (the server keeps building). Both
  return success, so their job ends `done`, not `cancelled`, with the reply text
  saying what was and was not finished. That covers `regenerate`'s wait only: a
  cancel while it reloads the finished report ends the job `cancelled`, as does a
  cancel while `load_template` waits for TeReGen. A cancel while `load_template`
  connects the reference hosts does so too, but the template stays loaded with
  the hosts connected by then. Any other command that returns
  success within one second of the cancel also ends `done` with its output, and
  the reply says `job <id> ended done, not cancelled`. A command that really
  fails in that second, rather than stopping on the cancel, ends `failed` with
  its error in `job_result`, also when the cancel kept it from its remaining
  templates; so does one that panics, unless releasing its locks outlasts that
  second. The reply then says `job <id> ended failed, not cancelled`. The job stays
  `running`, and counts against `max_active_jobs`, until it has stopped or is
  aborted; a second `job_cancel` in that time answers `job <id> is already
  being cancelled`.

`wait_seconds` (0-120, default 0) turns a poll loop into one held request:
`job_status` and `job_result` park until the job is terminal or the budget
lapses, then reply exactly as a plain poll would — the `running` snapshot, the
output, or a "still running" error that now points at `wait_seconds`. Keep it
under the client's own request timeout; a value above 120 is refused, not
clamped. While parked the call emits progress heartbeats if the client supplied
a `progressToken`, and a `notifications/cancelled` interrupts it. Over HTTP rmcp
additionally pings the per-request SSE stream every 15s; on a legacy connection a
client that silently disconnects instead leaves the wait to run out its budget
server-side, holding nothing, and on stateless HTTP the dropped stream ends the
wait.

A job blocked mid host-operation cannot stop at a checkpoint, so cancelling it
force-aborts the dispatch — which skips the operation's own `unlock()`. A forced
cancel therefore releases `/var/lock/mtui.lock` on the job's behalf and reports
the outcome in its reply.

What it releases is deliberately narrow: **only the locks the cancelled job's own
host group actually took**, and never a comment-marked (exclusive) hold such as a
Product Increment assignment lock or an operator's `lock -c <text>` reservation.
Locks are owned per user + PID on the wire, so a broader sweep would remove a
sibling template's — or another MCP session's — live hold on a shared refhost and
report it as released.

The reply distinguishes: which hosts are now unlocked; which are still locked and
by whom (check with `list_locks`; `unlock --force` without `-t` releases every
enabled host of its template); which release failed (check with `list_locks` and
retry `unlock -t <host>` once the host is reachable); which hosts an unfinished
`add_host` or load left with a lock possibly written, which the next `add_host`
or `unload` tries to release; which hosts the cancelled `add_host` or load
attached without a confirmed testing lock, and why (`<host>: attached without a
confirmed testing lock (<why>)`, unless the host is already named with a lock
that may still be there); and which hosts did not finish inside the release
budget, whose lock state is therefore unknown (`lock state unknown on <hosts> of
<rrid>`; the RRID alone for a template the release did not get to). Release those
one host at a time, with `unlock -T <rrid> -t <host>`: unlike the release above,
`unlock` also removes a reservation or testing lock on the hosts it acts on, and
without `-t` it acts on every enabled host of the template. A cancel with none of these
says nothing extra.

The release covers the templates the job's dispatch resolved once it held its
lock, so a job that ran on one template leaves the others alone; a job cancelled
before it got that far uses the scope recorded when it was minted. A dispatch
run with nothing loaded releases only the hosts added with `add_host`, even if a
template was loaded since. One that resolved no template at all — a
session-level command — falls back to every loaded template and the hosts added
with `add_host`, the conservative reading for a dispatch that may have run
across all of them.

After the release on a host, the `update` row that an `update` aborted during its
patch had not written yet is added to that host's [history](concepts.md), if the
patch was sent there and the host answers in time; the reply does not mention it.
Nothing else is done at the hosts. The remote command may still be running there;
where it is a package transaction, the package manager's own system-wide lock
keeps serialising it, but a `run` or `reboot` has no such second layer and the
release is purely mtui-side bookkeeping.

A *cooperative* cancel — a body that unwound at a checkpoint — is unchanged: it
ran its own unlock discipline, and the cancel does not second-guess it.

Jobs are scoped to the session (under HTTP, the caller's isolated session, so one
client never sees another's jobs). The per-session job budget
(`max_active_jobs`, `max_completed_jobs`) and the single-result size cap
(`max_output_bytes`) bound resource use so one client cannot exhaust the server or
dwarf the client's context.

### Instance ids

Each `mtui-mcp` process picks a random six-character instance id
(`[a-z2-7]`) at startup and records its start time. Every job id ends in it:
`update-3.k7f2ab`, or `update-SUSE_Maintenance_1_1-4.k7f2ab` for one job of a
fan-out. The number counts the jobs of one session. A job id therefore never
names a job of a later process, and the job tools answer an id they cannot
find in one of three ways:

- an id of another instance: `job update-3.p4ttzq belonged to another
  mtui-mcp instance p4ttzq (this is k7f2ab, started 2026-12-09T13:19:02Z);
  its outcome is unknown here, so check the hosts (list_locks,
  list_history)`. That instance may have exited or may be another
  `mtui-mcp` still running, for example one per editor; this server cannot
  tell which;
- an id this session minted whose record was dropped by `[mcp]
  max_completed_jobs`: `no such job: <id> (evicted: …)`. The session
  remembers only the newest `max_completed_jobs` evicted ids; an older one
  gets plain `no such job`;
- anything else: `no such job: <id>`, with a pointer to the instance suffix
  when the id has none.

The instance id is random, not persisted: two processes pick the same one with
probability 2^-30.

## Audit log

`mtui-mcp` executes consequential actions with nobody watching, so a configured
server keeps a durable record of what ran. Set **`[mcp] audit_log`** to a file
path; unset (the default) disables auditing and leaves behaviour byte-identical.

The sink is versioned JSONL, one object per line, opened `O_APPEND` with mode
`0600` and fsynced before the response returns — entries survive a server
restart and are never truncated. The open is `O_NOFOLLOW` and the resulting
descriptor is vetted: anything that is not a regular file owned by the serving
user is refused, so a planted symlink or FIFO cannot divert the append (or the
`0600` tightening) onto another file. `O_NOFOLLOW` covers the path's final
component only — **the sink's directory must be writable by the serving user
alone.** A same-user hardlink is allowed on purpose; it crosses no boundary.
The record is durable and append-only but **not tamper-evident**: there is no
hash chain and no HMAC, so anyone writing as the owner can rewrite history
undetected. Tamper evidence means shipping each record off-host as it lands —
see [OTLP log export](#otlp-log-export). Every record carries `principal:
null`, reserved for a future authenticated caller identity (#412): under
HTTP every client acts with the server's credentials, so records attribute
to a session, never a person, and nothing client-declared (a header, a tool
argument, an `initialize` client name) may ever populate it. An **outcome**
record carries the schema version, the arrival timestamp, the sequence
number, the session id, the transport, the reserved principal, the tool
name, the (redacted, see below) arguments, the outcome (`ok` / `error` /
`unknown-tool` / `panic`, plus `interrupted`, which only a `terminal` record
carries),
the duration, and the RRIDs and host names the call resolved to. An **`intent`** record carries the same header and the same
arguments, and nothing that only exists afterwards. A **`terminal`** record
carries no arguments at all. A call that overrode the [review hold
check](concepts.md#review-hold-check) shows `args.allow_unassigned: true` on
both its intent and its outcome record.

With no template loaded, a call that acts on a report, such as `run`, `lock` or
`put`, names the hosts added with `add_host`, and its `rrids` stay empty. A call
that addresses no template (`whoami`, the job tools) names no host. The scope is
the one the call ran under, so a call that waited for a `load_template` names
the template it then ran on.

Host names on a record are **best-effort**: they are empty when the session is
busy with an exclusive background job (a backgrounded reload of a loaded
template, or `add_host`), because a record write never waits on the work it
records; `rrids` are always recorded.

**`[mcp] audit_log_max_bytes`** (default 256 MiB) bounds the sink: the first
open that finds the file at or over the cap rotates it to `<path>.1`, shifting
`.1`…`.4` down one and discarding what was `.5`. That is usually an append, but
the start-up probe opens the sink the same way, so a server can rotate before it
answers anything. Archiving beyond `.5` is the operator's job. `0` disables rotation altogether; any other value below 4096 is
raised to it with a warning, because a cap under one record's worth rotates the
trail away.

Rotation is housekeeping and never a gate: it neither blocks the dispatch worker
nor refuses a call. Two servers may share one path, so it is serialised by an
advisory lock on the file itself — taken **without waiting**. A writer that finds
the lock held, or a filesystem that cannot take it at all (an NFS export without
`lockd` answers `ENOLCK`), appends past the cap and rotates on a later call. A
rename it cannot perform warns and keeps appending too, and that warning is not
repeated until a rotation succeeds. Two consequences worth knowing when reading
the files back: a writer that opened the sink just under the cap lands its line
in `<path>.1`, so `seq` is monotonic overall but the order *across* the boundary
file is not; and on NFS, Linux emulates `flock` with per-process POSIX locks, so
two HTTP sessions in one process do not serialise there — at worst a second
shift, never a refused call.

A tool that is **not** advertised `readOnlyHint` writes an `intent` record
before it runs — schema version, arrival timestamp, sequence number, session,
transport, reserved `principal: null` (see [Audit log](#audit-log)),
`event: "intent"`, tool, (redacted) arguments, and the `trace` correlation
when the client supplied one. The bounded vendor `tracestate` rides alongside
when it validates (1..=512 bytes, `key=value` members, at most 32; keys at
most 256 characters — tenant 241, system 14 — values at most 256); malformed
or oversized values are dropped, never stored. Nothing else, because nothing
else exists yet. Its outcome record then carries `intent: <seq>`, and its
`duration_ms` — measured from arrival, like `ts` — includes the intent record's
own write. Read-only tools skip the intent and write only the outcome record, so
a poll loop still costs one record per call.

Both fields are an untrusted correlation key only: whatever the client
sent, never an identity or an authorisation, reaching no shell and changing
no dispatch or output byte — the same call with and without them answers
identically, and the records differ only by those fields.

A backgrounded call therefore writes three records: the `intent`, a `dispatch`
record naming the started `job_ids`, and a `terminal` record when the job reaches
`done` / `failed` / `cancelled`, joinable by job id. A job the server's shutdown
stopped is `cancelled` with outcome `interrupted` — the only record kind with
that outcome — exported over OTLP at ERROR; one that finished before it was
stopped is `done` with outcome `ok`, one that failed before it is `failed` with
outcome `error`, and one a `job_cancel` was already stopping
keeps that cancel's record. The terminal record carries no
arguments and no `intent` — it joins its dispatch by `job_id`, which also
matters because a `terminal` record's `seq` is not ordered against the calls
around it in either direction: neither against its own `dispatch` record, since
a job that settles at once can be minted first, nor against a
`job_result(wait_seconds)` reply that waited for it. Join by `job_id`, never by
`seq`. The terminal record also carries no trace context: the job outlives
the call whose `_meta` supplied it.

A configured sink is probed once at start-up, before the OTLP probe: if it
cannot be opened the server refuses to start and names the path on stderr,
rather than loading quietly and failing on the first tool call.

Afterwards the sink fails in two different ways, on purpose. If the **intent**
write fails the call is **refused** and nothing ran — the guarantee the sink
exists to make. If the **outcome** write fails the work has already happened, so
the executed result is still returned with
`[audit: outcome record lost (<reason>)]` appended — as a trailing text block on
a successful reply, or to the message of an error one. Discarding a result to
report a logging failure would tell the client a refusal that never happened.
The notice is always the **last** content block, so `content[0]` stays the
verbatim payload a `--json` caller parses, and it is not counted in the record's
`response_bytes`. A failed terminal write can only warn — its dispatch already
answered.

Reading the log back: an `intent` that no later record points at means "started,
outcome not recorded" — a crash or a kill, or a lost outcome write whose client
was told in band (and which the OTLP stream may still hold).

A `put` that uploaded a `source` file adds `upload: {path, bytes, sha256}` to
its outcome record (the resolved path and a fingerprint, never the body). The
intent record already holds the requested path in `args.source`; a call that
failed on some host has no `upload`.

No tool argument carrying a credential in bulk lands verbatim. File-body
payloads (`put` `content`/`content_b64`,
`report_section_write`/`report_issue_write`/`report_field_write` `value`,
`report_new_issue_write` `title`/`comment`, `report_field_patch`
`old_text`/`new_text`) each record
`{bytes, sha256}` over the original string, so a
credentials file or SSH key uploaded via `put` stays correlatable without being
persisted. Always fingerprinted, never inline, regardless of size — the same
redaction feeds the file body, the OTLP body, and the size accounting, and no
payload key is ever an indexed OTLP attribute.

Everything else is **masked**, not trusted. Every string a client sends, at any
nesting — `run` and `comment` argv, argument names and an id that does not
parse included — runs through a token scanner that
strips the userinfo of `scheme://` URLs (and only that: every other byte of a
URL is kept, since the record is of what ran, except where a URL parser reads a
different authority, such as `https:///user:pass@host`; then all but a plain
scheme is masked up to the last `@` of that authority; where a `\`, but for
those right after the `://` of a scheme other than `file`, stands before that
`@` in an `http://`, `https://`, `ws://`, `wss://`, `ftp://` or `file://` URL,
the host after it is removed too, as a parser and a shell read different hosts
there; a URL without `//`, such as `https:user:pass@host`, is looked for only at
the start of a word that holds a `://`, or right after userinfo masked there)
and
replaces the value of a secret-named flag or key: `--password secret`,
`DB_PASSWORD=…`, `x-api-key: …`, `Authorization: Bearer …`,
`Authorization: token …` and `'{"password":"…"}'` all record `<redacted>`,
through the quoting a shell line or a JSON payload wraps them in, while
`token_bucket=50`, `max_tokens=100`, `grep token file` and `ssh -p 22 host` are
left legible. `Bearer`, `Basic` and `token` keep their place in front of the
credential they name — but only after a key that is itself a credential name,
so `Basic functionality verified` stays a sentence. Argument names that become
equal are numbered: `name`, `name (2)`.

A second mask then covers the URLs the scanner does not see: one hidden by a
terminal escape sequence, or by a control or invisible character that mtui
drops for display, and one that is not the first in its word. **It can remove
commands that ran.** It removes everything from the `://` to the last `@`
before the next whitespace, `/`, `?` or `#` that is shown, and nothing inside
an escape sequence is shown, while a shell still splits there. A `***` counts
as an `@`, so `https://x***y/` records `https://<words redacted: 1>y/`. The
scanner can take the `://` too, as with a colour code right before the URL. So
the second mask also reads on from a `***` outside what it reads from a `://`,
such as one in a path, up to the next `://` at most. It removes that `***` and
the text up to the last `@`, and the host after that too if no `@` stands right
after the `***`, but only if whitespace, `/`, `?` or `#` that is not shown
stands between the two, also where a client sent the `***`. It never writes a
plain `***@`, but how many words it removed:
`curl https://<words redacted: 4>@b` can stand for one URL or for a URL and the
commands after it. A client can bring that about on purpose, so take such a
mark as a gap in the record. With a `\` before the `@`, as above, each mask
removes the host too and writes no `@`, but nothing from the first quote, `,`,
`@`, whitespace or character on at which a shell splits; a `*` ends the host
too, but can go with it. An escape sequence in the URL or right before it, or
whitespace right before its `://`, can leave the host or part of it. A `***`
right after the `://`, with no `@` right after it, counts as such a `\` if
whitespace, `/`, `?` or `#` that is not shown stands before the last `@`, also
where a client sent it. A host named like one of these schemes stays where a
`://` follows it, or can follow it past an escape sequence, and the URL that
starts there keeps its own host, unless it has such a `\` too or an escape
sequence stands in it or right before its `://`. Only the `;` of a colour code ends no host, so of a
program named `31mx` after one, `31m` is left. Arguments joined to the host by
`${IFS}` can go with it. Escape sequences elsewhere are recorded as sent. A `"`
followed by `,`, `:`, `}` or `]` ends a URL too, as in compact JSON, unless a
dropped character breaks its `://`, or whitespace, `/`, `?` or `#` that is not
shown stands before its last `@`; a colour code has none of these. What is shown
is judged after the scanner has replaced its values and userinfo, so one that
held the start or the end of an escape sequence changes what the second mask
removes, and can leave a password in place.

The scanner keys on the name beside the value, so what it does **not** catch is
worth knowing rather than discovering: a bare secret with no key beside it; a
single-letter flag, whose meaning is per-program (`sshpass -p secret`,
`curl -u user:pass`, `psql -U user`); a value attached to one (`-pSECRET`,
`-U user%pass`); and anything passed by environment variable, stdin or a file
the tool reads. It also misses a key that is not the first in its word
(`--env=DB_PASSWORD=x`, the second key of compact JSON), one in a word that
holds a `://`, one with an escape sequence in it, and the rest of a quoted value
after a space. Nor does either mask catch the password of a URL whose `://` or
userinfo is broken by a character that is shown: a `/` after a sequence that
ended early, or a variation selector in the `://`, which is not dropped for
display; nor one whose `@` stands in or behind the value of a secret-named flag
or key inside an escape sequence, as that value is replaced first; nor one that
holds a `"` followed by `,`, `:`, `}` or `]` in a URL that is not the first in
its word and that this ends, as above. And the scanner works on whole words, so
commands in the same word go unmarked: with userinfo, which it reads up to the
last `@` of the authority (`https://h;reboot;echo@x` records `https://***@x`),
and with a redacted value (`DB_PASSWORD=x;reboot` records
`DB_PASSWORD=<redacted>`). A client can do this on purpose too, and no mark
shows it.

All file I/O runs on the blocking pool (`spawn_blocking`), so a down or slow
disk never stalls the dispatch worker or the other calls it is serving — the
one call that waits is the one whose own records are being written.

### OTLP log export

The same record can also go to an OpenTelemetry collector as OTLP/HTTP LOGS
(hand-rolled protobuf over the workspace `reqwest`/rustls stack — no
`opentelemetry-*` crates): one log record per audit event, body = the verbatim
JSONL line (already redacted and fingerprinted as above). Configuration is env-only (headers must never be CLI flags), so
there are no new TOML keys:

- `OTEL_EXPORTER_OTLP_ENDPOINT` (base URL, gains `/v1/logs`) or
  `OTEL_EXPORTER_OTLP_LOGS_ENDPOINT` (full URL, wins verbatim). Unset-or-empty
  disables export, as does an invalid endpoint or a non-`http/protobuf`
  protocol (validated only when an endpoint exists).
- `OTEL_EXPORTER_OTLP_HEADERS` / `OTEL_EXPORTER_OTLP_LOGS_HEADERS`
  (`key=value,...`, values percent-decoded; logs-specific wins).
- `OTEL_EXPORTER_OTLP_PROTOCOL` / `OTEL_EXPORTER_OTLP_LOGS_PROTOCOL`: only
  `http/protobuf` or unset.
- `OTEL_SERVICE_NAME` (default `mtui`): resource `service.name`, the
  multi-deployment join key.

Sink matrix: file-only (`audit_log` set, no endpoint), OTLP-only (endpoint set,
`audit_log` unset — the JSONL line is still built in memory and used verbatim),
both (file first in `seq` order, then OTLP), neither (auditing off, dispatch
byte-identical).

Each record carries closed `mtui.*` attributes (`tool`, `event`, `seq`,
`transport`, `session.id`, plus `outcome` when there is one, `response_bytes`
when sized, and allowlisted kwarg keys; `mtui.tool`, `mtui.template` and
`mtui.job_id` are masked as in the record) and the W3C trace ids when the client supplied a strict lowercase
55-byte `traceparent` via `_meta` (also echoed as the record's `trace` field;
`session.id` stays server-minted). A valid `tracestate` rides the verbatim
JSONL body as the record's `tracestate` field but is never an indexed
attribute. A startup probe posts one real diagnostics
record in the background as serving starts (up to 5 attempts, each bounded by
the 10 s request timeout) and latches export health; failed batches
merge into a pending `audit_gap` sent on recovery. Batching: 2048/stream cap,
512/batch, 500 ms interval, 10 s request timeout, 5 s shutdown flush, redirects
off, `[mtui] ssl_verify` TLS posture.

**Export never gates a tool call.** The health latch decides whether a record is
enqueued, nothing more: an unhealthy or full exporter logs a warning, merges the
record's `seq` into the `audit_gap` it will report on recovery, and the call
still runs and still answers. The file sink stays the durable truth, so
OTLP-only mode never refuses anything. Tracing diagnostics ride a separate
best-effort queue (drop + counter; exporter/HTTP-stack targets excluded). The
endpoint value never appears in logs, records, or errors.

### Shipping the audit log

The file sink above is the durable truth, but it is local and — as noted —
not tamper-evident. To get records off-host, into a SIEM, a log store, or any
OpenTelemetry backend, tail the JSONL file with a collector's filelog
receiver. A minimal OpenTelemetry Collector Contrib setup lives in
`dist/otel-collector.yaml.example` (tested with otelcol-contrib 0.164.0):

- **Receiver: filelog over `[mcp] audit_log`.** `include` the audit path
  (plus `<path>.1`…`<path>.5` if the rotated generations should ship too),
  `start_at: end` so a first start tails only new lines instead of
  re-shipping history, `storage: file_storage` so a restart resumes from
  its checkpoint (no re-ship, no gap), and a `json_parser` operator so
  each JSON line lands as attributes — queryable
  `tool`, `event`, `outcome`, `seq`, `transport`, `session`, `args`, …
  (the record's own field names; the full line stays in the body too) — not
  one opaque message blob. Which fields exist depends on the event: `intent`
  has no `outcome`; `terminal` has no `args` and carries `job_id`/`job_state`
  instead.
- **Rotation stays mtui's job.** The sink rotates by size-cap shift (`<path>`
  → `<path>.1`, `.1`…`.4` down one, what was `.5` discarded) under an
  advisory lock the collector never takes part in; the receiver tracks each
  file by fingerprint across the rename. Never point a `copytruncate`-style
  rotation at the sink — mtui only ever appends and renames, and an
  operator-side truncate would lose or duplicate lines. Archiving beyond `.5`
  is yours to arrange (ship-then-delete, or move aside before the next shift
  discards it).
- **Permissions: same-user sidecar.** The sink is `0600` owned by the
  serving user — created that way and re-tightened on every open, so a looser
  mode never survives the next write and no supplementary-group arrangement
  sticks. Run the collector as that same user, typically a same-user sidecar.
  Never `o+r`, never `0644`: the record names consequential actions, and
  group/other write must stay off regardless, since the sink vetting refuses
  anything not owned by the serving user and a writable-by-others directory
  already voids the symlink/FIFO guarantee above.
- **Sensitivity: the file names consequential things.** Every `call` and
  `dispatch` record carries the tool name, the outcome, the RRIDs and
  best-effort host names the call resolved to, and the redacted arguments
  (secrets masked, file bodies fingerprinted as `{bytes, sha256}` — see
  above). An `intent` record carries the same header and arguments but no
  outcome; a `terminal` record carries no arguments, only the tool, session,
  transport, duration, RRIDs and host names, the job id, its terminal state,
  and the outcome. Anyone who can read the
  shipped stream learns which hosts were acted on and how the calls ended.
  The example's `debug` exporter prints each shipped record — redacted
  arguments and host names included — to the collector's stdout, so keep
  that output (journals, container logs) to the same audience. Treat the
  collector endpoint, its storage, and its headers/tokens with the same
  care as the hosts themselves.
- **Correlation: the `trace` field joins caller spans — when populated.**
  A line without `trace` still ships, so never filter on its presence;
  records name a session, never a person. See [Audit log](#audit-log) for
  the field rules.

## Cancelling a foreground call

A client that sends an explicit `notifications/cancelled` for an in-flight
foreground tool call drops the dispatch and releases the `CommandLock` it was
holding — a follow-up call on the same RRID is not left queued behind it. What
happens next depends on whether the call could be holding a **host** operation
lock. A server shutdown cancels every call in flight the same way, but leaves
the lock release to its own teardown; see [Shutdown](#shutdown).

A `report_*` tool, a transfer tool (`get`/`put`) or a parked
`job_status`/`job_result` wait never dispatches through the engine, so it cannot
hold `/var/lock/mtui.lock`: the cancel drops the dispatch immediately and the
tool call resolves to an error rather than a fabricated success.

A synthesised command tool (`run`, `update`, `install`, …) can be mid
host-operation when the cancel arrives, and dropping it outright would strand
that lock exactly as an unhandled `job_cancel` would. It instead runs the same
two-stage sequence `job_cancel` uses: the dispatch's own cancellation token is
signalled first, giving it a short grace period to unwind at a checkpoint (a
body that does — for example one already watching the session's cancel
token — returns its **own** verdict, success or failure, not a synthetic
cancellation error). Only if the grace elapses is the dispatch force-aborted;
the abort then best-effort releases `/var/lock/mtui.lock` on every host the
call's own group actually took (never a comment-marked reservation) and the
error text names what it unlocked, what is still locked and by whom, and
what could not be reached inside the release budget.

On **stateless HTTP** (`2026-07-28`) there is no `notifications/cancelled`:
the client cancels by dropping the response stream, and the dropped stream
cancels the call through the same two-stage sequence. A client or proxy that
closes the stream on its own timeout therefore cancels a long foreground call;
run long work with `background=true` and poll it with the `job_*` tools.

**Over stdio and a legacy HTTP connection this only helps a client that sends
the notification.** There is no per-request connection to drop — a
client that simply stops waiting (e.g. because it hit its own timeout) sends
nothing, and the server has no way to learn the caller gave up. In that case
the lock is still released, just on the ordinary schedule: the `connect_timeout`
budget and the shared backup-retry budget bound how long that takes
rather than leaving it unbounded. Backgrounding a slow command
(`background=true`, see above) plus `job_cancel` remains the reliable way to
recover a stuck call regardless of transport.

## Long-running calls: progress heartbeats

Many commands legitimately take minutes (a `run` against a slow refhost, an
`update`, a `checkout`). To keep MCP clients from timing out, `mtui-mcp`
emits `notifications/progress` while a slow tool runs — for both synthesised
command tools and the hand-written tools — provided the client supplied a
`progressToken` on the request. Spec-compliant clients (Claude Desktop, opencode,
the MCP Inspector, Cursor, …) reset their read deadline on each frame, so a
ten-minute command still returns cleanly. Clients that ignore progress
notifications should raise their own per-server read timeout instead. The
job-control tools emit them only while parked on `wait_seconds`.

## Connecting a client

`mtui-mcp` speaks standard MCP framing. A stdio client spawns the binary as a
subprocess; an HTTP client connects to `http://HOST:PORT/mcp`.

Claude Desktop (stdio) — in `claude_desktop_config.json`:

```json
{
  "mcpServers": {
    "mtui": { "command": "mtui-mcp", "args": ["--transport", "stdio"] }
  }
}
```

opencode (remote HTTP) — start `mtui-mcp --transport http --port 8765`, then in
`opencode.json`:

```json
{
  "mcp": {
    "mtui": { "type": "remote", "url": "http://127.0.0.1:8765/mcp", "enabled": true }
  }
}
```

opencode also accepts `"type": "local"` with `"command": ["mtui-mcp",
"--transport", "stdio"]` to spawn it per-session instead.

Which revision a client speaks decides how it reaches its session. A client that
negotiates `2026-07-28` over HTTP must call `session_open` first; one that still
opens with `initialize` gets the connection's session and may ignore `session_*`
entirely. By their own documentation Claude Code, opencode (`protocol: auto`) and
GitHub Copilot CLI default to the modern revision, Claude Code opts out with
`MCP_PROTOCOL_NEGOTIATION=legacy`, and OpenAI Codex and clients built on the
rmcp or TypeScript SDK defaults use `initialize`; this has not been checked
against those clients. See [Session handles](#session-handles).
