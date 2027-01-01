# Workflow concepts

The [command reference](cli.md) documents each command's own arguments. This page
covers the cross-cutting behaviour that sits *behind* those commands — how fan-out
works, how reference hosts are drawn from the pool, and how locking keeps
concurrent testers from colliding. It applies equally to the `mtui` REPL and the
`mtui-mcp` tools, since both dispatch through the same engine.

## Templates and the active template

Loading a testreport with [`load_template`](cli.md#load_template) *adds* it to the
session as a **template**; previously loaded templates stay loaded and the new one
becomes active. Each template owns its own reference hosts and its own report.
[`list_templates`](cli.md#list_templates) shows the loaded set (the active one
marked `*`), [`switch`](cli.md#switch) changes the active one, and
[`unload`](cli.md#unload) drops one (closing only *its* host connections).

Session-level commands (`load_template`, `unload`, `switch`, `list_templates`,
`list_refhosts`, `updates`, `review_state`, `config`, `whoami`, `teregen_login`,
`set_log_level`, `help`, `quit`)
take no template flag: each runs exactly once, never fans out, and accepts
neither `-T` nor `--all-templates`.

## Fan-out across templates

When more than one template is loaded, a command has one of three scopes:

- **Fanout** — read/annotate commands (`list_*`, `show_*`, `openqa_*`,
  `checkers`, `checkout`, `export`, `set_workflow`, `comment`, …) **fan out
  across every loaded template by default**. None of them mutates host state,
  and re-running one is safe, with one exception: `comment` posts its comment
  again. Each template's output is prefixed with an `=== <RRID> ===` banner so
  results stay attributable.
- **Explicit** — host-mutating and remote-write commands (`update`,
  `prepare`, `downgrade`, `install`, `uninstall`, `set_repo`, `run`, `reboot`,
  `lock`, `unlock`, `add_host`, `remove_host`, `get`, `put`, `approve`,
  `reject`, `assign`, `unassign`, `request_review`, `commit`,
  `report_artifact_put`) **never
  implicitly fan out**: bare, they act on exactly one template — the active
  one in the REPL, or the sole loaded one — and refuse rather than guess when
  several are loaded headlessly and none is named.
- **Active** — commands that act on the active template in the REPL
  (`list_products`, `reload_products`, `set_host_state`, `set_timeout`). A headless caller with
  several templates loaded and none named fans out instead, because there is no
  active template to address.

Scope a single call three ways:

- **`-T <RRID>` / `--template <RRID>`** — act on one loaded template only.
- **`--all-templates`** — force fan-out explicitly, on any command that
  takes it (`report_artifact_put` refuses it). Mutually exclusive with `-T`.
- **`--all-templates=false`** — suppress fan-out on a Fanout command, narrowing
  it to the same single-template resolution an Explicit command uses by
  default.

A headless caller (MCP) with several templates loaded and neither flag named,
on an Explicit command or under `--all-templates=false`, gets an
`AmbiguousTemplate` error rather than a silent guess; the error names the loaded
RRIDs and how to scope the call (see
[MCP server](mcp.md#multiple-templates-scoping-and-fan-out)).

Failure handling is per-template: if a fanned-out command fails on one template it
**keeps running on the rest** and reports an aggregate failure at the end. When a
host-phase command (one that accepts `-t`) fans out *without* explicit `-t` hosts,
a loaded template with **no connected host** is skipped with a warning rather than
counted as a failure — so an unscoped `lock`/`run`/… still succeeds on the
templates that do have hosts. If *every* template is host-less the command ran
nowhere and fails with "No refhosts defined". With `-t <host>`, a template that
owns none of the named hosts is skipped with a warning; a template that owns at
least one of them is dispatched, and fails for any other named host that is not
connected in it. If no template owns any named host, the result is again "No
refhosts defined". A `-T`-scoped call keeps single-template
error behaviour.

When a host action completes on some hosts and fails on others, the command
prints `<verb> completed on <hosts>` — naming the hosts it completed on — before
it reports the failure. After a failed `update`, only a check failure or a
reboot that did not take effect triggers an automatic rollback; if a peer's
patch never ran, nothing is rolled back and the hosts that completed get the
same finishing steps as a successful `update`. Those steps compare each
tracked package's version before and after the patch with the update's own; a
host where one did not end at the update's version is still counted as
completed, and the package is named as a degradation (see
[MCP server](mcp.md)).

[`export`](cli.md#export) is the exception: it runs on a host-less template
too, since every workflow has openQA data to write. A Manual template with no
connected host writes only `testing.openqa` (install results and overview
rows); `testing.install` and the install logs wait for an export after
`add_host` and `update`.

[`regenerate`](cli.md#regenerate) also runs exactly once: on the one loaded
template, or, in the REPL with several loaded, on the active one unless `-T`
names another. Headless with several loaded it must name its template.

Over MCP the same model applies through per-call `template=` / `all_templates=`
parameters — see [MCP server](mcp.md#multiple-templates-scoping-and-fan-out).

## Reference-host pool selection

When [`add_host`](cli.md#add_host) connects hosts from a testplatform (and during
the autoconnect that can run when a template loads), mtui draws **one** reference
host per test-target slot — a slot being a unique (product, version, arch, addons)
combination — rather than every matching candidate. So a testplatform that
resolves to several interchangeable hosts on the same architecture does not fan a
command out across all of them.

A load does not always connect hosts. It autoconnects only under `load_template
-a` (or `mtui -a` without `-s`) when the QEM Dashboard lists no openQA jobs for
the update, an install job did not pass, or it cannot be read, which also
switches the template to the manual workflow. If it lists other jobs but no
install job, the template stays automatic and no host is connected. `-k` never
connects, and neither does `regenerate`'s reload or a load that only activates an
unchanged copy.

The draw is made from the report's declared test platforms
(`install.test_platforms`) and the reference-host inventory alone. The hosts
earlier installation checks name (`testing.install.checks[].refhost`) are a
record of where the update was tested, not a request to connect them: they add no
host, and a drawn host that appears there is treated like any other. A report
with no applicable test platform, or an inventory that cannot be read, therefore
draws nothing — those hosts are not a fallback. To work on one of them again,
name it with `add_host -t <host>`, which applies the claim and refusal rules
below and so may not attach it. Bare `add_host` draws from the test platforms
only, as a load does. Older mtui releases may still connect the recorded hosts
of the same report on load; the report format is the same for both.

The one-per-slot rule is about the draw. Every host named with `add_host -t` that
is not refused is attached, so a slot can end up with more than one host.

- The host drawn for each slot is chosen **at random** among the free candidates,
  spreading load across interchangeable refhosts.
- Slots are matched to hosts so that each gets a host of its own whenever the
  free candidates allow it. A host can match two slots, as an `SLE_HPC` host
  carrying the `SLES-LTSS` addon matches both an `SLE_HPC` and a `SLES-LTSS`
  slot; it serves only the slot it was drawn for, on later `add_host` calls
  too, a candidate no other slot needs is preferred, and a slot left without a
  host because every candidate already serves another slot is named in
  `add_host`'s result.
- If the chosen host fails to connect, mtui automatically **tries another
  candidate** from the same slot; only when *no* candidate for a slot was
  attached does `add_host` name the slot and why in its result and leave that
  slot unconnected.
- A host the update workflow cannot drive counts as a failed draw, and the slot
  moves on to a sibling: one whose key has no command set (`no command set for
  <Product version>, <root mode>`, the root mode as detected, such as `SLES
  15-SP6, transactional`), one whose base product mtui does not map (SLE
  Micro 5.x, Leap, Leap Micro: `unrecognised product …`), and one whose
  `baseproduct` is missing, dangling or not a symlink (`base product
  unreadable …`). The check runs after connecting and before any claim or lock
  is written. A pool draw needs a loaded update, since its testplatforms come
  from one.
  `load_template` shows no unserved-slot lines; it prints `skipped <host>:
  <reason>` for each host refused this way, including a pool host whose slot a
  sibling then served. A refused host's `refhosts.yml` drift is still printed.
- A host that accepts SSH but whose products or root mode cannot be read is a
  failed draw too. The reason reads `products unreadable: <error>`, the error as
  one line cut at 300 characters, and `load_template` prints it in the same
  `skipped` line. The error names the file when one could not be read or parsed;
  that can also be a file the root mode is read from, such as
  `transactional-update.conf`. A host whose connection is down when the last
  try fails is `unreachable` instead. One whose reads time out on a connection
  that is still open is `products unreadable`: mtui cannot tell whether the host
  or only its SFTP server hangs.
- A pool-drawn host whose live operation lock another owner holds (another
  mtui process of yours included) is a failed draw as well, checked at the
  same point, after a stale lock is reaped: its slot moves on to a sibling,
  and the reason reads `operation lock held by <user> since <time>`. A host named
  with `add_host -t` is attached regardless; attaching it does not give it the
  lock, so commands that need the lock still fail while the other owner holds it.
- Under fan-out, each test-target slot draws a **distinct** free host from the
  shared pool, arbitrated in-process so two templates never collide on the same
  host. When every candidate for a slot is busy, the claim **queues** on the
  exhausted pool according to `[lock] wait` / `[lock] wait_poll` (see
  [Configuration](configuration.md)).
- A cancelled `add_host`, or a cancelled autoconnect of `load_template`, keeps
  the hosts that finished connecting and frees every other one, so the next
  `add_host` draws the slots left without a host. A lock already written on a
  host that did not finish is removed; where that fails or the call is cut off
  first, the next `add_host` tries again, and so does the teardown of the
  template (`unload`, a reload, `quit`, the end of an MCP session).
- Hosts named explicitly (`add_host -t`) take the same in-process claim and,
  once connected, the remote pool claim, so a later pool selection treats
  them as taken. A named host claimed by another template is refused with
  the holder's RRID instead of being attached silently, and `in this mtui
  process` where the holder is a template of the same process (`another
  session's <RRID>` where it belongs to another session). A fresh remote
  claim blocks `-t` with no override on that template: have the holding template
  run `unlock --pool --force -t <host>`, or, if that mtui is gone, wait for the
  stale reap (`[lock] pool_stale_age`); a force flag for `-t` itself does not exist yet.
  That unlock helps only another mtui process: within one process, the sessions
  of one `mtui-mcp` server included, the in-process claim stays with the template
  that took it until it runs `remove_host` or `unload` or its session closes, and
  the reply of `unlock --pool` names that template.
  While an update is loaded, a named host the update workflow cannot drive is
  refused too, with the reason, and there is no override. With nothing loaded
  it attaches as before, for `run`, `get` and `put`.

To search the inventory *without* connecting, use
[`list_refhosts`](cli.md#list_refhosts) — it reads the same source offline (no
SSH, no lock, no loaded report).
`list_refhosts --testplatform '<query>' --summary` prints one row per slot
that one query requests, keyed as pool selection keys it (so a host serving the
product only as an addon counts), and gives an arch no host serves a row with
verdict `none`. Add `--free` to survey which slots have a free host now
(`free`), have every host taken (`busy`), or could not be told because a host
was unreachable (`unknown`). Each host of one query has a single arch, so it is
counted for at most one of its slots. The verdict is a snapshot of one
testplatform, not a reservation: across an update's testplatforms one host can
be the only free candidate for two slots, and `add_host` then serves one and
names the other busy or shared; a host pool-claimed by your own update shows as
taken, since the probe knows no RRID; a pool claim that cannot be read counts
as no claim. Without `--testplatform` the rows are keyed by each host's full
(product, version, arch, addons), a stricter key than pool selection's. A query
with no `arch=[…]` segment, one that does not parse, or an empty arch in it
(`arch=[]`, `arch=[x86_64,]`) is refused, with or without `--summary`.

## Product-drift check on connect

When a host connects, mtui checks that the products actually installed on it (from
`/etc/products.d`) match what `refhosts.yml` records for that host. Any drift — a
wrong or wrong-version base product, a wrong architecture, missing/unexpected
addons, or a `baseproduct` that is missing, dangling or not a symlink — is logged
as a **WARNING** and the host is **kept** (the check never aborts a connect).
The `qa` product is ignored, and hosts not listed in `refhosts.yml` are skipped
silently.

## Package baseline

When a host connects and its lock is taken, mtui reads its installed package
set once (`rpm -qa`, leaving out `gpg-pubkey`) and keeps it in memory for the
session; nothing is written to the host or to its log. A transactional host is
read from its btrfs default snapshot, where a transaction lands before the
reboot. A host whose root mode is undecided is read from the booted rpmdb, and
the diff says so on its second line.

[`package_diff`](cli.md#package_diff) reads the set again from the same place
and appends one `mtui package_diff` entry to each enabled host's log: a first
line of counts (`added 3, removed 1, changed 2`, or `no package changes`), then
the `added:`, `removed:` and `changed:` sections, sorted by `name.arch`, each
cut at 100 lines with `... and K more`. A changed package reads
`name.arch old -> new`; a multiversion package such as the kernel lists all its
installed versions on each side. A report quotes the entry with
`{{log:HOST:N}}`.

A listing that exits non-zero, times out, is truncated, lacks its end marker,
has an unreadable line or names no package records no baseline: the connect
goes on with a warning, and `package_diff` writes an exit-1 entry naming why.
Disabled hosts are skipped and named.

[`remove_host`](cli.md#remove_host) and [`unload`](cli.md#unload) run the same
comparison on each enabled host before disconnecting it, writing the same
entry, and print `warning: HOST: packages changed since mtui connected it:
added N, removed N, changed N` when the sets differ, or `warning: HOST:
packages not compared with those at connect: <why>` when either listing
failed or the host did not answer within the 45 s the close has; such a host
gets no entry. Neither ever refuses, and disabled hosts are skipped silently.
The entry `remove_host` writes stays quotable until `unload`, like the rest of a
removed host's log; `unload` drops it with the template. `quit`, `unlock`, a
reload and an MCP session close or shutdown do not compare.

## Host state

Each connected host has a state, set with
[`set_host_state`](cli.md#set_host_state):

- **`enabled`** — runs all issued commands (the default).
- **`disabled`** — `run` and `update` run no command on it, `list_history` and
  `package_diff` name it as skipped, `lock` and `unlock` leave it alone and name
  it when it was given with `-t` (`unlock --expired` still checks it), and
  `check_hosts` reports it as not checked. The `reboot` command still reboots it.

Commands designed to run in parallel (like [`run`](cli.md#run)) always fan out
concurrently across enabled hosts.

## Removal guard

`install`, `uninstall`, `prepare`, `downgrade` and the two prepares `update`
runs (before the patch, and after it with `--newpackage`) let the package
solver decide what else a transaction takes with it, and `-n` accepts the
result. Before committing, each checked host first resolves the same transaction with a dry
run (`zypper -x … --dry-run`) and reads the packages it would remove. The host
is refused — its transaction is not run, it is not rebooted, it gets no history
row, and it fails the command by name while the other hosts carry on — when
that set holds a protected package the command did not name, or when the dry
run fails, times out, or its output cannot be read (a transactional `install`'s
dry run that fails without a solver problem, or cannot be read, leaves the
host unchecked instead; see below). `downgrade` also refuses a host whose
dry run removes any package outside the update's package list: a rollback
only puts back older versions of what the update shipped, so any other
removal is the solver working around a conflict, not a dependant. Its dry run
and its one transaction per host carry exactly the same `name=version` set and
no `--force-resolution`, so a dry run that stops at a solver problem (exit `4`
with zypper's problem prompt) refuses the host as `<host>: the rollback's dry
run stops at a dependency problem that only --force-resolution resolves
(show_log keeps zypper's problem)`. Every other removal is allowed and
reported as `<host>: the transaction also removes …`.

A dry run that exits `104` (zypper's "not found": a requested package is in no
enabled repository, as an update's new package is during its first prepare)
has not failed: zypper commits nothing at `104`, so its complete output is
judged like any other and, without a summary, removes nothing. The real
command then runs and fails as it would without the check; `show_log` keeps
that dry run's XML, which carries zypper's "No provider" message.

The check is best-effort. The real command resolves the transaction again,
after its own refresh, and PackageKit or another zypper user on the host can
change what it resolves to between the dry run and the commit.

A refused host has still been through the steps before the dry run:

- `install`, `uninstall`: the operation lock was taken and is released; nothing
  else changed.
- `prepare`: the update repository was removed, or with `--update` added, and
  stays so; the repositories were refreshed, or a warning says that the refresh
  failed.
- `downgrade`: the update repository was removed and is not added back; the
  repositories were refreshed, or a warning says that the refresh failed.
- `update`, first prepare: its repository step has run. The host is then left
  out of the update: it is not patched, its reason is reported once as
  `<host>: its prepare was refused: …` however the update ends, and the update
  fails naming it while the other hosts are patched. When every host is
  refused, nothing is patched.
- `update --newpackage`, the prepare after the patch: the host keeps its patch
  and the update stands; the refusal is named in a warning.

In `install`, `uninstall`, `prepare`, `downgrade` and `update`, a cancel
(Ctrl-C, MCP `job_cancel`) that lands while the dry run is running stops the
command before the transaction is dispatched on any host; `update` then adds no repository
and takes no lock. A host refused before the cancel is still named as a
failure rather than reported as cancelled.

Protected, by exact name: the base system (`aaa_base`, `bash`, `bash-sh`,
`coreutils`, `filesystem`, `glibc`, `pam`, `systemd`, `udev`, `util-linux`),
the SELinux policy store (`selinux-policy`, `selinux-policy-targeted`), the
boot chain (`dracut`, `kmod`, `shim`, and the kernels `kernel-default`,
`kernel-default-base`, `kernel-64kb`, `kernel-azure`, `kernel-kvmsmall`,
`kernel-preempt`, `kernel-rt`, `kernel-zfcpdump`), the package and snapshot
stack (`libzypp`, `rpm`, `rpm-ndb`, `snapper`, `transactional-update`, `tukit`,
`zypper`), and what keeps the host reachable (`NetworkManager`, `wicked`,
`openssh`, `openssh-common`, `openssh-server`, `sudo`); and `grub2` with every
`grub2-*` package. The list is built in; `[target] protected_packages` (see
[Configuration](configuration.md#target)) adds more names, matched exactly,
and cannot remove any. Known gaps: the `libtukit` library
packages and the products' `*-release` packages are not on it, so a
transaction that removes them without also removing a listed package is not
refused.

Pass `--allow-removal` (the `allow_removal` property of the MCP tools) to
commit the transaction anyway; it skips the dry run.

On a transactional host (SL Micro, transactional SLES 16) the dry run runs on
the read-only booted root with `--no-refresh`, while the transaction resolves
in a new snapshot, so mtui first checks that the snapshot the transaction
builds on holds the booted root's packages:

- `install` and `uninstall` (`transactional-update -n pkg install|remove`)
  branch their snapshot off the booted one. They run
  `zypper -x -n --no-refresh in --dry-run -y -l …` and
  `zypper -x -n --no-refresh rm --dry-run …` only when the booted snapshot is
  the btrfs default one: mtui compares the `subvolid` `/` is mounted from with
  `btrfs subvolume get-default /`.
- `prepare`, `downgrade` and `update`'s prepares
  (`transactional-update --continue … pkg in`) build on the default snapshot,
  which their repository refresh has just made in its own snapshot. They run
  `zypper -x -n --no-refresh in --dry-run -y -l [--force-resolution] …` and
  `zypper -x -n --no-refresh in --dry-run --oldpackage -y …`
  only when the default snapshot holds the same packages as the booted one:
  mtui compares a digest of `rpm -qa` on the booted root with one of
  `rpm --root <default snapshot> -qa`, leaving out `gpg-pubkey` entries.

On an SL Micro 6.1 and an immutable SLES 16.1 host, a real transaction
removed and installed exactly the packages its dry run on the booted root
listed, for a single-package and a cascading removal, an install, and an
install chained on a refresh's snapshot. A refused transactional `prepare` or
`downgrade` leaves the refresh's snapshot as the default one; it holds no
package change and becomes active at the next reboot.

Not checked — each such host is named in the command output and the MCP
result as `<host>: <reason>, so what the transaction removes was not
checked`, counted as a degradation:

- A transactional `install` or `uninstall` whose booted snapshot is not the
  default one (another snapshot is pending), or whose snapshot check cannot be
  read.
- A transactional `prepare` or `downgrade` whose default snapshot holds other
  packages than the booted one, or whose package comparison cannot be read.
- A transactional `install` whose dry run exits as no successful one does, or
  leaves output that cannot be read: no repository refresh precedes it, so it
  resolves against the cached repository metadata. One that times out, stops
  at a solver problem (exit `4` with zypper's problem prompt), or lists a
  protected package still refuses the host.
- SLE 11 hosts: their zypper predates the releases whose dry-run output the
  check was verified against.
- `YUM` hosts: yum/dnf print the transaction only as a human-readable table,
  and no output of theirs has been captured to verify a parser against.

`run` is not checked either. The rollback of a failed `update` is checked like
`downgrade` unless `update --allow-removal`: a host it refuses is not rolled
back and stays on the update, named with its removals in the `the update failed
and the automatic rollback also failed (…)` warning, while the other hosts roll
back. On a transactional host the default snapshot usually holds the failed
update and the booted one does not, so that host is named as unchecked and its
rollback runs without `--force-resolution`. That transaction can then fail: the
host is not rebooted, and `transactional-update -n rollback` makes the booted
snapshot the default again, so a reboot does not activate the failed update; if
that reset fails too, the warning says so.

`show_log` omits the XML of a zypper dry run that succeeded, whoever ran it (the
guard, or a `run` command with the same `zypper -x -n in|rm --dry-run` or
`zypper -x -n --no-refresh in|rm --dry-run` prefix); a failed or unreadable dry
run's XML is shown, as it holds zypper's reason. Do not start the
command you give to `run` with `LC_ALL=C`: `run` quotes that word, so the host
looks for a command of that name and exits `127`.

`downgrade` sends each host one transaction carrying exactly the
`name=version` set its dry run judged; on zypper hosts it runs only when
`rpm -q` finds every one of them installed. It carries `--force-resolution`
only under `--allow-removal`, when no dry run runs.

## Review hold check

`update`, `prepare`, `install`, `downgrade` and `add_host` refuse on a loaded
update whose review you do not hold, before any host is touched. `update`
checks once; the prepare it runs does not check again.

Who holds the review is read fresh on every call, at most 30 seconds, the way
`approve` reads it, so a pass here means `approve`'s assignment check passes
too. TeReGen's `assignees` are never consulted, and no earlier answer is
reused.

- **Gitea** (SLFO updates): you hold the review when the group's last assign
  marker names your Gitea login (the token's owner).
- **OBS** (Maintenance and Product Increment updates): every open qam group
  review of a group you belong to must be held by you, and you must hold at least one. The refusal names each group
  you do not hold, as `qam-sle (unassigned)`, `qam-teradata (held by alice)`
  or `qam-x (holder unclear)`. An open review of a group you are not in is
  ignored. When your OBS groups cannot be read, every open group counts and
  the refusal says so. A request no longer in review is refused too. After
  your own `approve` you hold nothing, so later host work needs the override.

A read that fails, times out, or cannot be made (no oscrc credentials, no
Gitea token) refuses: a failed read never counts as held. A cancel during the
read stops the command as cancelled, with no host touched.

With several templates loaded, each is checked on its own: a refused template
fails the fan-out by name and the others carry on.

`--allow-unassigned` (the `allow_unassigned` property of the MCP tools;
`--not-assigned-ok` is accepted too) skips the check without a read, so it
also works with the server down. Its use is logged as a warning (`review-hold
check skipped`) and, over MCP, recorded in the audit log. No configuration
key turns the check off.

Not checked: `uninstall`, `run`, `reboot`, `set_repo`, `commit`, the host
connect at load, and `add_host` with no template loaded. `mtui -a <RRID> -s
<host>` on an update you do not hold has its `add_host` refused and logged,
and the REPL starts without the host: assign, then add it.

## Locking

Two independent locks coordinate concurrent testers on a shared fleet. Both use
the same on-host wire format (`timestamp:user:pid[:comment]`), so concurrent
`mtui` processes — and any other fleet tooling that reads the same files —
cooperate rather than clobber one another.

- **Operation / zypper lock** (`/var/lock/mtui.lock`, PID-based) — guards
  serialized repository transactions (enabling/disabling the test repo,
  install/update/prepare/downgrade). Set it explicitly with
  [`lock`](cli.md#lock); it is applied automatically around the flows that need
  it. Enabled locks are removed when the session exits, commented or not. To
  keep the lock between operations, give it a comment (`lock -c "<why>"`). Such
  a reservation is never rewritten or released by `run`, `update`, `install` or
  `prepare` on the host; `unlock` or the end of the session removes it. The
  comment is written on one line: each newline becomes a space and white space
  at its end is dropped, so a blank comment makes no reservation. `lock` says
  so, unless this session already has a reservation on the host, which stays.
  When the reservation's lock file is gone, as after a reboot outside mtui, the
  next command that takes the operation lock, or a `lock` without a comment,
  puts the reservation back and logs a warning, because others could lock the
  host meanwhile. When that fails, the next such command tries again. A host
  another owner has locked by then is refused.
  Templates loaded in the same process, and the sessions of one `mtui-mcp` server, hold the operation lock
  against each other like separate users: a second template's `run` or `update`
  waits for (or, at `[lock] wait = 0`, refuses on) the first one's hold.
- **Pool-claim lock** (`/var/lock/mtui-pool.lock`, RRID-based) — taken during
  host-pool selection to reserve a host for a template. List and remove them with
  the `-p`/`--pool` flag on [`list_locks`](cli.md#list_locks) /
  [`unlock`](cli.md#unlock).

A reboot wipes `/var/lock` (tmpfs), so after the host reconnects mtui
re-applies the reservation and pool claim this session held — in `reboot`
itself, in the transactional reboot inside `update`/`downgrade`/`prepare`,
and in the `install`/`uninstall` operation template. Re-taking is idempotent
and never overwrites someone else's lock: a hold another tester claimed in
the gap is left in place, not replaced. The `reboot` command prints one line
per lost hold naming the host and the hold; the `update`/`prepare`/`downgrade`
flows record the same as a degradation diagnostic, as do `install`/`uninstall`.
The reboot outcome itself stays a success either way. A hold another owner
claimed in the gap also drops its in-memory record, so a later plain `unlock`
reports the session holds nothing instead of trying to release someone else's
lock; a hold the re-take could not reach (transport error, or a corrupt line)
keeps its record — dropping a corrupt line would strand it under a later plain
`unlock`'s skip, while the kept record surfaces it on the next release
attempt. The same goes for a lock file the re-take created but could not write,
unless mtui has removed it already. The next reboot reads that file before the
host goes down and re-takes the reservation or pool claim it holds. When it
cannot read it, it does not re-take the reservation and says `reboot may have
cleared the …`, unless the reservation is a Product Increment's testing lock and
the reboot is the `reboot` command's: that one, and the pool claim after any
reboot, are taken again once the host is back. When the host does not come back,
the line names whichever of them could not be read.

Each lock file holds exactly one line, `timestamp:user:pid[:comment]` (Unix
seconds, user name, numeric process id, optional free text that may contain
colons). A pool claim's comment is `mtui pool <RRID> [<owner>]`. A missing file
means the host is free. Anything else that is not such a line — an empty or
whitespace-only file, the wrong number of fields, a non-numeric pid, an empty
user, bytes that are not UTF-8 — is an **invalid lock file**. It is never read
as free, because it usually marks a claim that died before writing its line.
A claim that learns that its line was not written, for example on a full disk,
removes the file it has just created; when it cannot, its error names the file.
Another tester's claim also reads empty for an instant between creating the
file and writing it, so mtui re-reads a file it cannot prove is older than five
seconds for up to five seconds, and only a file still invalid then is reported.
[`list_locks`](cli.md#list_locks) reports it as `invalid lock file`, and
`lock` and pool claims refuse the host with an error naming it, the file and
the way out (`unlock -f` is only right if no other mtui is claiming the host).
`unlock -f -t <host>` removes it (`unlock -p -f -t <host>` for the pool claim);
without `-t` they remove the locks or claims of every enabled host, those of
other testers too. A plain `unlock` leaves it alone, unless this session left it
there. The next `add_host` in the session that left a claim file removes it.
Otherwise, as `unlock` reaches attached hosts only and `add_host` does not
attach a host whose pool claim it cannot take, attach the host from an mtui with
no update loaded, which takes no claim, and unlock it there. The file is also
reaped like any stale lock once older than `[lock] stale_age` (`pool_stale_age`
for the pool claim), except that the age is the file's modification time, since
there is no timestamp inside; a file whose modification time is missing or in
the future is never reaped.

`remove_host` and `unload` refuse while an update this session applied, or
packages its `prepare` ran for, are still recorded on a host they would drop
(the last two items below). So do a `load_template` and a `regenerate` that
would reload an already-loaded update, since the reload closes the old
report's hosts and drops that record with it; they refuse before any request,
and `regenerate --no-wait`, which does not reload, never does. Nothing is
removed, on any host: the reply names each such host and what is on it, then
how to go on. A completed `downgrade` there (or, for packages only a `prepare`
ran for, an `uninstall` of them) lifts the refusal; `--force` (`force=true`
over MCP) removes or reloads anyway and still prints the warning, and is the
way out where a `downgrade` cannot complete (a new or multiversion package, a
host that is down or disabled). `regenerate` takes `--force-reload`
(`force_reload=true`) instead, because its `--force` is TeReGen's overwrite.
`quit`, Ctrl-D, and an MCP session close or shutdown never refuse. The other
items, and an update the host's history records from an earlier session, only
warn. Each of these teardowns warns about what this session left on a host,
one `warning: <host>: …` line per item, in the command's reply (so an MCP
client sees it too):

- an operation lock or pool claim this session still holds after the close,
  with why — `link down` (the release was skipped), `release failed`, or
  `teardown abandoned` (the close ran out of time) — and how it goes away: a
  reboot clears it, otherwise it stays until an mtui [reaps](#leases) it or
  someone runs `unlock -t <host> -f`
  (`unlock -t <host> -p -f`). `unlock` reaches attached hosts only, so attach
  the host first, with no update loaded (`add_host -t <host>`): a claim left
  there refuses it while another update is loaded. With the same update loaded
  the attach takes the claim over, and in the same mtui a Product Increment's
  testing lock too, so that `remove_host` or `unload` releases it as usual. A
  reload that attaches the host again does the same. What it took over is
  then this session's, so do not run the `unlock` for it; after a reload,
  check with `list_hosts` first whether it is attached again. A lock or claim
  that now belongs to another owner (this session's hold lapsed, e.g. it was
  reaped as stale and taken) is named as such: the close did not release it, and
  there is no `unlock -f` advice;
- the test update repositories this session added, from the host's record
  of them, which has four states:
  - *not added* or *removed*: nothing is said;
  - *configured* (added by `set_repo -A`, `prepare --update` or `update`, and
    not removed since, or a removal failed): "the test update repositories are
    still configured";
  - *unknown* (an `update` script's output reported nothing about its own
    cleanup, such as after a timeout or a lost session, or its listing matched
    none of them; a transactional host whose script removed them, since the
    staged snapshot its next boot activates may still list them; a checked
    removal that never answered): "may still be configured (their removal is
    not confirmed)".

  The `update` script removes them itself after the patch and ends its
  output with `mtui: test repository cleanup: removed`, `failed` or
  `unmatched`; the record follows that line, and a later checked removal
  (`set_repo --remove`, the rollback's) overrides it. Either warning ends: with
  the update loaded, reconnect the host and run `set_repo --remove`;
- packages this session's `install` put there that no later `uninstall`
  removed. An `install` that failed counts too where it may have installed
  some of them. One that was aborted while its command ran counts on every
  host it was sent to, as for `prepare` below. mtui does not check beforehand
  which of them were already installed, so the line says some may have been;
- an `update` this session patched onto the host that no completed
  `downgrade` has rolled back since, named first, with its RRID and packages:
  `<RRID> applied (<packages>) and not rolled back`. A host whose patch failed
  its check, whose result is unknown, or whose `update` was aborted while the
  patch ran, reads `may be partly applied`, unless an earlier run of the same
  update passed there; a host
  whose update could not work out what to patch (its patch probe failed) is
  not named, unless the `update` was aborted before every host had finished.
  Only a `downgrade`
  (or the failed update's own rollback) that completed on that host clears
  it: a failed, cancelled or unverified one does not. The packages listed
  include those the update's `prepare` ran for;
- packages a `prepare` ran for (outside `prepare --installed`) when no
  `update` is recorded, until a completed `downgrade` or an `uninstall` of
  them follows. A `prepare` that failed counts too where it may have
  installed some of them, as after a lost session or a failed commit, but not
  where its exit code or output shows that it installed nothing (a package not
  found, a locked update stack). One aborted while it installed counts on
  every host it was sent to. As with `install`, some may have been
  installed before. A completed `downgrade` settles them although it removes
  nothing, so a package the `prepare` added and the downgrade could not go back
  on stays installed unnamed. Any other `downgrade` still drops from the
  record, and from the `install` one above, each package its version query
  found absent, so in most cases a `prepare` that never started does not block
  `remove_host` for good. It does not where its repository step or version
  probe failed or, as on RHEL, there is no probe: the `prepare` may still be
  running. Nor does it on a transactional host, whose next boot may activate a
  snapshot that holds them, or for packages of a product the host does not
  have, which are not queried. `--force` is the way out there.

This record lives in the session's memory only: a later session cannot read it
(after a killed session, say), so it is never refused on one, and an MCP session that ends with its
connection closes its hosts without reporting any of this.

A later session sees part of it in the host's history instead. When a host
attaches (`add_host`, a `load_template` autoconnect, a pool backup sibling),
before its lock is taken, mtui reads the last 64 KiB of its `/var/log/mtui.log`
and warns about each `update` or `prepare` row there with an RRID that no
later row settles:

    warning: <host>: history records an update of <RRID> by <user> on <YYYY-MM-DD HH:MM> UTC (<packages>) with no later downgrade; it may still be applied; <what the pool claim says>

Rows are read in file order, not by timestamp. A later `downgrade` row, by any
user, settles an entry with the same RRID or a shared package; a later
`update` row with a shared package (or the same RRID) replaces it. `install`
rows are ignored.

A `prepare` row names the loaded update, `prepare:<RRID>:<packages>`, unless
the prepare ran with `--installed` or no update was loaded; only such a row
opens an entry, and the warning reads:

    warning: <host>: history records a prepare for <RRID> by <user> on <YYYY-MM-DD HH:MM> UTC (<packages>) with no later update, downgrade or uninstall; its packages may still be installed; <what the pool claim says>

A later `update` row with the same RRID or a shared package absorbs it, so an
`update`'s own prepare is named once, as the update; a `prepare` row of an
RRID whose update entry is open opens nothing. A later `uninstall` row
removes its packages from the entry, settling it once none is left, and a
re-run of the same RRID's prepare merges into it. Neither a `prepare` nor an
`uninstall` row settles an update entry.

An entry 14 days or more older or newer than this machine's clock is
dropped, and a host names at most three, updates and prepares together,
newest first, then `(+N more)`. When the RRID is the loaded update's, an
update's line ends `it may still be applied; \`downgrade\` rolls it back`,
and a prepare's `its packages may still be installed; \`uninstall\` removes
the ones only \`prepare\` added`.

A `downgrade` writes two rows. Its `downgrade-sent` row, written once the
command was sent (before a transactional reboot), settles nothing; its
`downgrade` row is written only on a host whose rollback was verified. A
failed, cancelled or unverified downgrade, or a host that did not come back
from its reboot, therefore leaves the entry open, and the line then reads
`...; a downgrade was sent by <user> on <YYYY-MM-DD HH:MM> UTC but none is
recorded as completed; ...`. A new or multiversion package (the kernel) never
verifies, so its entry stays until it ages out or a later `update` of a shared
package replaces it. A `downgrade` row older than this rule settled its entry
on dispatch.

An `uninstall` likewise writes an `uninstall-sent` row once the command was
sent, and its `uninstall` row only on a host whose check passed and that came
back from its reboot, so a failed uninstall is not recorded as done and
leaves a prepare entry open.

A host that mtui could not reconnect to, so that the command never left mtui,
gets none of these rows for it. After a lost session or a timeout, where the
command may have run, it still gets one if it answers by the time the row is
written.

An `update` row records that the command was sent, not how it ended: a failed
`update` still opens an entry. It is written once the command has returned on
every host. When an `update` over MCP is cut off while the patch runs, by a
`job_cancel` or a cancelled client call past its grace or by a panic, it is
written on each host the patch was sent to, once that host's lock is released.
That is best-effort: a host whose link is down, that is not released in time, or
on which a queued command writes its own row first gets no row, and an `update`
cut off by the end of its `mtui` or `mtui-mcp` process leaves none. A later
session is then warned only of what earlier rows record, such as its `prepare`.
A `prepare` aborted while it installed never leaves a row. Nor can the row tell
a dead session from a live one still testing on the host, so when a host records
an open entry, mtui also reads its pool claim (`/var/lock/mtui-pool.lock`) and
judges the entry's session by the claim of the same user and RRID:

- a live lease: `that session's pool claim was renewed <N> min ago, so it is
  likely still testing`;
- an expired lease: `that session is gone (its pool claim's lease expired,
  last renewed <N> min ago)`;
- no claim, or a claim of another user or RRID: `the host carries no pool
  claim of that session, unless that session is still testing`, since the claim
  cannot tell a live session from a dead one there;
- a claim without a lease (an older mtui wrote it), a lease whose age cannot
  be read, or a claim that is invalid or unreadable: `unless that session is
  still testing`, leaving the call to you.

The lease's age is the host's `date +%s` minus the claim file's modification
time, never this machine's clock. A process killed less than `[lock]
lease_age` ago still reads as live. When the RRID is the loaded update's, the
line keeps its `downgrade`/`uninstall` ending and adds the live clause only
for a live lease that is not this process's own. A history that cannot
be read (missing, a timeout) names nothing and never fails the connect.

The leftover warnings at teardown read only what the session recorded and run
nothing on the host; the history check at attach runs that one `tail`, and
only when it finds an open entry, the pool-claim read and, for a leased
claim, one `date +%s`.

### Leases

Every operation lock and pool claim mtui writes carries a lease: the comment's
last word is `lease=<instance>`, the per-process id `whoami` prints, so the
line still reads as `timestamp:user:pid[:comment]` to every older release. One
task per process renews all of them every `[lock] lease_age / 5` seconds (three
minutes by default) by running `touch -c -m` on the host, so the host stamps its
own clock and the line's bytes never change. It runs on its own connection,
outside every session and update, so a two-hour update keeps its lock. A host
where `touch` fails gets unleased lines instead.

A leased line is **live** while its file was modified within `[lock]
lease_age` by the host's clock (`date +%s` on the host minus the file's
modification time; the local clock is never used), **expired** after that, and
**unknown** when either cannot be read. Every mtui that reads leases judges a
leased line this way, also one run with `lease_age = 0`, which assumes the
default 900 s length. A live lease is never reaped, whatever its timestamp. An
unknown one falls to the timestamp rule below, and when the file's
modification time is known it must also be older than `stale_age` /
`pool_stale_age` by the local clock. An expired lease of your user's, from any
of your other processes, is reaped at the usual points (connect, `lock` waits,
pool claims) when `reap_stale` / `pool_reap_stale` is on, by a process that
leases itself; one with `lease_age = 0` never reaps a lease early. A pool claim
that this process took over still names the instance that wrote it; this process
does not reap it while it renews it. Another user's
expired lease is only reported: `lease expired` in `list_refhosts --free` and
`list_locks`, and the contention message points at `unlock --force`, because a
suspended laptop or a dropped VPN looks the same; it is reaped only once its
timestamp is past `stale_age` / `pool_stale_age`. An unleased line (an older
release's, or one written with `lease_age = 0`) keeps that timestamp rule alone.

**The lease protects a hold only from processes that judge leases.** Renewal
touches the file's modification time and never rewrites the line, so the
timestamp inside stays the time the lock was taken. A release without leasing
judges every line by that timestamp and reaps it once it is past its own
`stale_age` / `pool_stale_age` (one day by
default), however recently it was renewed. On a fleet that still has such
processes, an operation or claim held longer than that stale age can be reaped
under you, exactly as before leases existed. For such a long hold, raise
`stale_age` / `pool_stale_age` on every process that shares the fleet; a lease
alone does not cover it.

A leased operation lock belongs to its user and instance, not its PID, so equal
PIDs in two containers no longer collide. Reapers take turns under the
exclusive mutex file `<lockfile>.reap`: a reap re-reads the lock under it and
removes it in place only if its bytes and modification time are still those it
judged, so the lock's path is never free while a reaper works on it. A mutex
left by a reaper that died, or by a reap cut short (an `unlock --expired` sweep
past its deadline or cancelled, or an MCP job hard-aborted mid-reap), holds off
every other reaper on that host until it is cleared after 300 seconds by the
host's clock, and that reap is retried later. Older releases and `unlock --force` ignore the
mutex.

`list_refhosts --mine` lists the refhosts whose lock or claim your user holds,
with each lease's state, without attaching anything. `unlock --expired`
removes your user's expired leases on the `-t` hosts, or on every refhost, and
prints each line it removed as clean text, with a comment longer than 300
characters cut. It leaves the ones this mtui process itself renews.

By default, `lock`/`unlock` act on every enabled host of the active template; pass
`-t <host>` (repeatable) to scope either to a subset. Plain `unlock` releases
only the operation lock **this session took**: a lock it never took — another
user's, or a live sibling template's on a refhost shared inside the same
process — is left alone and reported `skipped`. A foreign lock points at
`list_locks` or `--force`; a sibling's is named as held by this mtui process and
is released from the template that took it. When another owner's lock has
replaced the one this session took, `unlock` leaves it alone and forgets its
own. `unlock -f` force-removes a lock held by another user or
session regardless of who took it. The forced removal of a reservation lasts
only until the next operation of the session that made it, which puts it back;
that session's own `unlock`, or its end, gives the reservation up. mtui also
reaps a pre-existing lock older
than `[lock] stale_age` on connect (almost always left over from a crashed
session), unless its lease is live. An expired lease of another mtui process of
your user is reaped whatever its age; see [Leases](#leases) for the full rules
and [Configuration](configuration.md) for `reap_stale`, `stale_age`,
`wait`, and `wait_poll`. The connect of
[`list_refhosts --free`](cli.md#list_refhosts) is a read-only survey, so it
never reaps. Its `lock` column reports one of `free`, `locked`,
`pool` (free but pool-claimed), `locked+pool`, `unreachable` (the host could
not be probed), or `unknown` (the probe never completed for it), followed by
who holds it: `since <time> by <user> : <comment>` for the operation lock and
`pool <RRID> since <time> by <user>` for the pool claim. `--json` carries the
raw probe state in `lock` (`free`, `locked`, `unreachable` or `unknown`) and
adds a `pool` key (the RRID the claim names, or `null` when unclaimed),
`lock_holder` (`user`, `since`, `comment`) and `pool_holder` (`user`,
`since`); each holder is `null` when nothing is held or the lock file is
invalid. `pool` and `locked+pool` are table-only labels.

A host that a template of this mtui process holds without a claim on the host
itself, for example after `unlock --pool`, is refused by any other template's
`add_host` and so counts as pool-claimed here too: the table reads `pool <RRID>
held by this mtui process`, or `pool another session's <RRID> held by this mtui
process` when the template is in another session, which can have loaded the same
update. In `--json` `pool` is that RRID and `pool_holder` has `this_process` and
`mine` set and `since` as `unknown`, whichever session holds the host.
`remove_host` or `unload` in that template frees it. The template you call from
is no exception: a host it holds shows as taken with and without its claim file,
in the listing and in `--summary`, although that template has it attached and
can go on using it.

`user`, `comment` and `pool` are text for display, in `--json` too: terminal
escapes and invisible characters are dropped, `user` is cut at 80 characters
and the other two at 300, and a `user` that this leaves blank reads
`an unknown owner`. A `comment` or `pool` left blank is `""` in `--json`; a
`pool` of `""` is still a claim, only `null` is unclaimed. Two different values
in the lock files can therefore read the same, so do not compare these fields
to decide who owns a lock; a holder's `mine` compares the user as read from
the host.

The whole probe is bounded by `[connection] probe_timeout` (default 30 s), and
each host gets a single connect attempt. A host not read in time is reported
`unknown`; a warning on the first line names how many, and `--json` puts the
rows in an envelope whose `probe` object carries `stopped` (`deadline` or
`cancelled`), `unresolved` and, for a deadline, `deadline_secs`. A cancel stops
the probe the same way and the call then reports `cancelled`. Over stdio, every
`mtui-mcp` client shares one session, so a probe still holds that session
until it ends.

### Product-Increment autolock

When testing a Product Increment (PI) and `[lock] pi_autolock` is enabled (the
default), mtui locks each reference host — with a comment naming the request —
as it connects, for the life of the loaded report; the lock is released when
the report is unloaded or the session quits, matching how every non-PI
report's pool claims already behave. A host added later with `add_host`
(including a pool-selected host, with no `-t`) is locked too, since the lock
comment is seeded on load and every connect path applies it. A drawn
testplatform host that someone else has locked is skipped, as described under
[pool selection](#reference-host-pool-selection). Any other host is attached
even if someone else holds the lock, or mtui cannot write it, and
`load_template` and `add_host` say so: `warning: <host>: attached without a
confirmed testing lock (<why>)`. Review actions
(`assign`/`unassign`/`approve`/`reject`) do not lock or unlock hosts
themselves. A [`reboot`](cli.md#reboot) clears `/var/lock`, so the per-host
testing lock is re-applied after the host comes back — through the same
re-apply as reservations and pool claims (see above), with the same lost-hold
reporting when another tester claimed the host in the gap or the re-take
failed.

### Assignment context on `assign`

After the assignment succeeds, [`assign`](cli.md#assign) prints best-effort
context from the TeReGen report API: the update's live priority and deadline
and, when the report already carries assignment state, who currently holds or
has decided each review group (one line per group). This is informational only
and never blocks the action — its absence can also mean the lookup simply
failed, and the server caches the state for a few minutes, so a line may lag by
up to ~5 minutes.

On OBS, `assign` first says what it took and then reads the request again,
printing the [`open QAM reviews:`](mcp.md#the-open-qam-reviews-line) line
straight from OBS. To test several groups, `assign --all-groups` takes every
open group review of a group you belong to, then one `approve` closes them all.

### Kernel export file names

A kernel [`export`](cli.md#export) saves each openQA job's install log as
`<host>-zypper-<arch>.log` and each LTP result as
`<host>-<arch>-<test>.json`. When several jobs of one export would write the
same file, each keeps its own file with the job ID inserted before the
extension (`<host>-zypper-<arch>-job-<id>.log`); a name only one job claims
never changes. Files from an earlier export are not deleted, so a plain
`<host>-zypper-<arch>.log` written before this naming existed can remain next to
the job-ID files.
