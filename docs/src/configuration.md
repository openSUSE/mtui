# Configuration

mtui is configured with a **sectioned TOML** file. All configuration is optional:
with no file present, mtui runs on built-in defaults.

## File resolution

The config file is resolved in this order:

1. **`--config <file>`** — an explicit path. Short-circuits the search.
2. **`$MTUI_CONF`** — an explicit path in the environment. Short-circuits the
   search.
3. Otherwise the default pair is merged, **lowest precedence first**:
   - `/etc/mtui.toml` (system-wide)
   - `~/.mtui.toml` (home dotfile)
   - `$XDG_CONFIG_HOME/mtui/mtui.toml` (per-user XDG; falls back to
     `~/.config/mtui/mtui.toml`). On macOS the per-user file is
     `~/Library/Application Support/mtui/mtui.toml` and `$XDG_CONFIG_HOME` is
     not consulted.

   When several of these exist they are merged: an option set in a
   higher-precedence file overrides the same option in a lower one. The per-user
   XDG file therefore wins over `/etc` on shared keys.

**Command-line flags** are the highest-precedence layer, applied on top of every
file: `-t/--template-dir`, `-w/--connection-timeout`, `--reboot-timeout`
and `--reboot-retries` (both `mtui` only), `-g/--gitea-token` and `--ssl-verify`.

Loading is **lenient** and never hard-fails:

- A missing file is skipped silently, including a mistyped `--config` path or
  `$MTUI_CONF`.
- A file that fails to parse as TOML, or holds a value of the wrong type, is
  logged at `ERROR` and skipped **whole**; its options take their defaults.
- A value check — a zero where a positive number is required, an invalid
  `install_logs` — rejects only that key, logs it at `ERROR`, and keeps the rest
  of the file. A relative `put_dirs` entry is dropped on its own, with an error.
- A key or table that no option reads (a typo, a key under the wrong table, a
  key a release removed) is ignored, and named — file, table and key, never its
  value — in a `WARN` line at start-up and in a `note:` line at the top of
  `config show`, for example `unknown key [mtui] tempdir in
  ~/.config/mtui/mtui.toml; ignored`. An unknown table is named once, as
  `unknown table [svn] in …`. At most 20 keys are named per file; the rest are
  counted. The rest of the file still loads.

mtui does not read the INI `~/.mtuirc` of the releases before 26.0. When that
file exists, neither `--config` nor `$MTUI_CONF` is given and no TOML file was
loaded, mtui says once, at `WARN` and at the top of `config show`, that it is
not read and names the per-user TOML path to move its settings to. It never
reads, renames or changes the file.

Over MCP, `config_show` shows a path under your home directory as `~/…`.

`~` is expanded to your home directory in path-valued options, except in the
CA-bundle path of `ssl_verify`.

The data directory (`$XDG_DATA_HOME/mtui`, or `~/Library/Application
Support/mtui` on macOS) holds the REPL `history`, the cached
`teregen-token.json` and the kept command logs in `command_logs/`.

## Inspecting and changing config at runtime

The `config` command shows the resolved configuration and can set individual
options for the running session:

```
config show                 # print all resolved options
config show connection_timeout
config set max_parallel 8
```

`config` addresses options by flattened attribute names — `session_user`,
`refhosts_*`, `openqa_instance*`, `target_tempdir`, `lock_*`, `slack_*`, and so
on — rather than by `[section]` key. `config show` lists 49 attributes and
omits `keep_command_logs`, `max_oqa_parallel`, `probe_timeout`,
`[composer] products`, the `[mcp]` table and the `[obs]` table.
`template_dir`, `install_logs`, `refhosts_path`, `target_tempdir`,
`target_protected_packages`, `target_required_packages`,
`target_min_root_free`, `lint_accepted_gap_arches` and `lock_lease_age` can be
shown but not `set`.

Secret options are never echoed: `config show`/`config set` print `<set>` for a
configured secret (`gitea_token` and `slack_token`) instead of its value. Over MCP,
`config show` additionally refuses the bulk dump and operator-local values;
see [MCP server](mcp.md#config_show-filtering).

## Options

Defaults below are the built-in values.

### `[mtui]`

| Key | Type | Default | Meaning |
|-----|------|---------|---------|
| `template_dir` | path | `$TEMPLATE_DIR` or `.` | Directory holding each loaded report's working directory (install logs, result files). |
| `user` | string | current login user | User attributed to this session (locks, logs). |
| `install_logs` | relative dir name | `install_logs` | Sub-directory (single relative name, no separators) where install logs are written per update. |
| `ssl_verify` | bool / string | `true` | TLS verification for outbound HTTP: a boolean, a boolean spelling (`yes`/`no`/`on`/`off`/…), or a path to a custom CA bundle. |
| `keep_command_logs` | bool | `true` | Keep each command and its output in `command_logs/<RRID>.jsonl` under the data directory; `false` keeps the logs in memory only, so they end with the session. It must be the TOML boolean `false`: a bad value such as `"false"`, or a file that fails to parse, is logged at ERROR and leaves the logs kept on disk. |

### `[connection]`

| Key | Type | Default | Meaning |
|-----|------|---------|---------|
| `connection_timeout` | seconds (>0) | `300` | SSH per-command no-output timeout. The SSH link is kept alive, so this window, not a transport idle limit, decides when a quiet command is aborted. Does not bound the connect handshake — see `connect_timeout`. |
| `connect_timeout` | seconds (>0) | `60` | SSH connect handshake budget (TCP connect, banner, and auth). Also bounds each SFTP request (lock/history file operations), which otherwise defaults to a fixed 10s. Raise it for a host with a genuinely slow banner or link (e.g. a loaded s390x LPAR, a jump-path host, or a WAN/VPN refhost); a host slower than this to respond is dropped from a batch with a warning instead of eventually connecting. |
| `reboot_timeout` | seconds (>0) | `10` | Backoff base for reconnecting after a reboot (`prepare`/`reboot`/`update`). Sleeps grow as `2*(reboot_timeout + 5*count)` across attempts. |
| `reboot_retries` | int (>0) | `10` | Number of post-reboot reconnect attempts beyond the first. With the defaults this gives a rebooting host up to ~12.7 minutes to come back. With `reboot_poll_interval` set it no longer counts attempts; it only sizes the total wait, so the number of dials is that wait divided by the interval. |
| `reboot_poll_interval` | seconds (>=0) | `0` | When set, start a redial of a rebooted host every N seconds after the initial `reboot_timeout` sleep instead of the growing backoff. Each attempt's TCP connect is bounded by `min(N, connect_timeout)`, and the total wait never exceeds the backoff's (`reboot_timeout` plus the `reboot_retries` backoff sleeps). `0` keeps the backoff. Use 3 or more: a smaller value hammers the sshd of a booting host. |
| `max_parallel` | int (>0) | `50` | Max hosts to fan out to concurrently (SSH/SFTP/lock/connect batches). |
| `max_oqa_parallel` | int (>0) | `8` | Max concurrent openQA/QAM HTTP requests in the overview search (kept low to be polite to shared hosts). |
| `probe_timeout` | seconds (>0) | `30` | Wall-clock budget for one whole `list_refhosts --free` probe, and for one `unlock --expired` sweep. Hosts not read by then are reported `unknown` (counted as unreachable in `--summary`; `not checked` by the sweep), and the output says how many. Each host gets one connect attempt, with a budget of `connect_timeout` but at most 10 s. |
| `ssh_strict_host_key_checking` | string | `auto_add` | SSH host-key checking policy: `auto_add`, `warn` or `reject`. An unknown value falls back to `auto_add` with a warning. |

> **SSH is pubkey-only by design.** mtui authenticates from the SSH agent, the
> `IdentityFile` entries of `~/.ssh/config` or `~/.ssh/id_*`; there is no
> password auth.

> `reboot_timeout`/`reboot_retries`/`reboot_poll_interval` only apply to the post-reboot reconnect
> budget. A dead SSH link mid-`run`/`shell`, or the `sftp` pre-op check, still
> fails on the first probe — those are not recovering from a reboot.

### `[refhosts]`

| Key | Type | Default | Meaning |
|-----|------|---------|---------|
| `resolvers` | string | `https,path` | Comma-separated ordered list of refhosts resolvers. |
| `https_uri` | URL | `https://qam.suse.de/refhosts/refhosts.yml` | HTTPS URI of the refhosts database. |
| `https_expiration` | seconds (>0) | `43200` (12h) | Age before a cached HTTPS fetch is considered stale. |
| `path` | path | `~/.local/share/refdb/refhosts.yml` | Local filesystem refhosts database (also used as the HTTPS resolver's on-disk mirror; shared with the refdb tooling). |

### `[url]`

| Key | Type | Default | Meaning |
|-----|------|---------|---------|
| `bugzilla` | URL | `https://bugzilla.suse.com` | Bugzilla base URL. |
| `testreports` | URL | `https://qam.suse.de/testreports` | Testreports base URL. |
| `fancy_reports` | URL | `https://qam.suse.de/reports` | "Fancy" reports base URL. |

### `[target]`

| Key | Type | Default | Meaning |
|-----|------|---------|---------|
| `tempdir` | path | `/tmp` | Remote scratch directory on target hosts, and where `put` publishes uploads (see [Remote uploads](#remote-uploads)). |
| `protected_packages` | array of strings | `[]` | Package names the [removal guard](concepts.md#removal-guard) protects on top of its built-in list. Matched by exact name, with no glob or `grub2-*`-style family matching: list each kernel flavour or service package by its full name. Each entry is trimmed; an empty or non-string entry, or one with a character rpm does not allow in a package name, is dropped with an error and the rest are kept. A value that is not an array, or an array with no valid name, is ignored with an error and the list from a lower-precedence file stays; an explicit `[]` clears it. It only adds names: the built-in list always applies. Like every list option, a later file's list replaces an earlier file's rather than adding to it. `config show` prints it as `target_protected_packages`. |
| `required_packages` | array of strings | `[]` | Package names `check_hosts` requires on every host on top of its core set (`rpm`, `zypper`, `glibc`, `systemd` except on SLE 11, `bash`) and one kernel flavour; a missing one makes `packages` fail. For the site's own provisioning: a monitoring agent, a CA bundle, a test-tools package. Matched by exact name and read like `protected_packages`: a bad entry is dropped with an error, a value that is not an array or holds no valid name is ignored, `[]` clears it. `config show` prints it as `target_required_packages`. |
| `min_root_free` | integer (MiB) | `1024` | Free space on `/`, in MiB, below which `check_hosts` fails a host's `root_space` check; `0` never fails it. `config show` prints it as `target_min_root_free`. |

### `[qem_dashboard]`

| Key | Type | Default | Meaning |
|-----|------|---------|---------|
| `api` | URL | `https://dashboard.qam.suse.de/api` | QEM Dashboard API base URL. |

### `[teregen]`

| Key | Type | Default | Meaning |
|-----|------|---------|---------|
| `api` | URL | `https://qam.suse.de/api/v1` | TeReGen report/queue API base URL. |
| `api_v2` | URL | `https://qam.suse.de/api/v2` | TeReGen v2 API base URL: reading **and writing** report documents, `teregen_login`/`whoami`, `checkout`, `regenerate` and the MCP document tools. |

### `[openqa]`

| Key | Type | Default | Meaning |
|-----|------|---------|---------|
| `openqa` | URL | `https://openqa.suse.de` | openQA instance URL. |
| `baremetal` | URL | `http://openqa.qam.suse.cz` | Baremetal openQA instance URL. |

openQA API credentials (`key`/`secret`, used to sign requests with
`X-API-Hash`) are **not** part of `mtui.toml`. mtui delegates their discovery
to the `ruoqa` client, which resolves them in this order:

1. **`$OPENQA_API_KEY`/`$OPENQA_API_SECRET`**, honoured as a pair — setting
   only one is a configuration error. When both are set they are used for
   every instance, ahead of `client.conf`.
2. The openQA project's own `client.conf` — an INI file with one
   `[host[:port]]` section per instance — found via a **tiered**, non-merging
   search: `$OPENQA_CONFIG` (when set), else the user config directory
   (`$XDG_CONFIG_HOME/openqa`, or `~/.config/openqa` when `$XDG_CONFIG_HOME`
   is unset), else `/etc/openqa` and `/usr/etc/openqa`. **The first tier that
   yields any file wins outright; later tiers are not read at all** — a
   `~/.config/openqa/client.conf` does not merge with sections that exist
   only in `/etc/openqa/client.conf`; it replaces it. Within the winning
   tier, each directory contributes its `client.conf` (if present) followed
   by its sorted `client.conf.d/*.conf` drop-ins, later files overriding
   earlier keys.

An instance with no matching section (or no `client.conf` at all, and no
`$OPENQA_API_KEY`/`$OPENQA_API_SECRET` pair) is queried unauthenticated, which
openQA permits for GET requests.

### `[gitea]`

| Key | Type | Default | Meaning |
|-----|------|---------|---------|
| `token` | string (**secret**) | *(empty)* | API token for the Gitea PR review workflow. The Gitea connector refuses to build without it. Masked as `<set>` in `config` output; sent only in an `Authorization` header, never logged. |
| `url` | URL | `https://src.suse.de` | Trusted Gitea origin the `token` may be sent to. A PR API URL comes from checked-out metadata (which is not fully trusted), so the token is attached **only** to requests whose origin (scheme/host/port) matches this value, over `https`, with no embedded userinfo. Point it at another instance (e.g. `https://src.opensuse.org`) to use that one. A metadata URL on any other origin is refused before the token is sent. |
| `pulls_repo` | `owner/repo` | *(empty)* | The repository on `url` whose open pull requests `updates --live` lists to find the ones TeReGen's testing list does not contain. Empty: that list is not read, and `--live` says so. A value that is not `owner/repo` is logged at ERROR and ignored. Read with the `token`, only from `url`. |
| `kernel_pulls_repo` | `owner/repo` | *(empty)* | A second repository on `url`, the kernel queue (`products/SLFO_Kernel`), whose open pull requests `updates --live` lists the same way, as a second untracked list with its own line. Empty: it is not read, and the text listing does not mention it. Validated and read like `pulls_repo`. |

### `[composer]`

Where `review_state --route` reads which products an SLFO codestream feeds.

| Key | Type | Default | Meaning |
|-----|------|---------|---------|
| `products` | table: codestream → list of `owner/repo#branch` | `"1.1" = ["products/SL-Micro#6.1"]`, `"1.2" = ["products/SLES#16.0", "products/SL-Micro#6.2"]`, `"1.3" = ["products/SLES#16.1"]` | For each SLFO codestream, the product repository branches on `[gitea] url` whose product-composer files (`000package-groups/groups.yml`, `000productcompose/default.productcompose`, `PackageHub/PackageHub.productcompose`, `000productcompose/unsorted.yml`) say where its binaries ship. A codestream absent from the table (`1.0` in the default), or mapped to `[]`, has no data: its route is `n/a`. The mapping changes with product releases. Quote the codestream: an unquoted `1.2` is the dotted key `1`.`2` in TOML, which is not this table. A table set here replaces the default whole, so list every codestream you need. A table holding an entry that is not `owner/repo#branch`, a branch or codestream key that is not a run of `[A-Za-z0-9._-]` or that starts with `.`, or a value that is not a table of string lists is logged at ERROR and this key alone falls back; the rest of the file is kept. Read with `[gitea] token`, only from `[gitea] url`. `config show` does not list it. |

```toml
[composer.products]
"1.2" = ["products/SLES#16.0", "products/SL-Micro#6.2"]
"1.3" = ["products/SLES#16.1"]
```

### `[slack]`

The Slack review-request integration behind the `request_review` command.

**Off by default.** Posting into a chat workspace is an outward-facing side
effect, so it never happens implicitly: `enabled` must be `true` *and* both
`token` and `channel` must be set. An mtui with no `[slack]` section never
contacts Slack, and `request_review` refuses with the reason.

**Enabling it also gates `approve`.** Once `enabled = true`, an update can only
be approved after its Slack review request has been acknowledged. `approve`
refuses unless all three hold:

1. `request_review` recorded a marker for the update (and committed it, so a
   reviewer approving from a different checkout sees it);
2. the marked Slack message still names that RRID — a marker copied between
   templates cannot launder an approval;
3. somebody other than the bot left an approving reaction (👍, ✅; skin tone
   ignored).

If Slack cannot be read, `approve` fails closed — an unreadable review request
is not an approved one. There is deliberately **no per-command bypass flag**: a
gate with one is not a gate. Turning it off is a config change
(`config set slack_enabled false`), which is explicit and auditable. `reject` is
never gated — blocking it would strand an update a reviewer wants stopped.

| Key | Type | Default | Meaning |
|-----|------|---------|---------|
| `enabled` | bool | `false` | Whether the integration is available at all. Set `true` to opt in; leaving it unset (or `false`) makes `request_review` refuse up front, which is how a site that does not use Slack — or wants the feature switched off despite credentials being present — runs mtui. |
| `token` | string (**secret**) | *(empty)* | Slack bot token. Required scopes: `chat:write`, `reactions:read`, `channels:history`. Masked as `<set>` in `config` output; sent only in an `Authorization` header, never logged. |
| `channel` | string | *(empty)* | Channel review requests are posted to — an ID (`C0123456789`) or a `#name`. Overridable per call with `request_review --channel`. |
| `api_url` | URL | `https://slack.com/api` | Slack API base the `token` may be sent to. Refused unless it is `https` (or `http` to loopback, which is what makes the test suite's mock server possible) and carries no userinfo. |
| `poll_interval` | int (seconds) | `120` | How often `request_review --watch` polls for reactions. Jittered by ±15% so several mtui instances watching the same channel do not synchronise. Slack's tier-3 methods allow roughly 50 requests/minute. |
| `watch_timeout` | int (seconds) | `3600` | How long `request_review --watch` runs before giving up. |

Example:

```toml
[slack]
enabled = true
token = "xoxb-…"
channel = "#qam-review"
```

### `[report]`

What the report document must hold before `approve` posts.

| Key | Type | Default | Meaning |
|-----|------|---------|---------|
| `approve_check` | bool | `false` | When `true`, `approve` refuses while TeReGen's copy of the report document has a `report_check` error (such as `unanswered`, `missing-section`, `contradiction` or `control-character`; the list is not exhaustive, any error refuses), naming the findings; a maintenance or SLFO copy without `review` is a `missing-section` under any workflow. It runs on the document the verdict gate already reads, on OBS and Gitea alike, so it costs no extra request; warnings never refuse, and `reject` is unchanged. Like the verdict gate it does not apply to a Product Increment. `missing-section` follows the loaded template's workflow, set at load (auto for `load_template -a`, switched to manual when the QEM Dashboard has no install results; kernel for `-k`) and changed with `set_workflow`, which the refusal names for a missing `testing` section: the same server copy can pass under one workflow and be refused under another. A copy without `review` is refused under any workflow, and the refusal says to regenerate the document or report it to TeReGen, since `commit` cannot add the section. `approve --override <reason>` approves such a copy anyway: it reads TeReGen's copy once more and, only when the content check is what refuses, appends `approve --override [via mcp ]by <user> on <UTC time>: approving over <n> report_check errors (<code> <pointer>, ...): <reason>`, naming the session user (`via mcp` from an MCP session, whose user is configuration, not an authenticated person), to the loaded document's top `comment` and commits it as `commit` does (artifacts included), then posts the approval with the content check off but the verdict still required to be `PASSED`; the line names the errors of the loaded document it uploads; a failed record, or a cancel after it, posts nothing, and a post that fails after it leaves the line. A re-run appends the line again only when the user, the surface, the reason or the errors changed, not for its time; otherwise it prints `approve_check override already recorded: <stored line>` and, when TeReGen still holds the loaded copy (a read conditional on the loaded ETag answers `304`) and the report directory holds no artifact, uploads nothing; otherwise it uploads the copy and every artifact again, as `commit` does, and approves only once all are stored, so a re-run after a failed artifact upload retries it. A recorded override (new or already stored) applies only to the report representation TeReGen named with one strong ETag: the one the record's upload returned, or the one that confirmed the stored line. The verdict gate's read must carry the same tag. If the report changed, even by an edit unrelated to the findings, or either tag is missing, weak or otherwise unusable, no approval is posted; reload the template and review the report before approving again. The recorded line can stay on the report when the approval is refused. This compares against that one read only: it is not atomic with the post to OBS or Gitea. When the content check is not what refuses, nothing is recorded and the check runs as usual; an approval without a recorded override needs no ETag. `--override` is refused while this key is off, with a reason of fewer than 10 non-space characters or over 500 characters, or one holding `{{log:`, and on a Product Increment. |
| `approve_override_mcp` | bool | `false` | When `true`, an MCP session may pass `approve`'s `override`. Off, an MCP `override` is refused before anything is sent, naming this key, so a client cannot approve over the content check unattended unless the operator opted in. The REPL's `--override` does not read it. |
| `artifact_put_host_mcp` | bool | `false` | When `true`, an MCP session may give `report_artifact_put` a `host` and `path`, publishing that reference host's file (read as the SSH user, often root) at a TeReGen URL anyone can read without credentials; the read is also capped by `[mcp] max_input_bytes`. Off, an MCP `host`/`path` source is refused before anything is read, naming this key; `content` is still allowed, so a client with `run` (in the `core` and `full` profiles) or `get` can still read a text file from a host with `run cat` or `get` and publish it as `content`: the key does not stop that. The REPL does not read it. |

### `[lint]`

What `report_check` accepts as a stated gap.

| Key | Type | Default | Meaning |
|-----|------|---------|---------|
| `accepted_gap_arches` | array of strings | `[]` | Architectures, such as `["ppc64le", "s390x"]`, whose test-platform slots `report_check` reports as a `slot-gap-accepted` note instead of a `slot-owed` warning when no install check row and no `Not on host:` line covers them and no install check row names a reference host on the architecture. A note never counts as a warning or an error. Each entry is trimmed and lower-cased, and matched ignoring case; an empty or non-string entry, or one with a character other than a letter, a digit or `_`, is dropped with an error and the rest are kept. A value that is not an array, or an array with no valid entry, is ignored with an error and the list from a lower-precedence file stays; an explicit `[]` clears it. `config show` prints it as `lint_accepted_gap_arches`. It does not affect `arch-not-in-template`, which judges an architecture no test platform lists. |

### `[lock]`

Remote-lock behaviour on target hosts, so concurrent testers can share a fleet.

| Key | Type | Default | Meaning |
|-----|------|---------|---------|
| `reap_stale` | bool | `true` | On connect, and while `wait` queues for a busy lock, force-remove a pre-existing operation lock older than `stale_age`, whoever took it, unless its lease is live. With leasing on (`lease_age` not `0`), an expired lease of another mtui process of your user is removed whatever its age. See [Leases](concepts.md#leases). |
| `stale_age` | seconds | `86400` | Age beyond which an operation lock is stale and reapable. `0` disables reaping by age. |
| `pool_reap_stale` | bool | `true` | On a pool claim attempt, force-remove a pre-existing pool claim older than `pool_stale_age`, whoever took it, unless its lease is live. With leasing on (`lease_age` not `0`), an expired lease of another mtui process of your user is removed whatever its age. When `false`, this mtui removes no claim by itself: one orphaned by a killed mtui stays until your user claims the host for the same RRID again, someone unlocks it, the host reboots, or another mtui with this setting on reaps it. See [Leases](concepts.md#leases). |
| `pool_stale_age` | seconds | `86400` | Age beyond which a pool claim is stale and reapable. `0` disables pool-claim reaping by age. |
| `pi_autolock` | bool | `true` | When testing a Product Increment (PI), lock each refhost as it connects while the report is loaded, released on unload/quit. |
| `wait` | seconds | `0` | Queueing budget for pool arbitration: `0` fails fast on a busy host. It also applies when an operation-lock create loses a race to another tester; a host already held by someone else when `install`/`update` probe it is refused at once. |
| `wait_poll` | seconds (>0) | `15` | Poll interval while waiting for a busy lock to free. |
| `lease_age` | seconds | `900` | Lease on the operation locks and pool claims this process writes: renewed every fifth of it by a `touch` on the host, and expired once the lockfile has gone unrenewed for longer, by the host's clock. `0` turns leasing off: this process writes unleased lines, and still honours other processes' leases at the default 900 s length; it never reaps a lease early. `1`–`59` read as `60`. The reader's value judges every leased line, so all of one user's mtui processes should share it. Renewal never changes the line's timestamp, so a release without leasing still reaps a leased line once that timestamp is past its `stale_age` / `pool_stale_age`, however recently it was renewed: the lease protects a hold only from releases that read leases. See [Concepts](concepts.md#leases). |

### `[mcp]`

`mtui-mcp` server behaviour. See [MCP server](mcp.md).

| Key | Type | Default | Meaning |
|-----|------|---------|---------|
| `max_output_bytes` | bytes | `100000` | Upper bound on a single tool result (truncated at the tail with a notice). `0` disables the cap. |
| `max_input_bytes` | bytes | `10000000` | Per-host source cap on data a tool reads before returning it (testreport reads, `get` downloads; `put` payloads above it are refused). `0` disables. |
| `max_request_bytes` | bytes | `10000000` | Upper bound on an inbound HTTP request body under `--transport http` (oversized requests are rejected with `413` before rmcp buffers them). Also sets rmcp's own request-body ceiling (default 4 MB), so a single knob governs both gates. `0` disables mtui's limit entirely, dropping even axum's implicit 2 MB floor, and raises rmcp's gate to unlimited. |
| `max_active_jobs` | int | `16` | Ceiling on concurrent background jobs per session. `0` disables. |
| `max_completed_jobs` | int | `128` | Ceiling on retained terminal job records per session (FIFO eviction). `0` disables. |
| `session_cap` | int (>0) | `32` | Ceiling on concurrent sessions under `--transport http`: legacy connections and the handle sessions of `session_open` alike. |
| `session_idle_timeout` | seconds (>0) | `14400` | Inactivity before an idle http session, of either kind, is swept; every call that resolves to it restarts the clock. Also pins rmcp's streamable-HTTP keep-alive (rmcp's own default is 300 s), so the transport never tears a quiet session down before this sweeper would. |
| `sweep_parallel` | int (>0) | `4` | Max stale sessions the idle sweeper tears down concurrently per cycle. |
| `shutdown_timeout` | seconds (1–45) | `8` | Budget for a server shutdown (stdin EOF, `SIGINT`, `SIGTERM`, `SIGHUP`): running jobs and calls get one second (a quarter of the budget, if less) to stop and are then aborted; the rest releases pool claims and operation locks and disconnects the hosts. Keep it below the stop grace of whatever supervises the server (podman and docker wait 10 s). `0` uses the default; values above 45 are lowered to it. |
| `profile` | string | `full` | Tool-surface profile: `full` (every synthesised tool) or `core` (curated everyday subset). Unknown → `full` with a warning. Agent clients should prefer `core` (56 vs 90 tools on every request); see [MCP server](mcp.md). |
| `tools_allow` | array of strings | *(empty)* | Extra tool names to keep on top of the profile. |
| `tools_deny` | array of strings | *(empty)* | Tool names to remove regardless of profile/allow (deny wins last). E.g. `["updates", "openqa_overview"]` for a workflow that never lists the queue or polls openQA. |
| `audit_log` | path | *(unset)* | Durable audit sink for tool calls (versioned JSONL, `0600`): one or two records per call — an `intent` before and an outcome after for a tool without `readOnlyHint`, an outcome alone for a read-only one — plus a terminal record per background job. Unset disables auditing. A path that cannot be opened refuses to start the server; afterwards a failed pre-dispatch `intent` write refuses the call (nothing ran), while a failed outcome write returns the result with an in-band notice. See [MCP server](mcp.md#audit-log). |
| `audit_log_max_bytes` | bytes | `268435456` | Size at which `audit_log` rotates to `<path>.1`, keeping five generations (`.1`…`.5`); the oldest is discarded, so archiving beyond it is yours to arrange. Rotation never blocks the dispatch worker and never refuses a call: it takes the file's advisory lock without waiting, and a lock it cannot take or a rename it cannot perform warns once and keeps appending past the cap. `0` disables rotation entirely; any other value below `4096` is raised to it with a warning. |
| `put_dirs` | array of paths | *(empty)* | Opt-in allowlist for the MCP `put` tool's `source` argument: absolute directories on the `mtui-mcp` host whose files `put` may upload without the bytes passing through the call (a leading `~` is expanded; an empty or relative entry is dropped with an error). Empty disables `source`. List only directories that nobody but the operator can write. A later config file replaces the list wholesale. |

> OTLP export of the same record needs no TOML key by design: it is env-only
> (`OTEL_EXPORTER_OTLP_ENDPOINT` / `..._LOGS_ENDPOINT`, `..._HEADERS` /
> `..._LOGS_HEADERS`, `..._PROTOCOL` / `..._LOGS_PROTOCOL`, `OTEL_SERVICE_NAME`).
> Endpoint set with `audit_log` unset is OTLP-only; neither is auditing off.
> See [MCP server](mcp.md#otlp-log-export).

> The profile key is `profile`, not `tool_profile` — it already sits under the
> tool-scoped `[mcp]` table. `tools_allow`/`tools_deny` are native TOML arrays,
> not comma-separated strings. (Both matter if you are carrying over a config
> from a pre-26.0 release.)

### `[obs]`

The native OBS/IBS QAM review backend.

| Key | Type | Default | Meaning |
|-----|------|---------|---------|
| `api_url` | URL | `https://api.suse.de` | OBS/IBS API the review backend acts against. When your `oscrc` is read (see Credentials below), it must equal a section header there. |
| `user` | string | *(unset)* | Your OBS login. Unset, or blank, takes it from your `oscrc`. |
| `sshkey` | string | *(unset)* | The SSH key that signs for `user`, with the same values as in `oscrc`: a file name under `~/.ssh`, a path (a leading `~` is expanded), or the `SHA256:…` fingerprint of a key in the ssh-agent. It names the key and never holds it. Unset, or blank, takes it from your `oscrc`. |
| `request_timeout` | seconds (>0) | `600` | Coarse wall-clock budget for a whole native OBS operation, checked *between* HTTP calls (not a mid-call hard kill). It also bounds the retries of a timed-out review accept/decline. |
| `write_timeout` | seconds (>0) | `120` | How long one call that changes OBS state waits for its answer: the review accept/decline behind `approve`/`reject`, the `MAINT:RejectReason` update, `assign`/`unassign` and `comment`. Reads keep 30 s. |

A write that times out is ambiguous: OBS may still apply it after mtui gave up.
The budget is checked only before a call starts, so it never cuts a write short:
a write started just inside `request_timeout` runs for up to `write_timeout`.

**Review accept/decline** (`approve`, `reject`) recover from a timeout by
re-reading the acting user's review on the request:

- it shows the new state: the command succeeds and first says OBS applied it
  after a slow answer;
- it still shows the old state: mtui waits 30 s, then 60 s, then 120 s between
  attempts, re-reads the review before each resend, and never resends one it
  finds applied. When the next wait would end past `request_timeout`, the
  command fails saying the change was **not applied and is safe to retry**;
- the re-read fails, or the request shows no review by the user: the command
  fails saying the state is **unknown**, and nothing is resent. Check the
  request before retrying.

A maintenance `reject` appends its reason to the source project's
`MAINT:RejectReason` before the decline. Once the reason is written, the
first decline is sent even if a cancel arrives meanwhile. When the decline then
fails, or a retry is cancelled, the error names the reason already written: the
review change is safe to retry, but running `reject` again would add the reason
a second time.

A cancel (Ctrl-C, MCP `job_cancel`) stops the wait, and no other write is sent
after it. Only a read timeout is retried: an error status is OBS's answer and fails
at once. With the defaults, a decline that keeps timing out is sent up to four
times over about twelve minutes.

`comment`, `assign`, `unassign` and the reject-reason update get the longer
timeout but **no automatic retry**: they have no result mtui can reliably read
back, so a timeout there fails and may or may not have been applied. A
timed-out reject-reason update says so: check `MAINT:RejectReason` before
running `reject` again.

**Credentials** for OBS are a login and an SSH key. Set both here and mtui needs
no `oscrc`:

```toml
[obs]
user = "your_login"
sshkey = "id_ed25519"
```

With both set, the oscrc is not read at all. A key you leave out is read from
the oscrc section for `api_url` (`sshkey` also from its `[general]`), and a key
set here wins over the oscrc. The oscrc is located like `osc` itself:
`$OSC_CONFIG` → `$XDG_CONFIG_HOME/osc/oscrc` → `~/.oscrc`. There is no mtui-side
path option — set `$OSC_CONFIG` to point at a non-default oscrc.

mtui signs in with the SSH key only. There is no password setting, and it never
prompts for a passphrase: a protected key must be loaded in the ssh-agent.
`config show` lists the two keys as `obs_user` and `obs_sshkey`. They are read
when mtui starts, and `config set` does not change them.

## Secrets and credentials

- The **`gitea_token`** and **`slack_token`** are masked as `<set>` by both
  `config show` and `config set`, and are never written to logs or display
  output. `-g/--gitea-token` puts the Gitea token on the command line, where
  other local users can see it; prefer the config file.
- Configured datasource URLs may embed credentials
  (`scheme://user:pass@host`). mtui sanitises the userinfo to `***` before any
  URL reaches a log or an error message, keeping the host visible for diagnosis.
- A repository URL from the report metadata may carry userinfo
  (`https://user:token@host/repo/`) and is sent to `zypper` unchanged, so
  authenticated repositories keep working. Everything mtui records about the
  command — log lines, the timeout prompt, errors, and the command and output
  kept in the per-host log that `showlog` and `export` print — masks the userinfo
  to `***`, including a URL a remote tool echoes back in its output. A password
  that appears without a `scheme://…@` URL around it is not recognised. The log
  lines written while a command runs and the timeout prompt show the command
  as one line: escape sequences, invisible and other control characters are
  dropped before the masking, and a line feed, tab or Unicode line separator
  becomes a space. The stored log keeps the host's control characters and
  masks the userinfo a terminal shows around them, but does not find a URL whose
  `://` one of them splits. A NUL or any whitespace (carriage return, form feed
  and Unicode spaces included) ends the URL, also inside a terminal escape
  sequence: a password that holds one is not masked there. One exception is
  whitespace a terminal does not show, right after the `://`: it does not end
  the URL where a `/` or `\` is shown next, or where a hidden one follows it and
  the word shown next holds an `@`. The REPL's pager drops the
  escape sequences and control characters and masks the URL as it is then shown,
  each line on its own: a password that a line break separates from its `@` is
  not masked.
- Every command a host runs is kept with its output on disk, in
  `command_logs/<RRID>.jsonl` under the data directory, for 90 days after the
  file's last write, and only `scheme://user:pass@` URL userinfo is masked in it.
  Set `[mtui] keep_command_logs = false` to keep the logs in memory only.

## Example

```toml
[connection]
connection_timeout = 300
connect_timeout = 60
reboot_timeout = 10
reboot_retries = 10
reboot_poll_interval = 0
max_parallel = 8

[refhosts]
resolvers = "https,path"

[obs]
api_url = "https://api.suse.de"

[mcp]
profile = "core"
tools_deny = ["put", "get"]
```

## Remote uploads

`put` (REPL and MCP) never opens its destination for writing. The bytes go to a
private `.mtui-upload-<uuid>` directory (mode `0700`) beside the destination,
the file is created there exclusively, given mode `0770` and verified, and then
`posix-rename@openssh.com` swaps it in under the destination name. The
destination path is exactly what it was before; only the mechanism changed.

Consequences to expect:

- An existing file, symlink or hardlink at the destination is **replaced**, not
  written through: the old inode and anything it was linked to stay as they
  were, and the new file is owned by the login user with mode `0770`.
- Every directory on the way must be a real directory owned by `root` or the
  login user and not writable by anyone else (a sticky world-writable directory
  such as `/tmp` is fine). Missing directories are created `0755`. Otherwise
  the host is refused, naming the directory; the destination is not relocated.
  `..` in a path is refused.
- The server must offer `posix-rename@openssh.com` (OpenSSH does). There is no
  slower fallback: a server without it fails the upload for that host.
- The login's numeric uid is read with a fixed `id -u` over the existing SSH
  connection, so a `put` runs one extra short command per host.
- Replacement is atomic but not durable: nothing is `fsync`ed.
- A `put` that is cancelled or loses its connection mid-transfer can leave an
  empty-or-partial private `.mtui-upload-*` directory behind; it is never
  visible under the destination name and is safe to delete. If the link dies
  after the final rename was sent, the host reports that the upload *may or may
  not* have been published, and mtui does not retry it.
- A sticky directory restricts replacing another user's file; as a non-root
  login, uploading over a file owned by someone else there fails with an
  explicit error.
