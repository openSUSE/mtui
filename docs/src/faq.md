# FAQ

## What is an RRID?

An **RRID** is the `project:kind:maintenance_id:review_id` identifier that names a
maintenance request across the SUSE ecosystem — for example
`SUSE:Maintenance:12345:678901`. It is parsed by splitting on `:` (empty tokens
dropped, so leading/trailing/doubled colons are ignored) into exactly four
positional components; more than four is rejected, and a missing component is a
parse error. This grammar and its errors are a stable contract with the rest of
the maintenance ecosystem.

The kind is one of:

- `Maintenance` (`M`), an OBS/IBS maintenance request:
  `SUSE:Maintenance:12345:678901`;
- `PI` (`P`), a Product Increment request: `SUSE:PI:16.0:1`;
- `SLFO` (`S`), a pull request of `products/SLFO`, its maintenance id the
  codestream of its base branch `slfo-<x.y>`: `SUSE:SLFO:1.2:7819`;
- `SLFO_Kernel` (`K`), a pull request of `products/SLFO_Kernel`, its
  maintenance id the codestream of its base branch `slfo-kernel-<x.y>`:
  `SUSE:SLFO_Kernel:1.0:420`.

The project `SUSE` may be written `S`, so `S:K:1.0:420` is
`SUSE:SLFO_Kernel:1.0:420`. The short forms are mtui's own: the long form is
what mtui prints, sends and writes to disk.

## How are SLFO_Kernel requests handled?

As SLFO pull requests: they load from TeReGen's report document (whose `kind`
is `slfo`), and `assign`, `unassign`, `approve`, `reject`, `comment`,
`show_diff`, `review_state` and the openQA and QEM Dashboard lookups act on the
pull request that document names. `review_state` also requires its base branch
to be `slfo-kernel-<x.y>`. `checkers` has no results for them.

Until TeReGen serves their report document, `load_template` relays TeReGen's
refusal and loads nothing, and `review_state` asks for the pull request URL,
which it reads without TeReGen. The kernel workflow is never chosen from the
kind: pass `load_template -k` or run `set_workflow kernel` when the update is a
kernel.

## Can I set the template directory without passing it every time?

Yes. Set `template_dir` under `[mtui]` in your config file, or export
`$TEMPLATE_DIR` (the built-in default reads it). See
[Configuration](configuration.md).

## Can I work on several updates at once?

Yes. Load more than one testreport and each is a *template* in the session:
`list_templates` shows the loaded set and `switch` changes the active one. A
command that acts on a template takes its scope from the command: read/annotate
commands (`list_*` other than `list_products`, `show_*`, `openqa_*`, `export`,
`checkout`, `comment`, …) cover every loaded template, and the rest act on the
active one (session-level commands
such as `list_templates`, `list_refhosts`, `updates` or `config` take no
template flag). Scope a
call with `-T <RRID>`/`--template <RRID>`, or fan out with `--all-templates`.
Under fan-out each template gets its own `=== <RRID> ===` banner. See
[Workflow concepts](concepts.md#fan-out-across-templates).

## Can I run mtui without loading a testreport?

Yes, for the commands that do not need one. `list_refhosts` searches the
reference-host inventory without a loaded template (and without SSH, unless you
pass `--free`, which connects to read each host's lock state). `run`, `reboot`,
`lock`/`unlock`, `put`/`get` and `reload_products` act on hosts you added with
`add_host`. `install`, `uninstall`, `prepare`, `update` and `downgrade` refuse
without a loaded template.

## Does mtui support SSH password authentication?

No — and it never will. mtui is **pubkey-only by design**: it authenticates from
your SSH agent, the `IdentityFile` entries of `~/.ssh/config` or `~/.ssh/id_*`.

## Can several testers use the same reference hosts at once?

Yes, but the locks are **advisory and fail-fast by default**. Every mtui on the
fleet writes the same `timestamp:user:pid[:comment]` layout, so sessions see one
another's claims — a pool draw skips a host whose pool claim or live
operation lock someone else holds (another mtui process of yours included), and
an install/update aborts with "Hosts locked" rather than waiting. That message
also names each host whose lock was taken first and then did not release. Raise
`[lock] wait` (default `0`) to poll for a busy host during pool arbitration;
`install`/`update` still refuse at once on a host someone else already holds.
Naming a held host explicitly (`add_host -t`) is refused with the holder's
RRID instead of attaching it, and a fresh remote claim blocks `-t` with no
override on that template: have the holding template run
`unlock --pool --force -t <host>`, or, if that mtui is gone, wait for the stale
reap. If that template
is loaded in the same mtui process (another session of the same `mtui-mcp` server
included), run `remove_host -t <host>` or `unload` there instead. A named host under
another owner's operation lock still attaches, and its lock-taking calls fail
until that lock is released.
There are two locks with that layout: the operation lock
(`/var/lock/mtui.lock`, PID-based, guards serialized zypper transactions) and the
pool-claim lock (`/var/lock/mtui-pool.lock`, RRID-based). Stale-lock reaping is
configurable under `[lock]` — see [Configuration](configuration.md).

## Where does mtui find the reference-host inventory?

From `refhosts.yml`, resolved by the ordered `[refhosts] resolvers` list
(default `https,path`): the HTTPS database (`[refhosts] https_uri`, cached with a
`https_expiration` TTL) and/or a local file (`[refhosts] path`). The file is
grouped by location on disk, but location is a legacy grouping — rows are merged,
flattened, and de-duplicated at load.

## How do I change the editor used by the `edit` command?

`edit` spawns your `$EDITOR` (`vim` when unset) on the controlling terminal.
Set it in your shell environment. When the loaded report is a JSON document, a bare
`edit` opens the document editor instead (see the next question); `edit FILE` always
uses `$EDITOR`.

## How do I fill in a report document by hand?

With a document loaded, `edit` opens a full-screen form over it, one tab per
section: `summary` (verdict and comment), `people`, `issues`, `testing` and
`review`, then `update` and `install`, which are read-only. `Tab`/`Shift-Tab`
switch sections, `Up`/`Down` move, `Enter` edits a field or opens a group,
`Left`/`Right` step an enum or yes/no field, `n` sets a field to null, `Ctrl-S`
saves and `q`/`Ctrl-C` quits (asking first when there are unsaved changes); `?`
lists the keys. On the `issues` tab, `a` (or Enter on the `new_issues`
row) files a bug you found (it asks for the id,
the title and an optional comment, and refuses an id that is not a bug number
after `bsc#`/`bnc#`/`boo#` or a Jira key after `jsc#`/`ijsc#`, such as
`bsc#pending`) and `d` deletes a bug you filed; pipeline issues
cannot be deleted.

Only the tester's answers are editable: verdicts, comments, issue
reproducer/status/comment, the title and comment of a bug you filed, the reviewer name and the review questions. Fields the
pipeline or `export` fills in are shown greyed. Every field is checked against the
report schema as you edit it, and `Ctrl-S` re-checks the whole document; a refusal
leaves the editor open on the offending field.

A save marks the document as edited but not uploaded — `commit` uploads it, and
`unload`/`regenerate` refuse to drop it without `--discard-authored`. The edited
document is also saved to `<template_dir>/<RRID>/document.uncommitted.json`, so it
survives the end of mtui: the next `load_template` of that RRID reports it, and
`--restore-uncommitted` brings it back while the server's copy is unchanged. While
such a copy waits, `edit`, `export`, `openqa_overview --export` and `request_review`
(before it posts to Slack) refuse, and a copy
another running mtui owns is never offered, overwritten or deleted. `regenerate` also
looks at the server's copy: in the REPL it asks before discarding tester content found
there or in the loaded document, and over MCP it refuses. `export` keeps the verdicts
and comments you entered under `testing.install` and `testing.regression`; it rewrites
only the install checks (with `-t`, only the selected hosts' rows) and the kernel results
block inside the regression comment. The editor needs a terminal on both stdin and
stdout.

## How do I export results into the testreport?

`export` authors the collected update data (and, for the openQA-sourced
workflows, openQA data) onto the loaded report document's `testing.*` sections and
writes the install logs to the report directory. A Manual export also fetches the
QEM Dashboard results into `testing.openqa`. The document stays local until
`commit` uploads it. Re-exporting updates the same sections in place.

TeReGen refuses an artifact above 16 MiB. `commit` and `export` gzip a `.log`
over that size in the install-log directory or `results/` to `<name>.log.gz`
and remove the plain file, and `commit` uploads the `.log.gz`; `checkers.log`
is never packed. A file still over the cap is refused, each one named with its
size. `commit` packs before its other checks can refuse, which is harmless:
packing again changes nothing.

A `Manual` export must run from the session that ran `update`: the before/after
package versions exist only in that process, so from any other session `export`
refuses rather than write a report with no verdict. `update` leaves a disabled
host out, so for one that tracks packages of the update the refusal gives the
`set_host_state` command that enables it first. `export` also refuses when no
package of the update is tracked for any selected host, for example because
the update ships packages for none of the products installed there; running
`update` does not change what a host tracks, but once the missing product is
registered on the host, `reload_products` makes the host track its packages.
`--allow-unverified` writes the unverified scaffold anyway.

## When is my committed report in SVN?

TeReGen stores an upload at once and commits it to its SVN mirror itself.
After each document upload mtui reads the mirror state once and prints it.
Every command that uploads the document does: `commit`, `approve --reviewer`,
`reject --reviewer`, `approve --override` (recording its reason in the
report comment) and `request_review` (recording the Slack review marker),
over MCP too. The line is `SVN mirror: commit pending`, `published`,
`disabled`, `state unknown` when TeReGen has no recent mirror commit
recorded, or the state TeReGen sent when this mtui does not know it. A failed mirror
commit prints a warning with the job and its error (TeReGen re-queues failed
commits itself, a few times), and so does a degraded mirror queue. A TeReGen
without the mirror endpoint gives `SVN mirror: mirror state unavailable (no
mirror endpoint on this TeReGen)`, and any other failed read names its cause;
the upload has still succeeded.

`commit --wait-published` then waits, reading every 10 s, until the mirror has
published this upload, at most `--publish-timeout` seconds (1 to 3600, 900 by default).
It fails on a failed mirror commit, on the timeout, on a `404` from the mirror
endpoint, on the fourth failed read in a row (a `503`, TeReGen being busy, is
retried without counting), and when TeReGen's document changed after your upload (someone else
wrote it), since the mirror state then no longer describes your copy. Ctrl-C
stops the wait; the upload stays stored. The wait is REPL-only: over MCP,
`commit` returns after the upload and `published_status` reads the same state,
so a client polls it instead of holding the template's lock while it waits.

## Where do OBS/Gitea credentials come from?

- **OBS/IBS**: from your `oscrc`, located like `osc` itself — `$OSC_CONFIG`, then
  `$XDG_CONFIG_HOME/osc/oscrc`, then `~/.oscrc`. There is no mtui-side path
  option; point `$OSC_CONFIG` at a non-default file. The API to act against is
  `[obs] api_url`.
- **Gitea**: the `[gitea] token` config option. It is treated as a secret —
  masked as `<set>` in `config` output and sent only in an `Authorization`
  header, never logged.

## Do I still need `osc` installed?

No. The QAM review workflow (`assign`/`unassign`/`approve`/`reject`/`comment`)
talks to the OBS/IBS API natively — no `osc` subprocess.

## How do I install packages the update newly introduces?

Feature updates often add packages that only exist in the test-update repository,
so `prepare` can't install them yet. Run `update --newpackage` to install the new
packages right after the update applies.

## Why does `prepare` (or `update`, or `downgrade`) refuse to run?

When the loaded report's metadata names no package versions, `prepare`,
`update` and `downgrade` refuse with an error rather than reporting `prepare
completed on <hosts>` over a no-op that installs nothing (#396). Check
`list_packages -w` and the report metadata; a host the fan-out cannot build a
command for (unresolvable release, no matching template) likewise fails the
run by name. That includes a SLES 16 host whose root mode could not be
determined, reported as `missing preparer: <host> (<product version>,
transactional-update.conf but root mode unknown)`.

A report with nothing to install is the other cause. TeReGen serves such a
minimal report for an update no product composes: it has no install targets
or products, and no test platform unless it names one. `load_template` says
so in a `note:` line that names the repositories TeReGen searched, as does
the `mtui -a`/`-k` startup load. A repository or reason that holds an `@` is
shown as `***@` and what follows its last `@`. On it `prepare`, `update` and
`downgrade` refuse with `<RRID> is a minimal report: no product composes this
update, so there is nothing to install; <command> ran nothing on any host`.
`add_host` without `-t` refuses too unless the report names a test platform
to pick a host for, and leaves the workflow as it was; `add_host -t <host>`
still attaches a host. `export`, `list_packages`, `list_versions`,
`show_update_repos` and `coverage` give the same reason when they have
nothing to export, list or check, and so do `set_repo -A` when it adds no
repository and `set_repo -A` or `-R` when there is no host to run on.
`list_metadata` has a `Composed` row reading `none (minimal
report with nothing to install: …)` unless the template was loaded stale;
`review_state` says the same in its `composed:` line and `updates --live` in
its `composed` cell, without loading the update, when the published report
is at the pull request head.

TeReGen replaces a minimal report with the full one once a product composes
the update, but only until an upload changes it. So `approve -r`,
`approve --override`, `reject --reviewer` and `request_review` refuse to
record anything on a minimal report whose loaded copy holds no tester
content yet, with ``… recording … would upload it, … Set the
verdict and `commit` first, or reload the template if it was committed
elsewhere``. Uncommitted edits that hold no tester content do not change
that: the refusal names them and ends at ``Set the verdict and `commit`
first``. While a saved copy of earlier edits is pending, the refusal is the
one that names `load_template --restore-uncommitted` and
`--discard-authored`. `commit --all-templates` over several templates skips
a minimal report with no tester content when it has no uncommitted edit and
no artifact to upload either, and
says so in a `skipped:` line; a `commit` of that template alone uploads it.
The MCP `report_statistics_sync` skips a minimal report whose TeReGen copy
holds no tester content. Any upload that stored an artifact or a changed
document on a minimal report then says in a `note:` line that TeReGen keeps it and will not
replace it. The note ends with what still gets the full
report: `regenerate --force`, or `regenerate --force --discard-authored`
when the report holds tester content or a pending saved copy, which that
discards. Once TeReGen's copy holds a verdict, a tester or a tester-filed
issue, TeReGen refuses `regenerate`, and the note says that instead. With
uncommitted edits and no saved copy pending mtui cannot tell whether
TeReGen's copy holds one, so the note names the `--discard-authored` call
and adds that TeReGen refuses it in that case.
A minimal report is approved
like any other: it needs a verdict and, under the manual workflow with
`[report] approve_check` on, the regression section, but no install section.

A refusal reading `<verb> refused: … review of <RRID> …` means you do not hold
the update's review: nobody holds it, another user does, or who holds it
could not be read. Take it with `assign` (`assign --all-groups` on OBS takes
every open group of yours), or have the holder unassign it, and run the
command again. After your own OBS `approve` you hold nothing; pass
`--allow-unassigned` for host work after that, or when OBS or Gitea cannot be
reached. See [Review hold check](concepts.md#review-hold-check).

When a host action completes on some hosts and fails on others, the command prints
`<verb> completed on <hosts>` for the hosts it completed on before it reports the
failure.

## How do `show_diff` and `analyze_diff` read an SLFO update?

On a Gitea-workflow update the product pull request's diff names no
package's spec, changelog or patches: it moves (or adds) one submodule per
package. mtui follows each moved submodule to its package pull request, which
the product pull request's description names on a `PR: pool/<repo>!<n>` line
(a line outside `pool/` is not followed), and reads that pull request's diff
from the same Gitea only when its head (or, once merged, its merge commit) is
the commit the submodule moves to and its `merge_base` is the commit the
submodule moves from, so the diff read is the whole move. A package pull
request merged by squash or rebase may have another `merge_base`; its diff is
then named as not starting where the product diff moves from, and not
reviewed. When the description names several pull requests of one package,
the first that passes both checks is read; a repeated line counts once, and at
most 4 are asked for, the next 10 named and the rest counted. At most 32
packages and 64 MiB of
package diffs are read for one product pull request: each read is capped at
what is left of the 64 MiB, and a package past either bound, or whose diff is
larger than what is left, is named as not reviewed. The text `show_diff`
prints is built from the diffs read and can be larger than they are.

With a report document the product diff is read live on every run and written
to `source.diff` in the report directory; the package diffs are not cached.
When the live read fails and that file exists, it is read instead under a
warning that it may be stale; with no file the command fails. A live read that
cannot be written there is still used, under a warning. A
report without a document reads the product diff from its checkout's
`source.diff`, and when a package pull request has moved past it, a warning
names that file.

`show_diff` shows the product diff, then each package diff under a
`==== pool/<repo>!<n> ====` line. `analyze_diff` reports on each package
diff as on an OBS `source.diff`: source archives deleted and added, patches
added and removed in the spec file, version changes and changelog references.

A submodule the product diff changes other than by moving or adding one
`Subproject commit`, a package with no `PR:` line, a pull request at another
commit or based on another commit, one Gitea does not find, and one that
cannot be read are each named on a `warning:` line first, saying that package's source was not reviewed. When no package diff
was read, or the product diff moves no submodule, both commands fail; when
some were read, they succeed and repeat those warnings at the end. A cancel
stops between package pull requests and names the package diffs read before
it. On an
OBS update nothing changes: `analyze_diff` on a `source.diff` without a spec
section still prints `No spec mentioned in source.diff` and succeeds.

## How do I control what `prepare` installs?

`prepare` has three switches:

- `prepare -f` / `--force` — force installation even on package conflicts.
- `prepare -i` / `--installed` — narrow the package list to what each host
  already carries (skip pulling in additional patchinfo packages). Each host
  still installs its own list in a single transaction.
- `prepare -u` / `--update` — enable the test-update repositories and install from
  there.

Independently of those switches, on a report whose metadata carries a
`binaries` block the list is narrowed per host to what that host's products
actually compose (base product plus addons). A host whose products compose
none of the list is failed by name rather than sent a list zypper will refuse
with "capability not found" (104); a host no product of which the metadata
names keeps the full list and logs a warning. An architecture a product
declares but the `binaries` block never mentions at all composes nothing
rather than falling back to the full list — it is treated as known-and-empty,
not unknown, so it gets the same named refusal as any other host whose
products compose none of the requested packages.

`update`'s own prepare narrows the same way, and a host it refuses is left out
of the patch — no prepare ran on it, so there is no package baseline to patch
— and named in the update's error instead of being patched anyway. `update`'s
own operation lock, repository add/remove and pre/post package version check
are scoped to the hosts that actually compose it, so a refused host draws none
of them either: it cannot contend the group's lock, have its repository
configuration changed, or block a composing peer's patch behind its own
unresolvable updater.

`update` also leaves out a host the update's repositories do not reach, on any
report: one whose products match none of them, one whose products could not be
read, or every host when the update has none. The prepare of a classic
maintenance report narrows nothing, and a host no product of which the
metadata names keeps the full list, so neither refuses it, yet the patch would
find nothing to install there and pass. Such a host is left out before
anything runs on it: no prepare, lock, repository change, patch or package
check. The update's error names it: `<host>: no repository of this update
matches the host's products (…); it was excluded from the update`, `<host>:
its products could not be read; it was excluded from the update`, or `<host>:
this update has no repository to add; it was excluded from the update`.

These exclusions cover the automatic rollback too. When a host that was patched
then fails its check, or a reachable host's reboot does not take effect, the
rollback reaches only the hosts the patch was dispatched to, so an excluded
host gets no lock, repository change, downgrade, history row or reboot from it.
When a peer's patch never ran, or a host does not reconnect after its reboot,
nothing is rolled back: the hosts the update completed on get the same finishing
steps as a successful run instead.

`prepare -u` fails such a host by name too, on any report: no test repository
would be added to it, so its install would draw only on the repositories it
already had. It is left out before anything runs on it (no preparer lookup,
lock, repository change or install), so neither a missing preparer nor another
tester's lock on it can fail its peers' prepare. The other hosts are prepared,
and the prepare's error names it: `<host>: no repository of this update matches
the host's products (…); nothing was installed`, `<host>: its products could
not be read; nothing was installed`, or `<host>: this update has no repository
to add; nothing was installed`. It is named even when a peer stops the prepare
first (a missing preparer, another tester's lock, a failed repository add), in
one `prepare failed on <hosts> (…)` summary with the error that stopped it.

## Can I run a command on only some of the connected hosts?

Yes — temporarily disable the rest with `set_host_state`, then re-enable:

```
set_host_state -t hostA -t hostC disabled
run zypper lr            # runs only on the still-enabled hosts
set_host_state enabled   # re-enable all
```

`run` sends nothing to a `disabled` host; the `reboot` command still reboots it.

## Can I export the update log from a specific refhost?

Yes: `export -t <host>`. It rewrites that host's install check and keeps the
rows of every other host already in `testing.install.checks`, a host no longer
connected included, so a host tested after the others were exported can be
added on its own; the answer names the hosts whose rows it kept. By default
`export` writes the collected data for every host in the list — including
disabled ones — and drops the row of a host no longer connected (the answer
names it), so to keep a temporarily-added host out of the report,
`remove_host -t <host>` before exporting.

The rows are a record of testing: they do not decide which hosts a later load or
`add_host` picks (see [pool selection](concepts.md#reference-host-pool-selection)),
and loading a report leaves them as they are. A later session may therefore draw
other hosts than the recorded ones. Its `export` without `-t` then drops the rows
of the recorded hosts it did not connect, while `export -t` keeps them, so rows
can accumulate across sessions without adding hosts to the next one.

## Why doesn't `put *.rpm` upload anything?

Inside the REPL nothing expands the `*`, so `put` looks for a file literally
named `*.rpm` and errors with `File *.rpm not found`. That is deliberate, not
a gap ([#399](https://github.com/openSUSE/mtui/issues/399)): `put` pushes to
**every enabled refhost in the group**, which is exactly where an over-broad
pattern does damage, so mtui refuses to guess how wide a pattern was meant to
be. To upload several files, `put` the directory containing them (it is
walked recursively), or expand the glob in your own shell before invoking
mtui.

## Where are the per-host install logs stored?

Under the loaded report's directory, in `template_dir/<RRID>/install_logs/`. The
file names depend on the workflow: a Manual export writes `<host>.log` (one file
per refhost), an Auto export `<distri>_<version>_<arch>[_<flavor>].log` (one per
openQA job), and a Kernel export `<host>-zypper-<arch>.log`, where `<host>` is the
last segment of the openQA instance URL and jobs that would write the same name
get `-job-<id>` inserted before the extension. The `install_logs`
sub-directory name is configurable under `[mtui]`; see
[Configuration](configuration.md).

## Where are the command logs kept?

In `command_logs/<RRID>.jsonl` under the data directory
(`$XDG_DATA_HOME/mtui`, or `~/Library/Application Support/mtui` on macOS; see
[Configuration](configuration.md#file-resolution)), one JSON line per command
a host ran, appended after each command. Loading the update reads them back,
so `show_log`, `{{log:}}` references and `report_check` still answer for a
host after `remove_host`, `unload`, `regenerate` or a restart. The files are
private (mode 0600), never uploaded, and deleted once untouched for 90 days.
Command output is stored there as the host printed it, for 90 days after the
last write, with only `scheme://user:pass@` URL userinfo masked. Set
`keep_command_logs = false` under `[mtui]` to keep logs in memory only.

## What does Ctrl-C do?

It depends on whether a command is running.

At the prompt, Ctrl-C clears the line you were typing and reprompts. It never
exits mtui — use `quit`, `exit`, or Ctrl-D for that, so the session's hosts are
unlocked and closed on the way out.

While a command is running, the first Ctrl-C asks it to **stop at its next
checkpoint**. Every path releases the hosts' operation locks on the way out, so
nothing is left behind — but how soon the command stops depends on where its
checkpoints are:

- `update` checks between its steps, and for the last time just before the point
  of no return: once the patch command has been dispatched the update runs to its
  end (rolling back on failure) rather than leaving a half-applied update behind.
- `prepare --installed` checks before and after its installed-package probe,
  and stops without installing anything.
- `downgrade` checks once, before its transaction, on every host.
- `reload_products` checks before each host; a host already reloading finishes
  or times out first, and the reply names the hosts it reloaded and those it
  did not reach.
- A command applying to several loaded templates stops at the next template
  boundary, and reports how many it got through.
- `load_template` stops while it waits for TeReGen: for a report that is still
  being generated, and for the regeneration of a stale template. Nothing is
  loaded; a regeneration it had already requested keeps running on the server,
  and the reply says so.
- `install`, `uninstall`, `run`, and `reboot` finish the host operation already
  under way first, then stop.

A command that *did* stop at a checkpoint reports `error: cancelled`, naming what
it completed first where it can. A command with no checkpoint left to reach
simply finishes and reports normally — the cancel arrived too late to change
anything, and saying "cancelled" would be a lie about work that was in fact done.
Two long waits are their own case: `request_review --watch` and `regenerate`
stop watching and tell you so (the review request stays posted, the
regeneration keeps running on the server), and both count as success. Once
`regenerate` has seen the regeneration finish, a cancel while it loads the new
report is a cancel like any other: `error: cancelled`, saying the report was
regenerated but not reloaded. Either way the session stays usable — the next
command starts with a clean slate.

A second Ctrl-C **force-quits** (exit status 130). This is the escape hatch for a
host that has stopped responding, and it comes at a cost: the running command is
abandoned where it stands and the teardown is skipped, so the operation locks it
holds and the pool claims of the loaded updates are left behind. Your command
history is still saved. mtui reports this as an error; `unlock -t <host> --force`
and `unlock -t <host> --pool` release them once the host is attached
(`add_host -t <host>` with no update loaded).

Ctrl-C during the **teardown** behaves the same way but cancels nothing: the
teardown is what releases the pool claims and closes the hosts, so it always runs
to completion. A press there warns that it is in progress, and a second one
force-quits, leaving the operation locks and pool claims not yet released, with
the same error and cleanup.
This holds however you asked to leave: Ctrl-D and a typed `quit`/`exit` dispatch
the same teardown and get the same protection.

Two carve-outs. Ctrl-C during the **initial load** at startup (`-a`/`-k`/`--sut`,
before the first prompt appears) still exits immediately, without teardown. Any
locks or pool claims that partial load had already taken need
`unlock -t <host> --force`/`unlock -t <host> --pool` on the host, attached with
no update loaded, as after any crash.

And in a **non-interactive (piped) session** — mtui reading commands from a pipe
rather than a terminal — there is no line editor holding the keyboard, so a
Ctrl-C arriving between commands is queued and then discarded when the next
command starts: it interrupts nothing. Interrupt such a session with a signal to
the process (`kill -INT`) *while a command is running*, or end it with `kill`.

`SIGHUP` (the terminal closed) and `SIGTERM` (a plain `kill`) end the session
through the same teardown as `quit`: a running command is cancelled at its next
checkpoint first, as on the first Ctrl-C, then the pool claims and operation
locks are released and mtui exits with 129 (`SIGHUP`) or 143 (`SIGTERM`). A
repeated `SIGHUP`/`SIGTERM` does not force-quit; a second Ctrl-C still does,
and `SIGKILL` skips the teardown. A host command already under way, such as
`run`, finishes before the teardown starts, so a supervisor that kills after a
short grace period (a container stop allows 10 seconds by default) can cut the
teardown off and leave the locks behind. Once a signal has arrived, a
command-timeout question ("keep waiting?") is answered no without reading the
terminal; one already on screen when it arrives still waits for its answer, or
for the terminal to close. If the terminal fails while mtui waits for the next
command, the same teardown runs before mtui reports the error. Signals during
the initial load (`-a`/`-k`/`--sut`) still end mtui at once, without teardown.
Signals that arrive while `shell` or `edit` holds the terminal are not acted on
until that command returns. An unresponsive host cannot hold the teardown:
releasing its pool claim and closing it each give up after 45 seconds, and mtui
names the host. The close retries the hung release, so each loaded template
can take up to 90 seconds, and templates are torn down one after another. The
claims and locks left on the host need `unlock --pool -t <host>` and
`unlock --force -t <host>` once it answers again and is attached
(`add_host -t <host>` with no update loaded).

## How do I remove a dangling lock left by a crashed session?

`list_refhosts --free` shows who holds each lock, since when, and its comment,
without attaching the host. A session that ends normally — `quit`, Ctrl-D,
`SIGHUP` or `SIGTERM` in the REPL, or any end of an `mtui-mcp` session — removes
its own locks, commented or not, so a lock that outlives its session means that
session crashed, was force-quit or was killed (`SIGKILL`, a container stop)
before its teardown reached the host.

Attach the host with no update loaded (`add_host -t <host>`) and run
`unlock -t <host> -f` (force) to remove a lock left by another user or session.
A reservation (`lock -c`) of a session that is still running comes back with
that session's next operation. Without `-t`, `unlock -f` removes the locks of every
enabled host, those other testers still use included. mtui also reaps locks older than
`[lock] stale_age` automatically on connect, unless their lease is live, and an
expired lease of another mtui process of your user whatever its age (see
[Leases](concepts.md#leases) for the full rules and
[Configuration](configuration.md) for the settings); `unlock -t <host> -p -f`
removes a pool claim instead of the operation lock.

## Which update should I pick up next?

`updates` lists the queue live from the TeReGen API, sorted by priority. By
default it shows the actionable pickup queue — **unassigned** updates that are **in
testing**. Widen or filter it:

```
updates --review-group qam-sle --limit 5
updates -G qam-sle -G qam-teradata                           # either group, one query
updates --mine                # assigned to your oscrc or Gitea login
updates --status all          # every status and assignee
updates -F Rating -F 'Assigned Roles' -F 'Unassigned Roles'  # osc-qam field names
updates --json                # the raw TeReGen rows, for scripting
updates --embargoed yes       # only updates the QEM Dashboard marks embargoed
updates --live --limit 10     # the shown rows checked against Gitea and OBS
```

TeReGen's record lags the review gate: an update whose verdict was already
given can still be listed in testing, and an assignment can be missing or name
someone else. `--live` reads each shown row (after `--limit`/`--offset`) the
way `review_state` does — the Gitea or OBS gate plus the template status per
row, four rows at a time — and adds its `owner`, `gate`, `since`, `created`,
`template` and `composed` (the products composing an SLFO update's binaries,
`n/a` for a maintenance or PI one; it ignores architectures, ends
`(<n> built binaries not composed)` when the report names binaries no product
composes, a minimal report's cell included, or `(every built binary composed)`
when it names none; a known cell with neither is a report that does not say which
those are, as a `note:` line under the listing then says). A missing template reads `missing (<code>): <error>` when
TeReGen gave a code for the failed generation job, such as `no_qa_rpms`;
for that one `review_state` also names the repositories TeReGen searched.
The rows are judged and listed like this:

- `-G` lists a row in any of its groups, so with `-G` a row is judged on the
  `-G` groups its own review groups also name (all `-G` groups when the row
  names none); without `-G`, on the qam groups TeReGen lists it for. Groups
  compare ignoring case, as Gitea logins do. Automation groups (`qam-auto`,
  `qam-openqa`) never count, and `--live` refuses a `-G` that names one,
  before any request. A pull request is read for each judged group (for
  `qam-sle` when there is no `-G` and the row names no qam group). The row is
  concluded only when every one of them was read: a group the read does not
  return fails the row.
- A row's verdict is no longer owed when every judged group gave it
  (approved, changes requested or accepted, a verdict outranking a closed
  pull request), or when the OBS request left review. In the default
  unassigned view and with `--mine` such rows are dropped, and a `dropped N
  rows …` line counts them by reason and says how to list them. With
  `--assignee`, `--all-assignees` or another `--status` every row stays, with
  its gate.
- A group with no review (a team request alone included) is not a verdict,
  and groups that disagree are not one either: such a row is listed under
  `Not concluded`, never dropped and never free.
- In the unassigned view a row whose live read names any holder (an unnamed
  or disputed one included) is listed apart under `Held, though TeReGen lists
  them unassigned`: a row is unassigned only when TeReGen and the live read
  both say so. With `--mine` a row the live read does not give to one of your
  logins is listed apart the same way.
- A row whose live read fails (any source, the template status included) is
  listed apart under `Live read failed` with `?` and the reason; the list
  prints, then the command fails naming those rows. With `-F`, a row whose
  OBS fields cannot be read shows them `unavailable` and fails the command
  after the listing too. A cancel, of the shown rows or of the untracked list,
  prints the rows already read and starts no `-F` read; the summary line says
  the shown-row read was cancelled only when it was.
- With `[gitea] pulls_repo` set, `--live` also lists the open pull requests
  of that repository that request the review of a judged group (the `-G`
  groups, else `qam-sle`; logins compare ignoring case) and that TeReGen's
  testing list, all assignees and all groups, has no row for. A pull request
  is paired with an SLFO row by its number, the row's review id, which
  assumes every SLFO update is a pull request of that one repository (every
  SLFO document mtui has seen is). A pull request TeReGen tracks under
  another status is therefore listed too: the heading says "not in TeReGen's
  testing list", not "untracked by TeReGen".
- With `[gitea] kernel_pulls_repo` set (`products/SLFO_Kernel`), `--live`
  lists that repository's open pull requests the same way, as a second list
  under `Untracked (kernel)` with its own `untracked kernel list` line, after
  the first. Pull request numbers are per repository, so an SLFO row never
  keeps a kernel pull request of the same number out of it; a
  `SUSE:SLFO_Kernel` row keeps its own. TeReGen's testing
  list is read once for both lists; a kernel listing that fails, or a cancel
  before it, is reported like the first list's. Without the setting the text
  listing does not mention it.
- Each candidate is read like a shown row, newest first; one whose verdict
  was already given is dropped and counted, the rest are listed under
  `Untracked`. Drafts are not part of the list; how many were skipped is
  said. Reading stops once exactly 20 candidates still owe a verdict, or 60
  were read (a given verdict does not use up the room of an owed one), and
  the line counts the candidates not read. An untracked pull request whose
  live read names a holder is still listed, under `Untracked` with its owner,
  in the unassigned and `--mine` views too.
- The listing asks Gitea for the oldest pull requests first, so one opened
  while the pages are read is appended instead of shifting them, and reads at
  most 30 pages of 50 within one source's time budget; past that cap the
  newest pull requests are the ones not listed. A list cut short by the page
  cap, a pull request listed twice, Gitea's `X-Total-Count` changing between
  pages (a pull request closed while they are read hides one) or falling short
  of what was listed, or a page with neither a `Link` header nor a count says
  `PARTIAL` and why. A listing that fits on one page comes without a `Link`
  header, and the count settles it. A listing or a TeReGen testing list that
  cannot be read is "unknown, not empty" and fails the command after the
  output; a cancel, while listing or reading, says how far it got and leaves
  the list "unknown, not complete". Without the setting `--live` says the
  untracked list was not read and why.
- With `--embargoed` (or `-F Embargoed`) the embargo filter runs first, as in
  the plain listing: before `--limit`/`--offset` and the row budget, so a row
  it drops costs no live read. The default layout then shows
  `embargoed=<state>` before the live cells; a filter that leaves no row
  prints its message where the queue would be and still reads the untracked
  list; and a dashboard that cannot be read fails the call after the
  listing, ahead of any live failure and of a cancel. An untracked pull
  request has no queue row to pair with a dashboard incident, so its state is
  `unknown`: `--embargoed yes` or `no` leaves the untracked list unread and
  says why, while `unknown` and `all` read it and show that state.

`--live --json` prints one document, `{"summary", "rows", "held",
"unsettled", "live_failed", "dropped", "untracked", "notes",
"truncation"?}`; `untracked` holds its `status` (`not_read`, `complete`,
`partial`, `failed`, `cancelled`), the `reason`, the counts (`open_read`,
`open_total`, `candidates`, `drafts`, `read`, `not_read`), its `rows` and its
`dropped`. Each row carries a `live` object: its `standing` (`owed`,
`held`, `given` or `unsettled` with a reason, `failed`), the six cells as
the row shows them (unknown is `null`, nothing is `"none"`), the typed read
under `review` (its `composition` without the `groups` and a missing
`template` without its lists, which `review_state` serves), and its
`failures`.

`--mine` asks for the logins your review actions are recorded under: the
`user` of the oscrc section for `[obs] api_url` (read even when the section
has no usable `sshkey`, so a password or keyring oscrc works) and, with
`[gitea] token` set, that token's Gitea login. It never asks for the local
session user (`[mtui] user`), so a Gitea assignment recorded under that name,
which `assign` falls back to when it cannot resolve the token's owner, needs
`--assignee`. When one of the two sources fails, a `note:` line names that source and why,
and the other login is listed alone; under `--json` that fails the call
instead, and with neither login there is nothing to list. An empty answer
names the logins it asked for.

`-F` accepts the field names `osc qam list -F` uses — case-insensitively, with
spaces, hyphens and underscores treated as equivalent: `ReviewRequestID`,
`Incident Priority`, `Rating`, `Category`, `Status`, `Kind`, `Deadline`,
`Assignee`, `Assigned Roles`, `Unassigned Roles`, `Title`, `URL`, `Products`,
`SRCRPMs`, `Bugs`, `Creator`, `Package-Streams`, `Issues`, `Comments`,
`Embargoed`. `Embargoed` is the QEM Dashboard's embargo flag, read from its
incident list once for the whole table and only when asked for (`-F
Embargoed` or `--embargoed`): `yes`, `no`, or `unknown (<reason>)` — no
paired incident, no boolean flag, or a dashboard that could not be read, in
which case the listing opens with a warning and the command fails after it.
`--embargoed yes|no|unknown|all` filters on it before `--limit`/`--offset`
(`no` never matches an unknown row) and, with `--json`, adds
`qem_embargoed`/`qem_embargoed_reason` to each row. A Maintenance row is
paired by its maintenance id, an SLFO row by its review id as a git pull
request number within the repository its `URL` names when that is a pull
request URL of the same number on the configured Gitea origin (`[gitea]
url`); otherwise (pull request numbers repeat across repositories) the number
must be unique on the dashboard and share a package with the row's `SRCRPMs`.
A Product Increment is always `unknown`. `list_metadata` shows the same flag
first for a loaded update. `Package-Streams`, `Issues` and `Comments` are not in the TeReGen
queue listing: they are read live from OBS per shown row (after
`--limit`/`--offset`), so narrow large queues with `--limit`. SLFO rows render `n/a` there (their review ids are Gitea PR
numbers, not OBS requests); a row OBS refuses renders `unavailable` in all
three, and an unreadable comments document renders `unavailable` for
`Comments` while the row's packages and issues still print; comments are terminal-sanitised and capped to
the newest five per row with the omitted count marked. `Unassigned Roles`
renders `n/a` when it cannot be answered honestly: on any row served
without review groups or without assignment data, where "every group open"
would be indistinguishable from the truth. `--json` and `-F` are mutually
exclusive, and `Assignee`/`Assigned Roles` are refused under any `--status`
other than `testing`, where TeReGen omits the assignment data they would
render.
