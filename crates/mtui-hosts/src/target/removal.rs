//! The removal guard: resolve a package transaction with a dry run first, and
//! refuse it on a host where the solver would remove a protected package the
//! command was not asked to remove.
//!
//! The probe is zypper's own dry run with XML output (`zypper -x … --dry-run`).
//! Its `<install-summary>` lists every package the transaction would remove
//! under `<to-remove>`, one `<solvable type="package" name="…">` each — the
//! layout `Summary::dumpAsXmlTo` writes unchanged from zypper 1.11 (SLE 12)
//! through 1.14. The captures under `tests/fixtures/zypper_dry_run/` pin it.
//!
//! On a transactional host the dry run reads the booted root, while the
//! transaction runs in a new snapshot. It is judged only when the snapshot the
//! transaction builds on holds the booted root's packages: the booted one being
//! the btrfs default for a transaction that branches off it
//! ([`DryRun::on_default_snapshot`]), or the default one's package set equalling
//! the booted one's for a `--continue` transaction that builds on the default
//! ([`DryRun::on_chain_base`]).

use std::collections::BTreeMap;
use std::fmt;

use quick_xml::events::{BytesStart, Event};
use quick_xml::reader::Reader;

use super::operation::OperationGroup;

/// Packages no transaction may remove unless the command named them.
///
/// Matched exactly: their siblings (`kernel-default-devel`, `glibc-locale`,
/// `systemd-doc`) are routinely removed as dependants and are not needed to
/// boot, reach or repair the host. The list covers the kernel flavours, the
/// base system, the boot chain, the package and snapshot stack, the
/// SELinux policy store, without which every later rpm transaction fails on an
/// enforcing host, and the network, SSH and `sudo` access.
const PROTECTED: &[&str] = &[
    "NetworkManager",
    "aaa_base",
    "bash",
    "bash-sh",
    "coreutils",
    "dracut",
    "filesystem",
    "glibc",
    "kernel-64kb",
    "kernel-azure",
    "kernel-default",
    "kernel-default-base",
    "kernel-kvmsmall",
    "kernel-preempt",
    "kernel-rt",
    "kernel-zfcpdump",
    "kmod",
    "libzypp",
    "openssh",
    "openssh-common",
    "openssh-server",
    "pam",
    "rpm",
    "rpm-ndb",
    "selinux-policy",
    "selinux-policy-targeted",
    "shim",
    "snapper",
    "sudo",
    "systemd",
    "transactional-update",
    "tukit",
    "udev",
    "util-linux",
    "wicked",
    "zypper",
];

/// The kernel flavours in [`PROTECTED`].
pub(crate) fn kernel_flavours() -> impl Iterator<Item = &'static str> {
    PROTECTED
        .iter()
        .copied()
        .filter(|name| name.starts_with("kernel-"))
}

/// Matched as `grub2` or `grub2-<anything>`: the boot loader ships one package
/// per firmware and architecture (`grub2-x86_64-efi`, `grub2-arm64-efi`,
/// `grub2-i386-pc`, `grub2-powerpc-ieee1275`, …), any of which can be the one
/// the host boots with.
const PROTECTED_FAMILY: &[&str] = &["grub2"];

/// Whether removing `name` can leave a host unbootable or unreachable.
#[must_use]
pub fn is_protected(name: &str) -> bool {
    PROTECTED.contains(&name)
        || PROTECTED_FAMILY.iter().any(|family| {
            name.strip_prefix(family)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
        })
}

/// The package names under `<to-remove>` in a `zypper -x` dry run's stdout.
///
/// A complete `<stream>` with no summary is an empty set: zypper prints the
/// summary before it commits anything, so without one nothing is committed.
///
/// # Errors
///
/// Returns why the output cannot be trusted: malformed XML, or a stream that
/// never reached `</stream>` (cut off, truncated, or not zypper's XML at all).
pub fn parse_removals(stdout: &str) -> Result<Vec<String>, String> {
    let mut reader = Reader::from_str(stdout);
    let mut in_remove = false;
    let mut closed = false;
    let mut removed = Vec::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) if e.name().as_ref() == "to-remove" => in_remove = true,
            Ok(Event::End(e)) if e.name().as_ref() == "to-remove" => in_remove = false,
            Ok(Event::End(e)) if e.name().as_ref() == "stream" => closed = true,
            Ok(Event::Start(e) | Event::Empty(e))
                if in_remove && e.name().as_ref() == "solvable" =>
            {
                if attr(&e, "type").is_none_or(|t| t == "package") {
                    removed.push(attr(&e, "name").ok_or("a removed solvable has no name")?);
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                let detail = std::error::Error::source(&e).map(|s| format!(": {s}"));
                return Err(format!("malformed XML: {e}{}", detail.unwrap_or_default()));
            }
            Ok(_) => {}
        }
    }
    if closed {
        Ok(removed)
    } else {
        Err("no complete zypper XML stream".to_owned())
    }
}

fn attr(e: &BytesStart<'_>, key: &str) -> Option<String> {
    e.attributes()
        .flatten()
        .find(|a| a.key.as_ref() == key)
        .and_then(|a| a.normalized_value(quick_xml::XmlVersion::default()).ok())
        .map(std::borrow::Cow::into_owned)
}

/// Whether a dry run's exit is one the install check accepts as success.
fn exit_accepted(exitcode: i32) -> bool {
    matches!(exitcode, 0 | 100..=103 | 106 | 107)
}

/// zypper's informational "capability not found" exit: the transaction is
/// refused whole and nothing is committed.
const EXIT_NOT_FOUND: i32 = 104;

/// zypper's exit when the solver stops at a dependency problem.
const EXIT_PROBLEM: i32 = 4;

/// Why a [`DryRun::against_cached_metadata`] dry run leaves its host unchecked:
/// it came back, but yields no removal set and reports no solver problem.
fn unresolved(exitcode: i32, stdout: &str) -> Option<Unchecked> {
    let judged =
        (exit_accepted(exitcode) || exitcode == EXIT_NOT_FOUND) && parse_removals(stdout).is_ok();
    (exitcode != -1 && !judged && !solver_problem(exitcode, stdout))
        .then_some(Unchecked::Unresolved { exitcode })
}

/// Whether a dry run stopped at a solver problem: exit `4` with a complete
/// stream that carries zypper's problem description.
fn solver_problem(exitcode: i32, stdout: &str) -> bool {
    exitcode == EXIT_PROBLEM
        && parse_removals(stdout).is_ok()
        && stdout.contains("<description>Problem:")
}

/// Why a [`DryRun::refusing_unrequested`] dry run that stopped at a solver
/// problem is refused: without `--force-resolution` the transaction cannot run.
const FORCE_RESOLUTION_NEEDED: &str = "the rollback's dry run stops at a dependency problem that \
     only --force-resolution resolves (show_log keeps zypper's problem)";

/// Whether a dry run exited as a successful one does and left a complete
/// stream; a failed one's stream carries zypper's reason.
#[must_use]
pub fn dry_run_succeeded(exitcode: i32, stdout: &str) -> bool {
    exit_accepted(exitcode) && parse_removals(stdout).is_ok()
}

/// Judges one host's dry run: its removal set, or why the transaction is
/// refused there.
///
/// Accepts the exit codes the install check accepts as success: `0` and
/// zypper's informational `100`-`103`, `106` and `107`. Also accepts `104`
/// ("not found"), at which zypper commits nothing: its complete stream is
/// judged like any other, so one without a summary removes nothing and the real
/// command then fails on its own.
///
/// # Errors
///
/// Returns the refusal reason when the dry run failed, its output cannot be
/// parsed, or it would remove a protected package (built in, or one of the
/// configured `extra`) that is not in `requested`.
pub fn judge_dry_run(
    exitcode: i32,
    stdout: &str,
    requested: &[String],
    extra: &[String],
) -> Result<Vec<String>, String> {
    // `Target::run` records -1 when no exit code came back.
    if exitcode == -1 {
        return Err(
            "the dry run timed out or could not reach the host, so what the \
                    transaction would remove is unknown"
                .to_owned(),
        );
    }
    if !exit_accepted(exitcode) && exitcode != EXIT_NOT_FOUND {
        return Err(format!(
            "the dry run failed (exit {exitcode}), so what the transaction would remove is unknown"
        ));
    }
    let removed = parse_removals(stdout).map_err(|e| {
        format!("the dry run's output could not be read ({e}), so what the transaction would remove is unknown")
    })?;
    let protected: Vec<&str> = removed
        .iter()
        .map(String::as_str)
        .filter(|name| {
            (is_protected(name) || extra.iter().any(|e| e == name))
                && !requested.iter().any(|r| r == name)
        })
        .collect();
    if protected.is_empty() {
        return Ok(removed);
    }
    Err(format!(
        "the transaction would remove protected package(s) {} (all removals: {})",
        protected.join(", "),
        removed.join(", ")
    ))
}

/// Refuses `removed` when it holds a package not in `requested`.
///
/// # Errors
///
/// Returns the refusal reason naming each such package.
pub fn refuse_unrequested(
    removed: Vec<String>,
    requested: &[String],
) -> Result<Vec<String>, String> {
    let unrequested: Vec<&str> = removed
        .iter()
        .map(String::as_str)
        .filter(|name| !requested.iter().any(|r| r == name))
        .collect();
    if unrequested.is_empty() {
        return Ok(removed);
    }
    Err(format!(
        "the rollback would remove package(s) {} that are not among the update's packages \
         (all removals: {})",
        unrequested.join(", "),
        removed.join(", ")
    ))
}

/// A host's dry run as the removal guard runs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DryRun {
    command: String,
    gate: Gate,
    cached_metadata: bool,
    refuse_unrequested: bool,
}

/// The check a host passes before its dry run is run and judged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gate {
    None,
    DefaultSnapshot,
    ChainBase,
}

impl Gate {
    fn probe(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::DefaultSnapshot => Some(ROOT_SNAPSHOT_PROBE),
            Self::ChainBase => Some(CHAIN_BASE_PROBE),
        }
    }

    fn judge(self, output: Option<(i32, &str)>) -> Result<(), Unchecked> {
        let Some((exitcode, stdout)) = output else {
            let why = "no output was recorded".to_owned();
            return Err(match self {
                Self::ChainBase => Unchecked::PackagesUnknown(why),
                Self::None | Self::DefaultSnapshot => Unchecked::SnapshotUnknown(why),
            });
        };
        match self {
            Self::None => Ok(()),
            Self::DefaultSnapshot => root_snapshot(exitcode, stdout),
            Self::ChainBase => chain_base(exitcode, stdout),
        }
    }
}

impl DryRun {
    /// A dry run judged as it comes back.
    #[must_use]
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            gate: Gate::None,
            cached_metadata: false,
            refuse_unrequested: false,
        }
    }

    /// A dry run on a transactional host's booted root, for a transaction that
    /// branches off the booted snapshot: run and judged only when
    /// [`ROOT_SNAPSHOT_PROBE`] shows the booted snapshot is the btrfs default
    /// one; with another snapshot pending, nothing shows the booted root's
    /// rpmdb is what the transaction starts from, so the host is left
    /// unchecked.
    #[must_use]
    pub fn on_default_snapshot(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            gate: Gate::DefaultSnapshot,
            cached_metadata: false,
            refuse_unrequested: false,
        }
    }

    /// A dry run on a transactional host's booted root, for a `--continue`
    /// transaction that builds on the btrfs default snapshot: run and judged
    /// only when [`CHAIN_BASE_PROBE`] shows the default snapshot holds the same
    /// packages as the booted one, which a repository refresh in its own
    /// snapshot leaves true.
    #[must_use]
    pub fn on_chain_base(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            gate: Gate::ChainBase,
            cached_metadata: false,
            refuse_unrequested: false,
        }
    }

    /// This dry run resolving against repository metadata no refresh has
    /// updated: one that yields no removal set leaves the host unchecked
    /// ([`Unchecked::Unresolved`]) rather than refusing it, unless it timed
    /// out or stopped at a solver problem.
    #[must_use]
    pub fn against_cached_metadata(self) -> Self {
        Self {
            cached_metadata: true,
            ..self
        }
    }

    /// This dry run refusing every removal of a package the command was not
    /// asked to change, for a rollback: it only puts back older versions of
    /// what an update shipped, so any other removal is the solver working
    /// around a conflict, not a dependant. One stopped at a solver problem is
    /// refused as needing `--force-resolution`.
    #[must_use]
    pub fn refusing_unrequested(self) -> Self {
        Self {
            refuse_unrequested: true,
            ..self
        }
    }

    /// The command line.
    #[must_use]
    pub fn command(&self) -> &str {
        &self.command
    }

    /// This dry run with `$packages` replaced by `packages`.
    #[must_use]
    pub fn with_packages(&self, packages: &str) -> Self {
        Self {
            command: self.command.replace("$packages", packages),
            gate: self.gate,
            cached_metadata: self.cached_metadata,
            refuse_unrequested: self.refuse_unrequested,
        }
    }
}

/// Sets `p` to the btrfs default snapshot's path, failing when it is not
/// one of `/.snapshots/<n>/snapshot`.
macro_rules! default_snapshot_path {
    () => {
        r#"p=$(btrfs subvolume get-default / | sed -n 's,^.* path @\(/\.snapshots/[0-9]*/snapshot\)$,\1,p') && [ -n "$p" ]"#
    };
}
pub(crate) use default_snapshot_path;

/// Prints the root mount line(s) and the btrfs default subvolume, read by
/// [`root_snapshot`].
pub const ROOT_SNAPSHOT_PROBE: &str =
    "grep -E ' / ' /proc/self/mounts && btrfs subvolume get-default /";

/// [`ROOT_SNAPSHOT_PROBE`], then a digest of the booted root's and of the
/// default snapshot's installed packages, read by [`chain_base`].
///
/// `[ -n "$p" ]` keeps an unparsed default path from reading the booted rpmdb
/// twice; `gpg-pubkey` entries are left out, as the transaction imports keys.
pub const CHAIN_BASE_PROBE: &str = concat!(
    r#"grep -E ' / ' /proc/self/mounts && btrfs subvolume get-default / && "#,
    default_snapshot_path!(),
    r#" && b=$(rpm -qa) && d=$(rpm --root "$p" -qa) && printf 'booted %s\ndefault %s\n' "$(printf '%s\n' "$b" | grep -v '^gpg-pubkey-' | sort | sha256sum | cut -d' ' -f1)" "$(printf '%s\n' "$d" | grep -v '^gpg-pubkey-' | sort | sha256sum | cut -d' ' -f1)""#
);

/// Why a host's transaction runs without its removals checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unchecked {
    /// The host's package manager has no dry run the guard can read.
    NoDryRun,
    /// The booted snapshot is not the btrfs default one.
    NotDefaultSnapshot {
        /// The subvolume id `/` is mounted from.
        mounted: u64,
        /// The btrfs default subvolume id.
        default: u64,
    },
    /// The btrfs default snapshot holds other packages than the booted one.
    DefaultSnapshotDiffers {
        /// The subvolume id `/` is mounted from.
        mounted: u64,
        /// The btrfs default subvolume id.
        default: u64,
    },
    /// [`ROOT_SNAPSHOT_PROBE`] failed or printed something unrecognised.
    SnapshotUnknown(String),
    /// [`CHAIN_BASE_PROBE`] failed or printed something unrecognised.
    PackagesUnknown(String),
    /// A [`DryRun::against_cached_metadata`] dry run exited as no successful
    /// one does, or left no complete stream, without reporting a solver
    /// problem.
    Unresolved {
        /// The dry run's exit code.
        exitcode: i32,
    },
}

impl fmt::Display for Unchecked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoDryRun => f.write_str("no dry run exists for this host"),
            Self::NotDefaultSnapshot { mounted, default } => write!(
                f,
                "the booted snapshot (subvolume {mounted}) is not the default one \
                 (subvolume {default}), and a dry run there is not known to read what \
                 the transaction starts from"
            ),
            Self::DefaultSnapshotDiffers { mounted, default } => write!(
                f,
                "the default snapshot (subvolume {default}) does not hold the same \
                 packages as the booted one (subvolume {mounted}), which the dry run reads"
            ),
            Self::SnapshotUnknown(why) => write!(
                f,
                "whether the booted snapshot is the default one could not be read ({why})"
            ),
            Self::PackagesUnknown(why) => write!(
                f,
                "whether the default snapshot holds the booted one's packages could not \
                 be read ({why})"
            ),
            Self::Unresolved { exitcode } => write!(
                f,
                "the dry run did not resolve against the cached repository metadata \
                 (exit {exitcode})"
            ),
        }
    }
}

/// Reads [`ROOT_SNAPSHOT_PROBE`]'s output: `Ok` when `/` is mounted from the
/// btrfs default subvolume.
///
/// # Errors
///
/// Returns why the host stays unchecked: another snapshot is the default, or
/// the output is not exactly one root mount with a `subvolid=` and one
/// `ID <n> …` line.
pub fn root_snapshot(exitcode: i32, stdout: &str) -> Result<(), Unchecked> {
    let (mounted, default) = subvolumes(exitcode, stdout).map_err(Unchecked::SnapshotUnknown)?;
    if mounted == default {
        Ok(())
    } else {
        Err(Unchecked::NotDefaultSnapshot { mounted, default })
    }
}

/// Reads [`CHAIN_BASE_PROBE`]'s output: `Ok` when the btrfs default snapshot
/// holds the same packages as the booted one, whichever snapshot is default.
///
/// # Errors
///
/// Returns why the host stays unchecked: the two package sets differ (read as
/// unknown when both are one subvolume), or the output is not
/// [`ROOT_SNAPSHOT_PROBE`]'s plus exactly one `booted <digest>`
/// and one `default <digest>` line.
pub fn chain_base(exitcode: i32, stdout: &str) -> Result<(), Unchecked> {
    let (mounted, default) = subvolumes(exitcode, stdout).map_err(Unchecked::PackagesUnknown)?;
    let digest = |label: &str| -> Result<&str, Unchecked> {
        let found: Vec<&str> = stdout
            .lines()
            .filter_map(|line| line.strip_prefix(label)?.strip_prefix(' '))
            .filter(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_hexdigit()))
            .collect();
        match found.as_slice() {
            [one] => Ok(one),
            other => Err(Unchecked::PackagesUnknown(format!(
                "{} {label} package digests were printed",
                other.len()
            ))),
        }
    };
    if digest("booted")? == digest("default")? {
        Ok(())
    } else if mounted == default {
        Err(Unchecked::PackagesUnknown(format!(
            "the booted and default package digests of subvolume {mounted} differ"
        )))
    } else {
        Err(Unchecked::DefaultSnapshotDiffers { mounted, default })
    }
}

/// The subvolume id `/` is mounted from and the btrfs default one, as
/// [`ROOT_SNAPSHOT_PROBE`] prints them.
fn subvolumes(exitcode: i32, stdout: &str) -> Result<(u64, u64), String> {
    match exitcode {
        0 => {}
        -1 => return Err("the check timed out or could not reach the host".to_owned()),
        code => return Err(format!("the check exited {code}")),
    }
    let roots: Vec<&str> = stdout
        .lines()
        .filter(|line| line.split_whitespace().nth(1) == Some("/"))
        .collect();
    let [root] = roots.as_slice() else {
        return Err(format!("{} root mounts were listed", roots.len()));
    };
    let Some(mounted) = root
        .split_whitespace()
        .nth(3)
        .and_then(|options| options.split(',').find_map(|o| o.strip_prefix("subvolid=")))
        .and_then(|id| id.parse::<u64>().ok())
    else {
        return Err("the root mount names no subvolume id".to_owned());
    };
    let defaults: Vec<u64> = stdout
        .lines()
        .filter_map(|line| line.strip_prefix("ID "))
        .filter_map(|rest| rest.split_whitespace().next()?.parse().ok())
        .collect();
    let [default] = defaults.as_slice() else {
        return Err(format!(
            "{} default subvolume ids were printed",
            defaults.len()
        ));
    };
    Ok((mounted, *default))
}

/// What the removal guard found across a group.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DryRuns {
    /// Each probed host's verdict: the packages the transaction removes there,
    /// or why it is refused.
    pub verdicts: BTreeMap<String, Result<Vec<String>, String>>,
    /// The hosts whose transaction runs unchecked, and why.
    pub unchecked: BTreeMap<String, Unchecked>,
}

/// Runs each host's dry run (`None`: the host has none the guard can read) and
/// judges it with [`judge_dry_run`] against the group's
/// [`extra_protected_packages`](OperationGroup::extra_protected_packages) names.
///
/// A [`DryRun::on_default_snapshot`] host first runs [`ROOT_SNAPSHOT_PROBE`],
/// a [`DryRun::on_chain_base`] one [`CHAIN_BASE_PROBE`]; unless
/// [`root_snapshot`] or [`chain_base`] accepts it, its dry run is not run.
/// A [`DryRun::against_cached_metadata`] host whose dry run yields no removal
/// set is named unchecked rather than refused.
///
/// Returns one verdict per probed host, and names every other host as
/// unchecked with the reason.
pub async fn probe_removals(
    group: &mut dyn OperationGroup,
    probes: Vec<(String, Option<DryRun>)>,
    requested: &[String],
) -> DryRuns {
    let mut commands = Vec::new();
    let mut gated = Vec::new();
    let mut unchecked = BTreeMap::new();
    for (host, probe) in probes {
        match probe {
            Some(probe) => match probe.gate.probe() {
                Some(check) => gated.push((host, check, probe)),
                None => commands.push((host, probe)),
            },
            None => {
                unchecked.insert(host, Unchecked::NoDryRun);
            }
        }
    }
    if !gated.is_empty() {
        let checks = gated
            .iter()
            .map(|(host, check, _)| (host.clone(), (*check).to_owned()))
            .collect();
        group.run(checks).await;
        for (host, _, probe) in gated {
            let output = group.last_output(&host);
            let verdict = probe
                .gate
                .judge(output.as_ref().map(|o| (o.exitcode, o.stdout.as_str())));
            match verdict {
                Ok(()) => commands.push((host, probe)),
                Err(why) => {
                    unchecked.insert(host, why);
                }
            }
        }
    }
    let mut verdicts = BTreeMap::new();
    if !commands.is_empty() {
        let runs = commands
            .iter()
            .map(|(host, probe)| (host.clone(), probe.command.clone()))
            .collect();
        group.run(runs).await;
        let extra = group.extra_protected_packages();
        for (host, probe) in commands {
            let output = group.last_output(&host);
            if probe.cached_metadata
                && let Some(why) = output
                    .as_ref()
                    .and_then(|o| unresolved(o.exitcode, &o.stdout))
            {
                unchecked.insert(host, why);
                continue;
            }
            let verdict = output
                .map_or_else(
                    || Err("no dry-run output was recorded".to_owned()),
                    |o| {
                        if probe.refuse_unrequested && solver_problem(o.exitcode, &o.stdout) {
                            return Err(FORCE_RESOLUTION_NEEDED.to_owned());
                        }
                        judge_dry_run(o.exitcode, &o.stdout, requested, extra)
                    },
                )
                .and_then(|removed| {
                    if probe.refuse_unrequested {
                        refuse_unrequested(removed, requested)
                    } else {
                        Ok(removed)
                    }
                });
            match &verdict {
                Ok(removed) if !removed.is_empty() => {
                    tracing::info!(host = %host, removes = %removed.join(", "), "dry run");
                }
                Ok(_) => {}
                Err(reason) => tracing::error!(host = %host, %reason, "transaction refused"),
            }
            verdicts.insert(host, verdict);
        }
    }
    for (host, why) in &unchecked {
        tracing::warn!(host = %host, %why, "the transaction's removals are not checked");
    }
    DryRuns {
        verdicts,
        unchecked,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> &'static str {
        match name {
            "leap156_rm_libcurl4" => {
                include_str!("../../tests/fixtures/zypper_dry_run/leap156_rm_libcurl4.xml")
            }
            "leap156_rm_curl" => {
                include_str!("../../tests/fixtures/zypper_dry_run/leap156_rm_curl.xml")
            }
            "leap156_rm_libzypp" => {
                include_str!("../../tests/fixtures/zypper_dry_run/leap156_rm_libzypp.xml")
            }
            "leap156_in_busybox_less" => {
                include_str!("../../tests/fixtures/zypper_dry_run/leap156_in_busybox_less.xml")
            }
            "leap156_downgrade_less" => {
                include_str!("../../tests/fixtures/zypper_dry_run/leap156_downgrade_less.xml")
            }
            "leap156_in_bash_nothing_to_do" => include_str!(
                "../../tests/fixtures/zypper_dry_run/leap156_in_bash_nothing_to_do.xml"
            ),
            "leap156_rm_missing" => {
                include_str!("../../tests/fixtures/zypper_dry_run/leap156_rm_missing.xml")
            }
            "leap156_rm_glibc_problem" => {
                include_str!("../../tests/fixtures/zypper_dry_run/leap156_rm_glibc_problem.xml")
            }
            "leap156_in_less_nonexistent" => {
                include_str!("../../tests/fixtures/zypper_dry_run/leap156_in_less_nonexistent.xml")
            }
            "tw_rm_libcurl4" => {
                include_str!("../../tests/fixtures/zypper_dry_run/tw_rm_libcurl4.xml")
            }
            "slmicro61_rm_curl" => {
                include_str!("../../tests/fixtures/zypper_dry_run/slmicro61_rm_curl.xml")
            }
            "slmicro61_rm_libcurl4_problem" => include_str!(
                "../../tests/fixtures/zypper_dry_run/slmicro61_rm_libcurl4_problem.xml"
            ),
            "sles161_rm_curl" => {
                include_str!("../../tests/fixtures/zypper_dry_run/sles161_rm_curl.xml")
            }
            "sles161_rm_libcurl4_problem" => {
                include_str!("../../tests/fixtures/zypper_dry_run/sles161_rm_libcurl4_problem.xml")
            }
            "slmicro61_in_strace" => {
                include_str!("../../tests/fixtures/zypper_dry_run/slmicro61_in_strace.xml")
            }
            "slmicro61_in_missing" => {
                include_str!("../../tests/fixtures/zypper_dry_run/slmicro61_in_missing.xml")
            }
            "slmicro61_in_oldpackage_curl" => {
                include_str!("../../tests/fixtures/zypper_dry_run/slmicro61_in_oldpackage_curl.xml")
            }
            "slmicro61_chain_base_default" => {
                include_str!("../../tests/fixtures/zypper_dry_run/slmicro61_chain_base_default.txt")
            }
            "slmicro61_chain_base_pending" => {
                include_str!("../../tests/fixtures/zypper_dry_run/slmicro61_chain_base_pending.txt")
            }
            "slmicro61_root_pending" => {
                include_str!("../../tests/fixtures/zypper_dry_run/slmicro61_root_pending.txt")
            }
            "slmicro61_in_strace.pkgdiff" => {
                include_str!("../../tests/fixtures/zypper_dry_run/slmicro61_in_strace.pkgdiff.txt")
            }
            "slmicro61_chain_in_strace.pkgdiff" => include_str!(
                "../../tests/fixtures/zypper_dry_run/slmicro61_chain_in_strace.pkgdiff.txt"
            ),
            "slmicro61_rm_curl.pkgdiff" => {
                include_str!("../../tests/fixtures/zypper_dry_run/slmicro61_rm_curl.pkgdiff.txt")
            }
            "sles161_rm_time" => {
                include_str!("../../tests/fixtures/zypper_dry_run/sles161_rm_time.xml")
            }
            "sles161_in_tree" => {
                include_str!("../../tests/fixtures/zypper_dry_run/sles161_in_tree.xml")
            }
            "sles161_in_missing" => {
                include_str!("../../tests/fixtures/zypper_dry_run/sles161_in_missing.xml")
            }
            "sles161_in_oldpackage_curl" => {
                include_str!("../../tests/fixtures/zypper_dry_run/sles161_in_oldpackage_curl.xml")
            }
            "sles161_chain_base_default" => {
                include_str!("../../tests/fixtures/zypper_dry_run/sles161_chain_base_default.txt")
            }
            "sles161_chain_base_pending" => {
                include_str!("../../tests/fixtures/zypper_dry_run/sles161_chain_base_pending.txt")
            }
            "sles161_root_pending" => {
                include_str!("../../tests/fixtures/zypper_dry_run/sles161_root_pending.txt")
            }
            "sles161_rm_time.pkgdiff" => {
                include_str!("../../tests/fixtures/zypper_dry_run/sles161_rm_time.pkgdiff.txt")
            }
            "sles161_in_tree.pkgdiff" => {
                include_str!("../../tests/fixtures/zypper_dry_run/sles161_in_tree.pkgdiff.txt")
            }
            "sles161_chain_in_tree.pkgdiff" => include_str!(
                "../../tests/fixtures/zypper_dry_run/sles161_chain_in_tree.pkgdiff.txt"
            ),
            "sles161_rm_curl.pkgdiff" => {
                include_str!("../../tests/fixtures/zypper_dry_run/sles161_rm_curl.pkgdiff.txt")
            }
            other => panic!("no fixture {other}"),
        }
    }

    fn strs(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn only_an_accepted_and_complete_dry_run_succeeded() {
        let complete = fixture("leap156_rm_curl");
        assert!(dry_run_succeeded(0, complete));
        assert!(dry_run_succeeded(106, complete));
        assert!(!dry_run_succeeded(104, complete));
        assert!(!dry_run_succeeded(-1, complete));
        assert!(!dry_run_succeeded(0, "<stream>"));
    }

    #[test]
    fn protected_matching_is_exact_except_for_the_grub2_family() {
        for name in [
            "zypper",
            "openssh-server",
            "kernel-default",
            "kernel-rt",
            "wicked",
            "grub2",
            "grub2-x86_64-efi",
            "kmod",
            "shim",
            "snapper",
            "sudo",
            "tukit",
        ] {
            assert!(is_protected(name), "{name}");
        }
        for name in [
            "zypper-log",
            "kernel-default-devel",
            "glibc-locale",
            "grub2x",
            "libcurl4",
        ] {
            assert!(!is_protected(name), "{name}");
        }
    }

    /// Catches `selinux-policy` or `selinux-policy-targeted` dropped from [`PROTECTED`].
    #[test]
    fn the_selinux_policy_store_is_protected_exactly() {
        for name in ["selinux-policy", "selinux-policy-targeted"] {
            assert!(is_protected(name), "{name}");
        }
        for name in ["selinux-policy-devel", "container-selinux"] {
            assert!(!is_protected(name), "{name}");
        }
    }

    /// Catches [`refuse_unrequested`] passing a removal nobody asked for,
    /// matching names by prefix, or refusing one of the requested packages.
    #[test]
    fn a_rollback_refuses_only_the_removals_it_was_not_asked_for() {
        let requested = strs(&["cockpit-ws", "cockpit"]);
        assert_eq!(
            refuse_unrequested(strs(&["cockpit"]), &requested),
            Ok(strs(&["cockpit"]))
        );
        assert!(refuse_unrequested(strs(&["cockpit-podman"]), &requested).is_err());
        assert_eq!(refuse_unrequested(Vec::new(), &requested), Ok(Vec::new()));
        let reason = refuse_unrequested(
            strs(&["cockpit", "container-selinux", "docker"]),
            &requested,
        )
        .unwrap_err();
        assert!(
            reason.contains("package(s) container-selinux, docker that are not"),
            "{reason}"
        );
        assert!(
            reason.contains("(all removals: cockpit, container-selinux, docker)"),
            "{reason}"
        );
    }

    #[test]
    fn a_cascading_removal_lists_every_package_it_takes() {
        assert_eq!(
            parse_removals(fixture("leap156_rm_libcurl4")).unwrap(),
            strs(&["curl", "libcurl4", "libzypp", "zypper"])
        );
        assert_eq!(
            parse_removals(fixture("tw_rm_libcurl4")).unwrap(),
            strs(&[
                "curl",
                "libcurl-mini4",
                "libzypp",
                "zypp-excludedocs",
                "zypp-no-recommends",
                "zypper"
            ])
        );
    }

    #[test]
    fn only_the_to_remove_list_counts() {
        // `busybox-less` is in `<to-install>`; progress elements carry `name=` too.
        assert_eq!(
            parse_removals(fixture("leap156_in_busybox_less")).unwrap(),
            strs(&["less"])
        );
        assert!(
            parse_removals(fixture("leap156_downgrade_less"))
                .unwrap()
                .is_empty()
        );
        assert!(
            parse_removals(fixture("leap156_in_bash_nothing_to_do"))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn output_that_is_not_a_complete_stream_is_unreadable() {
        let full = fixture("leap156_rm_libcurl4");
        let cut = &full[..full.find("</to-remove>").unwrap()];
        assert!(parse_removals(cut).is_err());
        assert!(parse_removals("").is_err());
        assert!(parse_removals("ok").is_err());
        assert_eq!(
            parse_removals("<stream><to-remove></stream>").unwrap_err(),
            "malformed XML: ill-formed XML: expected `</to-remove>`, but `</stream>` was found"
        );
    }

    #[test]
    fn a_cascade_into_a_protected_package_is_refused() {
        let reason = judge_dry_run(0, fixture("leap156_rm_libcurl4"), &strs(&["libcurl4"]), &[])
            .unwrap_err();
        assert!(
            reason.contains("protected package(s) libzypp, zypper"),
            "{reason}"
        );
        assert!(
            reason.contains("curl, libcurl4, libzypp, zypper"),
            "{reason}"
        );
        let reason =
            judge_dry_run(0, fixture("tw_rm_libcurl4"), &strs(&["libcurl4"]), &[]).unwrap_err();
        assert!(
            reason.contains("protected package(s) libzypp, zypper"),
            "{reason}"
        );
    }

    #[test]
    fn unprotected_dependants_proceed() {
        assert_eq!(
            judge_dry_run(0, fixture("leap156_rm_curl"), &strs(&["curl"]), &[]),
            Ok(strs(&["curl"]))
        );
        assert_eq!(
            judge_dry_run(
                0,
                fixture("leap156_in_busybox_less"),
                &strs(&["busybox-less"]),
                &[]
            ),
            Ok(strs(&["less"]))
        );
    }

    #[test]
    fn a_protected_package_the_command_names_is_not_refused() {
        // Asked for libzypp alone: zypper still goes with it, unasked.
        let reason =
            judge_dry_run(0, fixture("leap156_rm_libzypp"), &strs(&["libzypp"]), &[]).unwrap_err();
        assert!(reason.contains("protected package(s) zypper ("), "{reason}");
        assert_eq!(
            judge_dry_run(
                0,
                fixture("leap156_rm_libzypp"),
                &strs(&["libzypp", "zypper"]),
                &[]
            ),
            Ok(strs(&["libzypp", "zypper"]))
        );
    }

    #[test]
    fn a_configured_name_is_protected_exactly_on_top_of_the_built_in_list() {
        let extra = strs(&["curl"]);
        let reason = judge_dry_run(
            0,
            fixture("leap156_rm_libcurl4"),
            &strs(&["libcurl4"]),
            &extra,
        )
        .unwrap_err();
        assert!(
            reason.contains("protected package(s) curl, libzypp, zypper ("),
            "{reason}"
        );
        // A configured name the command asks for is not refused.
        assert_eq!(
            judge_dry_run(0, fixture("leap156_rm_curl"), &strs(&["curl"]), &extra),
            Ok(strs(&["curl"]))
        );
        // Exact, like the built-in names: no prefix match.
        assert_eq!(
            judge_dry_run(0, fixture("leap156_rm_curl"), &[], &strs(&["cur", "curl-"])),
            Ok(strs(&["curl"]))
        );
    }

    #[test]
    fn a_failed_or_unreadable_dry_run_fails_closed() {
        let reason = judge_dry_run(4, fixture("leap156_rm_glibc_problem"), &[], &[]).unwrap_err();
        assert!(reason.contains("exit 4"), "{reason}");
        let reason = judge_dry_run(-1, "", &[], &[]).unwrap_err();
        assert!(
            reason.starts_with("the dry run timed out or could not reach the host"),
            "{reason}"
        );
        let reason = judge_dry_run(0, "ok", &[], &[]).unwrap_err();
        assert!(reason.contains("could not be read"), "{reason}");
        assert!(judge_dry_run(106, fixture("leap156_rm_curl"), &[], &[]).is_ok());
    }

    /// `104` is zypper's informational "not found": it commits nothing, so a
    /// complete stream without a summary removes nothing.
    #[test]
    fn a_not_found_dry_run_removes_nothing() {
        assert_eq!(
            judge_dry_run(
                104,
                fixture("leap156_in_less_nonexistent"),
                &strs(&["less", "nonexistent-pkg-xyz"]),
                &[]
            ),
            Ok(Vec::new())
        );
        assert_eq!(
            judge_dry_run(104, fixture("leap156_rm_missing"), &[], &[]),
            Ok(Vec::new())
        );
    }

    #[test]
    fn a_not_found_dry_run_with_a_summary_is_judged() {
        let reason = judge_dry_run(
            104,
            fixture("leap156_rm_libcurl4"),
            &strs(&["libcurl4"]),
            &[],
        )
        .unwrap_err();
        assert!(
            reason.contains("protected package(s) libzypp, zypper"),
            "{reason}"
        );
    }

    #[test]
    fn a_cut_off_not_found_dry_run_fails_closed() {
        let full = fixture("leap156_in_less_nonexistent");
        let cut = &full[..full.find("</stream>").unwrap()];
        let reason = judge_dry_run(104, cut, &[], &[]).unwrap_err();
        assert!(reason.contains("could not be read"), "{reason}");
    }

    /// A not-found dry run carries zypper's "No provider" error, so `show_log`
    /// keeps its XML.
    #[test]
    fn a_not_found_dry_run_is_not_a_success() {
        assert!(!dry_run_succeeded(
            104,
            fixture("leap156_in_less_nonexistent")
        ));
    }

    /// Read-only roots answer the same summary layout; patterns are not packages.
    #[test]
    fn a_transactional_root_dry_run_lists_its_removed_packages() {
        assert_eq!(
            judge_dry_run(0, fixture("sles161_rm_curl"), &strs(&["curl"]), &[]),
            Ok(strs(&["curl", "qam-refhost-setup"]))
        );
        assert_eq!(
            judge_dry_run(0, fixture("slmicro61_rm_curl"), &strs(&["curl"]), &[]),
            Ok(strs(&[
                "curl",
                "dracut-kiwi-lib",
                "dracut-kiwi-oem-dump",
                "dracut-kiwi-oem-repart",
                "guestfs-tools",
                "patterns-base-base",
                "patterns-base-kvm_host",
                "patterns-base-transactional",
                "patterns-micro-defaults",
                "qam-refhost-setup",
            ]))
        );
    }

    /// Removing `libcurl4` would take `transactional-update`'s `zypper`: the
    /// solver stops at a problem prompt and exits `4`.
    #[test]
    fn a_transactional_root_problem_dry_run_is_refused() {
        for name in [
            "slmicro61_rm_libcurl4_problem",
            "sles161_rm_libcurl4_problem",
        ] {
            let reason = judge_dry_run(4, fixture(name), &strs(&["libcurl4"]), &[]).unwrap_err();
            assert!(
                reason.starts_with("the dry run failed (exit 4)"),
                "{name}: {reason}"
            );
            assert_eq!(parse_removals(fixture(name)), Ok(Vec::new()), "{name}");
        }
    }

    #[test]
    fn a_cached_metadata_dry_run_is_unresolved_only_without_a_verdict_or_a_problem() {
        for name in [
            "slmicro61_rm_libcurl4_problem",
            "sles161_rm_libcurl4_problem",
            "leap156_rm_glibc_problem",
        ] {
            assert_eq!(unresolved(4, fixture(name)), None, "{name}");
        }
        assert_eq!(unresolved(0, fixture("slmicro61_in_strace")), None);
        assert_eq!(unresolved(104, fixture("slmicro61_in_missing")), None);
        assert_eq!(unresolved(-1, ""), None);

        let problem = fixture("slmicro61_rm_libcurl4_problem");
        let cut = &problem[..problem.find("</stream>").unwrap()];
        for (exitcode, stdout) in [
            (1, ""),
            (4, ""),
            (4, cut),
            (1, problem),
            (4, fixture("slmicro61_in_strace")),
            (0, cut),
        ] {
            assert_eq!(
                unresolved(exitcode, stdout),
                Some(Unchecked::Unresolved { exitcode }),
                "exit {exitcode}: {stdout}"
            );
        }
    }

    #[test]
    fn a_solver_problem_needs_exit_4_a_complete_stream_and_its_description() {
        let problem = fixture("leap156_rm_glibc_problem");
        assert!(solver_problem(4, problem));
        let cut = &problem[..problem.find("</stream>").unwrap()];
        assert!(!solver_problem(4, cut));
        assert!(!solver_problem(1, problem));
        assert!(!solver_problem(4, fixture("leap156_rm_curl")));
    }

    /// `/proc/self/mounts`' root line and `btrfs subvolume get-default /`, as
    /// captured on SL Micro 6.1 and SLES 16.1 (see `PROVENANCE.md`).
    const SLMICRO61_ROOT: &str = "/dev/vda3 / btrfs ro,seclabel,relatime,discard=async,space_cache=v2,subvolid=3840,subvol=/@/.snapshots/189/snapshot 0 0\n\
        ID 3840 gen 328046 top level 257 path @/.snapshots/189/snapshot\n";
    const SLES161_ROOT: &str = "/dev/vda2 / btrfs ro,relatime,discard=async,space_cache=v2,subvolid=2494,subvol=/@/.snapshots/596/snapshot 0 0\n\
        ID 2494 gen 16597 top level 265 path @/.snapshots/596/snapshot\n";

    #[test]
    fn a_root_mounted_from_the_default_subvolume_is_judged() {
        assert_eq!(root_snapshot(0, SLMICRO61_ROOT), Ok(()));
        assert_eq!(root_snapshot(0, SLES161_ROOT), Ok(()));
    }

    #[test]
    fn a_root_mounted_from_another_subvolume_is_not() {
        // Captured after a repository refresh left its snapshot as the default.
        assert_eq!(
            root_snapshot(0, fixture("slmicro61_root_pending")),
            Err(Unchecked::NotDefaultSnapshot {
                mounted: 3580,
                default: 3898
            })
        );
        assert_eq!(
            root_snapshot(0, fixture("sles161_root_pending")),
            Err(Unchecked::NotDefaultSnapshot {
                mounted: 2667,
                default: 2682
            })
        );
    }

    #[test]
    fn an_unreadable_root_snapshot_is_unknown() {
        let unknown = |why: &str| Err(Unchecked::SnapshotUnknown(why.to_owned()));
        assert_eq!(
            root_snapshot(1, SLES161_ROOT),
            unknown("the check exited 1")
        );
        assert_eq!(
            root_snapshot(-1, SLES161_ROOT),
            unknown("the check timed out or could not reach the host")
        );
        let root_line = SLES161_ROOT.lines().next().unwrap();
        let id_line = SLES161_ROOT.lines().nth(1).unwrap();
        assert_eq!(
            root_snapshot(0, id_line),
            unknown("0 root mounts were listed")
        );
        assert_eq!(
            root_snapshot(0, &format!("{root_line}\n{root_line}\n{id_line}\n")),
            unknown("2 root mounts were listed")
        );
        assert_eq!(
            root_snapshot(0, &SLES161_ROOT.replace("subvolid=2494", "subvolid=x")),
            unknown("the root mount names no subvolume id")
        );
        assert_eq!(
            root_snapshot(0, root_line),
            unknown("0 default subvolume ids were printed")
        );
        assert_eq!(
            root_snapshot(0, &format!("{SLES161_ROOT}{id_line}\n")),
            unknown("2 default subvolume ids were printed")
        );
    }

    /// The names a `diff` of the booted and the new snapshot's `rpm -qa`
    /// lists as gone (`<`).
    fn pkgdiff_removed(diff: &str) -> Vec<String> {
        diff.lines()
            .filter_map(|l| l.strip_prefix("< "))
            .map(str::to_owned)
            .collect()
    }

    /// Each dry run on a booted transactional root next to what the real
    /// `transactional-update` transaction then removed (see `PROVENANCE.md`).
    #[test]
    fn a_transactional_dry_run_removes_what_the_transaction_removed() {
        for (xml, diff) in [
            ("sles161_rm_time", "sles161_rm_time.pkgdiff"),
            ("sles161_rm_curl", "sles161_rm_curl.pkgdiff"),
            ("slmicro61_rm_curl", "slmicro61_rm_curl.pkgdiff"),
            ("sles161_in_tree", "sles161_in_tree.pkgdiff"),
            ("sles161_in_tree", "sles161_chain_in_tree.pkgdiff"),
            ("slmicro61_in_strace", "slmicro61_in_strace.pkgdiff"),
            ("slmicro61_in_strace", "slmicro61_chain_in_strace.pkgdiff"),
        ] {
            let removed = pkgdiff_removed(fixture(diff));
            assert_eq!(parse_removals(fixture(xml)), Ok(removed), "{xml} / {diff}");
        }
        // Arms the loop: the cascading pairs do remove something.
        assert_eq!(
            pkgdiff_removed(fixture("slmicro61_rm_curl.pkgdiff")).len(),
            10
        );
    }

    #[test]
    fn a_transactional_install_or_downgrade_dry_run_is_judged_by_its_removals() {
        assert_eq!(
            judge_dry_run(0, fixture("slmicro61_in_strace"), &strs(&["strace"]), &[]),
            Ok(Vec::new())
        );
        assert_eq!(
            judge_dry_run(0, fixture("sles161_in_tree"), &strs(&["tree"]), &[]),
            Ok(Vec::new())
        );
        for name in ["slmicro61_in_oldpackage_curl", "sles161_in_oldpackage_curl"] {
            assert!(dry_run_succeeded(0, fixture(name)), "{name}");
            assert_eq!(
                judge_dry_run(0, fixture(name), &strs(&["curl"]), &[]),
                Ok(Vec::new()),
                "{name}"
            );
        }
        for name in ["slmicro61_in_missing", "sles161_in_missing"] {
            assert_eq!(
                judge_dry_run(104, fixture(name), &strs(&["nonexistent-pkg-xyz"]), &[]),
                Ok(Vec::new()),
                "{name}"
            );
        }
    }

    #[test]
    fn a_default_snapshot_holding_the_booted_packages_is_judged() {
        for name in [
            "slmicro61_chain_base_default",
            "sles161_chain_base_default",
            "slmicro61_chain_base_pending",
            "sles161_chain_base_pending",
        ] {
            assert_eq!(chain_base(0, fixture(name)), Ok(()), "{name}");
        }
    }

    #[test]
    fn a_default_snapshot_holding_other_packages_is_not() {
        // Constructed: the pending capture with the default's digest changed.
        let pending = fixture("sles161_chain_base_pending");
        let differs = pending.replace("default 2f06", "default 0f06");
        assert_ne!(differs, pending);
        assert_eq!(
            chain_base(0, &differs),
            Err(Unchecked::DefaultSnapshotDiffers {
                mounted: 2667,
                default: 2682
            })
        );
    }

    #[test]
    fn an_unreadable_chain_base_is_unknown() {
        let unknown = |why: &str| Err(Unchecked::PackagesUnknown(why.to_owned()));
        let pending = fixture("slmicro61_chain_base_pending");
        let without = |label: &str| -> String {
            pending
                .lines()
                .filter(|l| !l.starts_with(label))
                .map(|l| format!("{l}\n"))
                .collect()
        };
        assert_eq!(
            chain_base(0, &without("default ")),
            unknown("0 default package digests were printed")
        );
        assert_eq!(
            chain_base(0, &without("booted ")),
            unknown("0 booted package digests were printed")
        );
        assert_eq!(
            chain_base(0, &format!("{pending}booted 00\n")),
            unknown("2 booted package digests were printed")
        );
        assert_eq!(
            chain_base(0, &pending.replace("default da1a", "default xa1a")),
            unknown("0 default package digests were printed")
        );
        assert_eq!(chain_base(1, pending), unknown("the check exited 1"));
        assert_eq!(
            chain_base(-1, pending),
            unknown("the check timed out or could not reach the host")
        );
        assert_eq!(
            chain_base(0, &without("ID ")),
            unknown("0 default subvolume ids were printed")
        );
    }

    #[test]
    fn differing_digests_of_one_subvolume_are_unknown() {
        let pending = fixture("sles161_chain_base_pending");
        let same_id = pending.replace("ID 2682 ", "ID 2667 ");
        assert_ne!(same_id, pending);
        assert_eq!(chain_base(0, &same_id), Ok(()));
        assert_eq!(
            chain_base(0, &same_id.replace("default 2f06", "default 0f06")),
            Err(Unchecked::PackagesUnknown(
                "the booted and default package digests of subvolume 2667 differ".to_owned()
            ))
        );
    }

    /// Runs [`CHAIN_BASE_PROBE`] under `sh` with `btrfs` and `rpm` stubbed on
    /// `PATH`, `rpm` printing `booted` for the booted root and `default` for
    /// `--root`, and returns its `booted` and `default` digests.
    #[cfg(target_os = "linux")]
    fn chain_base_digests(booted: &str, default: &str) -> (String, String) {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;

        let dir = tempfile::tempdir().unwrap();
        let stub = |name: &str, body: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        stub(
            "btrfs",
            "echo 'ID 2682 gen 17892 top level 265 path @/.snapshots/648/snapshot'\n",
        );
        std::fs::write(dir.path().join("booted"), booted).unwrap();
        std::fs::write(dir.path().join("default"), default).unwrap();
        stub(
            "rpm",
            &format!(
                "if [ \"$1\" = --root ]; then cat '{0}/default'; else cat '{0}/booted'; fi\n",
                dir.path().display()
            ),
        );
        let path = format!(
            "{}:{}",
            dir.path().display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let out = Command::new("sh")
            .args(["-c", CHAIN_BASE_PROBE])
            .env("PATH", path)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let stdout = String::from_utf8(out.stdout).unwrap();
        let digest = |label: &str| -> String {
            let found: Vec<&str> = stdout
                .lines()
                .filter_map(|l| l.strip_prefix(label)?.strip_prefix(' '))
                .collect();
            let [one] = found.as_slice() else {
                panic!("{label}: {stdout}");
            };
            assert!(
                one.len() == 64 && one.bytes().all(|b| b.is_ascii_hexdigit()),
                "{label}: {stdout}"
            );
            (*one).to_owned()
        };
        (digest("booted"), digest("default"))
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_chain_base_probe_ignores_package_order_and_gpg_pubkeys_only() {
        let booted = "zypper-1.14\ngpg-pubkey-09d9ea69-645b99ce\nbash-5.2\n";
        let cases = [
            ("bash-5.2\nzypper-1.14\n", true),
            ("zypper-1.14\nbash-5.2\n", true),
            (
                "bash-5.2\nzypper-1.14\ngpg-pubkey-3fa1d6ce-67c856ee\n",
                true,
            ),
            (
                "bash-5.2\ngpg-pubkey-09d9ea69-645b99ce\nzypper-1.15\n",
                false,
            ),
            ("bash-5.2\ngpg-pubkey-09d9ea69-645b99ce\n", false),
        ];
        for (default, same) in cases {
            let (b, d) = chain_base_digests(booted, default);
            assert_eq!(b == d, same, "{default:?}");
        }
    }

    #[test]
    fn the_chain_base_probe_prints_the_root_snapshot_probes_lines_first() {
        assert!(CHAIN_BASE_PROBE.starts_with(&format!("{ROOT_SNAPSHOT_PROBE} && ")));
        assert!(CHAIN_BASE_PROBE.contains(r#"[ -n "$p" ]"#));
    }
}
