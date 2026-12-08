# `check_hosts` probes — provenance

## Captures

On 2026-11-29 the four probe commands were run read-only (over plain ssh: no
mtui, no lock, no zypper) on three x86_64 reference hosts: a SLES 15-SP6, a
SLES 12-SP5 and a SLES 16.0 host. Their stdout is kept byte for byte:

| file | host | command | exit |
|---|---|---|---|
| `sles15sp6_rpm.txt`, `sles12sp5_rpm.txt`, `sles160_rpm.txt` | each | `LC_ALL=C rpm -q --queryformat "%{Name} %{Version}-%{Release}\n" -- zypper rpm no-such-package-xyz` | 1 |
| `sles15sp6_df.txt`, `sles12sp5_df.txt`, `sles160_df.txt` | each | `LC_ALL=C df -Pk /` | 0 |
| `sles15sp6_systemctl.txt`, `sles12sp5_systemctl.txt` (empty: nothing failed) | 15-SP6, 12-SP5 | `LC_ALL=C systemctl --failed --no-legend --plain --no-pager` | 0 |
| `sles160_systemctl.txt` (one failed unit) | 16.0 | the same | 0 |
| `sles15sp6_repos.txt`, `sles12sp5_repos.txt`, `sles160_repos.txt` | each | the `test_repositories` script | 0 |

The repository captures hold 23, 8 and 2 section headers, one per `.repo`
file, every one at column 0 with nothing after the `]`. They include
permanent aliases such as `SLES:15-SP6::update`,
`sle-module-basesystem:15-SP6::pool`, `qa:16.0::pool` and the third-party
`zabbix-official`; none is an `issue-…:p=…:…` alias, and the check counts them
as listed without reporting any.

## What each reading rests on

| check | command sent | status | what the reading rests on |
|---|---|---|---|
| `packages` | `LC_ALL=C rpm -q --queryformat "%{Name} %{Version}-%{Release}\n" -- <names>` | **verified** on the three hosts | the installed `name version-release` line and the `package X is not installed` line `PackageQuerier` already parses (shared constant `RPM_QUERY`); every queried name must be answered |
| `root_space` | `LC_ALL=C df -Pk /` | **verified** on the three hosts | the POSIX `df -P` format: a header naming `1024-blocks`, one row ending in `/` |
| `failed_units` | `LC_ALL=C systemctl --failed --no-legend --plain --no-pager` | **verified** on the three hosts | nothing failed: exit `0`, empty stdout (15-SP6, 12-SP5, the latter with systemd 228); one failed unit: one line, unit name first, no bullet, no legend, exit `0` (16.0) |
| `test_repositories` | `LC_ALL=C sh -c '…'`: a marker for a missing `/etc/zypp/repos.d` or for no `*.repo` file, else `grep -h -e "^\[" -- /etc/zypp/repos.d/*.repo` | **verified** on the three hosts | libzypp's `.repo` INI files, whose `[section]` names are the repository aliases (zypper(8), FILES `/etc/zypp/repos.d`); one header per file at column 0 on all three |

Still unverified: SLE 11, transactional hosts (SL Micro, SLES 16 with a
read-only root), architectures other than x86_64, and two or more failed
units in one answer. The captures did not compare the section names with
`zypper -n lr`, since no zypper was run.

Any other exit code, a probe that could not run or timed out, output marked
truncated, and output that is not one of these shapes is `unknown`. For
`test_repositories`: a missing directory is `unknown`, no `*.repo` file is
`ok` ("no repositories"), and an unreadable file (grep exits `2`) or files
without any section header (grep exits `1`) are `unknown`.

## What "read-only" means, and the ZYpp lock

The check takes neither the operation lock nor a pool claim, writes no
history row, records nothing in mtui's host log (so neither `show_log` nor
`export` sees the probes), and changes no package or repository. Its three
zypper probes run last and take the ZYpp lock while they run; mtui's own
update script sets no `ZYPP_LOCK_TIMEOUT` and does not wait for that lock.
So before them the operation lock `/var/lock/mtui.lock` is read (never taken,
written or reaped): where another session holds it, or the file is present
but unreadable, the zypper probes are not sent and the three checks are
`unknown`, naming the holder. That keeps them off a transaction already under
way; a `zypper -n patches` or `zypper -n in` of another tester that starts
within the probe window still exits `7` and fails their `update` or
`prepare`.

## Hand-written fixtures

Besides the captures above, these test inputs are hand-written:

| fixture | written from | unverified |
|---|---|---|
| `rpm -q` lines `<name> 1.0-1` and `package <name> is not installed` | the captured line shapes | the version strings are placeholders |
| `error: cannot open Packages database in /var/lib/rpm` (exit 1) | memory of rpm's wording | the wording and the exit code; the test only needs "no answer for the queried names" |
| other `df -P` rows (thresholds, malformed rows) | the captured header and rows | — |
| `kdump.service loaded failed failed …`, `● snapper-boot.timer …` | the captured one-unit line; the bullet is from memory | two units in one answer, and whether a bullet ever appears under `--plain` |
| `0 loaded units listed.` | memory of systemd's legend | that `--no-legend` suppresses it |
| `Failed to list units: Access denied` on stderr with exit 0 | invented to pin "stderr makes it unknown" | that systemctl ever does this |
| `[repo-oss]`, `[issue-SLES:15-SP5:p=1:2]` section lines | the captured header layout and `issue_alias`'s alias scheme | an `issue-…` alias on a real host (none was configured on the three) |
| `grep: x.repo: Permission denied` | memory of GNU grep's wording | the text; the tests treat every non-zero exit alike |
| `zypper lp` tables with a row's status changed to `applied`, a cell dropped, or no row; a one-row table | the captured 15-SP6 table | that zypper prints any of them |
| `1 Problem:` after zypper's progress lines (exit 0) | invented, to pin "no satisfied line is unknown" | the broken-dependency text |
| `Reboot is suggested.` with exit `102` | invented | the text; only the exit code is read |
| get-default `ID 3841 … /190/snapshot`, a mount line without `subvolid=` or on `/home`, an extra `rootfs / rootfs rw,subvolid=5` entry before the captured one, `ERROR: not a btrfs filesystem`, `sh: btrfs: command not found` with `127` | the captured SL Micro lines | a pending snapshot on a real host, and every error text |
| operation lock files `1700000000:alice:4242:their update` and `garbage` | the lock wire format (`tests/lock_format.rs`) and an unparseable line | — |
| `Unknown command 'needs-rebooting'` alone, or with an extra line, or with exit `1` | the captured SLE 11 answer | that zypper ever prints them |
| any probe with an exit other than the ones read | — | no single exit code is presented as fact: the tests check "any other exit is unknown" over many values |

## Kernel flavours

`packages` accepts the removal guard's kernel flavours plus `kernel-pae`,
`kernel-ppc64`, `kernel-xen`, `kernel-bigsmp`, `kernel-trace` and
`kernel-ec2` (SLE 11's, named in the maintainer's review of the change). The
guard's own list is unchanged.

## Checks that do not apply

`failed_units` is not sent to SLE 11, which has no systemd, and is listed per
host as not checked; it does not make the host `unknown`.

## Captures of 2026-12-06: `dependencies`, `patches`, `reboot`

Run read-only over plain ssh with `LANG=C LC_ALL=C` exported (the probes
send `LC_ALL=C`), no TTY, on real reference hosts: SLES 15-SP6 x86_64
(read-write root, zypper 1.14.101, three needed patches), SL Micro 6.1 x86_64
(read-only root, zypper 1.14.101, transactional-update 4.8.4) and SLES 16.1
x86_64 with a read-only root (zypper 1.14.101, transactional-update 6.1.1);
the same outputs were seen on a SLES 16.0 host. Stdout is kept byte for
byte, except that the capture tool dropped trailing empty lines. Stderr was
empty in the 15-SP6, 16.x and SL Micro rows; the SLE 11 and 12 captures and
the locked capture merged stdout and stderr, so for those rows which stream
carried the text is not shown (the SLE 11 `needs-rebooting` match accepts
either):

| file | system | command | exit | trimmed |
|---|---|---|---|---|
| `sles15sp6_verify.txt`, `slmicro61_verify.txt` | 15-SP6, SL Micro 6.1 | `zypper -n --no-refresh verify --dry-run` | 0 | nothing |
| `sles15sp6_lp.txt` (three needed patches) | 15-SP6 | `zypper -n --no-refresh lp` | 0 | nothing |
| `slmicro61_lp.txt` (none needed) | SL Micro 6.1 | the same | 0 | nothing |
| `sles15sp6_needs_rebooting.txt`, `slmicro61_needs_rebooting.txt` | 15-SP6, SL Micro 6.1 | `zypper -n needs-rebooting` | 0 | nothing |
| `sles15sp6_lp_locked.txt` | 15-SP6 with another zypper holding the lock | `zypper -n --no-refresh lp` (`verify --dry-run` and `needs-rebooting` printed the same) | 7 | nothing |
| `slmicro61_root_mount.txt`, `sles161_root_mount.txt` | SL Micro 6.1, 16.1 read-only | `grep -E ' / ' /proc/self/mounts` | 0 | nothing |
| `slmicro61_get_default.txt`, `sles161_get_default.txt` | the same | `btrfs subvolume get-default /` | 0 | nothing |
| `sles12sp5_verify.txt` (an empty line before the verdict; SLE 11 SP4 printed the same bytes) | SLES 12-SP5 x86_64, zypper 1.13.67 | `zypper -n --no-refresh verify --dry-run` | 0 | nothing |
| `sles11sp4_needs_rebooting.txt` | SLES 11-SP4 x86_64, zypper 1.6.326 | `zypper -n needs-rebooting` | 2 | nothing |
| `sles11sp4_lp.txt` (five columns, the table runs to the end of the output, no summary line) | SLES 11-SP4 x86_64, zypper 1.6.326 | `zypper -n --no-refresh lp` | 0 | the last five of the ten rows dropped; the rest kept byte for byte |
| none (no test reads it; captured 2026-12-07 on a real reference host): `/usr/bin/timeout`, `timeout (GNU coreutils) 8.12`, package `coreutils-8.12-6.25.32.33.1` | SLES 11-SP4 x86_64 | `command -v timeout`; `timeout --version`; `timeout 5 true`; `timeout 1 sleep 3` | 0; 0; 0; 124 | not stored |
| none (no test reads it; captured 2026-12-08 on a real reference host) | SLES 11-SP4 x86_64, coreutils 8.12 | `timeout --kill-after=1 1 sleep 3`; `timeout --kill-after=1 1 sh -c 'trap "" TERM; sleep 5'` (a child that ignores SIGTERM), each run by bash as a command line | 124; 137, reported by bash, which printed `bash: line 1: <pid> Killed timeout …` for `timeout` itself | not stored |

Each zypper command below is sent inside `LC_ALL=C sh -c 't=; if command -v
timeout >/dev/null 2>&1; then t="timeout --kill-after=5 50"; fi; $t zypper …;
exit $?'`, so it runs under `timeout` where the host has it (SIGTERM after
50 s, SIGKILL 5 s later) and as plain zypper where it has not; the output and
exit code are zypper's either way, except that exit `124`, GNU `timeout`'s
documented code for a command it stopped (captured above), is `unknown`
naming the timeout, and `137` is `unknown` with the exit code. The SIGKILL
reaches `timeout` too (the row above: the shell reported `timeout` itself as
killed), so `137` is the shell's code for a child killed by SIGKILL, not
`timeout`'s: zypper is not the shell's last command, so the shell does not
exec it and outlives `timeout` to report it. That is derived from shell
semantics and a local test with a `timeout` stub that SIGKILLs itself
(`a_zypper_probe_whose_timeout_is_killed_exits_137`, run by the local
`/bin/sh`); the probe itself was not run into the SIGKILL on a host.
`--kill-after` runs on SLES 11-SP4 (rows above); a ZYpp lock was not checked
after a probe was stopped. SLES 11-SP4, the oldest host, has GNU
`timeout`, so the fallback is for hosts outside the captured set.

| check | command sent | status | what the reading rests on |
|---|---|---|---|
| `dependencies` | `LC_ALL=C zypper -n --no-refresh verify --dry-run` | **verified** satisfied, lock held | `ok` only on exit `0` with `Dependencies of all installed packages are satisfied.` as the last line; exit `7` is `unknown` naming the held lock; anything else is `unknown` with the exit code and zypper's first line past its progress lines. The plain form is read rather than `-x`: both carry the same closing message, and the plain one is what zypper prints for a lock too. |
| `patches` | `LC_ALL=C zypper -n --no-refresh lp` | **verified** none and three needed (15-SP6), needed on SLE 11 SP4, lock held | `No updates found.` is `ok`; otherwise one table (a header with a `Status` cell, a `-`/`+` rule, then rows up to the first empty line or the end of the output, where SLE 11's table ends), every row with the header's cell count and `needed` as its status, is `warn` with the row count. Exit `0` in both cases, so the count comes from the table, not the exit code. The plain table is read rather than `-x lp`, whose XML carries every patch's full description (about 30 lines per patch on 15-SP6) and could reach the output cap on a host far behind. |
| `reboot` (read-write root) | `LC_ALL=C zypper -n needs-rebooting` | **verified** not needed (15-SP6 stored; 12-SP5 and 16.0 seen, not stored), lock held, no such command (SLE 11 SP4) | exit `0` with `Reboot is probably not necessary.` as the last line is `ok`; `102` (`ZYPPER_EXIT_INF_REBOOT_NEEDED`, zypper(8), and the update checks' constant) is `warn`; not sent to SLE 11, where it is listed as not checked, and exit `2` with exactly zypper 1.6's two `Unknown command 'needs-rebooting'` lines lists it as not checked on any other host; anything else `unknown` |
| `reboot` (read-only root) | `LC_ALL=C sh -c '…'`: the same `needs-rebooting`, `grep -E " / " /proc/self/mounts` and `btrfs subvolume get-default /`, each with stderr folded in and closed by `mtui: exit <n>` | **verified** no pending snapshot | the last `/` entry's `subvolid=` against get-default's `ID`: equal is no pending snapshot, different is `warn`; output other than exactly three closed parts, a part with a non-zero exit, or a line of another shape is `unknown`. The worse part's detail comes first. |

Not captured, so not read as a verdict:

- a broken-dependency answer of `zypper verify`: no host with broken
  dependencies was available, so such a host reads `unknown` (with the exit
  code and first line), never `fail`. A capture of `zypper -n --no-refresh
  verify --dry-run` on a host with a broken dependency (exit code and text)
  would let it be `fail`;
- `zypper lp` exiting `106` (a repository skipped), and the singular "1 patch"
  summary line (the count comes from the table rows, so the summary is not
  read);
- `zypper needs-rebooting` on a host that needs a reboot: `102` is read from
  zypper(8) and the repository's own constant, its text is not;
- a pending snapshot: on every host checked the default ID equalled the
  mounted `subvolid=`; the differing case is tested on the SL Micro line with
  the ID changed by hand;
- `zypper lp` on SLE 12 with needed patches;
- architectures other than x86_64.

## Captures still needed

- the four probes on an SLE 11 host, an SL Micro 6.x host, a SLES 16 host
  with a read-only root, and an aarch64, ppc64le or s390x host;
- `systemctl --failed --no-legend --plain --no-pager` with two failed units;
- `grep -h -e "^\[" -- /etc/zypp/repos.d/*.repo` next to `zypper -n lr` on a
  host where no other owner can be running zypper, to confirm the section
  names are the aliases zypper lists;
- the rpm database error and the `systemctl`/`grep` stderr cases the tests
  pin are still invented.

## Not read: snapper snapshot count

`root_space` does not report the number of snapper snapshots on a btrfs root.
`snapper --no-dbus list` was captured on SL Micro 6.1, SLES 16.1 (read-only)
and SLES 15-SP6, and its rows could be counted, but a count is no verdict:
nothing says how many snapshots are too many, and the human table (with its
`0 current` row and `*`/`-`/`+` markers) is not a stable interface. A
capture of `snapper --no-dbus --machine-readable csv list` and a threshold
the site agrees on would be needed first.
