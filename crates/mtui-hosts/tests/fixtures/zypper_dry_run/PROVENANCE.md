# zypper dry-run fixtures — provenance

Captured 2026-11-26 from throwaway `podman` containers (aarch64), stdout of the
command byte for byte, for the removal-guard tests in
`crates/mtui-hosts/src/target/removal.rs`.

| file | image (zypper) | command | exit |
|---|---|---|---|
| `leap156_rm_libcurl4.xml` | `opensuse/leap:15.6` (1.14.94) | `zypper -x -n rm --dry-run libcurl4` | 0 |
| `leap156_rm_curl.xml` | `opensuse/leap:15.6` (1.14.94) | `zypper -x -n rm --dry-run curl` | 0 |
| `leap156_rm_libzypp.xml` | `opensuse/leap:15.6` (1.14.94) | `zypper -x -n rm --dry-run libzypp` | 0 |
| `leap156_in_busybox_less.xml` | `opensuse/leap:15.6` (1.14.94) | `zypper -x -n in --dry-run -y -l --force-resolution busybox-less` | 0 |
| `leap156_downgrade_less.xml` | `opensuse/leap:15.6` (1.14.94) | `zypper -x -n in --dry-run -C --force-resolution --oldpackage -y less=643-150600.1.37` | 0 |
| `leap156_in_bash_nothing_to_do.xml` | `opensuse/leap:15.6` (1.14.94) | `zypper -x -n in --dry-run -y -l bash` (refreshes first) | 0 |
| `leap156_rm_missing.xml` | `opensuse/leap:15.6` (1.14.94) | `zypper -x -n --no-refresh rm --dry-run nonexistent-pkg-xyz` | 104 |
| `leap156_rm_glibc_problem.xml` | `opensuse/leap:15.6` (1.14.94) | `zypper -x -n rm --dry-run glibc` | 4 |
| `leap156_in_less_nonexistent.xml` | `opensuse/leap:15.6` (1.14.94), the image's linux/amd64 build run under emulation on an aarch64 host, captured 2026-11-27 | `zypper -x -n in --dry-run -y -l less nonexistent-pkg-xyz` (refreshes first) | 104 |
| `tw_rm_libcurl4.xml` | `opensuse/tumbleweed` (1.14.102) | `zypper -x -n rm --dry-run libcurl4` | 0 |

Captured 2026-12-06 over ssh (`LANG=C LC_ALL=C`, no TTY) on the read-only
booted root of two transactional reference hosts (x86_64); each solvable's
`<description>` is dropped, everything else is byte for byte:

| file | system (zypper, transactional-update) | command | exit |
|---|---|---|---|
| `slmicro61_rm_curl.xml` | SL-Micro 6.1 (1.14.101, 4.8.4) | `zypper -x -n --no-refresh rm --dry-run curl` | 0 |
| `slmicro61_rm_libcurl4_problem.xml` | SL-Micro 6.1 (1.14.101, 4.8.4) | `zypper -x -n --no-refresh rm --dry-run libcurl4` | 4 |
| `sles161_rm_curl.xml` | SLES 16.1 immutable (1.14.101, 6.1.1) | `zypper -x -n --no-refresh rm --dry-run curl` | 0 |
| `sles161_rm_libcurl4_problem.xml` | SLES 16.1 immutable (1.14.101, 6.1.1) | `zypper -x -n --no-refresh rm --dry-run libcurl4` | 4 |

The `<install-summary>` layout read here (`<to-remove>` holding one
`<solvable type="package" name="…">` per package) is unchanged in zypper's
`Summary::dumpAsXmlTo` from 1.11.0 (SLE 12) through 1.14.x; no SLE 11 zypper was
checked.


## Not captured: YUM

`YUM` hosts (base product `rhel`) stay unchecked: no `yum`/`dnf` output has
been captured, so there is nothing to pin a parser to. Before a parser can
judge them, capture from a real host of each RHEL major in the refhost pool
(the code itself only knows that `rhel` maps to `YUM`), with `LANG=C` and no
TTY, stdout and stderr apart, and the exit code:

| case | command |
|---|---|
| a removal that cascades into a protected package | `yum -y remove --assumeno <pkg>` |
| a removal that takes only its dependants | `yum -y remove --assumeno <pkg>` |
| an install whose package obsoletes an installed one | `yum -y install --assumeno <pkg>` |
| a downgrade | `yum -y downgrade --assumeno <pkg>` |
| nothing to do | `yum -y install --assumeno <installed pkg>` |
| a missing package, and a dependency problem | `yum -y remove --assumeno <missing>`, and a conflicting install |
| a package name longer than the table's name column | any of the above |

They have to answer:

- whether the exit code tells a declined transaction apart from a failed
  resolution (if both exit `1`, the verdict rests on output markers, which then
  need a capture of every failure shape);
- the section headings that list removals in each version (yum 3 on RHEL 7
  and older, dnf 4 on RHEL 8 and 9), and whether they are stable;
- whether a long name wraps onto a second line when stdout is not a terminal,
  which a line parser would misread;
- whether `-y` and `--assumeno` combine as expected, or `-y` has to go.

## Transactional hosts

What the captures above show: on the read-only root of SL Micro 6.1 and
immutable SLES 16.1, `zypper -x -n --no-refresh rm --dry-run` runs and prints
the same `<install-summary><to-remove>` layout (exit `0`) and the same problem
`<prompt>` (exit `4`) as the containers. The same two hosts printed, for the
root snapshot check (`removal::ROOT_SNAPSHOT_PROBE`, whose test constants
copy these lines):

| system | `grep -E ' / ' /proc/self/mounts` | `btrfs subvolume get-default /` |
|---|---|---|
| SL-Micro 6.1 | `/dev/vda3 / btrfs ro,seclabel,relatime,discard=async,space_cache=v2,subvolid=3840,subvol=/@/.snapshots/189/snapshot 0 0` | `ID 3840 gen 328046 top level 257 path @/.snapshots/189/snapshot` |
| SLES 16.1 immutable | `/dev/vda2 / btrfs ro,relatime,discard=async,space_cache=v2,subvolid=2494,subvol=/@/.snapshots/596/snapshot 0 0` | `ID 2494 gen 16597 top level 265 path @/.snapshots/596/snapshot` |

The mounted `subvolid` equalled the default ID on every transactional host
checked: four SL Micro (6.0 and 6.1) and one immutable SLES 16.1 (the other
SLES 16.1 hosts checked were not transactional). Raw captures exist for one
of each, SL Micro 6.1 and immutable SLES 16.1. No host with a pending
snapshot was found, so the "not the default" shape is built, not captured.

So the guard judges a transactional `uninstall` only: mtui runs it as
`transactional-update -n pkg remove`, without `--continue`, which branches off
the booted snapshot, and the captured removal dry runs read the installed
packages and no repository (`Reading installed packages...`, no
`Loading repository data...`). It runs the dry run only when the booted
snapshot is the default one, the only state the captures cover; with another
snapshot pending, nothing shows the booted root's rpmdb is what the
transaction starts from, so that host, like one whose check cannot be read,
is named as unchecked with the reason.

Not verified, as each would change the host:

- that `transactional-update pkg remove` resolves in its snapshot exactly what
  the dry run on the booted root resolves (the flags it passes to zypper
  inside the snapshot were not checked); capture, on one host of each, the dry
  run next to what `transactional-update -n pkg remove …` then removed, for a
  cascading removal and a clean one;
- the output on a host with a pending snapshot (default ID ≠ mounted
  `subvolid`), e.g. after `transactional-update run true` without a reboot;
- whether a dry run inside the snapshot
  (`transactional-update -n run zypper -x … --dry-run`) is available and
  leaves no snapshot behind; running it would create one.

`install`, `prepare` and `downgrade` stay unchecked there: no `in --dry-run`
was captured on a read-only root, an install also resolves against
repositories and keys the new snapshot need not share with the booted root,
and `prepare`/`downgrade` run with `--continue`, on the latest snapshot rather
than the booted one.
