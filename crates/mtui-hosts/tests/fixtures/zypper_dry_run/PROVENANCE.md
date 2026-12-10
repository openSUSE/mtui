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
| `slmicro61_rm_libcurl4_problem.xml` | SL-Micro 6.1 (1.14.101, 4.8.4) | `zypper -x -n --no-refresh rm --dry-run libcurl4` | 4 |
| `sles161_rm_libcurl4_problem.xml` | SLES 16.1 immutable (1.14.101, 6.1.1) | `zypper -x -n --no-refresh rm --dry-run libcurl4` | 4 |

The same two hosts printed, for the root snapshot check
(`removal::ROOT_SNAPSHOT_PROBE`, whose test constants copy these lines):

| system | `grep -E ' / ' /proc/self/mounts` | `btrfs subvolume get-default /` |
|---|---|---|
| SL-Micro 6.1 | `/dev/vda3 / btrfs ro,seclabel,relatime,discard=async,space_cache=v2,subvolid=3840,subvol=/@/.snapshots/189/snapshot 0 0` | `ID 3840 gen 328046 top level 257 path @/.snapshots/189/snapshot` |
| SLES 16.1 immutable | `/dev/vda2 / btrfs ro,relatime,discard=async,space_cache=v2,subvolid=2494,subvol=/@/.snapshots/596/snapshot 0 0` | `ID 2494 gen 16597 top level 265 path @/.snapshots/596/snapshot` |

The mounted `subvolid` equalled the default ID on every transactional host
checked then: four SL Micro (6.0 and 6.1) and one immutable SLES 16.1.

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

Captured 2026-12-10 through mtui `run` (argv `sh -c`, `LANG=C LC_ALL=C`, no
TTY) on one SL Micro 6.1 x86_64 and one immutable SLES 16.1 x86_64 reference
host, each locked for the capture and never rebooted. Stdout was redirected
to a file on the host and printed with `cat` through `run` (`get` needs a
loaded update), and each copy was checked against the host's `sha256sum`.
Each solvable's `<description>` is dropped, otherwise byte for byte. These
`rm_curl` captures replace the 2026-12-06 ones (the hosts' `curl` and
`qam-refhost-setup` editions moved on; the removed names are the same), so
they pair with the transactions below.

Dry runs and checks on the booted root, the booted snapshot being the default
one unless noted:

| file | system (zypper, transactional-update) | command | exit |
|---|---|---|---|
| `slmicro61_rm_curl.xml` | SL-Micro 6.1 (1.14.101, 4.8.4) | `zypper -x -n --no-refresh rm --dry-run curl` | 0 |
| `slmicro61_in_strace.xml` | SL-Micro 6.1 (1.14.101, 4.8.4) | `zypper -x -n --no-refresh in --dry-run -y -l strace` | 0 |
| `slmicro61_in_missing.xml` | SL-Micro 6.1 (1.14.101, 4.8.4) | `zypper -x -n --no-refresh in --dry-run -y -l nonexistent-pkg-xyz` | 104 |
| `slmicro61_in_oldpackage_curl.xml` | SL-Micro 6.1 (1.14.101, 4.8.4) | `zypper -x -n --no-refresh in --dry-run --force-resolution --oldpackage -y curl=8.14.1-slfo.1.1_9.1` | 0 |
| `slmicro61_chain_base_default.txt` | SL-Micro 6.1 (1.14.101, 4.8.4) | `removal::CHAIN_BASE_PROBE` | 0 |
| `slmicro61_root_pending.txt` | SL-Micro 6.1 (1.14.101, 4.8.4), after T1 | `removal::ROOT_SNAPSHOT_PROBE` | 0 |
| `slmicro61_chain_base_pending.txt` | SL-Micro 6.1 (1.14.101, 4.8.4), after T1 | `removal::CHAIN_BASE_PROBE` | 0 |
| `sles161_rm_time.xml` | SLES 16.1 immutable (1.14.101, 6.1.1) | `zypper -x -n --no-refresh rm --dry-run time` | 0 |
| `sles161_rm_curl.xml` | SLES 16.1 immutable (1.14.101, 6.1.1) | `zypper -x -n --no-refresh rm --dry-run curl` | 0 |
| `sles161_in_tree.xml` | SLES 16.1 immutable (1.14.101, 6.1.1) | `zypper -x -n --no-refresh in --dry-run -y -l tree` | 0 |
| `sles161_in_missing.xml` | SLES 16.1 immutable (1.14.101, 6.1.1) | `zypper -x -n --no-refresh in --dry-run -y -l nonexistent-pkg-xyz` | 104 |
| `sles161_in_oldpackage_curl.xml` | SLES 16.1 immutable (1.14.101, 6.1.1) | `zypper -x -n --no-refresh in --dry-run --force-resolution --oldpackage -y curl=8.21.0-160100.2.1` | 0 |
| `sles161_chain_base_default.txt` | SLES 16.1 immutable (1.14.101, 6.1.1) | `removal::CHAIN_BASE_PROBE` | 0 |
| `sles161_root_pending.txt` | SLES 16.1 immutable (1.14.101, 6.1.1), after T1 | `removal::ROOT_SNAPSHOT_PROBE` | 0 |
| `sles161_chain_base_pending.txt` | SLES 16.1 immutable (1.14.101, 6.1.1), after T1 | `removal::CHAIN_BASE_PROBE` | 0 |

Real transactions, each followed by `transactional-update -n rollback` and a
`snapper delete` of the snapshots it made, which returned the host to its
baseline (snapshot set, `rpm -qa` digest, `zypper lr -u`). A `.pkgdiff.txt` is
`diff <(rpm -qa --qf "%{NAME}\n" | sort) <(rpm --root /.snapshots/<new>/snapshot -qa --qf "%{NAME}\n" | sort)`
on the booted root:

| file | system | state before (mounted/default) | command | exit | snapshot created, base per snapper | after cleanup |
|---|---|---|---|---|---|---|
| `slmicro61_in_strace.pkgdiff.txt` | SL-Micro 6.1 | 3580/3580 | `transactional-update -n pkg install strace` | 0 | one, off the booted one | baseline |
| `slmicro61_rm_curl.pkgdiff.txt` | SL-Micro 6.1 | 3580/3580 | `transactional-update -n pkg remove curl` | 0 | one, off the booted one | baseline |
| (T1, no file) | SL-Micro 6.1 | 3580/3580 | `transactional-update --non-interactive run zypper --gpg-auto-import-keys -n ref` | 0 | R, the new default (3898) | kept for the next row |
| `slmicro61_chain_in_strace.pkgdiff.txt` | SL-Micro 6.1 | 3580/3898 | `transactional-update --continue -n pkg in -l strace` | 0 | one, `Update of` R; R's own diff is empty | baseline |
| `sles161_rm_time.pkgdiff.txt` | SLES 16.1 immutable | 2667/2667 | `transactional-update -n pkg remove time` | 0 | one, off the booted one | baseline |
| `sles161_in_tree.pkgdiff.txt` | SLES 16.1 immutable | 2667/2667 | `transactional-update -n pkg install tree` | 0 | one, off the booted one | baseline |
| `sles161_rm_curl.pkgdiff.txt` | SLES 16.1 immutable | 2667/2667 | `transactional-update -n pkg remove curl` | 0 | one, off the booted one | baseline |
| (T1, no file) | SLES 16.1 immutable | 2667/2667 | `transactional-update --non-interactive run zypper --gpg-auto-import-keys -n ref` | 0 | R, the new default (2682) | kept for the next row |
| `sles161_chain_in_tree.pkgdiff.txt` | SLES 16.1 immutable | 2667/2682 | `transactional-update --continue -n pkg in -l tree` | 0 | one, `Update of` R; R's own diff is empty | baseline |

Each removal's `<` names equal its dry run's `<to-remove>` packages, and each
install's diff removes nothing, as its dry run's summary lists no removal
(`removal::tests::a_transactional_dry_run_removes_what_the_transaction_removed`).
No single-package leaf removal was found on the SL Micro host (every candidate
cascaded or hit a problem), so its removal pair is the cascading one only.

Inside the snapshot, `transactional-update` 4.8.4 and 6.1.1 call
`zypper -R {} install|remove -y [--auto-agree-with-product-licenses] …`
(`grep -n zypper /usr/sbin/transactional-update`: 4.8.4 line 1542, 6.1.1 line
1169, `tukit … callext "${SNAPSHOT_ID}" zypper ${ZYPPER_ARG} --root {} …`);
`--continue pkg in -l` passes `-l` through. What else the captures showed:

- The repository refresh mtui runs before `prepare` and `downgrade` leaves its
  own snapshot as the new default, the booted one still mounted
  (`*_root_pending.txt`). A `--continue` transaction then builds on that
  snapshot (snapper: `Update of #<R>`), not on the booted one. The refresh
  imports no package, so the default snapshot's package set equals the
  booted one's (`*_chain_base_pending.txt`), and a `--no-refresh` install dry
  run on the booted root printed the same `<to-install>` before and after it.
- `/var/cache/zypp` is shared between a transaction's snapshot and the booted
  root on both systems (a file written inside the snapshot was visible on the
  booted root), so the booted root's `--no-refresh` dry run reads the
  metadata the snapshot's refresh fetched.
- A dry run inside a snapshot
  (`transactional-update -n run zypper -x -n --no-refresh rm --dry-run time`,
  SLES 16.1) works: its XML comes back embedded among `transactional-update`'s
  own log lines, and it leaves a new default snapshot behind until rolled
  back. mtui does not use it.

Not verified:

- one host of each system and one architecture (x86_64);
- the transactions committed were single-package and cascading removals, an
  install, and an install chained on a refresh; no downgrade transaction was
  committed (its dry run only), and no single-package removal on SL Micro;
- a host whose default snapshot holds other packages than the booted one is
  built from a capture, not captured;
- the dry run reads cached metadata (`--no-refresh`), so the real command,
  which refreshes first, can still resolve differently;
- the dry run inside the snapshot was observed, not used.
