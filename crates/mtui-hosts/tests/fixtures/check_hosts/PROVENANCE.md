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

## What "read-only" means, and why no zypper runs

The check takes neither the operation lock nor a pool claim, writes no
history row, records nothing in mtui's host log (so neither `show_log` nor
`export` sees the probes), and changes no package or repository. It runs no
zypper: zypper takes the ZYpp lock while it runs, and mtui's own update
script sets no `ZYPP_LOCK_TIMEOUT` and does not wait for that lock, so a
`zypper -n patches` or `zypper -n in` starting while a probe held it would
exit `7` and fail another tester's `update` or `prepare` on the same host.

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

`root_space` does not report the number of snapper snapshots on a btrfs root:
no `snapper list` output has been captured. Capture `snapper --no-dbus
--machine-readable csv list` and `snapper --no-dbus list` on a SLES 15 and a
SLES 16 btrfs host.
