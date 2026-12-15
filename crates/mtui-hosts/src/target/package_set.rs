//! The package set a host held when it connected, and what changed since.
//!
//! A transactional host is read from its btrfs default snapshot, where a
//! transaction lands before the reboot that boots it.

use std::time::Duration;

use mtui_types::hostlog::CommandLog;
use mtui_types::package_set::{PackageDiff, PackageSet};

use super::Target;
use super::removal::default_snapshot_path;

/// The last line of a complete listing.
pub const PACKAGE_SET_END: &str = "mtui-package-set-end";

/// Wall-clock budget of one listing.
const READ_LIMIT: Duration = Duration::from_secs(60);

/// The command of the host-log entry [`Target::package_diff`] writes.
pub const PACKAGE_DIFF_COMMAND: &str = "mtui package_diff";

macro_rules! listing {
    ($root:literal) => {
        concat!(
            "LC_ALL=C rpm ",
            $root,
            r"-qa --qf '%{NAME} %{EPOCHNUM}:%{VERSION}-%{RELEASE} %{ARCH}\n' && echo mtui-package-set-end"
        )
    };
}

/// Lists the booted root's packages.
pub const BOOTED_PACKAGES_PROBE: &str = listing!("");

/// Lists the btrfs default snapshot's packages.
pub const DEFAULT_SNAPSHOT_PACKAGES_PROBE: &str = concat!(
    default_snapshot_path!(),
    " && ",
    listing!(r#"--root "$p" "#)
);

/// Which rpmdb a host's package set is read from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageRoot {
    /// The booted root of a read-write host.
    Booted,
    /// The btrfs default snapshot of a transactional host.
    DefaultSnapshot,
    /// The booted root of a host whose root mode is undecided
    /// ([`Target::root_mode_undecided`]).
    BootedUndecided,
}

impl PackageRoot {
    const fn probe(self) -> &'static str {
        match self {
            Self::Booted | Self::BootedUndecided => BOOTED_PACKAGES_PROBE,
            Self::DefaultSnapshot => DEFAULT_SNAPSHOT_PACKAGES_PROBE,
        }
    }

    const fn note(self) -> Option<&'static str> {
        match self {
            Self::BootedUndecided => Some(
                "read from the booted rpmdb: whether the root is transactional is undecided, \
                 so a pending snapshot is not seen",
            ),
            Self::Booted | Self::DefaultSnapshot => None,
        }
    }
}

/// A host's package set at connect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackageBaseline {
    /// The set as read, and from where.
    Recorded {
        /// Where it was read, and where a later read must look.
        root: PackageRoot,
        /// The packages.
        set: PackageSet,
    },
    /// Why no set was read.
    Unavailable(String),
}

/// Reads a listing's output: a complete one ends with [`PACKAGE_SET_END`].
fn read_listing(log: Option<CommandLog>) -> Result<PackageSet, String> {
    let log = log.ok_or_else(|| format!("no answer within {} s", READ_LIMIT.as_secs()))?;
    if log.exitcode != 0 {
        return Err(format!("the listing exited {}", log.exitcode));
    }
    if log.truncated {
        return Err("the listing was truncated".to_owned());
    }
    let body = log
        .stdout
        .strip_suffix('\n')
        .unwrap_or(&log.stdout)
        .strip_suffix(PACKAGE_SET_END)
        .filter(|b| b.is_empty() || b.ends_with('\n'))
        .ok_or("the listing did not run to its end")?;
    let set = PackageSet::parse(body).map_err(|e| format!("the listing has an {e}"))?;
    if set.is_empty() {
        return Err("the listing named no package".to_owned());
    }
    Ok(set)
}

impl Target {
    fn package_root(&self) -> PackageRoot {
        if self.root_mode_undecided() {
            PackageRoot::BootedUndecided
        } else if self.transactional() {
            PackageRoot::DefaultSnapshot
        } else {
            PackageRoot::Booted
        }
    }

    async fn read_package_set(&mut self, root: PackageRoot) -> Result<PackageSet, String> {
        read_listing(self.run_unlogged(root.probe(), READ_LIMIT).await)
    }

    /// Records the host's package set as [`package_baseline`](Self::package_baseline),
    /// unless one is recorded already. Unlogged, and never fails the connect: a
    /// failed read records why.
    pub async fn record_package_baseline(&mut self) {
        if self.package_baseline.is_some() {
            return;
        }
        let root = self.package_root();
        let baseline = match self.read_package_set(root).await {
            Ok(set) => PackageBaseline::Recorded { root, set },
            Err(why) => {
                tracing::warn!(host = %self.hostname, reason = %why, "package baseline not recorded");
                PackageBaseline::Unavailable(why)
            }
        };
        self.package_baseline = Some(baseline);
    }

    /// The package set recorded at connect; `None` before
    /// [`record_package_baseline`](Self::record_package_baseline).
    #[must_use]
    pub fn package_baseline(&self) -> Option<&PackageBaseline> {
        self.package_baseline.as_ref()
    }

    /// Compares the host's packages with its baseline and appends the result
    /// to the host log as a [`PACKAGE_DIFF_COMMAND`] entry: exit 0 with the
    /// diff, or exit 1 with why there is none. Returns the diff, or that why.
    pub async fn package_diff(&mut self) -> Result<PackageDiff, String> {
        let started = std::time::SystemTime::now();
        let at = tokio::time::Instant::now();
        let outcome = match self.package_baseline.clone() {
            None => Err("no package baseline: none was recorded at connect".to_owned()),
            Some(PackageBaseline::Unavailable(why)) => Err(format!("no package baseline: {why}")),
            Some(PackageBaseline::Recorded { root, set }) => {
                match self.read_package_set(root).await {
                    Ok(now) => Ok((set.diff(&now), root)),
                    Err(why) => Err(format!("the current package set was not read: {why}")),
                }
            }
        };
        let (exit, text) = match &outcome {
            Ok((diff, root)) => (0, diff.render(root.note())),
            Err(why) => (1, format!("{why}\n")),
        };
        let runtime = i64::try_from(at.elapsed().as_secs()).unwrap_or(i64::MAX);
        self.out.push(
            CommandLog::new(PACKAGE_DIFF_COMMAND, text, "", exit, runtime).with_started(started),
        );
        outcome.map(|(diff, _)| diff)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connection::MockConnection;
    use crate::target::test_support::enabled_with;
    use mtui_types::enums::TargetState;

    fn listing(stdout: &str) -> CommandLog {
        CommandLog::new(BOOTED_PACKAGES_PROBE, stdout, "", 0, 0)
    }

    fn complete(packages: &str) -> CommandLog {
        listing(&format!("{packages}{PACKAGE_SET_END}\n"))
    }

    /// A read-write host answering `first` at connect and `then` afterwards.
    fn host(first: CommandLog, then: CommandLog) -> (Target, MockConnection) {
        let conn = MockConnection::new("h")
            .with_response(BOOTED_PACKAGES_PROBE, first)
            .with_response_from(BOOTED_PACKAGES_PROBE, 2, then);
        (enabled_with(conn.clone()), conn)
    }

    fn last(t: &Target) -> &CommandLog {
        t.out().last().unwrap()
    }

    #[tokio::test]
    async fn the_diff_is_one_unlogged_read_and_one_entry() {
        let (mut t, conn) = host(
            complete("a 0:1-1 x86_64\nb 0:1-1 noarch\n"),
            complete("a 0:1-2 x86_64\nc 0:1-1 noarch\n"),
        );
        t.record_package_baseline().await;
        assert!(t.out().is_empty(), "the baseline read was logged");

        let _ = t.package_diff().await;

        assert_eq!(
            conn.commands(),
            [BOOTED_PACKAGES_PROBE, BOOTED_PACKAGES_PROBE]
        );
        assert_eq!(t.out().len(), 1);
        let entry = last(&t);
        assert_eq!(entry.command, PACKAGE_DIFF_COMMAND);
        assert_eq!(entry.exitcode, 0);
        assert_eq!(
            entry.stdout,
            "added 1, removed 1, changed 1\nadded:\n  c.noarch 1-1\nremoved:\n  b.noarch 1-1\n\
             changed:\n  a.x86_64 1-1 -> 1-2\n"
        );
    }

    #[tokio::test]
    async fn a_listing_without_its_end_line_is_no_baseline() {
        // A partial listing: every line parses, the end line is missing.
        let (mut t, _) = host(listing("a 0:1-1 x86_64\n"), complete("a 0:1-1 x86_64\n"));
        t.record_package_baseline().await;
        assert_eq!(
            t.package_baseline(),
            Some(&PackageBaseline::Unavailable(
                "the listing did not run to its end".to_owned()
            ))
        );
        let _ = t.package_diff().await;
        assert_eq!(last(&t).exitcode, 1);
        assert_eq!(
            last(&t).stdout,
            "no package baseline: the listing did not run to its end\n"
        );
    }

    #[tokio::test]
    async fn a_truncated_or_failed_listing_is_no_baseline() {
        for (log, why) in [
            (
                complete("a 0:1-1 x86_64\n").with_flags(true, false),
                "the listing was truncated",
            ),
            (
                CommandLog::new("", format!("a 0:1-1 x86_64\n{PACKAGE_SET_END}\n"), "", 1, 0),
                "the listing exited 1",
            ),
            (complete(""), "the listing named no package"),
            (
                listing(&format!("a 0:1-1 x86_64{PACKAGE_SET_END}\n")),
                "the listing did not run to its end",
            ),
            (
                complete("a 0:1-1\n"),
                "the listing has an unreadable line \"a 0:1-1\"",
            ),
        ] {
            let (mut t, _) = host(log, complete("a 0:1-1 x86_64\n"));
            t.record_package_baseline().await;
            assert_eq!(
                t.package_baseline(),
                Some(&PackageBaseline::Unavailable(why.to_owned()))
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_listing_with_no_answer_in_time_is_no_baseline() {
        let conn = MockConnection::new("h")
            .with_response(BOOTED_PACKAGES_PROBE, complete("a 0:1-1 x86_64\n"))
            .with_run_delay(READ_LIMIT + Duration::from_secs(1));
        let mut t = enabled_with(conn);
        t.record_package_baseline().await;
        assert_eq!(
            t.package_baseline(),
            Some(&PackageBaseline::Unavailable(
                "no answer within 60 s".to_owned()
            ))
        );
    }

    #[tokio::test]
    async fn stderr_alone_does_not_fail_the_listing() {
        let noisy = CommandLog::new(
            "",
            format!("a 0:1-1 x86_64\n{PACKAGE_SET_END}\n"),
            "warning: rpmdb: something\n",
            0,
            0,
        );
        let (mut t, _) = host(noisy, complete("a 0:1-1 x86_64\n"));
        t.record_package_baseline().await;
        assert!(
            matches!(t.package_baseline(), Some(PackageBaseline::Recorded { .. })),
            "{:?}",
            t.package_baseline()
        );
    }

    #[tokio::test]
    async fn an_empty_answer_is_no_baseline_not_a_clean_diff() {
        // The mock's default answer: exit 0, nothing printed.
        let conn = MockConnection::new("h");
        let mut t = enabled_with(conn);
        t.record_package_baseline().await;
        let _ = t.package_diff().await;
        assert_eq!(last(&t).exitcode, 1, "{:?}", last(&t));
        assert!(
            last(&t).stdout.starts_with("no package baseline:"),
            "{:?}",
            last(&t)
        );
    }

    #[tokio::test]
    async fn a_second_record_keeps_the_first_baseline() {
        let (mut t, conn) = host(complete("a 0:1-1 x86_64\n"), complete("a 0:1-2 x86_64\n"));
        t.record_package_baseline().await;
        t.record_package_baseline().await;
        let _ = t.package_diff().await;
        assert_eq!(conn.commands().len(), 2, "{:?}", conn.commands());
        assert_eq!(
            last(&t).stdout,
            "added 0, removed 0, changed 1\nchanged:\n  a.x86_64 1-1 -> 1-2\n"
        );
    }

    #[tokio::test]
    async fn a_failed_current_read_is_reported() {
        let (mut t, _) = host(complete("a 0:1-1 x86_64\n"), listing(""));
        t.record_package_baseline().await;
        let _ = t.package_diff().await;
        assert_eq!(last(&t).exitcode, 1);
        assert_eq!(
            last(&t).stdout,
            "the current package set was not read: the listing did not run to its end\n"
        );
    }

    #[tokio::test]
    async fn no_record_names_the_missing_baseline() {
        let mut t = enabled_with(MockConnection::new("h"));
        let _ = t.package_diff().await;
        assert_eq!(last(&t).exitcode, 1);
        assert_eq!(
            last(&t).stdout,
            "no package baseline: none was recorded at connect\n"
        );
    }

    /// A `release` host parsed from `mounts` with `transactional-update.conf`
    /// present.
    async fn parsed(release: &str, version: &str, mounts: &str) -> (Target, MockConnection) {
        let product = format!(
            "<product><name>{release}</name><baseversion>{version}</baseversion>\
             <patchlevel>0</patchlevel><arch>x86_64</arch></product>"
        );
        let conn = MockConnection::new("h")
            .with_listing("/etc/products.d", [format!("{release}.prod")])
            .with_link("/etc/products.d/baseproduct", format!("{release}.prod"))
            .with_file(
                format!("/etc/products.d/{release}.prod"),
                product.into_bytes(),
            )
            .with_file("/usr/etc/transactional-update.conf", Vec::new())
            .with_file("/proc/self/mounts", mounts.as_bytes().to_vec())
            .with_response(BOOTED_PACKAGES_PROBE, complete("a 0:1-1 x86_64\n"));
        let mut t = Target::with_connection("h", TargetState::Enabled, Box::new(conn.clone()));
        t.connect().await.unwrap();
        (t, conn)
    }

    fn probes(conn: &MockConnection) -> Vec<String> {
        conn.commands()
            .into_iter()
            .filter(|c| c.contains(PACKAGE_SET_END))
            .collect()
    }

    #[tokio::test]
    async fn a_transactional_host_is_read_from_the_default_snapshot() {
        let (mut t, conn) = parsed("SL-Micro", "6", "/dev/vda2 / btrfs ro,relatime 0 0\n").await;
        assert!(t.transactional() && !t.root_mode_undecided());
        t.record_package_baseline().await;
        assert_eq!(probes(&conn), [DEFAULT_SNAPSHOT_PACKAGES_PROBE]);
        assert!(DEFAULT_SNAPSHOT_PACKAGES_PROBE.contains(r#"rpm --root "$p" -qa"#));
    }

    #[tokio::test]
    async fn an_undecided_host_is_read_from_the_booted_rpmdb_and_says_so() {
        let (mut t, conn) = parsed("SLES", "16", "/dev/vda1 /boot ext4 rw 0 0\n").await;
        assert!(t.root_mode_undecided(), "{:?}", t.transactional_state());
        t.record_package_baseline().await;
        assert_eq!(probes(&conn), [BOOTED_PACKAGES_PROBE]);
        assert!(
            matches!(
                t.package_baseline(),
                Some(PackageBaseline::Recorded {
                    root: PackageRoot::BootedUndecided,
                    ..
                })
            ),
            "{:?}",
            t.package_baseline()
        );
        let _ = t.package_diff().await;
        assert_eq!(
            t.lastout(),
            format!(
                "no package changes\n{}\n",
                PackageRoot::BootedUndecided.note().unwrap()
            )
        );
    }

    #[test]
    fn the_probes_list_name_evr_and_arch_up_to_the_end_line() {
        assert_eq!(
            BOOTED_PACKAGES_PROBE,
            r"LC_ALL=C rpm -qa --qf '%{NAME} %{EPOCHNUM}:%{VERSION}-%{RELEASE} %{ARCH}\n' && echo mtui-package-set-end"
        );
        assert!(DEFAULT_SNAPSHOT_PACKAGES_PROBE.starts_with("p=$(btrfs subvolume get-default /"));
        assert!(DEFAULT_SNAPSHOT_PACKAGES_PROBE.ends_with(&format!("&& echo {PACKAGE_SET_END}")));
    }
}
