# `check_hosts` probes — provenance

No host output has been captured for `check_hosts`. Every test input in
`crates/mtui-hosts/src/target/health.rs` and
`crates/mtui-core/src/commands/check_hosts.rs` is **hand-written**; the table
below says what each reading rests on and what is unverified.

| check | command sent | status | what the reading rests on |
|---|---|---|---|
| `packages` | `LC_ALL=C rpm -q --queryformat "%{Name} %{Version}-%{Release}\n" -- <names>` | supported | the query (shared constant `RPM_QUERY`) and the `package X is not installed` line `PackageQuerier` already parses (`package_querier.rs`); every queried name must be answered |
| `root_space` | `LC_ALL=C df -Pk /` | supported by a standard | the POSIX `df -P` output format (XCU `df`, STDOUT): a header naming `1024-blocks` and one row ending in `/` |
| `failed_units` | `LC_ALL=C systemctl --failed --no-legend --plain --no-pager` | **unverified** | `ok` = exit `0`, empty stdout and empty stderr — not checked against a real host. A listed unit is read only when its first word is a systemd unit name |
| `test_repositories` | `LC_ALL=C sh -c '…'`: prints a marker for a missing `/etc/zypp/repos.d` or for no `*.repo` file, else `grep -h -e "^\[" -- /etc/zypp/repos.d/*.repo` | documented format, **layout unverified** | libzypp's `.repo` files are INI files whose `[section]` names are the repository aliases (zypper(8), FILES `/etc/zypp/repos.d`). Unverified on a host: that no `.repo` file carries a header indented or followed by a comment, and that every repository zypper lists has its own `.repo` section there |

Any other exit code, a probe that could not run or timed out, output marked
truncated, and output that is not one of these shapes is `unknown`. For
`test_repositories`: a missing directory is `unknown`, no `*.repo` file is
`ok` ("no repositories"), and an unreadable file (grep exits `2`) or files
without any section header (grep exits `1`) are `unknown`.

## What "read-only" means, and why no zypper runs

The check takes neither the operation lock nor a pool claim, writes no
history row, records nothing in mtui's host log (so neither `show_log` nor
`export` sees the probes), and changes no package or repository. It runs no
zypper: zypper takes the ZYpp lock while it runs, and mtui's own update
script sets no `ZYPP_LOCK_TIMEOUT` and does not wait for that lock, so a
`zypper -n patches` or `zypper -n in` starting while a probe held it would
exit `7` and fail another tester's `update` or `prepare` on the same host.

## Hand-written fixtures

| fixture | written from | unverified |
|---|---|---|
| `rpm -q` lines `<name> 1.0-1` and `package <name> is not installed` | the query format above and `PackageQuerier`'s parser | the version strings are placeholders |
| `error: cannot open Packages database in /var/lib/rpm` (exit 1) | memory of rpm's wording | the wording and the exit code; the test only needs "no answer for the queried names" |
| the `df -P` header and rows | the POSIX format | the column spacing on SUSE's coreutils |
| `kdump.service loaded failed failed …`, `● snapper-boot.timer …` | `systemctl(1)`'s UNIT LOAD ACTIVE SUB DESCRIPTION columns, from memory | the whole layout under `--no-legend --plain`, including whether a bullet appears |
| `0 loaded units listed.` | memory of systemd's legend | that `--no-legend` suppresses it |
| `Failed to list units: Access denied` on stderr with exit 0 | invented to pin "stderr makes it unknown" | that systemctl ever does this |
| `[repo-oss]`, `[issue-SLES:15-SP5:p=1:2]` section lines | the `.repo` INI layout and `issue_alias`'s alias scheme | the aliases on real refhosts |
| `grep: x.repo: Permission denied` | memory of GNU grep's wording | the text; the tests treat every non-zero exit alike |
| any probe with an exit other than the ones read | — | no single exit code is presented as fact: the tests check "any other exit is unknown" over many values |

## Kernel flavours

`packages` accepts the removal guard's kernel flavours plus `kernel-pae`,
`kernel-ppc64`, `kernel-xen`, `kernel-bigsmp`, `kernel-trace` and
`kernel-ec2` (SLE 11's, named in the maintainer's review of the change). The
guard's own list is unchanged.

## Checks that do not apply

`failed_units` is not sent to SLE 11, which has no systemd, and is listed per
host as not checked; it does not make the host `unknown`.

## Not built: `reboot`, `dependencies`, `patches`

None of the three can be read without zypper from anything the repository
evidences: `zypper needs-rebooting`, `zypper verify` and `zypper
list-patches` all take the ZYpp lock (see above), and no capture pins a
zypper-free source such as a flag file or the default snapshot. Every run
says they are not checked.

Captures that would let them be built without zypper, on SLES 12 SP5,
SLES 15 SP6, SLES 16 (read-write and read-only) and SL Micro 6.x:

- reboot: after an update of a package listed in `/etc/zypp/needreboot` and
  before the reboot, which file (if any) zypp touches under `/run`, with
  `ls -l` and its content, next to `zypper -n needs-rebooting`'s exit code;
  on a read-only root, after `transactional-update -n pkg install <pkg>`:
  `snapper --no-dbus list`, `btrfs subvolume get-default /` and
  `/proc/cmdline`;
- the issue's kernel comparison: `uname -r` next to `rpm -q --queryformat
  "%{Name} %{Version}-%{Release}\n" kernel-<flavour>` on each family;
- dependencies and patches: `zypper -n --no-refresh verify --dry-run`
  (plain and `-x`) with dependencies satisfied and broken, and `zypper -n
  --no-refresh lp` (plain and `-x`) with no needed patch and with needed
  patches — only useful if they can be run where no other owner's
  transaction can start, which `check_hosts` cannot promise.

## Captures needed for the unverified readings

- `systemctl --failed --no-legend --plain --no-pager` with no failed unit and
  with two failed units, on SLES 12 SP5 (systemd 228), SLES 15 SP6 and
  SLES 16;
- `grep -h -e "^\[" -- /etc/zypp/repos.d/*.repo` next to `zypper -n lr` on
  the same host, on SLES 15 and SLES 16, to confirm the section names are the
  aliases zypper lists.

## Not read: snapper snapshot count

`root_space` does not report the number of snapper snapshots on a btrfs root:
no `snapper list` output has been captured. Capture `snapper --no-dbus
--machine-readable csv list` and `snapper --no-dbus list` on a SLES 15 and a
SLES 16 btrfs host.
