//! The bespoke (non-template) update flows: `perform_prepare`,
//! `perform_downgrade`, `perform_update`.
//!
//! Unlike install/uninstall (which route through the shared [`Operation`]
//! template), these three are deliberately open-coded: they have per-package
//! loops, `set_repo` add/remove fan-outs, package-version comparison, and (for
//! `update`) a two-phase try/finally that cleans the test repos up on success
//! while **keeping** them on failure for retry/diagnosis.
//!
//! They need `get_package_list` / `set_repo`, so they live in this crate and
//! `mtui-hosts` stays free of a `mtui-testreport` dependency. Each host's
//! command templates come from the [`WorkflowRegistry`] (`ActionCommands` +
//! `CheckFn`), keyed on `(system.get_release(), transactional)`.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use mtui_hosts::target::{history, removal};
use mtui_hosts::{
    CleanupReport, Command, HostError, HostsGroup, LockOutcome, LostHold, Operation,
    OperationGroup, RebootFailure, RebootFailureCause, RepoFailure, RepoOp, RepoOutcome, SetRepo,
    TestRepos,
};
use mtui_types::hostlog::Build;
use mtui_types::package::VersionCheck;
use mtui_types::sanitize::{QUOTE_LIMIT, one_line};
use mtui_types::shellquote::quote_args;
use mtui_types::system::SystemProduct;
use mtui_types::{RPMVersion, RequestReviewID, TargetState};
use tracing::{debug, error, info, warn};

use crate::update_workflow::UpdateOptions;
use crate::update_workflow::actions::ActionCommands;
use crate::update_workflow::actions::downgrade::TRANSACTIONAL_ROLLBACK;
use crate::update_workflow::actions::update::removes_repos;
use crate::update_workflow::checks::prepare::{
    exited_clean, may_have_installed, own_stderr, skipped_repos,
};
use crate::update_workflow::checks::update::{inline_cleanup, probe_marked};
use crate::update_workflow::checks::{CheckArgs, CheckFn, Diagnostic};
use crate::update_workflow::{Role, UpdateError, WorkflowRegistry};

/// A per-host command map paired with the transactional-host reboot map, as
/// built by [`build_update_maps`] (`(commands, reboot)`).
type UpdateMaps = (BTreeMap<String, String>, BTreeMap<String, String>);

/// Why an update did not apply.
///
/// The variants answer one question — **can the rollback downgrade repair any
/// host that failed?** — because the rollback reverts *every* patched host it
/// can repair, the healthy ones included. `Check` and `RebootNotTaken` answer
/// yes and carry those hosts as their [`RollbackScope`]; the rest answer no for
/// reasons an operator needs kept apart. All collapse to a single
/// [`UpdateError`] at the command boundary.
///
/// "No patch was dispatched" is not "the host is untouched": an abort after a
/// *completed* `prepare` leaves its packages installed, so the prepare writes
/// its own `/var/log/mtui.log` row.
#[derive(Debug, PartialEq, Eq)]
pub enum UpdateFailure {
    /// One or more hosts failed the `updater` check after the command ran.
    Check(UpdateError, RollbackScope),
    /// The pre-update `prepare` step could not run: no preparer for a host's
    /// key, the operation lock was contended, or the issue repo could not be
    /// set. No patch was dispatched, so no rollback; `--noprepare` is the
    /// opt-out. A prepare that *ran* and only reported a package-manager
    /// failure warns and lets the update proceed (see `PrepareFailure`).
    Prepare(UpdateError),
    /// A concrete target has no updater doer; a hard failure rather than a
    /// logged success.
    MissingUpdater(UpdateError),
    /// Cooperative cancellation stopped the flow at a step boundary. Skips the
    /// rollback: it is itself a multi-minute downgrade, so it would *extend* the
    /// work the caller just asked to stop.
    Cancelled(UpdateError),
    /// A transactional host rebooted after a successful patch and did not
    /// reconnect. Skips the rollback: the host is unreachable, and the rollback
    /// reaches every patched host, so it would revert the *healthy* hosts on
    /// behalf of one that cannot be reached either way.
    Reboot(UpdateError),
    /// A transactional host was patched but its reboot never took effect while
    /// the host stayed **reachable**: the command was never dispatched, or the
    /// boot id was unchanged. Unlike [`Reboot`](Self::Reboot) this *does* roll
    /// back — the host serves the old snapshot while the group runs the new
    /// packages (the split-brain the rollback undoes). Also used when such a
    /// reboot follows a [`ProbeFailed`](Self::ProbeFailed) peer; that peer ran no
    /// patch, so the rollback skips it.
    RebootNotTaken(UpdateError, RollbackScope),
    /// The update command never ran to completion on any host whose patch
    /// failed — it timed out, or the connection dropped part-way
    /// (`Target::run`'s `-1`).
    ///
    /// Skips the rollback, but `-1` is a sentinel, not a liveness verdict: the
    /// flow either lost the host, or the command outlived its timeout on a host
    /// that is up, and since rpm masks signals inside its transaction, a
    /// downgrade would fire a second transaction at a host whose first was never
    /// observed to end. The state is unknown, not known-bad as under
    /// [`Check`](Self::Check).
    ///
    /// Used when **no** failed host is repairable and at least one is `-1`,
    /// including a mix with [`ProbeFailed`](Self::ProbeFailed) hosts (the more
    /// conservative label). A mix with a real check failure still rolls back on
    /// behalf of the repairable host, leaving the `-1` host alone: its lock,
    /// unreadable on a lost host, would stop the peer's rollback.
    ///
    /// The transactional peers whose patch passed are still rebooted, and one
    /// whose reboot then fails is named beside the failed host, never rolled
    /// back.
    NotRun(UpdateError),
    /// Every host whose patch failed ran the update command and reported that
    /// it could not work out what to patch, so none dispatched a patch
    /// (`checks::update`'s `probe_failure`). Its peers are finished as under
    /// [`NotRun`](Self::NotRun), except that a reachable peer whose reboot did
    /// not take routes to [`RebootNotTaken`](Self::RebootNotTaken).
    ///
    /// Skips the rollback for a *stronger* reason than [`NotRun`](Self::NotRun):
    /// a definite verdict. Nothing is half-applied, so the rollback would revert
    /// every healthy patched peer over a probe that broke on one host; it is the
    /// operator's `zypper` view that needs attention, not the packages. A run
    /// mixing one of these with a `-1` host is labelled [`NotRun`](Self::NotRun).
    ProbeFailed(UpdateError),
    /// The patch left out one or more hosts the update does not cover: `prepare`
    /// refused them because their products compose none of the update's
    /// packages or because the removal guard refused their transaction, or the
    /// update's repositories would not reach them
    /// ([`RepoOutcome::reach`]). The other hosts were patched normally; when
    /// every enabled host was left out, nothing was dispatched at all.
    ///
    /// Skips the rollback: an excluded host received no patch to undo. A patched
    /// peer's [`Check`](Self::Check) or [`RebootNotTaken`](Self::RebootNotTaken)
    /// failure outranks it, and that rollback leaves the excluded hosts alone.
    Excluded(UpdateError),
    /// One or more hosts' test update repository genuinely failed to register
    /// (a verified `zypper ar` failure, a failed `rr`, the unknown-cmd
    /// safeguard, or a failed refresh on a read-only-root host) after the
    /// `RepoOp::Add` fan-out. Each such host is excluded, its partial add
    /// undone, and its lock released before the patch is dispatched to its
    /// peers; when every eligible host failed, nothing was dispatched at all.
    ///
    /// Skips the rollback for the same reason as [`Excluded`](Self::Excluded).
    RepoAdd(UpdateError),
    /// The operation lock could not be taken on every eligible host: another
    /// owner holds it, its state was unreadable, or the lockfile could not be
    /// written. The locks taken are already released and no repository was added
    /// or patch dispatched, so there is nothing to roll back.
    LockFailed(UpdateError),
}

impl UpdateFailure {
    /// The hosts [`perform_update_with_rollback`] rolls back on this failure,
    /// `None` when it rolls nothing back: the one rule its rollback and the
    /// update's degradation text share. Exhaustive, so a new variant cannot
    /// default to no rollback.
    fn rollback(&self) -> Option<&RollbackScope> {
        match self {
            Self::Check(_, scope) | Self::RebootNotTaken(_, scope) => Some(scope),
            Self::Prepare(_)
            | Self::MissingUpdater(_)
            | Self::Cancelled(_)
            | Self::Reboot(_)
            | Self::NotRun(_)
            | Self::ProbeFailed(_)
            | Self::Excluded(_)
            | Self::RepoAdd(_)
            | Self::LockFailed(_) => None,
        }
    }

    /// The error every variant carries.
    fn error(&self) -> &UpdateError {
        match self {
            Self::Check(e, _)
            | Self::Prepare(e)
            | Self::MissingUpdater(e)
            | Self::Cancelled(e)
            | Self::Reboot(e)
            | Self::RebootNotTaken(e, _)
            | Self::NotRun(e)
            | Self::ProbeFailed(e)
            | Self::Excluded(e)
            | Self::RepoAdd(e)
            | Self::LockFailed(e) => e,
        }
    }
}

pub use rollback_scope::RollbackScope;

/// Its own module so that [`RollbackScope::new`] is the only way to build one,
/// even from this file.
mod rollback_scope {
    use std::collections::BTreeSet;

    /// The hosts an update's rollback reaches: every host its patch was
    /// dispatched to, except one whose failure the rollback cannot repair. A
    /// host whose update probe failed ran no patch; one whose patch result is
    /// unknown (`-1`) is left as [`UpdateFailure::NotRun`](super::UpdateFailure::NotRun)
    /// leaves it.
    ///
    /// Never empty: it is built around the host whose failure calls for the
    /// rollback, so a rollback route cannot turn the repair into a no-op.
    #[derive(Debug, PartialEq, Eq)]
    pub struct RollbackScope(BTreeSet<String>);

    impl RollbackScope {
        /// The scope of a rollback that `failed` calls for, over `repairable`,
        /// the patched hosts it can repair; `failed` is always in it.
        pub(super) fn new(failed: String, repairable: impl IntoIterator<Item = String>) -> Self {
            let mut hosts: BTreeSet<String> = repairable.into_iter().collect();
            hosts.insert(failed);
            Self(hosts)
        }

        /// The hosts, sorted.
        #[must_use]
        pub fn hosts(&self) -> &BTreeSet<String> {
            &self.0
        }
    }
}

/// Drives [`perform_update`] for the report's `rrid` (`$repa` selector and
/// history id) and rolls the packages back via [`perform_downgrade_for`],
/// before re-surfacing the original error, on the two failures that leave the
/// group repairable: a *check* failure, and a reboot that did not take effect
/// on a reachable host ([`UpdateFailure::RebootNotTaken`]), as
/// [`UpdateFailure::rollback`] decides.
///
/// The rollback reaches only the failure's [`RollbackScope`]: the hosts the
/// patch was dispatched to, less any it cannot repair (see
/// [`UpdateFailure::NotRun`]).
///
/// Every other failure re-surfaces without a rollback attempt: it installed
/// nothing, or only on hosts that completed, which it names (see
/// [`UpdateError::completed`]). The rollback is best-effort and *can* fail:
/// [`perform_downgrade_for`] raises when a host
///
/// - has a version probe that never answered,
/// - has no version probe (a YUM host), or
/// - is refused by the removal guard.
///
/// The call site logs that at WARN and re-surfaces the original update error,
/// so a failed rollback can never bury the failure it was repairing. Unless
/// `options.allow_removal`, the rollback runs the removal guard like
/// `downgrade`: a refused host is not rolled back and is named, with its
/// reason, in the failed-rollback degradation.
pub async fn perform_update_with_rollback(
    report: &dyn SetRepo,
    rrid: Option<&RequestReviewID>,
    packages: &[String],
    targets: &mut HostsGroup,
    options: UpdateOptions,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<(), UpdateError> {
    let Some(rrid) = rrid else {
        debug!("perform_update: no RRID loaded; nothing to update");
        return Ok(());
    };
    let id = rrid.to_string();
    let failure = match perform_update(
        targets,
        report,
        packages,
        &rrid.maintenance_id,
        &rrid.review_id.to_string(),
        Some(&id),
        options,
        diagnostics,
    )
    .await
    {
        Ok(()) => return Ok(()),
        Err(failure) => failure,
    };
    if let Some(scope) = failure.rollback() {
        error!("Update failed");
        warn!("Error while updating. Rolling back changes");
        let hosts = scope.hosts();
        // The downgrade's own checkpoint must not see a cancel that landed
        // during the run phase: its checkpoint before the transaction would
        // otherwise abort the recovery before anything is sent.
        let token = targets.suspend_cancellation();
        // A failed check stops every reboot, so no host booted its patch.
        let after_patch = match failure {
            UpdateFailure::Check(..) => AfterPatch::NotRebooted,
            _ => AfterPatch::MaybeRebooted,
        };
        // Best-effort: a failed downgrade must never bury the original
        // update error, so its result is logged and diagnosed, not returned.
        if let Err(de) = perform_downgrade_for(
            targets,
            hosts,
            report,
            packages,
            Some(&id),
            Some(after_patch),
            // Guarded like `downgrade`; a refused host stays on the update.
            options.allow_removal,
            diagnostics,
        )
        .await
        {
            warn!(error = %de, "rollback downgrade failed");
            let unrestored: Vec<&str> = hosts
                .iter()
                .filter(|h| !de.completed().contains(h))
                .map(String::as_str)
                .collect();
            diagnostics.push(Diagnostic::degradation(format!(
                "the update failed and the automatic rollback also failed ({de}); \
                 {} may be left partly updated",
                unrestored.join(", ")
            )));
        }
        targets.set_cancel_token(token);
        let rolled: Vec<String> = hosts.iter().cloned().collect();
        let clauses = repos_left_clauses(targets, &rolled);
        if !clauses.is_empty() {
            let message = format!("after the rollback, {}", clauses.join("; "));
            warn!("{message}");
            diagnostics.push(Diagnostic::degradation(message));
        }
    }
    match failure {
        UpdateFailure::Prepare(e) => {
            error!(
                error = %e,
                "update aborted: prepare could not run (rerun with --noprepare to patch anyway)"
            );
            Err(e)
        }
        UpdateFailure::MissingUpdater(e) => {
            error!(error = %e, "update failed");
            Err(e)
        }
        UpdateFailure::Cancelled(e) => {
            info!(reason = %e, "update cancelled");
            Err(e)
        }
        UpdateFailure::Reboot(e) | UpdateFailure::NotRun(e) => {
            error!(error = %e, "update failed");
            Err(e)
        }
        UpdateFailure::ProbeFailed(e) => {
            error!(error = %e, "update failed: could not determine what to patch");
            Err(e)
        }
        UpdateFailure::Excluded(e) => {
            error!(error = %e, "update did not run on every host");
            Err(e)
        }
        UpdateFailure::RepoAdd(e) => {
            error!(error = %e, "update did not run on every host: test repository add failed");
            Err(e)
        }
        UpdateFailure::LockFailed(e) => {
            error!(error = %e, "update aborted: could not take the operation lock on every host");
            Err(e)
        }
        // Logged and rolled back above.
        UpdateFailure::Check(e, _) | UpdateFailure::RebootNotTaken(e, _) => Err(e),
    }
}

/// Records a workflow op in the remote history file of each of `hosts`.
///
/// Called after the command has dispatched, without the hosts it was certainly
/// never sent to — a row must never claim work that never started — but
/// *before* any transactional reboot, since a host that does not come back can
/// no longer be written to.
///
/// `id_field` carries the RRID for the ops that log one (`update`,
/// `downgrade-sent`, `downgrade`, and `prepare` unless `--installed`). A `downgrade`
/// row is the exception to the dispatch rule: it is written after the verdict,
/// for the verified hosts only. `install`/`uninstall` write their row from
/// `OperationGroup::run` instead.
///
/// Scoped because no op's fan-out is guaranteed to reach the whole group:
/// `prepare` drops hosts whose release key does not resolve or whose template
/// does not render, so a group-wide row would contradict its own verdict in a
/// file other tools parse.
pub async fn add_op_history_for(
    targets: &mut HostsGroup,
    hosts: &BTreeSet<String>,
    op: &str,
    id_field: Option<&str>,
    packages: &[String],
) {
    let fields = history::op_fields(op, id_field, packages);
    targets.add_history(&fields, Some(hosts)).await;
}

/// The `$repa` maintenance-selector for an update.
fn repa_for(maintenance_id: &str, review_id: &str) -> String {
    format!(":p={maintenance_id}:{review_id}")
}

/// Why a pre-update `prepare` did not succeed, split by whether the update
/// may still proceed.
///
/// `transactional-update` writes progress to stderr on a *successful* run (see
/// `prepare_body`'s note on the reboot gate), so a per-host package-manager
/// complaint is too noisy to hard-abort `update` on. Whether prepare could even
/// *run* is a reliable signal.
enum PrepareFailure {
    /// Prepare never ran: no preparer for a host's key, the operation lock
    /// was contended, or the issue repo could not be set. Nothing was
    /// installed and the update's premise is broken — the update aborts.
    DidNotRun(UpdateError),
    /// Prepare ran and one or more hosts reported trouble from the package
    /// manager. Warn and continue. Also carries per-host no-command-built
    /// failures: `update` warns there because `build_update_maps` re-detects the
    /// unresolved-key cause moments later and aborts with `MissingUpdater`.
    ///
    /// `failures` is never empty; the prepare's verdict is their aggregate,
    /// with `completed` as its completed hosts. `left_out` names the hosts
    /// nothing was installed on because their products compose none of the
    /// packages or the removal guard refused them. `update` excludes exactly
    /// those from its patch; it cannot otherwise tell them from the
    /// package-manager noise this variant tolerates.
    HostReported {
        failures: Vec<UpdateError>,
        completed: Vec<String>,
        left_out: BTreeMap<String, LeftOut>,
    },
    /// A cancellation checkpoint, not a failure.
    Cancelled(UpdateError),
}

/// Why a prepare left a host without a package baseline.
enum LeftOut {
    /// The host's products, named here, compose none of the packages.
    Uncomposed(String),
    /// The removal guard refused the host's transaction, for this reason.
    Refused(String),
}

/// One host's label for missing-doer errors: `host (Product version,
/// transactional|non-transactional)`. Both halves of the
/// `(release, transactional)` key are always spelled out, so the message never
/// asks the operator to infer the key.
fn unresolved_host_label(target: &mtui_hosts::Target) -> String {
    format!("{} ({})", target.hostname(), HostProductKey::of(target))
}

/// Whether `name` is no product at all: empty, or the `unknown` sentinel of a
/// system that was never parsed.
fn is_unknown_product(name: &str) -> bool {
    name.is_empty() || name == "unknown"
}

/// Product text from a host's product file, as one bounded line.
fn product_text(text: &str) -> String {
    one_line(text, Some(QUOTE_LIMIT))
}

/// A host's base product and root mode as the operator reads them:
/// `Product version, transactional|non-transactional`, or the undecided root
/// mode. It keeps the full base
/// version (`15-SP6`), not the release the workflow tables are keyed by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostProductKey {
    product: String,
    version: String,
    transactional: mtui_hosts::Transactional,
}

impl HostProductKey {
    /// A key from its parts.
    #[must_use]
    pub fn new(
        product: impl Into<String>,
        version: impl Into<String>,
        transactional: mtui_hosts::Transactional,
    ) -> Self {
        Self {
            product: product.into(),
            version: version.into(),
            transactional,
        }
    }

    /// The key of `target`'s parsed system.
    #[must_use]
    pub fn of(target: &mtui_hosts::Target) -> Self {
        let base = target.system().get_base();
        Self::new(&base.name, &base.version, target.transactional_state())
    }
}

impl std::fmt::Display for HostProductKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (product, version) = (product_text(&self.product), product_text(&self.version));
        if is_unknown_product(&product) {
            f.write_str("unrecognised product")?;
        } else if version.is_empty() {
            f.write_str(&product)?;
        } else {
            write!(f, "{product} {version}")?;
        }
        let mode = match self.transactional {
            mtui_hosts::Transactional::Yes => "transactional",
            mtui_hosts::Transactional::No => "non-transactional",
            mtui_hosts::Transactional::Assumed => "transactional-update.conf but root mode unknown",
        };
        write!(f, ", {mode}")
    }
}

/// Why a host has no update-workflow command set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandSetGap {
    /// `/etc/products.d/baseproduct` is missing, dangling or not a symlink, so
    /// the base product is not known.
    UnreadableBaseProduct,
    /// A base product mtui maps to no release.
    UnrecognisedProduct {
        /// The base product's name.
        name: String,
        /// The base product's version.
        version: String,
    },
    /// A base product with no version to take the release from.
    NoProductVersion {
        /// The base product's name.
        name: String,
    },
    /// A known release with no key the tables serve: no table has it, or the
    /// root mode is undecided and so yields no key.
    NoCommandSet(HostProductKey),
}

impl std::fmt::Display for CommandSetGap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnreadableBaseProduct => f.write_str(
                "base product unreadable (/etc/products.d/baseproduct is missing, dangling or not a symlink)",
            ),
            Self::UnrecognisedProduct { name, version } => {
                let (name, version) = (product_text(name), product_text(version));
                f.write_str("unrecognised product")?;
                if !is_unknown_product(&name) {
                    write!(f, " {name}")?;
                }
                if !version.is_empty() {
                    write!(f, " {version}")?;
                }
                Ok(())
            }
            Self::NoProductVersion { name } => {
                write!(f, "base product {} has no version", product_text(name))
            }
            Self::NoCommandSet(key) => write!(f, "no command set for {key}"),
        }
    }
}

/// Resolves one host's [`ActionCommands`] for `role`, or logs and returns
/// `None` on a missing doer.
fn resolve_doer(
    registry: &WorkflowRegistry,
    role: Role,
    release: &str,
    transactional: bool,
) -> Option<ActionCommands> {
    match registry.action_commands(role, release, transactional) {
        Ok(cmds) => Some(cmds),
        Err(e) => {
            error!(role = ?role, release = %product_text(release), transactional, error = %e, "missing doer");
            None
        }
    }
}

/// One host's [`ActionCommands`] for `role`: `None` when the host has no
/// `(release, transactional)` key (an unparsed system, or an undecided root
/// mode; see [`mtui_hosts::Target::workflow_key`]) or no doer for it. A missing
/// doer is logged by [`resolve_doer`]; a missing key is the caller's to report.
fn doer_for(
    registry: &WorkflowRegistry,
    role: Role,
    target: &mtui_hosts::Target,
) -> Option<ActionCommands> {
    let (release, transactional) = target.workflow_key()?;
    resolve_doer(registry, role, &release, transactional)
}

/// Builds the transactional-only reboot map for `role` over `selected`
/// (`None` is the whole group).
///
/// Returns the hosts it could not resolve, so the caller can name them
/// instead of failing the whole group with a bare role name.
///
/// Scoping only changes what the operator is told: [`prepare_body`]'s retain
/// filter already refuses a host nothing was dispatched to, but an out-of-scope
/// host left in the map would draw its "skipping reboot" WARN for a host the
/// caller had already reported as excluded.
fn build_reboot_map<'t>(
    targets: &'t HostsGroup,
    registry: &WorkflowRegistry,
    role: Role,
    selected: Option<&BTreeSet<String>>,
) -> Result<BTreeMap<String, String>, Vec<&'t mtui_hosts::Target>> {
    let mut reboot = BTreeMap::new();
    let mut unresolved = Vec::new();
    for target in targets.targets() {
        if !target.transactional() {
            continue;
        }
        if selected.is_some_and(|s| !s.contains(target.hostname())) {
            continue;
        }
        // No parsed system: the host cannot be prepared or downgraded, so name
        // it now rather than failing it key-less downstream.
        let Some(doer) = doer_for(registry, role, target) else {
            unresolved.push(target);
            continue;
        };
        if let Ok(Some(reboot_cmd)) = doer.render_reboot() {
            reboot.insert(target.hostname().to_owned(), reboot_cmd);
        }
    }
    if unresolved.is_empty() {
        Ok(reboot)
    } else {
        Err(unresolved)
    }
}

/// Runs `role`'s post-run check on the hosts `allowed` accepts, returning the
/// recognised [`UpdateError`]s and appending any recognised-but-non-fatal
/// [`Diagnostic`] sections to `diagnostics`.
///
/// The check reads each host's `last*` snapshot after the command ran. Only the
/// `update` check currently emits diagnostics.
///
/// Every caller fans out to a subset of the group, so the predicate is
/// mandatory and applied *before* the check runs: a check calls
/// [`log_failed`](crate::update_workflow::checks) on the way to its `Err`, so a
/// post-filter would still emit an operator-facing ERROR for a host whose
/// verdict is thrown away.
fn run_checks_where(
    targets: &HostsGroup,
    registry: &WorkflowRegistry,
    role: Role,
    diagnostics: &mut Vec<Diagnostic>,
    allowed: impl Fn(&str) -> bool,
) -> Vec<UpdateError> {
    let mut failures = Vec::new();
    for target in targets.targets() {
        if !allowed(target.hostname()) {
            continue;
        }
        let Some((release, transactional)) = target.workflow_key() else {
            continue;
        };
        let Some(check): Option<CheckFn> = registry.check_fn(role, &release, transactional) else {
            continue;
        };
        let res = check(CheckArgs {
            hostname: target.hostname(),
            stdout: target.lastout(),
            stdin: target.lastin(),
            stderr: target.lasterr(),
            exitcode: target.lastexit().map_or(0, i32::from),
        });
        match res {
            Ok(diags) => diagnostics.extend(diags),
            Err(mut e) => {
                if e.host.is_none() {
                    e.host = Some(target.hostname().to_owned());
                }
                failures.push(e);
            }
        }
    }
    failures
}

/// Collapses a list of per-host [`UpdateError`]s into a single `Result`: no
/// failures → `Ok`, one → verbatim, many → a summary naming the operation
/// (`op`) plus every failed host (sorted) and the joined detail. Shared by the
/// prepare/downgrade/install/uninstall flows so they all report failures the
/// same way `perform_update` does.
fn aggregate_failures(op: &str, mut failures: Vec<UpdateError>) -> Result<(), UpdateError> {
    if failures.is_empty() {
        Ok(())
    } else if failures.len() == 1 {
        Err(failures.remove(0))
    } else {
        let mut hosts: Vec<String> = failures.iter().filter_map(|e| e.host.clone()).collect();
        hosts.sort();
        // One host can contribute two failures with distinct causes; `detail`
        // still carries both, but "failed on h1, h1" would read as two hosts.
        hosts.dedup();
        let detail: Vec<String> = failures.iter().map(ToString::to_string).collect();
        let mut aggregate = UpdateError::reason_only(format!(
            "{op} failed on {} ({})",
            hosts.join(", "),
            detail.join("; ")
        ));
        // The typed routing flags must survive the summary. `all`, not `any`: a
        // summary claiming "no patch was dispatched" while one host dispatched
        // one is worse than no claim.
        aggregate.probe_failed = failures.iter().all(|e| e.probe_failed);
        // `cancelled` is deliberately NOT propagated. `perform_operation_with`
        // copies `CheckFailure::cancelled` into the list, but no check in
        // `update_workflow::checks` emits it today (empty by producer, not by
        // type). A lone cancelled failure keeps its flag via the verbatim
        // branch; for a mix, a real host failure beside a cancel must not be
        // re-routed to `CommandError::Cancelled` and excused as "the operator
        // stopped it" (`commands/perform.rs::map_flow_error`). The flag routes
        // *reporting*, not the rollback.
        Err(aggregate)
    }
}

/// The enabled hosts in `ran` that no failure names, sorted, for
/// [`UpdateError::with_completed`]. Empty when a failure is a cancel, which
/// never claims completion, or names no host, which leaves every host in doubt.
///
/// Each failure's `host` must be the one failed host: an error naming a
/// comma-joined list, or only its first offender, would claim the rest.
fn completed_hosts<'a>(
    targets: &HostsGroup,
    ran: impl IntoIterator<Item = &'a String>,
    failures: &[UpdateError],
) -> Vec<String> {
    if failures.iter().any(|e| e.cancelled || e.host.is_none()) {
        return Vec::new();
    }
    let failed: BTreeSet<&str> = failures.iter().filter_map(|e| e.host.as_deref()).collect();
    let done: BTreeSet<String> = ran
        .into_iter()
        .filter(|h| !failed.contains(h.as_str()))
        .filter(|h| is_enabled(targets, h))
        .cloned()
        .collect();
    done.into_iter().collect()
}

/// Whether `host` is an enabled member of `targets`. A disabled one ran
/// nothing, yet its empty exit-0 snapshot passes every check.
fn is_enabled(targets: &HostsGroup, host: &str) -> bool {
    targets
        .get(host)
        .is_some_and(|t| t.state() == mtui_types::TargetState::Enabled)
}

/// Scans every host's post-fan-out `last*` snapshot for a command failure
/// (non-empty stderr or a non-zero exit) and returns one [`UpdateError`] per
/// failed host, keyed on `reason`.
///
/// The analogue of [`run_checks_where`] for the flows with no registry check
/// of their own.
fn host_command_failures(targets: &HostsGroup, reason: &str) -> Vec<UpdateError> {
    let mut failures = Vec::new();
    for target in targets.targets() {
        let bad_exit = target.lastexit().is_some_and(|c| c != 0);
        let bad_err = !target.lasterr().is_empty();
        if bad_exit || bad_err {
            failures.push(UpdateError::new(reason.to_owned(), target.hostname()));
        }
    }
    failures
}

/// Whether `stderr` holds only transactional-update's notice for a discarded snapshot.
fn is_only_discard_notice(stderr: &str) -> bool {
    stderr.lines().all(|line| {
        line.strip_prefix("Removing snapshot #")
            .and_then(|rest| rest.strip_suffix("..."))
            .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
    })
}

/// Splits the members of `hosts` whose last repository step failed into those
/// that go on with possibly stale metadata and those that must not, each of the
/// latter with its recorded failure.
///
/// [`RepoFailure::Refresh`] is recorded only when the `ar`/`rr` before it
/// worked, and any one broken repository of the host causes it, so it does not
/// block a read-write host. It blocks a transactional one: the next package
/// command would chain on whatever snapshot is still the default.
fn repo_verdicts(
    targets: &HostsGroup,
    hosts: &BTreeSet<String>,
) -> (BTreeSet<String>, BTreeMap<String, RepoFailure>) {
    let mut blocking = repo_failures(targets, hosts);
    let stale: BTreeSet<String> = blocking
        .iter()
        .filter(|(host, err)| {
            matches!(err, RepoFailure::Refresh { .. }) && !is_transactional(targets, host)
        })
        .map(|(host, _)| host.clone())
        .collect();
    blocking.retain(|host, _| !stale.contains(host));
    (stale, blocking)
}

/// Reports each of `hosts`, whose refresh failed after a working `operation`,
/// as a degradation; once per text, as one update removes and refreshes twice.
fn note_stale_metadata<'a>(
    operation: RepoOp,
    hosts: impl IntoIterator<Item = &'a String>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    for host in hosts {
        push_degradation_once(stale_metadata(operation, host), diagnostics);
    }
}

/// What a refresh of `host` that failed after a working `operation` may leave.
fn stale_metadata(operation: RepoOp, host: &str) -> String {
    let after = match operation {
        // The refresh that failed may be the added repository's own.
        RepoOp::Add => {
            "was added; its metadata, also that of the update's repository, may be stale"
        }
        RepoOp::Remove => "removal; its metadata may be stale",
    };
    format!("repository refresh failed on {host} after the test update repository {after}")
}

/// Warns with `what` and reports it as a degradation unless it already is one.
fn push_degradation_once(what: String, diagnostics: &mut Vec<Diagnostic>) {
    warn!("{what}");
    let diagnostic = Diagnostic::degradation(what);
    if !diagnostics.contains(&diagnostic) {
        diagnostics.push(diagnostic);
    }
}

/// One refusal per enabled `in_scope` host an add of `report`'s repositories
/// would not reach, saying why and ending with `consequence`.
///
/// Known before the add: it applies [`RepoOutcome::reach`], the rule
/// `run_zypper` records its outcome by. A report that does not expose its
/// repositories refuses no host.
fn repo_unreached(
    targets: &HostsGroup,
    report: &dyn SetRepo,
    in_scope: impl Fn(&str) -> bool,
    consequence: &str,
) -> Vec<UpdateError> {
    let Some(repos) = report.repositories() else {
        return Vec::new();
    };
    targets
        .targets()
        .filter(|t| is_enabled(targets, t.hostname()) && in_scope(t.hostname()))
        .filter_map(|t| {
            let outcome = RepoOutcome::reach(repos, &t.system().flatten()).err()?;
            Some(UpdateError::new(
                format!("{outcome}; {consequence}"),
                t.hostname().to_owned(),
            ))
        })
        .collect()
}

/// Installs `packages` on every host in `targets`.
///
/// The shared body behind every report's `perform_install`. Injects the
/// [`WorkflowRegistry`] as the group's
/// [`PlanProvider`](mtui_hosts::PlanProvider) and drives the
/// install [`Operation`] template, whose own per-host
/// [`Check`](mtui_hosts::Check) produces the verdict before the reboot.
///
/// Injecting here rather than where the group is built is deliberate:
/// [`OperationGroup::plans`] has one consumer, so this is the one place that
/// cannot forget. A group built without a provider makes `install` report
/// success having run nothing.
///
/// # Errors
///
/// Returns [`UpdateError`] when the template could not start (no doer for a
/// host's `(release, transactional)` key, or a host locked by another owner) or
/// when a host's post-run check reports a failed install. Holds lost in the
/// reboot gap are degradation, not failure: each is pushed onto `diagnostics`
/// as [`Diagnostic::degradation`].
///
/// Unless `allow_removal`, each host first resolves the transaction with a dry
/// run ([`mtui_hosts::target::removal`]); a host where it would remove a
/// protected package, or where the dry run fails, does not run the transaction
/// and fails by name. Every other removal, and each host without a dry run, is
/// reported on `diagnostics`.
pub async fn perform_install(
    targets: &mut HostsGroup,
    packages: &[String],
    allow_removal: bool,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<(), UpdateError> {
    perform_operation(targets, Op::Install, packages, allow_removal, diagnostics).await
}

/// Uninstalls `packages` from every host in `targets`.
///
/// See [`perform_install`]; only the role and the summary label differ.
/// Uninstall shares the *install* check table ([`WorkflowRegistry::check_fn`]).
///
/// # Errors
///
/// As [`perform_install`].
pub async fn perform_uninstall(
    targets: &mut HostsGroup,
    packages: &[String],
    allow_removal: bool,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<(), UpdateError> {
    perform_operation(targets, Op::Uninstall, packages, allow_removal, diagnostics).await
}

/// The two operations the install/uninstall template drives.
#[derive(Clone, Copy)]
enum Op {
    Install,
    Uninstall,
}

impl Op {
    fn role(self) -> Role {
        match self {
            Op::Install => Role::Install,
            Op::Uninstall => Role::Uninstall,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Op::Install => "install",
            Op::Uninstall => "uninstall",
        }
    }
}

/// The shared body of [`perform_install`] / [`perform_uninstall`], driving the
/// template through the real [`WorkflowRegistry`].
async fn perform_operation(
    targets: &mut HostsGroup,
    op: Op,
    packages: &[String],
    allow_removal: bool,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<(), UpdateError> {
    perform_operation_with(
        targets,
        op,
        packages,
        Arc::new(WorkflowRegistry::default()),
        allow_removal,
        diagnostics,
    )
    .await
}

/// [`perform_operation`] with the [`PlanProvider`](mtui_hosts::PlanProvider)
/// spelled out as a parameter, so a test can script the check seam.
///
/// Production must not reach this except through [`perform_operation`]. The
/// injection below overwrites unconditionally (`HostsGroup::set_plan_provider`),
/// so a provider installed on the group beforehand never survives to
/// [`OperationGroup::plans`]. For cancelled check failures see the `cancelled`
/// comment in [`aggregate_failures`].
async fn perform_operation_with(
    targets: &mut HostsGroup,
    op: Op,
    packages: &[String],
    provider: Arc<dyn mtui_hosts::PlanProvider>,
    allow_removal: bool,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<(), UpdateError> {
    let label = op.label();

    // Entry gate: nothing has run yet, so a cancel here is a clean no-op.
    if targets.cancel_requested() {
        return Err(UpdateError::cancelled(format!(
            "cancelled before the {label} started"
        )));
    }

    targets.set_plan_provider(provider);

    let operation = match op {
        Op::Install => Operation::install(packages.to_vec()),
        Op::Uninstall => Operation::uninstall(packages.to_vec()),
    };
    let outcome = operation
        .with_allow_removal(allow_removal)
        .run(targets)
        .await;

    // The template ran nothing (missing doer, or a host held by another tester);
    // falling through would read stale `last*` values as success.
    let report = match outcome {
        Err(e) => {
            return Err(UpdateError::reason_only(describe_start_failure(
                &e,
                op.role(),
                targets,
            )));
        }
        Ok(report) => report,
    };

    // No history write here: `Operation::run` writes `install` at dispatch, and
    // `uninstall-sent` at dispatch then `uninstall` once its check and reboot passed.

    // A stranded operation lock does not fail a good install/uninstall.
    if !report.unlock_failures.is_empty() {
        warn!("{}", unlock_failure_message(label, &report.unlock_failures));
    }
    push_stranded_locks(label, &report.unlock_failures, diagnostics);

    append_lost_hold_diagnostics(&report.lost_holds, diagnostics);

    // A failed check already excluded its host from the reboot map (see
    // `Operation::run`), so the two lists never double-name the same host.
    let mut failures: Vec<UpdateError> = report
        .check_failures
        .into_iter()
        .map(|(host, failure)| UpdateError {
            reason: failure.reason,
            host: Some(host),
            cancelled: failure.cancelled,
            probe_failed: false,
            completed: Vec::new(),
        })
        .collect();
    failures.extend(report.reboot_failures.into_iter().map(reboot_error));
    failures.extend(removal_verdicts(report.dry_runs, packages, diagnostics));
    // A refusal collected before the cancel outranks it; neither claims a host.
    if report.cancelled {
        if failures.is_empty() {
            return Err(UpdateError::cancelled(format!(
                "{label} cancelled before the transaction ran on any host"
            )));
        }
        return aggregate_failures(label, failures);
    }
    // Every host was planned and nothing rolls back, so each one not failed is done.
    let completed = completed_hosts(targets, &targets.names(), &failures);
    // `Operation::run` records an install itself, before it sends the command.
    if matches!(op, Op::Uninstall) {
        for host in &completed {
            if let Some(t) = targets.get_mut(host) {
                t.note_uninstalled(packages);
            }
        }
    }
    aggregate_failures(label, failures).map_err(|e| e.with_completed(completed))
}

/// Removes the test repositories from `hosts` and releases their operation lock:
/// the undo for an update that stops after its repo add and before any patch.
/// Names the hosts that may still carry them on `diagnostics`. A transactional
/// host whose undo failed gets [`TRANSACTIONAL_ROLLBACK`]: the add's refresh made
/// a snapshot with the repositories the default.
async fn abandon_add(
    targets: &mut HostsGroup,
    hosts: &BTreeSet<String>,
    report: &dyn SetRepo,
    diagnostics: &mut Vec<Diagnostic>,
) {
    targets
        .fanout_set_repo(RepoOp::Remove, report, Some(hosts))
        .await;
    let (_, mut undo_failed) = repo_verdicts(targets, hosts);
    undo_failed.retain(|host, _| is_transactional(targets, host));
    let reset = reset_default_snapshot(targets, undo_failed.keys()).await;
    let mut clauses: Vec<String> = undo_failed
        .iter()
        .map(|(host, err)| {
            format!(
                "undoing the add failed on {host} ({err}){}",
                reset[host].clause()
            )
        })
        .collect();
    let undone: Vec<String> = hosts.iter().cloned().collect();
    clauses.extend(repos_left_clauses(targets, &undone));
    if !clauses.is_empty() {
        let message = format!(
            "the update stopped before the patch; {}",
            clauses.join("; ")
        );
        warn!("{message}");
        diagnostics.push(Diagnostic::degradation(message));
    }
    unlock_step(targets, "update", Some(hosts), diagnostics).await;
}

/// `hosts` as the comma-separated list log fields and messages use.
fn join_hosts<'a>(hosts: impl IntoIterator<Item = &'a String>) -> String {
    hosts
        .into_iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Renders the message for an `op` operation lock that did not release, naming
/// the affected hosts and the manual remedy.
#[must_use]
pub fn unlock_failure_message(op: &str, unlock_failures: &[(String, String)]) -> String {
    let detail: Vec<String> = unlock_failures
        .iter()
        .map(|(h, reason)| format!("{h}: {reason}"))
        .collect();
    format!(
        "the {op} operation lock did not release on {} (check with `list_locks` and retry \
         `unlock -t <host>` once the host is reachable)",
        detail.join("; ")
    )
}

/// Warns about any [`LockOutcome::Failed`] host in a [`HostsGroup::unlock`]
/// outcome map. [`LockOutcome::Contended`] is benign (another tester owns the
/// lock), so only a real transport/SFTP error warns. Returns the
/// `(host, reason)` pairs it warned about.
pub fn warn_on_unlock_failures(
    op: &str,
    outcomes: &BTreeMap<String, LockOutcome>,
) -> Vec<(String, String)> {
    let failures: Vec<(String, String)> = outcomes
        .iter()
        .filter_map(|(host, outcome)| match outcome {
            LockOutcome::Failed(reason) => Some((host.clone(), reason.clone())),
            _ => None,
        })
        .collect();
    if !failures.is_empty() {
        warn!("{}", unlock_failure_message(op, &failures));
    }
    failures
}

/// [`HostsGroup::update_lock`] for one step of a flow. A refusal releases what
/// it took, so it settles what earlier steps said about those hosts.
async fn lock_step(
    targets: &mut HostsGroup,
    scope: Option<&BTreeSet<String>>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<(), HostError> {
    let locked = targets.update_lock(scope).await;
    if let Err(HostError::HostsLocked { unreleased, .. }) = &locked {
        settle_stranded_locks(targets, unreleased, diagnostics);
    }
    locked
}

/// [`HostsGroup::unlock`] for one step of a flow: a degradation per host whose
/// `op` operation lock did not release.
async fn unlock_step(
    targets: &mut HostsGroup,
    op: &str,
    scope: Option<&BTreeSet<String>>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let failures = warn_on_unlock_failures(op, &targets.unlock(scope).await);
    settle_stranded_locks(targets, &failures, diagnostics);
    push_stranded_locks(op, &failures, diagnostics);
}

/// Drops what an earlier step said about a lock that is gone by now, or whose
/// host `named` names anew, so the reply names each lock left behind once.
fn settle_stranded_locks(
    targets: &HostsGroup,
    named: &[(String, String)],
    diagnostics: &mut Vec<Diagnostic>,
) {
    diagnostics.retain(|d| {
        d.stranded_lock.as_ref().is_none_or(|host| {
            targets
                .get(host)
                .is_some_and(mtui_hosts::Target::left_operation_lock)
                && !named.iter().any(|(h, _)| h == host)
        })
    });
}

/// One degradation per `(host, reason)` whose `op` operation lock did not release.
fn push_stranded_locks(op: &str, failures: &[(String, String)], diagnostics: &mut Vec<Diagnostic>) {
    diagnostics.extend(failures.iter().map(|failure| {
        let text = unlock_failure_message(op, std::slice::from_ref(failure));
        Diagnostic::stranded_lock(&failure.0, text)
    }));
}

/// One degradation per hold lost in the reboot gap, which is not a failure: the
/// re-apply helper already warned, and this is what reaches the display.
fn append_lost_hold_diagnostics(losses: &[LostHold], diagnostics: &mut Vec<Diagnostic>) {
    for loss in losses {
        diagnostics.push(Diagnostic::degradation(loss.describe()));
    }
}

/// Renders a [`RebootFailure`] as the operator-facing per-host error.
///
/// The causes deliberately read differently: "did not come back" means go find
/// the machine; "never rebooted" means it is still serving, with an inert snapshot.
fn reboot_error(failure: RebootFailure) -> UpdateError {
    let what = match failure.cause {
        RebootFailureCause::Unreachable => "did not come back after the reboot",
        RebootFailureCause::NotDispatched => "never received the reboot",
        RebootFailureCause::NotRebooted => "never rebooted, so its snapshot is still inactive",
    };
    UpdateError::new(format!("{what} ({})", failure.reason), failure.host)
}

/// Runs the removal guard's dry run on each of `probes`' hosts (see
/// [`removal_verdicts`]).
async fn guard_removals(
    targets: &mut HostsGroup,
    probes: Vec<(String, Option<removal::DryRun>)>,
    requested: &[String],
    diagnostics: &mut Vec<Diagnostic>,
) -> Vec<UpdateError> {
    let dry_runs = removal::probe_removals(targets, probes, requested).await;
    removal_verdicts(dry_runs, requested, diagnostics)
}

/// Reports each dry run's removals beyond `requested`, and each host left
/// unchecked, on `diagnostics`, and returns one failure per host the guard
/// refused.
fn removal_verdicts(
    dry_runs: removal::DryRuns,
    requested: &[String],
    diagnostics: &mut Vec<Diagnostic>,
) -> Vec<UpdateError> {
    for (host, why) in dry_runs.unchecked {
        diagnostics.push(Diagnostic::degradation(format!(
            "{host}: {why}, so what the transaction removes was not checked"
        )));
    }
    let mut refused = Vec::new();
    for (host, verdict) in dry_runs.verdicts {
        match verdict {
            Ok(removed) => {
                let extra: Vec<&str> = removed
                    .iter()
                    .filter(|name| !requested.contains(name))
                    .map(String::as_str)
                    .collect();
                if !extra.is_empty() {
                    diagnostics.push(Diagnostic::plain(format!(
                        "{host}: the transaction also removes {}",
                        extra.join(", ")
                    )));
                }
            }
            Err(reason) => refused.push(UpdateError::new(
                format!("{reason}; the transaction was not run (--allow-removal skips this check)"),
                host,
            )),
        }
    }
    refused
}

/// Turns an [`Operation::run`] start failure into a message that names the
/// hosts responsible.
///
/// `plans()` aborts on the first host it cannot resolve and reports only the
/// role and release, which is empty for a host whose product never parsed. The
/// whole group is aborted, so re-resolve every host here and name each one with
/// no command.
fn describe_start_failure(err: &HostError, role: Role, targets: &HostsGroup) -> String {
    if !matches!(
        err,
        HostError::MissingInstaller { .. } | HostError::MissingUninstaller { .. }
    ) {
        // A lock conflict already names the host and holder.
        return err.to_string();
    }

    let registry = WorkflowRegistry::default();
    let mut unresolved: Vec<String> = Vec::new();
    for target in targets.targets() {
        if !host_has_doer(&registry, role, target) {
            unresolved.push(unresolved_host_label(target));
        }
    }

    if unresolved.is_empty() {
        return err.to_string();
    }
    format!(
        "{err}: no {} command for {}; no host was touched",
        role.as_operation_role(),
        unresolved.join("; ")
    )
}

/// Reboots the transactional hosts named in `reboot`, returning one
/// [`RebootFailure`] per host whose reboot did not demonstrably take effect.
///
/// The caller renders these through [`reboot_error`] into its own failure list.
/// The cause is carried rather than flattened to a string because `update`
/// routes its rollback on it.
///
/// A hold the reboot wiped that could not be re-taken is degradation, not
/// failure: it is pushed onto `diagnostics` as [`Diagnostic::degradation`] so an
/// unattended MCP caller sees the loss.
async fn reboot_transactional(
    targets: &mut HostsGroup,
    reboot: BTreeMap<String, String>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Vec<RebootFailure> {
    if reboot.is_empty() {
        return Vec::new();
    }
    let report = OperationGroup::reboot(targets, reboot.into_iter().collect()).await;
    append_lost_hold_diagnostics(&report.lost_holds, diagnostics);
    report.failures()
}

/// [`reboot_transactional`] into a snapshot holding `build`: a host's later log
/// entries run on it once its reboot took. The reboot itself settles the build
/// of the others (see [`mtui_hosts::Target::note_build_staged`]).
async fn reboot_into(
    targets: &mut HostsGroup,
    reboot: BTreeMap<String, String>,
    build: Build,
    diagnostics: &mut Vec<Diagnostic>,
) -> Vec<RebootFailure> {
    let hosts: Vec<String> = reboot.keys().cloned().collect();
    let failures = reboot_transactional(targets, reboot, diagnostics).await;
    targets.mark_build(
        hosts
            .iter()
            .filter(|h| !failures.iter().any(|f| f.host == **h)),
        build,
    );
    failures
}

/// Runs the prepare step: adds/removes the issue repo, then installs
/// `packages`.
///
/// `report` is the [`SetRepo`] hook for the issue repos, and supplies the
/// update's composition, which narrows every host's list to what its own
/// products compose (see [`narrow_to_composed`]). `testing` selects repo-`add` +
/// the testing preparer variant; `force` toggles `--force-resolution`;
/// `installed_only` narrows the list to what each host already carries. Every
/// host installs its list in a **single** transaction, so transactional hosts
/// land it in one snapshot. Unless `allow_removal`, that transaction is first
/// resolved with a dry run, as for [`perform_install`]. `id` is the loaded
/// RRID, which the history row names unless `installed_only`.
#[allow(clippy::too_many_arguments)]
pub async fn perform_prepare(
    targets: &mut HostsGroup,
    report: &dyn SetRepo,
    id: Option<&str>,
    packages: &[String],
    force: bool,
    testing: bool,
    installed_only: bool,
    allow_removal: bool,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<(), UpdateError> {
    flatten_prepare_failure(
        perform_prepare_classified(
            targets,
            report,
            None,
            id,
            packages,
            force,
            testing,
            installed_only,
            allow_removal,
            diagnostics,
        )
        .await,
    )
}

/// Drops [`PrepareFailure`]'s classification, which only [`perform_update`]'s
/// abort gate reads.
fn flatten_prepare_failure(result: Result<(), PrepareFailure>) -> Result<(), UpdateError> {
    match result {
        Ok(()) => Ok(()),
        Err(PrepareFailure::DidNotRun(e) | PrepareFailure::Cancelled(e)) => Err(e),
        Err(PrepareFailure::HostReported {
            failures,
            completed,
            ..
        }) => aggregate_failures("prepare", failures).map_err(|e| e.with_completed(completed)),
    }
}

/// The classified body of [`perform_prepare`] (`selected` `None` is the whole
/// group) and of the `--newpackage` prepare, which is restricted to the hosts an
/// update completed on. It distinguishes a prepare that never ran
/// ([`PrepareFailure::DidNotRun`]) from one that ran and reported a host failure
/// ([`PrepareFailure::HostReported`]), the split [`perform_update`] gates its
/// abort on.
#[allow(clippy::too_many_arguments)]
async fn perform_prepare_classified(
    targets: &mut HostsGroup,
    report: &dyn SetRepo,
    selected: Option<&BTreeSet<String>>,
    id: Option<&str>,
    packages: &[String],
    force: bool,
    testing: bool,
    installed_only: bool,
    allow_removal: bool,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<(), PrepareFailure> {
    let registry = WorkflowRegistry::new(force, testing);
    let operation = if testing { RepoOp::Add } else { RepoOp::Remove };
    // The prepare set excludes the branding-upstream package.
    let pkgs: Vec<String> = packages
        .iter()
        .filter(|p| *p != "branding-upstream")
        .cloned()
        .collect();

    // An install there would draw only on repositories the host already had.
    // Known without I/O, so refused before the preparer lookup and the lock,
    // where it would otherwise fail its peers' prepare; also on an empty list.
    let refused = if testing {
        let in_scope = |host: &str| selected.is_none_or(|s| s.contains(host));
        repo_unreached(targets, report, in_scope, "nothing was installed")
    } else {
        Vec::new()
    };
    let narrowed: Option<BTreeSet<String>> = (!refused.is_empty()).then(|| {
        let refused: BTreeSet<&str> = refused.iter().filter_map(|e| e.host.as_deref()).collect();
        targets
            .names()
            .into_iter()
            .filter(|host| {
                selected.is_none_or(|s| s.contains(host)) && !refused.contains(host.as_str())
            })
            .collect()
    });
    let selected = narrowed.as_ref().or(selected);

    // Resolve the reboot map before locking; a missing preparer aborts early.
    let reboot = match build_reboot_map(targets, &registry, Role::Prepare, selected) {
        Ok(reboot) => reboot,
        Err(unresolved) => {
            // Beside a refusal, one failure per host, so the summary names each.
            let stopped = if refused.is_empty() {
                let labels: Vec<String> =
                    unresolved.into_iter().map(unresolved_host_label).collect();
                vec![UpdateError::reason_only(format!(
                    "missing preparer: {}",
                    labels.join("; ")
                ))]
            } else {
                unresolved
                    .into_iter()
                    .map(|t| {
                        UpdateError::new(
                            format!("missing preparer ({})", HostProductKey::of(t)),
                            t.hostname(),
                        )
                    })
                    .collect()
            };
            return and_refused(stopped, refused).map_err(PrepareFailure::DidNotRun);
        }
    };

    let locked = lock_step(targets, selected, diagnostics).await;
    if let Err(e) = locked {
        // As for a missing preparer; the prefix keeps a non-contention reason
        // (transport error, SFTP timeout) reading as the lock's.
        let stopped = match e {
            HostError::HostsLocked {
                refused: hosts,
                unreleased,
            } if !refused.is_empty() => hosts
                .into_iter()
                .map(|h| {
                    UpdateError::new(format!("operation lock not taken: {}", h.reason), h.host)
                })
                .chain((!unreleased.is_empty()).then(|| {
                    UpdateError::reason_only(unlock_failure_message("prepare", &unreleased))
                }))
                .collect(),
            e => vec![UpdateError::reason_only(e.to_string())],
        };
        return and_refused(stopped, refused).map_err(PrepareFailure::DidNotRun);
    }

    // try/finally: the body runs, then we always unlock.
    let result = prepare_body(
        targets,
        &registry,
        report,
        selected,
        id,
        operation,
        &pkgs,
        installed_only,
        allow_removal,
        reboot,
        refused,
        diagnostics,
    )
    .await;
    // Exactly the set locked above: unlocking another would report a failure
    // for a lock nobody took.
    unlock_step(targets, "prepare", selected, diagnostics).await;
    result
}

/// `stopped`, the failures that ended a prepare before its verdict, followed
/// by the refusals that verdict would have named, so a refused host is named
/// whatever stopped the prepare.
///
/// Any refusal makes the result [`aggregate_failures`]' summary, which carries
/// no `host` even when a single host failed beside it.
fn and_refused(stopped: Vec<UpdateError>, refused: Vec<UpdateError>) -> Result<(), UpdateError> {
    aggregate_failures("prepare", stopped.into_iter().chain(refused).collect())
}

/// The locked body of [`perform_prepare`], factored out so the caller's
/// `unlock()` runs unconditionally.
///
/// `selected` scopes every fan-out and by-host scan; `None` is the whole group.
/// Everything past the repo fan-out is driven by `lists`, so narrowing that one
/// map carries the scope through `narrow_to_composed`, `narrow_to_installed` and
/// `build_prepare_map`. `reboot` arrives already scoped from
/// [`build_reboot_map`], because the retain filter below warns a host by name
/// *before* `dispatched` (⊆ `lists`) drops it. `refused` names hosts the caller
/// already left out of `selected`, joined to this prepare's own verdicts.
#[allow(clippy::too_many_arguments)]
async fn prepare_body(
    targets: &mut HostsGroup,
    registry: &WorkflowRegistry,
    report: &dyn SetRepo,
    selected: Option<&BTreeSet<String>>,
    id: Option<&str>,
    operation: RepoOp,
    pkgs: &[String],
    installed_only: bool,
    allow_removal: bool,
    reboot: BTreeMap<String, String>,
    refused: Vec<UpdateError>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<(), PrepareFailure> {
    let in_scope = |host: &str| selected.is_none_or(|s| s.contains(host));

    targets.fanout_set_repo(operation, report, selected).await;

    // The aggregated `Target::last_repo` verdict, not `lasterr()`/`lastexit()`,
    // which see only the *last* zypper command and miss an earlier `ar`/`rr`
    // failure masked by a successful trailing `ref`.
    let hosts = selected
        .cloned()
        .unwrap_or_else(|| targets.names().into_iter().collect());
    let (stale, blocking) = repo_verdicts(targets, &hosts);
    note_stale_metadata(operation, &stale, diagnostics);
    // The issue repo could not be set on some host, so prepare never ran.
    if !blocking.is_empty() {
        let repo_failures: Vec<UpdateError> = blocking
            .into_iter()
            .map(|(host, err)| UpdateError::new(err.to_string(), host))
            .collect();
        for e in &repo_failures {
            warn!(
                host = %e.host.as_deref().unwrap_or("?"),
                reason = %e.reason,
                "failed to prepare host; stopping"
            );
        }
        return and_refused(repo_failures, refused).map_err(PrepareFailure::DidNotRun);
    }

    // Hosts a prepare command reached, and hosts a package failed on. Both are
    // accumulated per fan-out: a post-loop read of `lastexit()` sees only the
    // last package, often a no-op `if rpm -q …` exiting 0 that masks an earlier
    // failure and lets the host reboot into it.
    let mut dispatched: BTreeSet<String> = BTreeSet::new();
    let mut inert: BTreeSet<String> = BTreeSet::new();
    // The check verdicts, per fan-out for the same reason (the marker half: an
    // exit-`0` lock message on package 1 of 2 must not be overwritten by package
    // 2's clean run). `check_failed` keeps it to one verdict per host, as a
    // second entry would push `aggregate_failures` out of its verbatim branch.
    let mut check_failed: BTreeSet<String> = BTreeSet::new();
    // Where each dispatched host's prepare entry lands, and when it was sent.
    let mut starts: BTreeMap<String, usize> = BTreeMap::new();
    let mut sent = None;
    let mut unsent: BTreeSet<String> = BTreeSet::new();
    // Each recorded host's prepared packages from before this prepare.
    let mut earlier: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut check_failures: Vec<UpdateError> = Vec::new();

    // An empty list is not a host failure, but never a silent success either:
    // only the issue repositories were touched. Above the branch so the
    // `installed_only` path warns too; the command pre-flights hold the
    // operator-facing refusal.
    if pkgs.is_empty() {
        warn!("no packages to prepare");
    }

    // One entry per enabled host; `--installed` narrows a host's own entry.
    // One package call per host, chained on the refresh: one snapshot, one reboot, all or nothing.
    let mut lists: BTreeMap<String, Vec<String>> = targets
        .targets()
        .filter(|t| t.state() == mtui_types::TargetState::Enabled && in_scope(t.hostname()))
        .map(|t| (t.hostname().to_owned(), pkgs.to_vec()))
        .collect();

    // Hosts deliberately not dispatched to. Each already has its own verdict, so
    // neither the failure scan nor the "no command built" rule may judge it again.
    let mut accounted: BTreeSet<String> = BTreeSet::new();
    let mut accounted_failures: Vec<UpdateError> = refused;
    // Apart from `accounted` (which also holds the `--installed` probe's dead and
    // skipped hosts): only these have no package baseline and are excluded from
    // an embedded `update`.
    let mut left_out: BTreeMap<String, LeftOut> = BTreeMap::new();

    // Before the `--installed` probe, so a host the update composes nothing for
    // is never probed. Skipped on an empty list, where every host would compose
    // "none of" it.
    if !pkgs.is_empty() {
        for (host, products) in narrow_to_composed(targets, report, &mut lists) {
            // A named refusal, not a fallback to the full list (the `zypper 104`
            // this narrowing prevents) or a silent skip.
            accounted_failures.push(UpdateError::new(
                format!(
                    "this host's products ({products}) compose none of the requested packages \
                     ({requested}); nothing was installed",
                    requested = pkgs.join(", ")
                ),
                host.clone(),
            ));
            accounted.insert(host.clone());
            left_out.insert(host, LeftOut::Uncomposed(products));
        }
    }

    // Both checkpoints fall through — never an early return past
    // `reboot_transactional`.
    let mut cancelled = false;
    if installed_only && !pkgs.is_empty() {
        if targets.cancel_requested() {
            cancelled = true;
        } else {
            let outcome = narrow_to_installed(targets, registry, &mut lists).await;
            for host in &outcome.dead {
                accounted.insert(host.clone());
                accounted_failures.push(UpdateError::new("package probe failed", host.clone()));
            }
            for host in &outcome.skipped {
                accounted.insert(host.clone());
                info!(
                    host = %host,
                    "none of the requested packages is installed; nothing to prepare"
                );
            }
            // The probe is a fan-out and is never gated on the token; the
            // checkpoint sits after it, before the dispatch it protects.
            if targets.cancel_requested() {
                cancelled = true;
            }
        }
    }

    if !cancelled && !allow_removal {
        let probes = targets
            .targets()
            .filter_map(|t| {
                let list = lists.get(t.hostname()).filter(|l| !l.is_empty())?;
                let (release, transactional) = t.workflow_key()?;
                let probe = registry
                    .dry_run(Role::Prepare, &release, transactional)
                    .map(|p| p.with_packages(&quote_args(list)));
                Some((t.hostname().to_owned(), probe))
            })
            .collect();
        for e in guard_removals(targets, probes, pkgs, diagnostics).await {
            if let Some(host) = &e.host {
                lists.remove(host);
                accounted.insert(host.clone());
                left_out.insert(host.clone(), LeftOut::Refused(e.reason.clone()));
            }
            accounted_failures.push(e);
        }
        // The dry run is a fan-out and is never gated on the token.
        if targets.cancel_requested() {
            cancelled = true;
        }
    }

    if !cancelled {
        let cmd = build_prepare_map(targets, registry, &lists);
        if !cmd.is_empty() {
            starts = targets.log_ends(cmd.keys());
            sent = epoch_secs();
            // `--installed` narrows each list to what the host already had.
            if installed_only {
                unsent = targets.run(Command::PerHost(cmd.clone())).await;
            } else {
                earlier = prepared_on(targets, cmd.keys());
                unsent = targets
                    .run_recorded(cmd.clone(), |t| {
                        if let Some(list) = lists.get(t.hostname()) {
                            t.note_prepared(list);
                        }
                    })
                    .await;
            }
        }
        note_dispatch(targets, &cmd, &mut dispatched, &mut inert);
        note_check(
            targets,
            registry,
            &cmd,
            &mut check_failed,
            &mut check_failures,
        );
        note_skipped_repos(targets, cmd.keys(), diagnostics);
    }

    // Before the history write, which redials a lost host and can be aborted there.
    for (host, prepared) in earlier {
        if let Some(t) = targets.get_mut(&host)
            && !prepare_may_have_installed(t)
        {
            t.restore_prepared(prepared);
        }
    }
    if !installed_only && let Some(now) = sent {
        let prepared = starts
            .iter()
            .filter(|(h, _)| !inert.contains(*h) && !check_failed.contains(*h));
        targets.mark_install(prepared, now);
    }

    // A prepare installs packages, so it owes its own history row: `update`'s
    // post-prepare aborts write no `update` row while this prepare's packages
    // stay on every host. Placed after the dispatch (no row may claim work that
    // never started) and before `reboot_transactional` (a host that does not
    // come back can no longer be written to), so a transactional host records
    // what was *staged*.
    //
    // A row claiming an install that never started is worse than no row, so:
    // * **Per host, not group-wide.** `dispatched` excludes hosts whose release
    //   key does not resolve or whose template does not render — the hosts
    //   failed below with "nothing was installed"; the row is an interop
    //   contract and must not contradict that verdict. `unsent` hosts, still
    //   in `dispatched` for the verdict, can answer again by now.
    // * **The host's own list.** Under `--installed` hosts of one group receive
    //   different lists.
    //
    // An empty list, a cancel before dispatch, or no command built leaves no row.
    // One fan-out per distinct list.
    let mut by_list: BTreeMap<Vec<String>, BTreeSet<String>> = BTreeMap::new();
    for host in dispatched.difference(&unsent) {
        if let Some(list) = lists.get(host) {
            by_list
                .entry(list.clone())
                .or_default()
                .insert(host.clone());
        }
    }
    for (list, hosts) in by_list {
        let id = id.filter(|_| !installed_only);
        add_op_history_for(targets, &hosts, history::PREPARE, id, &list).await;
    }

    // Surface per-host command failures from the install fan-out; the prepare
    // check's own failures were collected above. Dropped from this scan:
    // * A host the check already named: the two rules overlap on one signal
    //   (`-1` trips both this scan and the never-ran gate; a lock message trips
    //   the stderr half and the marker check). Naming a host twice pushes
    //   `aggregate_failures` into its summary, where `host` becomes `None` and
    //   the MCP client loses *which* refhost to look at. The check's verdict is
    //   kept as the more specific; `downgrade_body` resolves the overlap alike.
    // * A host the install fan-out did not reach (out of scope, `accounted`, or
    //   every host after a cancel): its last snapshot is an earlier phase's, such
    //   as the `--installed` probe's or the dry run's, and scoring that invents a
    //   verdict.
    // * A host with nothing on stderr, or only what zypper printed about a
    //   repository it skipped, or on a transactional host the discard notice,
    //   which transactional-update prints on a no-op prepare: its exit code
    //   alone decides, and `inert` names it below if that failed.
    let mut failures: Vec<UpdateError> = host_command_failures(targets, "prepare command failed")
        .into_iter()
        .filter(|e| {
            e.host.as_ref().is_none_or(|h| dispatched.contains(h))
                && !e.host.as_ref().is_some_and(|h| {
                    check_failed.contains(h)
                        || targets.get(h).is_some_and(|t| {
                            prepare_stderr(t).is_empty()
                                || t.transactional() && is_only_discard_notice(t.lasterr())
                        })
                })
        })
        .collect();
    failures.extend(accounted_failures);

    // A host whose prepare failed must not reboot into the failed transaction,
    // while a healthy peer still must. The skip set uses check verdicts and
    // failing exit codes only, never the stderr rule `host_command_failures`
    // also applies: `transactional-update` writes progress to stderr on a
    // *successful* run, and skipping that reboot would leave a healthy snapshot
    // inert. The prepare templates are single commands, so the exit code is the
    // prepare's own. The check verdicts cover a prepare that reported a locked
    // stack, dependency prompt or RPM error yet exited `0`.
    inert.extend(check_failed.iter().cloned());
    failures.extend(check_failures);

    // A host the fan-out never reached must fail by name, not ride the group's
    // success: `build_prepare_map` drops hosts whose release key does not
    // resolve or whose template does not render. Skipped on a cancel before
    // dispatch and on an empty list; `accounted` hosts already carry a verdict.
    if !pkgs.is_empty() && !cancelled {
        for target in targets.targets() {
            if target.state() != mtui_types::TargetState::Enabled || !in_scope(target.hostname()) {
                continue;
            }
            let host = target.hostname();
            if !dispatched.contains(host) && !accounted.contains(host) {
                inert.insert(host.to_owned());
                failures.push(UpdateError::new(
                    "no prepare command could be built for this host; nothing was installed",
                    host.to_owned(),
                ));
            }
        }
    }

    let named: BTreeSet<String> = failures.iter().filter_map(|e| e.host.clone()).collect();
    for host in &inert {
        if !named.contains(host) {
            failures.push(UpdateError::new("prepare command failed", host.clone()));
        }
    }
    let reboot: BTreeMap<String, String> = reboot
        .into_iter()
        .filter(|(host, _)| {
            // Nothing staged, nothing to activate (in the `update` rollback path
            // a reboot would activate whatever the failed update left staged).
            if !dispatched.contains(host) {
                warn!(host = %host, "no prepare command was staged; skipping reboot");
                return false;
            }
            let ok = !inert.contains(host);
            if !ok {
                warn!(host = %host, "prepare failed; skipping reboot");
            }
            ok
        })
        .collect();
    failures.extend(
        reboot_transactional(targets, reboot, diagnostics)
            .await
            .into_iter()
            .map(reboot_error),
    );
    // A genuine host failure outranks the cancellation, which would otherwise
    // bury a broken host the operator must still see.
    if !failures.is_empty() {
        let completed = completed_hosts(targets, &dispatched, &failures);
        return Err(PrepareFailure::HostReported {
            failures,
            completed,
            left_out,
        });
    }
    if cancelled {
        return Err(PrepareFailure::Cancelled(UpdateError::cancelled(
            "prepare cancelled before any package was installed",
        )));
    }
    Ok(())
}

/// Records which hosts a prepare fan-out reached, and which of them it failed
/// on, into the two sets the reboot gate consults.
///
/// Called after *every* fan-out, as `lastexit()` keeps only the last. Scoped to
/// `cmd`'s keys so a host outside this fan-out is never judged on another
/// phase's record.
fn note_dispatch(
    targets: &HostsGroup,
    cmd: &BTreeMap<String, String>,
    dispatched: &mut BTreeSet<String>,
    inert: &mut BTreeSet<String>,
) {
    for hostname in cmd.keys() {
        dispatched.insert(hostname.clone());
        if targets.get(hostname).is_some_and(|t| {
            let key = t.workflow_key();
            t.lastexit()
                .zip(key)
                .is_some_and(|(exit, (release, ro))| !exited_clean(&release, ro, i32::from(exit)))
        }) {
            inert.insert(hostname.clone());
        }
    }
}

/// [`own_stderr`] of the prepare that is `target`'s last command.
fn prepare_stderr(target: &mtui_hosts::Target) -> &str {
    let key = target.workflow_key();
    let Some((exit, (release, ro))) = target.lastexit().zip(key) else {
        return target.lasterr();
    };
    own_stderr(&release, ro, i32::from(exit), target.lasterr())
}

/// Reports each of `hosts` whose prepare, its last command, went on without a
/// repository as a degradation; once per text, as an update can prepare twice.
fn note_skipped_repos<'a>(
    targets: &HostsGroup,
    hosts: impl Iterator<Item = &'a String>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    for target in hosts.filter_map(|h| targets.get(h)) {
        let key = target.workflow_key();
        let Some(names) = target
            .lastexit()
            .zip(key)
            .and_then(|(exit, (release, ro))| {
                let (out, err) = (target.lastout(), target.lasterr());
                skipped_repos(&release, ro, i32::from(exit), out, err)
            })
        else {
            continue;
        };
        let names: Vec<String> = names
            .into_iter()
            .map(|n| one_line(n, Some(QUOTE_LIMIT)))
            .collect();
        let which = match names.len() {
            0 => "a repository".to_owned(),
            1 => format!("repository {}", names[0]),
            _ => format!("repositories {}", names.join(", ")),
        };
        let what = format!(
            "zypper skipped {which} of {} during the prepare because of an error, so nothing was \
             installed from there",
            target.hostname()
        );
        push_degradation_once(what, diagnostics);
    }
}

/// The packages recorded as prepared on each of `hosts`, to put back where a
/// prepare installed nothing.
fn prepared_on<'a>(
    targets: &HostsGroup,
    hosts: impl Iterator<Item = &'a String>,
) -> BTreeMap<String, Vec<String>> {
    hosts
        .filter_map(|h| Some((h.clone(), targets.get(h)?.leftovers().prepared)))
        .collect()
}

/// [`may_have_installed`] on the prepare that is `target`'s last command.
fn prepare_may_have_installed(target: &mtui_hosts::Target) -> bool {
    let key = target.workflow_key();
    target
        .lastexit()
        .zip(key)
        .is_some_and(|(exit, (release, ro))| {
            may_have_installed(
                &release,
                ro,
                i32::from(exit),
                target.lastout(),
                target.lasterr(),
            )
        })
}

/// Runs the prepare check over the hosts *this* fan-out reached and records the
/// first failure per host.
///
/// The companion to [`note_dispatch`], for the same reason:
/// [`run_checks_where`] reads the `last*` snapshot, so a post-loop call would
/// judge only the last package, masking an exit-`0` lock message on an earlier
/// one. First-failure-wins per host keeps `aggregate_failures` in its verbatim
/// branch, where `host` survives.
///
/// Scoped to `cmd`'s keys through [`run_checks_where`]. A host
/// [`build_prepare_map`] dropped is never check-judged but is not excused:
/// `prepare_body`'s dispatch accounting fails it by name.
fn note_check(
    targets: &HostsGroup,
    registry: &WorkflowRegistry,
    cmd: &BTreeMap<String, String>,
    check_failed: &mut BTreeSet<String>,
    failures: &mut Vec<UpdateError>,
) {
    let judged = run_checks_where(targets, registry, Role::Prepare, &mut Vec::new(), |host| {
        cmd.contains_key(host)
    });
    for e in judged {
        let Some(host) = e.host.clone() else { continue };
        if check_failed.insert(host) {
            error!(error = %e, "prepare check failed");
            failures.push(e);
        }
    }
}

/// Builds the per-host prepare command map from each host's own list.
///
/// A host absent from `lists`, or carrying an empty one, gets no command: an
/// empty list would render an argument-less install. The caller owns that
/// host's verdict (see [`prepare_body`]'s `accounted`); the ERROR logs here
/// cover an unresolved release key and a template that does not render.
fn build_prepare_map(
    targets: &HostsGroup,
    registry: &WorkflowRegistry,
    lists: &BTreeMap<String, Vec<String>>,
) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for target in targets.targets() {
        let Some(list) = lists.get(target.hostname()) else {
            continue;
        };
        if list.is_empty() {
            continue;
        }
        let Some((release, transactional)) = target.workflow_key() else {
            error!(host = %target.hostname(), "prepare: host release key unresolved; no command built");
            continue;
        };
        let Some(doer) = resolve_doer(registry, Role::Prepare, &release, transactional) else {
            continue;
        };
        // Quoting lives here alone, so no entry reaches the template unquoted.
        let joined = quote_args(list);
        let vars: HashMap<&str, &str> = [("package", joined.as_str())].into_iter().collect();
        if let Ok(cmd) = doer.render_command(&vars) {
            map.insert(target.hostname().to_owned(), cmd);
        } else {
            // `prepare_body`'s dispatch accounting names the drop; this says why.
            error!(
                host = %target.hostname(), release = %release,
                "prepare: no command rendered for this host; nothing will be installed on it"
            );
        }
    }
    map
}

/// A host's flattened products as one stable `name-version.arch, ...` string.
fn fmt_products(products: &BTreeSet<mtui_types::SystemProduct>) -> String {
    products
        .iter()
        .map(SystemProduct::to_one_line)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Narrows each host's list in `lists` to the packages that host's own products
/// compose (base plus addons), returning `host -> its products` for the hosts
/// left with nothing, for the caller to fail by name.
///
/// A composition that names none of the host's products keeps the full list and
/// warns: narrowing on an index that does not describe the host would drop
/// every package.
fn narrow_to_composed(
    targets: &HostsGroup,
    report: &dyn SetRepo,
    lists: &mut BTreeMap<String, Vec<String>>,
) -> BTreeMap<String, String> {
    let mut refused = BTreeMap::new();
    // Returns early for the *log*: a report with no composition must not warn
    // once per host.
    let Some(composed) = report.composition().filter(|c| !c.is_empty()) else {
        return refused;
    };

    for target in targets.targets() {
        let host = target.hostname();
        let Some(list) = lists.get_mut(host) else {
            continue;
        };
        let products = target.system().flatten();
        let mut known = false;
        let mut composes: BTreeSet<&String> = BTreeSet::new();
        for product in &products {
            if let Some(names) = composed.get(product) {
                known = true;
                composes.extend(names);
            }
        }
        if !known {
            warn!(
                host = %host,
                products = %fmt_products(&products),
                "no product of this host is named in the update's composition; preparing the \
                 full package list"
            );
            continue;
        }

        let dropped: Vec<String> = list
            .iter()
            .filter(|p| !composes.contains(p))
            .cloned()
            .collect();
        list.retain(|p| composes.contains(p));
        if !dropped.is_empty() {
            // INFO, not DEBUG: a package installable only through a capability
            // is dropped here too, and this is the only trace.
            info!(
                host = %host, dropped = %dropped.join(", "),
                "these packages are not composed for this host's products; not installing them"
            );
        }
        if list.is_empty() {
            lists.remove(host);
            refused.insert(host.to_owned(), fmt_products(&products));
        }
    }
    refused
}

/// The hosts [`narrow_to_installed`] did not hand on to the install, split by
/// why. Both are accounted for, so neither may be judged on the probe's
/// snapshot.
struct ProbeOutcome {
    /// Probe exited non-zero — the `-1` never-ran sentinel included.
    dead: BTreeSet<String>,
    /// Probe answered `0` and the host carries none of the list. A skip, not a
    /// failure.
    skipped: BTreeSet<String>,
}

/// Narrows each host's list in `lists` to the packages that host already
/// carries, dropping the hosts left with nothing.
///
/// Unlike `downgrade_body`'s version probe there is no all-dead shortcut and no
/// history row: nothing is dispatched yet, so the caller's fall-through names
/// every dead host.
async fn narrow_to_installed(
    targets: &mut HostsGroup,
    registry: &WorkflowRegistry,
    lists: &mut BTreeMap<String, Vec<String>>,
) -> ProbeOutcome {
    let mut outcome = ProbeOutcome {
        dead: BTreeSet::new(),
        skipped: BTreeSet::new(),
    };
    let mut probe_map = BTreeMap::new();
    for target in targets.targets() {
        if !lists.contains_key(target.hostname()) {
            continue;
        }
        let Some(doer) = doer_for(registry, Role::Prepare, target) else {
            continue;
        };
        if let Ok(Some(cmd)) = doer.render_list_command(&HashMap::new()) {
            probe_map.insert(target.hostname().to_owned(), cmd);
        }
    }
    if probe_map.is_empty() {
        return outcome;
    }
    targets.run(Command::PerHost(probe_map.clone())).await;

    for hostname in probe_map.keys() {
        let Some(target) = targets.get(hostname) else {
            continue;
        };
        // Non-zero is the whole signal: `rpm -qa` exits `0` on success, so
        // non-zero is the probe failing, not "this host carries none of them".
        if target.lastexit().is_some_and(|c| c != 0) {
            error!(
                host = %hostname,
                exit = ?target.lastexit(),
                "installed-package probe failed; this host was not prepared"
            );
            outcome.dead.insert(hostname.clone());
            lists.remove(hostname);
            continue;
        }
        // Exact line equality: `pkg-a` must not match `pkg-a-devel`.
        let installed: std::collections::HashSet<&str> =
            target.lastout().lines().map(str::trim_end).collect();
        let Some(list) = lists.get_mut(hostname) else {
            continue;
        };
        list.retain(|p| installed.contains(p.as_str()));
        if list.is_empty() {
            lists.remove(hostname);
            outcome.skipped.insert(hostname.clone());
        }
    }
    outcome
}

/// Rolls `packages` back to the pre-update version on every host.
///
/// `id` is the RRID string recorded in the remote history line once the
/// downgrade has dispatched a command (`None` when no RRID is available).
///
/// Each host gets one transaction over the packages its probe found an earlier
/// version of. Unless `allow_removal`, that exact set is first resolved with
/// one dry run, as for [`perform_install`], which also refuses any removal
/// outside `packages`; under `allow_removal` the transaction carries
/// `--force-resolution` instead.
pub async fn perform_downgrade(
    targets: &mut HostsGroup,
    report: &dyn SetRepo,
    packages: &[String],
    id: Option<&str>,
    allow_removal: bool,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<(), UpdateError> {
    let every_host: BTreeSet<String> = targets.names().into_iter().collect();
    perform_downgrade_for(
        targets,
        &every_host,
        report,
        packages,
        id,
        None,
        allow_removal,
        diagnostics,
    )
    .await
}

/// Whether a failed update's run phase rebooted the hosts it rolls back.
#[derive(Clone, Copy)]
enum AfterPatch {
    /// No host was rebooted after this run's patch, so the booted snapshot
    /// predates it; one an earlier run booted into the update is still caught
    /// by the verdict's `required` versions.
    NotRebooted,
    /// A host may have booted into its patch.
    MaybeRebooted,
}

/// How a [`TRANSACTIONAL_ROLLBACK`] ended on a host.
#[derive(Clone, Copy)]
enum ResetOutcome {
    /// Exit `0`: the staged default was replaced by the booted snapshot.
    Dropped,
    /// The booted snapshot already was the default.
    NothingStaged,
    /// Anything else: a staged snapshot may still be the default.
    Failed,
}

impl ResetOutcome {
    fn of(target: &mtui_hosts::Target) -> Self {
        // snapper's message when the running snapshot already is the default.
        const ALREADY_DEFAULT: &str = "already default snapshot";
        match target.lastexit() {
            Some(0) => Self::Dropped,
            Some(code)
                if code > 0
                    && (target.lasterr().contains(ALREADY_DEFAULT)
                        || target.lastout().contains(ALREADY_DEFAULT)) =>
            {
                Self::NothingStaged
            }
            _ => Self::Failed,
        }
    }

    /// What the reset left, as the end of a sentence saying what was not run.
    fn clause(self) -> String {
        match self {
            Self::Dropped => ": staged snapshot dropped".to_owned(),
            Self::NothingStaged => ": nothing was staged".to_owned(),
            Self::Failed => ", and `transactional-update -n rollback` failed: a staged snapshot \
                             could remain, and a reboot could activate it"
                .to_owned(),
        }
    }
}

/// The members of `hosts` whose last repository step failed, each with its
/// recorded failure.
fn repo_failures(targets: &HostsGroup, hosts: &BTreeSet<String>) -> BTreeMap<String, RepoFailure> {
    targets
        .targets()
        .filter(|t| hosts.contains(t.hostname()))
        .filter_map(|t| match t.last_repo() {
            Some(Err(err)) => Some((t.hostname().to_owned(), err.clone())),
            _ => None,
        })
        .collect()
}

/// Whether `host` is a transactional member of `targets`. A failed repository
/// step there may have left a staged snapshot from before as the default.
fn is_transactional(targets: &HostsGroup, host: &str) -> bool {
    targets
        .get(host)
        .is_some_and(mtui_hosts::Target::transactional)
}

/// Runs [`TRANSACTIONAL_ROLLBACK`] on `hosts`, so the booted snapshot is the
/// default again, and returns how it ended on each.
async fn reset_default_snapshot<'a>(
    targets: &mut HostsGroup,
    hosts: impl IntoIterator<Item = &'a String>,
) -> BTreeMap<String, ResetOutcome> {
    let reset: BTreeMap<String, String> = hosts
        .into_iter()
        .map(|h| (h.clone(), TRANSACTIONAL_ROLLBACK.to_owned()))
        .collect();
    if !reset.is_empty() {
        targets.run(Command::PerHost(reset.clone())).await;
    }
    reset
        .into_keys()
        .map(|h| {
            let outcome = targets
                .get(&h)
                .map_or(ResetOutcome::Failed, ResetOutcome::of);
            if !matches!(outcome, ResetOutcome::Failed)
                && let Some(t) = targets.get_mut(&h)
            {
                t.note_staged_dropped();
            }
            (h, outcome)
        })
        .collect()
}

/// [`perform_downgrade`] restricted to `hosts`: the reboot map, the operation
/// lock, the repository removal, the version probe, the dry run, the one
/// downgrade transaction per host, its sent row, its reboot, its verdict and
/// the verified row.
///
/// For the `update` rollback, which reaches only the hosts the patch was
/// dispatched to: any other host has nothing to undo, and its contended lock or
/// dead probe would fail the rollback of the peers that need it.
///
/// A read-write host is downgraded past a failed refresh, with a degradation,
/// but not past a failed removal: its probe could offer the update's own version.
///
/// A transactional host whose repository step failed is not downgraded but
/// gets [`TRANSACTIONAL_ROLLBACK`], so nothing staged stays the default
/// snapshot. `rollback` is `Some` only for that rollback. Under
/// [`AfterPatch::NotRebooted`], a host whose removal succeeded and only the
/// refresh failed, and whose reset worked, goes to the verdict like a
/// downgraded host; every other such host is named as not downgraded. Under it,
/// a transactional host whose downgrade command fails gets the reset too.
#[allow(clippy::too_many_arguments)]
async fn perform_downgrade_for(
    targets: &mut HostsGroup,
    hosts: &BTreeSet<String>,
    report: &dyn SetRepo,
    packages: &[String],
    id: Option<&str>,
    rollback: Option<AfterPatch>,
    allow_removal: bool,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<(), UpdateError> {
    // Before locking or touching repos; also keeps the probe template from
    // rendering with no package names, where `zypper se` lists the whole catalog.
    if packages.is_empty() {
        warn!("no packages to downgrade");
        return Ok(());
    }

    let registry = WorkflowRegistry::new(allow_removal, false);

    // Resolve reboot before locking so a missing downgrader early-returns
    // without leaving the group locked.
    let reboot = match build_reboot_map(targets, &registry, Role::Downgrade, Some(hosts)) {
        Ok(reboot) => reboot,
        Err(unresolved) => {
            let labels: Vec<String> = unresolved.into_iter().map(unresolved_host_label).collect();
            return Err(UpdateError::reason_only(format!(
                "missing downgrader: {}",
                labels.join("; ")
            )));
        }
    };

    if let Err(e) = lock_step(targets, Some(hosts), diagnostics).await {
        return Err(UpdateError::reason_only(e.to_string()));
    }

    let result = downgrade_body(
        targets,
        &registry,
        hosts,
        report,
        packages,
        reboot,
        id,
        rollback,
        allow_removal,
        diagnostics,
    )
    .await;
    unlock_step(targets, "downgrade", Some(hosts), diagnostics).await;
    result
}

/// The locked body of [`perform_downgrade_for`]. Every fan-out and every
/// by-host scan is scoped to `hosts`: another host's `last*` snapshot is some
/// earlier phase's.
#[allow(clippy::too_many_arguments)]
async fn downgrade_body(
    targets: &mut HostsGroup,
    registry: &WorkflowRegistry,
    hosts: &BTreeSet<String>,
    report: &dyn SetRepo,
    packages: &[String],
    reboot: BTreeMap<String, String>,
    id: Option<&str>,
    rollback: Option<AfterPatch>,
    allow_removal: bool,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<(), UpdateError> {
    targets
        .fanout_set_repo(RepoOp::Remove, report, Some(hosts))
        .await;

    // Per-host failures are aggregated at the end.
    let mut failures: Vec<UpdateError> = Vec::new();
    // A failed `rr` can mask a failed refresh, so on a transactional host any
    // repo failure counts: the downgrade would chain on whatever snapshot is
    // still the default.
    let (stale, repo_failed) = repo_verdicts(targets, hosts);
    note_stale_metadata(RepoOp::Remove, &stale, diagnostics);
    let staged: Vec<String> = repo_failed
        .keys()
        .filter(|h| is_transactional(targets, h))
        .cloned()
        .collect();
    let reset = reset_default_snapshot(targets, &staged).await;
    // Left out, but possibly back at the pre-patch state; the verdict decides.
    let mut candidates: BTreeSet<String> = BTreeSet::new();
    let mut repo_errors: Vec<UpdateError> = Vec::new();
    for (host, err) in &repo_failed {
        let outcome = reset.get(host);
        let clause = outcome.map(|o| o.clause()).unwrap_or_default();
        let what = format!("{err}; no downgrade was run{clause}");
        // `Refresh` is recorded only when the `rr` before it succeeded.
        let candidate = matches!(rollback, Some(AfterPatch::NotRebooted))
            && matches!(err, RepoFailure::Refresh { .. })
            && !matches!(outcome, Some(ResetOutcome::Failed));
        if candidate {
            warn!(host = %host, "{what}");
            diagnostics.push(Diagnostic::degradation(format!("{host}: {what}")));
            candidates.insert(host.clone());
        } else {
            error!(host = %host, "{what}");
            repo_errors.push(UpdateError::new(what, host.clone()));
        }
    }
    failures.extend(repo_errors.iter().cloned());

    // Discover each host's available downgrade versions, keeping the highest
    // per package.
    let joined = quote_args(packages);
    // An enabled host with no downgrader or no version probe (`YUM` has none)
    // would be sent nothing and still read as rolled back.
    let mut unprobed_errors: Vec<UpdateError> = Vec::new();
    let list_map = {
        let mut m = BTreeMap::new();
        for target in targets
            .targets()
            .filter(|t| hosts.contains(t.hostname()) && !repo_failed.contains_key(t.hostname()))
        {
            let hostname = target.hostname().to_owned();
            let vars: HashMap<&str, &str> = [("packages", joined.as_str())].into_iter().collect();
            let what = match doer_for(registry, Role::Downgrade, target) {
                None => format!(
                    "no downgrader for this host ({}); not downgraded",
                    HostProductKey::of(target)
                ),
                Some(doer) => match doer.render_list_command(&vars) {
                    Ok(Some(cmd)) => {
                        m.insert(hostname, cmd);
                        continue;
                    }
                    _ => "no package version probe for this host's package manager; not downgraded"
                        .to_owned(),
                },
            };
            if target.state() == TargetState::Enabled {
                error!(host = %hostname, "{what}");
                unprobed_errors.push(UpdateError::new(what, hostname));
            }
        }
        m
    };
    let unprobed: BTreeSet<String> = unprobed_errors
        .iter()
        .filter_map(|e| e.host.clone())
        .collect();
    failures.extend(unprobed_errors.iter().cloned());
    if !list_map.is_empty() {
        targets.run(Command::PerHost(list_map.clone())).await;
    }

    // A dead probe must abort that host's downgrade, not degrade it: its stdout
    // carries no versions, so the flow would "complete" having run zero
    // downgrade commands and left every package at the update version.
    //
    // Non-zero is the whole signal: the guarded template guards the commands
    // that *produce* the list and exits with the failed tool's own status, so
    // non-zero is SSH-level death (`-1`) or zypper's/awk's own, never "package
    // not found" (accepted as `104`, reported as `0`), and `0` means the probe
    // answered.
    //
    // Handled per host: this downgrade is often the repair for a failed update,
    // so one host's broken zypper must not strand the healthy peers half-applied.
    // They still roll back (and reboot); the dead ones are raised at the end.
    // All probes dead aborts now.
    let dead_probes: std::collections::BTreeSet<String> = list_map
        .keys()
        .filter(|hn| {
            targets
                .get(hn)
                .and_then(mtui_hosts::Target::lastexit)
                .is_some_and(|c| c != 0)
        })
        .cloned()
        .collect();
    for hn in &dead_probes {
        let exit = targets.get(hn).and_then(mtui_hosts::Target::lastexit);
        error!(
            host = %hn,
            exit = ?exit,
            "package version probe failed; this host was not downgraded"
        );
    }
    if !dead_probes.is_empty() && dead_probes.len() == list_map.len() {
        if repo_errors.is_empty() && unprobed_errors.is_empty() {
            return Err(UpdateError::new(
                "package version probe failed",
                join_hosts(&dead_probes),
            ));
        }
        let probes = dead_probes
            .iter()
            .map(|h| UpdateError::new("package version probe failed", h.clone()));
        return aggregate_failures(
            "downgrade",
            repo_errors
                .into_iter()
                .chain(unprobed_errors)
                .chain(probes)
                .collect(),
        );
    }

    // hostname -> { package -> highest available version }. A dead probe's
    // (empty / partial) output must not feed the version map, nor the stale
    // stdout of a host no probe ran on.
    let mut versions: HashMap<String, HashMap<String, String>> = HashMap::new();
    for target in targets.targets() {
        if dead_probes.contains(target.hostname())
            || !list_map.contains_key(target.hostname())
            || !hosts.contains(target.hostname())
            || repo_failed.contains_key(target.hostname())
        {
            continue;
        }
        let host_versions = parse_downgrade_versions(target.lastout());
        if !host_versions.is_empty() {
            versions.insert(target.hostname().to_owned(), host_versions);
        }
    }

    let mut sets = rollback_sets(packages, &versions);
    if !allow_removal {
        let probes = targets
            .targets()
            .filter_map(|t| {
                let set = sets.get(t.hostname())?;
                let (release, transactional) = t.workflow_key()?;
                let probe = registry
                    .dry_run(Role::Downgrade, &release, transactional)
                    .map(|p| p.with_packages(&quote_args(&set.specs)));
                Some((t.hostname().to_owned(), probe))
            })
            .collect();
        for e in guard_removals(targets, probes, packages, diagnostics).await {
            if let Some(host) = &e.host {
                sets.remove(host);
            }
            failures.push(e);
        }
    }

    let transactional_hosts: std::collections::HashSet<String> = targets
        .targets()
        .filter(|t| t.transactional() && hosts.contains(t.hostname()))
        .map(|t| t.hostname().to_owned())
        .collect();

    // Hosts a downgrade command was dispatched to, each with the packages it
    // was sent for: only these, less the `unsent`, get a sent row, naming only
    // those packages.
    let mut dispatched: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut unsent: BTreeSet<String> = BTreeSet::new();
    let mut failed_downgrade: BTreeSet<String> = BTreeSet::new();

    // The last checkpoint: past it every host's one transaction is sent.
    // Falls through, so the failures above still outrank the cancel.
    let cancelled = targets.cancel_requested();

    // Every host: one transaction over exactly the set its dry run judged.
    let mut combined = BTreeMap::new();
    for (hn, set) in sets.iter().filter(|_| !cancelled) {
        let Some(target) = targets.get(hn) else {
            continue;
        };
        let Some(doer) = doer_for(registry, Role::Downgrade, target) else {
            continue;
        };
        let names = quote_args(&set.names);
        let specs = quote_args(&set.specs);
        let vars: HashMap<&str, &str> = [("packages", names.as_str()), ("specs", specs.as_str())]
            .into_iter()
            .collect();
        if let Ok(rendered) = doer.render_command(&vars) {
            combined.insert(hn.clone(), rendered);
        }
    }
    if !combined.is_empty() {
        unsent = targets
            .run_recorded(combined.clone(), mtui_hosts::Target::note_build_staged)
            .await;
        dispatched.extend(combined.keys().map(|h| (h.clone(), sets[h].names.clone())));
        // Only the hosts that ran the command: a host outside `combined` (e.g.
        // a dead-probe one) still carries a stale `-1` that would trip the
        // timeout gate.
        let judged = run_checks_where(
            targets,
            registry,
            Role::Downgrade,
            &mut Vec::new(),
            |host| combined.contains_key(host),
        );
        for e in judged {
            error!(error = %e, "downgrade check failed");
            failed_downgrade.extend(e.host.clone());
            failures.push(e);
        }
        // The transactional check only gates "timed out or failed to run", but
        // the template is a single command, so a non-zero exit is the
        // downgrade's own and the host must not reboot into the failed
        // transaction. Pushed as a failure too (a skipped reboot behind `Ok`
        // would be silent) unless the check already named the host.
        let mut command_failed = BTreeSet::new();
        for hostname in combined.keys().filter(|h| transactional_hosts.contains(*h)) {
            let exit = targets.get(hostname).and_then(mtui_hosts::Target::lastexit);
            if exit.is_some_and(|c| c != 0) && failed_downgrade.insert(hostname.clone()) {
                command_failed.insert(hostname.clone());
            }
        }
        // Unrebooted, the failed update's snapshot is still the default.
        let reset = if matches!(rollback, Some(AfterPatch::NotRebooted)) {
            reset_default_snapshot(targets, &command_failed).await
        } else {
            BTreeMap::new()
        };
        for hostname in command_failed {
            let clause = reset.get(&hostname).map(|o| o.clause()).unwrap_or_default();
            failures.push(UpdateError::new(
                format!("downgrade command failed{clause}"),
                hostname,
            ));
        }
    }

    // Reboot the healthy transactional hosts first — their staged snapshots
    // must still activate — then surface the dead probes as the command's
    // failure. A host whose combined downgrade failed is skipped too:
    // rebooting it would activate the failed transaction's snapshot.
    let healthy_reboot: BTreeMap<String, String> = reboot
        .into_iter()
        .filter(|(h, _)| {
            // Nothing staged: a host drops out of `combined` when an exit-0 probe
            // resolved no versions for it, which `dead_probes` does not cover. In
            // the `update` rollback a reboot would activate the failed update's
            // staged snapshot.
            if !combined.contains_key(h) {
                warn!(host = %h, "no downgrade was staged; skipping reboot");
                return false;
            }
            if failed_downgrade.contains(h) {
                warn!(host = %h, "downgrade failed; skipping reboot");
                return false;
            }
            !dead_probes.contains(h)
        })
        .collect();
    // A failed downgrade leaves the host where it was; a transactional one is
    // still on its booted snapshot until its reboot.
    targets.mark_build(
        dispatched
            .keys()
            .filter(|h| !failed_downgrade.contains(*h) && !transactional_hosts.contains(*h)),
        Build::RolledBack,
    );
    // Recorded after the run started but *before* the reboot: a transactional
    // host that never comes back cannot be written to afterwards, and that is
    // the host whose state an operator most needs to reconstruct.
    let mut by_list: BTreeMap<&[String], BTreeSet<String>> = BTreeMap::new();
    for (host, sent) in dispatched.iter().filter(|(h, _)| !unsent.contains(*h)) {
        by_list.entry(sent).or_default().insert(host.clone());
    }
    for (sent, hosts) in by_list {
        add_op_history_for(targets, &hosts, history::DOWNGRADE_SENT, id, sent).await;
    }

    failures.extend(
        reboot_into(targets, healthy_reboot, Build::RolledBack, diagnostics)
            .await
            .into_iter()
            .map(reboot_error),
    );

    // Plus the left-out hosts the verdict may still count as rolled back.
    let ran: BTreeSet<String> = dispatched.keys().cloned().chain(candidates).collect();
    let left_out: BTreeSet<String> = repo_failed
        .keys()
        .filter(|h| !ran.contains(*h))
        .cloned()
        .collect();
    let unanswered: BTreeSet<String> = dead_probes.union(&unprobed).cloned().collect();
    let not_downgraded = downgrade_verdict(targets, hosts, &unanswered, &left_out).await;
    let unmeasured = unmeasured_hosts(targets, hosts, &dead_probes, &left_out);
    // Where nothing answered, a prepare may still run, and `rpm -q` cannot tell.
    let settled: BTreeSet<String> = hosts
        .iter()
        .filter(|h| !unanswered.contains(*h) && !left_out.contains(*h))
        .cloned()
        .collect();
    settle_absent(targets, &settled);

    let verified = ran
        .iter()
        .filter(|h| !not_downgraded.contains_key(*h) && !unmeasured.contains(*h));
    let completed = completed_hosts(targets, verified, &failures);
    for host in &completed {
        if let Some(t) = targets.get_mut(host) {
            t.note_downgraded();
        }
    }
    // Before any early return: a peer's failure must not lose a verified host's row.
    let mut by_list: BTreeMap<&[String], BTreeSet<String>> = BTreeMap::new();
    for host in &completed {
        let list = dispatched.get(host).map_or(packages, Vec::as_slice);
        by_list.entry(list).or_default().insert(host.clone());
    }
    for (list, hosts) in by_list {
        add_op_history_for(targets, &hosts, history::DOWNGRADE, id, list).await;
    }

    // A per-host failure aborts first, naming the dead probes it would hide.
    if !failures.is_empty() {
        let hidden: Vec<UpdateError> = dead_probes
            .iter()
            .filter(|h| !failures.iter().any(|e| e.host.as_ref() == Some(*h)))
            .map(|h| UpdateError::new("package version probe failed", h.clone()))
            .collect();
        failures.extend(hidden);
    }
    aggregate_failures("downgrade", failures).map_err(|e| e.with_completed(completed.clone()))?;

    // Then the dead probes alone, now that the healthy hosts have rolled back.
    if !dead_probes.is_empty() {
        return Err(
            UpdateError::new("package version probe failed", join_hosts(&dead_probes))
                .with_completed(completed),
        );
    }
    if !unmeasured.is_empty() {
        return Err(UpdateError::new(
            "package version query after the downgrade failed",
            join_hosts(&unmeasured),
        )
        .with_completed(completed));
    }

    // `downgrade_verdict` has already logged the per-host detail; fail so a
    // caller cannot mistake a half-rollback for success. Under a cancel nothing was sent.
    if !not_downgraded.is_empty() && !cancelled {
        return Err(UpdateError::reason_only("downgrade not completed").with_completed(completed));
    }

    // Cancellation last: a real verdict above outranks it.
    if cancelled {
        warn!(
            not_attempted = %packages.join(", "),
            "downgrade cancelled before its transaction was sent"
        );
        return Err(UpdateError::cancelled(format!(
            "downgrade cancelled before its transaction was sent; not attempted: [{}]; the \
             issue repository was already removed from every host in scope",
            packages.join(", "),
        )));
    }

    Ok(())
}

/// One host's rollback: the packages its version probe found an earlier
/// version of, in the requested order, and their `name=version` specs.
struct RollbackSet {
    names: Vec<String>,
    specs: Vec<String>,
}

/// Each probed host's [`RollbackSet`]; a host with nothing to roll back has none.
fn rollback_sets(
    packages: &[String],
    versions: &HashMap<String, HashMap<String, String>>,
) -> BTreeMap<String, RollbackSet> {
    versions
        .iter()
        .filter_map(|(host, available)| {
            let (names, specs): (Vec<String>, Vec<String>) = packages
                .iter()
                .filter_map(|p| available.get(p).map(|v| (p.clone(), format!("{p}={v}"))))
                .unzip();
            (!names.is_empty()).then(|| (host.clone(), RollbackSet { names, specs }))
        })
        .collect()
}

/// Emits the post-downgrade "done" / "downgrade not completed" verdict.
///
/// Re-queries each of `hosts`, rotates `before = after; after = current` per
/// package, then names every package still `current >= required` at ERROR — with no
/// short-circuit, so the bookkeeping advances for the ones that did move. New
/// packages (no released version to go back to) and multiversion packages (e.g.
/// the kernel) always appear here; re-running `downgrade` will not clear them.
///
/// Returns the `hostname -> ["name (at <current>, update ships <required>)", …]`
/// map, empty on a completed rollback, in sorted hostname order.
///
/// The all-clear is withheld while `probe_dead` is non-empty: a package is
/// flagged only when the report carries a `required` version, so on a standalone
/// `downgrade` an unmeasured host yields the same empty map a completed rollback
/// does. Those hosts are named at WARN instead, as are `left_out`, the hosts
/// whose repository step failed and were never probed.
async fn downgrade_verdict(
    targets: &mut HostsGroup,
    hosts: &BTreeSet<String>,
    probe_dead: &BTreeSet<String>,
    left_out: &BTreeSet<String>,
) -> BTreeMap<String, Vec<String>> {
    targets.query_versions(Some(hosts)).await;

    let mut not_downgraded: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for target in targets
        .targets_mut()
        .filter(|t| hosts.contains(t.hostname()))
    {
        let hostname = target.hostname().to_owned();
        for pkg in target.packages_mut() {
            // Rotate the whole check, not just its version: a never-checked slot
            // must not land in the next as "checked, not installed".
            pkg.set_before_check(pkg.after_check().clone());
            pkg.set_after_check(pkg.current_check().clone());
            if let (Some(current), Some(required)) = (pkg.current(), pkg.required())
                && current >= required
            {
                not_downgraded
                    .entry(hostname.clone())
                    .or_default()
                    .push(format!(
                        "{} (at {}, update ships {})",
                        pkg.name,
                        current.shown(),
                        required.shown()
                    ));
            }
        }
    }

    if !probe_dead.is_empty() {
        warn!(
            hosts = %join_hosts(probe_dead),
            "no package version probe answered on these hosts, so nothing was \
             downgraded there and their package state is unverified"
        );
    }
    if !left_out.is_empty() {
        warn!(
            hosts = %join_hosts(left_out),
            "the repository step failed on these hosts, so they were not probed or \
             downgraded and their package state is unverified"
        );
    }
    let unmeasured = unmeasured_hosts(targets, hosts, probe_dead, left_out);
    if !unmeasured.is_empty() {
        warn!(
            hosts = %join_hosts(&unmeasured),
            "no package version query answered on these hosts after the downgrade, \
             so their package state is unverified"
        );
    }

    if not_downgraded.is_empty() {
        // Only when every host was measured: a dead probe leaves this map empty
        // for the same reason a completed rollback does.
        if probe_dead.is_empty() && left_out.is_empty() && unmeasured.is_empty() {
            tracing::info!("done");
        }
    } else {
        for (hostname, names) in &not_downgraded {
            error!(
                "{hostname}: still at or above the update's shipped version \
                 after downgrade: {}",
                names.join(", ")
            );
        }
        error!(
            "downgrade not completed; verify with 'rpm -q'. New packages \
             (no released version to go back to) and multiversion packages \
             (e.g. the kernel) always appear here; re-running downgrade will \
             not clear them"
        );
    }
    not_downgraded
}

/// Drops the packages the last version query found absent from what this
/// session's `prepare` or `install` is recorded to have left on `hosts`, as a
/// prepare whose session was lost may never have started. Not on a
/// transactional host, whose next boot may activate a snapshot holding them.
fn settle_absent(targets: &mut HostsGroup, hosts: &BTreeSet<String>) {
    for target in targets
        .targets_mut()
        .filter(|t| !t.transactional() && hosts.contains(t.hostname()))
    {
        let absent: Vec<String> = target
            .packages()
            .iter()
            .filter(|p| matches!(p.current_check(), VersionCheck::NotInstalled))
            .map(|p| p.name.clone())
            .collect();
        target.note_uninstalled(&absent);
    }
}

/// The enabled hosts of `hosts`, other than `probe_dead` and `left_out`, whose
/// last version query left a package with a shipped version unchecked. An
/// unanswered query proves nothing; `NotInstalled` is a removed new package
/// and counts as measured.
fn unmeasured_hosts(
    targets: &HostsGroup,
    hosts: &BTreeSet<String>,
    probe_dead: &BTreeSet<String>,
    left_out: &BTreeSet<String>,
) -> BTreeSet<String> {
    targets
        .targets()
        .filter(|t| t.state() == mtui_types::TargetState::Enabled)
        .filter(|t| {
            let h = t.hostname();
            hosts.contains(h) && !probe_dead.contains(h) && !left_out.contains(h)
        })
        .filter(|t| {
            t.packages().iter().any(|p| {
                p.required().is_some() && matches!(p.current_check(), VersionCheck::NotChecked)
            })
        })
        .map(|t| t.hostname().to_owned())
        .collect()
}

/// Parses the downgrader `list_command` output into a `name -> highest version`
/// map, selecting the highest version per package by RPM version ordering.
///
/// The split on `" = "` is a contract with the downgrade template, whose
/// accepted-status notes print to this same stream — see
/// [`crate::update_workflow::actions::downgrade`] § "The notes share a stream
/// with the parser". `pub(crate)` so the test pinning that coupling can put the
/// real script's output through the real parser.
pub(crate) fn parse_downgrade_versions(output: &str) -> HashMap<String, String> {
    use mtui_types::rpmver::RPMVersion;

    let mut release: HashMap<String, Vec<String>> = HashMap::new();
    for line in output.lines() {
        if let Some((name, version)) = line.split_once(" = ") {
            release
                .entry(name.to_owned())
                .or_default()
                .push(version.to_owned());
        }
    }

    let mut out = HashMap::new();
    for (name, vers) in release {
        // Highest version wins, parsed once each; an unparsable one (`None`)
        // ranks below any valid one, and the first of equals is kept.
        let highest = vers
            .into_iter()
            .map(|v| (RPMVersion::parse(&v).ok(), v))
            .reduce(|best, next| if next.0 > best.0 { next } else { best });
        if let Some((_, highest)) = highest {
            out.insert(name, highest);
        }
    }
    out
}

/// Runs the full update: prepare, patch, check, reboot, and repo cleanup.
///
/// `packages` is the report's package list; `maintenance_id`/`review_id` build
/// the `$repa` selector. `id` is the RRID recorded in the remote history line
/// once a command has dispatched (`None` for a direct call with no report).
/// `options.noprepare` skips the initial prepare; `options.newpackage` runs a
/// testing prepare after the update. Unless `options.allow_removal`, both
/// prepares run the removal guard: a host the initial one refuses is excluded
/// from the patch (see [`UpdateFailure::Excluded`]), one the newpackage one
/// refuses is a warning. A cancel collected after a host failure is reported as
/// that failure. `diagnostics` collects the update check's
/// recognised-but-non-fatal output sections for the command layer.
///
/// A run that excluded hosts but patched the rest fails with
/// [`UpdateFailure::Excluded`] or [`UpdateFailure::RepoAdd`], whose error lists
/// the patched hosts in [`UpdateError::completed`]. So do the failures that roll
/// nothing back ([`UpdateFailure::NotRun`], [`UpdateFailure::ProbeFailed`],
/// [`UpdateFailure::Reboot`]): the hosts it completed on are finished by the
/// same [`finish_update`] step as a successful run's, leaving the test
/// repositories on the hosts it did not. A failure that rolls back carries the
/// hosts its rollback reaches as its [`RollbackScope`].
// Grouping these into a struct would only obscure the call site.
#[allow(clippy::too_many_arguments)]
pub async fn perform_update(
    targets: &mut HostsGroup,
    report: &dyn SetRepo,
    packages: &[String],
    maintenance_id: &str,
    review_id: &str,
    id: Option<&str>,
    options: UpdateOptions,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<(), UpdateFailure> {
    let UpdateOptions {
        noprepare,
        allow_removal,
        ..
    } = options;
    let registry = WorkflowRegistry::default();

    // Entry gate: nothing has run yet, so a cancel here is a clean no-op.
    if targets.cancel_requested() {
        return Err(UpdateFailure::Cancelled(UpdateError::cancelled(
            "cancelled before the update started",
        )));
    }

    // The updater finds no patch on a host the add does not reach and exits 0,
    // which the check would pass as a no-op update. Known without I/O, so such a
    // host is left out before anything runs.
    let mut excluded = repo_unreached(targets, report, |_| true, "it was excluded from the update");
    let unreached: BTreeSet<String> = excluded.iter().filter_map(|e| e.host.clone()).collect();
    for e in &excluded {
        diagnostics.push(Diagnostic::degradation(e.to_string()));
    }
    if !unreached.is_empty() {
        warn!(
            hosts = %join_hosts(&unreached),
            "the update's repositories do not reach these hosts; excluding them from the update"
        );
        if targets
            .targets()
            .filter(|t| t.state() == mtui_types::TargetState::Enabled)
            .all(|t| unreached.contains(t.hostname()))
        {
            return aggregate_failures("update", excluded).map_err(UpdateFailure::Excluded);
        }
    }
    // `None` (the whole group) unless a host is left out, so the prepare keeps
    // its group-wide lock in the common case.
    let reached: Option<BTreeSet<String>> = (!unreached.is_empty()).then(|| {
        targets
            .names()
            .into_iter()
            .filter(|host| !unreached.contains(host))
            .collect()
    });

    let mut left_out: BTreeMap<String, LeftOut> = BTreeMap::new();
    if !noprepare {
        // Default flags (remove-repo prepare). A prepare that could not run
        // aborts; one that ran and reported a host failure only warns (see
        // `PrepareFailure`).
        match perform_prepare_classified(
            targets,
            report,
            reached.as_ref(),
            id,
            packages,
            false,
            false,
            false,
            allow_removal,
            diagnostics,
        )
        .await
        {
            Ok(()) => {}
            Err(PrepareFailure::DidNotRun(e)) => return Err(UpdateFailure::Prepare(e)),
            Err(PrepareFailure::Cancelled(e)) => {
                return Err(outranked_cancel(excluded, e, UpdateFailure::Excluded));
            }
            Err(PrepareFailure::HostReported {
                failures,
                left_out: prepare_left_out,
                ..
            }) => {
                // A refused host's reason is given once, by its diagnostic below.
                let others: Vec<UpdateError> = failures
                    .into_iter()
                    .filter(|e| {
                        !e.host.as_ref().is_some_and(|h| {
                            matches!(prepare_left_out.get(h), Some(LeftOut::Refused(_)))
                        })
                    })
                    .collect();
                if let Err(error) = aggregate_failures("prepare", others) {
                    warn!(error = %error, "prepare before update reported a host failure; continuing");
                    diagnostics.push(Diagnostic::degradation(format!(
                        "prepare before update reported a host failure ({error}); continuing"
                    )));
                }
                left_out = prepare_left_out;
            }
        }
    }

    // A left-out host has no package baseline, so it is dropped from the fan-out
    // below and named in the verdict rather than covered by the group's success.
    for (host, why) in &left_out {
        let e = match why {
            LeftOut::Uncomposed(products) => {
                let e = UpdateError::new(
                    format!(
                        "this host's products ({products}) compose none of the update's \
                         packages; it was excluded from the update"
                    ),
                    host.clone(),
                );
                // Pushed here so it reaches an MCP caller on both the success
                // and failure paths, not only via the final `Excluded` return.
                diagnostics.push(Diagnostic::degradation(e.to_string()));
                e
            }
            LeftOut::Refused(reason) => {
                // Pushed now: a lock, updater or patch failure ends the update
                // without `excluded`, so the verdict alone would drop it.
                diagnostics.push(Diagnostic::degradation(format!(
                    "{host}: its prepare was refused: {reason}; it was excluded from the update"
                )));
                UpdateError::new(
                    "its prepare was refused by the removal guard (reason above); it was \
                     excluded from the update",
                    host.clone(),
                )
            }
        };
        excluded.push(e);
    }

    // A cancel during the prepare stops before any lock or repository add.
    if !noprepare && targets.cancel_requested() {
        let cancel = UpdateError::cancelled(
            "cancelled during the prepare, before the update's repositories were added; \
             nothing was patched (any package the prepare installed is in `list_history`)",
        );
        return Err(outranked_cancel(excluded, cancel, UpdateFailure::Excluded));
    }

    if !left_out.is_empty()
        && targets
            .targets()
            .filter(|t| t.state() == mtui_types::TargetState::Enabled)
            .all(|t| left_out.contains_key(t.hostname()) || unreached.contains(t.hostname()))
    {
        // Nothing left to patch, and nothing locked or added yet. `excluded` is
        // non-empty here, so this is always the `Err` arm.
        return aggregate_failures("update", excluded).map_err(UpdateFailure::Excluded);
    }

    // The set the rest of the flow operates on, fixed once rather than filtered
    // at each fan-out: `update_lock` fails closed on *any* member, so a refused
    // host's contended lock would abort the update for its peers; the repo
    // fan-out would reconfigure an excluded host; `build_update_maps` would turn
    // its missing updater into the group's `MissingUpdater`; and `package_check`
    // would judge a host that drew no patch. Filtering later is too late.
    let mut eligible: BTreeSet<String> = targets
        .names()
        .into_iter()
        .filter(|host| !left_out.contains_key(host) && !unreached.contains(host))
        .collect();

    // Resolve the updater before any fan-out: a host with no updater doer
    // aborts here, with no query I/O, no lock taken and no repo added.
    let missing = missing_updaters(targets, &registry, &eligible);
    if !missing.is_empty() {
        let labels: Vec<&str> = missing.iter().map(|(_, label)| label.as_str()).collect();
        let reason = format!("missing updater: {}", labels.join("; "));
        return Err(UpdateFailure::MissingUpdater(UpdateError::new(
            reason,
            // First offender; the full set is in `reason`.
            missing[0].0.clone(),
        )));
    }

    targets.package_check(false, Some(&eligible)).await;

    if let Err(e) = lock_step(targets, Some(&eligible), diagnostics).await {
        let reason = if noprepare {
            e.to_string()
        } else {
            format!(
                "{e}; any packages installed by the prepare that ran first are left in place \
                 (see `list_history`)"
            )
        };
        return Err(UpdateFailure::LockFailed(UpdateError::reason_only(reason)));
    }

    targets
        .fanout_set_repo(RepoOp::Add, report, Some(&eligible))
        .await;

    // A repo absent after the add means the patch below would find nothing and
    // exit 0. Read each host's aggregated verdict, not the trailing `zypper ref`
    // exit code, which cannot see an earlier masked `ar`/`rr`.
    let mut repo_add_seen = false;
    let (stale, blocking) = repo_verdicts(targets, &eligible);
    note_stale_metadata(RepoOp::Add, &stale, diagnostics);
    if !blocking.is_empty() {
        repo_add_seen = true;
        let failed: BTreeSet<String> = blocking.keys().cloned().collect();
        warn!(
            hosts = %join_hosts(&failed),
            "test update repository failed to register or refresh; excluding from the patch"
        );
        // Undo the partial add and release the lock while still scoped to these
        // hosts: `eligible` shrinks next, and these hosts would strand a lock.
        targets
            .fanout_set_repo(RepoOp::Remove, report, Some(&failed))
            .await;
        // A successful undo refresh already made a snapshot off the booted one the default.
        let (_, undo_failed) = repo_verdicts(targets, &failed);
        let staged: Vec<String> = undo_failed
            .keys()
            .filter(|h| is_transactional(targets, h))
            .cloned()
            .collect();
        let reset = reset_default_snapshot(targets, &staged).await;
        unlock_step(targets, "update", Some(&failed), diagnostics).await;
        let blocking: Vec<UpdateError> = blocking
            .into_iter()
            .map(|(host, err)| {
                let mut reason = err.to_string();
                if let Some(undo) = undo_failed.get(&host) {
                    let clause = reset.get(&host).map(|o| o.clause()).unwrap_or_default();
                    reason.push_str(&format!("; undoing the add failed too ({undo}){clause}"));
                    for left in repos_left_clauses(targets, std::slice::from_ref(&host)) {
                        reason.push_str("; ");
                        reason.push_str(&left);
                    }
                }
                UpdateError::new(reason, host)
            })
            .collect();
        for e in &blocking {
            diagnostics.push(Diagnostic::degradation(e.to_string()));
        }
        eligible.retain(|h| !failed.contains(h));
        excluded.extend(blocking);
        if eligible.is_empty() {
            // Nothing left to patch; the repos just added are removed and
            // every lock released, so there is nothing left to unwind.
            return aggregate_failures("update", excluded).map_err(UpdateFailure::RepoAdd);
        }
    }

    let repa = repa_for(maintenance_id, review_id);
    let joined = quote_args(packages);
    let (commands, reboot) = match build_update_maps(targets, &registry, &repa, &joined, &eligible)
    {
        Ok(maps) => maps,
        Err(e) => {
            // Remove the repo we just added and abort.
            abandon_add(targets, &eligible, report, diagnostics).await;
            return Err(UpdateFailure::MissingUpdater(e));
        }
    };

    // Last checkpoint before the point of no return: past this line a cancel
    // could leave a half-applied transaction, so cancellation is NOT checked
    // again inside or after the run phase.
    if targets.cancel_requested() {
        tracing::info!("cancelled: stopping before the update command was dispatched");
        abandon_add(targets, &eligible, report, diagnostics).await;
        // A completed prepare's packages stay, though the repo add is undone.
        let cancel = UpdateError::cancelled(if noprepare {
            "cancelled before the update command was dispatched".to_owned()
        } else {
            "cancelled before the update command was dispatched; any packages \
             installed by the prepare that ran first are left in place \
             (see `list_history`)"
                .to_owned()
        });
        let wrap: fn(UpdateError) -> UpdateFailure = if repo_add_seen {
            UpdateFailure::RepoAdd
        } else {
            UpdateFailure::Excluded
        };
        return Err(outranked_cancel(excluded, cancel, wrap));
    }

    // Two-phase: run + check + reboot under the lock (unlock always), then repo
    // cleanup only on the hosts it completed on.
    let update_result = update_run_phase(
        targets,
        &registry,
        &eligible,
        commands,
        reboot,
        diagnostics,
        id,
        packages,
    )
    .await;

    if let Err(e) = update_result {
        let completed: BTreeSet<String> = e.error().completed().iter().cloned().collect();
        let unfinished: Vec<String> = eligible
            .iter()
            .filter(|h| !completed.contains(*h) && is_enabled(targets, h))
            .cloned()
            .collect();
        // The rollback's hosts are named once it has run.
        let untouched: Vec<String> = unfinished
            .iter()
            .filter(|h| e.rollback().is_none_or(|scope| !scope.hosts().contains(*h)))
            .cloned()
            .collect();
        let mut message = if let Some(scope) = e.rollback() {
            let (rolled, kept): (Vec<String>, Vec<String>) = unfinished
                .iter()
                .cloned()
                .partition(|h| scope.hosts().contains(h));
            if kept.is_empty() {
                format!(
                    "update did not complete on {}; rolling it back",
                    unfinished.join(", ")
                )
            } else {
                // Nothing has run on them since the patch, so `lastexit` is still
                // the patch's.
                let (unknown, unpatched): (Vec<String>, Vec<String>) =
                    kept.iter().cloned().partition(|h| {
                        targets.get(h).and_then(mtui_hosts::Target::lastexit) == Some(-1)
                    });
                let mut message = format!(
                    "update did not complete on {}; rolling it back on {}",
                    unfinished.join(", "),
                    rolled.join(", ")
                );
                if !unpatched.is_empty() {
                    message.push_str(&format!(
                        "; not on {}, which could not work out what to patch",
                        unpatched.join(", ")
                    ));
                }
                if !unknown.is_empty() {
                    message.push_str(&format!(
                        "; not on {}, whose patch result is unknown",
                        unknown.join(", ")
                    ));
                }
                message
            }
        } else {
            format!("update did not complete on {}", unfinished.join(", "))
        };
        for clause in repos_left_clauses(targets, &untouched) {
            message.push_str("; ");
            message.push_str(&clause);
        }
        warn!("{message}");
        // Ahead of the finishing steps' own diagnostics, under the verdict line.
        diagnostics.push(Diagnostic::degradation(message));
        if !completed.is_empty() {
            finish_update(
                targets,
                &completed,
                report,
                id,
                packages,
                options,
                diagnostics,
            )
            .await;
        }
        return Err(e);
    }

    finish_update(
        targets,
        &eligible,
        report,
        id,
        packages,
        options,
        diagnostics,
    )
    .await;
    // A repo-add failure outranks the other exclusions in the label; every
    // kind of message survives in `excluded`'s joined detail either way.
    let wrap: fn(UpdateError) -> UpdateFailure = if repo_add_seen {
        UpdateFailure::RepoAdd
    } else {
        UpdateFailure::Excluded
    };
    // Every enabled host still eligible here was patched and passed its checks;
    // a disabled one ran nothing, yet its empty exit-0 snapshot passes them.
    let completed = completed_hosts(targets, &eligible, &[]);
    aggregate_failures("update", excluded).map_err(|e| wrap(e.with_completed(completed)))
}

/// The verdict of an update stopped by `cancel`: every host failure collected
/// before it outranks it, wrapped by `wrap`, with the cancel appended to the
/// summary; with none, the cancel itself.
fn outranked_cancel(
    mut excluded: Vec<UpdateError>,
    cancel: UpdateError,
    wrap: fn(UpdateError) -> UpdateFailure,
) -> UpdateFailure {
    if excluded.is_empty() {
        return UpdateFailure::Cancelled(cancel);
    }
    excluded.push(cancel.clone());
    match aggregate_failures("update", excluded) {
        Err(e) => wrap(e),
        Ok(()) => UpdateFailure::Cancelled(cancel),
    }
}

/// The steps that follow a passed patch on `hosts`: the `--newpackage` testing
/// prepare, the post-update package check, and the test repository cleanup.
async fn finish_update(
    targets: &mut HostsGroup,
    hosts: &BTreeSet<String>,
    report: &dyn SetRepo,
    id: Option<&str>,
    packages: &[String],
    options: UpdateOptions,
    diagnostics: &mut Vec<Diagnostic>,
) {
    // Scoped to `hosts`: this *adds* the test repo and `remove_test_repos` only
    // removes it from `hosts`, so a group-wide add would strand it on an
    // excluded host.
    let mut unbooted_add = BTreeSet::new();
    if options.newpackage {
        // With the locks named so far, which this prepare may release.
        let (mut own, rest): (Vec<_>, Vec<_>) = std::mem::take(diagnostics)
            .into_iter()
            .partition(|d| d.stranded_lock.is_some());
        *diagnostics = rest;
        let result = flatten_prepare_failure(
            perform_prepare_classified(
                targets,
                report,
                Some(hosts),
                id,
                packages,
                false,
                true,
                false,
                options.allow_removal,
                &mut own,
            )
            .await,
        );
        // The initial prepare already named the hosts it could not check.
        for d in own {
            if !diagnostics.contains(&d) {
                diagnostics.push(d);
            }
        }
        if let Err(e) = result {
            warn!(error = %e, "newpackage prepare after update failed");
            // A host it completed on has rebooted into its snapshot.
            unbooted_add = hosts
                .iter()
                .filter(|h| !e.completed().contains(h) && is_transactional(targets, h))
                .cloned()
                .collect();
            diagnostics.push(Diagnostic::degradation(format!(
                "newpackage prepare after update failed ({e}); the update stands, the newpackage \
                 step did not happen"
            )));
        }
    }

    targets.package_check(true, Some(hosts)).await;
    diagnostics.extend(
        version_findings(targets, hosts, report.composition())
            .into_iter()
            .map(Diagnostic::degradation),
    );

    remove_test_repos(targets, hosts, &unbooted_add, report, diagnostics).await;
}

/// How many packages one host's [`version_findings`] names before summarising.
const VERSION_FINDINGS_PER_HOST: usize = 10;

/// How a tracked package's checks around the patch show it did not end at the
/// update's version. The after-state decides the class; the before-state is
/// context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VersionFinding {
    /// The query before the patch did not answer; the one after it did.
    BeforeUnanswered,
    /// The query after the patch did not answer.
    AfterUnanswered,
    /// Installed before the patch, not after it.
    Removed,
    /// At the same version before and after the patch.
    Unchanged,
    /// At a lower version after the patch than before it.
    WentDown,
    /// Raised by the patch, still below the update's version.
    BelowUpdate,
    /// Raised by the patch above the update's version.
    AboveUpdate,
}

impl VersionFinding {
    /// The finding for one package, or `None` when it ended at the update's
    /// version, was not installed before the patch, or rose while the update's
    /// version is unknown.
    fn classify(
        before: &VersionCheck,
        after: &VersionCheck,
        required: Option<&RPMVersion>,
    ) -> Option<Self> {
        match (before, after) {
            (_, VersionCheck::NotChecked) => Some(Self::AfterUnanswered),
            (VersionCheck::NotChecked, _) => Some(Self::BeforeUnanswered),
            (VersionCheck::NotInstalled, _) => None,
            (VersionCheck::Installed(_), VersionCheck::NotInstalled) => Some(Self::Removed),
            (VersionCheck::Installed(b), VersionCheck::Installed(a)) => match a.cmp(b) {
                Ordering::Equal => Some(Self::Unchanged),
                Ordering::Less => Some(Self::WentDown),
                Ordering::Greater => match required.map(|r| a.cmp(r)) {
                    Some(Ordering::Less) => Some(Self::BelowUpdate),
                    Some(Ordering::Greater) => Some(Self::AboveUpdate),
                    Some(Ordering::Equal) | None => None,
                },
            },
        }
    }
}

/// One package's [`VersionFinding`] on one host, with the versions it was
/// judged from, rendered as a degradation line.
#[derive(Debug)]
struct PackageFinding<'a> {
    host: &'a str,
    package: &'a str,
    finding: VersionFinding,
    before: &'a VersionCheck,
    after: &'a VersionCheck,
    required: Option<&'a RPMVersion>,
}

impl std::fmt::Display for PackageFinding<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let what = match self.finding {
            VersionFinding::BeforeUnanswered => {
                "could not be judged: the version query before the patch did not answer"
            }
            VersionFinding::AfterUnanswered => {
                "could not be judged: the version query after the patch did not answer"
            }
            VersionFinding::Removed => "is no longer installed after the patch",
            VersionFinding::Unchanged => match (self.before.version(), self.required) {
                (Some(b), Some(r)) if b == r => {
                    "was already at the update's version before the patch, which did not change it"
                }
                (Some(b), Some(r)) if b > r => {
                    "was already above the update's version before the patch, which did not \
                     change it"
                }
                (_, Some(_)) => "was not updated by the patch",
                (_, None) => "was not changed by the patch",
            },
            VersionFinding::WentDown => "went down with the patch",
            VersionFinding::BelowUpdate => "rose with the patch, but not to the update's version",
            VersionFinding::AboveUpdate => {
                "rose with the patch above the update's version; the update's own build is not \
                 what is installed"
            }
        };
        let shown = |check: &VersionCheck| match check {
            VersionCheck::Installed(v) => v.shown(),
            VersionCheck::NotInstalled => "not installed".to_owned(),
            VersionCheck::NotChecked => "unknown".to_owned(),
        };
        let required = self
            .required
            .map_or_else(|| "could not be read".to_owned(), RPMVersion::shown);
        write!(
            f,
            "{}: {} {what} (before the patch: {}; after it: {}; the update's version: {required})",
            self.host,
            self.package,
            shown(self.before),
            shown(self.after),
        )
    }
}

/// The degradation lines for the tracked packages of each enabled host in
/// `hosts` that did not end at the update's version, at most
/// [`VERSION_FINDINGS_PER_HOST`] per host and then one line for the rest.
///
/// A package the update's `composition` does not compose for the host's
/// products is not judged; a composition that names none of them composes
/// everything, as for the prepare.
fn version_findings(
    targets: &HostsGroup,
    hosts: &BTreeSet<String>,
    composition: Option<&HashMap<SystemProduct, BTreeSet<String>>>,
) -> Vec<String> {
    let mut findings = Vec::new();
    for target in targets
        .targets()
        .filter(|t| hosts.contains(t.hostname()) && t.state() == TargetState::Enabled)
    {
        let products = target.system().flatten();
        let composed: Option<BTreeSet<&String>> = composition.and_then(|c| {
            let sets: Vec<&BTreeSet<String>> = products.iter().filter_map(|p| c.get(p)).collect();
            (!sets.is_empty()).then(|| sets.into_iter().flatten().collect())
        });
        let mut lines: Vec<String> = target
            .packages()
            .iter()
            .filter(|pkg| composed.as_ref().is_none_or(|c| c.contains(&pkg.name)))
            .filter_map(|pkg| {
                let finding = VersionFinding::classify(
                    pkg.before_check(),
                    pkg.after_check(),
                    pkg.required(),
                )?;
                Some(
                    PackageFinding {
                        host: target.hostname(),
                        package: &pkg.name,
                        finding,
                        before: pkg.before_check(),
                        after: pkg.after_check(),
                        required: pkg.required(),
                    }
                    .to_string(),
                )
            })
            .collect();
        let more = lines.len().saturating_sub(VERSION_FINDINGS_PER_HOST);
        lines.truncate(VERSION_FINDINGS_PER_HOST);
        findings.extend(lines);
        if more > 0 {
            let plural = if more == 1 { "" } else { "s" };
            findings.push(format!(
                "{}: {more} more tracked package{plural} with a version finding, not listed here \
                 (see `list_packages`)",
                target.hostname()
            ));
        }
    }
    findings
}

/// Removes the test update repositories from the hosts an update completed on.
///
/// Scoped to `hosts`: every eligible host of a successful run, or the hosts a
/// partial run completed on, which keeps the repos on the others. A host it
/// excluded never received one, and locking it here would let its contention
/// strand the repos on every peer.
///
/// `unbooted_add` names the transactional hosts where a snapshot staged by a
/// repository add may still be the default.
///
/// Best-effort: a lock failure does not fail a successful update, so it warns.
/// Each way this can degrade (lock failure, a failed removal, a failed refresh
/// after it, a failed unlock) also pushes a [`Diagnostic`] onto `diagnostics`, because
/// `tracing` does not reach an MCP caller's tool result.
async fn remove_test_repos(
    targets: &mut HostsGroup,
    hosts: &BTreeSet<String>,
    unbooted_add: &BTreeSet<String>,
    report: &dyn SetRepo,
    diagnostics: &mut Vec<Diagnostic>,
) {
    if let Err(e) = lock_step(targets, Some(hosts), diagnostics).await {
        let hosts: Vec<String> = hosts.iter().cloned().collect();
        let clauses = repos_left_clauses(targets, &hosts);
        let left = if clauses.is_empty() {
            "no host is recorded as still carrying them".to_owned()
        } else {
            clauses.join("; ")
        };
        warn!(
            error = %e,
            "could not lock hosts to remove the test update repositories; {left}"
        );
        diagnostics.push(Diagnostic::degradation(format!(
            "could not lock hosts to remove the test update repositories ({e}); {left}"
        )));
        return;
    }
    targets
        .fanout_set_repo(RepoOp::Remove, report, Some(hosts))
        .await;
    // The removal may still have failed on a host. Reads `Target::last_repo`,
    // not `host_command_failures`, which misses a failed `rr` masked by a
    // successful trailing `ref`.
    // `Refresh` is recorded only when the `rr` before it succeeded.
    let (stale, failures): (BTreeMap<_, _>, BTreeMap<_, _>) = repo_failures(targets, hosts)
        .into_iter()
        .partition(|(_, err)| matches!(err, RepoFailure::Refresh { .. }));
    for host in stale.keys() {
        let mut what = stale_metadata(RepoOp::Remove, host);
        if unbooted_add.contains(host) {
            what.push_str(
                ", and a snapshot staged earlier could still have the repositories and become \
                 active at the next reboot (rerun `set_repo --remove` once the refresh works)",
            );
        }
        push_degradation_once(what, diagnostics);
    }
    if !failures.is_empty() {
        let failed: Vec<String> = failures.into_keys().collect();
        warn!(
            hosts = %failed.join(", "),
            "failed to remove the test update repo on one or more hosts; \
             remove it manually with `set_repo --remove`"
        );
        diagnostics.push(Diagnostic::degradation(format!(
            "failed to remove the test update repo on {}; remove it manually with \
             `set_repo --remove`",
            failed.join(", ")
        )));
    }

    unlock_step(targets, "update", Some(hosts), diagnostics).await;
}

/// Records on each dispatched host what its update script's repository
/// cleanup reported, before a reboot replaces the script's snapshot.
///
/// A probe failure exits before the cleanup, so it leaves the record alone;
/// no marker (a timeout, a lost session, no output) is unknown.
fn note_inline_cleanup(targets: &mut HostsGroup, dispatched: &BTreeSet<String>) {
    for target in targets.targets_mut() {
        if !dispatched.contains(target.hostname())
            || target.state() != mtui_types::TargetState::Enabled
            || !target
                .workflow_key()
                .is_some_and(|(release, transactional)| removes_repos(&release, transactional))
        {
            continue;
        }
        if probe_marked(target.lastout(), target.lasterr()) {
            continue;
        }
        let report = match inline_cleanup(target.lastout()) {
            // A removal from the running /etc may not reach the snapshot the
            // patch staged, which the next boot activates.
            CleanupReport::Removed if target.transactional() => CleanupReport::Unknown,
            report => report,
        };
        target.note_inline_repo_cleanup(report);
    }
}

/// The clauses naming which of `hosts` may still carry the test update
/// repositories, read from each host's record as the teardown warning reads it.
fn repos_left_clauses(targets: &HostsGroup, hosts: &[String]) -> Vec<String> {
    let with = |state: TestRepos| -> Vec<&str> {
        hosts
            .iter()
            .filter(|h| {
                targets
                    .get(h)
                    .is_some_and(|t| t.leftovers().test_repos == state)
            })
            .map(String::as_str)
            .collect()
    };
    let mut clauses = Vec::new();
    let configured = with(TestRepos::Configured);
    if !configured.is_empty() {
        clauses.push(format!(
            "the test update repositories are still configured on {} (remove later with \
             `set_repo --remove`)",
            configured.join(", ")
        ));
    }
    let unknown = with(TestRepos::Unknown);
    if !unknown.is_empty() {
        clauses.push(format!(
            "the test update repositories may still be configured on {} ({}; remove later \
             with `set_repo --remove`)",
            unknown.join(", "),
            TestRepos::UNREPORTED
        ));
    }
    clauses
}

/// This machine's clock, in seconds since the Unix epoch; `None` when it
/// reads before it, so no host is stamped with a false time.
fn epoch_secs() -> Option<u64> {
    epoch_secs_at(std::time::SystemTime::now())
}

/// `t` in seconds since the Unix epoch; `None` before it.
fn epoch_secs_at(t: std::time::SystemTime) -> Option<u64> {
    t.duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
}

/// Runs the update commands, checks the hosts they reached (collecting
/// failures), reboots on success, and **always** unlocks.
///
/// `commands` and `reboot` are the whole scope: a host the caller excluded is
/// absent from both and is neither judged, rebooted, nor counted a success.
/// `locked` is the set the caller locked, which the final unlock must match
/// exactly.
///
/// Returns `Ok(())` when every check passed and every transactional host's
/// reboot took effect — reconnecting is not sufficient, since a host can answer
/// without ever having gone down.
///
/// Otherwise `Err` with the aggregated failure. A failed host is never
/// rebooted. A check failure rolls back the patched hosts it can repair and
/// **suppresses the reboot entirely**; any other failure still reboots the
/// transactional peers whose patch passed and names each one whose reboot then
/// failed. Beside a probe failure a reboot that did not take rolls back, as on
/// success; beside a host whose patch result is unknown (`-1`) it does not. The
/// [`UpdateFailure`] variant routes the caller's rollback and its
/// [`RollbackScope`] bounds it; a single failure is returned verbatim, more
/// than one is summarised into `"update failed on {hosts} ({detail})"`.
#[allow(clippy::too_many_arguments)]
async fn update_run_phase(
    targets: &mut HostsGroup,
    registry: &WorkflowRegistry,
    locked: &BTreeSet<String>,
    commands: BTreeMap<String, String>,
    reboot: BTreeMap<String, String>,
    diagnostics: &mut Vec<Diagnostic>,
    id: Option<&str>,
    packages: &[String],
) -> Result<(), UpdateFailure> {
    // Scoped to this fan-out's own map, as `note_dispatch`/`note_check` scope
    // `prepare_body`'s: an absent host's last snapshot is another phase's.
    let dispatched: BTreeSet<String> = commands.keys().cloned().collect();
    let starts = targets.log_ends(&dispatched);
    let sent = epoch_secs();
    let earlier = applied_on(targets, &dispatched);
    let row = history::op_fields(history::UPDATE, id, packages);
    let dispatch = targets.cancel_token();
    let unsent = targets
        .run_recorded(commands, |t| {
            t.note_update_applied(id, packages, mtui_hosts::Applied::Partly);
            t.note_build_staged();
            t.note_unwritten_row(dispatch.clone(), row.clone());
        })
        .await;
    note_inline_cleanup(targets, &dispatched);

    // Before the reboot: a host that never comes back cannot be written to
    // afterwards, and its state is what an operator most needs to reconstruct.
    let reached: BTreeSet<String> = dispatched.difference(&unsent).cloned().collect();
    add_op_history_for(targets, &reached, "update", id, packages).await;

    let mut failures = run_checks_where(targets, registry, Role::Update, diagnostics, |h| {
        dispatched.contains(h)
    });
    let failed_hosts: std::collections::HashSet<String> =
        failures.iter().filter_map(|e| e.host.clone()).collect();
    note_applied(targets, earlier, &failures, id, packages);
    let ok_hosts: Vec<String> = targets
        .names()
        .into_iter()
        .filter(|hn| dispatched.contains(hn) && !failed_hosts.contains(hn))
        .collect();
    if !ok_hosts.is_empty() {
        info!(hosts = %ok_hosts.join(", "), "update succeeded on");
    }
    for e in &failures {
        error!(error = %e, "update failed");
    }
    // `-1` and a probe failure both veto the rollback (see
    // `UpdateFailure::NotRun` / `ProbeFailed`). The probe verdict is a typed
    // flag; control flow never reads a message's text.
    let repairable = |e: &UpdateError| {
        !e.probe_failed
            && e.host
                .as_deref()
                .and_then(|h| targets.get(h))
                .and_then(mtui_hosts::Target::lastexit)
                != Some(-1)
    };
    // A rollback reaches every patched host except one whose failure it cannot
    // repair.
    let rollback_hosts: BTreeSet<String> = dispatched
        .iter()
        .filter(|h| {
            !failures
                .iter()
                .any(|e| !repairable(e) && e.host.as_ref() == Some(*h))
        })
        .cloned()
        .collect();
    // The rollback question is one bit — can it repair *any* failed host? —
    // so a lost host beside a genuine check failure still rolls back, on
    // behalf of the repairable host. `run_checks_where` names every host.
    let repaired = failures
        .iter()
        .filter(|e| repairable(e))
        .find_map(|e| e.host.clone());
    // The hosts the patch ran on; a `-1` or probe-failed host is still on the
    // released build, as is a transactional one until its reboot.
    let patched_live: Vec<&String> = rollback_hosts
        .iter()
        .filter(|h| !is_transactional(targets, h))
        .collect();
    targets.mark_build(patched_live, Build::Update);
    if let Some(now) = sent {
        let patched = starts.iter().filter(|(h, _)| rollback_hosts.contains(*h));
        targets.mark_install(patched, now);
    }

    // A check failure keeps precedence: a transactional host whose patch failed
    // must not be rebooted into it.
    let result = if !failures.is_empty() {
        let check_failed = repaired.is_some();
        // Without a rollback the peers that passed are finished as on success;
        // a failed host may still hold the package-manager lock.
        let passed: BTreeMap<String, String> = if check_failed {
            BTreeMap::new()
        } else {
            reboot
                .into_iter()
                .filter(|(h, _)| !failed_hosts.contains(h))
                .collect()
        };
        let reboot_failures = reboot_into(targets, passed, Build::Update, diagnostics).await;
        let probe_failed = failures.iter().all(|e| e.probe_failed);
        // Beside a failed probe no host's patch result is unknown, so a reboot
        // that did not take rolls back as it would on success.
        let rollback = match repaired {
            Some(host) => Some(host),
            None if probe_failed => reboot_not_taken(&reboot_failures),
            None => None,
        }
        .map(|failed| RollbackScope::new(failed, rollback_hosts));
        failures.extend(reboot_failures.into_iter().map(reboot_error));
        let completed = if rollback.is_some() {
            Vec::new()
        } else {
            completed_hosts(targets, &dispatched, &failures)
        };
        aggregate_failures("update", failures).map_err(|e| {
            let e = e.with_completed(completed);
            match rollback {
                Some(scope) if check_failed => UpdateFailure::Check(e, scope),
                Some(scope) => UpdateFailure::RebootNotTaken(e, scope),
                None if probe_failed => UpdateFailure::ProbeFailed(e),
                None => UpdateFailure::NotRun(e),
            }
        })
    } else {
        let reboot_failures = reboot_into(targets, reboot, Build::Update, diagnostics).await;
        let rollback = reboot_not_taken(&reboot_failures)
            .map(|failed| RollbackScope::new(failed, rollback_hosts));
        let failures: Vec<UpdateError> = reboot_failures.into_iter().map(reboot_error).collect();
        // `RebootNotTaken` rolls back every host it patched, so no host is done.
        let completed = if rollback.is_some() {
            Vec::new()
        } else {
            completed_hosts(targets, &dispatched, &failures)
        };
        aggregate_failures("update", failures).map_err(|e| {
            let e = e.with_completed(completed);
            match rollback {
                Some(scope) => UpdateFailure::RebootNotTaken(e, scope),
                None => UpdateFailure::Reboot(e),
            }
        })
    };

    unlock_step(targets, "update", Some(locked), diagnostics).await;
    result
}

/// The update recorded on each enabled host in `dispatched`, and whether a
/// build was staged there, for [`note_applied`].
fn applied_on(
    targets: &HostsGroup,
    dispatched: &BTreeSet<String>,
) -> BTreeMap<String, (Option<mtui_hosts::AppliedUpdate>, bool)> {
    dispatched
        .iter()
        .filter(|h| is_enabled(targets, h))
        .filter_map(|h| {
            let t = targets.get(h)?;
            Some((h.clone(), (t.leftovers().applied, t.build_staged())))
        })
        .collect()
}

/// Settles the partly applied record a sent patch left on each host in
/// `earlier`: confirmed where the patch passed its check, kept where it failed
/// it, and back to the earlier record where the patch probe failed, so nothing
/// was patched or staged.
fn note_applied(
    targets: &mut HostsGroup,
    earlier: BTreeMap<String, (Option<mtui_hosts::AppliedUpdate>, bool)>,
    failures: &[UpdateError],
    id: Option<&str>,
    packages: &[String],
) {
    for (host, (applied, staged)) in earlier {
        let Some(t) = targets.get_mut(&host) else {
            continue;
        };
        match failures.iter().find(|e| e.host.as_ref() == Some(&host)) {
            Some(e) if e.probe_failed => {
                t.restore_update_applied(applied);
                t.restore_build_staged(staged);
            }
            Some(_) => {}
            None => t.note_update_applied(id, packages, mtui_hosts::Applied::Confirmed),
        }
    }
}

/// When `failures` are reboots that did not take on hosts still reachable,
/// which [`UpdateFailure::RebootNotTaken`] rolls back, the first such host, to
/// build that rollback's [`RollbackScope`] around.
///
/// Routes on *why* the reboot failed (see `Reboot` vs `RebootNotTaken`). `all`,
/// not `any`: with one host unreachable and one merely inert, a rollback cannot
/// reach the first and reverts the hosts that did everything right. Both are
/// still named in the error.
fn reboot_not_taken(failures: &[RebootFailure]) -> Option<String> {
    if failures.iter().all(|f| f.cause.host_still_reachable()) {
        failures.first().map(|f| f.host.clone())
    } else {
        None
    }
}

/// Whether `target` resolves to a doer for `role`: a known release plus a
/// registered command for its `(release, transactional)` key. Shared by
/// [`missing_updaters`], [`build_update_maps`] and [`describe_start_failure`]
/// so they agree on which hosts are unresolvable.
fn host_has_doer(registry: &WorkflowRegistry, role: Role, target: &mtui_hosts::Target) -> bool {
    target
        .workflow_key()
        .is_some_and(|(release, transactional)| {
            registry
                .action_commands(role, &release, transactional)
                .is_ok()
        })
}

/// Why `target` has no update-workflow command set, or `None` when it has
/// one. A product problem is named as such rather than as a key no table
/// serves. The action and check tables share one key set, so the update role
/// stands for all of them.
#[must_use]
pub fn missing_command_set(target: &mtui_hosts::Target) -> Option<CommandSetGap> {
    let system = target.system();
    if system.dangling_base {
        return Some(CommandSetGap::UnreadableBaseProduct);
    }
    let base = system.get_base();
    match system.get_release() {
        Err(_) => {
            return Some(CommandSetGap::UnrecognisedProduct {
                name: base.name.clone(),
                version: base.version.clone(),
            });
        }
        Ok(release) if release.is_empty() => {
            return Some(CommandSetGap::NoProductVersion {
                name: base.name.clone(),
            });
        }
        Ok(_) => {}
    }
    (!host_has_doer(&WorkflowRegistry::default(), Role::Update, target))
        .then(|| CommandSetGap::NoCommandSet(HostProductKey::of(target)))
}

/// Names of `eligible` hosts with no updater doer, for an early return before
/// the flow locks anything or touches repos. Each entry pairs the hostname (for
/// the error's `host` field) with its [`unresolved_host_label`].
fn missing_updaters(
    targets: &HostsGroup,
    registry: &WorkflowRegistry,
    eligible: &BTreeSet<String>,
) -> Vec<(String, String)> {
    targets
        .targets()
        .filter(|t| eligible.contains(t.hostname()))
        .filter(|t| !host_has_doer(registry, Role::Update, t))
        .map(|t| (t.hostname().to_owned(), unresolved_host_label(t)))
        .collect()
}

/// Builds the per-host updater command map (with `$repa` + `$packages`) and the
/// transactional reboot map, over the hosts in `eligible`. Returns `Err` with
/// the offending host's [`UpdateError`] if one of them is missing an updater.
///
/// A host outside `eligible` is not resolved at all: a `MissingUpdater` raised
/// on its behalf would abort the peers it was excluded to spare.
///
/// The early [`missing_updaters`] gate applies the same [`host_has_doer`] rule
/// and `render_command` cannot fail for this role, so the `Err` arms are
/// unreachable in production; they still name the host with its key.
fn build_update_maps(
    targets: &HostsGroup,
    registry: &WorkflowRegistry,
    repa: &str,
    packages: &str,
    eligible: &BTreeSet<String>,
) -> Result<UpdateMaps, UpdateError> {
    let mut commands = BTreeMap::new();
    let mut reboot = BTreeMap::new();
    for target in targets
        .targets()
        .filter(|t| eligible.contains(t.hostname()))
    {
        let unresolved = || {
            UpdateError::new(
                format!("missing updater: {}", unresolved_host_label(target)),
                target.hostname(),
            )
        };
        let (release, transactional) = target.workflow_key().ok_or_else(unresolved)?;
        let doer = registry
            .action_commands(Role::Update, &release, transactional)
            .map_err(|_| unresolved())?;
        let vars: HashMap<&str, &str> = [("repa", repa), ("packages", packages)]
            .into_iter()
            .collect();
        let command = doer.render_command(&vars).map_err(|e| {
            UpdateError::new(
                format!(
                    "updater command failed to render for {}: {e}",
                    unresolved_host_label(target)
                ),
                target.hostname(),
            )
        })?;
        commands.insert(target.hostname().to_owned(), command);
        if transactional && let Ok(Some(reboot_cmd)) = doer.render_reboot() {
            reboot.insert(target.hostname().to_owned(), reboot_cmd);
        }
    }
    Ok((commands, reboot))
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::BTreeSet;

    use mtui_config::options::Config;
    use mtui_hosts::{
        Applied, AppliedUpdate, Check, CheckArgs, CheckFailure, CleanupReport, Doer, HostsGroup,
        MockConnection, MockEvent, MockSftpOp, TARGET_LOCK_PATH, Target,
    };
    use mtui_types::enums::TargetState;
    use mtui_types::hostlog::CommandLog;
    use mtui_types::package::VersionCheck;
    use mtui_types::system::{System, SystemProduct};

    use super::*;
    use crate::reports::sl::SlReport;
    use crate::testreport::TestReport;

    // The flows with the removal guard off, under their unguarded signatures:
    // the tests below pin behaviour the guard leaves alone, and their mock
    // hosts answer no dry run. The guard's own tests call `super::` directly.
    async fn perform_install(
        targets: &mut HostsGroup,
        packages: &[String],
        diagnostics: &mut Vec<Diagnostic>,
    ) -> Result<(), UpdateError> {
        super::perform_install(targets, packages, true, diagnostics).await
    }

    async fn perform_uninstall(
        targets: &mut HostsGroup,
        packages: &[String],
        diagnostics: &mut Vec<Diagnostic>,
    ) -> Result<(), UpdateError> {
        super::perform_uninstall(targets, packages, true, diagnostics).await
    }

    async fn perform_prepare(
        targets: &mut HostsGroup,
        report: &dyn SetRepo,
        packages: &[String],
        force: bool,
        testing: bool,
        installed_only: bool,
        diagnostics: &mut Vec<Diagnostic>,
    ) -> Result<(), UpdateError> {
        super::perform_prepare(
            targets,
            report,
            None,
            packages,
            force,
            testing,
            installed_only,
            true,
            diagnostics,
        )
        .await
    }

    async fn perform_downgrade(
        targets: &mut HostsGroup,
        report: &dyn SetRepo,
        packages: &[String],
        id: Option<&str>,
        diagnostics: &mut Vec<Diagnostic>,
    ) -> Result<(), UpdateError> {
        super::perform_downgrade(targets, report, packages, id, true, diagnostics).await
    }

    /// A no-op [`SetRepo`] so the flow's repo fan-out is observable-but-inert in
    /// tests that only care about the run/check/reboot phases.
    struct NoopRepo;

    #[async_trait::async_trait]
    impl SetRepo for NoopRepo {
        async fn set_repo(&self, _target: &mut Target, _operation: RepoOp) {}
    }

    /// Builds an enabled SLES 15 target on a mock that returns `stdout` for
    /// every command, returning the shared command-recording handle.
    fn sles_target(hostname: &str, stdout: &str) -> (Target, MockConnection) {
        let conn =
            MockConnection::new(hostname).with_default(CommandLog::new("", stdout, "", 0, 0));
        let handle = conn.clone();
        let mut t = Target::with_connection(hostname, TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        (t, handle)
    }

    /// Asserts `host`'s mock took no operation lock: no lockfile on disk and
    /// not even an exclusive-create attempt in the SFTP log. The early aborts
    /// under test return before `update_lock`, so neither may exist — a
    /// lock-then-release would still leave its exclusive `Write` behind.
    /// (`POOL_LOCK_PATH` is the pool-claim lock, untouched by these flows.)
    fn assert_no_lock_taken(handle: &MockConnection, host: &str) {
        assert!(
            handle.file_contents(TARGET_LOCK_PATH).is_none(),
            "{host} took no lock"
        );
        // No SFTP traffic at all against the lockfile — not even the reads a
        // reconcile would issue — so the abort precedes any lock handling.
        assert!(
            !handle.sftp_ops().iter().any(|op| {
                use MockSftpOp::*;
                let path = match op {
                    Open(path)
                    | ReadCapped { path, .. }
                    | Write { path, .. }
                    | Remove(path)
                    | Mtime(path)
                    | Readlink(path)
                    | Put { remote: path, .. }
                    | PutBytes { remote: path, .. }
                    | Get { remote: path, .. }
                    | GetFolder { remote: path, .. }
                    | Listdir(path)
                    | Append(path) => path,
                };
                path.to_string_lossy() == TARGET_LOCK_PATH
            }),
            "{host} issued no lock-path SFTP: {:?}",
            handle.sftp_ops()
        );
    }

    // --- pure helpers ------------------------------------------------------

    #[test]
    fn unresolved_host_label_spells_a_versionless_product_without_a_trailing_space() {
        // A known product with an empty version must render as its name
        // alone, not `Name ` with a trailing space.
        let conn = MockConnection::new("h1").with_default(CommandLog::new("", "", "", 0, 0));
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SLES", "", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        assert_eq!(unresolved_host_label(&t), "h1 (SLES, non-transactional)");
    }

    #[test]
    fn unresolved_host_label_marks_an_empty_product_unrecognised() {
        // An empty product name takes the same "unrecognised product" branch
        // as "unknown".
        let conn = MockConnection::new("h1").with_default(CommandLog::new("", "", "", 0, 0));
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(SystemProduct::new("", "", "x86_64"), BTreeSet::new(), false),
            true,
        );
        assert_eq!(
            unresolved_host_label(&t),
            "h1 (unrecognised product, transactional)"
        );
    }

    /// A base product name and version as a hostile product file would give
    /// them, and how they must be shown: `gentoo h9: ok` and `1 2`.
    const HOSTILE_NAME: &str = "gentoo\nh9: ok\u{1b}[2J";
    const HOSTILE_VERSION: &str = "1\u{1b}]52;c;eA==\u{7}\r\n2";

    fn hostile_target(
        hostname: &str,
        transactional: bool,
        stdout: &str,
    ) -> (Target, MockConnection) {
        let conn =
            MockConnection::new(hostname).with_default(CommandLog::new("", stdout, "", 0, 0));
        let handle = conn.clone();
        let mut t = Target::with_connection(hostname, TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new(HOSTILE_NAME, HOSTILE_VERSION, "x86_64"),
                BTreeSet::new(),
                false,
            ),
            transactional,
        );
        (t, handle)
    }

    /// A SLES host whose version starts with an escape, so its release does.
    fn hostile_release_target(hostname: &str) -> Target {
        let (mut t, _handle) = sles_target(hostname, "");
        t.set_system(
            System::new(
                SystemProduct::new("SLES", HOSTILE_VERSION, "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        t
    }

    #[tokio::test]
    async fn install_and_uninstall_show_a_hostile_release_as_one_line() {
        let mut group = HostsGroup::new(vec![hostile_release_target("h1")], false);
        let err = perform_install(&mut group, &["pkg-a".to_owned()], &mut Vec::new())
            .await
            .unwrap_err();
        assert_eq!(
            err.reason,
            "Missing Installer for 1: no installer command for h1 (SLES 1 2, \
             non-transactional); no host was touched"
        );
        let err = perform_uninstall(&mut group, &["pkg-a".to_owned()], &mut Vec::new())
            .await
            .unwrap_err();
        assert_eq!(
            err.reason,
            "Missing Uninstaller for 1: no uninstaller command for h1 (SLES 1 2, \
             non-transactional); no host was touched"
        );
    }

    #[tokio::test]
    async fn a_missing_doer_logs_a_hostile_release_as_one_line() {
        let (doer, logs) = capture_logs(async {
            resolve_doer(
                &WorkflowRegistry::default(),
                Role::Prepare,
                "1\u{1b}",
                false,
            )
        })
        .await;
        assert!(doer.is_none());
        assert_eq!(
            logs,
            "missing doer role=Prepare release=1 transactional=false \
             error=Missing Preparer for 1"
        );
    }

    #[test]
    fn a_hostile_product_name_and_version_are_shown_as_one_line() {
        let key =
            || HostProductKey::new(HOSTILE_NAME, HOSTILE_VERSION, mtui_hosts::Transactional::No);
        assert_eq!(key().to_string(), "gentoo h9: ok 1 2, non-transactional");
        assert_eq!(
            HostProductKey::new(HOSTILE_NAME, "", mtui_hosts::Transactional::Yes).to_string(),
            "gentoo h9: ok, transactional"
        );
        assert_eq!(
            CommandSetGap::NoCommandSet(key()).to_string(),
            "no command set for gentoo h9: ok 1 2, non-transactional"
        );
        assert_eq!(
            CommandSetGap::UnrecognisedProduct {
                name: HOSTILE_NAME.to_owned(),
                version: HOSTILE_VERSION.to_owned(),
            }
            .to_string(),
            "unrecognised product gentoo h9: ok 1 2"
        );
        assert_eq!(
            CommandSetGap::NoProductVersion {
                name: HOSTILE_NAME.to_owned(),
            }
            .to_string(),
            "base product gentoo h9: ok has no version"
        );
    }

    /// Mutation caught: a lookup on the cleaned name, which would find `SLES`.
    #[test]
    fn the_workflow_lookup_uses_the_product_name_as_parsed() {
        let t = target_with_base(
            SystemProduct::new("SLES\u{1b}[2J", "15.5", "x86_64"),
            false,
            false,
        );
        let gap = missing_command_set(&t);
        assert_eq!(
            gap,
            Some(CommandSetGap::UnrecognisedProduct {
                name: "SLES\u{1b}[2J".to_owned(),
                version: "15.5".to_owned(),
            })
        );
        assert_eq!(gap.unwrap().to_string(), "unrecognised product SLES 15.5");
    }

    #[test]
    fn a_product_name_of_escapes_alone_is_no_product() {
        assert_eq!(
            HostProductKey::new("\u{1b}[2J", "15.5", mtui_hosts::Transactional::No).to_string(),
            "unrecognised product, non-transactional"
        );
        assert_eq!(
            CommandSetGap::UnrecognisedProduct {
                name: "\u{1b}[2J".to_owned(),
                version: "\u{1b}[2J".to_owned(),
            }
            .to_string(),
            "unrecognised product"
        );
    }

    #[test]
    fn an_overlong_product_name_and_version_are_cut() {
        let long = "SLES".repeat(30);
        let cut = format!("{}…[truncated]", "SLES".repeat(20));
        assert_eq!(
            HostProductKey::new(&long, &long, mtui_hosts::Transactional::No).to_string(),
            format!("{cut} {cut}, non-transactional")
        );
        assert_eq!(
            CommandSetGap::UnrecognisedProduct {
                name: long.clone(),
                version: long.clone(),
            }
            .to_string(),
            format!("unrecognised product {cut} {cut}")
        );
        assert_eq!(
            CommandSetGap::NoProductVersion { name: long.clone() }.to_string(),
            format!("base product {cut} has no version")
        );
        // Each field is cut on its own: the version and arch stay readable.
        let products: BTreeSet<SystemProduct> = [
            SystemProduct::new(&long, "15.5", "x86_64"),
            SystemProduct::new(&long, "15.5", "aarch64"),
        ]
        .into();
        assert_eq!(
            fmt_products(&products),
            format!("{cut}-15.5.aarch64, {cut}-15.5.x86_64")
        );
    }

    /// Mutation caught: a limit short enough to cut a real product name, or a
    /// filter that eats ordinary punctuation.
    #[test]
    fn an_ordinary_product_name_and_version_are_shown_unchanged() {
        let key = HostProductKey::new(
            "SLE-Module-Packagehub-Subpackages",
            "15-SP7",
            mtui_hosts::Transactional::Yes,
        );
        assert_eq!(
            key.to_string(),
            "SLE-Module-Packagehub-Subpackages 15-SP7, transactional"
        );
        assert_eq!(
            CommandSetGap::NoCommandSet(key).to_string(),
            "no command set for SLE-Module-Packagehub-Subpackages 15-SP7, transactional"
        );
        assert_eq!(
            CommandSetGap::UnrecognisedProduct {
                name: "SLE-Module-Packagehub-Subpackages".to_owned(),
                version: "15-SP7".to_owned(),
            }
            .to_string(),
            "unrecognised product SLE-Module-Packagehub-Subpackages 15-SP7"
        );
        assert_eq!(
            CommandSetGap::NoProductVersion {
                name: "SLE-Module-Packagehub-Subpackages".to_owned(),
            }
            .to_string(),
            "base product SLE-Module-Packagehub-Subpackages has no version"
        );
        let products: BTreeSet<SystemProduct> = [
            SystemProduct::new("SL-Micro", "6.1", "x86_64"),
            SystemProduct::new("sle-module-packagehub-subpackages", "15-SP7", "aarch64"),
        ]
        .into();
        assert_eq!(
            fmt_products(&products),
            "SL-Micro-6.1.x86_64, sle-module-packagehub-subpackages-15-SP7.aarch64"
        );
    }

    #[tokio::test]
    async fn perform_update_shows_a_hostile_product_as_one_line() {
        let (t, _) = hostile_target("h1", false, "");
        let mut group = HostsGroup::new(vec![t], false);
        let res = perform_update(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await;
        let err = match res {
            Err(UpdateFailure::MissingUpdater(e)) => e,
            other => panic!("expected MissingUpdater: {other:?}"),
        };
        assert_eq!(
            err.to_string(),
            "h1: missing updater: h1 (gentoo h9: ok 1 2, non-transactional)"
        );
    }

    /// A real report exposes its repositories, so the host is refused on them
    /// before any updater is looked up.
    #[tokio::test]
    async fn perform_update_shows_a_hostile_product_no_repository_matches_as_one_line() {
        let (t, _) = hostile_target("h1", false, "");
        let mut group = HostsGroup::new(vec![t], false);
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let mut diagnostics = Vec::new();
        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().allow_removal(),
            &mut diagnostics,
        )
        .await;
        let Err(UpdateFailure::Excluded(e)) = res else {
            panic!("expected Excluded: {res:?}");
        };
        assert_eq!(
            e.to_string(),
            "h1: no repository of this update matches the host's products \
             (gentoo h9: ok-1 2.x86_64); it was excluded from the update"
        );
        assert_eq!(
            diagnostics
                .iter()
                .map(|d| d.text.clone())
                .collect::<Vec<_>>(),
            vec![e.to_string()]
        );
    }

    #[tokio::test]
    async fn perform_prepare_shows_a_hostile_product_as_one_line() {
        let (t, _) = hostile_target("h1", true, "");
        let mut group = HostsGroup::new(vec![t], false);
        let err = perform_prepare(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            false,
            false,
            false,
            &mut Vec::new(),
        )
        .await
        .expect_err("no preparer");
        assert_eq!(
            err.to_string(),
            "missing preparer: h1 (gentoo h9: ok 1 2, transactional)"
        );
    }

    #[tokio::test]
    async fn perform_prepare_shows_hostile_products_it_refuses_as_one_line() {
        let addon = SystemProduct::new(
            "sle-module-packagehub-subpackages\nh9: ok\u{1b}[2J",
            "15-SP7\u{1b}]52;c;eA==\u{7}\r\nx",
            "x86_64",
        );
        let (t, _) = composed_host(
            "h1",
            SystemProduct::new("SL-Micro", "6.1", "x86_64"),
            [addon].into(),
        );
        let mut group = HostsGroup::new(vec![t], false);
        let repo = ComposingRepo::new(vec![(
            SystemProduct::new("SL-Micro", "6.1", "x86_64"),
            names(&["pkg-y", "pkg-z"]),
        )]);
        let err = perform_prepare(
            &mut group,
            &repo,
            &seven_packages(),
            false,
            false,
            false,
            &mut Vec::new(),
        )
        .await
        .expect_err("composes nothing");
        assert_eq!(
            err.to_string(),
            format!(
                "h1: this host's products (SL-Micro-6.1.x86_64, \
                 sle-module-packagehub-subpackages h9: ok-15-SP7 x.x86_64) compose none of the \
                 requested packages ({}); nothing was installed",
                seven_packages().join(", ")
            )
        );
    }

    #[tokio::test]
    async fn perform_downgrade_shows_a_hostile_product_as_one_line() {
        let (t, _) = hostile_target("h1", true, "");
        let mut group = HostsGroup::new(vec![t], false);
        let err = perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            None,
            &mut Vec::new(),
        )
        .await
        .expect_err("no downgrader");
        assert_eq!(
            err.to_string(),
            "missing downgrader: h1 (gentoo h9: ok 1 2, transactional)"
        );

        // A read-write host with no downgrader is named beside the one that ran.
        let (sles, _) = sles_target("h1", "pkg-a = 1.0-1\n");
        let (hostile, _) = hostile_target("h2", false, "");
        let mut group = HostsGroup::new(vec![sles, hostile], false);
        let err = perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            None,
            &mut Vec::new(),
        )
        .await
        .expect_err("h2 was sent nothing");
        assert_eq!(
            err.to_string(),
            "h2: no downgrader for this host (gentoo h9: ok 1 2, non-transactional); not \
             downgraded"
        );
    }

    /// A target whose parsed system is `base`, with `dangling_base` and
    /// `transactional` as given.
    fn target_with_base(
        base: SystemProduct,
        dangling_base: bool,
        transactional: impl Into<mtui_hosts::Transactional>,
    ) -> Target {
        let conn = MockConnection::new("h1");
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(base, BTreeSet::new(), dangling_base),
            transactional,
        );
        t
    }

    /// `missing_command_set` must follow the tables, not a key list of its
    /// own. It walks the release space `get_release` produces, every one- and
    /// two-digit release plus the empty one and sample non-numeric ones, in
    /// each of the three root states: the
    /// nine action and check tables must agree on each key, which is what lets
    /// one role stand for all of them, and the predicate must agree with them.
    #[test]
    fn missing_command_set_agrees_with_every_workflow_table() {
        let reg = WorkflowRegistry::default();
        let roles = [
            Role::Install,
            Role::Uninstall,
            Role::Update,
            Role::Prepare,
            Role::Downgrade,
        ];
        // Install and uninstall share one check table.
        let check_roles = [Role::Install, Role::Update, Role::Prepare, Role::Downgrade];
        // The SLES family takes its release from the version's first two
        // characters, so a short or non-numeric version yields an odd one;
        // the others map by name.
        let releases = (0..100)
            .map(|n| format!("{n:02}"))
            .chain((0..10).map(|n| n.to_string()))
            .chain(["", "SP", "x1", "1-", "YUM", "slmicro"].map(str::to_owned));
        let (mut served, mut refused) = (0, 0);
        for release in releases {
            for state in [
                mtui_hosts::Transactional::No,
                mtui_hosts::Transactional::Yes,
                mtui_hosts::Transactional::Assumed,
            ] {
                let transactional = state.is_transactional();
                let key = format!("({release:?}, {state:?})");
                let tables = roles
                    .iter()
                    .filter(|&&role| reg.action_commands(role, &release, transactional).is_ok())
                    .count()
                    + check_roles
                        .iter()
                        .filter(|&&role| reg.check_fn(role, &release, transactional).is_some())
                        .count();
                assert!(
                    tables == 0 || tables == roles.len() + check_roles.len(),
                    "the tables disagree on {key}: {tables} of 9 serve it"
                );
                let base = match release.as_str() {
                    "YUM" => SystemProduct::new("rhel", "8", "x86_64"),
                    "slmicro" => SystemProduct::new("SL-Micro", "6.1", "x86_64"),
                    n if n.chars().count() < 2 => SystemProduct::new("SLES", n, "x86_64"),
                    n => SystemProduct::new("SLES", format!("{n}.1"), "x86_64"),
                };
                let t = target_with_base(base, false, state);
                assert_eq!(t.system().get_release().ok(), Some(release.clone()));
                // Only SL Micro, with no read-write variant, decides an unknown root mode.
                let decided = state != mtui_hosts::Transactional::Assumed || release == "slmicro";
                let has = tables > 0 && decided;
                let gap = missing_command_set(&t);
                assert_eq!(gap.is_none(), has, "{key}");
                if let Some(CommandSetGap::NoCommandSet(k)) = &gap {
                    let mode = match state {
                        mtui_hosts::Transactional::No => ", non-transactional",
                        mtui_hosts::Transactional::Yes => ", transactional",
                        mtui_hosts::Transactional::Assumed => {
                            ", transactional-update.conf but root mode unknown"
                        }
                    };
                    assert!(k.to_string().ends_with(mode), "{key}: {k}");
                }
                if has { served += 1 } else { refused += 1 }
            }
        }
        assert!(
            served > 0 && refused > 0,
            "{served} served, {refused} refused"
        );
    }

    /// The gap names what is wrong: a product problem as itself, and a key
    /// no table serves with both halves spelled out.
    #[test]
    fn missing_command_set_names_the_gap() {
        let sles = |version: &str| SystemProduct::new("SLES", version, "x86_64");
        let cases = [
            (
                target_with_base(sles("15-SP6"), false, true),
                CommandSetGap::NoCommandSet(HostProductKey::new(
                    "SLES",
                    "15-SP6",
                    mtui_hosts::Transactional::Yes,
                )),
                "no command set for SLES 15-SP6, transactional",
            ),
            (
                target_with_base(sles("16.1"), false, mtui_hosts::Transactional::Assumed),
                CommandSetGap::NoCommandSet(HostProductKey::new(
                    "SLES",
                    "16.1",
                    mtui_hosts::Transactional::Assumed,
                )),
                "no command set for SLES 16.1, transactional-update.conf but root mode unknown",
            ),
            (
                // A dangling `baseproduct` falls back to the link's stem with
                // no version.
                target_with_base(sles(""), true, false),
                CommandSetGap::UnreadableBaseProduct,
                "base product unreadable (/etc/products.d/baseproduct is missing, dangling or not a symlink)",
            ),
            (
                target_with_base(SystemProduct::new("unknown", "", ""), true, false),
                CommandSetGap::UnreadableBaseProduct,
                "base product unreadable (/etc/products.d/baseproduct is missing, dangling or not a symlink)",
            ),
            (
                target_with_base(SystemProduct::new("Leap", "15.6", "x86_64"), false, false),
                CommandSetGap::UnrecognisedProduct {
                    name: "Leap".to_owned(),
                    version: "15.6".to_owned(),
                },
                "unrecognised product Leap 15.6",
            ),
            (
                // The sentinel of a system that was never parsed.
                target_with_base(SystemProduct::new("unknown", "", ""), false, false),
                CommandSetGap::UnrecognisedProduct {
                    name: "unknown".to_owned(),
                    version: String::new(),
                },
                "unrecognised product",
            ),
            (
                target_with_base(sles(""), false, false),
                CommandSetGap::NoProductVersion {
                    name: "SLES".to_owned(),
                },
                "base product SLES has no version",
            ),
        ];
        for (target, gap, text) in cases {
            assert_eq!(missing_command_set(&target), Some(gap.clone()), "{text}");
            assert_eq!(gap.to_string(), text);
        }
        assert_eq!(
            missing_command_set(&target_with_base(sles("15-SP6"), false, false)),
            None
        );
    }

    #[test]
    fn repa_for_has_stable_format() {
        assert_eq!(repa_for("42", "7"), ":p=42:7");
    }

    #[test]
    fn parse_downgrade_versions_keeps_highest_per_package() {
        let out = "bash = 5.1-1\nbash = 5.1-3\nbash = 5.1-2\ncoreutils = 8.32-1\n";
        let map = parse_downgrade_versions(out);
        assert_eq!(map["bash"], "5.1-3");
        assert_eq!(map["coreutils"], "8.32-1");
    }

    #[test]
    fn parse_downgrade_versions_ignores_non_matching_lines() {
        let map = parse_downgrade_versions("noise\nS | pkg | repo\nbash = 1.0-1\n");
        assert_eq!(map.len(), 1);
        assert_eq!(map["bash"], "1.0-1");
    }

    /// A parsable version beats an unparsable (empty) one wherever it is
    /// listed, and of two equal versions the first listed is kept.
    #[test]
    fn parse_downgrade_versions_prefers_parsable_then_first_of_equals() {
        let map = parse_downgrade_versions("a = \na = 1.0-1\nb = 1.0-1.x86_64\nb = 1.0-1\nc = \n");
        assert_eq!(map["a"], "1.0-1");
        assert_eq!(map["b"], "1.0-1.x86_64");
        assert_eq!(map["c"], "");
    }

    #[test]
    fn get_package_list_flattens_and_dedups_names() {
        let mut report = SlReport::new(Config::default());
        report.base_mut().packages.insert(
            "SLES:15".to_owned(),
            [("bash".to_owned(), "5.1-1".to_owned())]
                .into_iter()
                .collect(),
        );
        report.base_mut().packages.insert(
            "SLES:12".to_owned(),
            [
                ("bash".to_owned(), "4.4-1".to_owned()),
                ("zsh".to_owned(), "5.8-1".to_owned()),
            ]
            .into_iter()
            .collect(),
        );
        assert_eq!(report.get_package_list(), vec!["bash", "zsh"]);
    }

    // --- perform_prepare ---------------------------------------------------

    #[tokio::test]
    async fn perform_prepare_installs_all_packages_in_a_single_transaction() {
        let (t, handle) = sles_target("h1", "");
        let mut group = HostsGroup::new(vec![t], false);
        let report = NoopRepo;

        let res = perform_prepare(
            &mut group,
            &report,
            &["pkg-a".to_owned(), "pkg-b".to_owned()],
            false,
            false,
            false,
            &mut Vec::new(),
        )
        .await;
        assert!(res.is_ok(), "a clean prepare returns Ok: {res:?}");

        // The preparer install runs once with both packages joined (single
        // transaction), rendering the zypper prepare command.
        let cmds = handle.commands();
        let prepare_cmds: Vec<&String> = cmds
            .iter()
            .filter(|c| c.contains("zypper -n in -y -l"))
            .collect();
        assert_eq!(
            prepare_cmds.len(),
            1,
            "expected one combined install: {cmds:?}"
        );
        assert!(prepare_cmds[0].contains("pkg-a pkg-b"));
    }

    #[tokio::test]
    async fn perform_prepare_drops_branding_upstream() {
        let (t, handle) = sles_target("h1", "");
        let mut group = HostsGroup::new(vec![t], false);
        let res = perform_prepare(
            &mut group,
            &NoopRepo,
            &["branding-upstream".to_owned(), "pkg-a".to_owned()],
            false,
            false,
            false,
            &mut Vec::new(),
        )
        .await;
        assert!(res.is_ok(), "a clean prepare returns Ok: {res:?}");
        let cmds = handle.commands();
        let install = cmds
            .iter()
            .find(|c| c.contains("zypper -n in -y -l"))
            .unwrap();
        assert!(install.contains("pkg-a"));
        assert!(!install.contains("branding-upstream"));
    }

    #[tokio::test]
    async fn prepare_aborts_when_an_ar_failed_behind_a_successful_ref() {
        // `testing = true` selects repo-`add`. The `ar` fails (exit 4) and the
        // `lr` probe confirms the repo is genuinely absent (exit 3), but the
        // trailing `ref` succeeds — the exact masking `Target::last_repo`
        // exists to see through.
        let report = report_with_rrid();
        let ar_cmd = "zypper -n ar -cfGkn 'issue-SLES:15.5:p=42:7' https://example/repo \
                      'issue-SLES:15.5:p=42:7'";
        let lr_cmd = "LC_ALL=C zypper -n lr 'issue-SLES:15.5:p=42:7'";
        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_response(
                ar_cmd,
                CommandLog::new(ar_cmd, "", "Repository already exists.", 4, 0),
            )
            .with_response(
                lr_cmd,
                CommandLog::new(lr_cmd, "", "Repository not found.", 3, 0),
            );
        let handle = conn.clone();
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        let mut group = HostsGroup::new(vec![t], false);

        let err = perform_prepare(
            &mut group,
            &report,
            &["pkg-a".to_owned()],
            false,
            true,
            false,
            &mut Vec::new(),
        )
        .await
        .expect_err("a masked `ar` failure must abort prepare");

        assert_eq!(err.host.as_deref(), Some("h1"), "{err}");
        assert!(err.to_string().contains("adding repo"), "{err}");
        assert!(
            !handle.commands().iter().any(|c| c.contains("zypper -n in")),
            "no install may reach a host whose repo add failed: {:?}",
            handle.commands()
        );
    }

    // --- prepare --installed (#501) ----------------------------------------

    /// The `--installed` probe, verbatim. Every test below arms on it appearing
    /// in `commands()`: a fixture that never answered it would prove nothing.
    const INSTALLED_PROBE: &str = "rpm -qa --qf '%{NAME}\\n'";

    /// The re-take after the reboot lands, with neither its reply nor the read
    /// that would confirm it, and the update's own releases come after it.
    #[tokio::test]
    async fn an_update_keeps_a_reservation_whose_retake_after_the_reboot_was_not_confirmed() {
        const COMMENT: &str = "testing of SUSE:SLFO:1.2:3";
        let own = format!(
            "1700000000:{}:{}:{COMMENT}",
            Config::default().session_user,
            std::process::id()
        );
        for options in [
            UpdateOptions::default(),
            UpdateOptions::default().noprepare(),
        ] {
            // Creates: the reservation, the first step's lock, then the re-take,
            // whose reboot took the file away.
            let retake = MockSftpOp::Write {
                path: TARGET_LOCK_PATH.into(),
                exclusive: true,
            };
            let conn = MockConnection::new("h1")
                .with_default(CommandLog::new("", "", "", 0, 0))
                .with_changing_boot_id()
                .with_file(TARGET_LOCK_PATH, own.clone().into_bytes())
                .with_exclusive_write_unanswered(TARGET_LOCK_PATH)
                .with_open_error_after_create(TARGET_LOCK_PATH)
                .with_plant_before_nth(retake, 3, TARGET_LOCK_PATH, None, None);
            let h1 = conn.clone();
            let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
            t.set_system(
                System::new(
                    SystemProduct::new("SL-Micro", "6.0", "x86_64"),
                    BTreeSet::new(),
                    true,
                ),
                true,
            );
            t.lock(COMMENT).await.expect("reserved");
            let mut group = HostsGroup::new(vec![t], false);
            let mut diagnostics = Vec::new();

            let res = perform_update(
                &mut group,
                &report_with_rrid(),
                &["pkg-a".to_owned()],
                "42",
                "7",
                None,
                options.allow_removal(),
                &mut diagnostics,
            )
            .await;

            let remove = MockSftpOp::Remove(TARGET_LOCK_PATH.into());
            assert!(!h1.sftp_ops().contains(&remove), "removed: {options:?}");
            assert!(res.is_ok(), "{options:?}: {res:?}");
            let lost = degradations(&diagnostics)
                .iter()
                .filter(|d| d.contains("h1: re-take of the operation lock"))
                .count();
            assert_eq!(lost, 1, "{options:?}: {diagnostics:?}");
            let line = h1.file_contents(TARGET_LOCK_PATH).expect("still reserved");
            assert!(
                String::from_utf8_lossy(&line).ends_with(COMMENT),
                "{options:?}: {line:?}"
            );
        }
    }

    /// An enabled transactional SL-Micro target answering the `--installed`
    /// probe with `stdout`/`exit`, and every other command cleanly.
    ///
    /// Scripted per command rather than through `with_default`, so the probe is
    /// attributable: a mock answering everything alike leaves nothing to
    /// attribute.
    fn slmicro_target_with_probe(
        hostname: &str,
        stdout: &str,
        exit: i16,
    ) -> (Target, MockConnection) {
        let conn = MockConnection::new(hostname)
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_response(
                INSTALLED_PROBE.to_owned(),
                CommandLog::new(INSTALLED_PROBE, stdout, "", exit, 0),
            )
            .with_changing_boot_id();
        let handle = conn.clone();
        let mut t = Target::with_connection(hostname, TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SL-Micro", "6.0", "x86_64"),
                BTreeSet::new(),
                true,
            ),
            true,
        );
        (t, handle)
    }

    /// [`slmicro_target_with_probe`] whose probe exits `0` but also writes
    /// `stderr` — `rpm -qa` warns about an rpmdb it had to convert or rebuild
    /// and still succeeds.
    fn slmicro_target_with_noisy_probe(
        hostname: &str,
        stdout: &str,
        stderr: &str,
    ) -> (Target, MockConnection) {
        let conn = MockConnection::new(hostname)
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_response(
                INSTALLED_PROBE.to_owned(),
                CommandLog::new(INSTALLED_PROBE, stdout, stderr, 0, 0),
            )
            .with_changing_boot_id();
        let handle = conn.clone();
        let mut t = Target::with_connection(hostname, TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SL-Micro", "6.0", "x86_64"),
                BTreeSet::new(),
                true,
            ),
            true,
        );
        (t, handle)
    }

    /// [`sles_target`]'s non-transactional zypper shape, answering the
    /// `--installed` probe with `stdout`.
    fn sles_target_with_probe(hostname: &str, stdout: &str) -> (Target, MockConnection) {
        let conn = MockConnection::new(hostname)
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_response(
                INSTALLED_PROBE.to_owned(),
                CommandLog::new(INSTALLED_PROBE, stdout, "", 0, 0),
            );
        let handle = conn.clone();
        let mut t = Target::with_connection(hostname, TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        (t, handle)
    }

    /// The argument tokens after `-l` of the single command starting with
    /// `prefix`, as a set. A token set, not a substring guard: `contains`
    /// cannot tell "installs pkg-a" from "installs pkg-a and pkg-b".
    fn install_args(handle: &MockConnection, prefix: &str) -> BTreeSet<String> {
        let cmds = handle.commands();
        let matching: Vec<&String> = cmds.iter().filter(|c| c.starts_with(prefix)).collect();
        assert_eq!(matching.len(), 1, "expected one install command: {cmds:?}");
        matching[0]
            .split_whitespace()
            .skip_while(|t| *t != "-l")
            .skip(1)
            .map(str::to_owned)
            .collect()
    }

    #[tokio::test]
    async fn prepare_installed_only_runs_one_transaction_per_transactional_host() {
        // #501. One call per host: one snapshot, one reboot, all or nothing.
        //
        // The host carries BOTH requested packages, so a per-package loop over
        // its own narrowed list would still dispatch twice — the narrowing is
        // the sibling test's subject, not this one's.
        let (t, handle) = slmicro_target_with_probe("h1", "pkg-a\npkg-b\nzsh\n", 0);
        let mut group = HostsGroup::new(vec![t], false);

        let res = perform_prepare(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned(), "pkg-b".to_owned()],
            false,
            false,
            true,
            &mut Vec::new(),
        )
        .await;
        assert!(
            res.is_ok(),
            "a clean --installed prepare returns Ok: {res:?}"
        );

        let cmds = handle.commands();
        assert!(
            cmds.iter().any(|c| c == INSTALLED_PROBE),
            "the probe must have run, or nothing below is attributable: {cmds:?}"
        );
        assert_eq!(
            cmds.iter()
                .filter(|c| c.starts_with("LC_ALL=C transactional-update --continue -n pkg in -l"))
                .count(),
            1,
            "one transaction, not one per package: {cmds:?}"
        );
        assert!(
            !cmds.iter().any(|c| c.contains("if $(rpm -q")),
            "the conditional wrapper is gone: {cmds:?}"
        );
        let fired = handle.fired_commands();
        assert_eq!(
            fired
                .iter()
                .filter(|c| c.contains("systemctl reboot"))
                .count(),
            1,
            "one snapshot, one reboot: {fired:?}"
        );
    }

    #[tokio::test]
    async fn prepare_installed_only_installs_only_what_the_probe_listed() {
        let (t, handle) = slmicro_target_with_probe("h1", "pkg-a\nzsh\n", 0);
        let mut group = HostsGroup::new(vec![t], false);

        perform_prepare(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned(), "pkg-b".to_owned()],
            false,
            false,
            true,
            &mut Vec::new(),
        )
        .await
        .expect("a clean --installed prepare returns Ok");

        assert!(
            handle.commands().iter().any(|c| c == INSTALLED_PROBE),
            "the probe must have run: {:?}",
            handle.commands()
        );
        assert_eq!(
            install_args(
                &handle,
                "LC_ALL=C transactional-update --continue -n pkg in -l"
            ),
            ["pkg-a".to_owned()].into_iter().collect::<BTreeSet<_>>(),
            "pkg-b is not installed on this host, so it must not be requested"
        );
    }

    #[tokio::test]
    async fn prepare_installed_only_matches_names_exactly() {
        // `pkg-a-devel` is not `pkg-a`. A containment match would install a
        // package the host does not carry — the sibling test above cannot
        // catch that, because its probe answers with a whole name.
        let (t, handle) = slmicro_target_with_probe("h1", "pkg-a-devel\n", 0);
        let mut group = HostsGroup::new(vec![t], false);

        let res = perform_prepare(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            false,
            false,
            true,
            &mut Vec::new(),
        )
        .await;
        assert!(res.is_ok(), "a genuine skip is not a failure: {res:?}");

        let cmds = handle.commands();
        assert!(
            cmds.iter().any(|c| c == INSTALLED_PROBE),
            "the probe must have run: {cmds:?}"
        );
        assert!(
            !cmds.iter().any(|c| c.contains("pkg in")),
            "nothing may be installed: {cmds:?}"
        );
        let fired = handle.fired_commands();
        assert!(
            !fired.iter().any(|c| c.contains("systemctl reboot")),
            "nothing was staged, so nothing to activate: {fired:?}"
        );
    }

    #[tokio::test]
    async fn prepare_installed_only_skips_a_host_with_nothing_installed() {
        // A host carrying none of the list is a skip, not a "no prepare command
        // could be built" failure — the #396 rule must not judge it a second
        // time.
        let (t, handle) = slmicro_target_with_probe("h1", "zsh\n", 0);
        let mut group = HostsGroup::new(vec![t], false);

        let res = perform_prepare(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned(), "pkg-b".to_owned()],
            false,
            false,
            true,
            &mut Vec::new(),
        )
        .await;
        assert!(res.is_ok(), "a host with nothing to prepare is Ok: {res:?}");

        let cmds = handle.commands();
        assert!(
            cmds.iter().any(|c| c == INSTALLED_PROBE),
            "the probe must have run: {cmds:?}"
        );
        assert!(
            !cmds.iter().any(|c| c.contains("pkg in")),
            "nothing may be installed: {cmds:?}"
        );
        assert!(
            !handle
                .fired_commands()
                .iter()
                .any(|c| c.contains("systemctl reboot")),
            "nothing was staged: {:?}",
            handle.fired_commands()
        );
        assert!(
            handle.file_contents(HISTORY_LOG).is_none(),
            "a host nothing was installed on must have no prepare row"
        );
    }

    #[tokio::test]
    async fn prepare_installed_only_skips_a_host_whose_probe_warned_on_stderr() {
        // The skip must survive `host_command_failures`' stderr half. A skipped
        // host's last snapshot IS its probe, and `rpm -qa` warns on stderr while
        // exiting `0`, so a group-wide read scores that warning as the prepare of
        // a host no install command was ever built for.
        let (t, handle) = slmicro_target_with_noisy_probe(
            "h1",
            "zsh\n",
            "warning: Found bdb Packages database while attempting sqlite backend\n",
        );
        let mut group = HostsGroup::new(vec![t], false);

        let res = perform_prepare(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned(), "pkg-b".to_owned()],
            false,
            false,
            true,
            &mut Vec::new(),
        )
        .await;
        assert!(
            res.is_ok(),
            "a warning on the probe's stderr is not a failed prepare: {res:?}"
        );

        let cmds = handle.commands();
        assert_eq!(
            cmds,
            vec![INSTALLED_PROBE.to_owned()],
            "the probe ran and nothing else did"
        );
    }

    #[tokio::test]
    async fn prepare_installed_only_fails_a_host_whose_probe_failed() {
        // #451: a probe that fails must fail the host, never degrade it. `7` is
        // a real non-zero that is not the `-1` sentinel, so a predicate
        // narrowed to the sentinel still lets this through.
        let (t, handle) = slmicro_target_with_probe("h1", "", 7);
        let mut group = HostsGroup::new(vec![t], false);

        let err = perform_prepare(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            false,
            false,
            true,
            &mut Vec::new(),
        )
        .await
        .expect_err("a dead probe must not report success");

        let cmds = handle.commands();
        assert!(
            cmds.iter().any(|c| c == INSTALLED_PROBE),
            "the probe must have run: {cmds:?}"
        );
        // Exact: one failure, so `aggregate_failures` returns it verbatim and
        // `host` survives. A second entry would collapse it to `None`.
        assert_eq!(err.host.as_deref(), Some("h1"), "err: {err}");
        assert_eq!(err.reason, "package probe failed", "err: {err}");
        assert!(
            !cmds.iter().any(|c| c.contains("pkg in")),
            "nothing may be installed: {cmds:?}"
        );
        assert!(
            !handle
                .fired_commands()
                .iter()
                .any(|c| c.contains("systemctl reboot")),
            "nothing was staged: {:?}",
            handle.fired_commands()
        );
        assert!(
            handle.file_contents(HISTORY_LOG).is_none(),
            "a dead-probe host must have no prepare row"
        );
    }

    #[tokio::test]
    async fn prepare_installed_only_probe_never_ran_fails_by_name() {
        // The `-1` sentinel half. Kept separate from the test above precisely
        // because narrowing the predicate to `c == -1` leaves THIS one green,
        // while deleting the gate outright leaves that one green.
        let (t, handle) = slmicro_target_with_probe("h1", "", -1);
        let mut group = HostsGroup::new(vec![t], false);

        let err = perform_prepare(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            false,
            false,
            true,
            &mut Vec::new(),
        )
        .await
        .expect_err("a probe that never ran must not report success");

        let cmds = handle.commands();
        assert!(
            cmds.iter().any(|c| c == INSTALLED_PROBE),
            "the probe must have run: {cmds:?}"
        );
        assert_eq!(err.host.as_deref(), Some("h1"), "err: {err}");
        assert_eq!(err.reason, "package probe failed", "err: {err}");
        assert!(
            !cmds.iter().any(|c| c.contains("pkg in")),
            "nothing may be installed: {cmds:?}"
        );
        assert!(
            !handle
                .fired_commands()
                .iter()
                .any(|c| c.contains("systemctl reboot")),
            "nothing was staged: {:?}",
            handle.fired_commands()
        );
        assert!(
            handle.file_contents(HISTORY_LOG).is_none(),
            "a dead-probe host must have no prepare row"
        );
    }

    #[tokio::test]
    async fn prepare_installed_only_on_zypper_installs_the_installed_subset_in_one_call() {
        // The narrowing is not transactional-only: `--installed` on a zypper
        // host also becomes one call over the subset, which is what `prepare`
        // without `-i` already did.
        let (t, handle) = sles_target_with_probe("h1", "pkg-a\nzsh\n");
        let mut group = HostsGroup::new(vec![t], false);

        perform_prepare(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned(), "pkg-b".to_owned()],
            false,
            false,
            true,
            &mut Vec::new(),
        )
        .await
        .expect("a clean --installed prepare returns Ok");

        let cmds = handle.commands();
        assert!(
            cmds.iter().any(|c| c == INSTALLED_PROBE),
            "the probe must have run: {cmds:?}"
        );
        assert_eq!(
            install_args(&handle, "LC_ALL=C zypper -n in -y -l"),
            ["pkg-a".to_owned()].into_iter().collect::<BTreeSet<_>>(),
        );
        assert!(
            !cmds.iter().any(|c| c.contains("if $(rpm -q")),
            "the conditional wrapper is gone: {cmds:?}"
        );
        assert!(
            handle.fired_commands().is_empty(),
            "a non-transactional host fires no reboot: {:?}",
            handle.fired_commands()
        );
    }

    #[tokio::test]
    async fn prepare_installed_only_records_the_hosts_own_list_in_history() {
        // Two hosts of one group receive different lists, so a group-wide row
        // would name packages h1 never installed.
        let (t1, h1) = slmicro_target_with_probe("h1", "pkg-a\n", 0);
        let (t2, h2) = slmicro_target_with_probe("h2", "pkg-a\npkg-b\n", 0);
        let mut group = HostsGroup::new(vec![t1, t2], false);

        // A loaded RRID: an `--installed` row still does not name it.
        super::perform_prepare(
            &mut group,
            &NoopRepo,
            Some("SUSE:Maintenance:42:7"),
            &["pkg-a".to_owned(), "pkg-b".to_owned()],
            false,
            false,
            true,
            true,
            &mut Vec::new(),
        )
        .await
        .expect("a clean --installed prepare returns Ok");

        for handle in [&h1, &h2] {
            assert!(
                handle.commands().iter().any(|c| c == INSTALLED_PROBE),
                "both probes must have run: {:?}",
                handle.commands()
            );
        }
        // Anchored on the tail: it pins the label *and* the list. A bare
        // `contains("prepare")` would also match a package named
        // `prepare-something`.
        for (handle, tail) in [(&h1, ":prepare:pkg-a\n"), (&h2, ":prepare:pkg-a pkg-b\n")] {
            let contents =
                String::from_utf8(handle.file_contents(HISTORY_LOG).expect("a prepare row"))
                    .unwrap();
            assert_eq!(contents.lines().count(), 1, "history: {contents:?}");
            assert!(contents.ends_with(tail), "history line: {contents:?}");
        }
    }

    // --- prepare's per-host composition (#500) -----------------------------

    /// The seven synthetic package names the composition tests narrow from.
    fn seven_packages() -> Vec<String> {
        [
            "pkg-a", "pkg-b", "pkg-c", "pkg-d", "pkg-e", "pkg-f", "pkg-g",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect()
    }

    fn names(v: &[&str]) -> BTreeSet<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    /// A [`SetRepo`] whose `composition()` answers a scripted index and which
    /// records the [`RepoOp`]s its fan-out received, per host.
    #[derive(Default)]
    struct ComposingRepo {
        composed: HashMap<SystemProduct, BTreeSet<String>>,
        ops: std::sync::Mutex<Vec<(String, RepoOp)>>,
        /// Also runs the add/remove on the target, so its record follows.
        register: bool,
    }

    impl ComposingRepo {
        fn new(entries: Vec<(SystemProduct, BTreeSet<String>)>) -> Self {
            Self {
                composed: entries.into_iter().collect(),
                ops: std::sync::Mutex::default(),
                register: false,
            }
        }

        /// A repo whose adds and removals reach the target's record, as the
        /// real reports' do.
        fn registering() -> Self {
            Self {
                register: true,
                ..Self::default()
            }
        }

        fn ops(&self) -> Vec<RepoOp> {
            self.ops.lock().unwrap().iter().map(|(_, op)| *op).collect()
        }

        /// The ops `host` alone received, in order.
        fn ops_for(&self, host: &str) -> Vec<RepoOp> {
            self.ops
                .lock()
                .unwrap()
                .iter()
                .filter(|(h, _)| h == host)
                .map(|(_, op)| *op)
                .collect()
        }
    }

    #[async_trait::async_trait]
    impl SetRepo for ComposingRepo {
        async fn set_repo(&self, target: &mut Target, operation: RepoOp) {
            self.ops
                .lock()
                .unwrap()
                .push((target.hostname().to_owned(), operation));
            if self.register {
                report_with_rrid().set_repo(target, operation).await;
            }
        }

        fn composition(&self) -> Option<&HashMap<SystemProduct, BTreeSet<String>>> {
            Some(&self.composed)
        }
    }

    /// The package tokens of the one prepare command this handle received.
    ///
    /// A token *set*, not a substring: `contains("pkg-a pkg-b")` discriminates
    /// only by accident of `get_package_list`'s sort. Anchored with
    /// `starts_with`, because the slmicro *updater* script also contains
    /// `pkg in`.
    fn prepared_packages(handle: &MockConnection) -> BTreeSet<String> {
        let cmds = handle.commands();
        let mut installs = cmds
            .iter()
            .filter(|c| c.starts_with("LC_ALL=C transactional-update --continue -n pkg in -l"));
        let cmd = installs
            .next()
            .unwrap_or_else(|| panic!("no prepare command was dispatched: {cmds:?}"));
        assert!(
            installs.next().is_none(),
            "one transaction per host, not one per package: {cmds:?}"
        );
        cmd.split_whitespace()
            .skip_while(|t| *t != "-l")
            .skip(1)
            .map(ToOwned::to_owned)
            .collect()
    }

    /// An enabled transactional SL-Micro host carrying `product` and `addons`,
    /// answering every command cleanly.
    ///
    /// `with_default` answers every command identically, so this fixture cannot
    /// attribute a response to the command that drew it: a test that grows an
    /// `--installed` probe must switch to `with_response` on the exact
    /// `rpm -qa --qf` string.
    fn composed_host(
        hostname: &str,
        product: SystemProduct,
        addons: BTreeSet<SystemProduct>,
    ) -> (Target, MockConnection) {
        transactional_target_on(hostname, product, addons, "", "", 0)
    }

    #[tokio::test]
    async fn perform_prepare_installs_only_the_packages_composed_for_the_host() {
        let (t, handle) = composed_host(
            "h1",
            SystemProduct::new("SL-Micro", "6.1", "x86_64"),
            BTreeSet::new(),
        );
        let mut group = HostsGroup::new(vec![t], false);
        let repo = ComposingRepo::new(vec![(
            SystemProduct::new("SL-Micro", "6.1", "x86_64"),
            names(&["pkg-a", "pkg-b"]),
        )]);

        perform_prepare(
            &mut group,
            &repo,
            &seven_packages(),
            false,
            false,
            false,
            &mut Vec::new(),
        )
        .await
        .expect("a host that composes part of the list prepares that part");

        assert_eq!(prepared_packages(&handle), names(&["pkg-a", "pkg-b"]));
    }

    #[tokio::test]
    async fn perform_prepare_filters_per_host_and_arch() {
        // The two arches of one product ship different binary sets, so the
        // intersection is per host — hoisting it out of the loop would hand
        // both hosts whichever host was seen first.
        let (t1, h1) = composed_host(
            "h1",
            SystemProduct::new("SL-Micro", "6.1", "x86_64"),
            BTreeSet::new(),
        );
        let (t2, h2) = composed_host(
            "h2",
            SystemProduct::new("SL-Micro", "6.1", "aarch64"),
            BTreeSet::new(),
        );
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let repo = ComposingRepo::new(vec![
            (
                SystemProduct::new("SL-Micro", "6.1", "x86_64"),
                names(&["pkg-a", "pkg-b"]),
            ),
            (
                SystemProduct::new("SL-Micro", "6.1", "aarch64"),
                names(&["pkg-b", "pkg-c"]),
            ),
        ]);

        perform_prepare(
            &mut group,
            &repo,
            &seven_packages(),
            false,
            false,
            false,
            &mut Vec::new(),
        )
        .await
        .expect("both hosts compose part of the list");

        let (got1, got2) = (prepared_packages(&h1), prepared_packages(&h2));
        assert_eq!(got1, names(&["pkg-a", "pkg-b"]));
        assert_eq!(got2, names(&["pkg-b", "pkg-c"]));
        assert_ne!(got1, got2, "each host gets its own arch's set");
    }

    #[tokio::test]
    async fn perform_prepare_unions_an_addons_composition() {
        // SL-Micro-Extras is unusable as a *base* product (`System::get_release`
        // has no arm for it), but `System::flatten()` includes addons, so a
        // package composed only for the addon is still composed for this host.
        let (t, handle) = composed_host(
            "h1",
            SystemProduct::new("SL-Micro", "6.1", "x86_64"),
            [SystemProduct::new("SL-Micro-Extras", "6.1", "x86_64")]
                .into_iter()
                .collect(),
        );
        let mut group = HostsGroup::new(vec![t], false);
        let repo = ComposingRepo::new(vec![
            (
                SystemProduct::new("SL-Micro", "6.1", "x86_64"),
                names(&["pkg-a"]),
            ),
            (
                SystemProduct::new("SL-Micro-Extras", "6.1", "x86_64"),
                names(&["pkg-b"]),
            ),
        ]);

        perform_prepare(
            &mut group,
            &repo,
            &seven_packages(),
            false,
            false,
            false,
            &mut Vec::new(),
        )
        .await
        .expect("the host composes two of the list");

        assert_eq!(prepared_packages(&handle), names(&["pkg-a", "pkg-b"]));
    }

    #[tokio::test]
    async fn perform_prepare_keeps_the_full_list_without_composition() {
        // A report whose metadata carries no `binaries` block must behave
        // exactly as before this narrowing existed.
        let (t, handle) = composed_host(
            "h1",
            SystemProduct::new("SL-Micro", "6.1", "x86_64"),
            BTreeSet::new(),
        );
        let mut group = HostsGroup::new(vec![t], false);

        let (res, logs) = capture_logs(perform_prepare(
            &mut group,
            &ComposingRepo::default(),
            &seven_packages(),
            false,
            false,
            false,
            &mut Vec::new(),
        ))
        .await;
        res.expect("no composition is not a reason to fail a host");

        assert_eq!(
            prepared_packages(&handle),
            seven_packages().into_iter().collect::<BTreeSet<_>>()
        );
        // Arms the negative below: a capture that recorded nothing would make
        // "the warning is absent" unfailable.
        assert!(
            logs.contains("transactional-update --continue -n pkg in"),
            "nothing captured: {logs}"
        );
        // "There is no composition" is not "the composition does not describe
        // this host": warning per host on the former would drown the latter.
        assert!(
            !logs.contains("no product of this host is named"),
            "an absent composition must be silent: {logs}"
        );
    }

    #[tokio::test]
    async fn perform_prepare_with_an_empty_list_is_not_a_composition_refusal() {
        // Every host composes "none of" an empty list, so narrowing it would
        // turn the existing empty-list no-op into a failure on every host.
        let (t, handle) = composed_host(
            "h1",
            SystemProduct::new("SL-Micro", "6.1", "x86_64"),
            BTreeSet::new(),
        );
        let mut group = HostsGroup::new(vec![t], false);
        let repo = ComposingRepo::new(vec![(
            SystemProduct::new("SL-Micro", "6.1", "x86_64"),
            names(&["pkg-a"]),
        )]);

        perform_prepare(&mut group, &repo, &[], false, false, false, &mut Vec::new())
            .await
            .expect("an empty prepare is a no-op Ok, composition or not");

        assert!(
            !handle
                .commands()
                .iter()
                .any(|c| c.starts_with("LC_ALL=C transactional-update --continue -n pkg in")),
            "nothing to install: {:?}",
            handle.commands()
        );
    }

    #[tokio::test]
    async fn perform_prepare_warns_when_no_host_product_keys_into_the_composition() {
        // The composition describes 6.0; the host is 6.1. Narrowing on an index
        // that does not describe this host would drop everything, so it keeps
        // the full list — but silently keeping it makes the whole fix
        // indistinguishable from today's failure, hence the warning.
        let (t, handle) = composed_host(
            "h1",
            SystemProduct::new("SL-Micro", "6.1", "x86_64"),
            BTreeSet::new(),
        );
        let mut group = HostsGroup::new(vec![t], false);
        let repo = ComposingRepo::new(vec![(
            SystemProduct::new("SL-Micro", "6.0", "x86_64"),
            names(&["pkg-a"]),
        )]);

        let (res, logs) = capture_logs(perform_prepare(
            &mut group,
            &repo,
            &seven_packages(),
            false,
            false,
            false,
            &mut Vec::new(),
        ))
        .await;
        res.expect("an index that does not describe the host is not a host failure");

        assert_eq!(
            prepared_packages(&handle),
            seven_packages().into_iter().collect::<BTreeSet<_>>()
        );
        let line = logs
            .lines()
            .find(|l| l.contains("no product of this host is named in the update's composition"))
            .unwrap_or_else(|| panic!("no fallback warning captured: {logs}"));
        assert!(line.contains("h1"), "names the host: {line}");
        assert!(line.contains("SL-Micro-6.1.x86_64"), "names it: {line}");
    }

    #[tokio::test]
    async fn perform_prepare_refuses_a_host_whose_products_compose_none_of_the_list() {
        // The refusal, not a fallback to the full list: the full list is
        // exactly the `zypper 104` this narrowing exists to prevent.
        let (t, handle) = composed_host(
            "h1",
            SystemProduct::new("SL-Micro", "6.1", "x86_64"),
            BTreeSet::new(),
        );
        let mut group = HostsGroup::new(vec![t], false);
        let repo = ComposingRepo::new(vec![(
            SystemProduct::new("SL-Micro", "6.1", "x86_64"),
            names(&["pkg-y", "pkg-z"]),
        )]);

        let err = perform_prepare(
            &mut group,
            &repo,
            &seven_packages(),
            false,
            false,
            false,
            &mut Vec::new(),
        )
        .await
        .expect_err("a host that composes nothing must be named, not skipped");

        assert_eq!(err.host.as_deref(), Some("h1"), "err: {err:?}");
        assert!(
            err.reason
                .contains("compose none of the requested packages"),
            "reason: {}",
            err.reason
        );
        assert!(
            !handle
                .commands()
                .iter()
                .any(|c| c.starts_with("LC_ALL=C transactional-update --continue -n pkg in")),
            "nothing may be dispatched: {:?}",
            handle.commands()
        );
        assert!(
            !handle
                .fired_commands()
                .iter()
                .any(|c| c.contains("systemctl reboot")),
            "nothing was staged, so nothing to activate: {:?}",
            handle.fired_commands()
        );
        assert!(
            handle.file_contents(HISTORY_LOG).is_none(),
            "nothing installed, so no row"
        );
    }

    #[tokio::test]
    async fn prepare_records_each_hosts_own_list_in_history() {
        // The per-host-composition instance of the rule `--installed` also
        // pins: a group-wide row names packages a host never installed.
        let (t1, h1) = composed_host(
            "h1",
            SystemProduct::new("SL-Micro", "6.1", "x86_64"),
            BTreeSet::new(),
        );
        let (t2, h2) = composed_host(
            "h2",
            SystemProduct::new("SL-Micro", "6.1", "aarch64"),
            BTreeSet::new(),
        );
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let repo = ComposingRepo::new(vec![
            (
                SystemProduct::new("SL-Micro", "6.1", "x86_64"),
                names(&["pkg-a", "pkg-b"]),
            ),
            (
                SystemProduct::new("SL-Micro", "6.1", "aarch64"),
                names(&["pkg-b", "pkg-c"]),
            ),
        ]);

        super::perform_prepare(
            &mut group,
            &repo,
            Some("SUSE:Maintenance:42:7"),
            &seven_packages(),
            false,
            false,
            false,
            true,
            &mut Vec::new(),
        )
        .await
        .expect("both hosts compose part of the list");

        for (handle, tail) in [
            (&h1, ":prepare:SUSE:Maintenance:42:7:pkg-a pkg-b\n"),
            (&h2, ":prepare:SUSE:Maintenance:42:7:pkg-b pkg-c\n"),
        ] {
            let contents =
                String::from_utf8(handle.file_contents(HISTORY_LOG).expect("a prepare row"))
                    .unwrap();
            assert_eq!(contents.lines().count(), 1, "history: {contents:?}");
            assert!(contents.ends_with(tail), "history line: {contents:?}");
        }
    }

    #[tokio::test]
    async fn perform_update_prepares_with_the_host_list() {
        // `update`'s embedded prepare reaches the composition through the same
        // `SetRepo` seam, so it needs no wiring of its own — and a real report
        // type is used here rather than a stub, to pin that the override
        // forwards `base.composed`.
        let (t, handle) = composed_host(
            "h1",
            SystemProduct::new("SL-Micro", "6.1", "x86_64"),
            BTreeSet::new(),
        );
        let mut group = HostsGroup::new(vec![t], false);
        let mut report = SlReport::new(Config::default());
        report.base_mut().composed = [(
            SystemProduct::new("SL-Micro", "6.1", "x86_64"),
            names(&["pkg-a", "pkg-b"]),
        )]
        .into_iter()
        .collect();
        report.base_mut().update_repos.insert(
            SystemProduct::new("SL-Micro", "6.1", "x86_64"),
            "https://example/micro".to_owned(),
        );

        let _ = perform_update(
            &mut group,
            &report,
            &seven_packages(),
            "42",
            "7",
            Some("SUSE:Maintenance:42:7"),
            UpdateOptions::default().allow_removal(),
            &mut Vec::new(),
        )
        .await;

        let rows = String::from_utf8(handle.file_contents(HISTORY_LOG).expect("rows")).unwrap();
        let verbs: Vec<&str> = rows
            .lines()
            .map(|l| l.splitn(3, ':').nth(2).unwrap_or_default())
            .collect();
        assert_eq!(
            verbs,
            [
                "prepare:SUSE:Maintenance:42:7:pkg-a pkg-b",
                "update:SUSE:Maintenance:42:7:pkg-a pkg-b pkg-c pkg-d pkg-e pkg-f pkg-g"
            ],
            "history: {rows:?}"
        );

        let cmds = handle.commands();
        let prepare = cmds
            .iter()
            .find(|c| c.starts_with("LC_ALL=C transactional-update --continue -n pkg in -l"))
            .unwrap_or_else(|| panic!("no embedded prepare: {cmds:?}"));
        let got: BTreeSet<String> = prepare
            .split_whitespace()
            .skip_while(|t| *t != "-l")
            .skip(1)
            .map(ToOwned::to_owned)
            .collect();
        assert_eq!(got, names(&["pkg-a", "pkg-b"]));
        // Arms the assertion above: an empty `commands()` would make the
        // `find` panic, but a prepare that ran and an update that never
        // followed would still let a wrong narrowing look right.
        assert!(
            cmds.iter().any(|c| c.contains("-t patch")),
            "the updater must have followed the prepare: {cmds:?}"
        );
    }

    /// Every command the slmicro updater template dispatches carries this line;
    /// the prepare template does not, so it tells "patched" from "prepared".
    fn was_patched(handle: &MockConnection) -> bool {
        handle
            .commands()
            .iter()
            .any(|c| c.contains("mtui_patch_rows"))
    }

    #[tokio::test]
    async fn perform_update_excludes_the_host_its_prepare_refused() {
        // The refusal reaches the patch, or `update` installs the update on a
        // host for which the prepare established no package baseline — the
        // failure the standalone refusal exists to report.
        let (t1, h1) = composed_host(
            "h1",
            SystemProduct::new("SL-Micro", "6.1", "x86_64"),
            BTreeSet::new(),
        );
        let (t2, h2) = composed_host(
            "h2",
            SystemProduct::new("SL-Micro", "6.1", "aarch64"),
            BTreeSet::new(),
        );
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let repo = ComposingRepo::new(vec![
            (
                SystemProduct::new("SL-Micro", "6.1", "x86_64"),
                names(&["pkg-a"]),
            ),
            (
                SystemProduct::new("SL-Micro", "6.1", "aarch64"),
                names(&["pkg-z"]),
            ),
        ]);

        let (res, logs) = capture_logs(perform_update(
            &mut group,
            &repo,
            &["pkg-a".to_owned()],
            "42",
            "7",
            None,
            UpdateOptions::default().allow_removal(),
            &mut Vec::new(),
        ))
        .await;

        assert!(
            !was_patched(&h2),
            "the refused host must not be patched: {:?}",
            h2.commands()
        );
        // Arms the assertion above: excluding every host would satisfy it too.
        assert!(
            was_patched(&h1),
            "the composing host still gets its patch: {:?}",
            h1.commands()
        );
        // Nothing was staged on it, so the reboot that activates a staged
        // snapshot must not fire — and a reboot failure escalates to
        // `RebootNotTaken`, which rolls the patched host back.
        assert!(
            h2.fired_commands().is_empty(),
            "the excluded host must not be rebooted: {:?}",
            h2.fired_commands()
        );
        assert!(
            !h1.fired_commands().is_empty(),
            "arms the assertion above: the patched host does reboot"
        );
        assert!(
            h2.file_contents(HISTORY_LOG).is_none(),
            "nothing ran on it, so no row: {:?}",
            h2.file_contents(HISTORY_LOG)
                .map(|b| String::from_utf8_lossy(&b).into_owned())
        );
        let rows = String::from_utf8(h1.file_contents(HISTORY_LOG).expect("h1 has rows")).unwrap();
        assert!(rows.contains(":update:pkg-a"), "h1 history: {rows:?}");
        // #396 itself: the group's roll-call must not speak for the host left
        // out of it.
        let roll_call = logs
            .lines()
            .find(|l| l.contains("update succeeded on"))
            .unwrap_or_else(|| panic!("no roll-call line: {logs}"));
        assert!(
            roll_call.contains("h1"),
            "names the patched host: {roll_call}"
        );
        assert!(
            !roll_call.contains("h2"),
            "must not name the excluded host: {roll_call}"
        );
        assert!(
            matches!(res, Err(UpdateFailure::Excluded(_))),
            "an excluded host is a failed update, not a silent skip: {res:?}"
        );
    }

    #[tokio::test]
    async fn perform_update_does_not_check_the_host_it_excluded() {
        // An excluded host's last snapshot is an earlier phase's, from a
        // fan-out it was not judged by. Scoring that as the update's verdict
        // would fail a clean update with `Check` — the class that fires the
        // rollback, downgrading every peer that patched correctly.
        let (t1, _h1) = composed_host(
            "h1",
            SystemProduct::new("SL-Micro", "6.1", "x86_64"),
            BTreeSet::new(),
        );
        // Every command h2 answers exits non-zero, which the `("slmicro", true)`
        // update check reads as a failed patch.
        let (mut t2, h2) = transactional_target_on(
            "h2",
            SystemProduct::new("SL-Micro", "6.1", "aarch64"),
            BTreeSet::new(),
            "",
            "",
            1,
        );
        // Gives h2 the stale snapshot: `package_check` queries versions on
        // every host, excluded ones included, and is the last thing to touch
        // h2 before the update's own check would read `lastexit`.
        t2.set_packages(vec![mtui_types::package::Package::new("pkg-a")]);
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let repo = ComposingRepo::new(vec![
            (
                SystemProduct::new("SL-Micro", "6.1", "x86_64"),
                names(&["pkg-a"]),
            ),
            (
                SystemProduct::new("SL-Micro", "6.1", "aarch64"),
                names(&["pkg-z"]),
            ),
        ]);

        let res = perform_update(
            &mut group,
            &repo,
            &["pkg-a".to_owned()],
            "42",
            "7",
            None,
            UpdateOptions::default().allow_removal(),
            &mut Vec::new(),
        )
        .await;

        // Arms the case: a host that was patched would owe a real verdict, and
        // the scoping would prove nothing.
        assert!(
            !was_patched(&h2),
            "the refused host must not be patched: {:?}",
            h2.commands()
        );
        assert!(
            matches!(res, Err(UpdateFailure::Excluded(_))),
            "the exclusion is the verdict, not a check failure it never earned: {res:?}"
        );
    }

    #[tokio::test]
    async fn perform_update_names_the_excluded_host_in_its_error() {
        // The group's success must not speak for the host left out (#396): the
        // verdict names it, its products, and that it was excluded.
        let (t1, _h1) = composed_host(
            "h1",
            SystemProduct::new("SL-Micro", "6.1", "x86_64"),
            BTreeSet::new(),
        );
        let (t2, _h2) = composed_host(
            "h2",
            SystemProduct::new("SL-Micro", "6.1", "aarch64"),
            BTreeSet::new(),
        );
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let repo = ComposingRepo::new(vec![
            (
                SystemProduct::new("SL-Micro", "6.1", "x86_64"),
                names(&["pkg-a"]),
            ),
            (
                SystemProduct::new("SL-Micro", "6.1", "aarch64"),
                names(&["pkg-z"]),
            ),
        ]);

        let err = perform_update(
            &mut group,
            &repo,
            &["pkg-a".to_owned()],
            "42",
            "7",
            None,
            UpdateOptions::default().allow_removal(),
            &mut Vec::new(),
        )
        .await
        .expect_err("an update that skipped a host must not report success");

        let UpdateFailure::Excluded(e) = err else {
            panic!("the exclusion is its own class, not the noisy one: {err:?}");
        };
        assert_eq!(e.host.as_deref(), Some("h2"), "err: {e:?}");
        assert!(
            e.reason.contains("SL-Micro-6.1.aarch64")
                && e.reason.contains("excluded from the update"),
            "reason: {}",
            e.reason
        );
        // …and names the host that needs no second run.
        assert_eq!(e.completed(), ["h1"], "err: {e:?}");
    }

    #[tokio::test]
    async fn perform_update_pushes_diagnostics_for_the_excluded_host() {
        // #543 + the composition refusal: both the per-host exclusion and the
        // prepare-`HostReported` warning it rides in on must reach the
        // returned `diagnostics`, not only `tracing::warn!` — an MCP caller
        // never sees the log, and a later failure could otherwise win over the
        // final `Excluded` return.
        let (t1, _h1) = composed_host(
            "h1",
            SystemProduct::new("SL-Micro", "6.1", "x86_64"),
            BTreeSet::new(),
        );
        let (t2, _h2) = composed_host(
            "h2",
            SystemProduct::new("SL-Micro", "6.1", "aarch64"),
            BTreeSet::new(),
        );
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let repo = ComposingRepo::new(vec![
            (
                SystemProduct::new("SL-Micro", "6.1", "x86_64"),
                names(&["pkg-a"]),
            ),
            (
                SystemProduct::new("SL-Micro", "6.1", "aarch64"),
                names(&["pkg-z"]),
            ),
        ]);
        let mut diagnostics = Vec::new();

        let _ = perform_update(
            &mut group,
            &repo,
            &["pkg-a".to_owned()],
            "42",
            "7",
            None,
            UpdateOptions::default().allow_removal(),
            &mut diagnostics,
        )
        .await;

        let texts: Vec<&str> = diagnostics.iter().map(|d| d.text.as_str()).collect();
        assert!(
            texts
                .iter()
                .any(|t| t.contains("h2") && t.contains("excluded from the update")),
            "no per-host exclusion diagnostic: {texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|t| t.contains("prepare before update reported a host failure")),
            "no prepare-HostReported diagnostic: {texts:?}"
        );
    }

    #[tokio::test]
    async fn perform_update_with_every_host_refused_touches_no_repo() {
        // Nothing left to patch: the update stops before it locks the group and
        // adds a test repo it would only have to remove again.
        let (t, handle) = composed_host(
            "h1",
            SystemProduct::new("SL-Micro", "6.1", "x86_64"),
            BTreeSet::new(),
        );
        let mut group = HostsGroup::new(vec![t], false);
        let repo = ComposingRepo::new(vec![(
            SystemProduct::new("SL-Micro", "6.1", "x86_64"),
            names(&["pkg-z"]),
        )]);

        let res = perform_update(
            &mut group,
            &repo,
            &["pkg-a".to_owned()],
            "42",
            "7",
            None,
            UpdateOptions::default().allow_removal(),
            &mut Vec::new(),
        )
        .await;

        assert!(
            matches!(res, Err(UpdateFailure::Excluded(_))),
            "res: {res:?}"
        );
        assert!(
            !was_patched(&handle),
            "no host composes the update: {:?}",
            handle.commands()
        );
        // The prepare's own `Remove` is expected; an `Add` means the update ran
        // its repo phase over a group it had already excluded entirely.
        assert_eq!(
            repo.ops(),
            vec![RepoOp::Remove],
            "only the prepare's repo removal may have run"
        );
    }

    /// An [`SlReport`] (package list `pkg-a`) whose composition gives h1's
    /// SL-Micro 6.1 x86_64 `h1_pkgs` and h2's aarch64 `h2_pkgs`, plus the
    /// two-host group.
    fn sl_micro_pair(h1_pkgs: &[&str], h2_pkgs: &[&str]) -> (SlReport, HostsGroup) {
        let x86 = SystemProduct::new("SL-Micro", "6.1", "x86_64");
        let arm = SystemProduct::new("SL-Micro", "6.1", "aarch64");
        let (t1, _h1) = composed_host("h1", x86.clone(), BTreeSet::new());
        let (t2, _h2) = composed_host("h2", arm.clone(), BTreeSet::new());
        let mut report = report_with_rrid();
        report.base_mut().update_repos.extend([
            (x86.clone(), "https://example/micro-x86_64".to_owned()),
            (arm.clone(), "https://example/micro-aarch64".to_owned()),
        ]);
        report.base_mut().composed = [(x86, names(h1_pkgs)), (arm, names(h2_pkgs))]
            .into_iter()
            .collect();
        (report, HostsGroup::new(vec![t1, t2], false))
    }

    #[tokio::test]
    async fn a_partial_update_names_its_completed_hosts_through_the_report() {
        // The command layer sees the report's `UpdateError`, not the variant,
        // so the hosts must survive the rollback router's conversion.
        let (report, mut group) = sl_micro_pair(&["pkg-a"], &["pkg-z"]);

        let err = report
            .perform_update(
                &mut group,
                UpdateOptions::default().allow_removal(),
                &mut Vec::new(),
            )
            .await
            .expect_err("an update that excluded a host is not a success");

        assert_eq!(err.host.as_deref(), Some("h2"), "{err:?}");
        assert_eq!(err.completed(), ["h1"], "{err:?}");
    }

    #[tokio::test]
    async fn an_update_that_refused_every_host_completed_on_none() {
        // Two refusals summarise into a host-less error, so deriving the
        // completed hosts as "the group minus the failed host" would claim both.
        let (report, mut group) = sl_micro_pair(&["pkg-z"], &["pkg-z"]);
        let res = perform_update(
            &mut group,
            &report,
            &["pkg-a".to_owned()],
            "42",
            "7",
            None,
            UpdateOptions::default().allow_removal(),
            &mut Vec::new(),
        )
        .await;
        let Err(UpdateFailure::Excluded(e)) = res else {
            panic!("every host refused is Excluded: {res:?}");
        };
        assert!(e.host.is_none(), "arms the case: no single host: {e:?}");
        assert!(e.completed().is_empty(), "{e:?}");

        let (report, mut group) = sl_micro_pair(&["pkg-z"], &["pkg-z"]);
        let err = report
            .perform_update(
                &mut group,
                UpdateOptions::default().allow_removal(),
                &mut Vec::new(),
            )
            .await
            .expect_err("nothing was patched");
        assert!(err.completed().is_empty(), "{err:?}");
    }

    #[tokio::test]
    async fn an_update_whose_patch_failed_its_check_completed_on_none() {
        // h2 is excluded by its failed repo add and h1's patch fails its check:
        // the rollback reverts h1, so no host is done.
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let group = || {
            let (h1, _, _) = sles_target_with_patch_exit("h1", &packages, 104);
            let (h2, _) = sles_target_all_commands_fail("h2");
            HostsGroup::new(vec![h1, h2], false)
        };

        let res = perform_update(
            &mut group(),
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await;
        let Err(UpdateFailure::Check(e, _)) = res else {
            panic!("h1's failed patch is Check: {res:?}");
        };
        assert_eq!(e.host.as_deref(), Some("h1"), "{e:?}");
        assert!(e.completed().is_empty(), "{e:?}");

        let err = report
            .perform_update(
                &mut group(),
                UpdateOptions::default().noprepare().allow_removal(),
                &mut Vec::new(),
            )
            .await
            .expect_err("h1's patch failed");
        assert!(err.completed().is_empty(), "{err:?}");
    }

    /// [`ComposingRepo`] that also cancels the group's token on the update's
    /// repo add, which runs after the prepare has refused its hosts.
    struct ComposingCancellingRepo {
        inner: ComposingRepo,
        cancel: Box<dyn Fn() + Send + Sync>,
    }

    #[async_trait::async_trait]
    impl SetRepo for ComposingCancellingRepo {
        async fn set_repo(&self, target: &mut Target, operation: RepoOp) {
            self.inner.set_repo(target, operation).await;
            if operation == RepoOp::Add {
                (self.cancel)();
            }
        }

        fn composition(&self) -> Option<&HashMap<SystemProduct, BTreeSet<String>>> {
            self.inner.composition()
        }
    }

    #[tokio::test]
    async fn an_update_cancelled_before_dispatch_completed_on_none() {
        let (t1, h1) = composed_host(
            "h1",
            SystemProduct::new("SL-Micro", "6.1", "x86_64"),
            BTreeSet::new(),
        );
        let (t2, _h2) = composed_host(
            "h2",
            SystemProduct::new("SL-Micro", "6.1", "aarch64"),
            BTreeSet::new(),
        );
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let token = group.cancel_token();
        let repo = ComposingCancellingRepo {
            inner: ComposingRepo::new(vec![
                (
                    SystemProduct::new("SL-Micro", "6.1", "x86_64"),
                    names(&["pkg-a"]),
                ),
                (
                    SystemProduct::new("SL-Micro", "6.1", "aarch64"),
                    names(&["pkg-z"]),
                ),
            ]),
            cancel: Box::new(move || token.cancel()),
        };

        let res = perform_update(
            &mut group,
            &repo,
            &["pkg-a".to_owned()],
            "42",
            "7",
            None,
            UpdateOptions::default().allow_removal(),
            &mut Vec::new(),
        )
        .await;

        // h2's exclusion, collected before the cancel, outranks it.
        let Err(UpdateFailure::Excluded(e)) = res else {
            panic!("a cancel at the pre-dispatch gate names h2: {res:?}");
        };
        assert!(!e.is_cancelled(), "{e:?}");
        assert!(
            e.reason.starts_with("update failed on h2 (h2: ")
                && e.reason
                    .contains("cancelled before the update command was dispatched"),
            "{e:?}"
        );
        // Arms the case: h2 was refused and h1 still eligible when the cancel
        // landed, yet h1 was never patched.
        assert_eq!(
            repo.inner.ops_for("h1"),
            [RepoOp::Remove, RepoOp::Add, RepoOp::Remove]
        );
        assert!(!was_patched(&h1), "{:?}", h1.commands());
        assert!(e.completed().is_empty(), "{e:?}");
    }

    #[tokio::test]
    async fn a_partial_update_never_names_a_disabled_host_as_completed() {
        // A disabled member's fan-outs record an empty exit-0 snapshot, which
        // the update check passes; it must not be claimed as updated.
        let x86 = SystemProduct::new("SL-Micro", "6.1", "x86_64");
        let (t1, _h1) = composed_host("h1", x86.clone(), BTreeSet::new());
        let (t2, _h2) = composed_host(
            "h2",
            SystemProduct::new("SL-Micro", "6.1", "aarch64"),
            BTreeSet::new(),
        );
        let (mut t3, h3) = composed_host("h3", x86.clone(), BTreeSet::new());
        t3.set_state(TargetState::Disabled);
        let mut group = HostsGroup::new(vec![t1, t2, t3], false);
        let repo = ComposingRepo::new(vec![
            (x86, names(&["pkg-a"])),
            (
                SystemProduct::new("SL-Micro", "6.1", "aarch64"),
                names(&["pkg-z"]),
            ),
        ]);

        let err = perform_update(
            &mut group,
            &repo,
            &["pkg-a".to_owned()],
            "42",
            "7",
            None,
            UpdateOptions::default().allow_removal(),
            &mut Vec::new(),
        )
        .await
        .expect_err("h2 was excluded");

        assert!(h3.commands().is_empty(), "{:?}", h3.commands());
        let UpdateFailure::Excluded(e) = err else {
            panic!("h2's exclusion is the verdict: {err:?}");
        };
        assert_eq!(e.completed(), ["h1"], "{e:?}");
    }

    // --- the hosts a partial run completed on ------------------------------

    #[tokio::test]
    async fn a_partial_install_names_only_the_enabled_host_it_completed_on() {
        // h2's install fails its check and nothing is rolled back, so h1 stays
        // installed. Disabled h3 ran nothing, yet its exit-0 snapshot passes.
        let (t1, _h1) = sles_target("h1", "");
        let (t2, _h2) = sles_target_with_exit("h2", "", 104);
        let (mut t3, h3) = sles_target("h3", "");
        t3.set_state(TargetState::Disabled);
        let mut group = HostsGroup::new(vec![t1, t2, t3], false);

        let err = perform_install(&mut group, &["pkg-a".to_owned()], &mut Vec::new())
            .await
            .expect_err("h2's failed install fails the run");

        assert_eq!(err.host.as_deref(), Some("h2"), "{err:?}");
        assert!(h3.commands().is_empty(), "{:?}", h3.commands());
        assert_eq!(err.completed(), ["h1"], "{err:?}");
    }

    #[tokio::test]
    async fn a_partial_uninstall_never_names_the_host_lost_to_its_reboot() {
        let (t1, _h1) = slmicro_target("h1", "", 0);
        let (t2, _h2) = slmicro_target_failing_reconnect("h2");
        let mut group = HostsGroup::new(vec![t1, t2], false);

        let err = perform_uninstall(&mut group, &["pkg-a".to_owned()], &mut Vec::new())
            .await
            .expect_err("a host lost to its reboot fails the run");

        assert_eq!(err.host.as_deref(), Some("h2"), "{err:?}");
        assert!(err.reason.contains("did not come back"), "{err:?}");
        assert_eq!(err.completed(), ["h1"], "{err:?}");
    }

    #[tokio::test]
    async fn an_install_that_failed_on_every_host_completed_on_none() {
        let (t1, _h1) = sles_target_with_exit("h1", "", 104);
        let (t2, _h2) = sles_target_with_exit("h2", "", 104);
        let mut group = HostsGroup::new(vec![t1, t2], false);

        let err = perform_install(&mut group, &["pkg-a".to_owned()], &mut Vec::new())
            .await
            .expect_err("both installs failed");

        // The summary names no single host, so "the group minus the failed
        // host" would claim both.
        assert!(err.host.is_none(), "{err:?}");
        assert!(err.completed().is_empty(), "{err:?}");
    }

    /// [`CancellingProvider`] stopping at the checkpoint on `h2` alone, so
    /// `h1`'s install passes its check.
    struct CancellingOnH2Provider;

    impl mtui_hosts::PlanProvider for CancellingOnH2Provider {
        fn doer(&self, role: &str, release: &str, transactional: bool) -> Result<Doer, HostError> {
            CancellingProvider.doer(role, release, transactional)
        }

        fn check(&self, _role: &str, _release: &str, _transactional: bool) -> Check {
            Box::new(|a: CheckArgs<'_>| {
                if a.hostname == "h2" {
                    Err(CheckFailure::cancelled("stopped at a checkpoint"))
                } else {
                    Ok(())
                }
            })
        }
    }

    #[tokio::test]
    async fn a_cancelled_install_completed_on_none() {
        let (t1, _h1) = sles_target("h1", "");
        let (t2, _h2) = sles_target("h2", "");
        let mut group = HostsGroup::new(vec![t1, t2], false);

        let err = perform_operation_with(
            &mut group,
            Op::Install,
            &["pkg-a".to_owned()],
            Arc::new(CancellingOnH2Provider),
            true,
            &mut Vec::new(),
        )
        .await
        .expect_err("h2 stopped at a checkpoint");

        assert!(err.is_cancelled(), "{err:?}");
        assert!(err.completed().is_empty(), "{err:?}");
    }

    #[tokio::test]
    async fn a_partial_prepare_names_the_host_it_completed_on() {
        // h1's prepare fails and it is not rebooted; h2 is prepared and rebooted.
        let (t1, _h1) = slmicro_target("h1", "", 1);
        let (t2, _h2) = slmicro_target("h2", "", 0);
        let mut group = HostsGroup::new(vec![t1, t2], false);

        let err = perform_prepare(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            false,
            false,
            false,
            &mut Vec::new(),
        )
        .await
        .expect_err("h1's prepare failed");

        assert_eq!(err.host.as_deref(), Some("h1"), "{err:?}");
        assert_eq!(err.completed(), ["h2"], "{err:?}");
    }

    #[tokio::test]
    async fn a_prepare_never_names_a_refused_or_lost_host_as_completed() {
        // h2 composes none of the list; h3 is prepared but never comes back.
        let x86 = SystemProduct::new("SL-Micro", "6.0", "x86_64");
        let arm = SystemProduct::new("SL-Micro", "6.0", "aarch64");
        let (t1, _h1) = composed_host("h1", x86.clone(), BTreeSet::new());
        let (t2, h2) = composed_host("h2", arm.clone(), BTreeSet::new());
        let (t3, _h3) = slmicro_target_failing_reconnect("h3");
        let mut group = HostsGroup::new(vec![t1, t2, t3], false);
        let repo = ComposingRepo::new(vec![(x86, names(&["pkg-a"])), (arm, names(&["pkg-z"]))]);

        let err = perform_prepare(
            &mut group,
            &repo,
            &["pkg-a".to_owned()],
            false,
            false,
            false,
            &mut Vec::new(),
        )
        .await
        .expect_err("a refused and a lost host fail the run");

        assert!(
            err.reason.contains("compose none") && err.reason.contains("did not come back"),
            "{err:?}"
        );
        assert!(
            !h2.commands()
                .iter()
                .any(|c| c.starts_with("LC_ALL=C transactional-update --continue -n pkg in")),
            "{:?}",
            h2.commands()
        );
        assert_eq!(err.completed(), ["h1"], "{err:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_prepare_cancelled_after_its_probe_completed_on_none() {
        // h1's probe dies and h2's lists pkg-a; the cancel lands while both
        // probes are in flight, so nothing is dispatched to h2 and the run
        // reports h1's failure rather than the cancel.
        let host = |name: &str, stdout: &str, exit: i16| {
            let conn = MockConnection::new(name)
                .with_default(CommandLog::new("", "", "", 0, 0))
                .with_response(
                    INSTALLED_PROBE.to_owned(),
                    CommandLog::new(INSTALLED_PROBE, stdout, "", exit, 0),
                )
                .with_run_delay(std::time::Duration::from_millis(10))
                .with_changing_boot_id();
            let handle = conn.clone();
            let mut t = Target::with_connection(name, TargetState::Enabled, Box::new(conn));
            t.set_system(
                System::new(
                    SystemProduct::new("SL-Micro", "6.0", "x86_64"),
                    BTreeSet::new(),
                    true,
                ),
                true,
            );
            (t, handle)
        };
        let (t1, _h1) = host("h1", "", 7);
        let (t2, h2) = host("h2", "pkg-a\n", 0);
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let token = group.cancel_token();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            token.cancel();
        });

        let err = perform_prepare(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            false,
            false,
            true,
            &mut Vec::new(),
        )
        .await
        .expect_err("a dead probe must not report success");

        assert!(!err.is_cancelled(), "{err:?}");
        assert_eq!(err.host.as_deref(), Some("h1"), "{err:?}");
        assert_eq!(
            h2.commands(),
            vec![INSTALLED_PROBE.to_owned()],
            "h2 was probed and nothing else"
        );
        assert!(err.completed().is_empty(), "{err:?}");
    }

    #[tokio::test]
    async fn a_downgrade_with_a_dead_probe_names_the_host_it_rolled_back() {
        let (t1, _h1) = sles_target("h1", "pkg-a = 1.0-1\n");
        let (t2, _h2) = sles_target_with_exit("h2", "", -1);
        let mut group = HostsGroup::new(vec![t1, t2], false);

        let err = perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            None,
            &mut Vec::new(),
        )
        .await
        .expect_err("h2's probe died");

        assert_eq!(err.reason, "package version probe failed");
        assert_eq!(err.completed(), ["h1"], "{err:?}");
    }

    /// A transactional SL-Micro target whose probe resolves `pkg-a = 1.0-1`
    /// and whose combined downgrade then exits `1`.
    fn slmicro_target_failing_its_downgrade(hostname: &str) -> (Target, MockConnection) {
        let combined_cmd = format!(
            "LC_ALL=C transactional-update --continue -n pkg in --force-resolution --oldpackage -y {}",
            quote_args(&["pkg-a=1.0-1"])
        );
        let conn = MockConnection::new(hostname)
            .with_default(CommandLog::new("", "pkg-a = 1.0-1\n", "", 0, 0))
            .with_response(
                combined_cmd.clone(),
                CommandLog::new(&combined_cmd, "", "", 1, 0),
            )
            .with_changing_boot_id();
        let handle = conn.clone();
        let mut t = Target::with_connection(hostname, TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SL-Micro", "6.0", "x86_64"),
                BTreeSet::new(),
                true,
            ),
            true,
        );
        (t, handle)
    }

    #[tokio::test]
    async fn a_downgrade_names_the_host_it_completed_on_past_a_failed_peer() {
        let (t1, h1) = slmicro_target("h1", "pkg-a = 1.0-1\n", 0);
        let (t2, h2) = slmicro_target_failing_its_downgrade("h2");
        let mut group = HostsGroup::new(vec![t1, t2], false);

        let err = perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            None,
            &mut Vec::new(),
        )
        .await
        .expect_err("h2's downgrade failed");

        assert_eq!(err.host.as_deref(), Some("h2"), "{err:?}");
        assert_eq!(err.reason, "downgrade command failed");
        assert!(
            h1.fired_commands()
                .iter()
                .any(|c| c.contains("systemctl reboot")),
            "h1 staged its downgrade and rebooted: {:?}",
            h1.fired_commands()
        );
        assert_eq!(err.completed(), ["h1"], "{err:?}");
        assert_eq!(
            downgrade_events(&h1),
            ["downgrade-sent:pkg-a", "downgrade:pkg-a"]
        );
        assert_eq!(downgrade_events(&h2), ["downgrade-sent:pkg-a"]);
    }

    /// A SLES host tracking `pkg-a` (the update ships 2.0-1) that answers
    /// [`pkg_a_query`] with `answer` and every other command with `default`.
    fn queried_host(
        name: &str,
        state: TargetState,
        default: CommandLog,
        answer: CommandLog,
    ) -> (Target, MockConnection) {
        let conn = MockConnection::new(name)
            .with_default(default)
            .with_response(pkg_a_query(), answer);
        let handle = conn.clone();
        let mut t = Target::with_connection(name, state, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        let mut pkg = mtui_types::package::Package::new("pkg-a");
        pkg.set_required(Some("2.0-1")).unwrap();
        t.set_packages(vec![pkg]);
        (t, handle)
    }

    /// A host that rolls `pkg-a` back to 1.0-1 and says so afterwards.
    fn rolled_back_host(name: &str) -> (Target, MockConnection) {
        queried_host(
            name,
            TargetState::Enabled,
            CommandLog::new("", "pkg-a = 1.0-1\n", "", 0, 0),
            CommandLog::new(pkg_a_query(), "pkg-a 1.0-1\n", "", 0, 0),
        )
    }

    #[tokio::test]
    async fn a_downgrade_whose_final_query_went_unanswered_is_not_verified() {
        // Both hosts answer the version probe and run the downgrade, but h2's
        // `rpm -q` afterwards exits non-zero with nothing on stdout.
        let (h1, h1_handle) = rolled_back_host("h1");
        let (h2, h2_handle) = queried_host(
            "h2",
            TargetState::Enabled,
            CommandLog::new("", "pkg-a = 1.0-1\n", "", 0, 0),
            CommandLog::new(pkg_a_query(), "", "", 1, 0),
        );
        let mut group = HostsGroup::new(vec![h1, h2], false);

        let (res, logs) = capture_logs(perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            None,
            &mut Vec::new(),
        ))
        .await;

        let err = res.expect_err("h2's state is unverified");
        assert_eq!(err.host.as_deref(), Some("h2"), "{err:?}");
        assert!(!logs.lines().any(|l| l == "done"), "{logs}");
        let unverified = logs
            .lines()
            .find(|l| l.contains("no package version query answered"))
            .unwrap_or_else(|| panic!("no warning about the unmeasured host: {logs}"));
        assert!(
            unverified.contains("h2") && !unverified.contains("h1"),
            "{unverified}"
        );
        assert_eq!(err.completed(), ["h1"], "{err:?}");
        assert!(
            h2_handle
                .commands()
                .iter()
                .any(|c| c.contains("--oldpackage")),
            "{:?}",
            h2_handle.commands()
        );
        assert_eq!(
            downgrade_events(&h1_handle),
            ["downgrade-sent:pkg-a", "downgrade:pkg-a"]
        );
        assert_eq!(downgrade_events(&h2_handle), ["downgrade-sent:pkg-a"]);
    }

    #[tokio::test]
    async fn an_unanswered_final_query_fails_a_host_no_downgrade_was_sent_to() {
        // h2's probe resolves no versions, so nothing is sent; its query after
        // the downgrade answers nothing either.
        let (h1, h1_handle) = rolled_back_host("h1");
        let (h2, h2_handle) = queried_host(
            "h2",
            TargetState::Enabled,
            CommandLog::new("", "", "", 0, 0),
            CommandLog::new(pkg_a_query(), "", "", 1, 0),
        );
        let mut group = HostsGroup::new(vec![h1, h2], false);

        let err = perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            None,
            &mut Vec::new(),
        )
        .await
        .expect_err("h2's state is unverified");

        assert_eq!(err.host.as_deref(), Some("h2"), "{err:?}");
        assert_eq!(err.completed(), ["h1"], "{err:?}");
        assert!(downgrade_events(&h2_handle).is_empty());
        assert_eq!(
            downgrade_events(&h1_handle),
            ["downgrade-sent:pkg-a", "downgrade:pkg-a"]
        );
    }

    #[tokio::test]
    async fn a_disabled_host_is_never_unmeasured() {
        // A disabled host runs nothing, so its query leaves `pkg-a` unchecked.
        let (h1, _) = rolled_back_host("h1");
        let (h2, _) = queried_host(
            "h2",
            TargetState::Disabled,
            CommandLog::new("", "", "", 0, 0),
            CommandLog::new(pkg_a_query(), "", "", 1, 0),
        );
        let mut group = HostsGroup::new(vec![h1, h2], false);

        let (res, logs) = capture_logs(perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            None,
            &mut Vec::new(),
        ))
        .await;

        res.expect("only the disabled host is unchecked");
        assert!(logs.lines().any(|l| l == "done"), "{logs}");
        assert!(
            group.get("h2").unwrap().packages()[0].current_check() == &VersionCheck::NotChecked,
            "the fixture leaves h2 unchecked"
        );
    }

    #[tokio::test]
    async fn a_downgrade_not_completed_names_the_host_that_did_roll_back() {
        // Both hosts ran the downgrade, but h2 still reports the update's
        // version afterwards.
        let packages = vec!["pkg-a".to_owned()];
        let query = format!(
            "LC_ALL=C rpm -q --queryformat \"%{{Name}} %{{Version}}-%{{Release}}\n\" {}",
            quote_args(&packages)
        );
        let host = |name: &str, current: &str| {
            let conn = MockConnection::new(name)
                .with_default(CommandLog::new("", "pkg-a = 1.0-1\n", "", 0, 0))
                .with_response(
                    query.clone(),
                    CommandLog::new(&query, format!("pkg-a {current}\n"), "", 0, 0),
                );
            let handle = conn.clone();
            let mut t = Target::with_connection(name, TargetState::Enabled, Box::new(conn));
            t.set_system(
                System::new(
                    SystemProduct::new("SLES", "15.5", "x86_64"),
                    BTreeSet::new(),
                    false,
                ),
                false,
            );
            let mut pkg = mtui_types::package::Package::new("pkg-a");
            pkg.set_required(Some("2.0-1")).unwrap();
            t.set_packages(vec![pkg]);
            (t, handle)
        };
        let (h1, h1_handle) = host("h1", "1.0-1");
        let (h2, h2_handle) = host("h2", "2.0-1");
        let mut group = HostsGroup::new(vec![h1, h2], false);

        let err = perform_downgrade(&mut group, &NoopRepo, &packages, None, &mut Vec::new())
            .await
            .expect_err("h2 is still at the update's version");

        assert_eq!(err.reason, "downgrade not completed");
        assert_eq!(err.completed(), ["h1"], "{err:?}");
        assert_eq!(
            downgrade_events(&h1_handle),
            ["downgrade-sent:pkg-a", "downgrade:pkg-a"]
        );
        assert_eq!(downgrade_events(&h2_handle), ["downgrade-sent:pkg-a"]);
    }

    /// Mutation caught: a checkpoint that spares the transactional hosts, or
    /// one placed before the version probe it must follow.
    #[tokio::test(start_paused = true)]
    async fn a_cancel_before_the_transaction_stops_every_host() {
        // The cancel lands during h2's 10ms version probe. h3's dead probe is
        // the verdict.
        let both = "pkg-a = 1.0-1\npkg-b = 1.0-1\n";
        let (t1, h1) = slmicro_target("h1", both, 0);
        let conn = MockConnection::new("h2")
            .with_default(CommandLog::new("", both, "", 0, 0))
            .with_run_delay(std::time::Duration::from_millis(10));
        let h2 = conn.clone();
        let mut t2 = Target::with_connection("h2", TargetState::Enabled, Box::new(conn));
        t2.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        let (t3, h3) = sles_target_with_exit("h3", "", -1);
        let mut group = HostsGroup::new(vec![t1, t2, t3], false);
        let token = group.cancel_token();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            token.cancel();
        });
        let packages = ["pkg-a".to_owned(), "pkg-b".to_owned()];

        let err = perform_downgrade(&mut group, &NoopRepo, &packages, None, &mut Vec::new())
            .await
            .expect_err("h3's probe died");

        assert_eq!(err.reason, "package version probe failed");
        assert!(
            h2.commands().contains(&downgrade_list_command(&packages)),
            "h2 was probed: {:?}",
            h2.commands()
        );
        for h in [&h1, &h2] {
            assert!(
                !h.commands().iter().any(|c| c.contains("--oldpackage")),
                "{:?}",
                h.commands()
            );
        }
        assert!(!rebooted(&h1), "{:?}", h1.fired_commands());
        assert!(err.completed().is_empty(), "{err:?}");
        for h in [&h1, &h2, &h3] {
            assert!(downgrade_events(h).is_empty(), "{:?}", downgrade_events(h));
        }
    }

    /// Mutation caught: the not-downgraded verdict outranking a cancel that
    /// stopped every host before its transaction.
    #[tokio::test]
    async fn a_cancelled_downgrade_of_a_loaded_update_is_a_cancel() {
        let packages = vec!["pkg-a".to_owned()];
        let query = format!(
            "LC_ALL=C rpm -q --queryformat \"%{{Name}} %{{Version}}-%{{Release}}\n\" {}",
            quote_args(&packages)
        );
        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("", "pkg-a = 1.0-1\n", "", 0, 0))
            .with_response(
                query.clone(),
                CommandLog::new(&query, "pkg-a 2.0-1\n", "", 0, 0),
            );
        let (mut t, h) = sles15_on("h1", conn);
        let mut pkg = mtui_types::package::Package::new("pkg-a");
        pkg.set_required(Some("2.0-1")).unwrap();
        t.set_packages(vec![pkg]);
        let mut group = HostsGroup::new(vec![t], false);
        group.cancel_token().cancel();

        let err = perform_downgrade(&mut group, &NoopRepo, &packages, None, &mut Vec::new())
            .await
            .expect_err("cancelled");

        assert!(err.is_cancelled(), "{err:?}");
        assert!(
            !h.commands().iter().any(|c| c.contains("--oldpackage")),
            "{:?}",
            h.commands()
        );
        assert!(
            downgrade_events(&h).is_empty(),
            "{:?}",
            downgrade_events(&h)
        );
    }

    #[tokio::test]
    async fn an_update_that_lost_a_host_names_the_peer_it_patched() {
        // h2's patch never ran, so nothing is rolled back and h1 stays patched.
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let group = || {
            let (t1, _, _) = sles_target_with_patch_exit("h1", &packages, 0);
            let (t2, _, _) = sles_target_with_patch_exit("h2", &packages, -1);
            HostsGroup::new(vec![t1, t2], false)
        };

        let res = perform_update(
            &mut group(),
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await;
        let Err(UpdateFailure::NotRun(e)) = res else {
            panic!("h2's lost patch is NotRun: {res:?}");
        };
        assert_eq!(e.host.as_deref(), Some("h2"), "{e:?}");
        assert_eq!(e.completed(), ["h1"], "{e:?}");

        let err = report
            .perform_update(
                &mut group(),
                UpdateOptions::default().noprepare().allow_removal(),
                &mut Vec::new(),
            )
            .await
            .expect_err("h2's patch never ran");
        assert_eq!(err.completed(), ["h1"], "{err:?}");
    }

    #[tokio::test]
    async fn an_update_whose_peer_could_not_probe_names_the_host_it_patched() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t1, _, _) = sles_target_with_patch_exit("h1", &packages, 0);
        let (t2, _, _) = sles_target_with_probe_failure("h2", &packages);
        let mut group = HostsGroup::new(vec![t1, t2], false);

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await;
        let Err(UpdateFailure::ProbeFailed(e)) = res else {
            panic!("h2's probe failure is ProbeFailed: {res:?}");
        };
        assert_eq!(e.host.as_deref(), Some("h2"), "{e:?}");
        assert_eq!(e.completed(), ["h1"], "{e:?}");
    }

    #[tokio::test]
    async fn an_update_that_lost_a_host_to_its_reboot_names_the_peer_that_came_back() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let group = || {
            let (t1, _) = slmicro_target("h1", "", 0);
            let (t2, _) = slmicro_reboot_failure("h2", RebootFault::Unreachable);
            HostsGroup::new(vec![t1, t2], false)
        };

        let res = perform_update(
            &mut group(),
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await;
        let Err(UpdateFailure::Reboot(e)) = res else {
            panic!("an unreachable host is Reboot: {res:?}");
        };
        assert_eq!(e.host.as_deref(), Some("h2"), "{e:?}");
        assert_eq!(e.completed(), ["h1"], "{e:?}");

        let err = report
            .perform_update(
                &mut group(),
                UpdateOptions::default().noprepare().allow_removal(),
                &mut Vec::new(),
            )
            .await
            .expect_err("h2 never came back");
        assert_eq!(err.completed(), ["h1"], "{err:?}");
    }

    /// `pkg-a`'s version query, as `package_check` issues it.
    fn pkg_a_query() -> String {
        format!(
            "LC_ALL=C rpm -q --queryformat \"%{{Name}} %{{Version}}-%{{Release}}\n\" {}",
            quote_args(&["pkg-a".to_owned()])
        )
    }

    /// How many version queries `handle` was sent: the pre-update baseline,
    /// then one more for a post-update check.
    fn version_queries(handle: &MockConnection) -> usize {
        handle
            .commands()
            .iter()
            .filter(|c| c.starts_with("LC_ALL=C rpm -q"))
            .count()
    }

    /// The `pkg-a` version `host`'s post-update check recorded, if one ran.
    fn after_version(group: &HostsGroup, host: &str) -> Option<String> {
        group
            .get(host)?
            .packages()
            .first()?
            .after()
            .map(ToString::to_string)
    }

    /// Whether `handle` was sent a reboot.
    fn rebooted(handle: &MockConnection) -> bool {
        handle
            .fired_commands()
            .iter()
            .any(|c| c.contains("systemctl reboot"))
    }

    /// A target carrying `pkg-a` whose every command passes and whose version
    /// query answers `1.0-1` before the patch and `2.0-1` after it, so a
    /// post-update check records that version. A transactional one is SL
    /// Micro, and its reboot takes.
    fn checked_target(hostname: &str, transactional: bool) -> (Target, MockConnection) {
        let query = pkg_a_query();
        let conn = MockConnection::new(hostname)
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_response(
                query.clone(),
                CommandLog::new(&query, "pkg-a 1.0-1\n", "", 0, 0),
            )
            .with_response_from(
                query.clone(),
                2,
                CommandLog::new(&query, "pkg-a 2.0-1\n", "", 0, 0),
            )
            .with_changing_boot_id();
        let handle = conn.clone();
        let mut t = Target::with_connection(hostname, TargetState::Enabled, Box::new(conn));
        let product = if transactional {
            SystemProduct::new("SL-Micro", "6.0", "x86_64")
        } else {
            SystemProduct::new("SLES", "15.5", "x86_64")
        };
        t.set_system(
            System::new(product, BTreeSet::new(), transactional),
            transactional,
        );
        t.set_packages(vec![mtui_types::package::Package::new("pkg-a")]);
        (t, handle)
    }

    /// The rendered `("slmicro", true)` patch command for `pkg-a`.
    fn slmicro_patch_command() -> String {
        WorkflowRegistry::default()
            .action_commands(Role::Update, "slmicro", true)
            .expect("slmicro has an updater")
            .render_command(
                &[
                    ("repa", repa_for("42", "7").as_str()),
                    ("packages", quote_args(&["pkg-a".to_owned()]).as_str()),
                ]
                .into_iter()
                .collect(),
            )
            .expect("safe substitution never fails")
    }

    /// [`slmicro_target_with_lost_update`] carrying `pkg-a`, so a version
    /// query sent to it after its patch shows in its command log.
    fn lost_update_target(hostname: &str) -> (Target, MockConnection) {
        let (mut t, handle) = slmicro_target_with_lost_update(hostname);
        t.set_packages(vec![mtui_types::package::Package::new("pkg-a")]);
        (t, handle)
    }

    #[tokio::test]
    async fn an_update_that_lost_a_host_reboots_and_names_the_transactional_peer_it_patched() {
        // h1's patch never ran, so nothing is rolled back; transactional h2's
        // patch passed, so its snapshot is activated rather than left staged.
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t1, h1) = lost_update_target("h1");
        let (t2, h2) = checked_target("h2", true);
        let mut group = HostsGroup::new(vec![t1, t2], false);

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await;
        let Err(UpdateFailure::NotRun(e)) = res else {
            panic!("h1's lost patch is NotRun: {res:?}");
        };
        assert!(rebooted(&h2), "{:?}", h2.fired_commands());
        assert_eq!(e.completed(), ["h2"], "{e:?}");
        assert_eq!(after_version(&group, "h2").as_deref(), Some("2.0-1"));
        assert_eq!(version_queries(&h2), 2, "{:?}", h2.commands());

        // h1 may still hold the package-manager lock: nothing follows its patch.
        assert!(!rebooted(&h1), "{:?}", h1.fired_commands());
        assert_eq!(
            h1.commands().last().map(String::as_str),
            Some(slmicro_patch_command().as_str()),
            "{:?}",
            h1.commands()
        );
        assert_eq!(after_version(&group, "h1"), None);
    }

    #[tokio::test]
    async fn an_update_that_lost_a_host_never_names_a_peer_lost_to_its_reboot() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t1, h1) = lost_update_target("h1");
        let (t2, h2) = checked_target("h2", true);
        let (mut t3, h3) = slmicro_reboot_failure("h3", RebootFault::Unreachable);
        t3.set_packages(vec![mtui_types::package::Package::new("pkg-a")]);
        let mut group = HostsGroup::new(vec![t1, t2, t3], false);

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await;
        let Err(UpdateFailure::NotRun(e)) = res else {
            panic!("h1's lost patch is NotRun: {res:?}");
        };
        assert!(rebooted(&h2) && rebooted(&h3), "{:?}", h3.fired_commands());
        assert!(
            e.reason.contains("h3: did not come back after the reboot"),
            "{e:?}"
        );
        assert_eq!(e.completed(), ["h2"], "{e:?}");
        assert_eq!(after_version(&group, "h2").as_deref(), Some("2.0-1"));
        assert_eq!(version_queries(&h3), 1, "{:?}", h3.commands());
        assert!(!rebooted(&h1), "{:?}", h1.fired_commands());
        for (host, build) in [("h2", Build::Update), ("h3", Build::Unknown)] {
            let log = group.get(host).unwrap().out();
            assert_eq!(log.build_of(log.len()), build, "{host}");
        }
    }

    /// A rollback would fire a second transaction at h1, whose first was never
    /// observed to end. h2 answers its version probe, so a rollback that did
    /// run would render `--oldpackage` on it.
    #[tokio::test]
    async fn a_peer_whose_reboot_did_not_take_beside_a_lost_host_rolls_nothing_back() {
        let mut report = crate::reports::SlReport::new(Config::default());
        seed_rrid_and_package(&mut report);
        let packages = report.get_package_list();
        let (t1, _) = lost_update_target("h1");
        let (t2, _) = slmicro_reboot_failure("h2", RebootFault::WentNowhere);
        let mut group = HostsGroup::new(vec![t1, t2], false);

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await;
        let Err(UpdateFailure::NotRun(e)) = res else {
            panic!("h1's lost patch is NotRun: {res:?}");
        };
        assert!(e.reason.contains("h2: never rebooted"), "{e:?}");
        assert!(e.completed().is_empty(), "{e:?}");

        let (t1, h1) = lost_update_target("h1");
        let (t2, h2) = slmicro_reboot_failure("h2", RebootFault::WentNowhere);
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let mut diagnostics = Vec::new();
        report
            .perform_update(
                &mut group,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut diagnostics,
            )
            .await
            .expect_err("h1's patch never ran");
        assert!(rebooted(&h2), "{:?}", h2.fired_commands());
        for (name, handle) in [("h1", &h1), ("h2", &h2)] {
            assert!(
                !handle.commands().iter().any(|c| c.contains("--oldpackage")),
                "{name}: {:?}",
                handle.commands()
            );
        }
        // The text and the rollback decision come from one rule. Neither mock
        // prints the cleanup marker, so neither host's cleanup is known.
        assert_eq!(
            degradations(&diagnostics),
            [
                "update did not complete on h1, h2; the test update repositories may still be \
                 configured on h1, h2 (their removal is not confirmed; remove later with \
                 `set_repo --remove`)"
            ]
        );
    }

    /// Unlike a lost host, a failed probe leaves no host whose patch result is
    /// unknown, so a reachable peer whose reboot did not take rolls back as it
    /// would on success. Only that peer: h1's probe failed, so its patch never
    /// ran and there is nothing on it to undo. h1 answers its version probe,
    /// so a rollback that reached it would render `--oldpackage` there.
    #[tokio::test]
    async fn a_peer_whose_reboot_did_not_take_beside_a_failed_probe_rolls_back_only_that_peer() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let group = || {
            let (t1, h1, update) = sles_target_with_probe_failure("h1", &packages);
            let (t2, h2) = slmicro_reboot_failure("h2", RebootFault::WentNowhere);
            (HostsGroup::new(vec![t1, t2], false), h1, h2, update)
        };
        let rolling_back = "update did not complete on h1, h2; rolling it back on h2; not on h1, \
                            which could not work out what to patch; the test update repositories \
                            are still configured on h1 (remove later with `set_repo --remove`)";

        let (mut g, h1, h2, update) = group();
        let mut diagnostics = Vec::new();
        report
            .perform_update(
                &mut g,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut diagnostics,
            )
            .await
            .expect_err("h1 could not work out what to patch");
        assert!(
            h2.commands().iter().any(|c| c.contains("--oldpackage")),
            "{:?}",
            h2.commands()
        );
        assert_eq!(
            h1.commands().last(),
            Some(&update),
            "nothing follows h1's failed probe: {:?}",
            h1.commands()
        );
        assert_eq!(lock_takes(&h1), 1, "the update's lock only");
        assert!(
            downgrade_events(&h1).is_empty(),
            "{:?}",
            h1.file_contents(HISTORY_LOG)
        );
        // The text and the rollback decision come from one rule.
        assert!(
            degradations(&diagnostics).contains(&rolling_back),
            "{diagnostics:?}"
        );

        let (mut g, ..) = group();
        let mut diagnostics = Vec::new();
        let res = perform_update(
            &mut g,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut diagnostics,
        )
        .await;
        let Err(UpdateFailure::RebootNotTaken(e, scope)) = res else {
            panic!("h2's reboot that did not take is RebootNotTaken: {res:?}");
        };
        assert!(e.reason.contains("h2: never rebooted"), "{e:?}");
        assert!(e.completed().is_empty(), "{e:?}");
        assert_eq!(scope.hosts(), &names(&["h2"]));
        assert_eq!(degradations(&diagnostics), [rolling_back]);
    }

    /// A rollback cannot reach h2, so it would revert h3 on behalf of a host it
    /// leaves as it is either way. h1 and h3 answer their version probes, so a
    /// rollback that did run would render `--oldpackage` on them.
    #[tokio::test]
    async fn a_peer_lost_to_its_reboot_beside_a_failed_probe_rolls_nothing_back() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let group = || {
            let (t1, h1, _) = sles_target_with_probe_failure("h1", &packages);
            let (t2, h2) = slmicro_reboot_failure("h2", RebootFault::Unreachable);
            let (t3, h3) = slmicro_target("h3", "pkg-a = 1.0-1\n", 0);
            (HostsGroup::new(vec![t1, t2, t3], false), [h1, h2, h3])
        };

        let (mut g, [_, _, h3]) = group();
        let res = perform_update(
            &mut g,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await;
        let Err(UpdateFailure::ProbeFailed(e)) = res else {
            panic!("an unreachable peer beside a failed probe is ProbeFailed: {res:?}");
        };
        assert!(e.reason.contains("h2: did not come back"), "{e:?}");
        assert!(rebooted(&h3), "{:?}", h3.fired_commands());
        assert_eq!(e.completed(), ["h3"], "{e:?}");

        let (mut g, handles) = group();
        report
            .perform_update(
                &mut g,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut Vec::new(),
            )
            .await
            .expect_err("h1 could not work out what to patch");
        for (name, handle) in ["h1", "h2", "h3"].into_iter().zip(&handles) {
            assert!(
                !handle.commands().iter().any(|c| c.contains("--oldpackage")),
                "{name}: {:?}",
                handle.commands()
            );
        }
    }

    #[tokio::test]
    async fn an_update_whose_peer_could_not_probe_reboots_and_checks_the_transactional_host() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t1, h1) = checked_target("h1", true);
        let (mut t2, h2, update) = sles_target_with_probe_failure("h2", &packages);
        t2.set_packages(vec![mtui_types::package::Package::new("pkg-a")]);
        let mut group = HostsGroup::new(vec![t1, t2], false);

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await;
        let Err(UpdateFailure::ProbeFailed(e)) = res else {
            panic!("h2's probe failure is ProbeFailed: {res:?}");
        };
        assert!(rebooted(&h1), "{:?}", h1.fired_commands());
        assert_eq!(e.completed(), ["h1"], "{e:?}");
        assert_eq!(after_version(&group, "h1").as_deref(), Some("2.0-1"));
        assert_eq!(
            h2.commands().last(),
            Some(&update),
            "nothing follows h2's failed probe: {:?}",
            h2.commands()
        );
    }

    #[tokio::test]
    async fn an_update_that_lost_a_host_checks_the_non_transactional_peer_it_patched() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t1, h1) = checked_target("h1", false);
        let (t2, _, _) = sles_target_with_patch_exit("h2", &packages, -1);
        let mut group = HostsGroup::new(vec![t1, t2], false);

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await;
        let Err(UpdateFailure::NotRun(e)) = res else {
            panic!("h2's lost patch is NotRun: {res:?}");
        };
        assert_eq!(e.completed(), ["h1"], "{e:?}");
        assert_eq!(after_version(&group, "h1").as_deref(), Some("2.0-1"));
        assert!(!rebooted(&h1), "{:?}", h1.fired_commands());
    }

    #[tokio::test]
    async fn an_update_that_lost_a_host_to_its_reboot_checks_the_peer_that_came_back() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t1, _) = checked_target("h1", true);
        let (mut t2, h2) = slmicro_reboot_failure("h2", RebootFault::Unreachable);
        t2.set_packages(vec![mtui_types::package::Package::new("pkg-a")]);
        let mut group = HostsGroup::new(vec![t1, t2], false);

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await;
        let Err(UpdateFailure::Reboot(e)) = res else {
            panic!("an unreachable host is Reboot: {res:?}");
        };
        assert_eq!(e.completed(), ["h1"], "{e:?}");
        assert_eq!(after_version(&group, "h1").as_deref(), Some("2.0-1"));
        assert_eq!(version_queries(&h2), 1, "{:?}", h2.commands());
    }

    /// The update script's last line, as its cleanup prints it.
    fn cleanup_line(outcome: &str) -> String {
        format!(
            "{}{outcome}\n",
            crate::update_workflow::checks::update::CLEANUP_MARKER
        )
    }

    /// An SL Micro host whose patch passes and prints `stdout`, then is lost
    /// to its reboot.
    fn slmicro_lost_after_patch(stdout: &str) -> (Target, MockConnection) {
        let patch = slmicro_patch_command();
        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("", "pkg-a = 1.0-1\n", "", 0, 0))
            .with_response(patch.clone(), CommandLog::new(&patch, stdout, "", 0, 0))
            .with_changing_boot_id()
            .failing_reconnect();
        let handle = conn.clone();
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SL-Micro", "6.0", "x86_64"),
                BTreeSet::new(),
                true,
            ),
            true,
        );
        (t, handle)
    }

    /// A SLES host whose patch exits `exit` after printing `stdout`, and whose
    /// checked `rr` answers `rr_exit`.
    fn sles_patch_then_rr(
        packages: &[String],
        exit: i16,
        stdout: &str,
        rr_exit: i16,
    ) -> (Target, MockConnection) {
        let patch = zypper_patch_command(packages);
        let rr = "zypper -n rr https://example/repo";
        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("", "pkg-a = 1.0-1\n", "", 0, 0))
            .with_response(patch.clone(), CommandLog::new(&patch, stdout, "", exit, 0))
            .with_response(rr, CommandLog::new(rr, "", "", rr_exit, 0));
        let handle = conn.clone();
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        (t, handle)
    }

    async fn update_noprepare(
        group: &mut HostsGroup,
        report: &SlReport,
        packages: &[String],
        diagnostics: &mut Vec<Diagnostic>,
    ) -> Result<(), UpdateFailure> {
        perform_update(
            group,
            report,
            packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare(),
            diagnostics,
        )
        .await
    }

    /// The script removed them from the running system, but the staged
    /// snapshot the reboot activates may still list them.
    #[tokio::test]
    async fn a_transactional_cleanup_that_reports_removed_stays_unknown() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t1, h1) = slmicro_lost_after_patch(&cleanup_line("removed"));
        let mut group = HostsGroup::new(vec![t1], false);
        let mut diagnostics = Vec::new();

        let res = update_noprepare(&mut group, &report, &packages, &mut diagnostics).await;
        let Err(UpdateFailure::Reboot(_)) = res else {
            panic!("an unreachable host is Reboot: {res:?}");
        };
        assert!(
            h1.commands()
                .iter()
                .any(|c| c.starts_with("zypper -n ar -cfGkn ")),
            "the add ran: {:?}",
            h1.commands()
        );
        assert_eq!(
            group.get("h1").unwrap().leftovers().test_repos,
            TestRepos::Unknown
        );
        assert_eq!(
            degradations(&diagnostics),
            [
                "update did not complete on h1; the test update repositories may still be \
                 configured on h1 (their removal is not confirmed; \
                 remove later with `set_repo --remove`)"
            ]
        );
    }

    #[tokio::test]
    async fn a_cleanup_that_reports_a_failed_removal_keeps_the_repositories_claimed() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t1, _) = slmicro_lost_after_patch(&cleanup_line("failed"));
        let mut group = HostsGroup::new(vec![t1], false);
        let mut diagnostics = Vec::new();

        update_noprepare(&mut group, &report, &packages, &mut diagnostics)
            .await
            .expect_err("h1 was lost to its reboot");
        assert_eq!(
            group.get("h1").unwrap().leftovers().test_repos,
            TestRepos::Configured
        );
        assert_eq!(
            degradations(&diagnostics),
            [
                "update did not complete on h1; the test update repositories are still configured \
                 on h1 (remove later with `set_repo --remove`)"
            ]
        );
    }

    /// The script exits at the probe guard, before its cleanup; its output
    /// carries no cleanup marker, so only the probe precedence keeps this
    /// from reading as "unknown".
    #[tokio::test]
    async fn a_failed_probe_keeps_the_repositories_claimed() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t1, _, _) = sles_target_with_probe_failure("h1", &packages);
        let mut group = HostsGroup::new(vec![t1], false);
        let mut diagnostics = Vec::new();

        let res = update_noprepare(&mut group, &report, &packages, &mut diagnostics).await;
        let Err(UpdateFailure::ProbeFailed(_)) = res else {
            panic!("h1's probe failed: {res:?}");
        };
        assert_eq!(
            group.get("h1").unwrap().leftovers().test_repos,
            TestRepos::Configured
        );
        assert_eq!(
            degradations(&diagnostics),
            [
                "update did not complete on h1; the test update repositories are still configured \
                 on h1 (remove later with `set_repo --remove`)"
            ]
        );
    }

    /// The patch failed, the cleanup still ran and said so, and the rollback
    /// returns before any removal of its own (no packages to downgrade).
    #[tokio::test]
    async fn a_failed_patch_whose_rollback_removes_nothing_trusts_the_cleanup_marker() {
        let mut report = report_with_rrid();
        report.base_mut().packages.clear();
        let packages = report.get_package_list();
        assert!(packages.is_empty());
        let (t1, h1) = sles_patch_then_rr(&packages, 104, &cleanup_line("removed"), 0);
        let mut group = HostsGroup::new(vec![t1], false);
        let mut diagnostics = Vec::new();

        report
            .perform_update(
                &mut group,
                UpdateOptions::default().noprepare(),
                &mut diagnostics,
            )
            .await
            .expect_err("h1's patch failed its check");
        assert!(
            !h1.commands().iter().any(|c| c.starts_with("zypper -n rr ")),
            "no checked removal ran: {:?}",
            h1.commands()
        );
        assert_eq!(
            group.get("h1").unwrap().leftovers().test_repos,
            TestRepos::Removed
        );
        assert_eq!(
            degradations(&diagnostics),
            ["update did not complete on h1; rolling it back"]
        );
    }

    /// Without a marker and with a rollback that removes nothing, the rolled
    /// back host is named once the rollback has run.
    #[tokio::test]
    async fn a_rollback_that_removes_nothing_names_an_unknown_cleanup_after_it_ran() {
        let mut report = report_with_rrid();
        report.base_mut().packages.clear();
        let packages = report.get_package_list();
        let (t1, _) = sles_patch_then_rr(&packages, 104, "", 0);
        let mut group = HostsGroup::new(vec![t1], false);
        let mut diagnostics = Vec::new();

        report
            .perform_update(
                &mut group,
                UpdateOptions::default().noprepare(),
                &mut diagnostics,
            )
            .await
            .expect_err("h1's patch failed its check");
        assert_eq!(
            group.get("h1").unwrap().leftovers().test_repos,
            TestRepos::Unknown
        );
        assert_eq!(
            degradations(&diagnostics),
            [
                "update did not complete on h1; rolling it back",
                "after the rollback, the test update repositories may still be configured on h1 \
                 (their removal is not confirmed; remove later with `set_repo --remove`)"
            ]
        );
    }

    /// The script's output was lost, so its cleanup is unknown; the rollback's
    /// checked removal settles it, and the mock's exit `0` is what zypper
    /// answers for a repository that is already gone. Observed with zypper
    /// 1.14.101: `zypper --non-interactive --root <empty tree> rr
    /// https://example.invalid/none` printed "Repository
    /// 'https://example.invalid/none' not found by alias, number or URI." and
    /// exited 0.
    #[tokio::test]
    async fn a_rollbacks_checked_removal_of_an_absent_repo_settles_an_unknown_cleanup() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t1, h1) = sles_patch_then_rr(&packages, 104, "", 0);
        let mut group = HostsGroup::new(vec![t1], false);

        report
            .perform_update(
                &mut group,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut Vec::new(),
            )
            .await
            .expect_err("h1's patch failed its check");
        assert!(
            h1.commands()
                .iter()
                .any(|c| c == "zypper -n rr https://example/repo"),
            "{:?}",
            h1.commands()
        );
        assert_eq!(
            group.get("h1").unwrap().leftovers().test_repos,
            TestRepos::Removed
        );
    }

    /// The cleanup said "removed", the rollback's checked removal then
    /// failed: the checked result wins.
    #[tokio::test]
    async fn a_failed_rollback_removal_re_raises_the_repositories() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t1, h1) = sles_patch_then_rr(&packages, 104, &cleanup_line("removed"), 7);
        let mut group = HostsGroup::new(vec![t1], false);

        report
            .perform_update(
                &mut group,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut Vec::new(),
            )
            .await
            .expect_err("h1's patch failed its check");
        assert!(
            h1.commands()
                .iter()
                .any(|c| c == "zypper -n rr https://example/repo"),
            "{:?}",
            h1.commands()
        );
        assert_eq!(
            group.get("h1").unwrap().leftovers().test_repos,
            TestRepos::Configured
        );
    }

    /// The yum script has no cleanup, so a lost one removed nothing.
    #[tokio::test]
    async fn a_lost_yum_update_keeps_the_repositories_claimed() {
        let mut report = report_with_rrid();
        report.base_mut().update_repos.insert(
            SystemProduct::new("rhel", "9", "x86_64"),
            "https://example/rhel".to_owned(),
        );
        let packages = report.get_package_list();
        let update = WorkflowRegistry::default()
            .action_commands(Role::Update, "YUM", false)
            .expect("yum has an updater")
            .render_command(
                &[
                    ("repa", repa_for("42", "7").as_str()),
                    ("packages", quote_args(&packages).as_str()),
                ]
                .into_iter()
                .collect(),
            )
            .expect("safe substitution never fails");
        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_response(update.clone(), CommandLog::new(&update, "", "", -1, 0));
        let handle = conn.clone();
        let mut t1 = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t1.set_system(
            System::new(
                SystemProduct::new("rhel", "9", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        let mut group = HostsGroup::new(vec![t1], false);
        let mut diagnostics = Vec::new();

        let res = update_noprepare(&mut group, &report, &packages, &mut diagnostics).await;
        let Err(UpdateFailure::NotRun(_)) = res else {
            panic!("h1's lost patch is NotRun: {res:?}");
        };
        assert!(
            handle.commands().contains(&update),
            "{:?}",
            handle.commands()
        );
        assert_eq!(
            group.get("h1").unwrap().leftovers().test_repos,
            TestRepos::Configured
        );
        assert_eq!(
            degradations(&diagnostics),
            [
                "update did not complete on h1; the test update repositories are still configured \
                 on h1 (remove later with `set_repo --remove`)"
            ]
        );
    }

    /// The degradation texts `perform_update` pushed.
    fn degradations(diagnostics: &[Diagnostic]) -> Vec<&str> {
        diagnostics
            .iter()
            .filter(|d| d.degradation)
            .map(|d| d.text.as_str())
            .collect()
    }

    #[tokio::test]
    async fn a_partial_update_keeps_the_test_repos_only_on_the_hosts_it_did_not_complete_on() {
        // Disabled h3 ran nothing, yet its empty exit-0 snapshot passes the
        // check: it is neither completed nor left unfinished.
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t1, _) = checked_target("h1", true);
        let (t2, _) = lost_update_target("h2");
        let (mut t3, h3) = checked_target("h3", true);
        t3.set_state(TargetState::Disabled);
        let mut group = HostsGroup::new(vec![t1, t2, t3], false);
        let repo = ComposingRepo::registering();
        let mut diagnostics = Vec::new();

        let res = perform_update(
            &mut group,
            &repo,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut diagnostics,
        )
        .await;
        let Err(UpdateFailure::NotRun(e)) = res else {
            panic!("h2's lost patch is NotRun: {res:?}");
        };
        assert!(h3.commands().is_empty(), "{:?}", h3.commands());
        assert_eq!(e.completed(), ["h1"], "{e:?}");
        assert_eq!(repo.ops_for("h1"), [RepoOp::Add, RepoOp::Remove]);
        assert_eq!(repo.ops_for("h2"), [RepoOp::Add]);
        assert_eq!(
            degradations(&diagnostics),
            [
                "update did not complete on h2; the test update repositories may still be \
                 configured on h2 (their removal is not confirmed; \
                 remove later with `set_repo --remove`)"
            ]
        );
    }

    #[tokio::test]
    async fn a_partial_update_runs_the_newpackage_step_on_the_hosts_it_completed_on() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t1, h1) = checked_target("h1", false);
        let (t2, h2, patch) = sles_target_with_patch_exit("h2", &packages, -1);
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let repo = ComposingRepo::default();
        let mut diagnostics = Vec::new();

        let res = perform_update(
            &mut group,
            &repo,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default()
                .noprepare()
                .newpackage()
                .allow_removal(),
            &mut diagnostics,
        )
        .await;
        let Err(UpdateFailure::NotRun(e)) = res else {
            panic!("h2's lost patch is NotRun: {res:?}");
        };
        assert_eq!(e.completed(), ["h1"], "{e:?}");
        let h1_cmds = h1.commands();
        let prepared = h1_cmds
            .iter()
            .position(|c| c.starts_with("LC_ALL=C zypper -n in -y -l"))
            .unwrap_or_else(|| panic!("no newpackage prepare on h1: {h1_cmds:?}"));
        let checked = h1_cmds
            .iter()
            .rposition(|c| c.starts_with("LC_ALL=C rpm -q"))
            .unwrap_or_else(|| panic!("no post-update check on h1: {h1_cmds:?}"));
        assert!(
            prepared < checked,
            "versions are read after it: {h1_cmds:?}"
        );
        assert_eq!(
            repo.ops_for("h1"),
            [RepoOp::Add, RepoOp::Add, RepoOp::Remove],
            "the update's add, the newpackage add, and the cleanup"
        );
        assert_eq!(repo.ops_for("h2"), [RepoOp::Add]);
        assert_eq!(h2.commands().last(), Some(&patch), "{:?}", h2.commands());
        assert!(
            !degradations(&diagnostics)
                .iter()
                .any(|d| d.contains("newpackage")),
            "{diagnostics:?}"
        );
    }

    #[tokio::test]
    async fn a_partial_update_names_its_unfinished_hosts_before_finishing_the_rest() {
        // The head of the output is what survives the MCP output cap.
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let prepare = "LC_ALL=C zypper -n in -y -l  pkg-a";
        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_response(prepare, CommandLog::new(prepare, "", "", 1, 0));
        let h1 = conn.clone();
        let mut t1 = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t1.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        let (t2, _, _) = sles_target_with_patch_exit("h2", &packages, -1);
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let mut diagnostics = Vec::new();

        let res = perform_update(
            &mut group,
            &ComposingRepo::registering(),
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default()
                .noprepare()
                .newpackage()
                .allow_removal(),
            &mut diagnostics,
        )
        .await;
        assert!(matches!(res, Err(UpdateFailure::NotRun(_))), "{res:?}");
        assert!(
            h1.commands().iter().any(|c| c == prepare),
            "{:?}",
            h1.commands()
        );
        let texts = degradations(&diagnostics);
        assert!(
            texts.len() == 2
                && texts[0]
                    == "update did not complete on h2; the test update repositories may still \
                        be configured on h2 (their removal is not confirmed; remove later \
                        with `set_repo --remove`)"
                && texts[1].starts_with("newpackage prepare after update failed"),
            "{texts:?}"
        );
    }

    #[tokio::test]
    async fn a_rolled_back_update_names_every_host_it_did_not_complete_on() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t1, _) = checked_target("h1", true);
        let (t2, _, _) = sles_target_with_patch_exit("h2", &packages, 104);
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let mut diagnostics = Vec::new();

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut diagnostics,
        )
        .await;
        assert!(matches!(res, Err(UpdateFailure::Check(..))), "{res:?}");
        assert_eq!(
            degradations(&diagnostics),
            ["update did not complete on h1, h2; rolling it back"]
        );
    }

    #[tokio::test]
    async fn a_failed_check_neither_reboots_nor_checks_the_peer_it_rolls_back() {
        // The rollback reverts h1, so activating its snapshot first
        // would boot it into packages that are about to be removed.
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t1, h1) = checked_target("h1", true);
        let (t2, _, _) = sles_target_with_patch_exit("h2", &packages, 104);
        let mut group = HostsGroup::new(vec![t1, t2], false);

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await;
        let Err(UpdateFailure::Check(e, _)) = res else {
            panic!("h2's failed patch is Check: {res:?}");
        };
        assert!(e.completed().is_empty(), "{e:?}");
        assert!(!rebooted(&h1), "{:?}", h1.fired_commands());
        assert_eq!(version_queries(&h1), 1, "{:?}", h1.commands());
        assert_eq!(after_version(&group, "h1"), None);
    }

    #[tokio::test]
    async fn an_update_rolled_back_after_a_failed_check_completed_on_none() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let group = || {
            let (t1, _, _) = sles_target_with_patch_exit("h1", &packages, 0);
            let (t2, _, _) = sles_target_with_patch_exit("h2", &packages, 104);
            HostsGroup::new(vec![t1, t2], false)
        };

        let res = perform_update(
            &mut group(),
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await;
        let Err(UpdateFailure::Check(e, _)) = res else {
            panic!("h2's failed patch is Check: {res:?}");
        };
        assert!(e.completed().is_empty(), "{e:?}");

        let err = report
            .perform_update(
                &mut group(),
                UpdateOptions::default().noprepare().allow_removal(),
                &mut Vec::new(),
            )
            .await
            .expect_err("h2's patch failed");
        assert!(err.completed().is_empty(), "{err:?}");
    }

    #[tokio::test]
    async fn an_update_rolled_back_after_a_reboot_not_taken_completed_on_none() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let group = || {
            let (t1, _) = slmicro_target("h1", "", 0);
            let (t2, _) = slmicro_reboot_failure("h2", RebootFault::WentNowhere);
            HostsGroup::new(vec![t1, t2], false)
        };

        let res = perform_update(
            &mut group(),
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await;
        let Err(UpdateFailure::RebootNotTaken(e, scope)) = res else {
            panic!("a reachable host that never rebooted is RebootNotTaken: {res:?}");
        };
        assert!(e.completed().is_empty(), "{e:?}");
        // h1 rebooted into the patch too, so the rollback must revert it.
        assert_eq!(scope.hosts(), &names(&["h1", "h2"]));

        let err = report
            .perform_update(
                &mut group(),
                UpdateOptions::default().noprepare().allow_removal(),
                &mut Vec::new(),
            )
            .await
            .expect_err("h2 never rebooted");
        assert!(err.completed().is_empty(), "{err:?}");
    }

    /// One `update` over h1 (composes `pkg-a`) + h2 (composes only `pkg-z`, so
    /// it is refused), returning the [`ComposingRepo`] that recorded every op
    /// and the captured logs.
    async fn update_over_one_refused_host(newpackage: bool) -> (ComposingRepo, String) {
        let (t1, _h1) = composed_host(
            "h1",
            SystemProduct::new("SL-Micro", "6.1", "x86_64"),
            BTreeSet::new(),
        );
        let (t2, _h2) = composed_host(
            "h2",
            SystemProduct::new("SL-Micro", "6.1", "aarch64"),
            BTreeSet::new(),
        );
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let repo = ComposingRepo::new(vec![
            (
                SystemProduct::new("SL-Micro", "6.1", "x86_64"),
                names(&["pkg-a"]),
            ),
            (
                SystemProduct::new("SL-Micro", "6.1", "aarch64"),
                names(&["pkg-z"]),
            ),
        ]);

        let (res, logs) = capture_logs(perform_update(
            &mut group,
            &repo,
            &["pkg-a".to_owned()],
            "42",
            "7",
            None,
            UpdateOptions {
                newpackage,
                allow_removal: true,
                ..UpdateOptions::default()
            },
            &mut Vec::new(),
        ))
        .await;

        assert!(
            matches!(res, Err(UpdateFailure::Excluded(_))),
            "res: {res:?}"
        );
        (repo, logs)
    }

    #[tokio::test]
    async fn perform_update_does_not_reconfigure_the_repos_of_the_host_it_excluded() {
        // The exclusion is reported to the operator as "this host was left out
        // of the update"; adding the test repo to it anyway (and removing it
        // again on the way out) makes that report false.
        let (repo, _logs) = update_over_one_refused_host(false).await;

        assert_eq!(
            repo.ops_for("h2"),
            vec![RepoOp::Remove],
            "the excluded host may only see the prepare's own removal"
        );
        // Arms the assertion above: excluding the whole group would satisfy it.
        assert_eq!(
            repo.ops_for("h1"),
            vec![RepoOp::Remove, RepoOp::Add, RepoOp::Remove],
            "the composing host still gets the update's add and cleanup"
        );
    }

    #[tokio::test]
    async fn perform_update_does_not_package_check_the_host_it_excluded() {
        // `package_check` queries and judges a host that drew no patch, the
        // same defect class as the lock/repo scoping above, one step later: an
        // excluded host earning an update-sanity warning for work it never
        // received.
        let (t1, _h1) = composed_host(
            "h1",
            SystemProduct::new("SL-Micro", "6.1", "x86_64"),
            BTreeSet::new(),
        );
        let (mut t2, h2) = composed_host(
            "h2",
            SystemProduct::new("SL-Micro", "6.1", "aarch64"),
            BTreeSet::new(),
        );
        t2.set_packages(vec![mtui_types::package::Package::new("pkg-a")]);
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let repo = ComposingRepo::new(vec![
            (
                SystemProduct::new("SL-Micro", "6.1", "x86_64"),
                names(&["pkg-a"]),
            ),
            (
                SystemProduct::new("SL-Micro", "6.1", "aarch64"),
                names(&["pkg-z"]),
            ),
        ]);

        let _ = perform_update(
            &mut group,
            &repo,
            &["pkg-a".to_owned()],
            "42",
            "7",
            None,
            UpdateOptions::default().allow_removal(),
            &mut Vec::new(),
        )
        .await;

        assert!(
            group.get("h2").unwrap().packages()[0].before().is_none(),
            "the excluded host must draw no package_check verdict"
        );
        assert!(
            h2.commands().iter().all(|c| !c.contains("rpm -q")),
            "the excluded host must issue no version-query command: {:?}",
            h2.commands()
        );
    }

    #[tokio::test]
    async fn perform_update_newpackage_does_not_strand_the_test_repo_on_the_excluded_host() {
        // `--newpackage` runs a *testing* prepare (repo `Add`) after the
        // update, and the cleanup that follows is scoped to the eligible set.
        // Group-wide, that add is the one op nothing ever removes: the excluded
        // host keeps the test repo forever (#409).
        let (repo, logs) = update_over_one_refused_host(true).await;

        assert_eq!(
            repo.ops_for("h2"),
            vec![RepoOp::Remove],
            "the newpackage prepare must not add the test repo to the excluded host"
        );
        // The other half of the scoping: the excluded host is out of the
        // prepare's package lists too, so it is not refused a second time for
        // the composition its exclusion already reported.
        assert!(
            !logs.contains("newpackage prepare after update failed"),
            "the excluded host must not fail the newpackage prepare it is not part of: {logs}"
        );
        // The reboot map is scoped too, so the excluded host draws no WARN for
        // a fan-out it was never in. The one that remains is the initial
        // group-wide prepare's, where h2 is in scope and genuinely refused.
        assert_eq!(
            logs.matches("skipping reboot").count(),
            1,
            "only the initial prepare may warn about h2's reboot: {logs}"
        );
        // Arms the assertion above, and pins that the second `Add` — the
        // newpackage prepare's — still happens where it belongs.
        assert_eq!(
            repo.ops_for("h1"),
            vec![RepoOp::Remove, RepoOp::Add, RepoOp::Add, RepoOp::Remove],
            "the composing host gets the update's add, the newpackage add, and the cleanup"
        );
    }

    /// A [`ComposingRepo`] that overwrites `contended`'s operation lockfile
    /// with another owner's line on every repo fan-out (idempotent).
    ///
    /// `update`'s embedded prepare takes the very group lock the update then
    /// takes again, so a foreign lock seeded before the call aborts the
    /// *prepare* and the update's own lock is never reached. The prepare's repo
    /// fan-out runs between the two acquisitions, which is exactly where a
    /// competing owner claims the host in production.
    struct ContendingRepo {
        composed: HashMap<SystemProduct, BTreeSet<String>>,
        contended: MockConnection,
        ops: std::sync::Mutex<Vec<(String, RepoOp)>>,
    }

    impl ContendingRepo {
        fn new(entries: Vec<(SystemProduct, BTreeSet<String>)>, contended: MockConnection) -> Self {
            Self {
                composed: entries.into_iter().collect(),
                contended,
                ops: std::sync::Mutex::default(),
            }
        }

        fn ops_for(&self, host: &str) -> Vec<RepoOp> {
            self.ops
                .lock()
                .unwrap()
                .iter()
                .filter(|(h, _)| h == host)
                .map(|(_, op)| *op)
                .collect()
        }
    }

    #[async_trait::async_trait]
    impl SetRepo for ContendingRepo {
        async fn set_repo(&self, target: &mut Target, operation: RepoOp) {
            self.ops
                .lock()
                .unwrap()
                .push((target.hostname().to_owned(), operation));
            let _ = self
                .contended
                .clone()
                .with_file(TARGET_LOCK_PATH, b"1700000000:otheruser:99999".to_vec());
        }

        fn composition(&self) -> Option<&HashMap<SystemProduct, BTreeSet<String>>> {
            Some(&self.composed)
        }
    }

    #[tokio::test]
    async fn perform_update_names_a_host_claimed_during_its_prepare_as_a_lock_failure() {
        let (t1, h1) = composed_host(
            "h1",
            SystemProduct::new("SL-Micro", "6.1", "x86_64"),
            BTreeSet::new(),
        );
        let mut group = HostsGroup::new(vec![t1], false);
        let repo = ContendingRepo::new(
            vec![(
                SystemProduct::new("SL-Micro", "6.1", "x86_64"),
                names(&["pkg-a"]),
            )],
            h1.clone(),
        );

        let res = perform_update(
            &mut group,
            &repo,
            &["pkg-a".to_owned()],
            "42",
            "7",
            None,
            UpdateOptions::default().allow_removal(),
            &mut Vec::new(),
        )
        .await;

        let Err(UpdateFailure::LockFailed(e)) = res else {
            panic!("a host claimed after the prepare is a lock failure: {res:?}");
        };
        let reason = e.to_string();
        assert!(reason.contains("Hosts locked"), "{reason}");
        assert!(
            reason.contains("left in place (see `list_history`)"),
            "a prepare ran first, so its packages stay: {reason}"
        );
        assert!(!was_patched(&h1), "{:?}", h1.commands());
    }

    #[tokio::test]
    async fn perform_update_survives_a_contended_lock_on_the_host_it_excluded() {
        // `update_lock` fails closed on *any* member of the group, so a refused
        // host left in it hands one contended lock the power to abort the
        // update for every peer that does compose it.
        let (t1, h1) = composed_host(
            "h1",
            SystemProduct::new("SL-Micro", "6.1", "x86_64"),
            BTreeSet::new(),
        );
        let (t2, h2) = composed_host(
            "h2",
            SystemProduct::new("SL-Micro", "6.1", "aarch64"),
            BTreeSet::new(),
        );
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let repo = ContendingRepo::new(
            vec![
                (
                    SystemProduct::new("SL-Micro", "6.1", "x86_64"),
                    names(&["pkg-a"]),
                ),
                (
                    SystemProduct::new("SL-Micro", "6.1", "aarch64"),
                    names(&["pkg-z"]),
                ),
            ],
            h2.clone(),
        );

        let res = perform_update(
            &mut group,
            &repo,
            &["pkg-a".to_owned()],
            "42",
            "7",
            None,
            UpdateOptions::default().allow_removal(),
            &mut Vec::new(),
        )
        .await;

        assert!(
            was_patched(&h1),
            "the eligible peer must still be patched: {:?}",
            h1.commands()
        );
        assert!(
            matches!(res, Err(UpdateFailure::Excluded(_))),
            "the excluded host's contention is not the group's verdict: {res:?}"
        );
        // The foreign line is still there, so nothing unlocked a host this run
        // never locked.
        assert_eq!(
            h2.file_contents(TARGET_LOCK_PATH).as_deref(),
            Some(&b"1700000000:otheruser:99999"[..]),
            "the excluded host's foreign lock must be left alone"
        );
    }

    #[tokio::test]
    async fn perform_update_newpackage_ignores_the_excluded_host_stale_stderr() {
        // Between the update and the `--newpackage` prepare the only group-wide
        // step left is `package_check`'s `rpm -q`, so its stderr is the excluded
        // host's whole `last*` record by then. The prepare's post-fan-out scan
        // reads exactly that record; group-wide it turns one rpm warning on a
        // host the fan-out skipped into "failed to set issue repo" and aborts
        // the prepare for the peer that is eligible.
        let (t1, h1) = composed_host(
            "h1",
            SystemProduct::new("SL-Micro", "6.1", "x86_64"),
            BTreeSet::new(),
        );
        // A `with_default`, not a scripted `rpm -q`: the refused host runs no
        // command at all before `package_check`, so its `last*` is empty until
        // then either way, and this does not depend on the query's exact
        // wording.
        let conn = MockConnection::new("h2")
            .with_default(CommandLog::new(
                "",
                "pkg-z 1-1\n",
                "warning: found bdb Packages database",
                0,
                0,
            ))
            .with_changing_boot_id();
        let mut t2 = Target::with_connection("h2", TargetState::Enabled, Box::new(conn));
        t2.set_system(
            System::new(
                SystemProduct::new("SL-Micro", "6.1", "aarch64"),
                BTreeSet::new(),
                true,
            ),
            true,
        );
        t2.set_packages(vec![mtui_types::package::Package::new("pkg-z")]);
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let repo = ComposingRepo::new(vec![
            (
                SystemProduct::new("SL-Micro", "6.1", "x86_64"),
                names(&["pkg-a"]),
            ),
            (
                SystemProduct::new("SL-Micro", "6.1", "aarch64"),
                names(&["pkg-z"]),
            ),
        ]);

        let (res, logs) = capture_logs(perform_update(
            &mut group,
            &repo,
            &["pkg-a".to_owned()],
            "42",
            "7",
            Some("SUSE:Maintenance:42:7"),
            UpdateOptions::default().newpackage().allow_removal(),
            &mut Vec::new(),
        ))
        .await;

        assert!(
            matches!(res, Err(UpdateFailure::Excluded(_))),
            "res: {res:?}"
        );
        let rows = String::from_utf8(h1.file_contents(HISTORY_LOG).expect("rows")).unwrap();
        let verbs: Vec<&str> = rows
            .lines()
            .map(|l| l.splitn(3, ':').nth(2).unwrap_or_default())
            .collect();
        assert_eq!(
            verbs,
            [
                "prepare:SUSE:Maintenance:42:7:pkg-a",
                "update:SUSE:Maintenance:42:7:pkg-a",
                "prepare:SUSE:Maintenance:42:7:pkg-a",
            ],
            "the --newpackage prepare names the update too: {rows:?}"
        );
        // Not the op sequence: the repo fan-out runs *before* the scan, so h1
        // gets its `Add` either way and only the install behind it is lost.
        assert!(
            !logs.contains("newpackage prepare after update failed"),
            "one rpm warning on the excluded host must not fail the prepare: {logs}"
        );
        let installs = h1
            .commands()
            .iter()
            // Anchored: the updater script body contains `pkg in` too.
            .filter(|c| c.starts_with("LC_ALL=C transactional-update --continue -n pkg in -l"))
            .count();
        assert_eq!(
            installs,
            2,
            "the eligible peer keeps both installs (initial prepare + newpackage): {:?}",
            h1.commands()
        );
    }

    #[tokio::test]
    async fn perform_update_newpackage_survives_a_contended_lock_on_the_host_it_excluded() {
        // The `--newpackage` prepare takes its own operation lock. Group-wide
        // and fail-closed, so the excluded host's contention aborted it before
        // its repo fan-out and the eligible peer never got the post-update
        // testing repo it exists to add.
        let (t1, h1) = composed_host(
            "h1",
            SystemProduct::new("SL-Micro", "6.1", "x86_64"),
            BTreeSet::new(),
        );
        let (t2, h2) = composed_host(
            "h2",
            SystemProduct::new("SL-Micro", "6.1", "aarch64"),
            BTreeSet::new(),
        );
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let repo = ContendingRepo::new(
            vec![
                (
                    SystemProduct::new("SL-Micro", "6.1", "x86_64"),
                    names(&["pkg-a"]),
                ),
                (
                    SystemProduct::new("SL-Micro", "6.1", "aarch64"),
                    names(&["pkg-z"]),
                ),
            ],
            h2.clone(),
        );

        let res = perform_update(
            &mut group,
            &repo,
            &["pkg-a".to_owned()],
            "42",
            "7",
            None,
            UpdateOptions::default().newpackage().allow_removal(),
            &mut Vec::new(),
        )
        .await;

        assert!(
            matches!(res, Err(UpdateFailure::Excluded(_))),
            "the excluded host's contention is not the group's verdict: {res:?}"
        );
        assert_eq!(
            repo.ops_for("h1"),
            vec![RepoOp::Remove, RepoOp::Add, RepoOp::Add, RepoOp::Remove],
            "the second `Add` is the newpackage prepare's; without it the lock aborted"
        );
        assert_eq!(
            repo.ops_for("h2"),
            vec![RepoOp::Remove],
            "and the excluded host is still left as the initial prepare found it"
        );
        // Nothing unlocked a host this run never locked.
        assert_eq!(
            h2.file_contents(TARGET_LOCK_PATH).as_deref(),
            Some(&b"1700000000:otheruser:99999"[..]),
            "the excluded host's foreign lock must be left alone"
        );
        assert!(
            was_patched(&h1),
            "the eligible peer must still be patched: {:?}",
            h1.commands()
        );
    }

    #[tokio::test]
    async fn perform_update_ignores_a_missing_updater_on_the_host_it_excluded() {
        // `build_update_maps` resolved an updater for every host and only then
        // dropped the refused ones, so a refused host with no supported updater
        // failed the whole group with `MissingUpdater` — the peers it was
        // excluded to spare included.
        let (t1, h1) = composed_host(
            "h1",
            SystemProduct::new("SL-Micro", "6.1", "x86_64"),
            BTreeSet::new(),
        );
        // Unknown release, so no updater doer resolves — and non-transactional,
        // so `build_reboot_map`'s pre-lock preparer scan skips it and the
        // prepare gets far enough to refuse it for its composition instead.
        let conn = MockConnection::new("h2").with_default(CommandLog::new("", "", "", 0, 0));
        let h2 = conn.clone();
        let mut t2 = Target::with_connection("h2", TargetState::Enabled, Box::new(conn));
        t2.set_system(
            System::new(
                SystemProduct::new("gentoo", "1", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let repo = ComposingRepo::new(vec![
            (
                SystemProduct::new("SL-Micro", "6.1", "x86_64"),
                names(&["pkg-a"]),
            ),
            (
                SystemProduct::new("gentoo", "1", "x86_64"),
                names(&["pkg-z"]),
            ),
        ]);

        let res = perform_update(
            &mut group,
            &repo,
            &["pkg-a".to_owned()],
            "42",
            "7",
            None,
            UpdateOptions::default().allow_removal(),
            &mut Vec::new(),
        )
        .await;

        assert!(
            was_patched(&h1),
            "the eligible peer must still be patched: {:?}",
            h1.commands()
        );
        assert!(
            !h2.commands().iter().any(|c| c.contains(":p=42:7")),
            "no updater command may reach the excluded host: {:?}",
            h2.commands()
        );
        assert!(
            matches!(res, Err(UpdateFailure::Excluded(_))),
            "an updater the update never needed must not fail the group: {res:?}"
        );
    }

    /// A cancel that lands while the probe fan-out is in flight must stop at
    /// the post-probe checkpoint, dispatching nothing.
    ///
    /// Deterministic without a wall clock: under `start_paused` the runtime
    /// advances the timer only when every task is idle. The probe starts at 0ms
    /// and completes at 10ms; the canceller fires at 5ms, so the fan-out itself
    /// is never gated (gating one would leave a host's stale `last*` snapshot
    /// sailing through the checks) and the checkpoint after it is what stops
    /// the flow.
    ///
    /// This replaces the retired
    /// `prepare_cancelled_mid_loop_records_only_the_dispatched_packages`. That
    /// test pinned "the history row names only the dispatched subset", which is
    /// not re-pinned here: with prepare all-or-nothing per host, a partially
    /// applied prepare has no producer and the property ceases to exist.
    #[tokio::test(start_paused = true)]
    async fn prepare_installed_only_cancel_after_the_probe_dispatches_nothing() {
        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_run_delay(std::time::Duration::from_millis(10))
            .with_changing_boot_id();
        let handle = conn.clone();
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SL-Micro", "6.0", "x86_64"),
                BTreeSet::new(),
                true,
            ),
            true,
        );
        let mut group = HostsGroup::new(vec![t], false);
        let token = group.cancel_token();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            token.cancel();
        });

        let err = perform_prepare(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned(), "pkg-b".to_owned()],
            false,
            false,
            true,
            &mut Vec::new(),
        )
        .await
        .expect_err("a cancelled prepare reports an error");
        assert!(err.is_cancelled(), "must be flagged as a cancel: {err:?}");

        assert_eq!(
            handle.commands(),
            vec![INSTALLED_PROBE.to_owned()],
            "the probe ran and nothing else did"
        );
        assert!(
            !handle
                .fired_commands()
                .iter()
                .any(|c| c.contains("systemctl reboot")),
            "nothing was staged: {:?}",
            handle.fired_commands()
        );
        assert!(
            handle.file_contents(HISTORY_LOG).is_none(),
            "nothing dispatched, so no row"
        );
    }

    /// Builds an enabled *transactional* target whose release resolves to "11"
    /// (`sle-studioonsite`) — a `(release, transactional)` key with no
    /// preparer/downgrader doer, so `build_reboot_map` fails and the flow takes
    /// its missing-doer early-return.
    fn missing_doer_target(hostname: &str) -> Target {
        let conn = MockConnection::new(hostname).with_default(CommandLog::new("", "", "", 0, 0));
        let mut t = Target::with_connection(hostname, TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("sle-studioonsite", "11", "x86_64"),
                BTreeSet::new(),
                true,
            ),
            true,
        );
        t
    }

    #[tokio::test]
    async fn perform_prepare_surfaces_missing_preparer() {
        // No preparer doer for this key makes `build_reboot_map` fail, so
        // prepare returns Err rather than swallowing.
        let mut group = HostsGroup::new(vec![missing_doer_target("h1")], false);
        let res = perform_prepare(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            false,
            false,
            false,
            &mut Vec::new(),
        )
        .await;
        let err = res.expect_err("missing preparer must surface as Err");
        assert!(
            err.reason.contains("missing preparer"),
            "reason: {}",
            err.reason
        );
        assert!(
            err.reason
                .contains("h1 (sle-studioonsite 11, transactional)"),
            "the host and its key must be named: {}",
            err.reason
        );
    }

    #[tokio::test]
    async fn perform_prepare_names_every_unresolved_transactional_host() {
        // Every unresolved host is named, not just the first — and the abort
        // happens before any lock, repo change or dispatched command.
        let repo = RecordingRepo::default();
        let mut conns = Vec::new();
        let mut targets = Vec::new();
        for h in ["h1", "h2"] {
            let conn = MockConnection::new(h).with_default(CommandLog::new("", "", "", 0, 0));
            conns.push(conn.clone());
            let mut t = Target::with_connection(h, TargetState::Enabled, Box::new(conn));
            t.set_system(
                System::new(
                    SystemProduct::new("sle-studioonsite", "11", "x86_64"),
                    BTreeSet::new(),
                    true,
                ),
                true,
            );
            targets.push(t);
        }
        let mut group = HostsGroup::new(targets, false);
        let res = perform_prepare(
            &mut group,
            &repo,
            &["pkg-a".to_owned()],
            false,
            false,
            false,
            &mut Vec::new(),
        )
        .await;
        let err = res.expect_err("missing preparer must surface as Err");
        assert!(
            err.reason.contains(
                "missing preparer: h1 (sle-studioonsite 11, transactional); \
                 h2 (sle-studioonsite 11, transactional)"
            ),
            "reason: {}",
            err.reason
        );
        assert!(
            repo.ops.lock().unwrap().is_empty(),
            "abort before any repo change"
        );
        for (h, c) in ["h1", "h2"].into_iter().zip(&conns) {
            assert!(c.commands().is_empty(), "{h} dispatched nothing");
            assert_no_lock_taken(c, h);
        }
    }

    #[tokio::test]
    async fn perform_downgrade_names_every_unresolved_transactional_host() {
        // Mirrors the prepare multi-host abort: all hosts named, nothing
        // dispatched.
        let repo = RecordingRepo::default();
        let mut conns = Vec::new();
        let mut targets = Vec::new();
        for h in ["h1", "h2"] {
            let conn = MockConnection::new(h).with_default(CommandLog::new("", "", "", 0, 0));
            conns.push(conn.clone());
            let mut t = Target::with_connection(h, TargetState::Enabled, Box::new(conn));
            t.set_system(
                System::new(
                    SystemProduct::new("sle-studioonsite", "11", "x86_64"),
                    BTreeSet::new(),
                    true,
                ),
                true,
            );
            targets.push(t);
        }
        let mut group = HostsGroup::new(targets, false);
        let res = perform_downgrade(
            &mut group,
            &repo,
            &["pkg-a".to_owned()],
            None,
            &mut Vec::new(),
        )
        .await;
        let err = res.expect_err("missing downgrader must surface as Err");
        assert!(
            err.reason.contains(
                "missing downgrader: h1 (sle-studioonsite 11, transactional); \
                 h2 (sle-studioonsite 11, transactional)"
            ),
            "reason: {}",
            err.reason
        );
        assert!(
            repo.ops.lock().unwrap().is_empty(),
            "abort before any repo change"
        );
        for (h, c) in ["h1", "h2"].into_iter().zip(&conns) {
            assert!(c.commands().is_empty(), "{h} dispatched nothing");
            assert_no_lock_taken(c, h);
        }
    }

    /// Builds an enabled *transactional* target with no parsed system, so
    /// `workflow_key` resolves nothing and the label reads "unrecognised product".
    fn unparsed_transactional_target(hostname: &str) -> (Target, MockConnection) {
        let conn = MockConnection::new(hostname).with_default(CommandLog::new("", "", "", 0, 0));
        let handle = conn.clone();
        let mut t = Target::with_connection(hostname, TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("unknown", "", ""),
                BTreeSet::new(),
                false,
            ),
            true,
        );
        (t, handle)
    }

    #[tokio::test]
    async fn perform_prepare_names_a_transactional_host_without_a_parsed_system() {
        // No key at all: the early abort still names the host instead of
        // failing it key-less after locking.
        let (t, h1) = unparsed_transactional_target("h1");
        let mut group = HostsGroup::new(vec![t], false);
        let repo = RecordingRepo::default();
        let res = perform_prepare(
            &mut group,
            &repo,
            &["pkg-a".to_owned()],
            false,
            false,
            false,
            &mut Vec::new(),
        )
        .await;
        let err = res.expect_err("an unparsed transactional host must abort prepare");
        assert!(
            err.reason
                .contains("missing preparer: h1 (unrecognised product, transactional)"),
            "reason: {}",
            err.reason
        );
        assert!(h1.commands().is_empty(), "nothing dispatched");
        assert!(repo.ops.lock().unwrap().is_empty(), "no repo change");
        assert_no_lock_taken(&h1, "h1");
    }

    #[tokio::test]
    async fn perform_downgrade_names_a_transactional_host_without_a_parsed_system() {
        let (t, h1) = unparsed_transactional_target("h1");
        let mut group = HostsGroup::new(vec![t], false);
        let repo = RecordingRepo::default();
        let res = perform_downgrade(
            &mut group,
            &repo,
            &["pkg-a".to_owned()],
            None,
            &mut Vec::new(),
        )
        .await;
        let err = res.expect_err("an unparsed transactional host must abort downgrade");
        assert!(
            err.reason
                .contains("missing downgrader: h1 (unrecognised product, transactional)"),
            "reason: {}",
            err.reason
        );
        assert!(h1.commands().is_empty(), "nothing dispatched");
        assert_no_lock_taken(&h1, "h1");
        assert!(repo.ops.lock().unwrap().is_empty(), "no repo change");
    }

    #[tokio::test]
    async fn perform_prepare_surfaces_per_host_command_failure() {
        // The failure is returned, not just logged.
        let (t, _h) = sles_target_with_exit("h1", "", 104);
        let mut group = HostsGroup::new(vec![t], false);
        let res = perform_prepare(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            false,
            false,
            false,
            &mut Vec::new(),
        )
        .await;
        let err = res.expect_err("a non-zero prepare command exit must surface as Err");
        assert_eq!(err.host.as_deref(), Some("h1"));
    }

    #[tokio::test]
    async fn perform_downgrade_surfaces_missing_downgrader() {
        let mut group = HostsGroup::new(vec![missing_doer_target("h1")], false);
        let res = perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            None,
            &mut Vec::new(),
        )
        .await;
        let err = res.expect_err("missing downgrader must surface as Err");
        assert!(
            err.reason.contains("missing downgrader"),
            "reason: {}",
            err.reason
        );
        assert!(
            err.reason
                .contains("h1 (sle-studioonsite 11, transactional)"),
            "the host and its key must be named: {}",
            err.reason
        );
    }

    #[tokio::test]
    async fn perform_install_surfaces_a_missing_installer() {
        // No installer doer for this key, so the template runs nothing at all.
        // Reporting Ok here is what made `install` print "install completed"
        // for hosts it never touched.
        let mut group = HostsGroup::new(vec![missing_doer_target("h1")], false);
        let err = perform_install(&mut group, &["pkg-a".to_owned()], &mut Vec::new())
            .await
            .expect_err("a missing installer must not report success");
        assert!(
            err.reason.contains("Missing Installer"),
            "reason: {}",
            err.reason
        );
        // The bare error names only the role and release, and a host whose
        // product never parsed has no release.
        assert!(
            err.reason.contains("h1"),
            "the offending host must be named: {}",
            err.reason
        );
        assert!(
            err.reason
                .contains("h1 (sle-studioonsite 11, transactional)"),
            "the key must name the transactional half too: {}",
            err.reason
        );
    }

    #[tokio::test]
    async fn perform_install_names_the_unresolvable_host_and_product() {
        // An unparsed system yields `MissingInstaller { release: "" }`, whose
        // Display is "Missing Installer for " — nothing actionable.
        let conn = MockConnection::new("h2").with_default(CommandLog::new("", "", "", 0, 0));
        let t = Target::with_connection("h2", TargetState::Enabled, Box::new(conn));
        let (ok, _h) = sles_target("h1", "");
        let mut group = HostsGroup::new(vec![ok, t], false);

        let err = perform_install(&mut group, &["pkg-a".to_owned()], &mut Vec::new())
            .await
            .expect_err("an unresolvable host aborts the group");

        assert!(err.reason.contains("h2"), "reason: {}", err.reason);
        assert!(
            err.reason.contains("unrecognised product"),
            "reason: {}",
            err.reason
        );
        assert!(
            err.reason.contains("no host was touched"),
            "reason: {}",
            err.reason
        );
        // h1 resolves fine, so it must not be blamed.
        assert!(!err.reason.contains("h1 ("), "reason: {}", err.reason);
        assert!(
            err.reason.contains("no installer command for"),
            "reason: {}",
            err.reason
        );
    }

    #[tokio::test]
    async fn perform_uninstall_names_the_unresolvable_host_and_product() {
        let conn = MockConnection::new("h2").with_default(CommandLog::new("", "", "", 0, 0));
        let t = Target::with_connection("h2", TargetState::Enabled, Box::new(conn));
        let (ok, _h) = sles_target("h1", "");
        let mut group = HostsGroup::new(vec![ok, t], false);

        let err = perform_uninstall(&mut group, &["pkg-a".to_owned()], &mut Vec::new())
            .await
            .expect_err("an unresolvable host aborts the group");

        assert!(
            err.reason.contains("no uninstaller command for h2"),
            "reason: {}",
            err.reason
        );
        assert!(!err.reason.contains("h1 ("), "reason: {}", err.reason);
    }

    #[tokio::test]
    async fn perform_install_ignores_stderr_on_a_clean_exit() {
        // `transactional-update` and `yum` write progress and warnings to stderr
        // on a successful run. Treating any stderr as failure would fail every
        // SL Micro install.
        let conn = MockConnection::new("h1").with_default(CommandLog::new(
            "t-u",
            "",
            "warning: chatty",
            0,
            0,
        ));
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SL-Micro", "6.0", "x86_64"),
                BTreeSet::new(),
                true,
            ),
            true,
        );
        let mut group = HostsGroup::new(vec![t], false);

        assert!(
            perform_install(&mut group, &["pkg-a".to_owned()], &mut Vec::new())
                .await
                .is_ok(),
            "stderr alone on a zero exit is not a failure"
        );
    }

    #[tokio::test]
    async fn perform_install_runs_the_installer_command() {
        let (t, handle) = sles_target("h1", "");
        let mut group = HostsGroup::new(vec![t], false);
        perform_install(&mut group, &["pkg-a".to_owned()], &mut Vec::new())
            .await
            .expect("a clean install");
        assert_eq!(handle.commands(), vec!["LC_ALL=C zypper -n in -y -l pkg-a"]);
    }

    #[tokio::test]
    async fn perform_uninstall_runs_the_uninstaller_command() {
        let (t, handle) = sles_target("h1", "");
        let mut group = HostsGroup::new(vec![t], false);
        perform_uninstall(&mut group, &["pkg-a".to_owned()], &mut Vec::new())
            .await
            .expect("a clean uninstall");
        assert_eq!(handle.commands(), vec!["LC_ALL=C zypper -n rm pkg-a"]);
    }

    #[tokio::test]
    async fn install_is_recorded_until_an_uninstall_removes_it() {
        let (t, _h) = sles_target("h1", "");
        let mut group = HostsGroup::new(vec![t], false);
        let pkgs = ["pkg-a".to_owned(), "pkg-b".to_owned()];
        perform_install(&mut group, &pkgs, &mut Vec::new())
            .await
            .expect("a clean install");
        assert_eq!(group.get("h1").unwrap().leftovers().installed, pkgs);
        perform_uninstall(&mut group, &pkgs[..1], &mut Vec::new())
            .await
            .expect("a clean uninstall");
        assert_eq!(group.get("h1").unwrap().leftovers().installed, ["pkg-b"]);
    }

    fn applied(rrid: &str, packages: &[String], applied: Applied) -> Option<AppliedUpdate> {
        Some(AppliedUpdate {
            rrid: Some(rrid.to_owned()),
            packages: packages.to_vec(),
            applied,
        })
    }

    #[tokio::test]
    async fn an_update_is_recorded_as_applied_until_a_downgrade_completes() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t, _h, _) = sles_target_with_patch_exit("h1", &packages, 0);
        let mut group = HostsGroup::new(vec![t], false);

        perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            Some("SUSE:Maintenance:42:7"),
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await
        .expect("a clean update");
        assert_eq!(
            group.get("h1").unwrap().leftovers().applied,
            applied("SUSE:Maintenance:42:7", &packages, Applied::Confirmed)
        );

        perform_downgrade(&mut group, &report, &packages, None, &mut Vec::new())
            .await
            .expect("a clean downgrade");
        assert!(group.get("h1").unwrap().leftovers().is_empty());
    }

    #[tokio::test]
    async fn a_failed_patch_is_recorded_as_partly_applied_and_a_probe_failure_not_at_all() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t1, _, _) = sles_target_with_patch_exit("h1", &packages, 0);
        let (t2, _, _) = sles_target_with_patch_exit("h2", &packages, 104);
        let (t3, _, _) = sles_target_with_probe_failure("h3", &packages);
        let mut group = HostsGroup::new(vec![t1, t2, t3], false);

        perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            Some("SUSE:Maintenance:42:7"),
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await
        .expect_err("h2's patch failed");

        let left = |h: &str| group.get(h).unwrap().leftovers().applied;
        let id = "SUSE:Maintenance:42:7";
        assert_eq!(left("h1"), applied(id, &packages, Applied::Confirmed));
        assert_eq!(left("h2"), applied(id, &packages, Applied::Partly));
        assert_eq!(left("h3"), None);
    }

    /// A forced abort drops the future while the patch runs.
    #[tokio::test(start_paused = true)]
    async fn an_update_aborted_during_the_patch_is_recorded_as_partly_applied() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let patch = zypper_patch_command(&packages);
        let blocked = |name: &str| {
            let conn = MockConnection::new(name)
                .with_default(CommandLog::new("", "pkg-a = 1.0-1\n", "", 0, 0))
                .with_blocking_command(patch.clone(), Arc::new(tokio::sync::Notify::new()));
            sles15_on(name, conn)
        };
        let (t1, h1) = blocked("h1");
        let (t2, h2) = blocked("h2");
        let (mut off, h3) = blocked("h3");
        off.set_state(TargetState::Disabled);
        let mut group = HostsGroup::new(vec![t1, t2, off], false);
        group.get_mut("h2").unwrap().note_update_applied(
            Some("SUSE:Maintenance:42:7"),
            &["pkg-z".to_owned()],
            Applied::Confirmed,
        );

        let mut diagnostics = Vec::new();
        let update = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            Some("SUSE:Maintenance:42:7"),
            UpdateOptions::default().noprepare().allow_removal(),
            &mut diagnostics,
        );
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(60), update)
                .await
                .is_err(),
            "the patch must still run when the update is dropped"
        );
        for h in [&h1, &h2] {
            assert_eq!(h.commands().last(), Some(&patch));
        }
        assert!(h3.commands().is_empty(), "{:?}", h3.commands());

        let left = |h: &str| group.get(h).unwrap().leftovers().applied;
        let id = "SUSE:Maintenance:42:7";
        assert_eq!(left("h1"), applied(id, &packages, Applied::Partly));
        let mut both = packages.clone();
        both.push("pkg-z".to_owned());
        assert_eq!(left("h2"), applied(id, &both, Applied::Confirmed));
        assert_eq!(left("h3"), None);
    }

    #[tokio::test]
    async fn a_probe_failure_leaves_an_earlier_applied_update_as_it_was() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let id = "SUSE:Maintenance:42:7";
        let earlier = [
            (Some(id), Applied::Partly),
            (Some("SUSE:Maintenance:1:1"), Applied::Confirmed),
            (None, Applied::Confirmed),
        ];
        for (rrid, how) in earlier {
            let (mut t, _, _) = sles_target_with_probe_failure("h1", &packages);
            t.note_update_applied(rrid, &["pkg-z".to_owned()], how);
            let before = t.leftovers().applied;
            let mut group = HostsGroup::new(vec![t], false);

            let err = perform_update(
                &mut group,
                &report,
                &packages,
                "42",
                "7",
                Some(id),
                UpdateOptions::default().noprepare().allow_removal(),
                &mut Vec::new(),
            )
            .await
            .expect_err("the probe failed");

            assert!(matches!(err, UpdateFailure::ProbeFailed(_)), "{err:?}");
            assert_eq!(group.get("h1").unwrap().leftovers().applied, before);
        }
    }

    /// A disabled host runs nothing, yet its exit-0 snapshot passes the check.
    #[tokio::test]
    async fn an_update_is_not_recorded_as_applied_on_a_disabled_host() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t1, _, _) = sles_target_with_patch_exit("h1", &packages, 0);
        let (mut off, h2, _) = sles_target_with_patch_exit("h2", &packages, 0);
        off.set_state(TargetState::Disabled);
        let mut group = HostsGroup::new(vec![t1, off], false);

        perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            Some("SUSE:Maintenance:42:7"),
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await
        .expect("a clean update on the enabled host");

        assert!(h2.commands().is_empty(), "{:?}", h2.commands());
        let left = |h: &str| group.get(h).unwrap().leftovers().applied;
        let id = "SUSE:Maintenance:42:7";
        assert_eq!(left("h1"), applied(id, &packages, Applied::Confirmed));
        assert_eq!(left("h2"), None);
    }

    #[tokio::test]
    async fn a_completed_rollback_clears_the_applied_update() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t1, h1, _) = sles_target_with_patch_exit("h1", &packages, 0);
        let (t2, _, _) = sles_target_with_patch_exit("h2", &packages, 104);
        let mut group = HostsGroup::new(vec![t1, t2], false);

        report
            .perform_update(
                &mut group,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut Vec::new(),
            )
            .await
            .expect_err("h2's patch failed");

        assert!(
            h1.commands().iter().any(|c| c.contains("--oldpackage")),
            "the rollback ran: {:?}",
            h1.commands()
        );
        assert_eq!(group.leftovers().len(), 0, "{:?}", group.leftovers());
    }

    /// A cancel landing while the patch runs (past the last checkpoint) must
    /// not abort the rollback of the failed update.
    /// Mutation caught: dropping `suspend_cancellation`, which lets the
    /// downgrade's own checkpoint stop the recovery before anything is sent;
    /// and dropping the token's restore, which loses the cancel.
    #[tokio::test]
    async fn a_cancel_during_the_patch_still_rolls_back_every_host() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let patch = zypper_patch_command(&packages);
        let token = HostsGroup::new(Vec::new(), false).cancel_token();
        let host = |name: &str| {
            let conn = MockConnection::new(name)
                .with_default(CommandLog::new("", "pkg-a = 1.0-1\n", "", 0, 0))
                .with_response(
                    patch.clone(),
                    CommandLog::new(patch.clone(), "", "", 104, 0),
                )
                .with_cancel_on_command(patch.clone(), token.clone());
            sles15_on(name, conn)
        };
        let (t1, h1) = host("h1");
        let (t2, h2) = host("h2");
        let mut group = HostsGroup::new(vec![t1, t2], false);
        group.set_cancel_token(token);

        report
            .perform_update(
                &mut group,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut Vec::new(),
            )
            .await
            .expect_err("the patch failed on both hosts");

        assert!(
            group.cancel_requested(),
            "the cancel landed and is restored"
        );
        for h in [&h1, &h2] {
            assert!(
                h.commands()
                    .iter()
                    .any(|c| c.contains("--oldpackage") && !c.contains("--dry-run")),
                "the rollback was sent: {:?}",
                h.commands()
            );
        }
    }

    #[tokio::test]
    async fn a_downgrade_not_completed_keeps_the_update_on_that_host() {
        let packages = vec!["pkg-a".to_owned()];
        let query = format!(
            "LC_ALL=C rpm -q --queryformat \"%{{Name}} %{{Version}}-%{{Release}}\n\" {}",
            quote_args(&packages)
        );
        let host = |name: &str, current: &str| {
            let conn = MockConnection::new(name)
                .with_default(CommandLog::new("", "pkg-a = 1.0-1\n", "", 0, 0))
                .with_response(
                    query.clone(),
                    CommandLog::new(&query, format!("pkg-a {current}\n"), "", 0, 0),
                );
            let mut t = Target::with_connection(name, TargetState::Enabled, Box::new(conn));
            t.set_system(
                System::new(
                    SystemProduct::new("SLES", "15.5", "x86_64"),
                    BTreeSet::new(),
                    false,
                ),
                false,
            );
            let mut pkg = mtui_types::package::Package::new("pkg-a");
            pkg.set_required(Some("2.0-1")).unwrap();
            t.set_packages(vec![pkg]);
            t.note_update_applied(Some("S:M:1:2"), &packages, Applied::Confirmed);
            t
        };
        let (t3, _) = slmicro_target_failing_its_downgrade("h3");
        let mut group = HostsGroup::new(vec![host("h1", "1.0-1"), host("h2", "2.0-1"), t3], false);
        group.get_mut("h3").unwrap().note_update_applied(
            Some("S:M:1:2"),
            &packages,
            Applied::Confirmed,
        );

        perform_downgrade(&mut group, &NoopRepo, &packages, None, &mut Vec::new())
            .await
            .expect_err("h2 is still at the update's version and h3's downgrade failed");

        let left = |h: &str| group.get(h).unwrap().leftovers().applied;
        assert_eq!(left("h1"), None);
        assert_eq!(
            left("h2"),
            applied("S:M:1:2", &packages, Applied::Confirmed)
        );
        assert_eq!(
            left("h3"),
            applied("S:M:1:2", &packages, Applied::Confirmed)
        );
    }

    #[tokio::test]
    async fn a_prepare_is_recorded_until_an_uninstall_removes_it() {
        let pkgs = ["pkg-a".to_owned(), "pkg-b".to_owned()];
        let (t1, _h1) = sles_target("h1", "");
        let (t2, _h2) = sles_target_with_exit("h2", "", 104);
        let mut group = HostsGroup::new(vec![t1, t2], false);

        perform_prepare(
            &mut group,
            &NoopRepo,
            &pkgs,
            false,
            false,
            false,
            &mut Vec::new(),
        )
        .await
        .expect_err("h2's prepare failed");
        assert_eq!(group.get("h1").unwrap().leftovers().prepared, pkgs);
        assert!(group.get("h2").unwrap().leftovers().is_empty());

        perform_uninstall(&mut group, &pkgs[..1], &mut Vec::new())
            .await
            .expect_err("h2's uninstall fails too");
        assert_eq!(group.get("h1").unwrap().leftovers().prepared, ["pkg-b"]);
    }

    const RW: (&str, &str, bool) = ("SLES", "15.5", false);
    const RO: (&str, &str, bool) = ("SL-Micro", "6.0", true);
    const YUM: (&str, &str, bool) = ("rhel", "9", false);
    const LOCKED: &str = "System management is locked by the application with pid 4242 (zypper).";

    /// What zypper prints when it skips repository `broken` and goes on.
    const SKIPPED_OUT: &str = "Warning: Skipping repository 'broken' because of the above error.\n\
                               Loading repository data...\n";
    const SKIPPED_ERR: &str = "Problem retrieving files from 'broken'.\n\
                               [broken|http://127.0.0.1:1/] Failed to retrieve new repository metadata.\n\
                               History:\n - [|] Error trying to read from 'http://127.0.0.1:1/'\n\n\
                               Please see the above error message for a hint.\n\
                               Some of the repositories have not been refreshed because of an error.\n";

    /// Prepares `pkg-a` on one `product` host whose install ends in `exit`;
    /// the result, what is recorded as prepared, whether it rebooted, and the
    /// diagnostics.
    async fn prepare_ending_in(
        product: (&str, &str, bool),
        exit: i16,
        stdout: &str,
        stderr: &str,
    ) -> (Result<(), UpdateError>, Vec<String>, bool, Vec<Diagnostic>) {
        let (name, version, transactional) = product;
        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("", stdout, stderr, exit, 0))
            .with_changing_boot_id();
        let handle = conn.clone();
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new(name, version, "x86_64"),
                BTreeSet::new(),
                transactional,
            ),
            transactional,
        );
        let mut group = HostsGroup::new(vec![t], false);
        let mut diagnostics = Vec::new();
        let res = perform_prepare(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            false,
            false,
            false,
            &mut diagnostics,
        )
        .await;
        assert!(
            handle.commands().iter().any(|c| c.contains("pkg-a")),
            "the prepare was sent: {:?}",
            handle.commands()
        );
        let prepared = group.get("h1").unwrap().leftovers().prepared;
        (res, prepared, rebooted(&handle), diagnostics)
    }

    #[tokio::test]
    async fn a_prepare_that_skipped_a_repository_succeeds_and_says_so() {
        // The marker check must not read the skipped repository's error either.
        let marked = SKIPPED_ERR.replace("Error trying", "Error: trying");
        for (exit, stderr) in [
            (106, SKIPPED_ERR),
            (102, SKIPPED_ERR),
            (106, marked.as_str()),
            (106, ""),
        ] {
            let (res, prepared, _, diagnostics) =
                prepare_ending_in(RW, exit, SKIPPED_OUT, stderr).await;
            assert!(res.is_ok(), "exit {exit}: {res:?}");
            assert_eq!(prepared, ["pkg-a"], "exit {exit}");
            assert_eq!(
                diagnostics,
                [Diagnostic::degradation(
                    "zypper skipped repository broken of h1 during the prepare because of an \
                     error, so nothing was installed from there"
                )],
                "exit {exit}"
            );
        }
        let two = format!(
            "{SKIPPED_OUT}Warning: Skipping repository 'b'\x1b[31mad' because of the above error.\n"
        );
        let (_, _, _, diagnostics) = prepare_ending_in(RW, 106, &two, "").await;
        assert!(
            diagnostics[0]
                .text
                .contains("skipped repositories broken, b'ad of h1"),
            "{diagnostics:?}"
        );
        let (res, _, _, diagnostics) = prepare_ending_in(RW, 106, "", "").await;
        assert!(res.is_ok(), "{res:?}");
        assert!(
            diagnostics[0].text.contains("skipped a repository of h1"),
            "{diagnostics:?}"
        );
    }

    #[tokio::test]
    async fn a_skipped_repository_excuses_no_other_stderr() {
        let after = format!("{SKIPPED_ERR}something else went wrong\n");
        let marked = SKIPPED_ERR.replace("Error trying", "Error: trying");
        for (exit, stderr, reason) in [
            (106, after.as_str(), "prepare command failed"),
            (106, "something else went wrong\n", "prepare command failed"),
            (8, marked.as_str(), "RPM Error"),
            (8, SKIPPED_ERR, "prepare command failed"),
        ] {
            let (res, prepared, _, diagnostics) =
                prepare_ending_in(RW, exit, SKIPPED_OUT, stderr).await;
            assert_eq!(res.unwrap_err().reason, reason, "exit {exit}");
            assert_eq!(prepared, ["pkg-a"], "exit {exit}");
            assert_eq!(diagnostics.len(), 1, "exit {exit}: {diagnostics:?}");
        }
        // It explains a package not found, too.
        let (res, prepared, _, diagnostics) =
            prepare_ending_in(RW, 104, SKIPPED_OUT, "Some of the repositories have not been refreshed because of an error.\nNo provider of 'pkg-a' found.\n").await;
        assert!(res.is_err() && prepared.is_empty(), "{res:?} {prepared:?}");
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    }

    /// `transactional-update` flattens zypper's exit, so its stderr is all there is to judge.
    #[tokio::test]
    async fn a_repository_skipped_on_a_transactional_host_still_fails_it() {
        let (res, _, _, diagnostics) = prepare_ending_in(RO, 0, SKIPPED_OUT, SKIPPED_ERR).await;
        assert_eq!(res.unwrap_err().reason, "prepare command failed");
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
    }

    /// A `product` host whose system language is French: it answers each
    /// `(command, exit, French stderr, English stderr)` in English under
    /// `LC_ALL=C` only.
    fn french_host(
        (name, version, transactional): (&str, &str, bool),
        answers: &[(&str, i16, &str, &str)],
    ) -> (Target, MockConnection) {
        let mut conn = MockConnection::new("h1").with_changing_boot_id();
        for (command, exit, french, english) in answers {
            for (command, stderr) in [
                ((*command).to_owned(), french),
                (format!("LC_ALL=C {command}"), english),
            ] {
                let log = CommandLog::new(&command, "", *stderr, *exit, 0);
                conn = conn.with_response(command, log);
            }
        }
        let handle = conn.clone();
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        let product = SystemProduct::new(name, version, "x86_64");
        t.set_system(
            System::new(product, BTreeSet::new(), transactional),
            transactional,
        );
        (t, handle)
    }

    #[tokio::test]
    async fn a_prepare_that_skipped_a_repository_succeeds_in_any_language() {
        let french = "Plusieurs dépôts n'ont pas été rafraichis à cause d'une erreur.\n";
        let (t, _) = french_host(
            RW,
            &[("zypper -n in -y -l  pkg-a", 106, french, SKIPPED_ERR)],
        );
        let mut group = HostsGroup::new(vec![t], false);
        perform_prepare(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            false,
            false,
            false,
            &mut Vec::new(),
        )
        .await
        .expect("zypper only skipped a repository");
    }

    #[tokio::test]
    async fn an_error_marker_fails_an_install_in_any_language() {
        for (product, command) in [
            (RW, "zypper -n in -y -l pkg-a"),
            (RO, "transactional-update -n pkg install pkg-a"),
        ] {
            let (t, handle) =
                french_host(product, &[(command, 0, "Erreur : boom\n", "Error: boom\n")]);
            let mut group = HostsGroup::new(vec![t], false);
            let err = perform_install(&mut group, &["pkg-a".to_owned()], &mut Vec::new())
                .await
                .expect_err("the host reported an error");
            assert_eq!(err.reason, "RPM Error", "{command}");
            assert!(!rebooted(&handle), "{command}");
        }
    }

    #[tokio::test]
    async fn a_transactional_prepare_with_an_error_marker_is_not_rebooted_in_any_language() {
        let command = "transactional-update --continue -n pkg in -l  pkg-a";
        let (t, handle) = french_host(RO, &[(command, 0, "Erreur : boom\n", "Error: boom\n")]);
        let mut group = HostsGroup::new(vec![t], false);
        perform_prepare(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            false,
            false,
            false,
            &mut Vec::new(),
        )
        .await
        .expect_err("the host reported an error");
        assert!(!rebooted(&handle), "{:?}", handle.fired_commands());
    }

    #[tokio::test]
    async fn a_reset_with_nothing_staged_is_recognised_in_any_language() {
        let (t, _) = french_host(
            RO,
            &[
                (TRANSACTIONAL_REFRESH, 1, "échec", "failed"),
                (
                    "transactional-update -n rollback",
                    1,
                    "L'instantané actif est déjà l'instantané par défaut.\n",
                    "Active snapshot is already default snapshot.\n",
                ),
            ],
        );
        let mut group = HostsGroup::new(vec![t], false);
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let err = perform_downgrade(&mut group, &report, &packages, None, &mut Vec::new())
            .await
            .expect_err("the refresh failed");
        assert!(err.reason.ends_with(": nothing was staged"), "{err:?}");
    }

    #[tokio::test]
    async fn a_repository_skipped_by_both_prepares_is_reported_once() {
        let (t, _h) = sles_target_with_exit("h1", SKIPPED_OUT, 106);
        let mut group = HostsGroup::new(vec![t], false);
        let mut diagnostics = Vec::new();
        for _ in 0..2 {
            perform_prepare(
                &mut group,
                &NoopRepo,
                &["pkg-a".to_owned()],
                false,
                false,
                false,
                &mut diagnostics,
            )
            .await
            .expect("only a repository was skipped");
        }
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    }

    /// A forced abort drops the future while the install command runs.
    #[tokio::test(start_paused = true)]
    async fn a_prepare_aborted_during_its_command_is_recorded() {
        const PREPARE: &str = "LC_ALL=C zypper -n in -y -l  pkg-a";
        const INSTALLED: &str = "rpm -qa --qf '%{NAME}\\n'";
        let pkgs = ["pkg-a".to_owned()];
        for installed_only in [false, true] {
            let blocked = |name: &str| {
                let conn = MockConnection::new(name)
                    .with_default(CommandLog::new("", "", "", 0, 0))
                    .with_response(INSTALLED, CommandLog::new(INSTALLED, "pkg-a\n", "", 0, 0))
                    .with_blocking_command(PREPARE, Arc::new(tokio::sync::Notify::new()));
                sles15_on(name, conn)
            };
            let (t1, h1) = blocked("h1");
            let (mut t2, h2) = blocked("h2");
            t2.note_prepared(&["pkg-z".to_owned()]);
            let (mut off, h3) = blocked("off");
            off.set_state(TargetState::Disabled);
            // No parsed system: it has a package list but gets no command.
            let conn = MockConnection::new("keyless");
            let h4 = conn.clone();
            let keyless = Target::with_connection("keyless", TargetState::Enabled, Box::new(conn));
            let mut group = HostsGroup::new(vec![t1, t2, off, keyless], false);
            let mut diagnostics = Vec::new();
            let prepare = perform_prepare(
                &mut group,
                &NoopRepo,
                &pkgs,
                false,
                false,
                installed_only,
                &mut diagnostics,
            );
            assert!(
                tokio::time::timeout(std::time::Duration::from_secs(60), prepare)
                    .await
                    .is_err(),
                "the install must still run when the prepare is dropped"
            );
            for h in [&h1, &h2] {
                assert_eq!(h.commands().last().map(String::as_str), Some(PREPARE));
            }
            assert!(h3.commands().is_empty(), "{:?}", h3.commands());
            assert!(!h4.commands().iter().any(|c| c.contains("pkg-a")));

            let left = |h: &str| group.get(h).unwrap().leftovers().prepared;
            if installed_only {
                assert!(left("h1").is_empty(), "{:?}", left("h1"));
                assert_eq!(left("h2"), ["pkg-z"]);
            } else {
                assert_eq!(left("h1"), pkgs);
                assert_eq!(left("h2"), ["pkg-a", "pkg-z"]);
            }
            assert!(left("off").is_empty(), "{:?}", left("off"));
            assert!(left("keyless").is_empty(), "{:?}", left("keyless"));
        }
    }

    #[tokio::test]
    async fn a_prepare_that_installed_nothing_leaves_the_earlier_records_as_they_were() {
        let pkgs = ["pkg-a".to_owned(), "pkg-b".to_owned()];
        let (mut t1, _h1) = sles_target_with_exit("h1", "", 104);
        t1.note_prepared(&["pkg-a".to_owned(), "pkg-z".to_owned()]);
        t1.note_installed(&["pkg-b".to_owned()]);
        t1.note_update_applied(Some("S:M:1:2"), &["pkg-a".to_owned()], Applied::Confirmed);
        let before = t1.leftovers();
        let (mut t2, _h2) = sles_target("h2", "");
        t2.note_prepared(&["pkg-a".to_owned(), "pkg-z".to_owned()]);
        let mut group = HostsGroup::new(vec![t1, t2], false);

        perform_prepare(
            &mut group,
            &NoopRepo,
            &pkgs,
            false,
            false,
            false,
            &mut Vec::new(),
        )
        .await
        .expect_err("h1 found no package");

        assert_eq!(group.get("h1").unwrap().leftovers(), before);
        assert_eq!(
            group.get("h2").unwrap().leftovers().prepared,
            ["pkg-a", "pkg-b", "pkg-z"]
        );
    }

    /// The history write of a lost host redials, and an abort there must not
    /// lose the record of any host.
    #[tokio::test(start_paused = true)]
    async fn a_prepare_aborted_in_its_history_write_is_recorded() {
        let blocked = |name: &str, exit: i16| {
            let conn = MockConnection::new(name)
                .with_default(CommandLog::new("", "", "", exit, 0))
                .with_blocking_sftp_append(Arc::default());
            sles15_on(name, conn)
        };
        let (t1, h1) = blocked("h1", 0);
        // h2 finds no package, so its earlier record is back by then.
        let (mut t2, h2) = blocked("h2", 104);
        t2.note_prepared(&["pkg-z".to_owned()]);
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let pkgs = ["pkg-a".to_owned()];
        let mut diagnostics = Vec::new();
        let prepare = perform_prepare(
            &mut group,
            &NoopRepo,
            &pkgs,
            false,
            false,
            false,
            &mut diagnostics,
        );
        tokio::time::timeout(std::time::Duration::from_secs(5), prepare)
            .await
            .expect_err("aborted in the history write");
        for h in [&h1, &h2] {
            assert!(
                h.sftp_ops()
                    .contains(&MockSftpOp::Append(HISTORY_LOG.into())),
                "{:?}",
                h.sftp_ops()
            );
        }
        assert_eq!(group.get("h2").unwrap().leftovers().prepared, ["pkg-z"]);
        let h1 = group.get("h1").unwrap();
        assert_eq!(h1.leftovers().prepared, pkgs);
        assert!(h1.out().first_install().is_some());
    }

    /// A record of a prepare that never started must not outlive the downgrade
    /// that finds its packages absent.
    #[tokio::test]
    async fn a_downgrade_settles_the_prepared_packages_it_finds_absent() {
        let pkgs = ["pkg-a".to_owned(), "pkg-b".to_owned()];
        let query = format!(
            "LC_ALL=C rpm -q --queryformat \"%{{Name}} %{{Version}}-%{{Release}}\n\" {}",
            quote_args(&pkgs)
        );
        let absent = "package pkg-a is not installed\npackage pkg-b is not installed\n";
        let host = |name: &str, answer: &str, exit: i16, transactional: bool| {
            let conn = MockConnection::new(name)
                .with_default(CommandLog::new("", "", "", 0, 0))
                .with_response(query.clone(), CommandLog::new(&query, answer, "", exit, 0));
            let mut t = Target::with_connection(name, TargetState::Enabled, Box::new(conn));
            let (product, version) = if transactional {
                ("SL-Micro", "6.0")
            } else {
                ("SLES", "15.5")
            };
            t.set_system(
                System::new(
                    SystemProduct::new(product, version, "x86_64"),
                    BTreeSet::new(),
                    transactional,
                ),
                transactional,
            );
            t.set_packages(pkgs.iter().map(mtui_types::package::Package::new).collect());
            t.note_prepared(&pkgs);
            t
        };
        let mut off = host("off", absent, 2, false);
        off.set_state(TargetState::Disabled);
        for p in off.packages_mut() {
            p.set_current_check(VersionCheck::NotInstalled);
        }
        let mut group = HostsGroup::new(
            vec![
                host("absent", absent, 2, false),
                host(
                    "one",
                    "pkg-a 2.0-1\npackage pkg-b is not installed\n",
                    1,
                    false,
                ),
                host("silent", "", -1, false),
                host("staged", absent, 2, true),
                off,
            ],
            false,
        );

        let _ = perform_downgrade(&mut group, &NoopRepo, &pkgs, None, &mut Vec::new()).await;

        let left = |h: &str| group.get(h).unwrap().leftovers().prepared;
        assert!(left("absent").is_empty(), "{:?}", left("absent"));
        assert_eq!(left("one"), ["pkg-a"]);
        assert_eq!(left("silent"), pkgs);
        assert_eq!(left("staged"), pkgs, "its next boot may activate them");
        assert_eq!(left("off"), pkgs);

        // A host outside the downgrade keeps its record, whatever an earlier query said.
        group.get_mut("absent").unwrap().note_prepared(&pkgs);
        settle_absent(&mut group, &BTreeSet::from(["one".to_owned()]));
        assert_eq!(group.get("absent").unwrap().leftovers().prepared, pkgs);
    }

    /// `rpm -q` takes no zypp lock, so it answers "absent" while a prepare that
    /// mtui gave up on still runs, which the repository step or the probe shows.
    #[tokio::test]
    async fn a_downgrade_settles_nothing_where_zypper_did_not_answer() {
        let report = report_with_rrid();
        let pkgs = report.get_package_list();
        let vars: HashMap<&str, &str> = [("packages", "pkg-a")].into_iter().collect();
        let probe = crate::update_workflow::actions::downgrade::downgrader("15", false, false)
            .unwrap()
            .render_list_command(&vars)
            .unwrap()
            .unwrap();
        let host = |name: &str, product: (&str, &str), locked: Option<&str>| {
            let mut conn = MockConnection::new(name)
                .with_default(CommandLog::new("", "", "", 0, 0))
                .with_response(
                    pkg_a_query(),
                    CommandLog::new(pkg_a_query(), "package pkg-a is not installed\n", "", 1, 0),
                );
            if let Some(command) = locked {
                conn = conn.with_response(command, CommandLog::new(command, "", LOCKED, 7, 0));
            }
            let handle = conn.clone();
            let mut t = Target::with_connection(name, TargetState::Enabled, Box::new(conn));
            t.set_system(
                System::new(
                    SystemProduct::new(product.0, product.1, "x86_64"),
                    BTreeSet::new(),
                    false,
                ),
                false,
            );
            t.set_packages(vec![mtui_types::package::Package::new("pkg-a")]);
            t.note_prepared(&pkgs);
            (t, handle)
        };
        let sles = ("SLES", "15.5");
        let (free, _) = host("free", sles, None);
        let (probed, probed_ran) = host("probed", sles, Some(&probe));
        let (removal, removal_ran) = host("removal", sles, Some(SLES_REPO_REMOVAL));
        let (rhel, _) = host("rhel", ("rhel", "9"), None);
        let mut group = HostsGroup::new(vec![free, probed, removal, rhel], false);

        let err = perform_downgrade(&mut group, &report, &pkgs, None, &mut Vec::new())
            .await
            .expect_err("zypper was locked on two hosts");

        assert!(err.reason.contains("probed"), "{err:?}");
        assert!(ran(&probed_ran, &probe), "{:?}", probed_ran.commands());
        assert!(
            ran(&removal_ran, SLES_REPO_REMOVAL),
            "{:?}",
            removal_ran.commands()
        );
        let left = |h: &str| group.get(h).unwrap().leftovers().prepared;
        assert!(left("free").is_empty(), "{:?}", left("free"));
        assert_eq!(left("probed"), pkgs);
        assert_eq!(left("removal"), pkgs);
        assert_eq!(left("rhel"), pkgs, "no probe there to answer");
    }

    #[tokio::test]
    async fn a_prepare_ending_in_an_informational_exit_succeeded() {
        for exit in [100, 101, 102, 103, 106, 107] {
            let (t1, _h1) = sles_target_with_exit("h1", "", exit);
            let (t2, _h2) = sles_target_with_exit("h2", "", 104);
            let mut group = HostsGroup::new(vec![t1, t2], false);
            let pkgs = ["pkg-a".to_owned()];

            let err = perform_prepare(
                &mut group,
                &NoopRepo,
                &pkgs,
                false,
                false,
                false,
                &mut Vec::new(),
            )
            .await
            .expect_err("h2's prepare failed");

            assert_eq!(err.host.as_deref(), Some("h2"), "exit {exit}: {err:?}");
            assert_eq!(err.completed(), ["h1".to_owned()], "exit {exit}");
            let h1 = group.get("h1").unwrap();
            assert_eq!(h1.leftovers().prepared, pkgs, "exit {exit}");
            assert!(h1.out().first_install().is_some(), "exit {exit}");
            assert!(group.get("h2").unwrap().leftovers().is_empty());
        }
    }

    /// Only zypper's own exit has an informational band.
    #[tokio::test]
    async fn an_informational_exit_fails_a_prepare_zypper_did_not_run() {
        for product in [RO, YUM] {
            let (res, _, rebooted, _) = prepare_ending_in(product, 107, "", "").await;
            let err = res.expect_err("107 is not a success here");
            assert_eq!(err.reason, "prepare command failed", "{product:?}");
            assert!(!rebooted, "{product:?}");
        }
    }

    #[tokio::test]
    async fn a_failed_prepare_that_may_have_installed_is_recorded() {
        for (product, exit, stderr) in [
            (RW, -1, ""),
            (RW, 0, LOCKED),
            (RW, 102, LOCKED),
            (RW, 106, LOCKED),
            (RW, 8, "Error: scriptlet failed"),
            (RW, 8, LOCKED),
            (RW, 107, LOCKED),
            (RW, 105, ""),
            (RW, 137, ""),
            (RW, 107, "Error: scriptlet failed"),
            (RO, -1, ""),
            (RO, 0, "Error: scriptlet failed"),
            (YUM, -1, ""),
            (YUM, 3, LOCKED),
            (YUM, 1, "Error: Transaction failed"),
        ] {
            let (res, prepared, rebooted, _) = prepare_ending_in(product, exit, "", stderr).await;
            assert!(res.is_err(), "{product:?} exit {exit}: still a failure");
            assert_eq!(prepared, ["pkg-a"], "{product:?} exit {exit}");
            assert!(!rebooted, "{product:?} exit {exit}");
        }
    }

    #[tokio::test]
    async fn a_failed_prepare_that_changed_nothing_is_not_recorded() {
        for (product, exit, stdout, stderr) in [
            (RW, 1, "", ""),
            (RW, 2, "", ""),
            (RW, 3, "", ""),
            (RW, 5, "", ""),
            (RW, 6, "", ""),
            (RW, 7, "", ""),
            (RW, 104, "", ""),
            (RW, 4, "", ""),
            (RW, 0, "choose (c): c", ""),
            (RO, 1, "", ""),
            (RO, 0, "", LOCKED),
            (RO, 0, "choose (c): c", ""),
            (YUM, 1, "", "Error: Unable to find a match: pkg-a"),
            (YUM, 1, "", "Error: Nothing to do"),
        ] {
            let (res, prepared, _, _) = prepare_ending_in(product, exit, stdout, stderr).await;
            assert!(res.is_err(), "{product:?} exit {exit}");
            assert!(prepared.is_empty(), "{product:?} exit {exit}: {prepared:?}");
        }
    }

    #[tokio::test]
    async fn an_update_reports_no_degradation_for_a_prepare_exiting_107() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let prepare = format!("LC_ALL=C zypper -n in -y -l  {}", quote_args(&packages));
        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_response(prepare.clone(), CommandLog::new(&prepare, "", "", 107, 0));
        let handle = conn.clone();
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        let mut group = HostsGroup::new(vec![t], false);
        let mut diagnostics = Vec::new();

        perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().allow_removal(),
            &mut diagnostics,
        )
        .await
        .expect("a clean update");

        assert!(ran(&handle, &prepare), "{:?}", handle.commands());
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
    }

    /// A clean exit is not enough: a locked update stack installed nothing.
    #[tokio::test]
    async fn a_prepare_that_exited_zero_but_failed_its_check_is_not_recorded() {
        let (t, _h) = transactional_prepare_target(
            "h1",
            TRANSACTIONAL_PRODUCTS[0],
            CommandLog::new(
                TU_PREPARE_PKG_A,
                TU48_NOOP_STDOUT,
                "System management is locked by the application with pid 4242 (zypper).\n",
                0,
                0,
            ),
        );
        let mut group = HostsGroup::new(vec![t], false);

        let err = perform_prepare(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            false,
            false,
            false,
            &mut Vec::new(),
        )
        .await
        .expect_err("a locked update stack fails the prepare");

        assert_eq!(err.reason, "update stack locked");
        let h1 = group.get("h1").unwrap();
        assert!(h1.leftovers().prepared.is_empty());
        assert_eq!(h1.out().first_install(), None);
    }

    #[tokio::test]
    async fn an_installed_only_prepare_is_not_recorded() {
        let (t, handle) = slmicro_target_with_probe("h1", "pkg-a\n", 0);
        let mut group = HostsGroup::new(vec![t], false);

        perform_prepare(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            false,
            false,
            true,
            &mut Vec::new(),
        )
        .await
        .expect("a clean --installed prepare");

        assert!(
            handle
                .commands()
                .iter()
                .any(|c| c.starts_with("LC_ALL=C transactional-update --continue -n pkg in -l")),
            "the prepare was dispatched: {:?}",
            handle.commands()
        );
        let h1 = group.get("h1").unwrap();
        assert!(h1.leftovers().prepared.is_empty());
        assert_eq!(h1.out().first_install(), None);
    }

    /// A disabled host runs nothing, yet its exit-0 snapshot passes the check.
    #[tokio::test]
    async fn an_install_is_not_recorded_on_a_disabled_host() {
        let (t, _h) = sles_target("h1", "");
        let (mut off, _h2) = sles_target("h2", "");
        off.set_state(TargetState::Disabled);
        let mut group = HostsGroup::new(vec![t, off], false);
        perform_install(&mut group, &["pkg-a".to_owned()], &mut Vec::new())
            .await
            .expect("a clean install");
        assert_eq!(group.get("h1").unwrap().leftovers().installed, ["pkg-a"]);
        assert!(group.get("h2").unwrap().leftovers().installed.is_empty());
    }

    #[tokio::test]
    async fn a_failed_install_is_not_recorded() {
        let (t, _h) = sles_target_with_exit("h1", "", 104);
        let mut group = HostsGroup::new(vec![t], false);
        perform_install(&mut group, &["pkg-a".to_owned()], &mut Vec::new())
            .await
            .expect_err("non-zero exit surfaces as Err");
        assert!(group.get("h1").unwrap().leftovers().installed.is_empty());
    }

    /// Runs an install of `pkg-a` on one `product` host whose command ends in
    /// `exit`, with `pkg-z` recorded before; the result and the record after.
    async fn install_ending_in(
        product: (&str, &str, bool),
        exit: i16,
        stdout: &str,
        stderr: &str,
    ) -> (Result<(), UpdateError>, Vec<String>) {
        let (name, version, transactional) = product;
        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("", stdout, stderr, exit, 0))
            .with_changing_boot_id();
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new(name, version, "x86_64"),
                BTreeSet::new(),
                transactional,
            ),
            transactional,
        );
        t.note_installed(&["pkg-z".to_owned()]);
        let mut group = HostsGroup::new(vec![t], false);
        let res = perform_install(&mut group, &["pkg-a".to_owned()], &mut Vec::new()).await;
        (res, group.get("h1").unwrap().leftovers().installed)
    }

    #[tokio::test]
    async fn a_failed_install_that_may_have_installed_is_recorded() {
        for (product, exit, stderr) in [
            (RW, -1, ""),
            (RW, 8, "Error: scriptlet failed"),
            (RW, 105, ""),
            (RW, 0, "Error: scriptlet failed"),
            (RO, -1, ""),
            (YUM, -1, ""),
            (YUM, 1, "Error: Transaction failed"),
        ] {
            let (res, installed) = install_ending_in(product, exit, "", stderr).await;
            assert!(res.is_err(), "{product:?} exit {exit}");
            assert_eq!(installed, ["pkg-a", "pkg-z"], "{product:?} exit {exit}");
        }
    }

    #[tokio::test]
    async fn a_failed_install_that_installed_nothing_leaves_the_earlier_record() {
        for (product, exit, stdout, stderr) in [
            (RW, 4, "choose (c): c", ""),
            (RW, 0, "choose (c): c", ""),
            (RO, 0, "choose (c): c", ""),
            (RW, 7, "", LOCKED),
            (RW, 104, "", ""),
            (RO, 1, "", ""),
            (RO, 0, "", LOCKED),
            (("SLES", "16.1", true), 0, "", LOCKED),
            (YUM, 1, "", "Error: Unable to find a match: pkg-a"),
        ] {
            let (res, installed) = install_ending_in(product, exit, stdout, stderr).await;
            assert!(res.is_err(), "{product:?} exit {exit}");
            assert_eq!(installed, ["pkg-z"], "{product:?} exit {exit}");
        }
    }

    /// Drops `operation` while a host's command or history write is blocked.
    async fn abort(operation: impl Future<Output = Result<(), UpdateError>>) {
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(60), operation)
                .await
                .is_err(),
            "the operation must still wait when it is dropped"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_install_aborted_during_its_command_is_recorded_where_it_was_sent() {
        let probe = "LC_ALL=C zypper -x -n in --dry-run -y -l libfoo";
        let install = "LC_ALL=C zypper -n in -y -l libfoo";
        let packages = ["libfoo".to_owned()];
        let host = |name: &str, removed: &[&str]| {
            let conn = dry_run_conn(name, probe, &dry_run_removing(removed), "", 0)
                .with_blocking_command(install, Arc::default());
            sles15_on(name, conn)
        };
        let (mut sent, h1) = host("sent", &[]);
        sent.note_installed(&["pkg-z".to_owned()]);
        let (refused, h2) = host("refused", &["glibc"]);
        let (mut off, _) = host("off", &[]);
        off.set_state(TargetState::Disabled);
        let mut group = HostsGroup::new(vec![sent, refused, off], false);

        abort(super::perform_install(
            &mut group,
            &packages,
            false,
            &mut Vec::new(),
        ))
        .await;

        assert_eq!(h1.commands().last().map(String::as_str), Some(install));
        assert!(!ran(&h2, install), "{:?}", h2.commands());
        let left = |h: &str| group.get(h).unwrap().leftovers();
        assert_eq!(left("sent").installed, ["libfoo", "pkg-z"]);
        assert!(left("sent").prepared.is_empty());
        assert!(left("refused").installed.is_empty());
        assert!(left("off").installed.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn an_install_aborted_in_its_dry_run_is_not_recorded() {
        let probe = "LC_ALL=C zypper -x -n in --dry-run -y -l libfoo";
        let conn = dry_run_conn("h1", probe, &dry_run_removing(&[]), "", 0)
            .with_blocking_command(probe, Arc::default());
        let (t, h1) = sles15_on("h1", conn);
        let mut group = HostsGroup::new(vec![t], false);

        abort(super::perform_install(
            &mut group,
            &["libfoo".to_owned()],
            false,
            &mut Vec::new(),
        ))
        .await;

        assert_eq!(h1.commands().last().map(String::as_str), Some(probe));
        assert!(group.get("h1").unwrap().leftovers().installed.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn an_install_aborted_in_its_history_write_is_judged_by_then() {
        let blocked = |name: &str, exit: i16| {
            let conn = MockConnection::new(name)
                .with_default(CommandLog::new("", "", "", exit, 0))
                .with_blocking_sftp_append(Arc::default());
            sles15_on(name, conn)
        };
        let (t1, _h1) = blocked("h1", 0);
        let (mut t2, h2) = blocked("h2", 104);
        t2.note_installed(&["pkg-z".to_owned()]);
        let mut group = HostsGroup::new(vec![t1, t2], false);

        abort(perform_install(
            &mut group,
            &["pkg-a".to_owned()],
            &mut Vec::new(),
        ))
        .await;

        assert!(
            h2.sftp_ops()
                .contains(&MockSftpOp::Append(HISTORY_LOG.into())),
            "{:?}",
            h2.sftp_ops()
        );
        let left = |h: &str| group.get(h).unwrap().leftovers().installed;
        assert_eq!(left("h1"), ["pkg-a"]);
        assert_eq!(left("h2"), ["pkg-z"]);
    }

    #[tokio::test(start_paused = true)]
    async fn an_aborted_or_failed_uninstall_leaves_the_records_as_they_were() {
        let packages = ["pkg-a".to_owned(), "pkg-b".to_owned()];
        let uninstall = "LC_ALL=C zypper -n rm pkg-a pkg-b";
        for failing in [false, true] {
            let conn = MockConnection::new("h1").with_default(CommandLog::new("", "", "", 8, 0));
            let conn = if failing {
                conn
            } else {
                conn.with_blocking_command(uninstall, Arc::default())
            };
            let (mut t, h1) = sles15_on("h1", conn);
            t.note_installed(&packages[..1]);
            let mut group = HostsGroup::new(vec![t], false);
            let mut diagnostics = Vec::new();
            let run = perform_uninstall(&mut group, &packages, &mut diagnostics);
            if failing {
                run.await.expect_err("exit 8");
            } else {
                abort(run).await;
            }
            assert!(ran(&h1, uninstall), "{:?}", h1.commands());
            assert_eq!(group.get("h1").unwrap().leftovers().installed, ["pkg-a"]);
        }
    }

    #[tokio::test]
    async fn perform_install_surfaces_a_failed_command() {
        // The verdict comes from the template's own check.
        let (t, _h) = sles_target_with_exit("h1", "", 104);
        let mut group = HostsGroup::new(vec![t], false);
        let err = perform_install(&mut group, &["pkg-a".to_owned()], &mut Vec::new())
            .await
            .expect_err("non-zero exit surfaces as Err");
        assert_eq!(err.host.as_deref(), Some("h1"));
        // 104 is zypper's ZYPPER_EXIT_INF_CAP_NOT_FOUND: the verdict reports
        // *what* went wrong, not just that the exit was non-zero.
        assert_eq!(err.reason, "package not found");
    }

    /// A [`PlanProvider`](mtui_hosts::PlanProvider) whose check always stops at
    /// a cancellation checkpoint.
    ///
    /// The only way to put a cancelled `CheckFailure` on the input of
    /// `perform_operation_with`: the real check tables never emit one, so a
    /// `MockConnection` cannot express this state. Mirrors the provider in
    /// `crates/mtui-hosts/tests/operation_group.rs`, which pins the same flag
    /// one layer down, at `OperationReport`.
    struct CancellingProvider;

    impl mtui_hosts::PlanProvider for CancellingProvider {
        fn doer(
            &self,
            _role: &str,
            _release: &str,
            _transactional: bool,
        ) -> Result<Doer, HostError> {
            Ok(Doer::new(
                "LC_ALL=C zypper -n in -y -l $packages",
                "systemctl reboot",
            ))
        }

        fn check(&self, _role: &str, _release: &str, _transactional: bool) -> Check {
            Box::new(|_a: CheckArgs<'_>| Err(CheckFailure::cancelled("stopped at a checkpoint")))
        }
    }

    #[tokio::test]
    async fn a_cancelled_check_failure_reaches_the_update_error_with_the_flag_intact() {
        // `OperationReport` carrying the flag is worth nothing if
        // `perform_operation_with`'s map drops it on the way into
        // `UpdateError`. One host and an always-cancelling check means exactly
        // one failure, so `aggregate_failures` takes the verbatim branch — the
        // summary branch deliberately does not carry the flag.
        let (t, _h) = sles_target("h1", "");
        let mut group = HostsGroup::new(vec![t], false);

        let err = perform_operation_with(
            &mut group,
            Op::Install,
            &["pkg-a".to_owned()],
            Arc::new(CancellingProvider),
            true,
            &mut Vec::new(),
        )
        .await
        .expect_err("a failing check surfaces as Err");

        assert!(
            err.is_cancelled(),
            "the check stopped at a checkpoint, so the error must say cancelled: {err:?}"
        );
        // Not just the flag: an assertion on `is_cancelled` alone would pass on
        // an error synthesised anywhere else in the flow.
        assert_eq!(err.host.as_deref(), Some("h1"));
        assert_eq!(err.reason, "stopped at a checkpoint");
    }

    #[tokio::test]
    async fn perform_install_ok_when_all_hosts_succeed() {
        let (t, _h) = sles_target("h1", "");
        let mut group = HostsGroup::new(vec![t], false);
        assert!(
            perform_install(&mut group, &["pkg-a".to_owned()], &mut Vec::new())
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn perform_install_warns_but_still_succeeds_when_unlock_fails() {
        // The install itself must succeed even though the lock never released:
        // a stranded lock does not turn a good install into a failed one.
        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("", "", "", 0, 0))
            .failing_sftp_remove();
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        let mut group = HostsGroup::new(vec![t], false);

        let (res, logs) = capture_logs(perform_install(
            &mut group,
            &["pkg-a".to_owned()],
            &mut Vec::new(),
        ))
        .await;

        assert!(
            res.is_ok(),
            "a stranded lock must not turn a good install into a failure: {res:?}"
        );
        // `Target::unlock_reporting` emits its own WARN naming `host="h1"` on
        // this path, so a bare `logs.contains("h1")` would pass even if
        // `unlock_failure_message` were never reached.
        let unlock_line = logs
            .lines()
            .find(|l| l.contains("operation lock did not release"))
            .unwrap_or_else(|| panic!("no unlock-failure warning found: {logs}"));
        assert!(
            unlock_line.contains("h1"),
            "the WARN must name the stranded host: {unlock_line}"
        );
        assert!(
            unlock_line.contains("`list_locks`")
                && unlock_line.contains("retry `unlock -t <host>` once the host is reachable"),
            "the WARN must steer at list_locks + retry, not --force: {unlock_line}"
        );
        assert!(
            !unlock_line.contains("unlock --force"),
            "a transport failure is not an ownership problem: {unlock_line}"
        );
    }

    /// The degradation naming the `op` lock left on `host`.
    fn stranded(op: &str, host: &str) -> String {
        format!(
            "the {op} operation lock did not release on {host}: sftp error on {host}: scripted \
             sftp_remove failure (check with `list_locks` and retry `unlock -t <host>` once the \
             host is reachable)"
        )
    }

    /// A SLES host whose commands end in `exit` and whose lock never releases.
    fn stranding_host(name: &str, exit: i16) -> Target {
        let conn = MockConnection::new(name)
            .with_default(CommandLog::new("", "", "", exit, 0))
            .failing_sftp_remove();
        sles15_on(name, conn).0
    }

    #[tokio::test]
    async fn a_lock_an_operation_leaves_behind_is_reported_and_fails_nothing() {
        let pkgs = ["pkg-a".to_owned()];
        for op in ["install", "uninstall", "prepare", "downgrade"] {
            let (free, _) = sles_target("h2", "");
            let mut group = HostsGroup::new(
                vec![stranding_host("h1", 0), free, stranding_host("h3", 0)],
                false,
            );
            let mut diagnostics = Vec::new();
            let d = &mut diagnostics;
            let res = match op {
                "install" => perform_install(&mut group, &pkgs, d).await,
                "uninstall" => perform_uninstall(&mut group, &pkgs, d).await,
                "prepare" => {
                    perform_prepare(&mut group, &NoopRepo, &pkgs, false, false, false, d).await
                }
                _ => perform_downgrade(&mut group, &NoopRepo, &pkgs, None, d).await,
            };
            assert!(res.is_ok(), "{op}: {res:?}");
            assert_eq!(
                degradations(&diagnostics),
                [stranded(op, "h1"), stranded(op, "h3")],
                "{op}"
            );
        }
    }

    #[tokio::test]
    async fn a_failed_operation_keeps_its_reason_beside_a_lock_left_behind() {
        let pkgs = ["pkg-a".to_owned()];
        for (op, reason) in [
            ("install", "package not found"),
            ("uninstall", "package not found"),
            ("prepare", "prepare command failed"),
            ("downgrade", "package version probe failed"),
        ] {
            let mut group = HostsGroup::new(vec![stranding_host("h1", 104)], false);
            let mut diagnostics = Vec::new();
            let d = &mut diagnostics;
            let res = match op {
                "install" => perform_install(&mut group, &pkgs, d).await,
                "uninstall" => perform_uninstall(&mut group, &pkgs, d).await,
                "prepare" => {
                    perform_prepare(&mut group, &NoopRepo, &pkgs, false, false, false, d).await
                }
                _ => perform_downgrade(&mut group, &NoopRepo, &pkgs, None, d).await,
            };
            assert_eq!(res.unwrap_err().reason, reason, "{op}");
            assert_eq!(degradations(&diagnostics), [stranded(op, "h1")], "{op}");
        }
    }

    #[tokio::test]
    async fn a_cancelled_operation_stays_a_cancel_beside_a_lock_left_behind() {
        let probe = "LC_ALL=C zypper -x -n in --dry-run -y -l pkg-a";
        let pkgs = ["pkg-a".to_owned()];
        for op in ["install", "prepare"] {
            let token = HostsGroup::new(Vec::new(), false).cancel_token();
            let conn = dry_run_conn("h1", probe, &dry_run_removing(&[]), "", 0)
                .with_cancel_on_command(probe, token.clone())
                .failing_sftp_remove();
            let mut group = HostsGroup::new(vec![sles15_on("h1", conn).0], false);
            group.set_cancel_token(token);
            let mut diagnostics = Vec::new();
            let d = &mut diagnostics;
            let res = if op == "install" {
                super::perform_install(&mut group, &pkgs, false, d).await
            } else {
                super::perform_prepare(
                    &mut group, &NoopRepo, None, &pkgs, false, false, false, false, d,
                )
                .await
            };
            assert!(res.unwrap_err().is_cancelled(), "{op}");
            assert_eq!(degradations(&diagnostics), [stranded(op, "h1")], "{op}");
        }
    }

    /// The `update` over `targets`, and its degradations about locks.
    async fn update_stranding(
        targets: Vec<Target>,
        report: &dyn SetRepo,
        options: UpdateOptions,
    ) -> (Result<(), UpdateFailure>, Vec<String>) {
        let mut group = HostsGroup::new(targets, false);
        let mut diagnostics = Vec::new();
        let res = perform_update(
            &mut group,
            report,
            &["pkg-a".to_owned()],
            "42",
            "7",
            None,
            options.allow_removal(),
            &mut diagnostics,
        )
        .await;
        let locks = degradations(&diagnostics)
            .into_iter()
            .filter(|d| d.contains("operation lock"))
            .map(str::to_owned)
            .collect();
        (res, locks)
    }

    #[tokio::test]
    async fn an_update_reports_a_lock_left_behind_once() {
        for options in [
            UpdateOptions::default(),
            UpdateOptions::default().noprepare(),
            UpdateOptions::default().newpackage(),
        ] {
            let (res, locks) =
                update_stranding(vec![stranding_host("h1", 0)], &report_with_rrid(), options).await;
            assert!(res.is_ok(), "{options:?}: {res:?}");
            assert_eq!(locks, [stranded("update", "h1")], "{options:?}");
        }
    }

    /// The prepare's release fails and the patch's works, so nothing is left.
    #[tokio::test]
    async fn an_update_does_not_report_a_lock_a_later_step_released() {
        for failures in [1, 2] {
            let conn = MockConnection::new("h1")
                .with_default(CommandLog::new("", "", "", 0, 0))
                .failing_first_sftp_removes(failures);
            let (t, h1) = sles15_on("h1", conn);
            let report = report_with_rrid();
            let ((res, locks), logs) =
                capture_logs(update_stranding(vec![t], &report, UpdateOptions::default())).await;
            assert!(
                logs.contains("the prepare operation lock did not release on h1"),
                "the first release must have failed: {logs}"
            );
            assert!(res.is_ok(), "{res:?}");
            assert!(h1.file_contents(TARGET_LOCK_PATH).is_none());
            assert!(locks.is_empty(), "{failures}: {locks:?}");
        }
    }

    #[tokio::test]
    async fn an_update_that_stops_early_reports_the_locks_it_leaves() {
        // A failed patch run, whose result is unknown, so nothing rolls back.
        let packages = ["pkg-a".to_owned()];
        let patch = zypper_patch_command(&packages);
        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_response(patch.clone(), CommandLog::new(&patch, "", "", -1, 0))
            .failing_sftp_remove();
        let (res, locks) = update_stranding(
            vec![sles15_on("h1", conn).0],
            &report_with_rrid(),
            UpdateOptions::default().noprepare(),
        )
        .await;
        assert!(matches!(res, Err(UpdateFailure::NotRun(_))), "{res:?}");
        assert_eq!(locks, [stranded("update", "h1")]);

        // An excluded host, whose repository could not be added.
        let (free, _) = sles_target("h2", "");
        let (res, locks) = update_stranding(
            vec![stranding_host("h1", 1), free],
            &report_with_rrid(),
            UpdateOptions::default().noprepare(),
        )
        .await;
        assert!(matches!(res, Err(UpdateFailure::RepoAdd(_))), "{res:?}");
        assert_eq!(locks, [stranded("update", "h1")]);

        // A cancel after the add, which undoes it.
        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("", "", "", 0, 0))
            .failing_sftp_remove();
        let mut group = HostsGroup::new(vec![sles15_on("h1", conn).0], false);
        let token = group.cancel_token();
        let repo = CancellingRepo {
            cancel: Box::new(move || token.cancel()),
            ops: std::sync::Mutex::new(Vec::new()),
        };
        let mut diagnostics = Vec::new();
        let res = perform_update(
            &mut group,
            &repo,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut diagnostics,
        )
        .await;
        assert!(matches!(res, Err(UpdateFailure::Cancelled(_))), "{res:?}");
        assert_eq!(degradations(&diagnostics), [stranded("update", "h1")]);
    }

    const ALICE: &[u8] = b"1700000000:alice:4242:busy";

    /// The 1-based read of the lock file that follows `conn`'s `release`th release.
    fn read_after_release(conn: &MockConnection, release: usize) -> usize {
        let ops = conn.sftp_ops();
        let released = ops
            .iter()
            .enumerate()
            .filter(|(_, op)| **op == MockSftpOp::Remove(TARGET_LOCK_PATH.into()))
            .nth(release - 1)
            .expect("the host is released that often")
            .0;
        let read = MockSftpOp::Open(TARGET_LOCK_PATH.into());
        1 + ops[..released].iter().filter(|op| **op == read).count()
    }

    /// The `update` over `h1` and `h2`, with its automatic rollback: the first
    /// `failures` releases on `h1` fail, both patches end in `patch_exit`, alice
    /// locks `taken.0` once its `taken.1`th release is done, and `h1`'s link dies
    /// after its `lost`th. Returns every line of the reply that names `h1`'s lock,
    /// and the hosts' connections.
    async fn update_losing(
        options: UpdateOptions,
        patch_exit: i16,
        failures: usize,
        taken: Option<(&str, usize)>,
        lost: Option<usize>,
    ) -> (Vec<String>, [MockConnection; 2]) {
        let mut report = SlReport::new(Config::default());
        seed_rrid_and_package(&mut report);
        let packages = report.get_package_list();
        let patch = zypper_patch_command(&packages);
        // Which read alice's lock lands before on each host, and which loses h1.
        let run = async |planted: [Option<usize>; 2], lost: Option<usize>| {
            let mut targets = Vec::new();
            let mut handles = Vec::new();
            for (i, name) in ["h1", "h2"].into_iter().enumerate() {
                let mut conn = MockConnection::new(name)
                    .with_default(CommandLog::new("", "", "", 0, 0))
                    .with_response(
                        patch.clone(),
                        CommandLog::new(&patch, "", "", patch_exit, 0),
                    );
                if i == 0 {
                    conn = conn.failing_first_sftp_removes(failures);
                    if let Some(nth) = lost {
                        conn = conn.with_link_lost_on_open(TARGET_LOCK_PATH, nth);
                    }
                }
                if let Some(nth) = planted[i] {
                    conn = conn.with_plant_before_nth(
                        MockSftpOp::Open(TARGET_LOCK_PATH.into()),
                        nth,
                        TARGET_LOCK_PATH,
                        Some(ALICE.to_vec()),
                        None,
                    );
                }
                let (t, handle) = sles15_on(name, conn);
                targets.push(t);
                handles.push(handle);
            }
            let mut group = HostsGroup::new(targets, false);
            let mut diagnostics = Vec::new();
            let res = report
                .perform_update(&mut group, options.allow_removal(), &mut diagnostics)
                .await;
            let mut said: Vec<String> = diagnostics.into_iter().map(|d| d.text).collect();
            said.extend(res.err().map(|e| e.to_string()));
            said.retain(|l| l.contains("operation lock did not release on h1"));
            (said, <[MockConnection; 2]>::try_from(handles).unwrap())
        };
        // Each read is counted in a run without the event that is to hit it.
        let mut planted = [None, None];
        let mut done = run(planted, None).await;
        if let Some((name, release)) = taken {
            let i = usize::from(name == "h2");
            planted[i] = Some(read_after_release(&done.1[i], release));
            done = run(planted, None).await;
            assert_eq!(
                done.1[i].file_contents(TARGET_LOCK_PATH).as_deref(),
                Some(ALICE),
                "alice's lock must have landed"
            );
        }
        if let Some(release) = lost {
            let nth = read_after_release(&done.1[0], release);
            done = run(planted, Some(nth)).await;
        }
        done
    }

    /// Every step that locks the group again takes h1's own line over and,
    /// refused on h2, releases it inside `update_lock`.
    #[tokio::test]
    async fn an_update_names_a_lock_only_while_it_is_left_and_once() {
        let steps = [
            ("patch", UpdateOptions::default(), 0, 1, 1),
            ("cleanup", UpdateOptions::default().noprepare(), 0, 1, 1),
            (
                "newpackage",
                UpdateOptions::default().noprepare().newpackage(),
                0,
                1,
                1,
            ),
            (
                "cleanup after newpackage",
                UpdateOptions::default().noprepare().newpackage(),
                0,
                2,
                2,
            ),
            ("rollback", UpdateOptions::default().noprepare(), 104, 1, 1),
        ];
        for (step, options, patch_exit, release, failures) in steps {
            let taken = Some(("h2", release));
            let (said, [h1, _]) = update_losing(options, patch_exit, failures, taken, None).await;
            assert!(said.is_empty(), "{step}: {said:?}");
            assert!(h1.file_contents(TARGET_LOCK_PATH).is_none(), "{step}");

            // The release inside the refused step fails too, and its error names h1.
            let (said, _) = update_losing(options, patch_exit, failures + 1, taken, None).await;
            assert_eq!(said.len(), 1, "{step}: {said:?}");
            assert!(
                said[0].contains("Hosts locked: h2: held by alice"),
                "{step}: {said:?}"
            );
        }
        // The patch's release fails, the newpackage prepare's works.
        let newpackage = UpdateOptions::default().noprepare().newpackage();
        let (said, _) = update_losing(newpackage, 0, 1, Some(("h2", 2)), None).await;
        assert!(said.is_empty(), "{said:?}");
    }

    /// The cleanup cannot read h1's lock any more, so it settles nothing the
    /// newpackage prepare did not.
    #[tokio::test]
    async fn a_newpackage_prepare_settles_what_the_patch_said_about_a_lock() {
        let options = UpdateOptions::default().noprepare().newpackage();
        let (said, _) = update_losing(options, 0, 2, None, Some(2)).await;
        assert_eq!(said, [stranded("prepare", "h1")]);

        let (said, _) = update_losing(options, 0, 2, Some(("h2", 1)), Some(2)).await;
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(
            said[0].starts_with("newpackage prepare after update failed (Hosts locked: h2:"),
            "{said:?}"
        );
    }

    /// Two hosts can say the same, and the newpackage prepare drops neither.
    #[tokio::test]
    async fn a_newpackage_prepare_keeps_what_two_hosts_say_alike() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let patch = zypper_patch_command(&packages);
        let out = "Additional rpm output:\nnote\nRetrieving";
        let targets = ["h1", "h2"].map(|name| {
            let conn = MockConnection::new(name)
                .with_default(CommandLog::new("", "", "", 0, 0))
                .with_response(patch.clone(), CommandLog::new(&patch, out, "", 0, 0));
            sles15_on(name, conn).0
        });
        let mut group = HostsGroup::new(targets.into(), false);
        let mut diagnostics = Vec::new();
        perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default()
                .noprepare()
                .newpackage()
                .allow_removal(),
            &mut diagnostics,
        )
        .await
        .expect("a clean update");
        let notes = diagnostics.iter().filter(|d| d.text.contains("note"));
        assert_eq!(notes.count(), 2, "{diagnostics:?}");
    }

    #[tokio::test]
    async fn an_update_does_not_name_a_lock_that_is_another_owners_by_then() {
        let options = UpdateOptions::default().noprepare();
        let (said, _) = update_losing(options, 0, 1, Some(("h1", 1)), None).await;
        assert!(said.is_empty(), "{said:?}");
    }

    #[tokio::test]
    async fn a_rolled_back_update_names_the_lock_its_rollback_left() {
        let options = UpdateOptions::default().noprepare();
        let (said, [h1, _]) = update_losing(options, 104, usize::MAX, None, None).await;
        assert_eq!(said, [stranded("downgrade", "h1")]);
        assert!(h1.file_contents(TARGET_LOCK_PATH).is_some());
        let (said, _) = update_losing(options, 104, 1, None, None).await;
        assert!(said.is_empty(), "{said:?}");
    }

    #[tokio::test]
    async fn an_operation_does_not_report_a_reservation_it_keeps() {
        let (t, h1) = sles_target("h1", "");
        let mut group = HostsGroup::new(vec![t], false);
        group.lock("mine", None).await;
        let mut diagnostics = Vec::new();
        perform_install(&mut group, &["pkg-a".to_owned()], &mut diagnostics)
            .await
            .expect("a clean install");
        assert!(h1.file_contents(TARGET_LOCK_PATH).is_some());
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
    }

    #[tokio::test]
    async fn a_reservation_a_reboot_wiped_is_back_and_kept_after_an_operation() {
        use mtui_hosts::Connection as _;

        let pkgs = ["pkg-a".to_owned()];
        for op in ["install", "uninstall", "prepare", "downgrade"] {
            let (t, mut h1) = sles_target("h1", "");
            let mut group = HostsGroup::new(vec![t], false);
            group.lock("mine", None).await;
            h1.sftp_remove(std::path::Path::new(TARGET_LOCK_PATH))
                .await
                .unwrap();
            let d = &mut Vec::new();
            let res = match op {
                "install" => perform_install(&mut group, &pkgs, d).await,
                "uninstall" => perform_uninstall(&mut group, &pkgs, d).await,
                "prepare" => {
                    perform_prepare(&mut group, &NoopRepo, &pkgs, false, false, false, d).await
                }
                _ => perform_downgrade(&mut group, &NoopRepo, &pkgs, None, d).await,
            };
            assert!(res.is_ok(), "{op}: {res:?}");
            let line = String::from_utf8(h1.file_contents(TARGET_LOCK_PATH).unwrap_or_default());
            assert!(line.as_ref().unwrap().ends_with(":mine"), "{op}: {line:?}");
        }
    }

    #[tokio::test]
    async fn perform_install_reports_a_hold_lost_in_the_reboot_gap() {
        // A hold another tester claimed in the reboot gap must surface as a
        // degradation diagnostic: the run stays a success, and the loss does
        // not vanish silently. The foreign claim is planted by the reboot
        // dispatch itself, so it lands strictly after `update_lock` took the
        // lock and strictly before the post-reboot re-take, with no sleep or
        // poll rendezvous.
        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_changing_boot_id()
            .with_fire_and_forget_plant(TARGET_LOCK_PATH, b"1700000000:alice:4242:busy".to_vec());
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SL-Micro", "6.0", "x86_64"),
                BTreeSet::new(),
                true,
            ),
            true,
        );
        let mut group = HostsGroup::new(vec![t], false);

        let mut diagnostics = Vec::new();
        let res = perform_install(&mut group, &["pkg-a".to_owned()], &mut diagnostics).await;
        assert!(
            res.is_ok(),
            "a lost hold warns, it does not fail the run: {res:?}"
        );
        assert_eq!(
            diagnostics.len(),
            1,
            "the loss must surface as a diagnostic: {diagnostics:?}"
        );
        assert!(
            diagnostics[0].degradation,
            "the loss is degradation, not a routine section: {:?}",
            diagnostics[0]
        );
        // The install flow locks with no comment, so `describe` prints the
        // bare "operation lock" with no reservation noun or parens.
        assert_eq!(
            diagnostics[0].text,
            "h1: reboot cleared the operation lock; h1 is locked by alice (busy)."
        );
        // The confirmed loss drops the in-memory record even for the
        // comment-less lock `Operation::run` releases right after, so a later
        // plain unlock skips instead of touching alice's lock.
        let names: BTreeSet<String> = ["h1".to_owned()].into_iter().collect();
        let unlock = group.unlock_taken(&names).await;
        assert!(
            matches!(unlock["h1"], LockOutcome::Skipped(_)),
            "no record left to release: {:?}",
            unlock["h1"]
        );
    }

    #[tokio::test]
    async fn install_stops_at_the_entry_gate_when_cancelled() {
        // A cancel requested before the run must stop it before any command
        // reaches a host, exactly like `perform_update`'s entry gate.
        let (t, handle) = sles_target("h1", "");
        let mut group = HostsGroup::new(vec![t], false);
        group.cancel_token().cancel();

        let err = perform_install(&mut group, &["pkg-a".to_owned()], &mut Vec::new())
            .await
            .expect_err("a cancelled install reports an error");

        assert!(err.is_cancelled(), "must be flagged as a cancel: {err:?}");
        assert_eq!(err.reason, "cancelled before the install started");
        assert!(
            handle.commands().is_empty(),
            "entry gate must dispatch no command: {:?}",
            handle.commands()
        );
    }

    #[tokio::test]
    async fn uninstall_stops_at_the_entry_gate_when_cancelled() {
        let (t, handle) = sles_target("h1", "");
        let mut group = HostsGroup::new(vec![t], false);
        group.cancel_token().cancel();

        let err = perform_uninstall(&mut group, &["pkg-a".to_owned()], &mut Vec::new())
            .await
            .expect_err("a cancelled uninstall reports an error");

        assert!(err.is_cancelled(), "must be flagged as a cancel: {err:?}");
        assert_eq!(err.reason, "cancelled before the uninstall started");
        assert!(handle.commands().is_empty());
    }

    // --- history is written after the operation ran, not before -----------

    const HISTORY_LOG: &str = "/var/log/mtui.log";

    /// `handle`'s `downgrade-sent` and `downgrade` history rows, in file order,
    /// each without its `timestamp:user:` prefix.
    fn downgrade_events(handle: &MockConnection) -> Vec<String> {
        let contents = handle.file_contents(HISTORY_LOG).unwrap_or_default();
        String::from_utf8(contents)
            .unwrap()
            .lines()
            .filter_map(|l| {
                let mut parts = l.splitn(3, ':');
                let (ts, _user, event) = (parts.next()?, parts.next()?, parts.next()?);
                assert!(ts.parse::<u64>().is_ok(), "timestamp of {l:?}");
                (event.starts_with("downgrade:") || event.starts_with("downgrade-sent:"))
                    .then(|| event.to_owned())
            })
            .collect()
    }

    #[tokio::test]
    async fn install_writes_no_history_when_no_doer_resolves() {
        // A run that never starts (no installer doer for this host) must not
        // record a history row: nothing happened on the host.
        let conn = MockConnection::new("h1").with_default(CommandLog::new("", "", "", 0, 0));
        let handle = conn.clone();
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("sle-studioonsite", "11", "x86_64"),
                BTreeSet::new(),
                true,
            ),
            true,
        );
        let mut group = HostsGroup::new(vec![t], false);

        perform_install(&mut group, &["pkg-a".to_owned()], &mut Vec::new())
            .await
            .expect_err("no installer doer resolves for this host");

        assert!(
            handle.file_contents(HISTORY_LOG).is_none(),
            "a run that never started must leave no history row"
        );
    }

    #[tokio::test]
    async fn install_writes_history_when_the_command_failed() {
        // The install command ran and failed; the host was touched, so the
        // history row must still be written even though the command failed.
        let (t, handle) = sles_target_with_exit("h1", "", 104);
        let mut group = HostsGroup::new(vec![t], false);

        perform_install(&mut group, &["pkg-a".to_owned()], &mut Vec::new())
            .await
            .expect_err("a failed install command surfaces as Err");

        let contents = String::from_utf8(
            handle
                .file_contents(HISTORY_LOG)
                .expect("a run that dispatched a command records history"),
        )
        .unwrap();
        assert_eq!(contents.lines().count(), 1);
        assert!(
            contents.contains(":install:pkg-a"),
            "history line: {contents:?}"
        );
    }

    /// A host lost to its post-operation reboot must still carry its history
    /// row: it is the operator's only record that the command ran there, and it
    /// is needed most on exactly the host that did not come back.
    ///
    /// Only observable because `MockConnection::sftp_append` reconnects at
    /// entry like the real `SshConnection::sftp()`; a mock that accepted an
    /// append on a dead host would pass whichever side of the reboot the write
    /// happened on.
    #[tokio::test]
    async fn install_records_history_for_a_host_lost_to_its_reboot() {
        let (t, handle) = slmicro_target_failing_reconnect("h1");
        let mut group = HostsGroup::new(vec![t], false);

        perform_install(&mut group, &["pkg-a".to_owned()], &mut Vec::new())
            .await
            .expect_err("a lost transactional host must not report success");

        let contents = String::from_utf8(
            handle
                .file_contents(HISTORY_LOG)
                .expect("a host lost to its reboot must still have its history row"),
        )
        .unwrap();
        assert_eq!(contents.lines().count(), 1);
        assert!(
            contents.contains(":install:pkg-a"),
            "history line: {contents:?}"
        );
    }

    #[test]
    fn lost_hold_diagnostics_follow_earlier_ones_in_the_order_reported() {
        let losses = ["h1", "h2"].map(|host| mtui_hosts::LostHold {
            host: host.to_owned(),
            kind: mtui_hosts::LostHoldKind::PoolClaim,
            comment: "held".to_owned(),
            reason: "taken".to_owned(),
            proof: mtui_hosts::LostHoldProof::Proven,
        });
        let mut diagnostics = vec![Diagnostic::plain("earlier")];

        append_lost_hold_diagnostics(&losses, &mut diagnostics);

        assert_eq!(
            diagnostics,
            [
                Diagnostic::plain("earlier"),
                Diagnostic::degradation("h1: reboot cleared the pool claim (held); taken"),
                Diagnostic::degradation("h2: reboot cleared the pool claim (held); taken"),
            ]
        );
    }

    #[tokio::test]
    async fn reboot_transactional_reports_a_lost_hold_as_a_diagnostic() {
        // A hold another owner claimed in the reboot gap degrades the run
        // without failing it: the reboot outcome stays clean, and the loss
        // lands on `diagnostics` (as well as `tracing`) so an unattended MCP
        // caller sees it.
        use mtui_hosts::Connection as _;

        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_changing_boot_id();
        let mut handle = conn.clone();
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.lock("operator hold").await.expect("setup lock held");
        handle
            .sftp_remove(std::path::Path::new(TARGET_LOCK_PATH))
            .await
            .expect("wipe");
        handle
            .sftp_write(
                std::path::Path::new(TARGET_LOCK_PATH),
                b"1700000000:alice:4242:busy",
                false,
            )
            .await
            .expect("foreign claim");
        let mut group = HostsGroup::new(vec![t], false);
        let reboot =
            BTreeMap::from([("h1".to_owned(), "transactional-update --reboot".to_owned())]);
        let mut diagnostics = Vec::new();

        let failures = reboot_transactional(&mut group, reboot, &mut diagnostics).await;

        assert!(
            failures.is_empty(),
            "a lost hold never fails the run: {failures:?}"
        );
        assert_eq!(
            diagnostics.len(),
            1,
            "the lost hold must surface as a diagnostic: {diagnostics:?}"
        );
        assert!(
            diagnostics[0].degradation,
            "a lost hold degrades the run: {:?}",
            diagnostics[0]
        );
        assert!(
            diagnostics[0].text.contains("h1") && diagnostics[0].text.contains("operator hold"),
            "the diagnostic names the host and the hold: {}",
            diagnostics[0].text
        );
    }

    #[tokio::test]
    async fn update_records_history_for_a_host_lost_to_its_reboot() {
        let (t, handle) = slmicro_target_failing_reconnect("h1");
        let mut group = HostsGroup::new(vec![t], false);
        let report = report_with_rrid();
        let packages = report.get_package_list();

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await;
        // Discriminating: it must fail *for the reboot*, not for some other
        // reason that would also satisfy a bare `is_err()`.
        let Err(UpdateFailure::Reboot(e)) = res else {
            panic!("a lost host must fail its reboot: {res:?}");
        };
        assert_eq!(e.host.as_deref(), Some("h1"));
        assert!(
            e.reason.contains("did not come back after the reboot"),
            "reason: {}",
            e.reason
        );

        let contents = String::from_utf8(
            handle
                .file_contents(HISTORY_LOG)
                .expect("a host lost to its reboot must still have its history row"),
        )
        .unwrap();
        assert_eq!(contents.lines().count(), 1, "history: {contents:?}");
        // `id: None`, so the row is `{ts}:{user}:update:{packages}`. Anchoring
        // on the tail also pins the package list.
        assert!(
            contents.ends_with(":update:pkg-a\n"),
            "history line: {contents:?}"
        );
    }

    #[tokio::test]
    async fn downgrade_records_history_for_a_host_lost_to_its_reboot() {
        let (t, handle) = slmicro_target_failing_reconnect("h1");
        let mut group = HostsGroup::new(vec![t], false);

        perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            None,
            &mut Vec::new(),
        )
        .await
        .expect_err("a lost transactional host must not report success");

        assert_eq!(downgrade_events(&handle), ["downgrade-sent:pkg-a"]);
    }

    #[tokio::test]
    async fn downgrade_rollback_still_records_history() {
        // The best-effort rollback dispatches a real downgrade, so it must
        // record its own history row like a directly-invoked one would.
        let probe = {
            let cmds =
                crate::update_workflow::actions::downgrade::downgrader("15", false, true).unwrap();
            let vars: std::collections::HashMap<&str, &str> =
                [("packages", "pkg-a")].into_iter().collect();
            cmds.render_list_command(&vars).unwrap().unwrap()
        };
        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("zypper", "pkg-a = 1.0-1\n", "", 104, 0))
            .with_response(
                probe,
                CommandLog::new("zypper", "pkg-a = 1.0-1\n", "", 0, 0),
            )
            .with_response(SLES_REPO_ADD, CommandLog::new("", "", "", 0, 0))
            .with_response(SLES_REPO_REMOVAL, CommandLog::new("", "", "", 0, 0));
        let handle = conn.clone();
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        let mut group = HostsGroup::new(vec![t], false);
        let mut report = crate::reports::SlReport::new(Config::default());
        seed_rrid_and_package(&mut report);

        report
            .perform_update(
                &mut group,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut Vec::new(),
            )
            .await
            .expect_err("the update check fails, triggering the rollback");

        let contents = String::from_utf8(
            handle
                .file_contents(HISTORY_LOG)
                .expect("the rollback downgrade records its own history row"),
        )
        .unwrap();
        assert_eq!(
            downgrade_events(&handle),
            ["downgrade-sent:SUSE:Maintenance:42:7:pkg-a"],
            "the failed rollback is recorded as sent only: {contents:?}"
        );
    }

    // --- #407: an abort that already produced side effects records them ----

    #[tokio::test]
    async fn prepare_records_history_once_dispatched() {
        // `prepare` installs packages, so it owes its own row — the residue an
        // `update` aborted after its prepare would otherwise leave unrecorded.
        let (t, handle) = sles_target("h1", "");
        let mut group = HostsGroup::new(vec![t], false);

        let res = super::perform_prepare(
            &mut group,
            &NoopRepo,
            Some("SUSE:Maintenance:42:7"),
            &["pkg-a".to_owned(), "pkg-b".to_owned()],
            false,
            false,
            false,
            true,
            &mut Vec::new(),
        )
        .await;
        assert!(res.is_ok(), "a clean prepare returns Ok: {res:?}");

        let contents = String::from_utf8(
            handle
                .file_contents(HISTORY_LOG)
                .expect("a prepare that dispatched an install records history"),
        )
        .unwrap();
        assert_eq!(contents.lines().count(), 1, "history: {contents:?}");
        // Anchored on the tail so it pins the label *and* the package list; a
        // bare `contains("prepare")` would match a package named
        // `prepare-something` or the `:update:` row's payload.
        assert!(
            contents.ends_with(":prepare:SUSE:Maintenance:42:7:pkg-a pkg-b\n"),
            "history line: {contents:?}"
        );
    }

    #[tokio::test]
    async fn prepare_installed_only_cancel_before_the_probe_runs_nothing() {
        // The inverse failure direction: a row claiming an install that never
        // started is worse than no row. The `commands().is_empty()` assertion
        // below is what forces the PRE-probe checkpoint to exist — without one
        // the probe fan-out would run and this would have to be weakened.
        let (t, handle) = sles_target("h1", "");
        let mut group = HostsGroup::new(vec![t], false);
        group.cancel_token().cancel();

        let err = perform_prepare(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned(), "pkg-b".to_owned()],
            false,
            false,
            true,
            &mut Vec::new(),
        )
        .await
        .expect_err("a cancelled prepare reports an error");
        assert!(err.is_cancelled(), "must be flagged as a cancel: {err:?}");
        assert_eq!(
            err.reason, "prepare cancelled before any package was installed",
            "names how far it got: {err}"
        );

        assert!(
            handle.commands().is_empty(),
            "cancelled before the probe, so nothing dispatched: {:?}",
            handle.commands()
        );
        assert!(
            handle.file_contents(HISTORY_LOG).is_none(),
            "a prepare that dispatched nothing must leave no row: {:?}",
            handle.file_contents(HISTORY_LOG)
        );
    }

    #[tokio::test]
    async fn prepare_records_history_only_on_the_hosts_it_dispatched_to() {
        // Per host, not group-wide. `build_prepare_map` drops a host whose
        // release key does not resolve and `prepare_body` fails exactly that
        // host with "nothing was installed", so a group-wide history fan-out
        // would hand it a `:prepare:` row contradicting its own verdict — in a
        // format the project treats as an interop contract.
        let (good, good_handle) = sles_target("h1", "");
        // h2: enabled, answers commands, but has no parsed system — so
        // `workflow_key` resolves nothing and no command is ever built for it.
        let bad_conn = MockConnection::new("h2").with_default(CommandLog::new("", "", "", 0, 0));
        let bad_handle = bad_conn.clone();
        let bad = Target::with_connection("h2", TargetState::Enabled, Box::new(bad_conn));
        let mut group = HostsGroup::new(vec![good, bad], false);

        let err = perform_prepare(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            false,
            false,
            false,
            &mut Vec::new(),
        )
        .await
        .expect_err("the dropped host must fail the flow");
        // The other side of the contradiction: h2 is told nothing was
        // installed on it.
        assert_eq!(err.host.as_deref(), Some("h2"), "{err}");
        assert!(
            err.to_string().contains("nothing was installed"),
            "cause stated: {err}"
        );

        let contents = String::from_utf8(
            good_handle
                .file_contents(HISTORY_LOG)
                .expect("the dispatched host keeps its prepare row"),
        )
        .unwrap();
        assert_eq!(contents.lines().count(), 1, "history: {contents:?}");
        assert!(
            contents.ends_with(":prepare:pkg-a\n"),
            "history line: {contents:?}"
        );

        assert!(
            bad_handle.commands().is_empty(),
            "no command reached h2: {:?}",
            bad_handle.commands()
        );
        assert!(
            bad_handle.file_contents(HISTORY_LOG).is_none(),
            "a host nothing was dispatched to must have no prepare row: {:?}",
            bad_handle
                .file_contents(HISTORY_LOG)
                .map(|b| String::from_utf8_lossy(&b).into_owned())
        );
    }

    #[tokio::test]
    async fn prepare_writes_no_history_for_an_empty_package_list() {
        // Reaches the same site through the empty-list warn path and returns
        // Ok: still nothing dispatched, so still no row.
        let (t, handle) = sles_target("h1", "");
        let mut group = HostsGroup::new(vec![t], false);

        let res = perform_prepare(
            &mut group,
            &NoopRepo,
            &[],
            false,
            false,
            false,
            &mut Vec::new(),
        )
        .await;
        assert!(res.is_ok(), "an empty prepare is a no-op Ok: {res:?}");
        assert!(
            handle.file_contents(HISTORY_LOG).is_none(),
            "an empty prepare must leave no row"
        );
    }

    #[tokio::test]
    async fn prepare_records_history_for_a_host_lost_to_its_reboot() {
        // Pins the row's placement *before* `reboot_transactional`: the mock's
        // `sftp_append` reconnects at entry like the real `SshConnection`, so a
        // write attempted after the reboot would fail on the dead host.
        let (t, handle) = slmicro_target_failing_reconnect("h1");
        let mut group = HostsGroup::new(vec![t], false);

        perform_prepare(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            false,
            false,
            false,
            &mut Vec::new(),
        )
        .await
        .expect_err("a lost transactional host must not report success");

        let contents = String::from_utf8(
            handle
                .file_contents(HISTORY_LOG)
                .expect("a host lost to its reboot must still have its prepare row"),
        )
        .unwrap();
        assert_eq!(contents.lines().count(), 1, "history: {contents:?}");
        assert!(
            contents.ends_with(":prepare:pkg-a\n"),
            "history line: {contents:?}"
        );
    }

    /// A [`SetRepo`] that cancels the group's token the first time it is asked
    /// to *add* a repo, recording every op it saw.
    ///
    /// The only `RepoOp::Add` in `perform_update` happens after the initial
    /// prepare has dispatched and before the pre-dispatch cancel gate, so this
    /// reproduces "`job_cancel` during a multi-minute prepare" with no timing.
    struct CancellingRepo {
        /// Cancels the group's token. A boxed closure rather than the token
        /// itself, so the double needs no `tokio-util` dependency here.
        cancel: Box<dyn Fn() + Send + Sync>,
        ops: std::sync::Mutex<Vec<RepoOp>>,
    }

    #[async_trait::async_trait]
    impl SetRepo for CancellingRepo {
        async fn set_repo(&self, _target: &mut Target, operation: RepoOp) {
            self.ops.lock().unwrap().push(operation);
            if operation == RepoOp::Add {
                (self.cancel)();
            }
        }
    }

    #[tokio::test]
    async fn update_cancelled_at_the_pre_dispatch_gate_records_the_prepare_row() {
        // #407's headline path: the update is cancelled after its prepare has
        // installed packages on every host. The repo add is undone, but the
        // installed packages are not — so the prepare must be on record.
        let (t, handle) = sles_target("h1", "");
        let mut group = HostsGroup::new(vec![t], false);
        let token = group.cancel_token();
        let repo = CancellingRepo {
            cancel: Box::new(move || token.cancel()),
            ops: std::sync::Mutex::new(Vec::new()),
        };

        let res = perform_update(
            &mut group,
            &repo,
            &["pkg-a".to_owned()],
            "42",
            "7",
            None,
            UpdateOptions::default().allow_removal(),
            &mut Vec::new(),
        )
        .await;

        let Err(UpdateFailure::Cancelled(err)) = res else {
            panic!("a cancel at the pre-dispatch gate is Err(Cancelled): {res:?}");
        };
        // The entry gate says "before the update started", so this pins the
        // *pre-dispatch* gate, the one that runs after prepare.
        assert!(
            err.reason
                .contains("before the update command was dispatched"),
            "reason: {}",
            err.reason
        );
        // …and it must not read as "nothing happened here": a prepare ran.
        assert!(
            err.reason.contains("left in place"),
            "the message must own the prepare residue: {}",
            err.reason
        );

        let contents = String::from_utf8(
            handle
                .file_contents(HISTORY_LOG)
                .expect("the completed prepare must be on record"),
        )
        .unwrap();
        assert_eq!(contents.lines().count(), 1, "history: {contents:?}");
        assert!(
            contents.ends_with(":prepare:pkg-a\n"),
            "history line: {contents:?}"
        );
        // A row claiming the *update* ran would be worse than none.
        assert!(
            !contents.contains(":update:"),
            "no update row may be written when no updater command ran: {contents:?}"
        );
        assert!(
            !handle.commands().iter().any(|c| c.contains(":p=42:7")),
            "the updater command must not have dispatched: {:?}",
            handle.commands()
        );
        let ops = repo.ops.lock().unwrap().clone();
        assert!(
            ops.contains(&RepoOp::Add) && ops.last() == Some(&RepoOp::Remove),
            "the cancel gate undoes its repo add: {ops:?}"
        );
    }

    #[tokio::test]
    async fn update_cancelled_at_the_gate_under_noprepare_records_nothing() {
        // Same gate under `--noprepare`: this abort owes no row, and its
        // message must not invent a prepare residue that cannot exist here.
        let (t, handle) = sles_target("h1", "");
        let mut group = HostsGroup::new(vec![t], false);
        let token = group.cancel_token();
        let repo = CancellingRepo {
            cancel: Box::new(move || token.cancel()),
            ops: std::sync::Mutex::new(Vec::new()),
        };

        let res = perform_update(
            &mut group,
            &repo,
            &["pkg-a".to_owned()],
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await;

        let Err(UpdateFailure::Cancelled(err)) = res else {
            panic!("a cancel at the pre-dispatch gate is Err(Cancelled): {res:?}");
        };
        assert!(
            err.reason
                .contains("before the update command was dispatched"),
            "reason: {}",
            err.reason
        );
        assert!(
            !err.reason.contains("left in place"),
            "no prepare ran, so nothing was left in place: {}",
            err.reason
        );
        assert!(
            handle.file_contents(HISTORY_LOG).is_none(),
            "an abort that dispatched nothing must leave no row: {:?}",
            handle.file_contents(HISTORY_LOG)
        );
        assert!(
            handle.file_contents(TARGET_LOCK_PATH).is_none(),
            "the abort must release the operation lock it took"
        );
    }

    #[tokio::test]
    async fn downgrade_all_probes_dead_writes_no_history() {
        let (t, handle) = sles_target_with_exit("h1", "", -1);
        let mut group = HostsGroup::new(vec![t], false);

        let res = perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            None,
            &mut Vec::new(),
        )
        .await;
        let err = res.expect_err("a dead probe must still abort");
        // The verdict must not change: writing the row is bookkeeping.
        assert_eq!(err.reason, "package version probe failed");
        assert_eq!(err.host.as_deref(), Some("h1"));
        assert!(
            !handle.commands().iter().any(|c| c.contains("--oldpackage")),
            "no downgrade command may run after a dead probe: {:?}",
            handle.commands()
        );
        assert!(
            handle.file_contents(HISTORY_LOG).is_none(),
            "a host that ran no downgrade gets no row: {:?}",
            downgrade_events(&handle)
        );
    }

    #[tokio::test]
    async fn downgrade_all_probes_dead_names_every_host() {
        let (h1, _) = sles_target_with_exit("h1", "", -1);
        let (h2, _) = sles_target_with_exit("h2", "", -1);
        let mut group = HostsGroup::new(vec![h1, h2], false);

        let err = perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            None,
            &mut Vec::new(),
        )
        .await
        .expect_err("dead probes abort");

        assert_eq!(err.to_string(), "h1, h2: package version probe failed");
    }

    #[tokio::test]
    async fn perform_install_accepts_zyppers_informational_exit_codes() {
        // 100-103/106 mean "update needed", "reboot needed", "restart needed",
        // "repo skipped" — all *successful* installs. 102 is routine after a
        // kernel update, so a bare `lastexit() != 0` scan would report a false
        // failure on a perfectly good install.
        for exit in [100, 101, 102, 103, 106] {
            let (t, _h) = sles_target_with_exit("h1", "", exit);
            let mut group = HostsGroup::new(vec![t], false);
            let res = perform_install(&mut group, &["pkg-a".to_owned()], &mut Vec::new()).await;
            assert!(
                res.is_ok(),
                "exit {exit} is informational, not a failure: {res:?}"
            );
        }
    }

    #[tokio::test]
    async fn perform_install_reports_the_check_verdict_on_formerly_uncovered_keys() {
        // Without an install check these keys fell through to the
        // `PlanProvider` adapter's exit-code-only fallback, so a locked update
        // stack, a failed RPM transaction and a command that never ran all read
        // "install command failed" (#406). Both host shapes are driven because
        // they take different routes into the same table: SL Micro is
        // transactional (its check shares the update check's classifier), RHEL
        // is not (its check judges the exit code alone).
        for (product, version, transactional) in [("SL-Micro", "6.0", true), ("rhel", "9", false)] {
            let conn = MockConnection::new("h1")
                .with_default(CommandLog::new("t-u", "", "", 1, 0))
                .with_changing_boot_id();
            let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
            t.set_system(
                System::new(
                    SystemProduct::new(product, version, "x86_64"),
                    BTreeSet::new(),
                    transactional,
                ),
                transactional,
            );
            let key = t.workflow_key().expect("resolvable key");
            // The verdict below is only the check's if there is one.
            assert!(
                WorkflowRegistry::default()
                    .check_fn(Role::Install, &key.0, key.1)
                    .is_some(),
                "{product}: the install check table must cover this key"
            );
            let mut group = HostsGroup::new(vec![t], false);

            let err = perform_install(&mut group, &["pkg-a".to_owned()], &mut Vec::new())
                .await
                .expect_err("a non-zero exit must still be reported");
            assert_eq!(err.host.as_deref(), Some("h1"), "{product}");
            // Exact, not `contains`: "install command failed" is what the
            // adapter's fallback says, and the whole point is that the check —
            // not the fallback — now answers.
            assert_eq!(err.reason, "Unknown Error", "{product}");
        }
    }

    #[tokio::test]
    async fn perform_install_names_the_host_of_an_install_that_never_ran() {
        // The install/uninstall twin of
        // `perform_prepare_names_the_host_of_a_prepare_that_never_ran`, pinning
        // that this path does *not* double a `-1`: it collects only what the
        // `Operation` template reports — one `check_failures` entry per host
        // plan (`mtui-hosts::target::operation`) plus `reboot_failures`, which
        // cannot double a host because a failed check removes it from the
        // reboot map first. Unlike `prepare_body`, no exit-code scan runs here.
        for (product, version, transactional) in [("SL-Micro", "6.0", true), ("rhel", "9", false)] {
            let conn = MockConnection::new("h1")
                .with_default(CommandLog::new("", "", "", -1, 0))
                .with_changing_boot_id();
            let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
            t.set_system(
                System::new(
                    SystemProduct::new(product, version, "x86_64"),
                    BTreeSet::new(),
                    transactional,
                ),
                transactional,
            );
            let mut group = HostsGroup::new(vec![t], false);

            let err = perform_install(&mut group, &["pkg-a".to_owned()], &mut Vec::new())
                .await
                .expect_err("an install that never ran must not report success");

            assert_eq!(err.host.as_deref(), Some("h1"), "{product}: {err}");
            // Role-neutral wording, because this table also serves uninstall.
            assert_eq!(
                err.reason, "command timed out or failed to run",
                "{product}"
            );
        }
    }

    #[test]
    fn aggregate_failures_carries_the_typed_flags_through_the_summary() {
        // The summary path builds a fresh error, so without care the flags
        // exist on the verbatim path and vanish on this one. They are the
        // declared routing contract (`reports::update_flow` routes on
        // `probe_failed`, the command layer reports `cancelled`). `all`, not
        // `any`: a summary claiming "no patch was dispatched" while one host
        // had dispatched one would be worse than no claim.
        let err = aggregate_failures(
            "update",
            vec![
                UpdateError::probe_failure("could not determine what to patch", "h1"),
                UpdateError::probe_failure("could not determine what to patch", "h2"),
            ],
        )
        .unwrap_err();
        assert!(
            err.probe_failed,
            "a summary of probe failures is still a probe failure: {err:?}"
        );

        let mixed = aggregate_failures(
            "update",
            vec![
                UpdateError::probe_failure("could not determine what to patch", "h1"),
                UpdateError::new("Unknown Error", "h2"),
            ],
        )
        .unwrap_err();
        assert!(
            !mixed.probe_failed,
            "one host that did dispatch a patch clears the flag: {mixed:?}"
        );

        // `cancelled` is deliberately not summarised, so a cancel cannot mask
        // a real failure collected beside it. On what does and does not produce
        // one, see the `cancelled` comment in `aggregate_failures`.
        let cancelled = aggregate_failures(
            "update",
            vec![
                UpdateError::cancelled("cancelled before pkg-a"),
                UpdateError::cancelled("cancelled before pkg-b"),
            ],
        )
        .unwrap_err();
        assert!(
            !cancelled.is_cancelled(),
            "aggregation must not mint a cancel verdict: {cancelled:?}"
        );
    }

    #[test]
    fn aggregate_failures_summarises_multiple_hosts() {
        let failures = vec![
            UpdateError::new("boom", "h2"),
            UpdateError::new("boom", "h1"),
        ];
        let err = aggregate_failures("prepare", failures).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("prepare failed on h1, h2"),
            "aggregated message names both hosts sorted: {msg}"
        );
    }

    #[test]
    fn aggregate_failures_names_each_host_once() {
        // One host can legitimately contribute two failures with two distinct
        // causes: a transactional prepare that exits 0 but writes to stderr is a
        // failure and still reboots, and that reboot can fail too. Undeduped the
        // roll-call reads "prepare failed on h1, h1". (One signal that trips two
        // rules is resolved upstream in `prepare_body` instead: deduping a
        // roll-call would not restore the `host` field the summary branch drops.)
        let err = aggregate_failures(
            "prepare",
            vec![
                UpdateError::new("prepare command failed", "h1"),
                UpdateError::new("did not come back after the reboot", "h1"),
            ],
        )
        .unwrap_err();
        // `starts_with`, not `contains`: "prepare failed on h1, h1 (" contains
        // "prepare failed on h1" too, so a `contains` here would pin nothing.
        assert!(
            err.reason.starts_with("prepare failed on h1 ("),
            "one host, named once: {}",
            err.reason
        );
        // Both causes still reach the operator: this dedups the roll-call, not
        // the diagnosis.
        assert!(
            err.reason.contains("h1: prepare command failed")
                && err
                    .reason
                    .contains("h1: did not come back after the reboot"),
            "both causes survive: {}",
            err.reason
        );
        // A dedup that collapsed distinct hosts would hide one.
        let err = aggregate_failures(
            "prepare",
            vec![
                UpdateError::new("boom", "h1"),
                UpdateError::new("boom", "h2"),
            ],
        )
        .unwrap_err();
        assert!(
            err.reason.starts_with("prepare failed on h1, h2 ("),
            "two hosts stay two: {}",
            err.reason
        );
    }

    #[test]
    fn completed_hosts_claims_nothing_beside_a_hostless_failure() {
        let (t1, _h1) = sles_target("h1", "");
        let (t2, _h2) = sles_target("h2", "");
        let group = HostsGroup::new(vec![t1, t2], false);
        let names = group.names();

        let named = [UpdateError::new("boom", "h2")];
        assert_eq!(completed_hosts(&group, &names, &named), ["h1"]);
        let hostless = [UpdateError::reason_only("boom")];
        assert!(completed_hosts(&group, &names, &hostless).is_empty());
    }

    #[test]
    fn only_a_check_failure_and_a_reboot_not_taken_roll_back() {
        let e = || UpdateError::new("boom", "h1");
        let scope = || RollbackScope::new("h1".to_owned(), names(&["h1", "h2"]));
        for (failure, expected) in [
            (UpdateFailure::Check(e(), scope()), true),
            (UpdateFailure::RebootNotTaken(e(), scope()), true),
            (UpdateFailure::Prepare(e()), false),
            (UpdateFailure::MissingUpdater(e()), false),
            (UpdateFailure::Cancelled(e()), false),
            (UpdateFailure::Reboot(e()), false),
            (UpdateFailure::NotRun(e()), false),
            (UpdateFailure::ProbeFailed(e()), false),
            (UpdateFailure::Excluded(e()), false),
            (UpdateFailure::RepoAdd(e()), false),
            (UpdateFailure::LockFailed(e()), false),
        ] {
            let rollback = failure.rollback();
            assert_eq!(rollback.is_some(), expected, "{failure:?}");
            if let Some(rollback) = rollback {
                assert_eq!(rollback.hosts(), &names(&["h1", "h2"]));
            }
        }
    }

    /// A rollback route cannot hand the rollback an empty scope: the scope is
    /// built around the host whose failure calls for it, so that host is rolled
    /// back even when the hosts it was given leave it out, or are none.
    #[test]
    fn a_rollback_scope_always_holds_the_host_that_calls_for_it() {
        assert_eq!(
            RollbackScope::new("h1".to_owned(), Vec::new()).hosts(),
            &names(&["h1"])
        );
        assert_eq!(
            RollbackScope::new("h2".to_owned(), names(&["h1", "h3"])).hosts(),
            &names(&["h1", "h2", "h3"])
        );
    }

    // --- perform_update ----------------------------------------------------

    /// Builds an SLES report seeded by [`seed_rrid_and_package`].
    fn report_with_rrid() -> SlReport {
        let mut report = SlReport::new(Config::default());
        seed_rrid_and_package(&mut report);
        report
    }

    #[tokio::test]
    async fn perform_update_issues_updater_command_with_repa() {
        let (t, handle) = sles_target("h1", "");
        let mut group = HostsGroup::new(vec![t], false);
        let report = report_with_rrid();
        let packages = report.get_package_list();

        // noprepare=true keeps the flow to update + checks.
        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await;
        assert!(res.is_ok(), "successful update returns Ok: {res:?}");

        let cmds = handle.commands();
        assert!(
            cmds.iter().any(|c| c.contains(":p=42:7")),
            "expected updater command carrying $repa: {cmds:?}"
        );
    }

    /// Mutations caught: no mark, or one placed before the patch, so the patch
    /// entry itself would count as run on the update.
    #[tokio::test]
    async fn perform_update_starts_the_update_build_after_its_patch_entry() {
        let (t, handle) = sles_target("h1", "");
        let mut group = HostsGroup::new(vec![t], false);
        let report = report_with_rrid();
        let packages = report.get_package_list();
        perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await
        .unwrap();
        // The mock logs what it answers, not the command: find it in the run order.
        let log = group.get("h1").unwrap().out();
        let ran = handle.commands();
        assert_eq!(log.len(), ran.len());
        let patch = ran.iter().position(|c| c.contains("-t patch")).unwrap();
        assert!(patch > 0, "the repository add runs first");
        assert_eq!(log.build_of(patch - 1), Build::Released);
        assert_eq!(log.build_of(patch), Build::Released);
        assert_eq!(log.build_of(patch + 1), Build::Update);
    }

    /// Mutation caught: the update's stamp dropped, so a host updated with
    /// no prepare has no first install.
    #[tokio::test]
    async fn perform_update_stamps_the_first_install_at_its_patch_entry() {
        let (t, handle) = sles_target("h1", "");
        let mut group = HostsGroup::new(vec![t], false);
        let report = report_with_rrid();
        let packages = report.get_package_list();
        perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await
        .unwrap();
        let ran = handle.commands();
        let patch = ran.iter().position(|c| c.contains("-t patch")).unwrap();
        let first = group.get("h1").unwrap().out().first_install().unwrap();
        assert_eq!(first.at, patch, "{ran:?}");
    }

    /// The update's own stamp leaves the prepare's in place, and a disabled
    /// host, which runs nothing, is not stamped. Mutations caught: the update
    /// re-stamping, or the stamp set on a disabled host.
    #[tokio::test]
    async fn perform_update_keeps_the_prepare_stamp_and_skips_a_disabled_host() {
        let (t1, h1) = sles_target("h1", "");
        let (mut t2, _h2) = sles_target("h2", "");
        t2.set_state(TargetState::Disabled);
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let report = report_with_rrid();
        let packages = report.get_package_list();
        perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().allow_removal(),
            &mut Vec::new(),
        )
        .await
        .unwrap();
        let ran = h1.commands();
        let log = group.get("h1").unwrap().out();
        assert_eq!(log.len(), ran.len(), "{ran:?}");
        let at = log.first_install().unwrap().at;
        let patch = ran.iter().position(|c| c.contains("-t patch")).unwrap();
        assert!(at < patch, "{at} {ran:?}");
        assert!(
            ran[at].starts_with("LC_ALL=C zypper -n in "),
            "{at} {ran:?}"
        );
        assert_eq!(group.get("h2").unwrap().out().first_install(), None);
    }

    /// Mutation caught: a clock before the epoch read as time 0.
    #[test]
    fn a_clock_before_the_epoch_has_no_time() {
        let epoch = std::time::UNIX_EPOCH;
        assert_eq!(
            epoch_secs_at(epoch - std::time::Duration::from_secs(1)),
            None
        );
        assert_eq!(
            epoch_secs_at(epoch + std::time::Duration::from_secs(5)),
            Some(5)
        );
    }

    /// Mutation caught: marking every host the patch was dispatched to, so a
    /// patch that never ran to completion or found nothing to patch would tag
    /// the host's later entries `update`.
    #[tokio::test]
    async fn perform_update_leaves_a_host_whose_patch_did_not_run_on_the_released_build() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        for (label, (t, handle, patch)) in [
            ("exit -1", sles_target_with_patch_exit("h1", &packages, -1)),
            (
                "probe failure",
                sles_target_with_probe_failure("h1", &packages),
            ),
        ] {
            let mut group = HostsGroup::new(vec![t], false);
            let res = perform_update(
                &mut group,
                &NoopRepo,
                &packages,
                "42",
                "7",
                None,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut Vec::new(),
            )
            .await;
            assert!(res.is_err(), "{label}: {res:?}");
            assert!(handle.commands().contains(&patch), "{label}: patch sent");
            let log = group.get("h1").unwrap().out();
            assert_eq!(log.build_of(log.len()), Build::Released, "{label}");
            assert_eq!(log.first_install(), None, "{label}");
        }
    }

    /// Mutation caught: marking only the hosts whose check passed, so a
    /// failed patch the rollback then undoes would never be on the update.
    #[tokio::test]
    async fn a_failed_patch_runs_on_the_update_until_its_rollback() {
        let mut report = crate::reports::SlReport::new(Config::default());
        seed_rrid_and_package(&mut report);
        let packages = report.get_package_list();
        let (t, handle, patch) = sles_target_with_patch_exit("h1", &packages, 104);
        let mut group = HostsGroup::new(vec![t], false);
        report
            .perform_update(
                &mut group,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut Vec::new(),
            )
            .await
            .expect_err("the patch failed its check");
        let log = group.get("h1").unwrap().out();
        let ran = handle.commands();
        assert_eq!(log.len(), ran.len());
        let at = ran.iter().position(|c| *c == patch).unwrap();
        let downgrade = ran
            .iter()
            .rposition(|c| c.contains("--oldpackage"))
            .unwrap();
        assert_eq!(log.build_of(at + 1), Build::Update);
        assert_eq!(log.build_of(downgrade), Build::Update);
        assert_eq!(log.build_of(downgrade + 1), Build::RolledBack);
    }

    #[tokio::test]
    async fn perform_update_aborts_cleanly_when_no_updater_doer() {
        // An unknown release has no updater doer: a hard fail naming the host,
        // with no lock taken and no repo added or removed.
        let conn = MockConnection::new("h1").with_default(CommandLog::new("", "", "", 0, 0));
        let handle = conn.clone();
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("gentoo", "1", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        let mut group = HostsGroup::new(vec![t], false);
        let repo = RecordingRepo::default();
        let report = report_with_rrid();
        let _ = report;

        let res = perform_update(
            &mut group,
            &repo,
            &["pkg-a".to_owned()],
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await;
        let err = match res {
            Err(UpdateFailure::MissingUpdater(e)) => e,
            other => panic!("missing updater is a hard fail Err(MissingUpdater): {other:?}"),
        };
        assert_eq!(err.host.as_deref(), Some("h1"));
        assert!(
            err.reason.contains("missing updater"),
            "reason: {}",
            err.reason
        );

        let cmds = handle.commands();
        assert!(
            !cmds.iter().any(|c| c.contains(":p=42:7")),
            "no updater doer ⇒ no updater command issued: {cmds:?}"
        );
        let ops = repo.ops.lock().unwrap().clone();
        assert!(
            ops.is_empty(),
            "no updater doer ⇒ no lock, no repo add, nothing to remove: {ops:?}"
        );
        assert_no_lock_taken(&handle, "h1");
        assert!(
            err.reason
                .contains("missing updater: h1 (gentoo 1, non-transactional)"),
            "reason must name the host with its product: {}",
            err.reason
        );
        // #407's other half: with `noprepare` nothing was installed and no
        // updater command dispatched, so this abort is correct to stay silent.
        assert!(
            handle.file_contents(HISTORY_LOG).is_none(),
            "an abort that dispatched nothing must leave no row: {:?}",
            handle.file_contents(HISTORY_LOG)
        );
    }

    #[tokio::test]
    async fn update_missing_updater_aborts_before_a_failing_repo_add() {
        // The early updater check runs before any lock or repo change, so a
        // host with no updater aborts with `MissingUpdater` even when its repo
        // add would have failed too — the smaller eligible set never gets to
        // drop it. The mock fails every command, so without the pre-check this
        // would be a `RepoAdd` abort with a lock taken and an `ar` issued.
        let conn = MockConnection::new("h1").with_default(CommandLog::new("", "", "boom", 1, 0));
        let handle = conn.clone();
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("gentoo", "1", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        let mut group = HostsGroup::new(vec![t], false);
        let mut report = report_with_rrid();
        report.base_mut().update_repos.insert(
            SystemProduct::new("gentoo", "1", "x86_64"),
            "https://example/repo".to_owned(),
        );
        let packages = report.get_package_list();

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await;
        let err = match res {
            Err(UpdateFailure::MissingUpdater(e)) => e,
            other => panic!("a missing updater is a hard fail Err(MissingUpdater): {other:?}"),
        };
        assert_eq!(err.host.as_deref(), Some("h1"));
        assert!(
            err.reason
                .contains("missing updater: h1 (gentoo 1, non-transactional)"),
            "reason must name the host with its product: {}",
            err.reason
        );
        assert!(
            handle.commands().is_empty(),
            "the early abort dispatches nothing at all, not even a repo add: {:?}",
            handle.commands()
        );
        assert_no_lock_taken(&handle, "h1");
    }

    /// One unresolvable host aborts the whole update before anything runs:
    /// a healthy peer is left untouched — no commands, no lock.
    #[tokio::test]
    async fn update_missing_updater_aborts_before_healthy_peers_run() {
        let bad = MockConnection::new("h1").with_default(CommandLog::new("", "", "boom", 1, 0));
        let bad_handle = bad.clone();
        let mut h1 = Target::with_connection("h1", TargetState::Enabled, Box::new(bad));
        h1.set_system(
            System::new(
                SystemProduct::new("gentoo", "1", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        let (h2, h2handle) = sles_target("h2", "");
        let mut group = HostsGroup::new(vec![h1, h2], false);
        let mut report = report_with_rrid();
        report.base_mut().update_repos.insert(
            SystemProduct::new("gentoo", "1", "x86_64"),
            "https://example/repo".to_owned(),
        );
        let packages = report.get_package_list();

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await;
        let err = match res {
            Err(UpdateFailure::MissingUpdater(e)) => e,
            other => panic!("a missing updater is a hard fail Err(MissingUpdater): {other:?}"),
        };
        assert!(
            err.reason
                .contains("missing updater: h1 (gentoo 1, non-transactional)"),
            "reason must name the unresolvable host: {}",
            err.reason
        );
        assert!(
            bad_handle.commands().is_empty(),
            "nothing dispatched on the unresolvable host"
        );
        assert!(
            h2handle.commands().is_empty(),
            "healthy peers are left untouched: {:?}",
            h2handle.commands()
        );
        assert_no_lock_taken(&h2handle, "h2");
    }

    #[test]
    fn build_update_maps_names_an_unresolvable_host_with_its_key() {
        // The late gate shares the early check's rule and message, pinned here
        // directly: a true `render_command` failure cannot be scripted through
        // any existing mock (the mock scripts shell responses, not template
        // substitution, and the registry has no doer-injection seam), so the
        // labeled refusal is exercised through the unresolvable-host arm.
        let conn = MockConnection::new("h1").with_default(CommandLog::new("", "", "", 0, 0));
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("gentoo", "1", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        let group = HostsGroup::new(vec![t], false);
        let registry = WorkflowRegistry::default();
        let eligible: BTreeSet<String> = ["h1".to_owned()].into_iter().collect();
        let err = build_update_maps(&group, &registry, ":p=42:7", "pkg-a", &eligible)
            .expect_err("a host with no updater doer must fail the late gate");
        assert_eq!(err.host.as_deref(), Some("h1"));
        assert!(
            err.reason
                .contains("missing updater: h1 (gentoo 1, non-transactional)"),
            "reason: {}",
            err.reason
        );
    }

    // --- perform_downgrade -------------------------------------------------

    #[tokio::test]
    async fn perform_downgrade_resolves_versions_and_issues_one_command() {
        let (t, handle) = sles_target("h1", "pkg-a = 1.0-1\npkg-b = 2.0-1\n");
        let mut group = HostsGroup::new(vec![t], false);

        let res = perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned(), "pkg-b".to_owned()],
            None,
            &mut Vec::new(),
        )
        .await;
        assert!(res.is_ok(), "a clean downgrade returns Ok: {res:?}");

        let cmds = handle.commands();
        let sent: Vec<&String> = cmds.iter().filter(|c| c.contains("--oldpackage")).collect();
        assert_eq!(sent.len(), 1, "{cmds:?}");
        assert!(
            sent[0].contains("pkg-a=1.0-1") && sent[0].contains("pkg-b=2.0-1"),
            "expected one downgrade to both resolved versions: {cmds:?}"
        );
    }

    /// A YUM host has no version probe, so nothing can be sent to it; the
    /// SLES peer still rolls back. Mutations caught: an `Ok` over the YUM host,
    /// and refusing the whole group instead of naming that one host.
    #[tokio::test]
    async fn perform_downgrade_names_a_yum_host_it_cannot_downgrade() {
        let (sles, sles_handle) = sles_target("h1", "pkg-a = 1.0-1\n");
        let (rhel, rhel_handle) = rhel_target_with_stale_versions("h2").await;
        let mut group = HostsGroup::new(vec![sles, rhel], false);

        let err = perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            None,
            &mut Vec::new(),
        )
        .await
        .expect_err("a host sent no downgrade must not read as rolled back");

        assert_eq!(err.host.as_deref(), Some("h2"), "{err:?}");
        assert!(err.reason.contains("not downgraded"), "{err:?}");
        assert_eq!(err.completed, vec!["h1".to_owned()], "{err:?}");
        assert!(
            sles_handle
                .commands()
                .iter()
                .any(|c| c.contains("--oldpackage") && c.contains("pkg-a=1.0-1")),
            "{:?}",
            sles_handle.commands()
        );
        assert!(
            !rhel_handle
                .commands()
                .iter()
                .any(|c| c.contains("downgrade")),
            "{:?}",
            rhel_handle.commands()
        );
        assert_eq!(
            downgrade_events(&sles_handle),
            ["downgrade-sent:pkg-a", "downgrade:pkg-a"]
        );
        assert!(downgrade_events(&rhel_handle).is_empty());
    }

    /// A RHEL host whose last stdout is a version line for `pkg-a`, as a
    /// command before `downgrade` can leave it: no probe runs there to replace it.
    async fn rhel_target_with_stale_versions(hostname: &str) -> (Target, MockConnection) {
        let conn = MockConnection::new(hostname).with_default(CommandLog::new(
            "",
            "pkg-a = 1.0-1\n",
            "",
            0,
            0,
        ));
        let handle = conn.clone();
        let mut t = Target::with_connection(hostname, TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("rhel", "8", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        let mut group = HostsGroup::new(vec![t], false);
        group.run("rpm -q --provides pkg-a").await;
        let t = group.remove(hostname).unwrap();
        assert_eq!(t.lastout(), "pkg-a = 1.0-1\n");
        (t, handle)
    }

    /// Mutation caught: reading versions from a host no probe ran on, which
    /// sent the YUM host a downgrade built from its stale stdout.
    #[tokio::test]
    async fn perform_downgrade_ignores_the_stale_stdout_of_a_yum_host() {
        let (sles, _) = sles_target("h1", "pkg-a = 1.0-1\n");
        let (rhel, rhel_handle) = rhel_target_with_stale_versions("h2").await;
        let mut group = HostsGroup::new(vec![sles, rhel], false);

        let err = perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            None,
            &mut Vec::new(),
        )
        .await
        .expect_err("the YUM host was not downgraded");

        assert_eq!(
            err.to_string(),
            "h2: no package version probe for this host's package manager; not downgraded"
        );
        assert_eq!(rhel_handle.commands(), ["rpm -q --provides pkg-a"]);
        assert!(downgrade_events(&rhel_handle).is_empty());
    }

    /// A disabled host runs nothing and is never failed, whatever it lacks.
    /// Mutation caught: naming a disabled host as not downgraded.
    #[tokio::test]
    async fn perform_downgrade_leaves_disabled_hosts_it_cannot_downgrade_alone() {
        let (sles, _) = sles_target("h1", "pkg-a = 1.0-1\n");
        let (mut rhel, _) = rhel_target("h2");
        rhel.set_state(TargetState::Disabled);
        let (mut unknown, _) = unclassified_target("h3");
        unknown.set_state(TargetState::Disabled);
        let mut group = HostsGroup::new(vec![sles, rhel, unknown], false);

        let res = perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            None,
            &mut Vec::new(),
        )
        .await;

        assert!(res.is_ok(), "{res:?}");
    }

    /// Mutation caught: the all-probes-dead abort dropping the YUM host.
    #[tokio::test]
    async fn perform_downgrade_all_dead_probes_still_name_the_yum_host() {
        let (sles, _) = sles_target_with_exit("h1", "", -1);
        let (rhel, _) = rhel_target("h2");
        let mut group = HostsGroup::new(vec![sles, rhel], false);

        let err = perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            None,
            &mut Vec::new(),
        )
        .await
        .expect_err("no host was downgraded");

        assert!(
            err.reason.contains("h1: package version probe failed")
                && err.reason.contains("h2: no package version probe"),
            "{err:?}"
        );
    }

    /// An enabled host with no parsed system, so no workflow key and no doer.
    fn unclassified_target(hostname: &str) -> (Target, MockConnection) {
        let conn = MockConnection::new(hostname).with_default(CommandLog::new("", "", "", 0, 0));
        let handle = conn.clone();
        let t = Target::with_connection(hostname, TargetState::Enabled, Box::new(conn));
        (t, handle)
    }

    /// Mutation caught: skipping a host with no downgrader, which returned
    /// `Ok` having sent it nothing.
    #[tokio::test]
    async fn perform_downgrade_names_a_host_it_cannot_classify() {
        let (sles, sles_handle) = sles_target("h1", "pkg-a = 1.0-1\n");
        let (unknown, _) = unclassified_target("h2");
        let mut group = HostsGroup::new(vec![sles, unknown], false);

        let err = perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            None,
            &mut Vec::new(),
        )
        .await
        .expect_err("a host sent no downgrade must not read as rolled back");

        assert_eq!(
            err.to_string(),
            "h2: no downgrader for this host (unrecognised product, non-transactional); not \
             downgraded"
        );
        assert_eq!(err.completed, vec!["h1".to_owned()], "{err:?}");
        assert!(
            sles_handle
                .commands()
                .iter()
                .any(|c| c.contains("--oldpackage") && c.contains("pkg-a=1.0-1")),
            "{:?}",
            sles_handle.commands()
        );
        assert_eq!(
            downgrade_events(&sles_handle),
            ["downgrade-sent:pkg-a", "downgrade:pkg-a"]
        );
    }

    /// Mutation caught: raising the YUM host alone, which hid the host whose
    /// probe died from the returned error.
    #[tokio::test]
    async fn perform_downgrade_names_a_dead_probe_beside_a_yum_host() {
        let (dead, dead_handle) = sles_target_with_exit("h1", "", -1);
        let (rhel, rhel_handle) = rhel_target_with_stale_versions("h2").await;
        let (sles, sles_handle) = sles_target("h3", "pkg-a = 1.0-1\n");
        let mut group = HostsGroup::new(vec![dead, rhel, sles], false);

        let err = perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            None,
            &mut Vec::new(),
        )
        .await
        .expect_err("two hosts were not downgraded");

        assert_eq!(
            err.to_string(),
            "downgrade failed on h1, h2 (h2: no package version probe for this host's package \
             manager; not downgraded; h1: package version probe failed)"
        );
        assert_eq!(err.completed, vec!["h3".to_owned()], "{err:?}");
        assert!(downgrade_events(&dead_handle).is_empty());
        assert!(downgrade_events(&rhel_handle).is_empty());
        assert_eq!(
            downgrade_events(&sles_handle),
            ["downgrade-sent:pkg-a", "downgrade:pkg-a"]
        );
    }

    /// Mutation caught: the verdict not told about the YUM host, which logged
    /// the all-clear over a host nothing was sent to.
    #[tokio::test]
    async fn perform_downgrade_withholds_done_beside_a_yum_host() {
        let (sles, _) = sles_target("h1", "pkg-a = 1.0-1\n");
        let (rhel, _) = rhel_target("h2");
        let mut group = HostsGroup::new(vec![sles, rhel], false);

        let (res, logs) = capture_logs(perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            None,
            &mut Vec::new(),
        ))
        .await;

        res.expect_err("the YUM host was not downgraded");
        assert!(!logs.lines().any(|l| l == "done"), "{logs}");
        let unverified = logs
            .lines()
            .find(|l| l.contains("unverified"))
            .unwrap_or_else(|| panic!("no warning about the unverified host: {logs}"));
        assert!(unverified.contains("h2"), "{unverified}");
    }

    /// No host has a probe, so no probe runs at all. Mutation caught: an empty
    /// probe map reading as nothing to do.
    #[tokio::test]
    async fn perform_downgrade_names_every_host_of_an_all_yum_group() {
        let (t2, h2) = rhel_target_with_stale_versions("h2").await;
        let (t3, h3) = rhel_target_with_stale_versions("h3").await;
        let mut group = HostsGroup::new(vec![t2, t3], false);

        let err = perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            None,
            &mut Vec::new(),
        )
        .await
        .expect_err("no host was downgraded");

        assert_eq!(
            err.to_string(),
            "downgrade failed on h2, h3 (h2: no package version probe for this host's package \
             manager; not downgraded; h3: no package version probe for this host's package \
             manager; not downgraded)"
        );
        assert!(err.completed.is_empty(), "{err:?}");
        for handle in [&h2, &h3] {
            assert!(
                !handle.commands().iter().any(|c| c.contains("downgrade")),
                "{:?}",
                handle.commands()
            );
            assert!(downgrade_events(handle).is_empty());
        }
    }

    /// Mutations caught: no mark, or one placed before the downgrade command.
    #[tokio::test]
    async fn perform_downgrade_starts_the_rolled_back_build_after_its_command() {
        let (t, handle) = sles_target("h1", "pkg-a = 1.0-1\n");
        let mut group = HostsGroup::new(vec![t], false);
        group.mark_build(&names(&["h1"]), Build::Update);
        perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            None,
            &mut Vec::new(),
        )
        .await
        .unwrap();
        let log = group.get("h1").unwrap().out();
        let ran = handle.commands();
        assert_eq!(log.len(), ran.len());
        let downgrade = ran.iter().rposition(|c| c.contains("1.0-1")).unwrap();
        assert_eq!(log.build_of(downgrade), Build::Update);
        assert_eq!(log.build_of(downgrade + 1), Build::RolledBack);
    }

    /// Mutation caught: marking every host a downgrade was sent to, so a
    /// failed one, its transactional reboot skipped, would read as rolled back.
    #[tokio::test]
    async fn a_failed_transactional_downgrade_stays_on_the_update() {
        let (t, handle) = slmicro_target_failing_its_downgrade("h1");
        let mut group = HostsGroup::new(vec![t], false);
        group.mark_build(&names(&["h1"]), Build::Update);
        perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            None,
            &mut Vec::new(),
        )
        .await
        .expect_err("the downgrade failed");
        assert!(handle.commands().iter().any(|c| c.contains("--oldpackage")));
        let log = group.get("h1").unwrap().out();
        assert_eq!(log.build_of(log.len()), Build::Update);
    }

    /// The build of `host`'s reboot entry, and of what it logs next.
    fn builds_at_reboot(group: &HostsGroup, host: &str) -> (Build, Build) {
        let log = group.get(host).unwrap().out();
        let reboot = log
            .iter()
            .position(|e| e.command.contains("reboot"))
            .unwrap();
        (log.build_of(reboot), log.build_of(log.len()))
    }

    /// Mutations caught: marking a transactional host before its reboot,
    /// marking one whose reboot failed, marking none beside a failed peer, and
    /// reading a host that did not come back as on either build.
    #[tokio::test]
    async fn a_transactional_downgrade_changes_the_build_only_with_its_reboot() {
        for (how, after) in [
            (RebootFault::WentNowhere, Build::Update),
            (RebootFault::Undispatched, Build::Update),
            (RebootFault::Unreachable, Build::Unknown),
        ] {
            let (t1, _) = slmicro_target("h1", "pkg-a = 1.0-1\n", 0);
            let (t2, h2) = slmicro_reboot_failure("h2", how);
            let mut group = HostsGroup::new(vec![t1, t2], false);
            group.mark_build(&names(&["h1", "h2"]), Build::Update);
            perform_downgrade(
                &mut group,
                &NoopRepo,
                &["pkg-a".to_owned()],
                None,
                &mut Vec::new(),
            )
            .await
            .expect_err("h2's reboot failed");
            assert!(h2.commands().iter().any(|c| c.contains("--oldpackage")));
            assert_eq!(builds_at_reboot(&group, "h2"), (after, after), "{how:?}");
            assert_eq!(
                builds_at_reboot(&group, "h1"),
                (Build::Update, Build::RolledBack),
                "{how:?}"
            );
        }
    }

    /// Mutations caught: marking a transactional host before its reboot, and
    /// marking one whose reboot failed.
    #[tokio::test]
    async fn a_transactional_update_changes_the_build_only_with_its_reboot() {
        let report = report_with_rrid();
        let (t1, _) = slmicro_target("h1", "", 0);
        let (t2, _) = slmicro_reboot_failure("h2", RebootFault::Unreachable);
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let res = perform_update(
            &mut group,
            &report,
            &report.get_package_list(),
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await;
        assert!(matches!(res, Err(UpdateFailure::Reboot(_))), "{res:?}");
        assert_eq!(
            builds_at_reboot(&group, "h2"),
            (Build::Unknown, Build::Unknown)
        );
        assert_eq!(
            builds_at_reboot(&group, "h1"),
            (Build::Released, Build::Update)
        );
    }

    /// A host whose build was unknown stays so when its next reboot does not
    /// happen. Mutation caught: that reboot read as proof of the build before.
    #[tokio::test]
    async fn a_reboot_that_did_not_happen_leaves_an_unknown_build_unknown() {
        let (t, _) = slmicro_reboot_failure("h1", RebootFault::WentNowhere);
        let mut group = HostsGroup::new(vec![t], false);
        group.mark_build(&names(&["h1"]), Build::Unknown);
        perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            None,
            &mut Vec::new(),
        )
        .await
        .expect_err("h1 never rebooted");
        let log = group.get("h1").unwrap().out();
        assert_eq!(log.build_of(log.len()), Build::Unknown);
    }

    /// A forced abort drops the future while the host reboots. Mutation
    /// caught: the build marked unknown only after the reboot.
    #[tokio::test(start_paused = true)]
    async fn an_abort_during_the_reboot_leaves_the_build_unknown() {
        for update in [true, false] {
            let conn = MockConnection::new("h1")
                .with_default(CommandLog::new("", "pkg-a = 1.0-1\n", "", 0, 0))
                .with_changing_boot_id()
                .with_reconnect_delay(std::time::Duration::from_secs(600));
            let handle = conn.clone();
            let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
            t.set_system(
                System::new(
                    SystemProduct::new("SL-Micro", "6.0", "x86_64"),
                    BTreeSet::new(),
                    true,
                ),
                true,
            );
            let mut group = HostsGroup::new(vec![t], false);
            let limit = std::time::Duration::from_secs(60);
            let report = report_with_rrid();
            let packages = report.get_package_list();
            let mut diagnostics = Vec::new();
            let dropped = if update {
                let run = perform_update(
                    &mut group,
                    &report,
                    &packages,
                    "42",
                    "7",
                    None,
                    UpdateOptions::default().noprepare().allow_removal(),
                    &mut diagnostics,
                );
                tokio::time::timeout(limit, run).await.is_err()
            } else {
                let run =
                    perform_downgrade(&mut group, &NoopRepo, &packages, None, &mut diagnostics);
                tokio::time::timeout(limit, run).await.is_err()
            };
            assert!(dropped, "update {update}: the host must still be away");
            assert!(rebooted(&handle), "update {update}");
            let log = group.get("h1").unwrap().out();
            assert_eq!(
                log.build_of(log.len() - 1),
                Build::Released,
                "update {update}"
            );
            assert_eq!(log.build_of(log.len()), Build::Unknown, "update {update}");
        }
    }

    /// A transactional host whose boot id changes with its `nth` read of it,
    /// so every reboot before that did not happen: a reboot reads it twice.
    fn slmicro_rebooting_from(nth: usize) -> (Target, MockConnection) {
        slmicro_h1_on(rebooting_from(nth))
    }

    /// The connection of [`slmicro_rebooting_from`].
    fn rebooting_from(nth: usize) -> MockConnection {
        const BOOT_ID: &str = "cat /proc/sys/kernel/random/boot_id";
        MockConnection::new("h1")
            .with_default(CommandLog::new("", "pkg-a = 1.0-1\n", "", 0, 0))
            .with_response_from(BOOT_ID, nth, CommandLog::new(BOOT_ID, "other", "", 0, 0))
    }

    /// The SL-Micro 6.0 host `h1` on `conn`.
    fn slmicro_h1_on(conn: MockConnection) -> (Target, MockConnection) {
        let handle = conn.clone();
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SL-Micro", "6.0", "x86_64"),
                BTreeSet::new(),
                true,
            ),
            true,
        );
        (t, handle)
    }

    /// The builds of a command run on `h1`, of the `reboot` command's reboot
    /// after it, and of a command run after that.
    async fn builds_across_a_reboot(group: &mut HostsGroup) -> [Build; 3] {
        let start = group.get("h1").unwrap().out().len();
        group.run("id").await;
        let report = group.reboot_selected("reboot", "", &names(&["h1"])).await;
        assert!(report.outcomes["h1"].is_ok(), "{:?}", report.outcomes);
        group.run("id").await;
        let log = group.get("h1").unwrap().out();
        assert_eq!(log.len(), start + 3);
        [0, 1, 2].map(|i| log.build_of(start + i))
    }

    /// Mutation caught: the staged snapshot forgotten once its own reboot did
    /// not happen.
    #[tokio::test]
    async fn a_later_reboot_into_a_staged_downgrade_leaves_the_build_unknown() {
        let (t, _) = slmicro_rebooting_from(4);
        let mut group = HostsGroup::new(vec![t], false);
        group.mark_build(&names(&["h1"]), Build::Update);
        let err = perform_downgrade(
            &mut group,
            &report_with_rrid(),
            &["pkg-a".to_owned()],
            None,
            &mut Vec::new(),
        )
        .await
        .expect_err("h1 did not reboot");
        assert!(err.reason.contains("never rebooted"), "{err:?}");
        assert_eq!(
            builds_across_a_reboot(&mut group).await,
            [Build::Update, Build::Update, Build::Unknown]
        );
    }

    #[tokio::test]
    async fn a_later_reboot_past_a_failed_update_and_rollback_leaves_the_build_unknown() {
        let (t, handle) = slmicro_rebooting_from(6);
        let mut group = HostsGroup::new(vec![t], false);
        let mut report = crate::reports::SlReport::new(Config::default());
        seed_rrid_and_package(&mut report);
        report
            .perform_update(
                &mut group,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut Vec::new(),
            )
            .await
            .expect_err("h1 did not reboot");
        assert!(handle.commands().iter().any(|c| c.contains("--oldpackage")));
        assert_eq!(
            builds_across_a_reboot(&mut group).await,
            [Build::Released, Build::Released, Build::Unknown]
        );
    }

    /// Its command may have staged something before it failed, and no reboot
    /// followed.
    #[tokio::test]
    async fn a_later_reboot_past_a_failed_downgrade_leaves_the_build_unknown() {
        let (t, _) = slmicro_target_failing_its_downgrade("h1");
        let mut group = HostsGroup::new(vec![t], false);
        group.mark_build(&names(&["h1"]), Build::Update);
        perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            None,
            &mut Vec::new(),
        )
        .await
        .expect_err("the downgrade failed");
        assert_eq!(
            builds_across_a_reboot(&mut group).await,
            [Build::Update, Build::Update, Build::Unknown]
        );
    }

    /// The patch script an `update` of `report` sends to an SL-Micro 6.0 host.
    async fn slmicro_patch(report: &crate::reports::SlReport) -> String {
        let (t, handle) = slmicro_target("h1", "", 0);
        let mut group = HostsGroup::new(vec![t], false);
        perform_update(
            &mut group,
            report,
            &report.get_package_list(),
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await
        .unwrap();
        handle
            .commands()
            .into_iter()
            .find(|c| c.contains("-t patch"))
            .unwrap()
    }

    /// A host on the update with a downgrade staged, whose reboots from the
    /// second on take.
    async fn slmicro_with_a_staged_downgrade() -> HostsGroup {
        let (t, _) = slmicro_rebooting_from(4);
        let mut group = HostsGroup::new(vec![t], false);
        group.mark_build(&names(&["h1"]), Build::Update);
        perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            None,
            &mut Vec::new(),
        )
        .await
        .expect_err("h1 did not reboot");
        group
    }

    /// `set_repo` refreshes in a snapshot off the booted one, so the staged
    /// downgrade is gone.
    #[tokio::test]
    async fn a_later_reboot_past_a_repository_refresh_keeps_the_build() {
        for operation in [RepoOp::Add, RepoOp::Remove] {
            let mut group = slmicro_with_a_staged_downgrade().await;
            group
                .fanout_set_repo(operation, &report_with_rrid(), None)
                .await;
            assert_eq!(
                builds_across_a_reboot(&mut group).await,
                [Build::Update; 3],
                "{operation:?}"
            );
        }
    }

    /// `prepare` installs on top of its own refresh, not of the staged
    /// downgrade.
    #[tokio::test]
    async fn a_prepare_past_a_staged_downgrade_keeps_the_build() {
        let mut group = slmicro_with_a_staged_downgrade().await;
        let start = group.get("h1").unwrap().out().len();
        perform_prepare(
            &mut group,
            &report_with_rrid(),
            &["pkg-a".to_owned()],
            false,
            false,
            false,
            &mut Vec::new(),
        )
        .await
        .unwrap();
        let log = group.get("h1").unwrap().out();
        assert!(
            log[start..].iter().any(|e| e.command.contains("reboot")),
            "the prepare rebooted h1"
        );
        assert_eq!(log.build_of(log.len()), Build::Update);
    }

    /// Unlike a failed probe, a patch that failed or was lost may have staged
    /// its snapshot. Mutation caught: any failure read as nothing staged.
    #[tokio::test]
    async fn a_later_reboot_past_a_failed_patch_leaves_the_build_unknown() {
        let report = report_with_rrid();
        let patch = slmicro_patch(&report).await;
        for exit in [1, -1] {
            let (t, _) = slmicro_h1_on(
                rebooting_from(2)
                    .with_response(patch.clone(), CommandLog::new(&patch, "", "", exit, 0)),
            );
            let mut group = HostsGroup::new(vec![t], false);
            let res = perform_update(
                &mut group,
                &report,
                &report.get_package_list(),
                "42",
                "7",
                None,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut Vec::new(),
            )
            .await;
            assert!(
                matches!(
                    res,
                    Err(UpdateFailure::Check(..) | UpdateFailure::NotRun(_))
                ),
                "{exit}: {res:?}"
            );
            assert_eq!(
                builds_across_a_reboot(&mut group).await,
                [Build::Released, Build::Released, Build::Unknown],
                "{exit}"
            );
        }
    }

    /// Mutations caught: a patch that never ran read as staged, and an earlier
    /// staged downgrade forgotten with it.
    #[tokio::test]
    async fn a_failed_patch_probe_leaves_what_was_staged_before_as_it_was() {
        use crate::update_workflow::checks::update::PROBE_FAILURE_MARKER;

        let report = report_with_rrid();
        let packages = report.get_package_list();
        let patch = slmicro_patch(&report).await;
        // Without a repository refresh of its own, the update patches on top of
        // what was staged.
        for (downgrade_staged, repo, nth, after) in [
            (false, &report as &dyn SetRepo, 2, Build::Update),
            (true, &report, 4, Build::Update),
            (true, &NoopRepo, 4, Build::Unknown),
        ] {
            let stdout = format!("{PROBE_FAILURE_MARKER}: zypper -n patches exited 6");
            let (t, _) = slmicro_h1_on(rebooting_from(nth).with_response(
                patch.clone(),
                CommandLog::new(patch.clone(), stdout, "", 6, 0),
            ));
            let mut group = HostsGroup::new(vec![t], false);
            group.mark_build(&names(&["h1"]), Build::Update);
            if downgrade_staged {
                perform_downgrade(&mut group, &NoopRepo, &packages, None, &mut Vec::new())
                    .await
                    .expect_err("h1 did not reboot");
            }
            let res = perform_update(
                &mut group,
                repo,
                &packages,
                "42",
                "7",
                None,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut Vec::new(),
            )
            .await;
            assert!(matches!(res, Err(UpdateFailure::ProbeFailed(_))), "{res:?}");
            assert_eq!(
                builds_across_a_reboot(&mut group).await,
                [Build::Update, Build::Update, after],
                "downgrade staged: {downgrade_staged}, expected {after:?}"
            );
        }
    }

    /// A forced abort drops the future while the patch runs. Mutation caught:
    /// the staged snapshot recorded only once the patch ended.
    #[tokio::test(start_paused = true)]
    async fn a_later_reboot_past_an_aborted_patch_leaves_the_build_unknown() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let options = || UpdateOptions::default().noprepare().allow_removal();
        let patch = slmicro_patch(&report).await;
        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_changing_boot_id()
            .with_blocking_command(patch.clone(), Arc::new(tokio::sync::Notify::new()));
        let handle = conn.clone();
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SL-Micro", "6.0", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            true,
        );
        let mut group = HostsGroup::new(vec![t], false);
        let mut diagnostics = Vec::new();
        let update = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            options(),
            &mut diagnostics,
        );
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(60), update)
                .await
                .is_err()
        );
        assert_eq!(handle.commands().last(), Some(&patch));
        assert_eq!(
            builds_across_a_reboot(&mut group).await,
            [Build::Released, Build::Released, Build::Unknown]
        );
    }

    /// The reset makes the booted snapshot the default again. Mutations
    /// caught: a reset that worked still leading to an unknown build, and one
    /// that failed read as having dropped the staged snapshot.
    #[tokio::test]
    async fn a_later_reboot_past_a_snapshot_reset_goes_by_how_the_reset_ended() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        for (reset, after) in [
            (
                CommandLog::new(TRANSACTIONAL_ROLLBACK, "", "", 0, 0),
                Build::Released,
            ),
            (already_default(), Build::Released),
            (
                CommandLog::new(TRANSACTIONAL_ROLLBACK, "", "rollback failed", 1, 0),
                Build::Unknown,
            ),
        ] {
            let (t1, h1) = repo_failing_target("h1", TRANSACTIONAL_REFRESH, 2, reset.clone());
            let (t2, _, _) = sles_target_with_patch_exit("h2", &packages, 104);
            let mut group = HostsGroup::new(vec![t1, t2], false);
            report
                .perform_update(
                    &mut group,
                    UpdateOptions::default().noprepare().allow_removal(),
                    &mut Vec::new(),
                )
                .await
                .expect_err("h2's patch failed");
            assert_eq!(resets(&h1), 1, "{reset:?}");
            assert_eq!(
                builds_across_a_reboot(&mut group).await,
                [Build::Released, Build::Released, after],
                "{reset:?}"
            );
        }
    }

    /// Mutations caught: the staged snapshot remembered past the reboot into
    /// it, and one recorded on a read-write host.
    #[tokio::test]
    async fn a_later_reboot_keeps_the_build_of_a_host_with_nothing_staged() {
        let report = report_with_rrid();
        for (t, _) in [slmicro_target("h1", "", 0), {
            let conn = MockConnection::new("h1")
                .with_default(CommandLog::new("", "", "", 0, 0))
                .with_changing_boot_id();
            sles15_on("h1", conn)
        }] {
            let transactional = t.transactional();
            let mut group = HostsGroup::new(vec![t], false);
            perform_update(
                &mut group,
                // A real repository removal refreshes, which clears the mark by itself.
                &NoopRepo,
                &report.get_package_list(),
                "42",
                "7",
                None,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut Vec::new(),
            )
            .await
            .unwrap();
            assert_eq!(
                builds_across_a_reboot(&mut group).await,
                [Build::Update; 3],
                "transactional {transactional}"
            );
        }
    }

    /// The host never leaves its first boot, so neither the update nor its
    /// rollback ever runs on it.
    #[tokio::test]
    async fn a_host_that_never_reboots_stays_on_the_released_build_past_the_rollback() {
        let (t, handle) = slmicro_reboot_failure("h1", RebootFault::WentNowhere);
        let mut group = HostsGroup::new(vec![t], false);
        let mut report = crate::reports::SlReport::new(Config::default());
        seed_rrid_and_package(&mut report);
        report
            .perform_update(
                &mut group,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut Vec::new(),
            )
            .await
            .expect_err("h1 never rebooted");
        assert!(handle.commands().iter().any(|c| c.contains("--oldpackage")));
        let log = group.get("h1").unwrap().out();
        for i in 0..=log.len() {
            assert_eq!(log.build_of(i), Build::Released, "entry {i}");
        }
    }

    /// Mutation caught: leaving a failed per-package downgrade out of the
    /// hosts that stay on the update.
    #[tokio::test]
    async fn a_failed_package_downgrade_stays_on_the_update() {
        let downgrade = {
            let doer =
                crate::update_workflow::actions::downgrade::downgrader("15", false, true).unwrap();
            let specs = quote_args(&["pkg-a=1.0-1"]);
            let vars: HashMap<&str, &str> = [("packages", "pkg-a"), ("specs", specs.as_str())]
                .into_iter()
                .collect();
            doer.render_command(&vars).unwrap()
        };
        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("", "pkg-a = 1.0-1\n", "", 0, 0))
            .with_response(
                downgrade.clone(),
                CommandLog::new(&downgrade, "", "", -1, 0),
            );
        let handle = conn.clone();
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        let mut group = HostsGroup::new(vec![t], false);
        group.mark_build(&names(&["h1"]), Build::Update);
        perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            None,
            &mut Vec::new(),
        )
        .await
        .expect_err("the downgrade did not run to completion");
        assert!(handle.commands().contains(&downgrade));
        let log = group.get("h1").unwrap().out();
        assert_eq!(log.build_of(log.len()), Build::Update);
    }

    #[tokio::test]
    async fn perform_downgrade_empty_package_list_is_a_noop() {
        // An empty package list returns before locking or probing: the probe
        // template with zero names would list the entire catalog.
        let (t, handle) = sles_target("h1", "pkg-a = 1.0-1\n");
        let mut group = HostsGroup::new(vec![t], false);

        let res = perform_downgrade(&mut group, &NoopRepo, &[], None, &mut Vec::new()).await;
        assert!(res.is_ok(), "empty list is a no-op Ok: {res:?}");
        assert!(
            handle.commands().is_empty(),
            "no command should run for an empty package list: {:?}",
            handle.commands()
        );
    }

    #[tokio::test]
    async fn perform_downgrade_dead_probe_aborts() {
        // Aborts instead of "completing" with zero downgrade commands run.
        let (t, handle) = sles_target_with_exit("h1", "", -1);
        let mut group = HostsGroup::new(vec![t], false);

        let res = perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            None,
            &mut Vec::new(),
        )
        .await;
        let err = res.expect_err("a dead probe must abort");
        assert_eq!(err.reason, "package version probe failed");
        assert_eq!(err.host.as_deref(), Some("h1"));
        assert!(
            !handle.commands().iter().any(|c| c.contains("--oldpackage")),
            "no downgrade command may run after a dead probe: {:?}",
            handle.commands()
        );
    }

    #[tokio::test]
    async fn perform_downgrade_partial_dead_probe_rolls_back_healthy_host() {
        // h1's probe succeeds (rolls back), h2's probe dies (exit -1). h2 is
        // skipped but h1 still rolls back; the error names only h2 at the end.
        let (t1, h1) = sles_target("h1", "pkg-a = 1.0-1\n");
        let (t2, h2) = sles_target_with_exit("h2", "", -1);
        let mut group = HostsGroup::new(vec![t1, t2], false);

        let res = perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            None,
            &mut Vec::new(),
        )
        .await;
        let err = res.expect_err("a partial dead probe still fails the command");
        assert_eq!(err.reason, "package version probe failed");
        assert_eq!(err.host.as_deref(), Some("h2"));
        assert!(
            h1.commands()
                .iter()
                .any(|c| c.contains("pkg-a") && c.contains("1.0-1")),
            "healthy host must roll back: {:?}",
            h1.commands()
        );
        assert!(
            !h2.commands().iter().any(|c| c.contains("--oldpackage")),
            "dead host must build no downgrade command: {:?}",
            h2.commands()
        );
        // Not every probe died, so the all-dead abort must not fire: exactly one
        // downgrade row. An abort-site write that escaped its `if` shows as two.
        let contents = String::from_utf8(
            h1.file_contents(HISTORY_LOG)
                .expect("the healthy host's row"),
        )
        .unwrap();
        assert_eq!(
            contents
                .lines()
                .filter(|l| l.contains(":downgrade:"))
                .count(),
            1,
            "exactly one downgrade row on the healthy host: {contents:?}"
        );
        assert_eq!(
            downgrade_events(&h1),
            ["downgrade-sent:pkg-a", "downgrade:pkg-a"]
        );
        assert!(
            h2.file_contents(HISTORY_LOG).is_none(),
            "the dead-probe host ran no downgrade: {:?}",
            downgrade_events(&h2)
        );
    }

    #[tokio::test]
    async fn downgrade_writes_no_row_on_a_host_the_probe_resolved_no_versions_for() {
        let (t1, h1) = sles_target("h1", "pkg-a = 1.0-1\n");
        let (t2, h2) = sles_target("h2", "");
        let mut group = HostsGroup::new(vec![t1, t2], false);

        let _ = perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            None,
            &mut Vec::new(),
        )
        .await;

        assert!(
            h2.commands()
                .contains(&downgrade_list_command(&["pkg-a".to_owned()])),
            "h2 was probed: {:?}",
            h2.commands()
        );
        assert!(
            !h2.commands().iter().any(|c| c.contains("--oldpackage")),
            "{:?}",
            h2.commands()
        );
        assert_eq!(
            downgrade_events(&h1),
            ["downgrade-sent:pkg-a", "downgrade:pkg-a"]
        );
        assert!(
            h2.file_contents(HISTORY_LOG).is_none(),
            "{:?}",
            downgrade_events(&h2)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_downgrade_row_names_only_the_packages_sent_to_that_host() {
        // h2 and h4 have no earlier pkg-b, so no command is sent for it there.
        let all = "pkg-a = 1.0-1\npkg-b = 1.0-1\npkg-c = 1.0-1\n";
        let partial = "pkg-a = 1.0-1\npkg-c = 1.0-1\n";
        let (t1, h1) = sles_target("h1", all);
        let (t2, h2) = sles_target("h2", partial);
        let (t3, h3) = slmicro_target("h3", all, 0);
        let (t4, h4) = slmicro_target("h4", partial, 0);
        let mut group = HostsGroup::new(vec![t1, t2, t3, t4], false);

        let _ = perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned(), "pkg-b".to_owned(), "pkg-c".to_owned()],
            None,
            &mut Vec::new(),
        )
        .await;

        let both = |list: &str| {
            [
                format!("downgrade-sent:{list}"),
                format!("downgrade:{list}"),
            ]
        };
        assert_eq!(downgrade_events(&h1), both("pkg-a pkg-b pkg-c"));
        assert_eq!(downgrade_events(&h2), both("pkg-a pkg-c"));
        assert_eq!(downgrade_events(&h3), both("pkg-a pkg-b pkg-c"));
        assert_eq!(downgrade_events(&h4), both("pkg-a pkg-c"));
    }

    #[tokio::test]
    async fn a_downgrade_cancelled_before_its_first_package_writes_no_row() {
        let (t, handle) = sles_target("h1", "pkg-a = 1.0-1\npkg-b = 1.0-1\n");
        let mut group = HostsGroup::new(vec![t], false);
        group.cancel_token().cancel();
        let packages = vec!["pkg-a".to_owned(), "pkg-b".to_owned()];

        let err = perform_downgrade(&mut group, &NoopRepo, &packages, None, &mut Vec::new())
            .await
            .expect_err("a cancelled downgrade reports an error");

        assert!(err.is_cancelled(), "{err:?}");
        assert!(
            handle
                .commands()
                .contains(&downgrade_list_command(&packages)),
            "the probe ran and answered versions: {:?}",
            handle.commands()
        );
        assert!(
            !handle.commands().iter().any(|c| c.contains("--oldpackage")),
            "{:?}",
            handle.commands()
        );
        assert!(
            handle.file_contents(HISTORY_LOG).is_none(),
            "{:?}",
            downgrade_events(&handle)
        );
    }

    /// The exact `list_command` the downgrade flow renders for `packages` on a
    /// SLES 15 host — the string [`MockConnection::with_response`] must match to
    /// script the **version probe specifically**.
    ///
    /// Built through the same registry and the same `quote_args` the flow uses,
    /// so the two cannot drift apart into a fixture that scripts nothing.
    fn downgrade_list_command(packages: &[String]) -> String {
        WorkflowRegistry::default()
            .action_commands(Role::Downgrade, "15", false)
            .expect("zypper has a downgrader")
            .render_list_command(
                &[("packages", quote_args(packages).as_str())]
                    .into_iter()
                    .collect(),
            )
            .expect("safe substitution never fails")
            .expect("the zypper downgrader carries a list command")
    }

    /// A SLES 15 target whose **version probe** answers `exit`, with the
    /// marker line the guarded template prints on stdout.
    ///
    /// That pairing is what the rendered probe produces when `zypper -n se`
    /// fails; `MockConnection` cannot run a shell, so it is pinned end-to-end
    /// in `actions::downgrade`'s `rendered_script` module and only replayed
    /// here, to test the flow's *routing*. Scripted per command rather than
    /// through `with_default`, so the failure is attributable to the probe.
    fn sles_target_with_probe_exit(
        hostname: &str,
        packages: &[String],
        exit: i16,
    ) -> (Target, MockConnection, String) {
        let list = downgrade_list_command(packages);
        let conn = MockConnection::new(hostname)
            .with_default(CommandLog::new("", "pkg-a = 1.0-1\n", "", 0, 0))
            .with_response(
                list.clone(),
                CommandLog::new(
                    list.clone(),
                    format!(
                        "mtui: could not determine what to downgrade: zypper -n se exited {exit}"
                    ),
                    "",
                    exit,
                    0,
                ),
            );
        let handle = conn.clone();
        let mut t = Target::with_connection(hostname, TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        (t, handle, list)
    }

    #[tokio::test]
    async fn perform_downgrade_probe_nonzero_exit_is_a_dead_probe() {
        // #451: the guarded template exits with the failed tool's own status,
        // so *any* non-zero status is a dead probe. The `-1` SSH sentinel the
        // two tests above use is only one of its values, so a predicate
        // narrowed to `c == -1` would still pass them.
        //
        // Per host, deliberately: aborting the whole group over h2's broken
        // zypper would strand every healthy peer half-applied — the opposite of
        // the update's own probe failure, where nothing had been applied yet.
        let packages = vec!["pkg-a".to_owned()];
        let (t1, h1) = sles_target("h1", "pkg-a = 1.0-1\n");
        let (t2, h2, list) = sles_target_with_probe_exit("h2", &packages, 7);
        let mut group = HostsGroup::new(vec![t1, t2], false);

        let res = perform_downgrade(&mut group, &NoopRepo, &packages, None, &mut Vec::new()).await;

        // Not vacuous: the scripted probe really is the command that ran.
        assert!(
            h2.commands().contains(&list),
            "the rendered version probe must have been dispatched: {:?}",
            h2.commands()
        );
        let err = res.expect_err("a probe that refused its status must fail the command");
        assert_eq!(err.reason, "package version probe failed");
        assert_eq!(err.host.as_deref(), Some("h2"));
        assert!(
            h1.commands()
                .iter()
                .any(|c| c.contains("--oldpackage") && c.contains("pkg-a") && c.contains("1.0-1")),
            "the healthy host must still roll back: {:?}",
            h1.commands()
        );
        assert!(
            !h2.commands().iter().any(|c| c.contains("--oldpackage")),
            "the dead-probe host must build no downgrade command: {:?}",
            h2.commands()
        );
    }

    #[tokio::test]
    async fn downgrade_verdict_withholds_done_when_a_probe_died() {
        // `downgrade_verdict` names a package only when the report carries a
        // `required` version; on a standalone downgrade there is none, so a
        // dead probe leaves the map empty and `done` would be logged over a
        // host nobody measured — while the command failed.
        let packages = vec!["pkg-a".to_owned()];
        let (t1, _h1) = sles_target("h1", "pkg-a = 1.0-1\n");
        let (t2, _h2, _list) = sles_target_with_probe_exit("h2", &packages, 7);
        let mut group = HostsGroup::new(vec![t1, t2], false);

        let (res, logs) = capture_logs(perform_downgrade(
            &mut group,
            &NoopRepo,
            &packages,
            None,
            &mut Vec::new(),
        ))
        .await;

        let err = res.expect_err("a dead probe still fails the command");
        assert_eq!(err.reason, "package version probe failed");
        // The capture layer renders a message unquoted, so this is `== "done"`;
        // `contains("\"done\"")` would match nothing and pass regardless.
        assert!(
            !logs.lines().any(|l| l == "done"),
            "the all-clear must be withheld while a host's state is unverified: {logs}"
        );
        let unverified = logs
            .lines()
            .find(|l| l.contains("unverified"))
            .unwrap_or_else(|| panic!("no warning about the unverified host: {logs}"));
        assert!(
            unverified.contains("h2"),
            "the warning must name the host whose state is unknown: {unverified}"
        );
        // The per-host ERROR says what happened to the host, not what the flow
        // did next: the operator needs to know this host still carries the
        // update, not that a step was omitted.
        let named = logs
            .lines()
            .find(|l| l.contains("was not downgraded"))
            .unwrap_or_else(|| panic!("the per-host error must say so plainly: {logs}"));
        assert!(
            named.contains("h2"),
            "the per-host error must name the host: {named}"
        );
    }

    #[tokio::test]
    async fn downgrade_verdict_names_packages_still_at_update_version() {
        // current >= required ⇒ named as not-downgraded, while the bookkeeping
        // still rotates before/after for it.
        let (mut t, _h) = sles_target("h1", "pkg-a 1.5-1\n");
        let mut pkg = mtui_types::package::Package::new("pkg-a");
        pkg.set_required(Some("1.5-1")).unwrap();
        pkg.set_after(Some("1.5-1")).unwrap();
        t.set_packages(vec![pkg]);
        let mut group = HostsGroup::new(vec![t], false);

        let hosts: BTreeSet<String> = group.names().into_iter().collect();
        let not_downgraded =
            downgrade_verdict(&mut group, &hosts, &BTreeSet::new(), &BTreeSet::new()).await;

        assert_eq!(
            not_downgraded.get("h1").map(Vec::as_slice),
            Some(&["pkg-a (at 1.5-1, update ships 1.5-1)".to_owned()][..])
        );
        let p = &group.get("h1").unwrap().packages()[0];
        assert_eq!(
            p.before().map(ToString::to_string).as_deref(),
            Some("1.5-1")
        );
        assert_eq!(p.after().map(ToString::to_string).as_deref(), Some("1.5-1"));
    }

    #[tokio::test]
    async fn downgrade_verdict_shows_a_hostile_version_clean_and_compares_it_as_read() {
        let (mut t, _h) = sles_target("h1", "pkg-a 1.5\u{1b}[2J-1\u{202e}\n");
        let mut pkg = mtui_types::package::Package::new("pkg-a");
        // As read the host's version is above this one; as shown it is below.
        pkg.set_required(Some("1.5.1\u{1b}]52;c;AAAA\u{7}-1\u{202e}"))
            .unwrap();
        t.set_packages(vec![pkg]);
        let mut group = HostsGroup::new(vec![t], false);

        let hosts: BTreeSet<String> = group.names().into_iter().collect();
        let (not_downgraded, logs) = capture_logs(downgrade_verdict(
            &mut group,
            &hosts,
            &BTreeSet::new(),
            &BTreeSet::new(),
        ))
        .await;

        let shown = "pkg-a (at 1.5-1, update ships 1.5.1-1)";
        assert_eq!(
            not_downgraded,
            BTreeMap::from([("h1".to_owned(), vec![shown.to_owned()])])
        );
        let named: Vec<&str> = logs.lines().filter(|l| l.starts_with("h1: ")).collect();
        assert_eq!(
            named,
            [format!(
                "h1: still at or above the update's shipped version after downgrade: {shown}"
            )]
        );
    }

    #[tokio::test]
    async fn downgrade_verdict_rotation_keeps_an_unchecked_slot_unchecked() {
        // #396: with no prior `update` the after slot was never checked, and
        // rotating it in as "checked, not installed" would make the export
        // claim the package was absent before a rollback nobody measured.
        let (mut t, _h) = sles_target("h1", "pkg-a 0.9-1\n");
        let mut pkg = mtui_types::package::Package::new("pkg-a");
        pkg.set_required(Some("1.5-1")).unwrap();
        assert_eq!(pkg.after_check(), &VersionCheck::NotChecked);
        t.set_packages(vec![pkg]);
        let mut group = HostsGroup::new(vec![t], false);

        let hosts: BTreeSet<String> = group.names().into_iter().collect();
        let _ = downgrade_verdict(&mut group, &hosts, &BTreeSet::new(), &BTreeSet::new()).await;

        let p = &group.get("h1").unwrap().packages()[0];
        assert_eq!(
            p.before_check(),
            &VersionCheck::NotChecked,
            "an unchecked after slot must not rotate in as an observation"
        );
        assert_eq!(p.after().map(ToString::to_string).as_deref(), Some("0.9-1"));
    }

    /// #437: a host the re-query never answers about for a package must
    /// rotate `current` into `after` as `NotChecked`, not the ambiguous
    /// "checked, not installed" that a plain-`Option` rotation would produce.
    #[tokio::test]
    async fn downgrade_verdict_rotation_keeps_an_unqueried_current_unchecked() {
        // Empty stdout: the mock rpm query never mentions "pkg-a" at all.
        let (mut t, _h) = sles_target("h1", "");
        let mut pkg = mtui_types::package::Package::new("pkg-a");
        pkg.set_required(Some("1.5-1")).unwrap();
        t.set_packages(vec![pkg]);
        let mut group = HostsGroup::new(vec![t], false);

        let hosts: BTreeSet<String> = group.names().into_iter().collect();
        let _ = downgrade_verdict(&mut group, &hosts, &BTreeSet::new(), &BTreeSet::new()).await;

        let p = &group.get("h1").unwrap().packages()[0];
        assert_eq!(
            p.after_check(),
            &VersionCheck::NotChecked,
            "an unqueried current must not rotate in as an observation"
        );
    }

    #[tokio::test]
    async fn downgrade_verdict_no_short_circuit_names_every_host() {
        // BOTH are named, not just the first — there is no short-circuit.
        let (mut t1, _h1) = sles_target("h1", "pkg-a 2.0-1\n");
        let mut p1 = mtui_types::package::Package::new("pkg-a");
        p1.set_required(Some("2.0-1")).unwrap();
        t1.set_packages(vec![p1]);
        let (mut t2, _h2) = sles_target("h2", "pkg-b 3.0-1\n");
        let mut p2 = mtui_types::package::Package::new("pkg-b");
        p2.set_required(Some("3.0-1")).unwrap();
        t2.set_packages(vec![p2]);
        let mut group = HostsGroup::new(vec![t1, t2], false);

        let hosts: BTreeSet<String> = group.names().into_iter().collect();
        let not_downgraded =
            downgrade_verdict(&mut group, &hosts, &BTreeSet::new(), &BTreeSet::new()).await;

        assert!(not_downgraded.contains_key("h1"), "{not_downgraded:?}");
        assert!(not_downgraded.contains_key("h2"), "{not_downgraded:?}");
    }

    #[tokio::test]
    async fn downgrade_verdict_done_when_below_required() {
        // 0.9-1 is below the required 1.5-1 ⇒ rolled back ⇒ not named ⇒ "done".
        let (mut t, _h) = sles_target("h1", "pkg-a 0.9-1\n");
        let mut pkg = mtui_types::package::Package::new("pkg-a");
        pkg.set_required(Some("1.5-1")).unwrap();
        pkg.set_after(Some("1.5-1")).unwrap();
        t.set_packages(vec![pkg]);
        let mut group = HostsGroup::new(vec![t], false);

        let hosts: BTreeSet<String> = group.names().into_iter().collect();
        let not_downgraded =
            downgrade_verdict(&mut group, &hosts, &BTreeSet::new(), &BTreeSet::new()).await;

        assert!(not_downgraded.is_empty(), "{not_downgraded:?}");
        let p = &group.get("h1").unwrap().packages()[0];
        assert_eq!(
            p.before().map(ToString::to_string).as_deref(),
            Some("1.5-1")
        );
        assert_eq!(p.after().map(ToString::to_string).as_deref(), Some("0.9-1"));
    }

    /// Builds an enabled transactional target carrying `product` and `addons`,
    /// on a mock returning `stdout`/`stderr` with `exit` for every command.
    ///
    /// The general form; the two fixtures below pin the default product.
    fn transactional_target_on(
        hostname: &str,
        product: SystemProduct,
        addons: BTreeSet<SystemProduct>,
        stdout: &str,
        stderr: &str,
        exit: i16,
    ) -> (Target, MockConnection) {
        // A changing boot id models a host that really rebooted. Without it
        // both probes read the same and the lifecycle correctly concludes the
        // host never went down — see `RebootFault::WentNowhere` for that.
        let conn = MockConnection::new(hostname)
            .with_default(CommandLog::new("", stdout, stderr, exit, 0))
            .with_changing_boot_id();
        let handle = conn.clone();
        let mut t = Target::with_connection(hostname, TargetState::Enabled, Box::new(conn));
        t.set_system(System::new(product, addons, false), true);
        (t, handle)
    }

    /// [`transactional_target_on`] for the default SL-Micro 6.0 x86_64 product.
    fn slmicro_target(hostname: &str, stdout: &str, exit: i16) -> (Target, MockConnection) {
        transactional_target_on(
            hostname,
            SystemProduct::new("SL-Micro", "6.0", "x86_64"),
            BTreeSet::new(),
            stdout,
            "",
            exit,
        )
    }

    /// A transactional SL-Micro target whose commands answer with `stderr`.
    ///
    /// The `("slmicro", true)` check reads the stdout/stderr markers *and* the
    /// exit code; this fixture exercises the marker half by answering exit `0`
    /// and leaving the failure signal entirely in `stderr` — the shape the exit
    /// code alone would miss.
    fn slmicro_target_with_stderr(hostname: &str, stderr: &str) -> (Target, MockConnection) {
        transactional_target_on(
            hostname,
            SystemProduct::new("SL-Micro", "6.0", "x86_64"),
            BTreeSet::new(),
            "",
            stderr,
            0,
        )
    }

    /// Which of the three reboot failure modes a fixture should exhibit.
    #[derive(Debug, Clone, Copy)]
    enum RebootFault {
        /// Went away and never came back. Unreachable.
        Unreachable,
        /// Answers afterwards with the same boot id: it never went down.
        WentNowhere,
        /// The dispatch itself failed, leaving the session live so the
        /// following reconnect succeeds trivially.
        Undispatched,
    }

    /// A transactional SL-Micro target whose reboot fails in one of the three
    /// distinguishable ways, wired so a rollback *would* render if one ran.
    ///
    /// The stdout matters: a mock answering `""` makes the version probe yield
    /// nothing, so `combined` stays empty, **no downgrade command is ever
    /// built**, and any "assert no `--oldpackage`" becomes a test that cannot
    /// fail. A parseable `pkg = version` line is what makes those real.
    fn slmicro_reboot_failure(hostname: &str, how: RebootFault) -> (Target, MockConnection) {
        let conn = MockConnection::new(hostname).with_default(CommandLog::new(
            "",
            "pkg-a = 1.0-1\n",
            "",
            0,
            0,
        ));
        let conn = match how {
            RebootFault::Unreachable => conn.with_changing_boot_id().failing_reconnect(),
            RebootFault::WentNowhere => conn,
            RebootFault::Undispatched => conn.with_changing_boot_id().failing_fire_and_forget(),
        };
        let handle = conn.clone();
        let mut t = Target::with_connection(hostname, TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SL-Micro", "6.0", "x86_64"),
                BTreeSet::new(),
                true,
            ),
            true,
        );
        (t, handle)
    }

    /// Like [`slmicro_target`] but its reconnect after a reboot always fails,
    /// modelling a transactional host that never comes back.
    fn slmicro_target_failing_reconnect(hostname: &str) -> (Target, MockConnection) {
        slmicro_reboot_failure(hostname, RebootFault::Unreachable)
    }

    #[tokio::test]
    async fn perform_install_reports_a_transactional_host_that_never_reconnects() {
        // The install succeeds but the post-reboot reconnect never comes back:
        // mtui must not report success on a host it lost.
        let (t, _handle) = slmicro_target_failing_reconnect("h1");
        let mut group = HostsGroup::new(vec![t], false);

        let err = perform_install(&mut group, &["pkg-a".to_owned()], &mut Vec::new())
            .await
            .expect_err("a lost transactional host must not report success");
        assert_eq!(err.host.as_deref(), Some("h1"));
        assert!(
            err.reason.contains("did not come back after the reboot"),
            "reason: {}",
            err.reason
        );
        // Not the reachable causes: they route the rollback differently.
        assert!(
            !err.reason.contains("never rebooted") && !err.reason.contains("never received"),
            "reason: {}",
            err.reason
        );
        assert_eq!(group.get("h1").unwrap().leftovers().installed, ["pkg-a"]);
    }

    #[tokio::test]
    async fn perform_uninstall_reports_a_transactional_host_that_never_reconnects() {
        let (mut t, _handle) = slmicro_target_failing_reconnect("h1");
        t.note_installed(&["pkg-a".to_owned()]);
        let mut group = HostsGroup::new(vec![t], false);

        let err = perform_uninstall(&mut group, &["pkg-a".to_owned()], &mut Vec::new())
            .await
            .expect_err("a lost transactional host must not report success");
        assert_eq!(err.host.as_deref(), Some("h1"));
        assert!(
            err.reason.contains("did not come back after the reboot"),
            "reason: {}",
            err.reason
        );
        // Not the reachable causes: they route the rollback differently.
        assert!(
            !err.reason.contains("never rebooted") && !err.reason.contains("never received"),
            "reason: {}",
            err.reason
        );
        // The uninstall may not have landed, so the install stays recorded.
        assert_eq!(group.get("h1").unwrap().leftovers().installed, ["pkg-a"]);
    }

    #[tokio::test]
    async fn perform_prepare_fails_when_a_transactional_host_does_not_come_back() {
        let (t, _handle) = slmicro_target_failing_reconnect("h1");
        let mut group = HostsGroup::new(vec![t], false);

        let err = perform_prepare(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            false,
            false,
            false,
            &mut Vec::new(),
        )
        .await
        .expect_err("a lost transactional host must not report success");
        assert!(
            err.reason.contains("did not come back after the reboot"),
            "reason: {}",
            err.reason
        );
        // Not the reachable causes: they route the rollback differently.
        assert!(
            !err.reason.contains("never rebooted") && !err.reason.contains("never received"),
            "reason: {}",
            err.reason
        );
        assert_eq!(err.host.as_deref(), Some("h1"));
    }

    #[tokio::test]
    async fn perform_downgrade_fails_when_a_transactional_host_does_not_come_back() {
        let (t, _handle) = slmicro_target_failing_reconnect("h1");
        let mut group = HostsGroup::new(vec![t], false);

        let err = perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            None,
            &mut Vec::new(),
        )
        .await
        .expect_err("a lost transactional host must not report success");
        assert!(
            err.reason.contains("did not come back after the reboot"),
            "reason: {}",
            err.reason
        );
        // Not the reachable causes: they route the rollback differently.
        assert!(
            !err.reason.contains("never rebooted") && !err.reason.contains("never received"),
            "reason: {}",
            err.reason
        );
        assert_eq!(err.host.as_deref(), Some("h1"));
    }

    #[tokio::test]
    async fn update_reports_a_host_that_never_came_back_and_skips_the_rollback() {
        // A successful patch followed by a dead reconnect must NOT trigger the
        // rollback: the host is unreachable, so a downgrade cannot run on it.
        let (t, handle) = slmicro_target_failing_reconnect("h1");
        let mut group = HostsGroup::new(vec![t], false);
        let mut report = crate::reports::SlReport::new(Config::default());
        seed_rrid_and_package(&mut report);

        let res = report
            .perform_update(
                &mut group,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut Vec::new(),
            )
            .await;
        let err = res.expect_err("a lost transactional host must not report success");
        assert!(
            err.reason.contains("did not come back after the reboot"),
            "reason: {}",
            err.reason
        );
        // Not the reachable causes: they route the rollback differently.
        assert!(
            !err.reason.contains("never rebooted") && !err.reason.contains("never received"),
            "reason: {}",
            err.reason
        );

        // The fixture answers the version probe with a parseable line, so a
        // rollback that *did* run would render `--oldpackage`; without that
        // this assertion would pass however the failure was routed.
        assert!(
            !handle.commands().iter().any(|c| c.contains("--oldpackage")),
            "a dead host must not trigger a rollback downgrade: {:?}",
            handle.commands()
        );
    }

    /// An SL Micro target whose *update command* records `Target::run`'s
    /// never-ran sentinel (`-1`) — a timeout, a mid-command connection loss, or
    /// an unconnected target.
    ///
    /// The `-1` is scripted onto the update command alone: scripting it via
    /// `with_default` would put it on the probes too, a state no run produces.
    fn slmicro_target_with_lost_update(hostname: &str) -> (Target, MockConnection) {
        let patch = WorkflowRegistry::default()
            .action_commands(Role::Update, "slmicro", true)
            .expect("slmicro has an updater")
            .render_command(
                &[
                    ("repa", repa_for("42", "7").as_str()),
                    ("packages", quote_args(&["pkg-a".to_owned()]).as_str()),
                ]
                .into_iter()
                .collect(),
            )
            .expect("safe substitution never fails");
        let lost = MockConnection::new(hostname)
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_response(patch.clone(), CommandLog::new(&patch, "", "", -1, 0))
            .with_changing_boot_id();
        let handle = lost.clone();
        let mut t = Target::with_connection(hostname, TargetState::Enabled, Box::new(lost));
        t.set_system(
            System::new(
                SystemProduct::new("SL-Micro", "6.0", "x86_64"),
                BTreeSet::new(),
                true,
            ),
            true,
        );
        (t, handle)
    }

    #[tokio::test]
    async fn update_timeout_does_not_roll_back_healthy_hosts() {
        // `-1` means "the flow could not talk to this host", not "the patch
        // went wrong". Routing it into the rollback would revert
        // every host that patched cleanly (h2) on behalf of one the downgrade
        // cannot reach anyway (h1).
        let (t1, lost_handle) = slmicro_target_with_lost_update("h1");
        let (t2, healthy) = slmicro_target("h2", "pkg-a = 1.0-1\n", 0);
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let mut report = crate::reports::SlReport::new(Config::default());
        seed_rrid_and_package(&mut report);

        let err = report
            .perform_update(
                &mut group,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut Vec::new(),
            )
            .await
            .expect_err("a host whose patch never ran must not report success");
        assert!(
            err.reason.contains("timed out or failed to run"),
            "reason: {}",
            err.reason
        );

        // The fixture only means anything if h1's patch really did time out.
        assert_eq!(
            group.get("h1").and_then(mtui_hosts::Target::lastexit),
            Some(-1),
            "h1's patch must have recorded the never-ran sentinel"
        );
        assert!(
            !healthy
                .commands()
                .iter()
                .any(|c| c.contains("--oldpackage")),
            "a healthy host must not be rolled back for a host that was lost: {:?}",
            healthy.commands()
        );
        assert!(
            !lost_handle
                .commands()
                .iter()
                .any(|c| c.contains("--oldpackage")),
            "the lost host cannot be rolled back either: {:?}",
            lost_handle.commands()
        );

        // The variant itself, which the rollback wrapper above collapses to a
        // bare `UpdateError`: without this `NotRun` could be swapped for any
        // other non-rolling variant with the suite still green.
        let (t, _) = slmicro_target_with_lost_update("h1");
        let mut group = HostsGroup::new(vec![t], false);
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await;
        let Err(UpdateFailure::NotRun(e)) = res else {
            panic!("a host whose command never ran returns Err(NotRun): {res:?}");
        };
        assert_eq!(e.reason, "update command timed out or failed to run");
        assert!(!e.probe_failed, "a lost host is not a probe failure: {e:?}");
    }

    #[tokio::test]
    async fn update_rolls_back_when_the_host_never_went_down() {
        // The inverse of the test above, and the reason the cause is carried
        // rather than flattened: this host is *reachable*, serving the old
        // packages from a snapshot that never activated while the group moved
        // on — the split-brain the rollback exists to undo.
        let (t, handle) = slmicro_reboot_failure("h1", RebootFault::WentNowhere);
        let mut group = HostsGroup::new(vec![t], false);
        let mut report = crate::reports::SlReport::new(Config::default());
        seed_rrid_and_package(&mut report);

        let err = report
            .perform_update(
                &mut group,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut Vec::new(),
            )
            .await
            .expect_err("a host that never rebooted must not report success");
        assert!(
            err.reason.contains("never rebooted"),
            "reason: {}",
            err.reason
        );
        // NOT the unreachable case, which skips the rollback: asserting the
        // positive alone would pass on either routing.
        assert!(
            !err.reason.contains("did not come back"),
            "reason: {}",
            err.reason
        );
        assert!(
            handle.commands().iter().any(|c| c.contains("--oldpackage")),
            "a reachable host on an inactive snapshot must be rolled back: {:?}",
            handle.commands()
        );
    }

    #[tokio::test]
    async fn update_skips_the_rollback_when_any_failed_host_is_unreachable() {
        // Mixed causes: h1 is gone, h2 is up but never rebooted. A rollback
        // could not repair h1, would leave h2 needing manual work anyway, and
        // would revert every healthy patched host. `all`, not `any` — and
        // both hosts are still named.
        let (t1, h1) = slmicro_reboot_failure("h1", RebootFault::Unreachable);
        let (t2, h2) = slmicro_reboot_failure("h2", RebootFault::WentNowhere);
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let mut report = crate::reports::SlReport::new(Config::default());
        seed_rrid_and_package(&mut report);

        let err = report
            .perform_update(
                &mut group,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut Vec::new(),
            )
            .await
            .expect_err("two failed reboots must not report success");
        assert!(err.reason.contains("h1"), "reason: {}", err.reason);
        assert!(err.reason.contains("h2"), "reason: {}", err.reason);
        for (name, handle) in [("h1", &h1), ("h2", &h2)] {
            assert!(
                !handle.commands().iter().any(|c| c.contains("--oldpackage")),
                "{name} must not be rolled back when a peer is unreachable: {:?}",
                handle.commands()
            );
        }
    }

    #[tokio::test]
    async fn update_rolls_back_when_the_reboot_was_never_dispatched() {
        // The subtlest of the three: the dispatch fails, which leaves the SSH
        // session live, so the reconnect that follows returns Ok immediately.
        // Before the dispatch result was captured this read as a clean reboot.
        let (t, handle) = slmicro_reboot_failure("h1", RebootFault::Undispatched);
        let mut group = HostsGroup::new(vec![t], false);
        let mut report = crate::reports::SlReport::new(Config::default());
        seed_rrid_and_package(&mut report);

        let err = report
            .perform_update(
                &mut group,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut Vec::new(),
            )
            .await
            .expect_err("an undispatched reboot must not report success");
        assert!(
            err.reason.contains("never received the reboot"),
            "reason: {}",
            err.reason
        );
        assert!(
            handle.commands().iter().any(|c| c.contains("--oldpackage")),
            "a host that never got the reboot is still up and must be rolled back: {:?}",
            handle.commands()
        );
    }

    #[tokio::test]
    async fn perform_update_transactional_host_reboots_on_success() {
        let (t, handle) = slmicro_target("h1", "", 0);
        let mut group = HostsGroup::new(vec![t], false);
        let report = report_with_rrid();
        let packages = report.get_package_list();

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await;
        assert!(res.is_ok(), "successful update returns Ok: {res:?}");

        // The reboot is fire-and-forget, recorded separately from the run log.
        let fired = handle.fired_commands();
        assert!(
            fired.iter().any(|c| c.contains("systemctl reboot")),
            "expected transactional reboot after a successful update: {fired:?}"
        );
    }

    #[tokio::test]
    async fn a_degraded_update_returns_ok_but_names_every_degradation() {
        // #525's review case, end to end: the patch applies and passes its
        // check, but *both* the `--newpackage` prepare and the test-repo
        // cleanup fail. `perform_update` still returns `Ok` — so the only
        // thing standing between the caller and "it all worked" is that both
        // degradations are in `diagnostics`.
        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_response(
                "LC_ALL=C transactional-update --continue -n pkg in -l  pkg-a",
                CommandLog::new("", "", "zypper: dependency problem", 1, 0),
            )
            .with_response(
                MICRO_REPO_REMOVAL,
                CommandLog::new("", "", "repo removal failed", 1, 0),
            )
            .with_changing_boot_id();
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SL-Micro", "6.0", "x86_64"),
                BTreeSet::new(),
                true,
            ),
            true,
        );
        let mut group = HostsGroup::new(vec![t], false);
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let mut diagnostics = Vec::new();

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default()
                .noprepare()
                .newpackage()
                .allow_removal(),
            &mut diagnostics,
        )
        .await;

        assert!(res.is_ok(), "the patch itself stands: {res:?}");
        // Degradation-flagged only: a caller summarising the run has to tell
        // these from the check's own recognised sections (#534 review).
        let texts: Vec<&str> = diagnostics
            .iter()
            .filter(|d| d.degradation)
            .map(|d| d.text.as_str())
            .collect();
        assert!(
            texts
                .iter()
                .any(|t| t.contains("newpackage prepare after update failed")),
            "no newpackage diagnostic: {texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|t| t.contains("failed to remove the test update repo")
                    && t.contains("h1")
                    && t.contains("set_repo --remove")),
            "no repo-cleanup diagnostic: {texts:?}"
        );
    }

    #[tokio::test]
    async fn perform_update_pushes_a_diagnostic_when_the_newpackage_prepare_fails() {
        // #543's second site: the update stands but the newpackage step did
        // not happen. `noprepare` skips the initial embedded prepare so the
        // only prepare command dispatched is the `--newpackage` one, scripted
        // to fail; the patch/reboot commands still use the default success
        // response.
        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_response(
                "LC_ALL=C transactional-update --continue -n pkg in -l  pkg-a",
                CommandLog::new("", "", "zypper: dependency problem", 1, 0),
            )
            .with_changing_boot_id();
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SL-Micro", "6.0", "x86_64"),
                BTreeSet::new(),
                true,
            ),
            true,
        );
        let mut group = HostsGroup::new(vec![t], false);
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let mut diagnostics = Vec::new();

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default()
                .noprepare()
                .newpackage()
                .allow_removal(),
            &mut diagnostics,
        )
        .await;

        assert!(res.is_ok(), "the update itself must still stand: {res:?}");
        let texts: Vec<&str> = diagnostics.iter().map(|d| d.text.as_str()).collect();
        assert!(
            texts
                .iter()
                .any(|t| t.contains("newpackage prepare after update failed")),
            "{texts:?}"
        );
    }

    #[tokio::test]
    async fn perform_update_fails_a_transactional_host_whose_stack_is_locked() {
        // End-to-end proof that the transactional check is reached: without
        // one, the check lookup hits its `else { continue }` and `update`
        // reports success however the patch went. The marker is scripted onto
        // the **patch command specifically** because `perform_update` runs
        // other commands first (the repo add's trailing `… -n ref`), so a
        // `with_default` marker keeps the test green even with the patch
        // fan-out deleted — the check then reads the refresh's snapshot.
        let report = transactional_report();
        let packages = report.get_package_list();
        let patch = slmicro_patch_command();
        for (product, version) in TRANSACTIONAL_PRODUCTS {
            let conn = MockConnection::new("h1")
                .with_default(CommandLog::new("", "all good", "", 0, 0))
                .with_response(
                    patch.clone(),
                    CommandLog::new(&patch, "", "System management is locked", 0, 0),
                )
                .with_changing_boot_id();
            let handle = conn.clone();
            let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
            t.set_system(
                System::new(
                    SystemProduct::new(product, version, "x86_64"),
                    BTreeSet::new(),
                    false,
                ),
                true,
            );
            let mut group = HostsGroup::new(vec![t], false);

            let res = perform_update(
                &mut group,
                &report,
                &packages,
                "42",
                "7",
                None,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut Vec::new(),
            )
            .await;

            let Err(UpdateFailure::Check(e, _)) = res else {
                panic!("{product}: a locked update stack must fail the update: {res:?}");
            };
            assert_eq!(e.reason, "update stack locked", "{product}");
            assert_eq!(e.host.as_deref(), Some("h1"), "{product}");

            // The verdict must come from the patch, so the patch must have run.
            let cmds = handle.commands();
            assert!(
                cmds.contains(&patch),
                "{product}: the patch command must have been dispatched: {cmds:?}"
            );

            // The check failure must suppress the reboot: activating the new
            // snapshot would hide the failed patch behind a healthy-looking boot.
            assert!(
                !rebooted(&handle),
                "{product}: a host whose update check failed must not be rebooted: {:?}",
                handle.fired_commands()
            );
        }
    }

    // --- every transactional product: SL Micro and SLES 16 ------------------

    /// The products whose read-only root SL Micro's entries drive;
    /// [`transactional_report`] carries a test update repository for each.
    const TRANSACTIONAL_PRODUCTS: [(&str, &str); 2] = [("SL-Micro", "6.0"), ("SLES", "16.1")];

    /// [`transactional_target_on`] for `product` x86_64 with no addons,
    /// answering `stdout` with exit `0`.
    fn transactional_target(
        hostname: &str,
        (product, version): (&str, &str),
        stdout: &str,
    ) -> (Target, MockConnection) {
        transactional_target_on(
            hostname,
            SystemProduct::new(product, version, "x86_64"),
            BTreeSet::new(),
            stdout,
            "",
            0,
        )
    }

    /// A SLES 16.1 x86_64 host with a read-write root.
    fn sles16_read_write_target(hostname: &str) -> (Target, MockConnection) {
        let (mut t, handle) = transactional_target(hostname, ("SLES", "16.1"), "");
        let system = t.system().clone();
        t.set_system(system, false);
        (t, handle)
    }

    /// `handle`'s commands without the boot-id reads that verify a reboot.
    fn commands_but_boot_probes(handle: &MockConnection) -> Vec<String> {
        handle
            .commands()
            .into_iter()
            .filter(|c| c != "cat /proc/sys/kernel/random/boot_id")
            .collect()
    }

    /// [`report_with_rrid`], which carries SL Micro 6.0's test update
    /// repository, plus one for SLES 16.1 x86_64.
    fn transactional_report() -> SlReport {
        let mut report = report_with_rrid();
        report.base_mut().update_repos.insert(
            SystemProduct::new("SLES", "16.1", "x86_64"),
            "https://example/sles16-x86_64".to_owned(),
        );
        report
    }

    #[tokio::test]
    async fn perform_prepare_drives_a_transactional_host_through_transactional_update() {
        for product in TRANSACTIONAL_PRODUCTS {
            let (t, handle) = transactional_target("h1", product, "");
            let mut group = HostsGroup::new(vec![t], false);

            // `NoopRepo` runs no refresh: this pins the package command alone.
            perform_prepare(
                &mut group,
                &NoopRepo,
                &["pkg-a".to_owned()],
                false,
                false,
                false,
                &mut Vec::new(),
            )
            .await
            .unwrap_or_else(|e| panic!("{product:?} has a preparer: {e}"));

            assert_eq!(
                commands_but_boot_probes(&handle),
                vec!["LC_ALL=C transactional-update --continue -n pkg in -l  pkg-a"],
                "{product:?}"
            );
            assert!(
                rebooted(&handle),
                "{product:?}: the snapshot must be activated"
            );
        }
    }

    #[tokio::test]
    async fn perform_update_drives_a_transactional_host_through_transactional_update() {
        // A bare `update`: the repo add and its refresh, the prepare step, the
        // patch, a reboot after each snapshot, and the repo removal.
        for product in TRANSACTIONAL_PRODUCTS {
            let (t, handle) = transactional_target("h1", product, "");
            let mut group = HostsGroup::new(vec![t], false);
            let report = transactional_report();
            let packages = report.get_package_list();
            let repo = report
                .base()
                .update_repos
                .get(&SystemProduct::new(product.0, product.1, "x86_64"))
                .expect("a repository for the product")
                .clone();

            let res = perform_update(
                &mut group,
                &report,
                &packages,
                "42",
                "7",
                None,
                UpdateOptions::default().allow_removal(),
                &mut Vec::new(),
            )
            .await;
            assert!(res.is_ok(), "{product:?}: {res:?}");

            let cmds = handle.commands();
            assert!(
                cmds.iter()
                    .any(|c| c.starts_with("zypper -n ar -cfGkn ") && c.contains(&repo)),
                "{product:?}: the repo add: {cmds:?}"
            );
            assert!(
                cmds.iter().any(|c| c
                    == "transactional-update --non-interactive run \
                        zypper --gpg-auto-import-keys -n ref"),
                "{product:?}: the refresh runs inside a snapshot: {cmds:?}"
            );
            assert!(
                cmds.iter()
                    .any(|c| c == "LC_ALL=C transactional-update --continue -n pkg in -l  pkg-a"),
                "{product:?}: the prepare step: {cmds:?}"
            );
            let patch = slmicro_patch_command();
            assert!(
                patch.contains("transactional-update --continue -n pkg in -l -y -t patch"),
                "{patch}"
            );
            assert!(cmds.contains(&patch), "{product:?}: the patch: {cmds:?}");
            assert!(
                cmds.contains(&format!("zypper -n rr {repo}")),
                "{product:?}: the repo removal: {cmds:?}"
            );
            let fired = handle.fired_commands();
            assert_eq!(
                fired
                    .iter()
                    .filter(|c| c.contains("systemctl reboot"))
                    .count(),
                2,
                "{product:?}: one reboot per staged snapshot: {fired:?}"
            );
        }
    }

    #[tokio::test]
    async fn perform_install_and_uninstall_drive_a_transactional_host_through_transactional_update()
    {
        for product in TRANSACTIONAL_PRODUCTS {
            let (t, handle) = transactional_target("h1", product, "");
            let mut group = HostsGroup::new(vec![t], false);
            perform_install(&mut group, &["pkg-a".to_owned()], &mut Vec::new())
                .await
                .unwrap_or_else(|e| panic!("{product:?} has an installer: {e}"));
            assert_eq!(
                commands_but_boot_probes(&handle),
                vec!["LC_ALL=C transactional-update -n pkg install pkg-a"],
                "{product:?}"
            );
            assert!(
                rebooted(&handle),
                "{product:?}: the snapshot must be activated"
            );

            let (t, handle) = transactional_target("h1", product, "");
            let mut group = HostsGroup::new(vec![t], false);
            perform_uninstall(&mut group, &["pkg-a".to_owned()], &mut Vec::new())
                .await
                .unwrap_or_else(|e| panic!("{product:?} has an uninstaller: {e}"));
            assert_eq!(
                commands_but_boot_probes(&handle),
                vec!["LC_ALL=C transactional-update -n pkg remove pkg-a"],
                "{product:?}"
            );
            assert!(
                rebooted(&handle),
                "{product:?}: the snapshot must be activated"
            );
        }
    }

    const TRANSACTIONAL_REFRESH: &str = "transactional-update --non-interactive run zypper \
                                         --gpg-auto-import-keys -n ref";

    #[tokio::test]
    async fn a_transactional_operation_refreshes_from_the_booted_snapshot_and_chains_on_it() {
        for op in ["prepare", "update", "downgrade"] {
            let (t, handle) = slmicro_target("h1", "pkg-a = 1.0-1\n", 0);
            let mut group = HostsGroup::new(vec![t], false);
            let report = report_with_rrid();
            let packages = report.get_package_list();
            let mut diagnostics = Vec::new();
            let res = match op {
                "prepare" => {
                    perform_prepare(
                        &mut group,
                        &report,
                        &packages,
                        false,
                        false,
                        false,
                        &mut diagnostics,
                    )
                    .await
                }
                "update" => perform_update(
                    &mut group,
                    &report,
                    &packages,
                    "42",
                    "7",
                    None,
                    UpdateOptions::default().allow_removal(),
                    &mut diagnostics,
                )
                .await
                .map_err(|e| e.error().clone()),
                _ => {
                    perform_downgrade(&mut group, &report, &packages, None, &mut diagnostics).await
                }
            };
            assert!(res.is_ok(), "{op}: {res:?}");

            // A boot-id probe brackets every reboot, so it splits the log into
            // the stretches that share one snapshot chain.
            let mut refreshed = false;
            let mut staged = false;
            let mut pkg_commands = 0;
            for c in handle.commands() {
                if c == "cat /proc/sys/kernel/random/boot_id" {
                    refreshed = false;
                    staged = false;
                } else if c == TRANSACTIONAL_REFRESH {
                    assert!(
                        !staged,
                        "{op}: a refresh between a package command and its reboot"
                    );
                    refreshed = true;
                } else if c.contains(" pkg ") {
                    assert!(
                        refreshed && c.contains("transactional-update --continue -n pkg "),
                        "{op}: {c}"
                    );
                    staged = true;
                    pkg_commands += 1;
                } else {
                    assert!(!c.contains("transactional-update"), "{op}: {c}");
                }
            }
            assert!(pkg_commands > 0, "{op}: {:?}", handle.commands());
        }
    }

    /// A target whose refresh answers exit `1` from its `nth` run on, every
    /// other command passing with `stdout`; SL Micro 6.0 when `transactional`,
    /// SLES 15.5 otherwise.
    fn refresh_failing_target(
        hostname: &str,
        transactional: bool,
        stdout: &str,
        nth: usize,
    ) -> (Target, MockConnection) {
        let refresh = if transactional {
            TRANSACTIONAL_REFRESH
        } else {
            "zypper -n ref"
        };
        let conn = MockConnection::new(hostname)
            .with_default(CommandLog::new("", stdout, "", 0, 0))
            .with_response_from(
                refresh,
                nth,
                CommandLog::new(refresh, "", "repo refresh failed", 1, 0),
            )
            .with_changing_boot_id();
        let handle = conn.clone();
        let mut t = Target::with_connection(hostname, TargetState::Enabled, Box::new(conn));
        let product = if transactional {
            SystemProduct::new("SL-Micro", "6.0", "x86_64")
        } else {
            SystemProduct::new("SLES", "15.5", "x86_64")
        };
        t.set_system(System::new(product, BTreeSet::new(), false), transactional);
        (t, handle)
    }

    fn ran_a_package_command(handle: &MockConnection) -> bool {
        handle.commands().iter().any(|c| c.contains(" pkg "))
    }

    #[tokio::test]
    async fn a_transactional_host_whose_refresh_failed_is_not_patched() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t1, h1) = refresh_failing_target("h1", true, "", 1);
        let (t2, h2) = refresh_failing_target("h2", false, "", 1);
        let mut group = HostsGroup::new(vec![t1, t2], false);

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await;

        let Err(UpdateFailure::RepoAdd(e)) = res else {
            panic!("h1 is excluded: {res:?}");
        };
        assert_eq!(e.host.as_deref(), Some("h1"), "{e:?}");
        assert!(e.reason.contains("refreshing repos failed"), "{e:?}");
        assert!(!ran_a_package_command(&h1), "{:?}", h1.commands());
        assert_eq!(
            resets(&h1),
            1,
            "the undo's refresh failed too: {:?}",
            h1.commands()
        );
        let events = h1.events();
        let at = |event: &MockEvent| events.iter().position(|e| e == event);
        let reset = at(&MockEvent::Command(TRANSACTIONAL_ROLLBACK.to_owned()));
        let unlock = at(&MockEvent::Sftp(MockSftpOp::Remove(
            TARGET_LOCK_PATH.into(),
        )));
        assert!(
            reset.is_some() && reset < unlock,
            "the reset runs under the host's lock: {events:?}"
        );
        assert!(!rebooted(&h1), "{:?}", h1.fired_commands());
        assert!(
            h2.commands().contains(&zypper_patch_command(&packages)),
            "a read-write host still patches on stale metadata: {:?}",
            h2.commands()
        );
        assert!(
            !h2.commands()
                .iter()
                .any(|c| c.contains("transactional-update")),
            "{:?}",
            h2.commands()
        );
    }

    #[tokio::test]
    async fn an_excluded_host_whose_undo_refreshed_gets_no_reset() {
        // The undo's refresh made a snapshot off the booted one the default.
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_response(
                TRANSACTIONAL_REFRESH,
                CommandLog::new(TRANSACTIONAL_REFRESH, "", "failed", 1, 0),
            )
            .with_response_from(
                TRANSACTIONAL_REFRESH,
                2,
                CommandLog::new(TRANSACTIONAL_REFRESH, "", "", 0, 0),
            )
            .with_changing_boot_id();
        let h1 = conn.clone();
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SL-Micro", "6.0", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            true,
        );
        let mut group = HostsGroup::new(vec![t], false);

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await;

        let Err(UpdateFailure::RepoAdd(e)) = res else {
            panic!("h1 is excluded: {res:?}");
        };
        assert_eq!(
            e.reason,
            "refreshing repos failed: transactional-update --non-interactive run zypper \
             --gpg-auto-import-keys -n ref"
        );
        assert_eq!(resets(&h1), 0, "{:?}", h1.commands());
    }

    #[tokio::test]
    async fn an_excluded_host_whose_undo_failed_says_what_its_reset_did() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        for (reset, says) in [
            (
                CommandLog::new(TRANSACTIONAL_ROLLBACK, "", "", 0, 0),
                "): staged snapshot dropped",
            ),
            (already_default(), "): nothing was staged"),
            (
                CommandLog::new(TRANSACTIONAL_ROLLBACK, "", "tukit: lock held", 1, 0),
                "), and `transactional-update -n rollback` failed: a staged snapshot could \
                 remain, and a reboot could activate it",
            ),
        ] {
            let (t, h1) = repo_failing_target("h1", TRANSACTIONAL_REFRESH, 1, reset);
            let mut group = HostsGroup::new(vec![t], false);
            let mut diagnostics = Vec::new();

            let res = perform_update(
                &mut group,
                &report,
                &packages,
                "42",
                "7",
                None,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut diagnostics,
            )
            .await;

            let Err(UpdateFailure::RepoAdd(e)) = res else {
                panic!("h1 is excluded: {res:?}");
            };
            assert!(
                e.reason
                    .contains("; undoing the add failed too (refreshing repos failed: ")
                    && e.reason.ends_with(says),
                "{says}: {e:?}"
            );
            assert!(
                degradations(&diagnostics).iter().any(|t| t.ends_with(says)),
                "{says}: {diagnostics:?}"
            );
            assert_eq!(resets(&h1), 1, "{:?}", h1.commands());
            assert!(!rebooted(&h1), "{:?}", h1.fired_commands());
        }
    }

    #[tokio::test]
    async fn a_transactional_host_whose_refresh_failed_is_not_downgraded() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t1, h1) = refresh_failing_target("h1", true, "pkg-a = 1.0-1\n", 1);
        let (t2, h2) = refresh_failing_target("h2", false, "pkg-a = 1.0-1\n", 1);
        let mut group = HostsGroup::new(vec![t1, t2], false);

        let err = perform_downgrade(&mut group, &report, &packages, None, &mut Vec::new())
            .await
            .expect_err("h1 was not downgraded");

        assert!(
            err.reason.starts_with(
                "refreshing repos failed: transactional-update --non-interactive run \
                 zypper --gpg-auto-import-keys -n ref; no downgrade was run: staged snapshot dropped"
            ),
            "{err:?}"
        );
        assert_eq!(err.host.as_deref(), Some("h1"), "{err:?}");
        assert_eq!(err.completed(), ["h2"], "{err:?}");
        assert!(!ran_a_package_command(&h1), "{:?}", h1.commands());
        assert_eq!(resets(&h1), 1, "{:?}", h1.commands());
        assert!(!rebooted(&h1), "{:?}", h1.fired_commands());
        assert!(
            h2.commands().iter().any(|c| c.contains("--oldpackage")),
            "a read-write host still downgrades: {:?}",
            h2.commands()
        );
        assert!(
            !h2.commands()
                .iter()
                .any(|c| c.contains("transactional-update")),
            "{:?}",
            h2.commands()
        );
    }

    #[tokio::test]
    async fn a_downgrade_tells_a_dropped_staged_snapshot_from_none_and_from_a_failed_reset() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        for (reset, says) in [
            (
                CommandLog::new(
                    TRANSACTIONAL_ROLLBACK,
                    "Rollback to snapshot 7...",
                    "",
                    0,
                    0,
                ),
                "no downgrade was run: staged snapshot dropped",
            ),
            (
                already_default(),
                "no downgrade was run: nothing was staged",
            ),
            (
                CommandLog::new(TRANSACTIONAL_ROLLBACK, "", "tukit: lock held", 1, 0),
                "a staged snapshot could remain, and a reboot could activate it",
            ),
        ] {
            let (t, h1) = repo_failing_target("h1", TRANSACTIONAL_REFRESH, 1, reset);
            let mut group = HostsGroup::new(vec![t], false);

            let err = perform_downgrade(&mut group, &report, &packages, None, &mut Vec::new())
                .await
                .expect_err("h1 was not downgraded");

            assert_eq!(err.host.as_deref(), Some("h1"), "{err:?}");
            assert!(err.reason.ends_with(says), "{says}: {err:?}");
            assert_eq!(resets(&h1), 1, "{:?}", h1.commands());
            assert!(!ran_a_package_command(&h1), "{:?}", h1.commands());
            assert!(!rebooted(&h1), "{:?}", h1.fired_commands());
        }
    }

    #[tokio::test]
    async fn a_transactional_host_whose_repo_removal_failed_is_not_downgraded() {
        // A failed `rr` is recorded first and hides whether the refresh after it worked.
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t, h1) = repo_failing_target("h1", MICRO_REPO_REMOVAL, 1, already_default());
        let mut group = HostsGroup::new(vec![t], false);

        let err = perform_downgrade(&mut group, &report, &packages, None, &mut Vec::new())
            .await
            .expect_err("h1 was not downgraded");

        assert_eq!(err.host.as_deref(), Some("h1"), "{err:?}");
        assert!(
            err.reason
                .starts_with("removing repo https://example/micro failed"),
            "{err:?}"
        );
        assert!(!ran_a_package_command(&h1), "{:?}", h1.commands());
        assert_eq!(resets(&h1), 1, "{:?}", h1.commands());
    }

    /// A SLES 15.5 host tracking `pkg-a` (the update ships 2.0-1) with an open
    /// update, whose `failing` commands answer the exit paired with them, and
    /// which reads as rolled back to 1.0-1.
    fn read_write_repo_target(hostname: &str, failing: &[(&str, i16)]) -> (Target, MockConnection) {
        let mut conn = MockConnection::new(hostname)
            .with_default(CommandLog::new("", "pkg-a = 1.0-1\n", "", 0, 0))
            .with_response(
                pkg_a_query(),
                CommandLog::new(pkg_a_query(), "pkg-a 1.0-1\n", "", 0, 0),
            );
        for (command, exit) in failing.iter().filter(|(_, exit)| *exit != 0) {
            conn = conn.with_response(
                *command,
                CommandLog::new(*command, "", "zypper failed", *exit, 0),
            );
        }
        let (mut t, handle) = sles15_on(hostname, conn);
        let mut pkg = mtui_types::package::Package::new("pkg-a");
        pkg.set_required(Some("2.0-1")).unwrap();
        t.set_packages(vec![pkg]);
        t.note_update_applied(None, &["pkg-a".to_owned()], Applied::Confirmed);
        (t, handle)
    }

    const READ_WRITE_REFRESH: &str = "zypper -n ref";

    #[tokio::test]
    async fn a_read_write_host_whose_refresh_failed_is_downgraded_with_a_degradation() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        for rollback in [None, Some(AfterPatch::NotRebooted)] {
            let (t, h1) = read_write_repo_target("h1", &[(READ_WRITE_REFRESH, 4)]);
            let mut group = HostsGroup::new(vec![t], false);
            let mut diagnostics = Vec::new();

            let res = perform_downgrade_for(
                &mut group,
                &names(&["h1"]),
                &report,
                &packages,
                None,
                rollback,
                true,
                &mut diagnostics,
            )
            .await;

            assert!(res.is_ok(), "the removal worked: {res:?}");
            assert_eq!(
                downgrade_events(&h1),
                ["downgrade-sent:pkg-a", "downgrade:pkg-a"]
            );
            assert_eq!(group.get("h1").unwrap().leftovers().applied, None);
            assert_eq!(
                degradations(&diagnostics),
                [
                    "repository refresh failed on h1 after the test update repository removal; \
                     its metadata may be stale"
                ]
            );
            assert!(h1.file_contents(TARGET_LOCK_PATH).is_none());
        }
    }

    #[tokio::test]
    async fn a_refresh_that_only_writes_to_stderr_fails_no_host_of_a_downgrade() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let host = |name: &str, refresh: &str| {
            MockConnection::new(name)
                .with_default(CommandLog::new("", "pkg-a = 1.0-1\n", "", 0, 0))
                .with_response(
                    refresh,
                    CommandLog::new(refresh, "", "Removing snapshot #3...\n", 0, 0),
                )
                .with_changing_boot_id()
        };
        let (t1, h1) = sles15_on("h1", host("h1", READ_WRITE_REFRESH));
        let conn = host("h2", TRANSACTIONAL_REFRESH);
        let h2 = conn.clone();
        let mut t2 = Target::with_connection("h2", TargetState::Enabled, Box::new(conn));
        t2.set_system(
            System::new(
                SystemProduct::new("SL-Micro", "6.0", "x86_64"),
                BTreeSet::new(),
                true,
            ),
            true,
        );
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let mut diagnostics = Vec::new();

        let res = perform_downgrade(&mut group, &report, &packages, None, &mut diagnostics).await;

        assert!(res.is_ok(), "both refreshes exited 0: {res:?}");
        for h in [&h1, &h2] {
            assert_eq!(
                downgrade_events(h),
                ["downgrade-sent:pkg-a", "downgrade:pkg-a"]
            );
        }
        assert!(degradations(&diagnostics).is_empty(), "{diagnostics:?}");
    }

    #[tokio::test]
    async fn a_read_write_host_whose_repo_removal_failed_is_not_downgraded() {
        // The probe would offer the update's own version from the repository left behind.
        let report = report_with_rrid();
        let packages = report.get_package_list();
        for rollback in [None, Some(AfterPatch::NotRebooted)] {
            for refresh in [0, 4] {
                let (t1, h1) = read_write_repo_target(
                    "h1",
                    &[(SLES_REPO_REMOVAL, 7), (READ_WRITE_REFRESH, refresh)],
                );
                let (t2, h2) = read_write_repo_target("h2", &[]);
                let mut group = HostsGroup::new(vec![t1, t2], false);
                let mut diagnostics = Vec::new();

                let err = perform_downgrade_for(
                    &mut group,
                    &names(&["h1", "h2"]),
                    &report,
                    &packages,
                    None,
                    rollback,
                    true,
                    &mut diagnostics,
                )
                .await
                .expect_err("h1 still has the update repository");

                assert_eq!(err.host.as_deref(), Some("h1"), "{err:?}");
                assert_eq!(
                    err.reason,
                    "removing repo https://example/repo failed; no downgrade was run"
                );
                assert_eq!(err.completed(), ["h2"], "{err:?}");
                let ran = h1.commands();
                assert!(
                    !ran.contains(&downgrade_list_command(&packages))
                        && !ran.iter().any(|c| {
                            c.contains("--oldpackage") || c.contains("transactional-update")
                        }),
                    "{ran:?}"
                );
                assert!(downgrade_events(&h1).is_empty());
                assert_eq!(
                    downgrade_events(&h2),
                    ["downgrade-sent:pkg-a", "downgrade:pkg-a"]
                );
                assert!(group.get("h1").unwrap().leftovers().applied.is_some());
                assert_eq!(group.get("h2").unwrap().leftovers().applied, None);
                assert!(degradations(&diagnostics).is_empty(), "{diagnostics:?}");
                assert!(h1.file_contents(TARGET_LOCK_PATH).is_none());
            }
        }
    }

    #[tokio::test]
    async fn one_failed_removal_of_several_leaves_a_read_write_host_out_of_the_downgrade() {
        let mut report = report_with_rrid();
        let module = SystemProduct::new("sle-module-basesystem", "15.5", "x86_64");
        report
            .base_mut()
            .update_repos
            .insert(module.clone(), "https://example/module".to_owned());
        let packages = report.get_package_list();
        for (removal, url) in [
            (SLES_REPO_REMOVAL, "https://example/repo"),
            (
                "zypper -n rr https://example/module",
                "https://example/module",
            ),
        ] {
            let (mut t, h1) = read_write_repo_target("h1", &[(removal, 7)]);
            t.set_system(
                System::new(
                    SystemProduct::new("SLES", "15.5", "x86_64"),
                    [module.clone()].into_iter().collect(),
                    false,
                ),
                false,
            );
            let mut group = HostsGroup::new(vec![t], false);

            let err = perform_downgrade(&mut group, &report, &packages, None, &mut Vec::new())
                .await
                .expect_err("one update repository is still there");

            assert_eq!(
                err.reason,
                format!("removing repo {url} failed; no downgrade was run")
            );
            assert_eq!(
                h1.commands()
                    .iter()
                    .filter(|c| c.starts_with("zypper -n rr "))
                    .count(),
                2,
                "arms the case: {:?}",
                h1.commands()
            );
            assert!(downgrade_events(&h1).is_empty());
        }
    }

    #[tokio::test]
    async fn a_cancelled_downgrade_past_a_failed_read_write_refresh_is_a_cancel() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        for (failing, cancelled) in [(READ_WRITE_REFRESH, true), (SLES_REPO_REMOVAL, false)] {
            let (t, h1) = read_write_repo_target("h1", &[(failing, 4)]);
            let mut group = HostsGroup::new(vec![t], false);
            group.cancel_token().cancel();

            let err = perform_downgrade(&mut group, &report, &packages, None, &mut Vec::new())
                .await
                .expect_err("nothing was sent");

            assert_eq!(err.is_cancelled(), cancelled, "{failing}: {err:?}");
            assert_eq!(
                err.reason
                    .contains("already removed from every host in scope"),
                cancelled,
                "{failing}: {err:?}"
            );
            assert!(downgrade_events(&h1).is_empty());
        }
    }

    #[tokio::test]
    async fn a_host_the_reset_put_back_counts_as_completed_once_the_verdict_accepts_it() {
        // h1's refresh failed but its reset left the booted snapshot the
        // default; h2's reset failed, so the result is an error with `completed`.
        let report = report_with_rrid();
        let packages = report.get_package_list();
        for (reset, says) in [
            (
                CommandLog::new(TRANSACTIONAL_ROLLBACK, "", "", 0, 0),
                "no downgrade was run: staged snapshot dropped",
            ),
            (
                already_default(),
                "no downgrade was run: nothing was staged",
            ),
        ] {
            let (t1, h1) = repo_failing_target("h1", TRANSACTIONAL_REFRESH, 1, reset);
            let (t2, _) = repo_failing_target(
                "h2",
                TRANSACTIONAL_REFRESH,
                1,
                CommandLog::new(TRANSACTIONAL_ROLLBACK, "", "tukit: lock held", 1, 0),
            );
            let (t3, _) = sles_target("h3", "pkg-a = 1.0-1\n");
            let mut group = HostsGroup::new(vec![t1, t2, t3], false);
            let hosts = names(&["h1", "h2", "h3"]);
            let mut diagnostics = Vec::new();

            let err = perform_downgrade_for(
                &mut group,
                &hosts,
                &report,
                &packages,
                None,
                Some(AfterPatch::NotRebooted),
                true,
                &mut diagnostics,
            )
            .await
            .expect_err("h2 was not downgraded");

            assert_eq!(err.completed(), ["h1", "h3"], "{says}: {err:?}");
            assert_eq!(
                downgrade_events(&h1),
                [format!("downgrade:{}", packages.join(" "))],
                "{says}: the reset is verified, though no downgrade was sent"
            );
            assert!(
                degradations(&diagnostics)
                    .iter()
                    .any(|t| t.starts_with("h1: refreshing repos failed") && t.ends_with(says)),
                "{says}: {diagnostics:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_reset_does_not_complete_a_host_whose_repo_removal_failed() {
        // The `rr` runs on the booted root, so the issue repository is still there.
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t1, _) = repo_failing_target(
            "h1",
            MICRO_REPO_REMOVAL,
            1,
            CommandLog::new(TRANSACTIONAL_ROLLBACK, "", "", 0, 0),
        );
        let (t3, _) = sles_target("h3", "pkg-a = 1.0-1\n");
        let mut group = HostsGroup::new(vec![t1, t3], false);

        let err = perform_downgrade_for(
            &mut group,
            &names(&["h1", "h3"]),
            &report,
            &packages,
            None,
            Some(AfterPatch::NotRebooted),
            true,
            &mut Vec::new(),
        )
        .await
        .expect_err("h1's issue repository is still configured");

        assert_eq!(err.host.as_deref(), Some("h1"), "{err:?}");
        assert_eq!(
            err.reason,
            "removing repo https://example/micro failed; no downgrade was run: staged snapshot \
             dropped"
        );
        assert_eq!(err.completed(), ["h3"], "{err:?}");
    }

    #[tokio::test]
    async fn a_reset_does_not_complete_a_host_still_at_the_update_version() {
        // An earlier run booted h1 into the update, so dropping this run's
        // staged snapshot leaves it there; the verdict must catch it.
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let query = format!(
            "LC_ALL=C rpm -q --queryformat \"%{{Name}} %{{Version}}-%{{Release}}\n\" {}",
            quote_args(&packages)
        );
        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("", "pkg-a = 1.0-1\n", "", 0, 0))
            .with_response_from(
                TRANSACTIONAL_REFRESH,
                1,
                CommandLog::new(TRANSACTIONAL_REFRESH, "", "failed", 1, 0),
            )
            .with_response(
                query.clone(),
                CommandLog::new(&query, "pkg-a 2.0-1\n", "", 0, 0),
            )
            .with_changing_boot_id();
        let mut t1 = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t1.set_system(
            System::new(
                SystemProduct::new("SL-Micro", "6.0", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            true,
        );
        let mut pkg = mtui_types::package::Package::new("pkg-a");
        pkg.set_required(Some("2.0-1")).unwrap();
        t1.set_packages(vec![pkg]);
        let (t3, _) = sles_target("h3", "pkg-a = 1.0-1\n");
        let mut group = HostsGroup::new(vec![t1, t3], false);
        let mut diagnostics = Vec::new();

        let err = perform_downgrade_for(
            &mut group,
            &names(&["h1", "h3"]),
            &report,
            &packages,
            None,
            Some(AfterPatch::NotRebooted),
            true,
            &mut diagnostics,
        )
        .await
        .expect_err("h1 is still at the update's version");

        assert_eq!(err.reason, "downgrade not completed");
        assert_eq!(err.completed(), ["h3"], "{err:?}");
        assert!(
            !degradations(&diagnostics)
                .iter()
                .any(|t| t.contains("restored")),
            "{diagnostics:?}"
        );
    }

    #[tokio::test]
    async fn a_downgrade_whose_every_probe_died_completes_no_host_it_left_out() {
        // No verdict runs on that path, so nothing it left out was checked.
        let report = report_with_rrid();
        let packages = report.get_package_list();
        for with_unrestored in [false, true] {
            let (t1, _) = repo_failing_target(
                "h1",
                TRANSACTIONAL_REFRESH,
                1,
                CommandLog::new(TRANSACTIONAL_ROLLBACK, "", "", 0, 0),
            );
            let (t2, _, _) = sles_target_with_probe_exit("h2", &packages, 7);
            let mut targets = vec![t1, t2];
            if with_unrestored {
                let (t3, _) = repo_failing_target(
                    "h3",
                    TRANSACTIONAL_REFRESH,
                    1,
                    CommandLog::new(TRANSACTIONAL_ROLLBACK, "", "tukit: lock held", 1, 0),
                );
                targets.push(t3);
            }
            let hosts: BTreeSet<String> = targets.iter().map(|t| t.hostname().to_owned()).collect();
            let mut group = HostsGroup::new(targets, false);

            let err = perform_downgrade_for(
                &mut group,
                &hosts,
                &report,
                &packages,
                None,
                Some(AfterPatch::NotRebooted),
                true,
                &mut Vec::new(),
            )
            .await
            .expect_err("h2's probe died");

            assert!(err.completed().is_empty(), "{with_unrestored}: {err:?}");
        }
    }

    #[tokio::test]
    async fn a_downgrade_whose_every_probe_died_still_names_the_host_its_refresh_left_out() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t1, h1) = refresh_failing_target("h1", true, "pkg-a = 1.0-1\n", 1);
        let (t2, h2, _) = sles_target_with_probe_exit("h2", &packages, 7);
        let mut group = HostsGroup::new(vec![t1, t2], false);

        let err = perform_downgrade(&mut group, &report, &packages, None, &mut Vec::new())
            .await
            .expect_err("nothing was downgraded");

        assert!(
            err.reason.contains("h1: refreshing repos failed")
                && err.reason.contains("h2: package version probe failed"),
            "{err:?}"
        );
        assert!(downgrade_events(&h1).is_empty(), "h1 ran nothing");
        assert!(
            downgrade_events(&h2).is_empty(),
            "h2's probe died before any downgrade"
        );
    }

    #[tokio::test]
    async fn a_downgrade_withholds_done_while_a_refresh_left_a_host_out() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t1, h1) = refresh_failing_target("h1", true, "pkg-a = 1.0-1\n", 1);
        let (t2, h2) = sles_target("h2", "pkg-a = 1.0-1\n");
        let mut group = HostsGroup::new(vec![t1, t2], false);

        let (res, logs) = capture_logs(perform_downgrade(
            &mut group,
            &report,
            &packages,
            None,
            &mut Vec::new(),
        ))
        .await;

        res.expect_err("h1 was not downgraded");
        assert!(!logs.lines().any(|l| l == "done"), "{logs}");
        let left_out = logs
            .lines()
            .find(|l| l.contains("the repository step failed on these hosts"))
            .unwrap_or_else(|| panic!("no warning about the host left out: {logs}"));
        assert!(left_out.contains("h1"), "{left_out}");
        assert!(
            !logs
                .lines()
                .any(|l| l.contains("no package version probe answered")),
            "h1 was never probed: {logs}"
        );
        assert!(downgrade_events(&h1).is_empty(), "h1 ran nothing");
        assert!(has_downgrade_row(&h2), "h2 was downgraded");
    }

    /// The micro repository's removal, as the SL report runs it.
    const MICRO_REPO_REMOVAL: &str = "zypper -n rr https://example/micro";

    /// What `transactional-update -n rollback` answers when nothing was staged.
    fn already_default() -> CommandLog {
        CommandLog::new(
            TRANSACTIONAL_ROLLBACK,
            "",
            "Active snapshot is already default snapshot.\nERROR: Rollback to snapshot 7 failed!",
            1,
            0,
        )
    }

    /// An SL Micro 6.0 host whose `failing` command exits `1` from its `nth`
    /// run on, whose reset answers `reset`, and whose other commands pass.
    fn repo_failing_target(
        hostname: &str,
        failing: &str,
        nth: usize,
        reset: CommandLog,
    ) -> (Target, MockConnection) {
        let conn = MockConnection::new(hostname)
            .with_default(CommandLog::new("", "pkg-a = 1.0-1\n", "", 0, 0))
            .with_response_from(failing, nth, CommandLog::new(failing, "", "failed", 1, 0))
            .with_response(TRANSACTIONAL_ROLLBACK, reset)
            .with_changing_boot_id();
        let handle = conn.clone();
        let mut t = Target::with_connection(hostname, TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SL-Micro", "6.0", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            true,
        );
        (t, handle)
    }

    /// [`repo_failing_target`] whose refresh fails from its second run (the
    /// rollback's) on, and whose reset exits `reset_exit`.
    fn rollback_refresh_failing_target(
        hostname: &str,
        reset_exit: i16,
    ) -> (Target, MockConnection) {
        repo_failing_target(
            hostname,
            TRANSACTIONAL_REFRESH,
            2,
            CommandLog::new(TRANSACTIONAL_ROLLBACK, "", "rollback failed", reset_exit, 0),
        )
    }

    /// `handle`'s commands that are `transactional-update -n rollback`.
    fn resets(handle: &MockConnection) -> usize {
        handle
            .commands()
            .iter()
            .filter(|c| *c == TRANSACTIONAL_ROLLBACK)
            .count()
    }

    #[tokio::test]
    async fn a_rollback_whose_refresh_failed_drops_the_unbooted_staged_update() {
        // A failed check reboots no host, so h1 still runs the snapshot from
        // before its patch: making it the default again restores h1.
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t1, h1) = rollback_refresh_failing_target("h1", 0);
        let (t2, _, _) = sles_target_with_patch_exit("h2", &packages, 104);
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let mut diagnostics = Vec::new();

        report
            .perform_update(
                &mut group,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut diagnostics,
            )
            .await
            .expect_err("h2's patch failed");

        assert_eq!(resets(&h1), 1, "{:?}", h1.commands());
        assert!(
            !h1.commands().iter().any(|c| c.contains("--oldpackage")),
            "{:?}",
            h1.commands()
        );
        assert!(!rebooted(&h1), "{:?}", h1.fired_commands());
        let texts = degradations(&diagnostics);
        assert!(
            texts
                .iter()
                .any(|t| t.starts_with("h1: refreshing repos failed")
                    && t.ends_with("no downgrade was run: staged snapshot dropped")),
            "{texts:?}"
        );
        assert!(
            !texts.iter().any(|t| t.contains("rollback also failed")),
            "h1 is restored: {texts:?}"
        );
        assert_eq!(
            downgrade_events(&h1),
            [format!(
                "downgrade:SUSE:Maintenance:42:7:{}",
                packages.join(" ")
            )],
            "the reset is verified, though no downgrade was sent"
        );
    }

    #[tokio::test]
    async fn a_rollback_whose_reset_failed_says_the_update_may_still_activate() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t1, h1) = rollback_refresh_failing_target("h1", 1);
        let (t2, _, _) = sles_target_with_patch_exit("h2", &packages, 104);
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let mut diagnostics = Vec::new();

        report
            .perform_update(
                &mut group,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut diagnostics,
            )
            .await
            .expect_err("h2's patch failed");

        assert_eq!(resets(&h1), 1, "{:?}", h1.commands());
        assert!(!rebooted(&h1), "{:?}", h1.fired_commands());
        let texts = degradations(&diagnostics);
        assert!(
            texts
                .iter()
                .any(|t| t.contains("automatic rollback also failed")
                    && t.contains(
                        "a staged snapshot could remain, and a reboot could activate it"
                    )
                    && t.contains("h1 may be left partly updated")),
            "{texts:?}"
        );
    }

    #[tokio::test]
    async fn a_rollback_after_a_reboot_does_not_claim_the_reset_restored_the_host() {
        // h1 rebooted into its patch before h2's reboot was found not taken.
        let report = report_with_rrid();
        let (t1, h1) = rollback_refresh_failing_target("h1", 0);
        let (t2, _) = slmicro_reboot_failure("h2", RebootFault::WentNowhere);
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let mut diagnostics = Vec::new();

        report
            .perform_update(
                &mut group,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut diagnostics,
            )
            .await
            .expect_err("h2's reboot did not take");

        assert!(
            rebooted(&h1),
            "the patch's reboot: {:?}",
            h1.fired_commands()
        );
        assert_eq!(resets(&h1), 1, "{:?}", h1.commands());
        let texts = degradations(&diagnostics);
        assert!(
            texts
                .iter()
                .any(|t| t.contains("automatic rollback also failed")
                    && t.contains("no downgrade was run: staged snapshot dropped")
                    && t.contains("h1")),
            "{texts:?}"
        );
    }

    #[tokio::test]
    async fn a_rollback_resets_no_snapshot_on_a_read_write_host() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t1, h1) = refresh_failing_target("h1", false, "pkg-a = 1.0-1\n", 2);
        let (t2, _, _) = sles_target_with_patch_exit("h2", &packages, 104);
        let mut group = HostsGroup::new(vec![t1, t2], false);

        report
            .perform_update(
                &mut group,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut Vec::new(),
            )
            .await
            .expect_err("h2's patch failed");

        assert!(
            !h1.commands()
                .iter()
                .any(|c| c.contains("transactional-update")),
            "{:?}",
            h1.commands()
        );
        assert!(
            h1.commands().iter().any(|c| c.contains("--oldpackage")),
            "{:?}",
            h1.commands()
        );
    }

    #[tokio::test]
    async fn perform_install_keeps_zypper_on_a_read_write_sles_16_host() {
        let (t, handle) = sles16_read_write_target("h1");
        let mut group = HostsGroup::new(vec![t], false);

        perform_install(&mut group, &["pkg-a".to_owned()], &mut Vec::new())
            .await
            .expect("a read-write SLES 16 host has an installer");

        assert_eq!(handle.commands(), vec!["LC_ALL=C zypper -n in -y -l pkg-a"]);
        assert!(!rebooted(&handle), "{:?}", handle.fired_commands());
    }

    #[tokio::test]
    async fn perform_prepare_gives_each_sles_16_host_its_own_command_set() {
        // A pool slot can draw either kind for the same product, version and
        // arch, so one group routinely holds both.
        let (ro, ro_handle) = transactional_target("h1", ("SLES", "16.1"), "");
        let (rw, rw_handle) = sles16_read_write_target("h2");
        let mut group = HostsGroup::new(vec![ro, rw], false);

        perform_prepare(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            false,
            false,
            false,
            &mut Vec::new(),
        )
        .await
        .expect("both SLES 16 hosts have a preparer");

        assert_eq!(
            commands_but_boot_probes(&ro_handle),
            vec!["LC_ALL=C transactional-update --continue -n pkg in -l  pkg-a"]
        );
        assert!(rebooted(&ro_handle), "h1's snapshot must be activated");
        assert_eq!(
            rw_handle.commands(),
            vec!["LC_ALL=C zypper -n in -y -l  pkg-a"]
        );
        assert!(
            !rebooted(&rw_handle),
            "h2 has nothing to activate: {:?}",
            rw_handle.fired_commands()
        );
    }

    /// A host parsed from its own files: `product` `version` x86_64 carrying
    /// `transactional-update.conf`, under a mount table with no `/` entry.
    async fn unconfirmed_root_target(
        hostname: &str,
        product: &str,
        version: &str,
    ) -> (Target, MockConnection) {
        let prod = format!("{product}.prod");
        let conn = MockConnection::new(hostname)
            .with_listing("/etc/products.d", [prod.clone()])
            .with_link("/etc/products.d/baseproduct", prod.clone())
            .with_file(
                format!("/etc/products.d/{prod}"),
                format!(
                    "<product><name>{product}</name><version>{version}</version>\
                     <arch>x86_64</arch></product>"
                ),
            )
            .with_file("/usr/etc/transactional-update.conf", Vec::new())
            .with_file("/proc/self/mounts", "/dev/vda4 /var btrfs rw 0 0\n")
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_changing_boot_id();
        let handle = conn.clone();
        let mut t = Target::with_connection(hostname, TargetState::Enabled, Box::new(conn));
        t.reload_system().await.expect("the mock's files parse");
        (t, handle)
    }

    #[tokio::test]
    async fn a_sles_16_host_whose_root_mode_is_unconfirmed_is_refused() {
        // Read-write SLES 16 refhosts carry transactional-update.conf too, so
        // the file alone must not buy this host transactional-update and a
        // reboot into a snapshot it may never have needed.
        let (t, handle) = unconfirmed_root_target("h1", "SLES", "16.1").await;
        let mut group = HostsGroup::new(vec![t], false);
        let err = perform_install(&mut group, &["pkg-a".to_owned()], &mut Vec::new())
            .await
            .expect_err("an unconfirmed root must be refused");
        assert!(
            err.reason
                .contains("h1 (SLES 16.1, transactional-update.conf but root mode unknown)"),
            "{}",
            err.reason
        );
        assert!(handle.commands().is_empty(), "{:?}", handle.commands());

        let (t, handle) = unconfirmed_root_target("h1", "SLES", "16.1").await;
        let mut group = HostsGroup::new(vec![t], false);
        let err = perform_prepare(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            false,
            false,
            false,
            &mut Vec::new(),
        )
        .await
        .expect_err("an unconfirmed root must be refused");
        assert!(
            err.reason.contains(
                "missing preparer: h1 (SLES 16.1, transactional-update.conf but root mode unknown)"
            ),
            "{}",
            err.reason
        );
        assert!(handle.commands().is_empty(), "{:?}", handle.commands());
        assert!(!rebooted(&handle));
    }

    #[tokio::test]
    async fn an_sl_micro_host_whose_root_mode_is_unconfirmed_stays_transactional() {
        // SL Micro has no read-write variant, so the config file still decides.
        let (t, handle) = unconfirmed_root_target("h1", "SL-Micro", "6.1").await;
        let mut group = HostsGroup::new(vec![t], false);
        perform_install(&mut group, &["pkg-a".to_owned()], &mut Vec::new())
            .await
            .expect("SL Micro keeps its commands");
        assert_eq!(
            commands_but_boot_probes(&handle),
            vec!["LC_ALL=C transactional-update -n pkg install pkg-a"]
        );
        assert!(rebooted(&handle));
    }

    /// The rendered zypper `update` command for `("15", false)` — the exact
    /// string a `MockConnection` must be keyed on to script the *patch's* exit
    /// code rather than every command's.
    fn zypper_patch_command(packages: &[String]) -> String {
        WorkflowRegistry::default()
            .action_commands(Role::Update, "15", false)
            .expect("zypper has an updater")
            .render_command(
                &[
                    ("repa", repa_for("42", "7").as_str()),
                    ("packages", quote_args(packages).as_str()),
                ]
                .into_iter()
                .collect(),
            )
            .expect("safe substitution never fails")
    }

    /// A SLES 15 target whose *patch command specifically* answers `exit`.
    ///
    /// Every other command answers cleanly. The update template captures the
    /// patch's status and re-exits with it, so an exit code scripted via
    /// `with_default` would be one on *every* command — a state no shell
    /// produces, and one that keeps a test green with the patch fan-out
    /// deleted, because the check then reads the repo refresh's snapshot.
    ///
    /// The default stdout is a resolvable version line, so a routed rollback
    /// renders an `--oldpackage` command; without it "assert no rollback
    /// happened" would pass however the failure was routed.
    fn sles_target_with_patch_exit(
        hostname: &str,
        packages: &[String],
        exit: i16,
    ) -> (Target, MockConnection, String) {
        let patch = zypper_patch_command(packages);
        let conn = MockConnection::new(hostname)
            .with_default(CommandLog::new("", "pkg-a = 1.0-1\n", "", 0, 0))
            .with_response(
                patch.clone(),
                CommandLog::new(patch.clone(), "", "", exit, 0),
            );
        let handle = conn.clone();
        let mut t = Target::with_connection(hostname, TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        (t, handle, patch)
    }

    /// A SLES 15 target whose update script reports a **probe** failure: the
    /// marker line on stdout, and the failed probe's own status as the
    /// script's.
    ///
    /// That pairing is what the rendered template produces when
    /// `zypper -n patches` fails; `MockConnection` cannot run a shell, so it is
    /// pinned end-to-end in `actions::update`'s `rendered_script` module and
    /// only replayed here, to test the *routing*. The marker comes from the
    /// same constant the check greps for, so the two cannot drift silently.
    ///
    /// The default stdout is a resolvable version line, so a rollback that did
    /// run renders an `--oldpackage` command; without it "assert no rollback
    /// happened" would pass however the failure was routed.
    fn sles_target_with_probe_failure(
        hostname: &str,
        packages: &[String],
    ) -> (Target, MockConnection, String) {
        use crate::update_workflow::checks::update::PROBE_FAILURE_MARKER;

        let update = zypper_patch_command(packages);
        let conn = MockConnection::new(hostname)
            .with_default(CommandLog::new("", "pkg-a = 1.0-1\n", "", 0, 0))
            .with_response(
                update.clone(),
                CommandLog::new(
                    update.clone(),
                    format!("{PROBE_FAILURE_MARKER}: zypper -n patches exited 6"),
                    "",
                    6,
                    0,
                ),
            );
        let handle = conn.clone();
        let mut t = Target::with_connection(hostname, TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        (t, handle, update)
    }

    #[tokio::test]
    async fn perform_update_routes_a_probe_failure_away_from_the_rollback() {
        // #447's routing decision: a host that could not work out what to patch
        // never ran one, so nothing is half-applied for the rollback to repair
        // and firing it would revert every healthy patched peer. Asserting
        // the variant *and* the reason — the reason is what tells an operator
        // to look at the repo state rather than at the host's packages.
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t, handle, update) = sles_target_with_probe_failure("h1", &packages);
        let mut group = HostsGroup::new(vec![t], false);
        let repo = RecordingRepo::default();

        let res = perform_update(
            &mut group,
            &repo,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await;

        // Not vacuous: the failing script really was dispatched.
        assert!(
            handle.commands().contains(&update),
            "the update command must have been dispatched: {:?}",
            handle.commands()
        );
        let Err(UpdateFailure::ProbeFailed(e)) = res else {
            panic!("a failed probe returns Err(ProbeFailed): {res:?}");
        };
        assert_eq!(e.reason, "could not determine what to patch");
        assert_eq!(e.host.as_deref(), Some("h1"));

        // As on any failure, the test repos are kept — here so the operator
        // can inspect the repo state the probe complained about.
        let ops = repo.ops.lock().unwrap().clone();
        assert!(ops.contains(&RepoOp::Add), "repo add must run: {ops:?}");
        assert!(
            !ops.contains(&RepoOp::Remove),
            "on failure the repos are kept (no Remove): {ops:?}"
        );
    }

    #[tokio::test]
    async fn update_probe_failure_does_not_roll_back_a_healthy_peer() {
        // The same decision where its blast radius is: `perform_update_with_
        // rollback` hands the downgrade every patched host, so a probe failure
        // routed to `Check` would revert h2 — which patched perfectly — on
        // behalf of h1's broken repo configuration.
        let mut report = crate::reports::SlReport::new(Config::default());
        seed_rrid_and_package(&mut report);
        let packages = report.get_package_list();
        let (t1, h1, _) = sles_target_with_probe_failure("h1", &packages);
        let (t2, h2, _) = sles_target_with_patch_exit("h2", &packages, 0);
        let mut group = HostsGroup::new(vec![t1, t2], false);

        let err = report
            .perform_update(
                &mut group,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut Vec::new(),
            )
            .await
            .expect_err("a host that could not list its patches must not report success");
        assert_eq!(err.reason, "could not determine what to patch");

        // h2 first: the peer is what this test exists for.
        assert!(
            !h2.commands().iter().any(|c| c.contains("--oldpackage")),
            "the healthy peer h2 must not be rolled back on h1's behalf: {:?}",
            h2.commands()
        );
        assert!(
            !h1.commands().iter().any(|c| c.contains("--oldpackage")),
            "h1 never ran a patch, so it has nothing to roll back: {:?}",
            h1.commands()
        );
    }

    #[tokio::test]
    async fn update_mixed_probe_failure_and_lost_host_routes_not_run_and_skips_the_rollback() {
        // Neither host is one a downgrade can repair — h1 never ran a patch,
        // h2 cannot be reached — so the rollback must not fire. A
        // rule of `all(lastexit == -1)` would answer "not every host is `-1`"
        // and route `Check`. The label is `NotRun` rather than `ProbeFailed`:
        // the more conservative claim ("state unknown"), which is true of h2.
        let report = report_with_rrid();
        let packages = report.get_package_list();

        let (t1, _, _) = sles_target_with_probe_failure("h1", &packages);
        let (t2, _) = slmicro_target_with_lost_update("h2");
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let repo = RecordingRepo::default();
        let res = perform_update(
            &mut group,
            &repo,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await;
        let Err(UpdateFailure::NotRun(e)) = res else {
            panic!("a probe failure mixed with a lost host returns Err(NotRun): {res:?}");
        };
        assert!(
            e.reason.contains("h1") && e.reason.contains("h2"),
            "both failed hosts are named: {}",
            e.reason
        );
        // No "no patch was dispatched" claim for a run in which one host's
        // state is unknown.
        assert!(
            !e.probe_failed,
            "a mixed run must not carry the probe-failure flag: {e:?}"
        );

        let (t1, h1, _) = sles_target_with_probe_failure("h1", &packages);
        let (t2, h2) = slmicro_target_with_lost_update("h2");
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let mut report = crate::reports::SlReport::new(Config::default());
        seed_rrid_and_package(&mut report);
        report
            .perform_update(
                &mut group,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut Vec::new(),
            )
            .await
            .expect_err("two failed hosts must not report success");
        for (name, handle) in [("h1", &h1), ("h2", &h2)] {
            assert!(
                !handle.commands().iter().any(|c| c.contains("--oldpackage")),
                "{name} must not be rolled back: neither host ran a patch this could undo: {:?}",
                handle.commands()
            );
        }
    }

    #[tokio::test]
    async fn update_still_rolls_back_when_a_probe_failure_rides_with_a_real_one() {
        // Why the rule asks "is *any* failed host repairable?" rather than "did
        // they all fail the same way?": h2's 104 is the half-applied state the
        // rollback exists to undo, and h1's probe failure must not downgrade
        // the verdict and strand h2 with a failed transaction.
        let mut report = crate::reports::SlReport::new(Config::default());
        seed_rrid_and_package(&mut report);
        let packages = report.get_package_list();
        let (t1, h1, _) = sles_target_with_probe_failure("h1", &packages);
        let (t2, h2, patch) = sles_target_with_patch_exit("h2", &packages, 104);
        let mut group = HostsGroup::new(vec![t1, t2], false);

        let err = report
            .perform_update(
                &mut group,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut Vec::new(),
            )
            .await
            .expect_err("two failed hosts must not report success");
        assert!(
            err.reason.contains("could not determine what to patch")
                && err.reason.contains("package not found"),
            "both failures are reported: {}",
            err.reason
        );

        // Not vacuous: h2's patch really did run and fail.
        assert!(
            h2.commands().contains(&patch),
            "h2's patch must have been dispatched: {:?}",
            h2.commands()
        );
        assert!(
            h2.commands().iter().any(|c| c.contains("--oldpackage")),
            "h2 ran a patch that failed and must still be rolled back: {:?}",
            h2.commands()
        );
        // h1 answers its version probe, so a rollback reaching it would render
        // one there too.
        assert!(
            !h1.commands().iter().any(|c| c.contains("--oldpackage")),
            "h1 never ran a patch, so the rollback must not reach it: {:?}",
            h1.commands()
        );
    }

    #[tokio::test]
    async fn perform_update_keeps_repos_on_check_failure() {
        // 104 on the patch ⇒ the check flags "package not found"; the flow must
        // NOT issue a repo-remove (repos kept for retry). Scripted onto the
        // patch alone, since the shell cannot produce that status on every
        // command.
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t, handle, patch) = sles_target_with_patch_exit("h1", &packages, 104);
        let mut group = HostsGroup::new(vec![t], false);

        let repo = RecordingRepo::default();

        let res = perform_update(
            &mut group,
            &repo,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await;
        let Err(UpdateFailure::Check(e, _)) = res else {
            panic!("a failed patch returns Err(Check): {res:?}");
        };
        // The reason too: `Check` is reached by every marker, so the variant
        // alone would not show that the *exit code* was read.
        assert_eq!(e.reason, "package not found");
        assert_eq!(e.host.as_deref(), Some("h1"));

        let ops = repo.ops.lock().unwrap().clone();
        assert!(ops.contains(&RepoOp::Add), "repo add must run: {ops:?}");
        assert!(
            !ops.contains(&RepoOp::Remove),
            "on failure the repos are kept (no Remove): {ops:?}"
        );
        // The verdict must come from the patch, so the patch must have run.
        let cmds = handle.commands();
        assert!(
            cmds.contains(&patch),
            "the patch command must have been dispatched: {cmds:?}"
        );
    }

    #[tokio::test]
    async fn perform_update_pushes_a_diagnostic_when_the_update_fails() {
        // `-1` on the patch ⇒ nothing is rolled back and the flow returns Err
        // without reaching `remove_test_repos`. The diagnostic must
        // still tell an MCP caller the repos may be left configured — asserted on
        // the text (the check itself pushes its own sections into the same
        // vec, so asserting on emptiness could never fail), and that the
        // matching entry is a `degradation`, not a plain/highlighted section.
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t, _handle, _patch) = sles_target_with_patch_exit("h1", &packages, -1);
        let mut group = HostsGroup::new(vec![t], false);
        let mut diagnostics = Vec::new();

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut diagnostics,
        )
        .await;
        assert!(
            matches!(res, Err(UpdateFailure::NotRun(_))),
            "a lost patch returns Err(NotRun): {res:?}"
        );

        let repo_left_diagnostic = diagnostics.iter().find(|d| {
            d.text
                == "update did not complete on h1; the test update repositories may still be \
                    configured on h1 (their removal is not confirmed; remove later with `set_repo \
                    --remove`)"
        });
        assert!(
            repo_left_diagnostic.is_some(),
            "no repo-left diagnostic: {diagnostics:?}"
        );
        assert!(
            repo_left_diagnostic.unwrap().degradation,
            "the repo-left diagnostic must be a degradation, not a check section"
        );
        assert_eq!(
            group.get("h1").unwrap().leftovers().test_repos,
            TestRepos::Unknown
        );
    }

    #[tokio::test]
    async fn perform_update_passes_a_host_that_only_needs_a_reboot() {
        // The carve-out that makes reading the exit code safe at all. zypper
        // exits 102 (`ZYPPER_EXIT_INF_REBOOT_NEEDED`) after patching a kernel —
        // the routine outcome of the thing mtui exists to do. Under a bare
        // `!= 0` rule that host would fail its check, and a check failure hands
        // the rollback every patched host: one host's healthy 102 would remove
        // their issue repos, downgrade them all, and rewrite the report's
        // before/after slots.
        let mut report = crate::reports::SlReport::new(Config::default());
        seed_rrid_and_package(&mut report);
        let packages = report.get_package_list();
        let (t1, h1, patch) = sles_target_with_patch_exit("h1", &packages, 102);
        let (t2, h2, _) = sles_target_with_patch_exit("h2", &packages, 0);
        let mut group = HostsGroup::new(vec![t1, t2], false);

        let res = report
            .perform_update(
                &mut group,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut Vec::new(),
            )
            .await;

        // Not vacuous: the 102 was actually delivered, and to the patch.
        assert!(
            h1.commands().contains(&patch),
            "the patch command must have been dispatched: {:?}",
            h1.commands()
        );
        assert!(
            res.is_ok(),
            "exit 102 is 'reboot needed', not a failure: {res:?}"
        );
        // Nothing was rolled back. The healthy peer is where a false failure
        // shows up as collateral damage, so h2 is asserted **first** and not in
        // a loop, where the first host to fail would hide it. The fixture
        // answers the version probe with a parseable line, so a rollback that
        // did run would render `--oldpackage` here.
        assert!(
            !h2.commands().iter().any(|c| c.contains("--oldpackage")),
            "the healthy peer h2 must not be rolled back on h1's behalf: {:?}",
            h2.commands()
        );
        assert!(
            !h1.commands().iter().any(|c| c.contains("--oldpackage")),
            "h1 must not be rolled back: {:?}",
            h1.commands()
        );
    }

    #[tokio::test]
    async fn perform_update_aggregates_multiple_host_failures_and_keeps_repos() {
        let (t1, _h1) = sles_target_with_exit("h1", "", 104);
        let (t2, _h2) = sles_target_with_exit("h2", "", 104);
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let repo = RecordingRepo::default();
        let report = report_with_rrid();
        let packages = report.get_package_list();

        let res = perform_update(
            &mut group,
            &repo,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await;
        let err = match res {
            Err(UpdateFailure::Check(e, _)) => e,
            other => panic!("multi-host failure returns Err(Check): {other:?}"),
        };
        let msg = err.to_string();
        assert!(
            msg.contains("update failed on h1, h2"),
            "aggregated message names both hosts: {msg}"
        );

        let ops = repo.ops.lock().unwrap().clone();
        assert!(ops.contains(&RepoOp::Add));
        assert!(
            !ops.contains(&RepoOp::Remove),
            "multi-host failure keeps repos: {ops:?}"
        );
    }

    #[tokio::test]
    async fn perform_update_with_rollback_downgrades_on_check_failure() {
        // The mock returns a resolvable version line so the downgrade command
        // renders. The probe must exit 0 (a non-zero probe exit is a dead-probe
        // abort) and `sles_target_with_exit` would apply 104 to it too, so
        // script the probe explicitly.
        let probe = {
            let cmds =
                crate::update_workflow::actions::downgrade::downgrader("15", false, true).unwrap();
            let vars: std::collections::HashMap<&str, &str> =
                [("packages", "pkg-a")].into_iter().collect();
            cmds.render_list_command(&vars).unwrap().unwrap()
        };
        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("zypper", "pkg-a = 1.0-1\n", "", 104, 0))
            .with_response(
                probe,
                CommandLog::new("zypper", "pkg-a = 1.0-1\n", "", 0, 0),
            )
            .with_response(SLES_REPO_ADD, CommandLog::new("", "", "", 0, 0))
            .with_response(SLES_REPO_REMOVAL, CommandLog::new("", "", "", 0, 0));
        let handle = conn.clone();
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        let mut group = HostsGroup::new(vec![t], false);
        let mut report = crate::reports::SlReport::new(Config::default());
        seed_rrid_and_package(&mut report);

        let res = report
            .perform_update(
                &mut group,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut Vec::new(),
            )
            .await;
        assert!(res.is_err(), "check failure surfaces as Err: {res:?}");

        let cmds = handle.commands();
        assert!(
            cmds.iter()
                .any(|c| c.contains("pkg-a") && c.contains("1.0-1")),
            "rollback must issue a downgrade command: {cmds:?}"
        );
    }

    /// The rollback inside a failed `update` counts as update host time,
    /// not cleanup.
    /// Mutation caught: the rollback marking its own origin (`downgrade`).
    #[tokio::test]
    async fn a_failed_updates_rollback_counts_as_update_host_time() {
        use mtui_types::hostlog::{PhaseSeconds, host_time};

        let cmds =
            crate::update_workflow::actions::downgrade::downgrader("15", false, true).unwrap();
        let probe = {
            let vars: std::collections::HashMap<&str, &str> =
                [("packages", "pkg-a")].into_iter().collect();
            cmds.render_list_command(&vars).unwrap().unwrap()
        };
        let downgrade = {
            let specs = quote_args(&["pkg-a=1.0-1"]);
            let vars: std::collections::HashMap<&str, &str> =
                [("packages", "pkg-a"), ("specs", specs.as_str())]
                    .into_iter()
                    .collect();
            cmds.render_command(&vars).unwrap()
        };
        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("zypper", "pkg-a = 1.0-1\n", "", 104, 3))
            .with_response(
                probe,
                CommandLog::new("zypper", "pkg-a = 1.0-1\n", "", 0, 3),
            )
            .with_response(SLES_REPO_ADD, CommandLog::new("", "", "", 0, 3))
            .with_response(SLES_REPO_REMOVAL, CommandLog::new("", "", "", 0, 3))
            .with_response(downgrade, CommandLog::new("rollback", "", "", 0, 5));
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        let mut group = HostsGroup::new(vec![t], false);
        group.mark_origin_all("update");
        let mut report = crate::reports::SlReport::new(Config::default());
        seed_rrid_and_package(&mut report);

        let res = report
            .perform_update(
                &mut group,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut Vec::new(),
            )
            .await;
        assert!(res.is_err(), "check failure surfaces as Err: {res:?}");

        let log = group.get("h1").unwrap().out();
        let rollback = log
            .iter()
            .position(|e| e.command == "rollback")
            .expect("the rollback ran and was logged");
        assert_eq!(log.origin_of(rollback), Some("update"));
        let total: u64 = log.iter().map(|e| e.runtime.unsigned_abs()).sum();
        assert_eq!(
            host_time(log),
            PhaseSeconds {
                update: total,
                ..PhaseSeconds::default()
            }
        );
    }

    /// A SLES host answering every command cleanly while `alice` holds its
    /// operation lock.
    fn sles_target_held_by_alice(hostname: &str) -> (Target, MockConnection) {
        let (t, handle) = sles_target_with_exit(hostname, "", 0);
        let _ = handle
            .clone()
            .with_file(TARGET_LOCK_PATH, b"1700000000:alice:4242:busy".to_vec());
        (t, handle)
    }

    #[tokio::test]
    async fn perform_update_refuses_a_held_lock_without_a_rollback_label() {
        let (t, handle) = sles_target_held_by_alice("h1");
        let mut group = HostsGroup::new(vec![t], false);
        let repo = RecordingRepo::default();

        let res = perform_update(
            &mut group,
            &repo,
            &["pkg-a".to_owned()],
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await;

        let Err(UpdateFailure::LockFailed(e)) = res else {
            panic!("a held lock is LockFailed, not Check: {res:?}");
        };
        let reason = e.to_string();
        assert!(
            reason.contains("Hosts locked: h1: held by alice"),
            "{reason}"
        );
        assert!(
            !reason.contains("left in place"),
            "no prepare ran under --noprepare: {reason}"
        );
        let ops = repo.ops.lock().unwrap().clone();
        assert!(!ops.contains(&RepoOp::Add), "{ops:?}");
        assert!(
            !handle.commands().iter().any(|c| c.contains(":p=42:7")),
            "{:?}",
            handle.commands()
        );
        assert_eq!(
            handle.file_contents(TARGET_LOCK_PATH).as_deref(),
            Some(&b"1700000000:alice:4242:busy"[..]),
            "the foreign lock must be left alone"
        );
    }

    #[tokio::test]
    async fn perform_update_with_rollback_does_not_roll_back_a_lock_failure() {
        let (t, _handle) = sles_target_held_by_alice("h1");
        let mut group = HostsGroup::new(vec![t], false);
        let mut report = crate::reports::SlReport::new(Config::default());
        seed_rrid_and_package(&mut report);
        // An empty package list makes `perform_downgrade` return early, which
        // would let this test pass with the rollback still wired in.
        assert!(!report.get_package_list().is_empty());

        let mut diagnostics = Vec::new();
        let err = report
            .perform_update(
                &mut group,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut diagnostics,
            )
            .await
            .expect_err("a held lock aborts the update");

        assert!(err.to_string().contains("Hosts locked"), "{err}");
        assert!(
            !diagnostics.iter().any(|d| d.text.contains("rollback")),
            "nothing was installed, so no rollback may be attempted or reported: {diagnostics:?}"
        );
    }

    #[tokio::test]
    async fn perform_update_with_rollback_diagnoses_a_rollback_that_also_fails() {
        let (t, _) = sles_target_failing_all_but_the_repo_add("h1", 7);
        // Left out by the update, and its probe would answer: the rollback must
        // neither reach it nor name it.
        let (excluded, excluded_handle) = sles_aarch64_target("h2", "pkg-a = 1.0-1\n");
        let mut report = crate::reports::SlReport::new(Config::default());
        seed_rrid_and_package(&mut report);
        // Patched and restored: the rollback reaches it, and it is not one the
        // rollback failed to restore.
        let (restored, restored_handle, _) =
            sles_target_with_patch_exit("h3", &report.get_package_list(), 0);
        let mut group = HostsGroup::new(vec![t, excluded, restored], false);

        // Confirm the fixture can actually drive the rollback to Err before
        // trusting the assertions below on the combined flow.
        let (t2, _handle2) = sles_target_with_exit("h1", "pkg-a = 1.0-1\n", 104);
        let mut probe_group = HostsGroup::new(vec![t2], false);
        let downgrade_res = perform_downgrade(
            &mut probe_group,
            &report,
            &report.get_package_list(),
            None,
            &mut Vec::new(),
        )
        .await;
        assert!(
            downgrade_res.is_err(),
            "fixture must drive the rollback itself to Err: {downgrade_res:?}"
        );

        let mut diagnostics = Vec::new();
        let res = report
            .perform_update(
                &mut group,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut diagnostics,
            )
            .await;

        let err = res.expect_err("check failure still surfaces");
        assert!(
            !err.to_string().contains("package version probe failed"),
            "returned error must be the original check failure, not the rollback's: {err}"
        );

        let rollback_diagnostics: Vec<_> = diagnostics
            .iter()
            .filter(|d| d.degradation && d.text.contains("automatic rollback"))
            .collect();
        assert_eq!(
            rollback_diagnostics.len(),
            1,
            "exactly one degradation diagnostic about the rollback: {diagnostics:?}"
        );
        // Named after the rollback ran, from the record its failed removal left.
        assert!(
            degradations(&diagnostics).contains(
                &"after the rollback, the test update repositories are still configured on h1 \
                  (remove later with `set_repo --remove`)"
            ),
            "{diagnostics:?}"
        );
        assert_eq!(
            rollback_diagnostics[0].text,
            "the update failed and the automatic rollback also failed \
             (h1: removing repo https://example/repo failed; no downgrade was run); h1 may be \
             left partly updated",
            "the diagnostic names the hosts the rollback did not restore and carries its error"
        );
        assert!(
            restored_handle
                .commands()
                .iter()
                .any(|c| c.contains("--oldpackage")),
            "arms the case: h3 was rolled back: {:?}",
            restored_handle.commands()
        );
        assert!(
            excluded_handle.commands().is_empty(),
            "{:?}",
            excluded_handle.commands()
        );
        assert!(excluded_handle.file_contents(HISTORY_LOG).is_none());
    }

    /// A YUM host in the rollback's scope is sent no downgrade, so the rollback
    /// names it while the SLES peer it restored stays out of the degradation.
    #[tokio::test]
    async fn a_rollback_names_the_yum_host_it_could_not_downgrade() {
        let mut report = crate::reports::SlReport::new(Config::default());
        seed_rrid_and_package(&mut report);
        report.base_mut().update_repos.insert(
            SystemProduct::new("rhel", "8", "x86_64"),
            "https://example/rhel".to_owned(),
        );
        let (sles, sles_handle, _) =
            sles_target_with_patch_exit("h1", &report.get_package_list(), 104);
        let (rhel, rhel_handle) = rhel_target_with_stale_versions("h2").await;
        let mut group = HostsGroup::new(vec![sles, rhel], false);
        let mut diagnostics = Vec::new();

        report
            .perform_update(
                &mut group,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut diagnostics,
            )
            .await
            .expect_err("h1's patch failed its check");

        assert!(
            degradations(&diagnostics).contains(
                &"the update failed and the automatic rollback also failed (h2: no package \
                  version probe for this host's package manager; not downgraded); h2 may be \
                  left partly updated"
            ),
            "{diagnostics:?}"
        );
        assert!(
            sles_handle
                .commands()
                .iter()
                .any(|c| c.contains("--oldpackage")),
            "{:?}",
            sles_handle.commands()
        );
        assert!(downgrade_events(&rhel_handle).is_empty());
    }

    /// A SLES 15.5 host whose every command exits `104` except the update's
    /// repository add: its patch fails its check, and a rollback's version probe
    /// dies on it.
    fn sles_target_failing_all_but_the_repo_add(
        hostname: &str,
        removal_exit: i16,
    ) -> (Target, MockConnection) {
        let conn = MockConnection::new(hostname)
            .with_default(CommandLog::new("zypper", "pkg-a = 1.0-1\n", "", 104, 0))
            .with_response(SLES_REPO_ADD, CommandLog::new("", "", "", 0, 0))
            .with_response(
                SLES_REPO_REMOVAL,
                CommandLog::new("", "", "", removal_exit, 0),
            );
        let handle = conn.clone();
        let mut t = Target::with_connection(hostname, TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        (t, handle)
    }

    /// Every probe in the rollback's scope dies, so it aborts before its
    /// downgrade and writes no downgrade row; a host outside its scope is untouched.
    #[tokio::test]
    async fn a_rollback_whose_every_probe_died_stays_in_its_scope() {
        let (t, handle) = sles_target_failing_all_but_the_repo_add("h1", 0);
        let (excluded, excluded_handle) = sles_aarch64_target("h2", "pkg-a = 1.0-1\n");
        let mut group = HostsGroup::new(vec![t, excluded], false);
        let mut report = crate::reports::SlReport::new(Config::default());
        seed_rrid_and_package(&mut report);
        let mut diagnostics = Vec::new();

        report
            .perform_update(
                &mut group,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut diagnostics,
            )
            .await
            .expect_err("h1's patch failed its check");

        assert!(
            degradations(&diagnostics).contains(
                &"the update failed and the automatic rollback also failed \
                  (h1: package version probe failed); h1 may be left partly updated"
            ),
            "{diagnostics:?}"
        );
        assert!(downgrade_events(&handle).is_empty(), "h1 ran no downgrade");
        assert!(
            excluded_handle.commands().is_empty(),
            "{:?}",
            excluded_handle.commands()
        );
        assert!(excluded_handle.file_contents(HISTORY_LOG).is_none());
    }

    #[tokio::test]
    async fn perform_update_removes_repos_on_success() {
        let (t, _handle) = sles_target("h1", "");
        let mut group = HostsGroup::new(vec![t], false);
        let repo = RecordingRepo::default();
        let report = report_with_rrid();
        let packages = report.get_package_list();

        let res = perform_update(
            &mut group,
            &repo,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await;
        assert!(res.is_ok(), "successful update returns Ok: {res:?}");

        let ops = repo.ops.lock().unwrap().clone();
        assert!(ops.contains(&RepoOp::Add));
        assert!(
            ops.contains(&RepoOp::Remove),
            "on success the repos are removed: {ops:?}"
        );
    }

    #[tokio::test]
    async fn perform_prepare_leaves_an_operators_reservation_in_place() {
        let (t, handle) = sles_target("h1", "");
        let mut group = HostsGroup::new(vec![t], false);
        group.lock("reserved", None).await;
        let reserved = handle.file_contents(TARGET_LOCK_PATH).expect("reserved");

        let res = perform_prepare(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            false,
            false,
            false,
            &mut Vec::new(),
        )
        .await;

        assert!(res.is_ok(), "{res:?}");
        assert_eq!(
            handle.file_contents(TARGET_LOCK_PATH),
            Some(reserved),
            "prepare rewrote or released the reservation"
        );
    }

    #[tokio::test]
    async fn perform_update_leaves_an_operators_reservation_in_place() {
        let conn = MockConnection::new("h1").with_default(CommandLog::new("zypper", "", "", 0, 0));
        let handle = conn.clone();
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        let mut group = HostsGroup::new(vec![t], false);
        group.lock("reserved", None).await;
        let reserved = handle.file_contents(TARGET_LOCK_PATH).expect("reserved");
        let report = report_with_rrid();
        let packages = report.get_package_list();

        let res = perform_update(
            &mut group,
            &RecordingRepo::default(),
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await;

        assert!(res.is_ok(), "{res:?}");
        assert_eq!(
            handle.file_contents(TARGET_LOCK_PATH),
            Some(reserved),
            "update rewrote or released the reservation"
        );
    }

    #[tokio::test]
    async fn perform_update_warns_when_the_operation_lock_does_not_release() {
        // A stranded operation lock does not turn a good update into a failure,
        // but the fan-out's own `LockOutcome` map must still reach a warn.
        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("zypper", "", "", 0, 0))
            .failing_sftp_remove();
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        let mut group = HostsGroup::new(vec![t], false);
        let repo = RecordingRepo::default();
        let report = report_with_rrid();
        let packages = report.get_package_list();

        let (res, logs) = capture_logs(perform_update(
            &mut group,
            &repo,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        ))
        .await;

        assert!(
            res.is_ok(),
            "a stranded lock must not turn a good update into a failure: {res:?}"
        );
        let unlock_line = logs
            .lines()
            .find(|l| l.contains("operation lock did not release"))
            .unwrap_or_else(|| panic!("no unlock-failure warning found: {logs}"));
        assert!(
            unlock_line.contains("h1"),
            "the WARN must name the stranded host: {unlock_line}"
        );
    }

    /// Runs `fut` with this thread's log capture armed, recording each
    /// event's message and fields synchronously into an in-memory buffer,
    /// returning `fut`'s output paired with the joined records.
    ///
    /// The subscriber is **global and installed once**; only the sink is
    /// thread-scoped. `tracing` caches callsite *interest* process-wide, so a
    /// callsite first reached from a thread with no subscriber is cached
    /// `Interest::never()` and stays silent for every later capture — under
    /// `set_default`'s thread-local guard that race made
    /// `downgrade_verdict_withholds_done_when_a_probe_died` fail about one run
    /// in three. Thread-scoping the sink loses nothing: `#[tokio::test]` is
    /// single-threaded.
    ///
    /// **Blast radius, accepted knowingly.** The unfiltered `Registry` reports
    /// no `max_level_hint`, so `LevelFilter::current()` becomes `TRACE` for the
    /// whole lib test binary and every `debug!`/`trace!` evaluates its
    /// arguments before being dropped for want of a sink. Bound the layer with
    /// a `LevelFilter` if the suite ever slows noticeably.
    ///
    /// **The workspace's third copy of the pattern** — see
    /// `mtui-datasources`' `tests/log_capture.rs` (the fullest write-up) and
    /// `mtui-datasources::teregen`'s test module; `mtui-core` gains a fourth in
    /// #404/PR #459. Copies rather than one helper because a `#[cfg(test)]`
    /// module cannot share an integration test's file.
    async fn capture_logs<T>(fut: impl std::future::Future<Output = T>) -> (T, String) {
        install_capture_subscriber();
        CAPTURE_SINK.with(|s| *s.borrow_mut() = Some(Vec::new()));
        let out = fut.await;
        (
            out,
            captured()
                .into_iter()
                .map(|e| e.1)
                .collect::<Vec<_>>()
                .join("\n"),
        )
    }

    /// [`capture_logs`] for a synchronous `f`, each record with its level.
    pub(crate) fn capture_events<T>(f: impl FnOnce() -> T) -> (T, Vec<(tracing::Level, String)>) {
        install_capture_subscriber();
        CAPTURE_SINK.with(|s| *s.borrow_mut() = Some(Vec::new()));
        let out = f();
        (out, captured())
    }

    fn captured() -> Vec<(tracing::Level, String)> {
        CAPTURE_SINK
            .with(|s| s.borrow_mut().take())
            .unwrap_or_default()
    }

    thread_local! {
        /// Buffer for the capture in progress on this thread, or `None` when no
        /// capture is active — events from a thread without one are dropped.
        static CAPTURE_SINK: std::cell::RefCell<Option<Vec<(tracing::Level, String)>>> =
            const { std::cell::RefCell::new(None) };
    }

    /// Install the permissive global subscriber backing [`capture_logs`], once
    /// per test binary. See [`capture_logs`] for why it must be global.
    fn install_capture_subscriber() {
        use std::fmt::Write as _;
        use std::sync::OnceLock;
        use tracing::field::{Field, Visit};
        use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
        use tracing_subscriber::registry::Registry;

        struct CaptureLayer;

        struct MessageVisitor(String);
        impl Visit for MessageVisitor {
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    let _ = write!(self.0, "{value:?}");
                } else {
                    let _ = write!(self.0, " {}={value:?}", field.name());
                }
            }
        }

        impl<S: tracing::Subscriber> Layer<S> for CaptureLayer {
            fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
                CAPTURE_SINK.with(|s| {
                    if let Some(buf) = s.borrow_mut().as_mut() {
                        let mut visitor = MessageVisitor(String::new());
                        event.record(&mut visitor);
                        buf.push((*event.metadata().level(), visitor.0));
                    }
                });
            }
        }

        static ONCE: OnceLock<()> = OnceLock::new();
        ONCE.get_or_init(|| {
            let _ = tracing::subscriber::set_global_default(Registry::default().with(CaptureLayer));
        });
    }

    /// A SLES host holding a foreign operation lock, carrying `cleanup` as
    /// its update script's report after the add.
    async fn foreign_locked_after_add(cleanup: Option<CleanupReport>) -> HostsGroup {
        let foreign = MockConnection::new("h1")
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_file(
                mtui_hosts::TARGET_LOCK_PATH,
                b"1700000000:alice:4242:busy".to_vec(),
            );
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(foreign));
        t.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        report_with_rrid().set_repo(&mut t, RepoOp::Add).await;
        if let Some(cleanup) = cleanup {
            t.note_inline_repo_cleanup(cleanup);
        }
        HostsGroup::new(vec![t], false)
    }

    #[tokio::test]
    async fn remove_test_repos_names_the_error_when_it_cannot_lock() {
        // A foreign lock makes `update_lock` fail on the only host, so the
        // cleanup must warn (naming the error and the remedy) instead.
        let mut group = foreign_locked_after_add(None).await;
        assert_eq!(
            group.get("h1").unwrap().leftovers().test_repos,
            TestRepos::Configured
        );
        let repo = RecordingRepo::default();
        let mut diagnostics = Vec::new();

        let ((), logs) = capture_logs(remove_test_repos(
            &mut group,
            &names(&["h1"]),
            &BTreeSet::new(),
            &repo,
            &mut diagnostics,
        ))
        .await;

        let ops = repo.ops.lock().unwrap().clone();
        assert!(
            !ops.contains(&RepoOp::Remove),
            "cleanup must not run when the lock fails: {ops:?}"
        );
        // The lock failure must reach an MCP caller's tool result too (#543),
        // not only the operator's terminal.
        assert_eq!(
            degradations(&diagnostics),
            [
                "could not lock hosts to remove the test update repositories (Hosts locked: h1: \
                 held by alice since Tuesday, 14.11.2023 22:13 UTC); the test update \
                 repositories are still configured on h1 (remove later with `set_repo --remove`)"
            ]
        );
        // Both the lock error and the remedy must be on the *same* line:
        // `update_lock`'s internal fan-out also WARNs about the foreign-locked
        // host, so a `logs.contains` across every captured line would pass with
        // the error field dropped from this warning.
        let cleanup_line = logs
            .lines()
            .find(|l| l.contains("are still configured on h1"))
            .unwrap_or_else(|| panic!("no cleanup warning found: {logs}"));
        assert!(
            cleanup_line.contains("Hosts locked"),
            "cleanup warning must name the lock error: {cleanup_line}"
        );
        assert!(
            cleanup_line.contains("set_repo --remove"),
            "cleanup warning must name the manual remedy: {cleanup_line}"
        );
    }

    /// The update scripts already removed the repositories, so a failed lock
    /// for the checked removal leaves nothing to name.
    #[tokio::test]
    async fn a_lock_failure_after_the_scripts_removed_the_repositories_names_none() {
        let mut group = foreign_locked_after_add(Some(CleanupReport::Removed)).await;
        let mut diagnostics = Vec::new();

        remove_test_repos(
            &mut group,
            &names(&["h1"]),
            &BTreeSet::new(),
            &RecordingRepo::default(),
            &mut diagnostics,
        )
        .await;

        assert_eq!(
            degradations(&diagnostics),
            [
                "could not lock hosts to remove the test update repositories (Hosts locked: h1: \
                 held by alice since Tuesday, 14.11.2023 22:13 UTC); no host is recorded as \
                 still carrying them"
            ]
        );
    }

    #[tokio::test]
    async fn remove_test_repos_warns_when_the_removal_command_fails_on_a_host() {
        // #409's complaint (a stale test repo) can arise from the removal
        // command failing, not only from a lock failure.
        let conn = MockConnection::new("h1").with_default(CommandLog::new("zypper", "", "", 1, 0));
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        let mut group = HostsGroup::new(vec![t], false);

        let mut report = SlReport::new(Config::default());
        report.base_mut().rrid =
            Some(mtui_types::RequestReviewID::parse("SUSE:Maintenance:42:7").unwrap());
        report.base_mut().update_repos.insert(
            SystemProduct::new("SLES", "15.5", "x86_64"),
            "https://example/repo".to_owned(),
        );

        let mut diagnostics = Vec::new();
        let ((), logs) = capture_logs(remove_test_repos(
            &mut group,
            &names(&["h1"]),
            &BTreeSet::new(),
            &report,
            &mut diagnostics,
        ))
        .await;

        let warn_line = logs
            .lines()
            .find(|l| l.contains("failed to remove the test update repo"))
            .unwrap_or_else(|| panic!("no repo-removal warning found: {logs}"));
        assert!(
            warn_line.contains("h1"),
            "warning must name the host: {warn_line}"
        );
        assert!(
            warn_line.contains("set_repo --remove"),
            "warning must name the manual remedy: {warn_line}"
        );
        // The removal failure must reach an MCP caller's tool result too
        // (#543), not only the operator's terminal.
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert!(
            diagnostics[0].text.contains("h1") && diagnostics[0].text.contains("set_repo --remove"),
            "{:?}",
            diagnostics[0]
        );
    }

    #[tokio::test]
    async fn remove_test_repos_diagnoses_a_masked_rr_failure() {
        // The `rr` fails but the trailing `ref` succeeds — the same masking
        // `Target::last_repo` exists to see through, on the removal side.
        // `host_command_failures` (stderr/exit on the *last* command only)
        // cannot see this; only the aggregated verdict can (#551).
        let conn = MockConnection::new("h1").with_response(
            "zypper -n rr https://example/repo",
            CommandLog::new(
                "zypper -n rr https://example/repo",
                "",
                "Repository not found.",
                1,
                0,
            ),
        );
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        let mut group = HostsGroup::new(vec![t], false);
        let report = report_with_rrid();
        let mut diagnostics = Vec::new();

        remove_test_repos(
            &mut group,
            &names(&["h1"]),
            &BTreeSet::new(),
            &report,
            &mut diagnostics,
        )
        .await;

        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert!(
            diagnostics[0].text.contains("h1") && diagnostics[0].text.contains("set_repo --remove"),
            "{:?}",
            diagnostics[0]
        );
    }

    #[tokio::test]
    async fn remove_test_repos_pushes_a_diagnostic_when_the_unlock_fails() {
        // #543's fifth site: a stranded operation lock on a shared reference
        // host is exactly the kind of trap for the next tester that must reach
        // an MCP caller's tool result, not only the operator's terminal.
        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("zypper", "", "", 0, 0))
            .failing_sftp_remove();
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        let mut group = HostsGroup::new(vec![t], false);
        let repo = RecordingRepo::default();
        let mut diagnostics = Vec::new();

        remove_test_repos(
            &mut group,
            &names(&["h1"]),
            &BTreeSet::new(),
            &repo,
            &mut diagnostics,
        )
        .await;

        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert!(
            diagnostics[0].text.contains("did not release") && diagnostics[0].text.contains("h1"),
            "{:?}",
            diagnostics[0]
        );
    }

    #[tokio::test]
    async fn perform_update_runs_prepare_when_not_noprepare() {
        let (t, handle) = sles_target("h1", "");
        let mut group = HostsGroup::new(vec![t], false);
        let report = report_with_rrid();
        let packages = report.get_package_list();

        // noprepare=false ⇒ the initial prepare install runs before the patch.
        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().allow_removal(),
            &mut Vec::new(),
        )
        .await;
        assert!(res.is_ok(), "successful update returns Ok: {res:?}");

        let cmds = handle.commands();
        assert!(
            cmds.iter().any(|c| c.contains("zypper -n in -y -l")),
            "expected the initial prepare install: {cmds:?}"
        );
        assert!(cmds.iter().any(|c| c.contains(":p=42:7")));
    }

    #[tokio::test]
    async fn perform_update_continues_when_prepare_only_reports_host_noise() {
        // Exit 0 with stderr is host noise, not "prepare could not run"
        // (`host_command_failures` counts any stderr, and
        // `transactional-update` writes progress there on success), so the
        // update must proceed rather than hard-abort.
        let conn =
            MockConnection::new("h1").with_default(CommandLog::new("zypper", "", "warning", 0, 0));
        let handle = conn.clone();
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        let mut group = HostsGroup::new(vec![t], false);
        let repo = RecordingRepo::default();
        let report = report_with_rrid();
        let packages = report.get_package_list();

        let _ = perform_update(
            &mut group,
            &repo,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().allow_removal(),
            &mut Vec::new(),
        )
        .await;

        let ops = repo.ops.lock().unwrap().clone();
        assert!(
            ops.contains(&RepoOp::Add),
            "prepare host noise must not abort the update before the repo add: {ops:?}"
        );
        let cmds = handle.commands();
        assert!(
            cmds.iter().any(|c| c.contains(":p=42:7")),
            "prepare host noise must not stop the patch command from dispatching: {cmds:?}"
        );
    }

    #[tokio::test]
    async fn perform_update_aborts_when_the_prepare_could_not_run() {
        // A foreign lock makes `update_lock` fail before prepare's body runs:
        // "prepare could not run", not "prepare ran and failed", so the update
        // hard-aborts before the lock, the repo add, or the patch command.
        let foreign = MockConnection::new("h1")
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_file(
                mtui_hosts::TARGET_LOCK_PATH,
                b"1700000000:alice:4242:busy".to_vec(),
            );
        let handle = foreign.clone();
        let t = Target::with_connection("h1", TargetState::Enabled, Box::new(foreign));
        let mut group = HostsGroup::new(vec![t], false);
        let repo = RecordingRepo::default();
        let report = report_with_rrid();
        let packages = report.get_package_list();

        let res = perform_update(
            &mut group,
            &repo,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().allow_removal(),
            &mut Vec::new(),
        )
        .await;
        assert!(
            matches!(res, Err(UpdateFailure::Prepare(_))),
            "a prepare that could not run must abort the update: {res:?}"
        );

        let ops = repo.ops.lock().unwrap().clone();
        assert!(
            !ops.contains(&RepoOp::Add),
            "no issue repo must be added when prepare could not run: {ops:?}"
        );
        let cmds = handle.commands();
        assert!(
            !cmds.iter().any(|c| c.contains(":p=42:7")),
            "no patch command must be dispatched when prepare could not run: {cmds:?}"
        );
    }

    #[test]
    fn unlock_failure_message_names_hosts_reasons_and_remedy() {
        // Full-string: pins the shape (no "succeeded", each host named once).
        let msg = unlock_failure_message(
            "install",
            &[
                ("h1".to_owned(), "boom".to_owned()),
                ("h2".to_owned(), "bang".to_owned()),
            ],
        );
        assert_eq!(
            msg,
            "the install operation lock did not release on h1: boom; h2: bang \
             (check with `list_locks` and retry `unlock -t <host>` once the host is reachable)"
        );
        assert!(!msg.contains("succeeded"));
        assert!(
            !msg.contains("unlock --force"),
            "a transport failure is not an ownership problem: {msg}"
        );
    }

    #[tokio::test]
    async fn perform_downgrade_transactional_host_combines_into_one_command() {
        for product in TRANSACTIONAL_PRODUCTS {
            let (t, handle) = transactional_target("h1", product, "pkg-a = 1.0-1\npkg-b = 2.0-1\n");
            let mut group = HostsGroup::new(vec![t], false);

            let res = perform_downgrade(
                &mut group,
                &NoopRepo,
                &["pkg-a".to_owned(), "pkg-b".to_owned()],
                None,
                &mut Vec::new(),
            )
            .await;
            assert!(
                res.is_ok(),
                "{product:?}: a clean downgrade returns Ok: {res:?}"
            );

            let cmds = handle.commands();
            let downgrades: Vec<&String> =
                cmds.iter().filter(|c| c.contains("--oldpackage")).collect();
            assert_eq!(
                downgrades,
                [
                    "LC_ALL=C transactional-update --continue -n pkg in --force-resolution --oldpackage -y \
                     'pkg-a=1.0-1' 'pkg-b=2.0-1'"
                ],
                "{product:?}: one combined transactional downgrade: {cmds:?}"
            );
            // The gate must not withhold the reboot from a succeeded transaction.
            assert!(
                rebooted(&handle),
                "{product:?}: a clean transactional downgrade must still reboot: {:?}",
                handle.fired_commands()
            );
        }
    }

    #[tokio::test]
    async fn perform_prepare_skips_the_reboot_of_a_host_whose_prepare_failed() {
        // The per-host reboot gate: h1 must not reboot into its failed
        // transaction, while healthy h2 still must, or its staged snapshot
        // stays inert.
        let (t1, h1) = slmicro_target("h1", "", 1);
        let (t2, h2) = slmicro_target("h2", "", 0);
        let mut group = HostsGroup::new(vec![t1, t2], false);

        let err = perform_prepare(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            false,
            false,
            false,
            &mut Vec::new(),
        )
        .await
        .expect_err("a failed prepare must not report success");
        // Exact, not `to_string().contains("h1")`: a substring match would also
        // pass if h2 had wrongly joined the failure set, which is half of what
        // this test is about.
        assert_eq!(err.host.as_deref(), Some("h1"), "err: {err}");

        let fired1 = h1.fired_commands();
        assert!(
            !fired1.iter().any(|c| c.contains("systemctl reboot")),
            "h1 failed its prepare and must not be rebooted: {fired1:?}"
        );
        let fired2 = h2.fired_commands();
        assert!(
            fired2.iter().any(|c| c.contains("systemctl reboot")),
            "healthy h2 must still reboot so its snapshot activates: {fired2:?}"
        );
    }

    #[tokio::test]
    async fn perform_prepare_does_not_reboot_a_host_with_nothing_staged() {
        // The reboot map is built from the host's transactional flag and does
        // not know an empty package list dispatched nothing. In the `update`
        // rollback path a reboot would activate whatever the failed update left
        // staged.
        let (t, handle) = slmicro_target("h1", "", 0);
        let mut group = HostsGroup::new(vec![t], false);

        let res = perform_prepare(
            &mut group,
            &NoopRepo,
            &[],
            false,
            false,
            false,
            &mut Vec::new(),
        )
        .await;
        assert!(res.is_ok(), "nothing to prepare is not a failure: {res:?}");

        // The fixture only means anything if nothing was dispatched.
        let cmds = handle.commands();
        assert!(
            !cmds.iter().any(|c| c.contains("transactional-update")),
            "no prepare command should have been dispatched: {cmds:?}"
        );
        let fired = handle.fired_commands();
        assert!(
            !fired.iter().any(|c| c.contains("systemctl reboot")),
            "a host with nothing staged must not be rebooted: {fired:?}"
        );
    }

    /// #396: a host `build_prepare_map` drops (unresolvable release key, so
    /// no command is ever built for it) must fail the prepare BY NAME instead
    /// of riding the group's success while the other host does the work.
    #[tokio::test]
    async fn perform_prepare_fails_a_host_no_command_was_built_for() {
        let (good, good_handle) = slmicro_target("h1", "", 0);
        // h2: enabled but with no parsed system -> workflow_key resolves nothing.
        let bad_conn = MockConnection::new("h2").with_default(CommandLog::new("", "", "", 0, 0));
        let bad_handle = bad_conn.clone();
        let bad = Target::with_connection("h2", TargetState::Enabled, Box::new(bad_conn));
        let mut group = HostsGroup::new(vec![good, bad], false);

        let res = perform_prepare(
            &mut group,
            &NoopRepo,
            &["afterburn".to_owned()],
            false,
            false,
            false,
            &mut Vec::new(),
        )
        .await;

        let err = res.expect_err("the dropped host must fail the flow");
        // A second (h1-blaming) entry would collapse `host` to `None` via the
        // aggregate summary.
        assert_eq!(err.host.as_deref(), Some("h2"), "{err}");
        let msg = err.to_string();
        assert!(
            msg.contains("no prepare command could be built"),
            "cause stated: {msg}"
        );
        // Being both dispatched-to and reported not-installed would be #396's
        // dishonesty inverted.
        assert_eq!(group.get("h2").unwrap().out().first_install(), None);
        assert!(
            bad_handle.commands().is_empty(),
            "{:?}",
            bad_handle.commands()
        );
        assert!(
            good_handle
                .commands()
                .iter()
                .any(|c| c.contains("transactional-update") && c.contains("afterburn")),
            "{:?}",
            good_handle.commands()
        );
    }

    #[tokio::test]
    async fn perform_downgrade_does_not_reboot_a_host_with_nothing_staged() {
        // The probe resolves nothing, so nothing is staged. When this downgrade
        // is the `update` rollback, a reboot would activate whatever the failed
        // update left staged — undoing the update flow's own decision to
        // suppress that reboot.
        let (t, handle) = slmicro_target("h1", "", 0);
        let mut group = HostsGroup::new(vec![t], false);

        let _ = perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            None,
            &mut Vec::new(),
        )
        .await;

        let cmds = handle.commands();
        assert!(
            !cmds.iter().any(|c| c.contains("--oldpackage")),
            "nothing should have been staged: {cmds:?}"
        );
        let fired = handle.fired_commands();
        assert!(
            !fired.iter().any(|c| c.contains("systemctl reboot")),
            "a host with nothing staged must not be rebooted: {fired:?}"
        );
    }

    #[tokio::test]
    async fn perform_prepare_still_reboots_a_host_that_only_wrote_to_stderr() {
        // `transactional-update` writes progress to stderr on a *successful*
        // run, so stderr alone must not gate the reboot: the staged snapshot is
        // healthy and leaving it inert is the quiet no-op from the other
        // direction. (The stderr rule still fails the verdict via
        // `host_command_failures`; that is separate from the action here.)
        let (t, handle) = slmicro_target_with_stderr("h1", "1 issue found. see the log");
        let mut group = HostsGroup::new(vec![t], false);

        let res = perform_prepare(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            false,
            false,
            false,
            &mut Vec::new(),
        )
        .await;
        assert!(res.is_err(), "the stderr verdict is unchanged: {res:?}");
        let fired = handle.fired_commands();
        assert!(
            fired.iter().any(|c| c.contains("systemctl reboot")),
            "a stderr-only host keeps its reboot: {fired:?}"
        );
    }

    #[tokio::test]
    async fn perform_prepare_skips_the_reboot_of_an_exit_zero_lock_message_prepare() {
        // #406: `transactional-update` reported a locked update stack and still
        // exited `0`, which the exit-code half of the reboot gate cannot see
        // and the stderr half deliberately must not (progress on stderr is
        // routine — see the test above). Together the pair is the whole rule:
        // stderr gates nothing, a *recognised marker* on stderr gates the
        // reboot.
        let (t, handle) = slmicro_target_with_stderr("h1", "System management is locked");
        // h2 is clean throughout: it keeps the reboot assertion honest in the
        // positive direction, so an empty `fired` list cannot fake h1's red.
        let (t2, h2) = slmicro_target("h2", "", 0);
        let mut group = HostsGroup::new(vec![t, t2], false);

        let err = perform_prepare(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            false,
            false,
            false,
            &mut Vec::new(),
        )
        .await
        .expect_err("a locked update stack must not report success");
        // The reboot first: it is the consequence the issue is about, so the
        // message assert must not mask it when both regress together.
        let fired = handle.fired_commands();
        assert!(
            !fired.iter().any(|c| c.contains("systemctl reboot")),
            "a host whose prepare reported a locked stack must not be rebooted: {fired:?}"
        );
        let fired2 = h2.fired_commands();
        assert!(
            fired2.iter().any(|c| c.contains("systemctl reboot")),
            "healthy h2 must still reboot so its snapshot activates: {fired2:?}"
        );
        // Exact reason *and* host: the stderr rule in `host_command_failures`
        // fires on this transcript too, so h1 is a candidate to be named twice,
        // which would put `aggregate_failures` in its summary branch where
        // `host` is `None`. `prepare_body` drops its coarse entry for a host
        // the check named, so the specific verdict survives verbatim.
        assert_eq!(err.reason, "update stack locked", "err: {err}");
        assert_eq!(err.host.as_deref(), Some("h1"), "err: {err}");
    }

    /// The prepare command `NoopRepo` dispatches for `pkg-a` on a transactional host.
    const TU_PREPARE_PKG_A: &str = "LC_ALL=C transactional-update --continue -n pkg in -l  pkg-a";

    /// stdout of a live transactional-update 4.8.4 prepare that found nothing to install.
    const TU48_NOOP_STDOUT: &str = "Checking for newer version.\n\
        transactional-update 4.8.4 started\n\
        Options: --continue -n pkg in -l pkg-a\n\
        Separate /var detected.\n\
        2026-11-25 15:07:12 tukit 4.8.4 started\n\
        2026-11-25 15:07:12 Options: -c164 open\n\
        2026-11-25 15:07:12 Using snapshot 164 as base for new snapshot 165.\n\
        2026-11-25 15:07:12 /var/lib/overlay/164/etc\n\
        ID: 165\n\
        2026-11-25 15:07:14 Transaction completed.\n\
        Calling zypper install\n\
        zypper: nothing to update\n\
        2026-11-25 15:07:19 tukit 4.8.4 started\n\
        2026-11-25 15:07:19 Options: abort 165\n\
        2026-11-25 15:07:21 Discarding snapshot 165.\n\
        2026-11-25 15:07:21 Transaction completed.\n\
        transactional-update finished\n";

    /// What 4.8.x writes to stderr when it discards a snapshot, on success and failure alike.
    const TU48_DISCARD_STDERR: &str = "Removing snapshot #165...\n";

    /// A transactional host whose `pkg-a` prepare answers `prepare`, every other command `0`.
    fn transactional_prepare_target(
        hostname: &str,
        (product, version): (&str, &str),
        prepare: CommandLog,
    ) -> (Target, MockConnection) {
        let conn = MockConnection::new(hostname)
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_response(TU_PREPARE_PKG_A, prepare)
            .with_changing_boot_id();
        let handle = conn.clone();
        let mut t = Target::with_connection(hostname, TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new(product, version, "x86_64"),
                BTreeSet::new(),
                true,
            ),
            true,
        );
        (t, handle)
    }

    #[tokio::test]
    async fn perform_prepare_accepts_a_transactional_no_op_that_discarded_its_snapshot() {
        for product in TRANSACTIONAL_PRODUCTS {
            let (t, handle) = transactional_prepare_target(
                "h1",
                product,
                CommandLog::new(
                    TU_PREPARE_PKG_A,
                    TU48_NOOP_STDOUT,
                    TU48_DISCARD_STDERR,
                    0,
                    0,
                ),
            );
            let mut group = HostsGroup::new(vec![t], false);

            let res = perform_prepare(
                &mut group,
                &NoopRepo,
                &["pkg-a".to_owned()],
                false,
                false,
                false,
                &mut Vec::new(),
            )
            .await;

            assert!(
                handle.commands().iter().any(|c| c == TU_PREPARE_PKG_A),
                "{product:?}: the prepare must have dispatched: {:?}",
                handle.commands()
            );
            assert!(
                res.is_ok(),
                "{product:?}: exit 0 with only the discard notice on stderr: {res:?}"
            );
            // The reboot gate never read stderr, so the no-op still reboots, as before.
            assert!(rebooted(&handle), "{product:?}: the reboot is kept");
        }
    }

    #[tokio::test]
    async fn perform_update_reports_no_degradation_for_a_transactional_no_op_prepare() {
        for product in TRANSACTIONAL_PRODUCTS {
            let (t, handle) = transactional_prepare_target(
                "h1",
                product,
                CommandLog::new(
                    TU_PREPARE_PKG_A,
                    TU48_NOOP_STDOUT,
                    TU48_DISCARD_STDERR,
                    0,
                    0,
                ),
            );
            let mut group = HostsGroup::new(vec![t], false);
            let report = transactional_report();
            let packages = report.get_package_list();
            let mut diagnostics = Vec::new();

            let res = perform_update(
                &mut group,
                &report,
                &packages,
                "42",
                "7",
                None,
                UpdateOptions::default().allow_removal(),
                &mut diagnostics,
            )
            .await;

            assert!(res.is_ok(), "{product:?}: {res:?}");
            assert!(
                handle.commands().iter().any(|c| c == TU_PREPARE_PKG_A),
                "{product:?}: the prepare step must have run: {:?}",
                handle.commands()
            );
            assert!(
                diagnostics.is_empty(),
                "{product:?}: a no-op prepare is not a degradation: {diagnostics:?}"
            );
        }
    }

    #[tokio::test]
    async fn perform_prepare_still_fails_a_transactional_install_that_exited_one() {
        for product in TRANSACTIONAL_PRODUCTS {
            let (t, handle) = transactional_prepare_target(
                "h1",
                product,
                CommandLog::new(
                    TU_PREPARE_PKG_A,
                    "Calling zypper install\n",
                    "ERROR: zypper install on /.snapshots/165/snapshot failed with exit code 104!\n\
                     Removing snapshot #165...\n",
                    1,
                    0,
                ),
            );
            let mut group = HostsGroup::new(vec![t], false);

            let err = perform_prepare(
                &mut group,
                &NoopRepo,
                &["pkg-a".to_owned()],
                false,
                false,
                false,
                &mut Vec::new(),
            )
            .await
            .expect_err("a failed install must not report success");

            assert_eq!(err.reason, "prepare command failed", "{product:?}");
            assert_eq!(err.host.as_deref(), Some("h1"), "{product:?}");
            assert!(
                !rebooted(&handle),
                "{product:?}: no reboot into a failed prepare"
            );
        }
    }

    #[tokio::test]
    async fn perform_prepare_still_fails_a_transactional_marker_on_a_clean_exit() {
        for product in TRANSACTIONAL_PRODUCTS {
            let (t, handle) = transactional_prepare_target(
                "h1",
                product,
                CommandLog::new(
                    TU_PREPARE_PKG_A,
                    TU48_NOOP_STDOUT,
                    "System management is locked by the application with pid 4242 (zypper).\n\
                     Removing snapshot #165...\n",
                    0,
                    0,
                ),
            );
            let mut group = HostsGroup::new(vec![t], false);

            let err = perform_prepare(
                &mut group,
                &NoopRepo,
                &["pkg-a".to_owned()],
                false,
                false,
                false,
                &mut Vec::new(),
            )
            .await
            .expect_err("a locked update stack must not report success");

            assert_eq!(err.reason, "update stack locked", "{product:?}");
            assert_eq!(err.host.as_deref(), Some("h1"), "{product:?}");
            assert!(
                !rebooted(&handle),
                "{product:?}: no reboot into a failed prepare"
            );
        }
    }

    #[test]
    fn is_only_discard_notice_accepts_nothing_but_whole_notice_lines() {
        assert!(is_only_discard_notice(""));
        assert!(is_only_discard_notice("Removing snapshot #165...\n"));
        assert!(!is_only_discard_notice(
            "Removing snapshot #165...\nERROR: something else\n"
        ));
        assert!(!is_only_discard_notice("ERROR: something else\n"));
        assert!(!is_only_discard_notice(
            "Removing snapshot #165... failed\n"
        ));
        assert!(!is_only_discard_notice("Removing snapshot #...\n"));
        assert!(!is_only_discard_notice("Removing snapshot #16x...\n"));
    }

    #[tokio::test]
    async fn perform_prepare_still_fails_a_transactional_clean_exit_with_other_stderr() {
        for product in TRANSACTIONAL_PRODUCTS {
            let (t, handle) = transactional_prepare_target(
                "h1",
                product,
                CommandLog::new(
                    TU_PREPARE_PKG_A,
                    TU48_NOOP_STDOUT,
                    "Removing snapshot #165...\nERROR: something else\n",
                    0,
                    0,
                ),
            );
            let mut group = HostsGroup::new(vec![t], false);

            let err = perform_prepare(
                &mut group,
                &NoopRepo,
                &["pkg-a".to_owned()],
                false,
                false,
                false,
                &mut Vec::new(),
            )
            .await
            .expect_err("stderr beyond the discard notice must not be a silent success");

            assert!(
                handle.commands().iter().any(|c| c == TU_PREPARE_PKG_A),
                "{product:?}: the prepare must have dispatched: {:?}",
                handle.commands()
            );
            assert_eq!(err.reason, "prepare command failed", "{product:?}");
            assert_eq!(err.host.as_deref(), Some("h1"), "{product:?}");
        }
    }

    #[tokio::test]
    async fn perform_prepare_keeps_failing_a_read_write_prepare_that_wrote_to_stderr() {
        for product in [("SLES", "15.5"), ("SLES", "16.1")] {
            let conn = MockConnection::new("h1").with_default(CommandLog::new(
                "",
                "",
                TU48_DISCARD_STDERR,
                0,
                0,
            ));
            let handle = conn.clone();
            let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
            t.set_system(
                System::new(
                    SystemProduct::new(product.0, product.1, "x86_64"),
                    BTreeSet::new(),
                    false,
                ),
                false,
            );
            let mut group = HostsGroup::new(vec![t], false);

            let err = perform_prepare(
                &mut group,
                &NoopRepo,
                &["pkg-a".to_owned()],
                false,
                false,
                false,
                &mut Vec::new(),
            )
            .await
            .expect_err("on a zypper host stderr is still a prepare failure");

            assert!(
                handle
                    .commands()
                    .iter()
                    .any(|c| c == "LC_ALL=C zypper -n in -y -l  pkg-a"),
                "{product:?}: the zypper prepare must have dispatched: {:?}",
                handle.commands()
            );
            assert_eq!(err.reason, "prepare command failed", "{product:?}");
            assert_eq!(err.host.as_deref(), Some("h1"), "{product:?}");
        }
    }

    #[tokio::test]
    async fn run_checks_where_never_judges_a_host_outside_the_predicate() {
        // Scoping must happen *before* the check runs: a check calls
        // `log_failed` on its way to `Err`, so a verdict filtered out
        // afterwards has already printed an operator-visible ERROR for a host
        // whose snapshot belongs to another fan-out — once per package on the
        // `--installed-only` path. Both hosts carry the same failing
        // transcript, so only the predicate can separate them.
        let (t1, _h1) = slmicro_target_with_stderr("h1", "System management is locked");
        let (t2, _h2) = slmicro_target_with_stderr("h2", "System management is locked");
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let cmd: BTreeMap<String, String> = ["h1", "h2"]
            .into_iter()
            .map(|h| {
                (
                    h.to_owned(),
                    "LC_ALL=C transactional-update --continue -n pkg in -l  pkg-a".to_owned(),
                )
            })
            .collect();
        group.run(Command::PerHost(cmd)).await;
        let registry = WorkflowRegistry::default();

        let (failures, logs) = capture_logs(async {
            run_checks_where(&group, &registry, Role::Prepare, &mut Vec::new(), |host| {
                host == "h1"
            })
        })
        .await;

        assert_eq!(failures.len(), 1, "only the in-scope host is judged");
        assert_eq!(failures[0].host.as_deref(), Some("h1"));
        assert!(
            logs.contains("h1"),
            "the in-scope host's breadcrumb still fires: {logs}"
        );
        // The assertion a post-filter cannot satisfy: the verdict would be
        // dropped from the list, but `log_failed` would already have named h2.
        assert!(
            !logs.contains("h2"),
            "an out-of-scope host must not be judged, so it must not be logged: {logs}"
        );
    }

    #[tokio::test]
    async fn perform_prepare_names_the_host_of_a_prepare_that_never_ran() {
        // Both prepare checks raise on `-1`, and `host_command_failures` raises
        // on the same exit code, so unless the flow suppresses its coarse entry
        // one host contributes TWO failures, `aggregate_failures` leaves its
        // verbatim branch, and `host` — the field an MCP client reads to know
        // which refhost to look at — collapses to `None`. Keeping that
        // attribution while gaining #406's sharper reason is the point.
        for (product, version, transactional) in [("SL-Micro", "6.0", true), ("rhel", "9", false)] {
            let conn = MockConnection::new("h1")
                .with_default(CommandLog::new("", "", "", -1, 0))
                .with_changing_boot_id();
            let handle = conn.clone();
            let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
            t.set_system(
                System::new(
                    SystemProduct::new(product, version, "x86_64"),
                    BTreeSet::new(),
                    transactional,
                ),
                transactional,
            );
            let mut group = HostsGroup::new(vec![t], false);

            let err = perform_prepare(
                &mut group,
                &NoopRepo,
                &["pkg-a".to_owned()],
                false,
                false,
                false,
                &mut Vec::new(),
            )
            .await
            .expect_err("a prepare that never ran must not report success");

            // The fixture is only meaningful if a prepare really dispatched:
            // a host no command was built for fails by a different name.
            let cmds = handle.commands();
            assert!(
                cmds.iter().any(|c| c.contains("pkg-a")),
                "{product}: a prepare command must have been dispatched: {cmds:?}"
            );
            assert_eq!(err.host.as_deref(), Some("h1"), "{product}: {err}");
            // Exact, not `contains`: "prepare command failed" is
            // `host_command_failures`' coarse wording for this exit code, and
            // the check's sharper verdict must survive *alone*.
            assert_eq!(
                err.reason, "prepare command timed out or failed to run",
                "{product}"
            );
        }
    }

    #[tokio::test]
    async fn perform_downgrade_skips_the_reboot_of_a_failed_transactional_downgrade() {
        // The `("slmicro", true)` check catches only `-1`, so a non-zero
        // combined downgrade exercises the exit-code half of the gate: no
        // reboot into the failed transaction, and the failure is reported
        // rather than leaving a skipped reboot behind an `Ok`.
        let combined_cmd = format!(
            "LC_ALL=C transactional-update --continue -n pkg in --force-resolution --oldpackage -y {}",
            quote_args(&["pkg-a=1.0-1"])
        );
        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("", "pkg-a = 1.0-1\n", "", 0, 0))
            .with_response(
                combined_cmd.clone(),
                CommandLog::new(&combined_cmd, "", "", 1, 0),
            )
            .with_changing_boot_id();
        let handle = conn.clone();
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SL-Micro", "6.0", "x86_64"),
                BTreeSet::new(),
                true,
            ),
            true,
        );
        let mut group = HostsGroup::new(vec![t], false);

        let err = perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            None,
            &mut Vec::new(),
        )
        .await
        .expect_err("a failed combined downgrade must not report success");
        assert_eq!(err.host.as_deref(), Some("h1"));
        // Exact: `contains` would also accept the multi-failure summary, whose
        // text embeds this one.
        assert_eq!(err.reason, "downgrade command failed");

        let fired = handle.fired_commands();
        assert!(
            !fired.iter().any(|c| c.contains("systemctl reboot")),
            "a host whose downgrade failed must not be rebooted: {fired:?}"
        );
    }

    /// Like [`sles_target`] but with a custom exit code for every command. The
    /// recorded command carries `"zypper"` so the update check (which keys on
    /// `stdin.contains("zypper")`) sees a zypper command in `lastin`.
    fn sles_target_with_exit(hostname: &str, stdout: &str, exit: i16) -> (Target, MockConnection) {
        let conn = MockConnection::new(hostname)
            .with_default(CommandLog::new("zypper", stdout, "", exit, 0));
        let handle = conn.clone();
        let mut t = Target::with_connection(hostname, TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        (t, handle)
    }

    /// A [`SetRepo`] recording the sequence of [`RepoOp`]s it received.
    #[derive(Default)]
    struct RecordingRepo {
        ops: std::sync::Mutex<Vec<RepoOp>>,
    }

    #[async_trait::async_trait]
    impl SetRepo for RecordingRepo {
        async fn set_repo(&self, _target: &mut Target, operation: RepoOp) {
            self.ops.lock().unwrap().push(operation);
        }
    }

    // --- report parity: PI and OBS inherit the same flows ------------------

    /// Seeds a report's base with a loaded RRID + one metadata package so
    /// `perform_update` reads a real `$repa`/package list, and a
    /// test repository for each of the products the update tests' hosts carry:
    /// `SLES 15.5 x86_64` ([`sles_target`]) and `SL-Micro 6.0 x86_64` (the
    /// transactional ones). Works for any concrete report via its `base_mut()`.
    fn seed_rrid_and_package(report: &mut dyn TestReport) {
        report.base_mut().rrid =
            Some(mtui_types::RequestReviewID::parse("SUSE:Maintenance:42:7").unwrap());
        report.base_mut().packages.insert(
            "SLES:15".to_owned(),
            [("pkg-a".to_owned(), "2.0-1".to_owned())]
                .into_iter()
                .collect(),
        );
        report.base_mut().update_repos.extend([
            (
                SystemProduct::new("SLES", "15.5", "x86_64"),
                "https://example/repo".to_owned(),
            ),
            (
                SystemProduct::new("SL-Micro", "6.0", "x86_64"),
                "https://example/micro".to_owned(),
            ),
        ]);
    }

    /// The SL report's add of [`seed_rrid_and_package`]'s `SLES 15.5`
    /// repository, for a host scripted to fail every other command that must
    /// still reach the patch.
    const SLES_REPO_ADD: &str = "zypper -n ar -cfGkn 'issue-SLES:15.5:p=42:7' \
                                 https://example/repo 'issue-SLES:15.5:p=42:7'";

    /// The removal of the same repository.
    const SLES_REPO_REMOVAL: &str = "zypper -n rr https://example/repo";

    /// A cancel observed at the entry gate stops before any host work and
    /// reports a cancellation, not a failure.
    #[tokio::test]
    async fn perform_update_entry_gate_reports_cancelled_and_runs_nothing() {
        use crate::reports::PiReport;
        let (t, handle) = sles_target("h1", "");
        let mut group = HostsGroup::new(vec![t], false);
        group.cancel_token().cancel();
        let mut report = PiReport::new(Config::default());
        seed_rrid_and_package(&mut report);

        let err = report
            .perform_update(
                &mut group,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut Vec::new(),
            )
            .await
            .expect_err("a cancelled update reports an error");

        assert!(err.is_cancelled(), "must be flagged as a cancel: {err:?}");
        assert!(
            handle.commands().is_empty(),
            "entry gate must run no host command: {:?}",
            handle.commands()
        );
    }

    /// A cancelled downgrade names what it did not do — a bare "cancelled"
    /// would leave the operator unable to tell which packages moved.
    #[tokio::test]
    async fn a_cancelled_downgrade_names_every_package_not_attempted() {
        let (t, _handle) = sles_target("h1", "");
        let mut group = HostsGroup::new(vec![t], false);
        group.cancel_token().cancel();
        let report = crate::reports::PiReport::new(Config::default());
        let packages = vec!["pkg-a".to_owned(), "pkg-b".to_owned()];

        let err = perform_downgrade(&mut group, &report, &packages, None, &mut Vec::new())
            .await
            .expect_err("a cancelled downgrade reports an error");

        assert!(err.is_cancelled(), "must be flagged as a cancel: {err:?}");
        assert_eq!(
            err.reason,
            "downgrade cancelled before its transaction was sent; not attempted: \
             [pkg-a, pkg-b]; the issue repository was already removed from every host in scope"
        );
    }

    /// A genuine host failure outranks a cancellation: reporting only
    /// "cancelled" would bury a broken host the operator must still act on.
    ///
    /// Both conditions have to hold at once for the rule to be reachable, and
    /// only `--installed` produces that: the probe fails the host by name while
    /// the post-probe checkpoint sets `cancelled`. It is also what pins the
    /// fall-through — an early `return` on the cancel would skip the failure
    /// scan this asserts on.
    #[tokio::test(start_paused = true)]
    async fn prepare_reports_the_host_failure_not_the_cancel() {
        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_response(
                INSTALLED_PROBE.to_owned(),
                CommandLog::new(INSTALLED_PROBE, "", "", 7, 0),
            )
            .with_run_delay(std::time::Duration::from_millis(10))
            .with_changing_boot_id();
        let handle = conn.clone();
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SL-Micro", "6.0", "x86_64"),
                BTreeSet::new(),
                true,
            ),
            true,
        );
        let mut group = HostsGroup::new(vec![t], false);
        // Cancelled while the probe is in flight, so the pre-probe checkpoint
        // lets it run and the post-probe one fires.
        let token = group.cancel_token();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            token.cancel();
        });

        let err = perform_prepare(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            false,
            false,
            true,
            &mut Vec::new(),
        )
        .await
        .expect_err("a dead probe must not report success");

        assert!(
            handle.commands().iter().any(|c| c == INSTALLED_PROBE),
            "the probe must have run: {:?}",
            handle.commands()
        );
        assert!(
            !err.is_cancelled(),
            "the host's own failure must outrank the cancel: {err:?}"
        );
        assert_eq!(err.host.as_deref(), Some("h1"), "err: {err}");
        assert_eq!(err.reason, "package probe failed", "err: {err}");
    }

    /// An uncancelled flow is unaffected: the checkpoints are inert.
    #[tokio::test]
    async fn uncancelled_update_is_unaffected_by_the_checkpoints() {
        use crate::reports::PiReport;
        let (t, handle) = sles_target("h1", "");
        let mut group = HostsGroup::new(vec![t], false);
        let mut report = PiReport::new(Config::default());
        seed_rrid_and_package(&mut report);

        let res = report
            .perform_update(
                &mut group,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut Vec::new(),
            )
            .await;

        assert!(res.is_ok(), "uncancelled update still succeeds: {res:?}");
        assert!(
            !handle.commands().is_empty(),
            "uncancelled update still drives the hosts"
        );
    }

    #[tokio::test]
    async fn pi_report_perform_update_issues_updater_command_with_repa() {
        use crate::reports::PiReport;
        let (t, handle) = sles_target("h1", "");
        let mut group = HostsGroup::new(vec![t], false);
        let mut report = PiReport::new(Config::default());
        seed_rrid_and_package(&mut report);

        let res = report
            .perform_update(
                &mut group,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut Vec::new(),
            )
            .await;
        assert!(res.is_ok(), "PI update succeeds: {res:?}");

        assert!(
            handle.commands().iter().any(|c| c.contains(":p=42:7")),
            "PI must inherit perform_update: {:?}",
            handle.commands()
        );
    }

    #[tokio::test]
    async fn obs_report_perform_update_issues_updater_command_with_repa() {
        use crate::reports::ObsReport;
        let (t, handle) = sles_target("h1", "");
        let mut group = HostsGroup::new(vec![t], false);
        let mut report = ObsReport::new(Config::default());
        seed_rrid_and_package(&mut report);

        let res = report
            .perform_update(
                &mut group,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut Vec::new(),
            )
            .await;
        assert!(res.is_ok(), "OBS update succeeds: {res:?}");

        assert!(
            handle.commands().iter().any(|c| c.contains(":p=42:7")),
            "OBS must inherit perform_update: {:?}",
            handle.commands()
        );
    }

    #[tokio::test]
    async fn pi_report_perform_prepare_installs_in_single_transaction() {
        use crate::reports::PiReport;
        let (t, handle) = sles_target("h1", "");
        let mut group = HostsGroup::new(vec![t], false);
        let report = PiReport::new(Config::default());

        let res = report
            .perform_prepare(
                &mut group,
                &["pkg-a".to_owned(), "pkg-b".to_owned()],
                false,
                false,
                false,
                true,
                &mut Vec::new(),
            )
            .await;
        assert!(res.is_ok(), "PI prepare succeeds: {res:?}");

        assert!(
            handle
                .commands()
                .iter()
                .any(|c| c.contains("zypper -n in -y -l") && c.contains("pkg-a pkg-b")),
            "PI must inherit perform_prepare: {:?}",
            handle.commands()
        );
    }

    #[tokio::test]
    async fn obs_report_perform_downgrade_resolves_version() {
        use crate::reports::ObsReport;
        let (t, handle) = sles_target("h1", "pkg-a = 1.0-1\n");
        let mut group = HostsGroup::new(vec![t], false);
        let report = ObsReport::new(Config::default());

        let res = report
            .perform_downgrade(&mut group, &["pkg-a".to_owned()], true, &mut Vec::new())
            .await;
        assert!(res.is_ok(), "OBS downgrade succeeds: {res:?}");

        assert!(
            handle
                .commands()
                .iter()
                .any(|c| c.contains("pkg-a") && c.contains("1.0-1")),
            "OBS must inherit perform_downgrade: {:?}",
            handle.commands()
        );
    }

    // --- perform_update: repo-add verdict (#551) ---------------------------

    /// A `SLES 15.5` target whose every command fails, for the repo-add
    /// exclusion tests: `run_zypper`'s `ar` fails, its `lr` postcondition
    /// probe also fails (so the repo is genuinely absent, not a collision),
    /// and no patch may reach it either.
    fn sles_target_all_commands_fail(hostname: &str) -> (Target, MockConnection) {
        let conn =
            MockConnection::new(hostname).with_default(CommandLog::new("", "", "boom", 1, 0));
        let handle = conn.clone();
        let mut t = Target::with_connection(hostname, TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        (t, handle)
    }

    #[tokio::test]
    async fn perform_update_excludes_a_host_whose_repo_add_failed() {
        let (h1, h1_handle) = sles_target("h1", "");
        let (h2, h2_handle) = sles_target_all_commands_fail("h2");
        let mut group = HostsGroup::new(vec![h1, h2], false);
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let mut diagnostics = Vec::new();

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut diagnostics,
        )
        .await;

        let Err(UpdateFailure::RepoAdd(e)) = res else {
            panic!("expected a RepoAdd failure naming h2, got {res:?}");
        };
        assert_eq!(e.host.as_deref(), Some("h2"), "{e}");
        assert_eq!(e.completed(), ["h1"], "{e:?}");

        let h2_cmds = h2_handle.commands();
        assert!(
            !h2_cmds
                .iter()
                .any(|c| c.contains("zypper -n in -l -y -t patch")),
            "h2 must never receive the patch: {h2_cmds:?}"
        );
        let h1_cmds = h1_handle.commands();
        assert!(
            h1_cmds
                .iter()
                .any(|c| c.contains("zypper -n in -l -y -t patch")),
            "h1 must still be patched: {h1_cmds:?}"
        );
        assert!(
            diagnostics.iter().any(|d| d.text.contains("h2")),
            "a degradation must name h2: {diagnostics:?}"
        );
        assert!(
            h2_handle.file_contents(TARGET_LOCK_PATH).is_none(),
            "h2's operation lock must be released"
        );
    }

    #[tokio::test]
    async fn an_already_registered_repo_does_not_exclude_the_host() {
        // The documented `update --noprepare` retry: `ar` fails (already
        // exists) but the `lr` probe confirms the repo IS registered, so the
        // host must be patched normally, with no degradation.
        let report = report_with_rrid();
        let ar_cmd = "zypper -n ar -cfGkn 'issue-SLES:15.5:p=42:7' https://example/repo \
                      'issue-SLES:15.5:p=42:7'";
        let lr_cmd = "LC_ALL=C zypper -n lr 'issue-SLES:15.5:p=42:7'";
        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_response(
                ar_cmd,
                CommandLog::new(ar_cmd, "", "Repository already exists.", 4, 0),
            )
            .with_response(
                lr_cmd,
                CommandLog::new(lr_cmd, "URI : https://example/repo\n", "", 0, 0),
            );
        let handle = conn.clone();
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        let mut group = HostsGroup::new(vec![t], false);
        let packages = report.get_package_list();
        let mut diagnostics = Vec::new();

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut diagnostics,
        )
        .await;

        assert!(
            res.is_ok(),
            "an already-registered repo must not fail: {res:?}"
        );
        assert!(
            handle
                .commands()
                .iter()
                .any(|c| c.contains("zypper -n in -l -y -t patch")),
            "h1 must be patched: {:?}",
            handle.commands()
        );
        assert!(
            diagnostics.is_empty(),
            "no degradation for a benign collision: {diagnostics:?}"
        );
    }

    #[tokio::test]
    async fn a_failed_refresh_alone_does_not_exclude_the_host() {
        // `ar` succeeds but the trailing `ref` fails: a degradation, not an
        // exclusion (decision 4 — an unrelated broken third-party repo must
        // not cost the host its patch).
        let report = report_with_rrid();
        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_response(
                "zypper -n ref",
                CommandLog::new("zypper -n ref", "", "boom", 1, 0),
            );
        let handle = conn.clone();
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        let mut group = HostsGroup::new(vec![t], false);
        let packages = report.get_package_list();
        let mut diagnostics = Vec::new();

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut diagnostics,
        )
        .await;

        assert!(
            res.is_ok(),
            "a refresh-only failure must not fail update: {res:?}"
        );
        assert!(
            handle
                .commands()
                .iter()
                .any(|c| c.contains("zypper -n in -l -y -t patch")),
            "h1 must still be patched: {:?}",
            handle.commands()
        );
        assert_eq!(
            degradations(&diagnostics),
            [
                "repository refresh failed on h1 after the test update repository was added; its \
                 metadata, also that of the update's repository, may be stale",
                "repository refresh failed on h1 after the test update repository removal; its \
                 metadata may be stale",
            ]
        );
    }

    #[tokio::test]
    async fn a_failed_read_write_refresh_does_not_end_a_prepare() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        for (testing, after) in [
            (false, "the test update repository removal; its metadata"),
            (
                true,
                "the test update repository was added; its metadata, also that of the update's \
                 repository,",
            ),
        ] {
            let (t1, h1) = read_write_repo_target("h1", &[(READ_WRITE_REFRESH, 4)]);
            let (t2, h2) = read_write_repo_target("h2", &[]);
            let mut group = HostsGroup::new(vec![t1, t2], false);
            let mut diagnostics = Vec::new();

            let res = perform_prepare(
                &mut group,
                &report,
                &packages,
                false,
                testing,
                false,
                &mut diagnostics,
            )
            .await;

            assert!(res.is_ok(), "the repository step worked: {res:?}");
            for h in [&h1, &h2] {
                assert_eq!(zypper_prepares(h).len(), 1, "{:?}", h.commands());
            }
            assert_eq!(
                degradations(&diagnostics),
                [format!(
                    "repository refresh failed on h1 after {after} may be stale"
                )]
            );
        }
    }

    #[tokio::test]
    async fn a_failed_read_write_refresh_does_not_end_a_default_update() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t1, h1) = read_write_repo_target("h1", &[(READ_WRITE_REFRESH, 4)]);
        let (t2, h2) = read_write_repo_target("h2", &[]);
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let mut diagnostics = Vec::new();

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().allow_removal(),
            &mut diagnostics,
        )
        .await;

        assert!(res.is_ok(), "a stale repository ends no update: {res:?}");
        for h in [&h1, &h2] {
            assert_eq!(zypper_prepares(h).len(), 1, "{:?}", h.commands());
            assert!(
                h.commands().contains(&zypper_patch_command(&packages)),
                "{:?}",
                h.commands()
            );
        }
        let refreshes: Vec<&str> = degradations(&diagnostics)
            .into_iter()
            .filter(|d| d.contains("refresh failed"))
            .collect();
        assert_eq!(
            refreshes,
            [
                "repository refresh failed on h1 after the test update repository removal; its \
                 metadata may be stale",
                "repository refresh failed on h1 after the test update repository was added; its \
                 metadata, also that of the update's repository, may be stale",
            ],
            "the prepare's and the cleanup's removal read alike, so they are one line"
        );
    }

    #[tokio::test]
    async fn a_default_update_goes_on_past_a_repository_its_refresh_and_prepare_skipped() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let prepare = format!("LC_ALL=C zypper -n in -y -l  {}", quote_args(&packages));
        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_response(
                READ_WRITE_REFRESH,
                CommandLog::new(READ_WRITE_REFRESH, "", SKIPPED_ERR, 4, 0),
            )
            .with_response(
                prepare.clone(),
                CommandLog::new(&prepare, SKIPPED_OUT, SKIPPED_ERR, 106, 0),
            );
        let (t, h1) = sles15_on("h1", conn);
        let mut group = HostsGroup::new(vec![t], false);
        let mut diagnostics = Vec::new();

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().allow_removal(),
            &mut diagnostics,
        )
        .await;

        assert!(res.is_ok(), "one broken repository ends no update: {res:?}");
        assert_eq!(zypper_prepares(&h1), [prepare]);
        assert!(
            h1.commands().contains(&zypper_patch_command(&packages)),
            "{:?}",
            h1.commands()
        );
        assert_eq!(
            degradations(&diagnostics),
            [
                "repository refresh failed on h1 after the test update repository removal; its \
                 metadata may be stale",
                "zypper skipped repository broken of h1 during the prepare because of an error, \
                 so nothing was installed from there",
                "repository refresh failed on h1 after the test update repository was added; its \
                 metadata, also that of the update's repository, may be stale",
            ]
        );
    }

    #[tokio::test]
    async fn a_newpackage_prepare_is_not_ended_by_an_excluded_hosts_repository_failure() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t1, h1) = sles_target("h1", "");
        let (t2, _) = sles_target_all_commands_fail("h2");
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let mut diagnostics = Vec::new();

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default()
                .noprepare()
                .newpackage()
                .allow_removal(),
            &mut diagnostics,
        )
        .await;

        assert!(matches!(res, Err(UpdateFailure::RepoAdd(_))), "{res:?}");
        assert_eq!(zypper_prepares(&h1).len(), 1, "{:?}", h1.commands());
        assert!(
            !degradations(&diagnostics)
                .iter()
                .any(|d| d.contains("newpackage")),
            "{diagnostics:?}"
        );
    }

    #[tokio::test]
    async fn a_failed_removal_or_transactional_refresh_still_ends_a_prepare() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        for (t1, h1, says) in [
            {
                let (t, h) = read_write_repo_target("h1", &[(SLES_REPO_REMOVAL, 7)]);
                (t, h, "removing repo https://example/repo failed")
            },
            {
                let (t, h) = refresh_failing_target("h1", true, "", 1);
                (t, h, "refreshing repos failed: transactional-update ")
            },
        ] {
            // h2's stale metadata is not what ends the prepare.
            let (t2, h2) = read_write_repo_target("h2", &[(READ_WRITE_REFRESH, 4)]);
            let mut group = HostsGroup::new(vec![t1, t2], false);

            let err = perform_prepare(
                &mut group,
                &report,
                &packages,
                false,
                false,
                false,
                &mut Vec::new(),
            )
            .await
            .expect_err("h1's repository step failed");

            assert_eq!(err.host.as_deref(), Some("h1"), "{err:?}");
            assert!(err.reason.starts_with(says), "{says}: {err:?}");
            for h in [&h1, &h2] {
                assert!(zypper_prepares(h).is_empty(), "{:?}", h.commands());
                assert!(!ran_a_package_command(h), "{:?}", h.commands());
                assert!(h.file_contents(TARGET_LOCK_PATH).is_none());
            }
        }
    }

    #[tokio::test]
    async fn remove_test_repos_tells_a_failed_refresh_from_a_failed_removal() {
        let report = report_with_rrid();
        let (t1, _) = read_write_repo_target("h1", &[(READ_WRITE_REFRESH, 4)]);
        let (t2, _) = read_write_repo_target("h2", &[(SLES_REPO_REMOVAL, 7)]);
        let (t3, _) = refresh_failing_target("h3", true, "", 1);
        let mut group = HostsGroup::new(vec![t1, t2, t3], false);
        let mut diagnostics = Vec::new();

        remove_test_repos(
            &mut group,
            &names(&["h1", "h2", "h3"]),
            &names(&["h3"]),
            &report,
            &mut diagnostics,
        )
        .await;

        assert_eq!(
            degradations(&diagnostics),
            [
                "repository refresh failed on h1 after the test update repository removal; its \
                 metadata may be stale",
                "repository refresh failed on h3 after the test update repository removal; its \
                 metadata may be stale, and a snapshot staged earlier could still have the \
                 repositories and become active at the next reboot (rerun `set_repo --remove` \
                 once the refresh works)",
                "failed to remove the test update repo on h2; remove it manually with \
                 `set_repo --remove`",
            ]
        );
    }

    /// Only a `--newpackage` prepare that failed leaves the add's snapshot
    /// unbooted; after a plain update or a completed prepare the host has rebooted.
    #[tokio::test]
    async fn a_failed_cleanup_refresh_names_a_staged_snapshot_only_after_a_failed_newpackage() {
        const SHORT: &str = "repository refresh failed on h1 after the test update repository \
                             removal; its metadata may be stale";
        const INSTALL: &str = "LC_ALL=C transactional-update --continue -n pkg in -l  pkg-a";
        let report = report_with_rrid();
        let packages = report.get_package_list();
        for (newpackage, install, nth, staged) in [
            (true, 1, 3, true),
            (true, 0, 3, false),
            (false, 0, 2, false),
        ] {
            let conn = MockConnection::new("h1")
                .with_default(CommandLog::new("", "", "", 0, 0))
                .with_response(INSTALL, CommandLog::new(INSTALL, "", "", install, 0))
                .with_response_from(
                    TRANSACTIONAL_REFRESH,
                    nth,
                    CommandLog::new(TRANSACTIONAL_REFRESH, "", "failed", 1, 0),
                )
                .with_changing_boot_id();
            let h1 = conn.clone();
            let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
            t.set_system(
                System::new(
                    SystemProduct::new("SL-Micro", "6.0", "x86_64"),
                    BTreeSet::new(),
                    true,
                ),
                true,
            );
            let mut group = HostsGroup::new(vec![t], false);
            let mut diagnostics = Vec::new();
            let mut options = UpdateOptions::default().noprepare().allow_removal();
            if newpackage {
                options = options.newpackage();
            }

            let res = perform_update(
                &mut group,
                &report,
                &packages,
                "42",
                "7",
                None,
                options,
                &mut diagnostics,
            )
            .await;

            assert!(res.is_ok(), "{res:?}");
            let refreshes = h1
                .commands()
                .iter()
                .filter(|c| *c == TRANSACTIONAL_REFRESH)
                .count();
            assert_eq!(refreshes, nth, "only the cleanup's refresh fails");
            let texts: Vec<&str> = degradations(&diagnostics)
                .into_iter()
                .filter(|d| d.starts_with(SHORT))
                .collect();
            assert_eq!(texts.len(), 1, "{diagnostics:?}");
            assert_eq!(
                texts[0] != SHORT,
                staged,
                "newpackage={newpackage} install={install}: {texts:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_failed_newpackage_stages_nothing_on_a_completed_or_read_write_host() {
        const INSTALL: &str = "LC_ALL=C transactional-update --continue -n pkg in -l  pkg-a";
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let micro = |name: &str, install: i16| {
            let conn = MockConnection::new(name)
                .with_default(CommandLog::new("", "", "", 0, 0))
                .with_response(INSTALL, CommandLog::new(INSTALL, "", "", install, 0))
                .with_response_from(
                    TRANSACTIONAL_REFRESH,
                    3,
                    CommandLog::new(TRANSACTIONAL_REFRESH, "", "failed", 1, 0),
                )
                .with_changing_boot_id();
            let mut t = Target::with_connection(name, TargetState::Enabled, Box::new(conn));
            t.set_system(
                System::new(
                    SystemProduct::new("SL-Micro", "6.0", "x86_64"),
                    BTreeSet::new(),
                    true,
                ),
                true,
            );
            t
        };
        let (t3, h3) = read_write_repo_target(
            "h3",
            &[
                (READ_WRITE_REFRESH, 4),
                ("LC_ALL=C zypper -n in -y -l  pkg-a", 4),
            ],
        );
        let mut group = HostsGroup::new(vec![micro("h1", 1), micro("h2", 0), t3], false);
        let mut diagnostics = Vec::new();

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default()
                .noprepare()
                .newpackage()
                .allow_removal(),
            &mut diagnostics,
        )
        .await;

        assert!(res.is_ok(), "{res:?}");
        assert_eq!(zypper_prepares(&h3).len(), 1, "{:?}", h3.commands());
        let texts = degradations(&diagnostics);
        assert!(
            texts
                .iter()
                .any(|d| d
                    .contains("newpackage prepare after update failed (prepare failed on h1, h3")),
            "{texts:?}"
        );
        let staged: Vec<bool> = ["h1", "h2", "h3"]
            .iter()
            .map(|h| {
                let start = format!(
                    "repository refresh failed on {h} after the test update repository removal; "
                );
                texts
                    .iter()
                    .find(|d| d.starts_with(&start))
                    .unwrap_or_else(|| panic!("{h}: {texts:?}"))
                    .contains("a snapshot staged earlier")
            })
            .collect();
        assert_eq!(staged, [true, false, false], "{texts:?}");
    }

    /// Two update repositories reach h1; the module's add fails, then `failing`
    /// of the undo.
    async fn update_with_a_failed_module_add(
        failing: &[(&str, i16)],
    ) -> (UpdateError, Vec<Diagnostic>) {
        const MODULE_ADD: &str = "zypper -n ar -cfGkn 'issue-sle-module-basesystem:15.5:p=42:7' \
                                  https://example/module \
                                  'issue-sle-module-basesystem:15.5:p=42:7'";
        const MODULE_LISTING: &str =
            "LC_ALL=C zypper -n lr 'issue-sle-module-basesystem:15.5:p=42:7'";
        let mut report = report_with_rrid();
        let module = SystemProduct::new("sle-module-basesystem", "15.5", "x86_64");
        report
            .base_mut()
            .update_repos
            .insert(module.clone(), "https://example/module".to_owned());
        let packages = report.get_package_list();
        let mut scripted = vec![(MODULE_ADD, 4), (MODULE_LISTING, 3)];
        scripted.extend_from_slice(failing);
        let (mut t, h1) = read_write_repo_target("h1", &scripted);
        t.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "x86_64"),
                [module].into_iter().collect(),
                false,
            ),
            false,
        );
        let mut group = HostsGroup::new(vec![t], false);
        let mut diagnostics = Vec::new();

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut diagnostics,
        )
        .await;

        let Err(UpdateFailure::RepoAdd(e)) = res else {
            panic!("h1 is excluded: {res:?}");
        };
        assert!(h1.commands().iter().any(|c| c == SLES_REPO_REMOVAL));
        assert_eq!(resets(&h1), 0, "{:?}", h1.commands());
        (e, diagnostics)
    }

    const MODULE_ADD_FAILED: &str = "adding repo issue-sle-module-basesystem:15.5:p=42:7 failed";

    #[tokio::test]
    async fn a_read_write_host_whose_undo_failed_is_named_as_still_carrying_the_repositories() {
        for (exit, left) in [
            (7, "are still configured on h1 (remove later"),
            (
                -1,
                "may still be configured on h1 (their removal is not confirmed; remove later",
            ),
        ] {
            let (e, diagnostics) =
                update_with_a_failed_module_add(&[(SLES_REPO_REMOVAL, exit)]).await;
            let reason = format!(
                "{MODULE_ADD_FAILED}; undoing the add failed too (removing repo \
                 https://example/repo failed); the test update repositories {left} with \
                 `set_repo --remove`)"
            );
            assert_eq!(e.reason, reason);
            assert_eq!(degradations(&diagnostics), [format!("h1: {reason}")]);
        }
    }

    #[tokio::test]
    async fn a_read_write_undo_whose_refresh_failed_is_no_failed_undo() {
        let (e, _) = update_with_a_failed_module_add(&[(READ_WRITE_REFRESH, 4)]).await;
        assert_eq!(e.reason, MODULE_ADD_FAILED);
    }

    #[tokio::test]
    async fn a_cancel_before_the_patch_names_the_host_whose_undo_failed() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        for (exit, says) in [
            (
                7,
                &[
                    "the update stopped before the patch; the test update repositories are still \
                   configured on h1 (remove later with `set_repo --remove`)",
                ][..],
            ),
            (0, &[][..]),
        ] {
            let token = HostsGroup::new(Vec::new(), false).cancel_token();
            let (t, h1) = sles15_on(
                "h1",
                MockConnection::new("h1")
                    .with_default(CommandLog::new("", "", "", 0, 0))
                    .with_response(SLES_REPO_REMOVAL, CommandLog::new("", "", "", exit, 0))
                    .with_cancel_on_command(READ_WRITE_REFRESH, token.clone()),
            );
            let mut group = HostsGroup::new(vec![t], false);
            group.set_cancel_token(token);
            let mut diagnostics = Vec::new();

            let res = perform_update(
                &mut group,
                &report,
                &packages,
                "42",
                "7",
                None,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut diagnostics,
            )
            .await;

            assert!(matches!(res, Err(UpdateFailure::Cancelled(_))), "{res:?}");
            assert!(h1.commands().iter().any(|c| c == SLES_REPO_REMOVAL));
            assert_eq!(resets(&h1), 0, "{:?}", h1.commands());
            assert_eq!(degradations(&diagnostics), says);
        }
    }

    #[tokio::test]
    async fn a_cancel_before_the_patch_resets_the_transactional_host_whose_undo_failed() {
        // The add's refresh made a snapshot with the repositories the default.
        const REFRESH_FAILED: &str = "refreshing repos failed: transactional-update \
                                      --non-interactive run zypper --gpg-auto-import-keys -n ref";
        let report = report_with_rrid();
        let packages = report.get_package_list();
        for (failing, nth, undo, reset, says) in [
            (
                TRANSACTIONAL_REFRESH,
                2,
                REFRESH_FAILED,
                CommandLog::new(TRANSACTIONAL_ROLLBACK, "", "", 0, 0),
                ": staged snapshot dropped",
            ),
            (
                TRANSACTIONAL_REFRESH,
                2,
                REFRESH_FAILED,
                CommandLog::new(TRANSACTIONAL_ROLLBACK, "", "tukit: lock held", 1, 0),
                ", and `transactional-update -n rollback` failed: a staged snapshot could \
                 remain, and a reboot could activate it",
            ),
            (
                MICRO_REPO_REMOVAL,
                1,
                "removing repo https://example/micro failed",
                CommandLog::new(TRANSACTIONAL_ROLLBACK, "", "", 0, 0),
                ": staged snapshot dropped; the test update repositories are still configured on \
                 h1 (remove later with `set_repo --remove`)",
            ),
        ] {
            let token = HostsGroup::new(Vec::new(), false).cancel_token();
            let conn = MockConnection::new("h1")
                .with_default(CommandLog::new("", "", "", 0, 0))
                .with_response_from(failing, nth, CommandLog::new(failing, "", "failed", 1, 0))
                .with_response(TRANSACTIONAL_ROLLBACK, reset)
                .with_cancel_on_command(TRANSACTIONAL_REFRESH, token.clone());
            let h1 = conn.clone();
            let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
            t.set_system(
                System::new(
                    SystemProduct::new("SL-Micro", "6.0", "x86_64"),
                    BTreeSet::new(),
                    true,
                ),
                true,
            );
            let mut group = HostsGroup::new(vec![t], false);
            group.set_cancel_token(token);
            let mut diagnostics = Vec::new();

            let res = perform_update(
                &mut group,
                &report,
                &packages,
                "42",
                "7",
                None,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut diagnostics,
            )
            .await;

            assert!(matches!(res, Err(UpdateFailure::Cancelled(_))), "{res:?}");
            assert_eq!(
                degradations(&diagnostics),
                [format!(
                    "the update stopped before the patch; undoing the add failed on h1 \
                     ({undo}){says}"
                )]
            );
            assert_eq!(resets(&h1), 1, "{:?}", h1.commands());
            let events = h1.events();
            let at = |event: &MockEvent| events.iter().position(|e| e == event);
            let reset = at(&MockEvent::Command(TRANSACTIONAL_ROLLBACK.to_owned()));
            let unlock = at(&MockEvent::Sftp(MockSftpOp::Remove(
                TARGET_LOCK_PATH.into(),
            )));
            assert!(
                reset.is_some() && reset < unlock,
                "the reset runs under the host's lock: {events:?}"
            );
        }
    }

    #[tokio::test]
    async fn every_host_failing_the_repo_add_aborts_before_the_patch() {
        let (h1, h1_handle) = sles_target_all_commands_fail("h1");
        let (h2, h2_handle) = sles_target_all_commands_fail("h2");
        let mut group = HostsGroup::new(vec![h1, h2], false);
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let mut diagnostics = Vec::new();

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut diagnostics,
        )
        .await;

        assert!(
            matches!(res, Err(UpdateFailure::RepoAdd(_))),
            "expected RepoAdd, got {res:?}"
        );
        for handle in [&h1_handle, &h2_handle] {
            assert!(
                !handle
                    .commands()
                    .iter()
                    .any(|c| c.contains("zypper -n in -l -y -t patch")),
                "no patch may be dispatched anywhere: {:?}",
                handle.commands()
            );
            // The partial add is undone: an `rr` ran on every host.
            assert!(
                handle.commands().iter().any(|c| c.contains(" rr ")),
                "expected a removal fan-out to undo the partial add: {:?}",
                handle.commands()
            );
            assert_eq!(
                resets(handle),
                0,
                "a read-write host has no snapshot to reset: {:?}",
                handle.commands()
            );
            assert!(
                handle.file_contents(TARGET_LOCK_PATH).is_none(),
                "every lock must be released"
            );
        }
    }

    // --- perform_update: the update's repositories do not reach the host ---

    /// [`sles_target`] on `SLES 15.5 aarch64`, which [`report_with_rrid`]'s
    /// x86_64-only repository map does not match.
    fn sles_aarch64_target(hostname: &str, stdout: &str) -> (Target, MockConnection) {
        let (mut t, handle) = sles_target(hostname, stdout);
        t.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "aarch64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        (t, handle)
    }

    /// The `zypper` prepare installs `handle` received.
    fn zypper_prepares(handle: &MockConnection) -> Vec<String> {
        handle
            .commands()
            .into_iter()
            .filter(|c| c.starts_with("LC_ALL=C zypper -n in -y -l"))
            .collect()
    }

    #[tokio::test]
    async fn perform_update_excludes_a_host_no_repository_matches() {
        // No composition, as on a classic OBS report: only the repository map
        // can tell that h2 draws nothing from the update.
        let (h1, h1_handle) = sles_target("h1", "");
        let (h2, h2_handle) = sles_aarch64_target("h2", "");
        let mut group = HostsGroup::new(vec![h1, h2], false);
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let mut diagnostics = Vec::new();

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut diagnostics,
        )
        .await;

        let Err(UpdateFailure::Excluded(e)) = res else {
            panic!("expected an Excluded failure naming h2, got {res:?}");
        };
        assert_eq!(
            e.to_string(),
            "h2: no repository of this update matches the host's products \
             (SLES-15.5.aarch64); it was excluded from the update"
        );
        assert_eq!(
            diagnostics
                .iter()
                .map(|d| d.text.clone())
                .collect::<Vec<_>>(),
            vec![e.to_string()]
        );
        assert!(
            h2_handle.commands().is_empty(),
            "nothing may run on h2: {:?}",
            h2_handle.commands()
        );
        assert_no_lock_taken(&h2_handle, "h2");
        assert!(
            h2_handle.file_contents(HISTORY_LOG).is_none(),
            "h2 must get no update history row"
        );

        let h1_cmds = h1_handle.commands();
        assert!(
            h1_cmds
                .iter()
                .any(|c| c.contains("zypper -n in -l -y -t patch")),
            "h1 must still be patched: {h1_cmds:?}"
        );
        assert!(
            h1_cmds.iter().any(|c| c.contains(" rr ")),
            "h1's test repository must be removed after its update: {h1_cmds:?}"
        );
        assert!(
            h1_handle.file_contents(HISTORY_LOG).is_some(),
            "h1's update must be recorded"
        );
    }

    #[tokio::test]
    async fn every_host_no_repository_matches_stops_before_anything_runs() {
        let (h1, h1_handle) = sles_aarch64_target("h1", "");
        let (h2, h2_handle) = sles_aarch64_target("h2", "");
        let mut group = HostsGroup::new(vec![h1, h2], false);
        let report = report_with_rrid();
        let packages = report.get_package_list();

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().allow_removal(),
            &mut Vec::new(),
        )
        .await;

        let Err(UpdateFailure::Excluded(e)) = res else {
            panic!("expected an Excluded failure naming h1 and h2, got {res:?}");
        };
        assert_eq!(
            e.to_string(),
            "update failed on h1, h2 (h1: no repository of this update matches the host's \
             products (SLES-15.5.aarch64); it was excluded from the update; h2: no repository \
             of this update matches the host's products (SLES-15.5.aarch64); it was excluded \
             from the update)"
        );
        for (handle, host) in [(&h1_handle, "h1"), (&h2_handle, "h2")] {
            assert!(
                handle.commands().is_empty(),
                "nothing may run on {host}, the prepare included: {:?}",
                handle.commands()
            );
            assert_no_lock_taken(handle, host);
        }
    }

    #[tokio::test]
    async fn an_update_with_no_repository_excludes_every_host() {
        let mut report = report_with_rrid();
        report.base_mut().update_repos.clear();
        let (h1, h1_handle) = sles_target("h1", "");
        let (h2, h2_handle) = sles_target("h2", "");
        let mut group = HostsGroup::new(vec![h1, h2], false);
        let packages = report.get_package_list();

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().allow_removal(),
            &mut Vec::new(),
        )
        .await;

        let Err(UpdateFailure::Excluded(e)) = res else {
            panic!("expected an Excluded failure naming h1 and h2, got {res:?}");
        };
        assert_eq!(
            e.to_string(),
            "update failed on h1, h2 (h1: this update has no repository to add; it was \
             excluded from the update; h2: this update has no repository to add; it was \
             excluded from the update)"
        );
        for (handle, host) in [(&h1_handle, "h1"), (&h2_handle, "h2")] {
            assert!(
                handle.commands().is_empty(),
                "nothing may run on {host}: {:?}",
                handle.commands()
            );
            assert_no_lock_taken(handle, host);
        }
    }

    #[tokio::test]
    async fn update_with_no_repository_matching_any_host_does_not_roll_back() {
        // A resolvable version line, so a rollback that did run renders an
        // `--oldpackage` command.
        let report = report_with_rrid();
        let (h1, h1_handle) = sles_aarch64_target("h1", "pkg-a = 1.0-1\n");
        let mut group = HostsGroup::new(vec![h1], false);

        let err = report
            .perform_update(
                &mut group,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut Vec::new(),
            )
            .await
            .expect_err("a host no repository matches must not report an update");

        assert_eq!(
            err.to_string(),
            "h1: no repository of this update matches the host's products \
             (SLES-15.5.aarch64); it was excluded from the update"
        );
        assert!(
            !h1_handle
                .commands()
                .iter()
                .any(|c| c.contains("--oldpackage")),
            "nothing was patched, so nothing may be rolled back: {:?}",
            h1_handle.commands()
        );
    }

    #[tokio::test]
    async fn obs_and_pi_reports_leave_out_a_host_no_repository_matches() {
        use crate::reports::{ObsReport, PiReport};
        let mut obs = ObsReport::new(Config::default());
        seed_rrid_and_package(&mut obs);
        let mut pi = PiReport::new(Config::default());
        seed_rrid_and_package(&mut pi);

        let mut got = Vec::new();
        for report in [&obs as &(dyn TestReport + Sync), &pi] {
            let (h1, h1_handle) = sles_aarch64_target("h1", "");
            let mut group = HostsGroup::new(vec![h1], false);
            let res = report
                .perform_update(
                    &mut group,
                    UpdateOptions::default().noprepare().allow_removal(),
                    &mut Vec::new(),
                )
                .await;
            got.push((res.map_err(|e| e.to_string()), h1_handle.commands()));
        }

        let excluded = "h1: no repository of this update matches the host's products \
                        (SLES-15.5.aarch64); it was excluded from the update"
            .to_owned();
        assert_eq!(
            got,
            vec![
                (Err(excluded.clone()), Vec::new()),
                (Err(excluded), Vec::new())
            ]
        );
    }

    #[tokio::test]
    async fn the_embedded_prepare_skips_a_host_no_repository_matches() {
        // The composition names x86_64 only, so the prepare would keep h2's
        // full list: only the repository map leaves h2 out.
        let mut report = report_with_rrid();
        report.base_mut().composed = HashMap::from([(
            SystemProduct::new("SLES", "15.5", "x86_64"),
            BTreeSet::from(["pkg-a".to_owned()]),
        )]);
        let (h1, h1_handle) = sles_target("h1", "");
        let (h2, h2_handle) = sles_aarch64_target("h2", "");
        let mut group = HostsGroup::new(vec![h1, h2], false);
        let packages = report.get_package_list();

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().allow_removal(),
            &mut Vec::new(),
        )
        .await;

        let Err(UpdateFailure::Excluded(e)) = res else {
            panic!("expected an Excluded failure naming h2, got {res:?}");
        };
        assert_eq!(
            e.to_string(),
            "h2: no repository of this update matches the host's products \
             (SLES-15.5.aarch64); it was excluded from the update"
        );
        assert!(
            h2_handle.commands().is_empty(),
            "h2 must get neither the prepare nor the patch: {:?}",
            h2_handle.commands()
        );
        assert!(
            h2_handle.file_contents(HISTORY_LOG).is_none(),
            "h2 must get no prepare row"
        );

        let h1_cmds = h1_handle.commands();
        let h1_installs = zypper_prepares(&h1_handle);
        assert!(
            h1_installs.len() == 1 && h1_installs[0].ends_with(" pkg-a"),
            "h1 must still be prepared: {h1_cmds:?}"
        );
        assert!(
            h1_cmds
                .iter()
                .any(|c| c.contains("zypper -n in -l -y -t patch")),
            "h1 must still be patched: {h1_cmds:?}"
        );
    }

    #[tokio::test]
    async fn an_unreached_host_without_an_updater_does_not_abort_its_peers() {
        // A host whose system was never read resolves no updater, which fails
        // the whole group's update when the host is not left out first.
        let (h1, h1_handle) = sles_target("h1", "");
        let conn = MockConnection::new("h2").with_default(CommandLog::new("", "", "", 0, 0));
        let h2_handle = conn.clone();
        let h2 = Target::with_connection("h2", TargetState::Enabled, Box::new(conn));
        let mut group = HostsGroup::new(vec![h1, h2], false);
        let report = report_with_rrid();
        let packages = report.get_package_list();

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await;

        let Err(UpdateFailure::Excluded(e)) = res else {
            panic!("expected an Excluded failure naming h2, got {res:?}");
        };
        assert_eq!(
            e.to_string(),
            "h2: its products could not be read; it was excluded from the update"
        );
        assert!(
            h2_handle.commands().is_empty(),
            "{:?}",
            h2_handle.commands()
        );
        assert!(
            h1_handle
                .commands()
                .iter()
                .any(|c| c.contains("zypper -n in -l -y -t patch")),
            "h1 must still be patched: {:?}",
            h1_handle.commands()
        );
    }

    #[tokio::test]
    async fn an_unreached_host_with_a_foreign_lock_does_not_block_its_peers() {
        const FOREIGN: &[u8] = b"1700000000:alice:4242:busy";
        let (h1, h1_handle) = sles_target("h1", "");
        let conn = MockConnection::new("h2")
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_file(TARGET_LOCK_PATH, FOREIGN.to_vec());
        let h2_handle = conn.clone();
        let mut h2 = Target::with_connection("h2", TargetState::Enabled, Box::new(conn));
        h2.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "aarch64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        let mut group = HostsGroup::new(vec![h1, h2], false);
        let report = report_with_rrid();
        let packages = report.get_package_list();

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await;

        let Err(UpdateFailure::Excluded(e)) = res else {
            panic!("expected an Excluded failure naming h2, not a lock refusal, got {res:?}");
        };
        assert_eq!(
            e.to_string(),
            "h2: no repository of this update matches the host's products \
             (SLES-15.5.aarch64); it was excluded from the update"
        );
        assert!(
            h2_handle.commands().is_empty(),
            "{:?}",
            h2_handle.commands()
        );
        assert_eq!(
            h2_handle.file_contents(TARGET_LOCK_PATH).as_deref(),
            Some(FOREIGN),
            "h2's lock is not mtui's to touch"
        );
        assert!(
            h1_handle
                .commands()
                .iter()
                .any(|c| c.contains("zypper -n in -l -y -t patch")),
            "h1 must still be patched: {:?}",
            h1_handle.commands()
        );
    }

    /// The hosts [`repo_unreached`] leaves out are exactly those the add
    /// registers no repository on, for the reason the add records.
    #[tokio::test]
    async fn repo_unreached_agrees_with_what_the_add_does() {
        let (h1, h1_handle) = sles_target("h1", "");
        let (h2, h2_handle) = sles_aarch64_target("h2", "");
        let conn = MockConnection::new("h3").with_default(CommandLog::new("", "", "", 0, 0));
        let h3_handle = conn.clone();
        let h3 = Target::with_connection("h3", TargetState::Enabled, Box::new(conn));
        let handles = [("h1", h1_handle), ("h2", h2_handle), ("h3", h3_handle)];
        let mut group = HostsGroup::new(vec![h1, h2, h3], false);
        let mut no_repository = report_with_rrid();
        no_repository.base_mut().update_repos.clear();

        for report in [report_with_rrid(), no_repository] {
            let unreached =
                repo_unreached(&group, &report, |_| true, "it was excluded from the update");
            let predicted: Vec<String> = unreached.iter().map(ToString::to_string).collect();
            let left_out: Vec<&str> = unreached.iter().filter_map(|e| e.host.as_deref()).collect();
            let before: Vec<usize> = handles.iter().map(|(_, h)| h.commands().len()).collect();

            group.fanout_set_repo(RepoOp::Add, &report, None).await;

            let added_nothing: Vec<&str> = handles
                .iter()
                .zip(&before)
                .filter(|((_, h), n)| {
                    !h.commands()[**n..]
                        .iter()
                        .any(|c| c.starts_with("zypper -n ar"))
                })
                .map(|((host, _), _)| *host)
                .collect();
            assert_eq!(left_out, added_nothing);
            let recorded: Vec<String> = group
                .targets()
                .filter_map(|t| match t.last_repo() {
                    Some(Ok(outcome)) if *outcome != RepoOutcome::Done => Some(format!(
                        "{}: {outcome}; it was excluded from the update",
                        t.hostname()
                    )),
                    _ => None,
                })
                .collect();
            assert_eq!(predicted, recorded);
        }
    }

    #[tokio::test]
    async fn update_newpackage_installs_nothing_on_a_host_no_repository_matches() {
        let (h1, h1_handle) = sles_target("h1", "");
        let (h2, h2_handle) = sles_aarch64_target("h2", "");
        let mut group = HostsGroup::new(vec![h1, h2], false);
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let mut diagnostics = Vec::new();

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default()
                .noprepare()
                .newpackage()
                .allow_removal(),
            &mut diagnostics,
        )
        .await;

        let Err(UpdateFailure::Excluded(e)) = res else {
            panic!("expected an Excluded failure naming h2, got {res:?}");
        };
        assert_eq!(
            e.to_string(),
            "h2: no repository of this update matches the host's products \
             (SLES-15.5.aarch64); it was excluded from the update"
        );
        // No "newpackage prepare after update failed": that prepare never
        // reached h2.
        assert_eq!(
            diagnostics
                .iter()
                .map(|d| d.text.clone())
                .collect::<Vec<_>>(),
            vec![e.to_string()]
        );
        assert!(
            h2_handle.commands().is_empty(),
            "{:?}",
            h2_handle.commands()
        );

        let h1_cmds = h1_handle.commands();
        assert!(
            h1_cmds
                .iter()
                .any(|c| c.contains("zypper -n in -l -y -t patch")),
            "h1 must still be patched: {h1_cmds:?}"
        );
        let h1_installs = zypper_prepares(&h1_handle);
        assert!(
            h1_installs.len() == 1 && h1_installs[0].ends_with(" pkg-a"),
            "h1 must get the newpackage prepare: {h1_cmds:?}"
        );
    }

    // --- perform_prepare --update: the update's repositories do not reach ---

    #[tokio::test]
    async fn testing_prepare_refuses_a_host_no_repository_matches() {
        let (h1, h1_handle) = sles_target("h1", "");
        let (h2, h2_handle) = sles_aarch64_target("h2", "");
        let mut group = HostsGroup::new(vec![h1, h2], false);
        let report = report_with_rrid();

        let err = perform_prepare(
            &mut group,
            &report,
            &report.get_package_list(),
            false,
            true,
            false,
            &mut Vec::new(),
        )
        .await
        .expect_err("a host no repository of the update reached must be named");

        assert_eq!(
            err.to_string(),
            "h2: no repository of this update matches the host's products \
             (SLES-15.5.aarch64); nothing was installed"
        );
        assert!(
            h2_handle.commands().is_empty(),
            "nothing may run on h2: {:?}",
            h2_handle.commands()
        );
        assert_no_lock_taken(&h2_handle, "h2");
        assert!(
            h2_handle.file_contents(HISTORY_LOG).is_none(),
            "nothing was installed on h2, so no row"
        );

        let h1_installs = zypper_prepares(&h1_handle);
        assert!(
            h1_installs.len() == 1 && h1_installs[0].ends_with(" pkg-a"),
            "h1 must still be prepared: {:?}",
            h1_handle.commands()
        );
        assert!(
            h1_handle.file_contents(HISTORY_LOG).is_some(),
            "h1's prepare must be recorded"
        );
    }

    #[tokio::test]
    async fn testing_prepare_with_no_repository_matching_any_host_installs_nothing() {
        let (h1, h1_handle) = sles_aarch64_target("h1", "");
        let (h2, h2_handle) = sles_aarch64_target("h2", "");
        let mut group = HostsGroup::new(vec![h1, h2], false);
        let report = report_with_rrid();

        let err = perform_prepare(
            &mut group,
            &report,
            &report.get_package_list(),
            false,
            true,
            false,
            &mut Vec::new(),
        )
        .await
        .expect_err("a prepare that reached no host's repositories must fail");

        assert_eq!(
            err.to_string(),
            "prepare failed on h1, h2 (h1: no repository of this update matches the host's \
             products (SLES-15.5.aarch64); nothing was installed; h2: no repository of this \
             update matches the host's products (SLES-15.5.aarch64); nothing was installed)"
        );
        for (handle, host) in [(&h1_handle, "h1"), (&h2_handle, "h2")] {
            assert!(
                handle.commands().is_empty(),
                "nothing may run on {host}: {:?}",
                handle.commands()
            );
            assert_no_lock_taken(handle, host);
            assert!(handle.file_contents(HISTORY_LOG).is_none(), "no row");
        }
    }

    #[tokio::test]
    async fn testing_prepare_of_an_update_with_no_repository_installs_nothing() {
        let (h1, h1_handle) = sles_target("h1", "");
        let (h2, h2_handle) = sles_target("h2", "");
        let mut group = HostsGroup::new(vec![h1, h2], false);
        let mut report = report_with_rrid();
        report.base_mut().update_repos.clear();

        let err = perform_prepare(
            &mut group,
            &report,
            &report.get_package_list(),
            false,
            true,
            false,
            &mut Vec::new(),
        )
        .await
        .expect_err("a prepare that added no repository must fail");

        assert_eq!(
            err.to_string(),
            "prepare failed on h1, h2 (h1: this update has no repository to add; nothing was \
             installed; h2: this update has no repository to add; nothing was installed)"
        );
        for (handle, host) in [(&h1_handle, "h1"), (&h2_handle, "h2")] {
            assert!(
                handle.commands().is_empty(),
                "nothing may run on {host}: {:?}",
                handle.commands()
            );
            assert_no_lock_taken(handle, host);
            assert!(
                handle.file_contents(HISTORY_LOG).is_none(),
                "no row on {host}"
            );
        }
    }

    #[tokio::test]
    async fn testing_prepare_skips_an_unreached_host_without_a_preparer() {
        // A transactional host whose system was never read resolves no
        // preparer, which fails the whole prepare when it is not left out first.
        let (h1, h1_handle) = sles_target("h1", "");
        let (h2, h2_handle) = unparsed_transactional_target("h2");
        let mut group = HostsGroup::new(vec![h1, h2], false);
        let report = report_with_rrid();

        let err = perform_prepare(
            &mut group,
            &report,
            &report.get_package_list(),
            false,
            true,
            false,
            &mut Vec::new(),
        )
        .await
        .expect_err("a host whose products were never read must be named");

        assert_eq!(
            err.to_string(),
            "h2: its products could not be read; nothing was installed"
        );
        assert!(
            h2_handle.commands().is_empty(),
            "{:?}",
            h2_handle.commands()
        );
        assert_no_lock_taken(&h2_handle, "h2");
        let h1_installs = zypper_prepares(&h1_handle);
        assert!(
            h1_installs.len() == 1 && h1_installs[0].ends_with(" pkg-a"),
            "h1 must still be prepared: {:?}",
            h1_handle.commands()
        );
    }

    #[tokio::test]
    async fn testing_prepare_skips_an_unreached_host_held_by_another_tester() {
        const FOREIGN: &[u8] = b"1700000000:alice:4242:busy";
        let (h1, h1_handle) = sles_target("h1", "");
        let conn = MockConnection::new("h2")
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_file(TARGET_LOCK_PATH, FOREIGN.to_vec());
        let h2_handle = conn.clone();
        let mut h2 = Target::with_connection("h2", TargetState::Enabled, Box::new(conn));
        h2.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "aarch64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        let mut group = HostsGroup::new(vec![h1, h2], false);
        let report = report_with_rrid();

        let err = perform_prepare(
            &mut group,
            &report,
            &report.get_package_list(),
            false,
            true,
            false,
            &mut Vec::new(),
        )
        .await
        .expect_err("the unreached host must be named, not lock out its peers");

        assert_eq!(
            err.to_string(),
            "h2: no repository of this update matches the host's products \
             (SLES-15.5.aarch64); nothing was installed"
        );
        assert!(
            h2_handle.commands().is_empty(),
            "{:?}",
            h2_handle.commands()
        );
        assert_eq!(
            h2_handle.file_contents(TARGET_LOCK_PATH).as_deref(),
            Some(FOREIGN),
            "h2's lock is not mtui's to touch"
        );
        let h1_installs = zypper_prepares(&h1_handle);
        assert!(
            h1_installs.len() == 1 && h1_installs[0].ends_with(" pkg-a"),
            "h1 must still be prepared: {:?}",
            h1_handle.commands()
        );
    }

    #[tokio::test]
    async fn default_prepare_still_installs_on_a_host_no_repository_matches() {
        // A remove-mode prepare adds no repository, so whether the update's
        // repositories reach a host cannot refuse it there.
        let (h1, h1_handle) = sles_target("h1", "");
        let (h2, h2_handle) = sles_aarch64_target("h2", "");
        let mut group = HostsGroup::new(vec![h1, h2], false);
        let report = report_with_rrid();

        perform_prepare(
            &mut group,
            &report,
            &report.get_package_list(),
            false,
            false,
            false,
            &mut Vec::new(),
        )
        .await
        .expect("a remove-mode prepare refuses no host for its products");

        for handle in [&h1_handle, &h2_handle] {
            let installs = zypper_prepares(handle);
            assert!(
                installs.len() == 1 && installs[0].ends_with(" pkg-a"),
                "every host must be prepared: {:?}",
                handle.commands()
            );
        }
    }

    // --- perform_prepare --update: a refusal survives an early stop --------

    /// The refusal [`sles_aarch64_target`] gets from a `prepare -u` over
    /// [`report_with_rrid`].
    const H2_REFUSED: &str = "h2: no repository of this update matches the host's products \
                              (SLES-15.5.aarch64); nothing was installed";

    /// How many times `err` and `diagnostics` together name the refusal.
    fn times_refused(err: &UpdateError, diagnostics: &[Diagnostic]) -> usize {
        std::iter::once(err.to_string())
            .chain(diagnostics.iter().map(|d| d.text.clone()))
            .map(|text| text.matches("no repository of this update matches").count())
            .sum()
    }

    /// A `prepare -u` over `group` and [`report_with_rrid`] plus `extra` repos.
    async fn testing_prepare(
        group: &mut HostsGroup,
        extra: &[SystemProduct],
    ) -> (UpdateError, Vec<Diagnostic>) {
        let mut report = report_with_rrid();
        for product in extra {
            report
                .base_mut()
                .update_repos
                .insert(product.clone(), format!("https://example/{product}"));
        }
        let mut diagnostics = Vec::new();
        let err = perform_prepare(
            group,
            &report,
            &report.get_package_list(),
            false,
            true,
            false,
            &mut diagnostics,
        )
        .await
        .expect_err("a refused host fails the prepare");
        (err, diagnostics)
    }

    #[tokio::test]
    async fn testing_prepare_names_a_refused_host_once() {
        let (h1, _) = sles_target("h1", "");
        let (h2, _) = sles_aarch64_target("h2", "");
        let mut group = HostsGroup::new(vec![h1, h2], false);

        let (err, diagnostics) = testing_prepare(&mut group, &[]).await;

        assert_eq!(err.to_string(), H2_REFUSED);
        assert_eq!(times_refused(&err, &diagnostics), 1, "{diagnostics:?}");
    }

    /// A transactional `gentoo 1` host: no preparer covers its release, and
    /// [`testing_prepare`] gets a repository for it so it is not refused.
    fn gentoo_target(hostname: &str) -> Target {
        let conn = MockConnection::new(hostname).with_default(CommandLog::new("", "", "", 0, 0));
        let mut t = Target::with_connection(hostname, TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("gentoo", "1", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            true,
        );
        t
    }

    #[tokio::test]
    async fn testing_prepare_names_a_refused_host_when_a_peer_has_no_preparer() {
        let (h2, h2_handle) = sles_aarch64_target("h2", "");
        let mut group = HostsGroup::new(vec![gentoo_target("h1"), h2], false);

        let (err, diagnostics) =
            testing_prepare(&mut group, &[SystemProduct::new("gentoo", "1", "x86_64")]).await;

        assert_eq!(
            err.to_string(),
            format!(
                "prepare failed on h1, h2 (h1: missing preparer (gentoo 1, transactional); \
                 {H2_REFUSED})"
            )
        );
        assert_eq!(times_refused(&err, &diagnostics), 1, "{diagnostics:?}");
        assert!(
            h2_handle.commands().is_empty(),
            "{:?}",
            h2_handle.commands()
        );
    }

    /// Two hosts without a preparer and a refused one: each clause starts with
    /// its own host, so none of them reads as part of another's.
    #[tokio::test]
    async fn testing_prepare_names_every_host_when_two_peers_have_no_preparer() {
        let (h2, _) = sles_aarch64_target("h2", "");
        let mut group = HostsGroup::new(vec![gentoo_target("h1"), h2, gentoo_target("h3")], false);

        let (err, diagnostics) =
            testing_prepare(&mut group, &[SystemProduct::new("gentoo", "1", "x86_64")]).await;

        assert_eq!(
            err.to_string(),
            format!(
                "prepare failed on h1, h2, h3 (h1: missing preparer (gentoo 1, transactional); \
                 h3: missing preparer (gentoo 1, transactional); {H2_REFUSED})"
            )
        );
        assert_eq!(err.host, None, "a summary carries no host");
        assert_eq!(times_refused(&err, &diagnostics), 1, "{diagnostics:?}");
    }

    /// A `SLES 15.5 x86_64` host over `conn`, which [`testing_prepare`]'s
    /// update reaches.
    fn reached_sles(hostname: &str, conn: MockConnection) -> Target {
        let mut t = Target::with_connection(hostname, TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        t
    }

    /// A mock whose operation lock another tester holds.
    fn held_by_alice(hostname: &str) -> MockConnection {
        MockConnection::new(hostname)
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_file(TARGET_LOCK_PATH, b"1700000000:alice:4242:busy".to_vec())
    }

    #[tokio::test]
    async fn testing_prepare_names_a_refused_host_when_a_peer_is_locked() {
        let (h2, h2_handle) = sles_aarch64_target("h2", "");
        let mut group = HostsGroup::new(vec![reached_sles("h1", held_by_alice("h1")), h2], false);

        let (err, diagnostics) = testing_prepare(&mut group, &[]).await;

        assert_eq!(
            err.to_string(),
            format!(
                "prepare failed on h1, h2 (h1: operation lock not taken: held by alice since \
                 Tuesday, 14.11.2023 22:13 UTC; {H2_REFUSED})"
            )
        );
        assert_eq!(times_refused(&err, &diagnostics), 1, "{diagnostics:?}");
        assert!(
            h2_handle.commands().is_empty(),
            "{:?}",
            h2_handle.commands()
        );
    }

    /// A lock that failed for another reason than contention still says it
    /// was the lock.
    #[tokio::test]
    async fn testing_prepare_says_an_unwritable_lockfile_beside_a_refusal_was_the_lock() {
        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_exclusive_write_error(TARGET_LOCK_PATH);
        let (h2, _) = sles_aarch64_target("h2", "");
        let mut group = HostsGroup::new(vec![reached_sles("h1", conn), h2], false);

        let (err, _) = testing_prepare(&mut group, &[]).await;

        assert_eq!(
            err.to_string(),
            format!(
                "prepare failed on h1, h2 (h1: operation lock not taken: sftp error on h1: \
                 scripted exclusive-create failure: /var/lock/mtui.lock; {H2_REFUSED})"
            )
        );
    }

    #[tokio::test]
    async fn testing_prepare_names_an_unreleased_lock_beside_a_refusal() {
        let conn = MockConnection::new("h3")
            .with_default(CommandLog::new("", "", "", 0, 0))
            .failing_sftp_remove();
        let (h2, _) = sles_aarch64_target("h2", "");
        let mut group = HostsGroup::new(
            vec![
                reached_sles("h1", held_by_alice("h1")),
                h2,
                reached_sles("h3", conn),
            ],
            false,
        );

        let (err, _) = testing_prepare(&mut group, &[]).await;

        assert_eq!(
            err.to_string(),
            format!(
                "prepare failed on h1, h2 (h1: operation lock not taken: held by alice since \
                 Tuesday, 14.11.2023 22:13 UTC; the prepare operation lock did not release on \
                 h3: sftp error on h3: scripted sftp_remove failure (check with `list_locks` and \
                 retry `unlock -t <host>` once the host is reachable); {H2_REFUSED})"
            )
        );
    }

    /// With nothing refused, the lock failure is not split per host.
    #[tokio::test]
    async fn testing_prepare_with_nothing_refused_reports_a_lock_as_before() {
        let (h2, _) = sles_target("h2", "");
        let mut group = HostsGroup::new(vec![reached_sles("h1", held_by_alice("h1")), h2], false);

        let (err, diagnostics) = testing_prepare(&mut group, &[]).await;

        assert_eq!(
            err.to_string(),
            "Hosts locked: h1: held by alice since Tuesday, 14.11.2023 22:13 UTC"
        );
        assert_eq!(times_refused(&err, &diagnostics), 0, "{diagnostics:?}");
    }

    #[tokio::test]
    async fn testing_prepare_names_a_refused_host_when_a_peers_repository_add_fails() {
        let (h1, _) = sles_target_all_commands_fail("h1");
        let (h2, h2_handle) = sles_aarch64_target("h2", "");
        let mut group = HostsGroup::new(vec![h1, h2], false);

        let (err, diagnostics) = testing_prepare(&mut group, &[]).await;

        assert_eq!(
            err.to_string(),
            format!(
                "prepare failed on h1, h2 (h1: adding repo issue-SLES:15.5:p=42:7 failed; \
                 {H2_REFUSED})"
            )
        );
        assert_eq!(times_refused(&err, &diagnostics), 1, "{diagnostics:?}");
        assert!(
            h2_handle.commands().is_empty(),
            "{:?}",
            h2_handle.commands()
        );
    }

    // --- the rollback reaches only the hosts the patch was dispatched to ---

    /// Whether `handle`'s history log carries a verified `downgrade` row.
    fn has_downgrade_row(handle: &MockConnection) -> bool {
        handle
            .file_contents(HISTORY_LOG)
            .is_some_and(|b| String::from_utf8_lossy(&b).contains(":downgrade:"))
    }

    /// How many times `handle`'s operation lock was taken: each take is one
    /// exclusive create of the lockfile.
    fn lock_takes(handle: &MockConnection) -> usize {
        handle
            .sftp_ops()
            .iter()
            .filter(|op| {
                matches!(op, MockSftpOp::Write { path, exclusive: true }
                    if path.to_string_lossy() == TARGET_LOCK_PATH)
            })
            .count()
    }

    /// No repository of the update reaches h2, so the update left it out; h1's
    /// patch fails its check and h3's passes. h2 answers a version probe, so a
    /// rollback reaching it would render `--oldpackage` there.
    #[tokio::test]
    async fn the_rollback_never_reaches_a_host_no_repository_matches() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t1, h1, _) = sles_target_with_patch_exit("h1", &packages, 104);
        let (mut t2, h2) = sles_aarch64_target("h2", "pkg-a = 1.0-1\n");
        // Recorded earlier: a downgrade verdict reaching h2 would query it
        // again and rotate this into `before`.
        let mut recorded = mtui_types::package::Package::new("pkg-a");
        recorded.set_after(Some("1.5-1")).unwrap();
        t2.set_packages(vec![recorded]);
        let (t3, h3, _) = sles_target_with_patch_exit("h3", &packages, 0);
        let mut group = HostsGroup::new(vec![t1, t2, t3], false);
        let mut diagnostics = Vec::new();

        let err = report
            .perform_update(
                &mut group,
                UpdateOptions::default().allow_removal(),
                &mut diagnostics,
            )
            .await
            .expect_err("h1's patch failed its check");
        assert_eq!(err.host.as_deref(), Some("h1"), "{err:?}");

        assert!(
            h2.commands().is_empty(),
            "nothing may run on h2: {:?}",
            h2.commands()
        );
        assert_no_lock_taken(&h2, "h2");
        assert!(
            h2.file_contents(HISTORY_LOG).is_none(),
            "h2 gets no history row: {:?}",
            h2.file_contents(HISTORY_LOG)
                .map(|b| String::from_utf8_lossy(&b).into_owned())
        );
        let kept = &group.get("h2").unwrap().packages()[0];
        assert_eq!(kept.before(), None, "{kept:?}");
        assert_eq!(
            kept.after().map(ToString::to_string).as_deref(),
            Some("1.5-1")
        );
        // Both patched hosts roll back, h3 whose patch passed included.
        for (name, handle) in [("h1", &h1), ("h3", &h3)] {
            assert!(
                handle.commands().iter().any(|c| c.contains("--oldpackage")),
                "{name}: {:?}",
                handle.commands()
            );
            assert!(has_downgrade_row(handle), "{name} has no downgrade row");
        }
        assert!(
            !degradations(&diagnostics)
                .iter()
                .any(|d| d.contains("automatic rollback")),
            "the rollback succeeded: {diagnostics:?}"
        );
    }

    /// h1's patch fails its check and h2's passes; the rollback reaches both,
    /// but h2's version probe dies, so only h1 runs a downgrade.
    #[tokio::test]
    async fn the_rollback_writes_a_downgrade_row_only_where_a_downgrade_ran() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t1, h1, _) = sles_target_with_patch_exit("h1", &packages, 104);
        let (t2, h2, probe) = sles_target_with_probe_exit("h2", &packages, 7);
        let mut group = HostsGroup::new(vec![t1, t2], false);

        report
            .perform_update(
                &mut group,
                UpdateOptions::default().allow_removal(),
                &mut Vec::new(),
            )
            .await
            .expect_err("h1's patch failed its check");

        assert!(
            h2.commands().contains(&probe),
            "the rollback reached h2: {:?}",
            h2.commands()
        );
        assert!(
            !h2.commands().iter().any(|c| c.contains("--oldpackage")),
            "{:?}",
            h2.commands()
        );
        assert!(
            h1.commands().iter().any(|c| c.contains("--oldpackage")),
            "{:?}",
            h1.commands()
        );
        assert_eq!(
            downgrade_events(&h1),
            [
                "downgrade-sent:SUSE:Maintenance:42:7:pkg-a",
                "downgrade:SUSE:Maintenance:42:7:pkg-a"
            ]
        );
        assert!(
            downgrade_events(&h2).is_empty(),
            "{:?}",
            downgrade_events(&h2)
        );
    }

    /// h2's test repository failed to register, so the update undid its add,
    /// released its lock and left it out before h1's patch failed its check.
    /// Every command h2 answers fails, so a rollback reaching it would die on
    /// its version probe and name h2 as a host left partly updated; and each
    /// prints a version line, so one reading its stale output would build it
    /// a downgrade.
    #[tokio::test]
    async fn the_rollback_never_reaches_a_host_whose_repo_add_failed() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let group = || {
            let (t1, h1, _) = sles_target_with_patch_exit("h1", &packages, 104);
            let conn = MockConnection::new("h2").with_default(CommandLog::new(
                "",
                "pkg-a = 1.0-1\n",
                "boom",
                1,
                0,
            ));
            let h2 = conn.clone();
            let mut t2 = Target::with_connection("h2", TargetState::Enabled, Box::new(conn));
            t2.set_system(
                System::new(
                    SystemProduct::new("SLES", "15.5", "x86_64"),
                    BTreeSet::new(),
                    false,
                ),
                false,
            );
            (HostsGroup::new(vec![t1, t2], false), h1, h2)
        };

        // What h2 went through up to its exclusion: the update, no rollback.
        let (mut g, _, excluded) = group();
        let res = perform_update(
            &mut g,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut Vec::new(),
        )
        .await;
        assert!(matches!(res, Err(UpdateFailure::Check(..))), "{res:?}");
        assert!(
            excluded.commands().iter().any(|c| c.contains(" rr ")),
            "arms the comparison: the add was undone on h2: {:?}",
            excluded.commands()
        );

        let (mut g, h1, h2) = group();
        let mut diagnostics = Vec::new();
        report
            .perform_update(
                &mut g,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut diagnostics,
            )
            .await
            .expect_err("h1's patch failed its check");

        assert_eq!(h2.commands(), excluded.commands(), "a command reached h2");
        assert_eq!(
            h2.sftp_ops(),
            excluded.sftp_ops(),
            "h2's lock was taken or its history written"
        );
        assert!(downgrade_events(&h2).is_empty());
        assert!(
            h1.commands().iter().any(|c| c.contains("--oldpackage")),
            "{:?}",
            h1.commands()
        );
        assert!(
            !degradations(&diagnostics)
                .iter()
                .any(|d| d.contains("automatic rollback")),
            "the rollback succeeded on the host it reached: {diagnostics:?}"
        );
    }

    /// Two hosts the update left out, each of which would stop a rollback
    /// reaching it before it touched h1: h2's products were never read, so it
    /// resolves no downgrader, and another tester holds h3's lock.
    #[tokio::test]
    async fn the_rollback_is_not_stopped_by_a_host_it_does_not_reach() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t1, h1, _) = sles_target_with_patch_exit("h1", &packages, 104);
        let (t2, h2) = unparsed_transactional_target("h2");
        let (t3, h3) = sles_aarch64_target("h3", "pkg-a = 1.0-1\n");
        let held = b"1700000000:alice:4242:busy".to_vec();
        let _ = h3.clone().with_file(TARGET_LOCK_PATH, held.clone());
        let mut group = HostsGroup::new(vec![t1, t2, t3], false);
        let mut diagnostics = Vec::new();

        report
            .perform_update(
                &mut group,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut diagnostics,
            )
            .await
            .expect_err("h1's patch failed its check");

        assert!(
            !degradations(&diagnostics)
                .iter()
                .any(|d| d.contains("automatic rollback")),
            "{diagnostics:?}"
        );
        assert!(
            h1.commands().iter().any(|c| c.contains("--oldpackage")),
            "{:?}",
            h1.commands()
        );
        assert!(h2.commands().is_empty(), "{:?}", h2.commands());
        assert_eq!(h3.file_contents(TARGET_LOCK_PATH), Some(held));
    }

    /// A host whose patch result is unknown (`-1`) is left out of the rollback,
    /// as [`UpdateFailure::NotRun`] leaves it alone: it may be unreachable, and
    /// its lock would then stop the rollback of h1, or still inside its first
    /// transaction. The degradation names it.
    #[tokio::test]
    async fn the_rollback_leaves_a_host_whose_patch_result_is_unknown_alone() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let group = || {
            let (t1, h1, _) = sles_target_with_patch_exit("h1", &packages, 104);
            let (t2, h2, _) = sles_target_with_patch_exit("h2", &packages, -1);
            (HostsGroup::new(vec![t1, t2], false), h1, h2)
        };

        // What h2 went through up to its patch: the update, no rollback.
        let (mut g, _, unrolled) = group();
        let mut diagnostics = Vec::new();
        let res = perform_update(
            &mut g,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut diagnostics,
        )
        .await;

        let (mut g, h1, h2) = group();
        report
            .perform_update(
                &mut g,
                UpdateOptions::default().noprepare().allow_removal(),
                &mut Vec::new(),
            )
            .await
            .expect_err("h1's patch failed its check");
        assert!(
            h1.commands().iter().any(|c| c.contains("--oldpackage")),
            "{:?}",
            h1.commands()
        );
        assert_eq!(h2.commands(), unrolled.commands(), "a command reached h2");
        assert_eq!(
            h2.sftp_ops(),
            unrolled.sftp_ops(),
            "h2's lock was taken or its history written"
        );

        let Err(UpdateFailure::Check(_, scope)) = res else {
            panic!("h1's failed patch is Check: {res:?}");
        };
        assert_eq!(scope.hosts(), &names(&["h1"]));
        assert_eq!(
            degradations(&diagnostics),
            [
                "update did not complete on h1, h2; rolling it back on h1; not on h2, whose patch \
                 result is unknown; the test update repositories may still be configured on h2 \
                 (their removal is not confirmed; remove later with `set_repo --remove`)"
            ]
        );
    }

    /// The composition refuses transactional h2, and h1's patch fails its
    /// check. A rollback reaching h2 would stage a downgrade there and reboot
    /// it into that snapshot; h1 still gets both.
    #[tokio::test]
    async fn the_rollback_never_reboots_a_transactional_host_the_composition_refused() {
        let x86 = SystemProduct::new("SL-Micro", "6.1", "x86_64");
        let arm = SystemProduct::new("SL-Micro", "6.1", "aarch64");
        let mut report = report_with_rrid();
        report.base_mut().update_repos.extend([
            (x86.clone(), "https://example/micro-x86_64".to_owned()),
            (arm.clone(), "https://example/micro-aarch64".to_owned()),
        ]);
        report.base_mut().composed = [
            (x86.clone(), names(&["pkg-a"])),
            (arm.clone(), names(&["pkg-z"])),
        ]
        .into_iter()
        .collect();
        let packages = report.get_package_list();
        let group = || {
            let patch = slmicro_patch_command();
            let conn = MockConnection::new("h1")
                .with_default(CommandLog::new("", "pkg-a = 1.0-1\n", "", 0, 0))
                .with_response(patch.clone(), CommandLog::new(&patch, "", "", 1, 0))
                .with_changing_boot_id();
            let h1 = conn.clone();
            let mut t1 = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
            t1.set_system(System::new(x86.clone(), BTreeSet::new(), true), true);
            let (t2, h2) = transactional_target_on(
                "h2",
                arm.clone(),
                BTreeSet::new(),
                "pkg-a = 1.0-1\n",
                "",
                0,
            );
            (HostsGroup::new(vec![t1, t2], false), h1, h2)
        };

        let (mut g, unrolled, excluded) = group();
        let res = perform_update(
            &mut g,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().allow_removal(),
            &mut Vec::new(),
        )
        .await;
        assert!(matches!(res, Err(UpdateFailure::Check(..))), "{res:?}");

        let (mut g, h1, h2) = group();
        report
            .perform_update(
                &mut g,
                UpdateOptions::default().allow_removal(),
                &mut Vec::new(),
            )
            .await
            .expect_err("h1's patch failed its check");

        assert!(!rebooted(&h2), "{:?}", h2.fired_commands());
        assert_eq!(h2.commands(), excluded.commands(), "a command reached h2");
        assert_eq!(h2.sftp_ops(), excluded.sftp_ops());
        assert!(
            h1.commands().iter().any(|c| c.contains("--oldpackage")),
            "{:?}",
            h1.commands()
        );
        assert_eq!(
            h1.fired_commands().len(),
            unrolled.fired_commands().len() + 1,
            "the rollback reboots h1 into its downgrade: {:?}",
            h1.fired_commands()
        );
    }

    // --- the removal guard --------------------------------------------------

    /// A complete `zypper -x` dry run whose summary removes `names`.
    fn dry_run_removing(names: &[&str]) -> String {
        let solvables: String = names
            .iter()
            .map(|n| format!("<solvable type=\"package\" name=\"{n}\"/>\n"))
            .collect();
        format!(
            "<?xml version='1.0'?>\n<stream>\n<install-summary>\n<to-remove>\n{solvables}\
             </to-remove>\n</install-summary>\n</stream>\n"
        )
    }

    /// An SLES 15 target that answers `probe` with `stdout`/`exit` and every
    /// other command with `default_stdout`.
    fn target_answering(
        hostname: &str,
        probe: &str,
        stdout: &str,
        exit: i16,
        default_stdout: &str,
    ) -> (Target, MockConnection) {
        let conn = MockConnection::new(hostname)
            .with_default(CommandLog::new("", default_stdout, "", 0, 0))
            .with_response(probe, CommandLog::new(probe, stdout, "", exit, 0))
            .with_changing_boot_id();
        let handle = conn.clone();
        let mut t = Target::with_connection(hostname, TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        (t, handle)
    }

    fn ran(handle: &MockConnection, command: &str) -> bool {
        handle.commands().iter().any(|c| c == command)
    }

    const RM_PROBE: &str = "LC_ALL=C zypper -x -n rm --dry-run libfoo";

    #[tokio::test]
    async fn uninstall_refuses_only_the_host_whose_dry_run_removes_a_protected_package() {
        let (t1, h1) = target_answering(
            "h1",
            RM_PROBE,
            &dry_run_removing(&["libfoo", "zypper"]),
            0,
            "",
        );
        let (t2, h2) = target_answering(
            "h2",
            RM_PROBE,
            &dry_run_removing(&["libfoo", "libfoo-devel"]),
            0,
            "",
        );
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let mut diagnostics = Vec::new();

        let err =
            super::perform_uninstall(&mut group, &["libfoo".to_owned()], false, &mut diagnostics)
                .await
                .expect_err("h1 was refused");

        assert_eq!(err.host.as_deref(), Some("h1"), "{err:?}");
        assert!(
            err.reason.contains("protected package(s) zypper"),
            "{err:?}"
        );
        assert!(err.reason.contains("--allow-removal"), "{err:?}");
        assert_eq!(err.completed(), ["h2".to_owned()]);
        assert!(ran(&h1, RM_PROBE) && ran(&h2, RM_PROBE));
        assert!(
            !ran(&h1, "LC_ALL=C zypper -n rm libfoo"),
            "{:?}",
            h1.commands()
        );
        assert!(
            ran(&h2, "LC_ALL=C zypper -n rm libfoo"),
            "{:?}",
            h2.commands()
        );
        assert!(
            h1.file_contents(HISTORY_LOG).is_none(),
            "h1 ran nothing to record"
        );
        assert!(h2.file_contents(HISTORY_LOG).is_some());
        assert_eq!(
            diagnostics
                .iter()
                .map(|d| d.text.as_str())
                .collect::<Vec<_>>(),
            vec!["h2: the transaction also removes libfoo-devel"]
        );
    }

    #[tokio::test]
    async fn allow_removal_uninstalls_without_a_dry_run() {
        let (t, h) = target_answering(
            "h1",
            RM_PROBE,
            &dry_run_removing(&["libfoo", "zypper"]),
            0,
            "",
        );
        let mut group = HostsGroup::new(vec![t], false);

        super::perform_uninstall(&mut group, &["libfoo".to_owned()], true, &mut Vec::new())
            .await
            .expect("allowed");

        assert_eq!(
            h.commands(),
            vec!["LC_ALL=C zypper -n rm libfoo".to_owned()]
        );
    }

    #[tokio::test]
    async fn uninstalling_a_protected_package_by_name_is_not_a_refusal() {
        let probe = "LC_ALL=C zypper -x -n rm --dry-run libzypp zypper";
        let (t, h) = target_answering(
            "h1",
            probe,
            &dry_run_removing(&["libzypp", "zypper"]),
            0,
            "",
        );
        let mut group = HostsGroup::new(vec![t], false);
        let packages = ["libzypp".to_owned(), "zypper".to_owned()];

        super::perform_uninstall(&mut group, &packages, false, &mut Vec::new())
            .await
            .expect("both were asked for");

        assert!(
            ran(&h, "LC_ALL=C zypper -n rm libzypp zypper"),
            "{:?}",
            h.commands()
        );
    }

    #[tokio::test]
    async fn a_failed_or_unreadable_dry_run_fails_closed() {
        let (t1, h1) = target_answering("h1", RM_PROBE, "", 4, "");
        let (t2, h2) = target_answering("h2", RM_PROBE, "ok", 0, "");
        let mut group = HostsGroup::new(vec![t1, t2], false);

        let err =
            super::perform_uninstall(&mut group, &["libfoo".to_owned()], false, &mut Vec::new())
                .await
                .expect_err("neither dry run can be trusted");

        let text = err.to_string();
        assert!(
            text.contains("exit 4") && text.contains("could not be read"),
            "{text}"
        );
        assert!(err.completed().is_empty());
        for h in [&h1, &h2] {
            assert!(
                !ran(h, "LC_ALL=C zypper -n rm libfoo"),
                "{:?}",
                h.commands()
            );
        }
    }

    fn unchecked_note(host: &str) -> Diagnostic {
        Diagnostic::degradation(format!(
            "{host}: no dry run exists for this host, so what the transaction removes was not \
             checked"
        ))
    }

    const ROOT_SNAPSHOT_PROBE: &str = removal::ROOT_SNAPSHOT_PROBE;
    const TRANSACTIONAL_RM_PROBE: &str = "LC_ALL=C zypper -x -n --no-refresh rm --dry-run libfoo";
    const TRANSACTIONAL_RM: &str = "LC_ALL=C transactional-update -n pkg remove libfoo";

    /// The root snapshot probe's output on a host that booted subvolume
    /// `mounted` while `default` is the btrfs default, laid out as the
    /// SLES 16.1 capture prints it.
    fn snapshot_probe_output(mounted: u64, default: u64) -> String {
        format!(
            "/dev/vda2 / btrfs ro,relatime,discard=async,space_cache=v2,subvolid={mounted},\
             subvol=/@/.snapshots/596/snapshot 0 0\n\
             ID {default} gen 16597 top level 265 path @/.snapshots/596/snapshot\n"
        )
    }

    /// A transactional `product` host answering each `(command, stdout, exit)`
    /// and every other command with an empty success.
    fn transactional_answering(
        product: (&str, &str),
        answers: &[(&str, &str, i16)],
    ) -> (Target, MockConnection) {
        transactional_host("h1", product, "", answers)
    }

    /// A transactional `product` host named `hostname` answering each
    /// `(command, stdout, exit)` and every other command with `default_stdout`.
    fn transactional_host(
        hostname: &str,
        (product, version): (&str, &str),
        default_stdout: &str,
        answers: &[(&str, &str, i16)],
    ) -> (Target, MockConnection) {
        let mut conn = MockConnection::new(hostname)
            .with_default(CommandLog::new("", default_stdout, "", 0, 0))
            .with_changing_boot_id();
        for (command, stdout, exit) in answers {
            conn = conn.with_response(*command, CommandLog::new(*command, *stdout, "", *exit, 0));
        }
        let handle = conn.clone();
        let mut t = Target::with_connection(hostname, TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new(product, version, "x86_64"),
                BTreeSet::new(),
                false,
            ),
            true,
        );
        (t, handle)
    }

    async fn uninstall_libfoo(
        product: (&str, &str),
        answers: &[(&str, &str, i16)],
    ) -> (Result<(), UpdateError>, Vec<String>, Vec<Diagnostic>) {
        let (t, h) = transactional_answering(product, answers);
        let mut group = HostsGroup::new(vec![t], false);
        let mut diagnostics = Vec::new();
        let res =
            super::perform_uninstall(&mut group, &["libfoo".to_owned()], false, &mut diagnostics)
                .await;
        (res, h.commands(), diagnostics)
    }

    #[tokio::test]
    async fn a_transactional_uninstall_on_the_default_snapshot_is_refused_by_its_dry_run() {
        let snapshot = snapshot_probe_output(2494, 2494);
        let removes = dry_run_removing(&["libfoo", "zypper"]);
        for product in TRANSACTIONAL_PRODUCTS {
            let (res, commands, _) = uninstall_libfoo(
                product,
                &[
                    (ROOT_SNAPSHOT_PROBE, &snapshot, 0),
                    (TRANSACTIONAL_RM_PROBE, &removes, 0),
                ],
            )
            .await;

            let err = res.expect_err("the dry run removes zypper").to_string();
            assert!(err.contains("protected package(s) zypper ("), "{err}");
            assert_eq!(
                commands[..2],
                [ROOT_SNAPSHOT_PROBE, TRANSACTIONAL_RM_PROBE],
                "{product:?}"
            );
            assert!(
                !commands.iter().any(|c| c == TRANSACTIONAL_RM),
                "{commands:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_transactional_uninstall_on_the_default_snapshot_reports_its_other_removals() {
        let snapshot = snapshot_probe_output(2494, 2494);
        let removes = dry_run_removing(&["libfoo", "libfoo-tools"]);
        for product in TRANSACTIONAL_PRODUCTS {
            let (res, commands, diagnostics) = uninstall_libfoo(
                product,
                &[
                    (ROOT_SNAPSHOT_PROBE, &snapshot, 0),
                    (TRANSACTIONAL_RM_PROBE, &removes, 0),
                ],
            )
            .await;

            assert!(res.is_ok(), "{product:?}: {res:?}");
            assert_eq!(
                commands[..3],
                [
                    ROOT_SNAPSHOT_PROBE,
                    TRANSACTIONAL_RM_PROBE,
                    TRANSACTIONAL_RM
                ],
                "{product:?}"
            );
            assert_eq!(
                diagnostics,
                vec![Diagnostic::plain(
                    "h1: the transaction also removes libfoo-tools"
                )],
                "{product:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_transactional_uninstall_off_the_default_snapshot_runs_unchecked_and_says_why() {
        // Constructed, not captured: no pending-snapshot host was found.
        let snapshot = snapshot_probe_output(2494, 2600);
        let removes = dry_run_removing(&["libfoo", "zypper"]);
        for product in TRANSACTIONAL_PRODUCTS {
            let (res, commands, diagnostics) = uninstall_libfoo(
                product,
                &[
                    (ROOT_SNAPSHOT_PROBE, &snapshot, 0),
                    (TRANSACTIONAL_RM_PROBE, &removes, 0),
                ],
            )
            .await;

            assert!(res.is_ok(), "{product:?}: {res:?}");
            assert_eq!(
                commands[..2],
                [ROOT_SNAPSHOT_PROBE, TRANSACTIONAL_RM],
                "{product:?}"
            );
            assert_eq!(
                diagnostics,
                vec![Diagnostic::degradation(
                    "h1: the booted snapshot (subvolume 2494) is not the default one \
                     (subvolume 2600), and a dry run there is not known to read what the \
                     transaction starts from, so what the transaction removes was not checked"
                )],
                "{product:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_transactional_uninstall_whose_snapshot_cannot_be_read_runs_unchecked_and_says_why() {
        let removes = dry_run_removing(&["libfoo", "zypper"]);
        let lowercase_id = snapshot_probe_output(2494, 2494).replace("ID 2494", "id 2494");
        for (stdout, exit, why) in [
            ("", 1, "the check exited 1"),
            (
                "/dev/vda2 / btrfs ro,relatime 0 0\nID 2494 gen 1 top level 265 path x\n",
                0,
                "the root mount names no subvolume id",
            ),
            (
                lowercase_id.as_str(),
                0,
                "0 default subvolume ids were printed",
            ),
        ] {
            let (res, commands, diagnostics) = uninstall_libfoo(
                ("SL-Micro", "6.0"),
                &[
                    (ROOT_SNAPSHOT_PROBE, stdout, exit),
                    (TRANSACTIONAL_RM_PROBE, &removes, 0),
                ],
            )
            .await;

            assert!(res.is_ok(), "{why}: {res:?}");
            assert_eq!(
                commands[..2],
                [ROOT_SNAPSHOT_PROBE, TRANSACTIONAL_RM],
                "{why}"
            );
            assert_eq!(
                diagnostics,
                vec![Diagnostic::degradation(format!(
                    "h1: whether the booted snapshot is the default one could not be read \
                     ({why}), so what the transaction removes was not checked"
                ))],
            );
        }
    }

    const TRANSACTIONAL_IN_PROBE: &str =
        "LC_ALL=C zypper -x -n --no-refresh in --dry-run -y -l libfoo";
    const TRANSACTIONAL_IN: &str = "LC_ALL=C transactional-update -n pkg install libfoo";

    async fn install_libfoo(
        product: (&str, &str),
        answers: &[(&str, &str, i16)],
    ) -> (Result<(), UpdateError>, MockConnection, Vec<Diagnostic>) {
        let (t, h) = transactional_answering(product, answers);
        let mut group = HostsGroup::new(vec![t], false);
        let mut diagnostics = Vec::new();
        let res =
            super::perform_install(&mut group, &["libfoo".to_owned()], false, &mut diagnostics)
                .await;
        (res, h, diagnostics)
    }

    #[tokio::test]
    async fn a_transactional_install_on_the_default_snapshot_is_judged_by_its_dry_run() {
        let snapshot = snapshot_probe_output(2494, 2494);
        for product in TRANSACTIONAL_PRODUCTS {
            let removes = dry_run_removing(&["glibc"]);
            let (res, h, _) = install_libfoo(
                product,
                &[
                    (ROOT_SNAPSHOT_PROBE, &snapshot, 0),
                    (TRANSACTIONAL_IN_PROBE, &removes, 0),
                ],
            )
            .await;
            let err = res.expect_err("the dry run removes glibc");
            assert_eq!(err.host.as_deref(), Some("h1"), "{product:?}: {err:?}");
            assert!(
                err.reason.contains("protected package(s) glibc ("),
                "{err:?}"
            );
            assert_eq!(
                h.commands(),
                [ROOT_SNAPSHOT_PROBE, TRANSACTIONAL_IN_PROBE],
                "{product:?}"
            );
            assert!(!rebooted(&h), "{product:?}: {:?}", h.fired_commands());

            let clean = dry_run_removing(&[]);
            let (res, h, diagnostics) = install_libfoo(
                product,
                &[
                    (ROOT_SNAPSHOT_PROBE, &snapshot, 0),
                    (TRANSACTIONAL_IN_PROBE, &clean, 0),
                ],
            )
            .await;
            assert!(res.is_ok(), "{product:?}: {res:?}");
            assert_eq!(
                h.commands()[..3],
                [
                    ROOT_SNAPSHOT_PROBE,
                    TRANSACTIONAL_IN_PROBE,
                    TRANSACTIONAL_IN
                ],
                "{product:?}"
            );
            assert!(diagnostics.is_empty(), "{product:?}: {diagnostics:?}");
        }
    }

    #[tokio::test]
    async fn a_transactional_install_off_the_default_snapshot_runs_unchecked_and_says_why() {
        // mtui-hosts' `slmicro61_root_pending.txt` capture.
        let pending = "/dev/vda3 / btrfs ro,seclabel,relatime,discard=async,space_cache=v2,subvolid=3580,subvol=/@/.snapshots/184/snapshot 0 0\n\
        ID 3898 gen 330976 top level 257 path @/.snapshots/185/snapshot\n";
        let removes = dry_run_removing(&["glibc"]);
        for product in TRANSACTIONAL_PRODUCTS {
            let (res, h, diagnostics) = install_libfoo(
                product,
                &[
                    (ROOT_SNAPSHOT_PROBE, pending, 0),
                    (TRANSACTIONAL_IN_PROBE, &removes, 0),
                ],
            )
            .await;

            assert!(res.is_ok(), "{product:?}: {res:?}");
            assert_eq!(
                h.commands()[..2],
                [ROOT_SNAPSHOT_PROBE, TRANSACTIONAL_IN],
                "{product:?}"
            );
            assert_eq!(
                diagnostics,
                vec![Diagnostic::degradation(
                    "h1: the booted snapshot (subvolume 3580) is not the default one \
                     (subvolume 3898), and a dry run there is not known to read what the \
                     transaction starts from, so what the transaction removes was not checked"
                )],
                "{product:?}"
            );
        }
    }

    #[tokio::test]
    async fn an_install_whose_dry_run_stops_at_a_problem_is_refused_in_any_language() {
        let snapshot = snapshot_probe_output(2494, 2494);
        let problem = |word: &str| {
            format!(
                "<?xml version='1.0'?>\n<stream>\n<prompt id=\"1\">\n\
                 <description>{word}: nothing provides 'bar' needed by libfoo</description>\n\
                 </prompt>\n</stream>\n"
            )
        };
        let probe = "zypper -x -n --no-refresh in --dry-run -y -l libfoo";
        for product in TRANSACTIONAL_PRODUCTS {
            let (res, h, _) = install_libfoo(
                product,
                &[
                    (ROOT_SNAPSHOT_PROBE, &snapshot, 0),
                    (probe, &problem("Problème "), 4),
                    (&format!("LC_ALL=C {probe}"), &problem("Problem"), 4),
                ],
            )
            .await;
            res.expect_err("the solver stopped at a problem");
            assert_eq!(h.commands().len(), 2, "{product:?}: {:?}", h.commands());
        }
    }

    #[tokio::test]
    async fn a_transactional_install_whose_dry_run_does_not_resolve_runs_unchecked() {
        let snapshot = snapshot_probe_output(2494, 2494);
        let truncated = "<?xml version='1.0'?>\n<stream>\n<message type=\"error\">";
        for product in TRANSACTIONAL_PRODUCTS {
            for (stdout, exit) in [("", 1), ("", 4), (truncated, 0)] {
                let (res, h, diagnostics) = install_libfoo(
                    product,
                    &[
                        (ROOT_SNAPSHOT_PROBE, &snapshot, 0),
                        (TRANSACTIONAL_IN_PROBE, stdout, exit),
                    ],
                )
                .await;

                assert!(res.is_ok(), "{product:?} exit {exit}: {res:?}");
                assert_eq!(
                    h.commands()[..3],
                    [
                        ROOT_SNAPSHOT_PROBE,
                        TRANSACTIONAL_IN_PROBE,
                        TRANSACTIONAL_IN
                    ],
                    "{product:?} exit {exit}"
                );
                assert_eq!(
                    diagnostics,
                    vec![Diagnostic::degradation(format!(
                        "h1: the dry run did not resolve against the cached repository \
                         metadata (exit {exit}), so what the transaction removes was not \
                         checked"
                    ))],
                    "{product:?}"
                );
            }

            let (res, h, _) = install_libfoo(
                product,
                &[
                    (ROOT_SNAPSHOT_PROBE, &snapshot, 0),
                    (TRANSACTIONAL_IN_PROBE, "", -1),
                ],
            )
            .await;
            let err = res.expect_err("an unreachable host is refused");
            assert!(err.reason.contains("timed out"), "{product:?}: {err:?}");
            assert!(!ran(&h, TRANSACTIONAL_IN), "{product:?}");

            let (res, h, _) = install_libfoo(
                product,
                &[
                    (ROOT_SNAPSHOT_PROBE, &snapshot, 0),
                    (TRANSACTIONAL_IN_PROBE, SOLVER_PROBLEM, 4),
                ],
            )
            .await;
            let err = res.expect_err("a solver problem is refused");
            assert!(
                err.reason.contains("the dry run failed (exit 4)"),
                "{product:?}: {err:?}"
            );
            assert!(!ran(&h, TRANSACTIONAL_IN), "{product:?}");
        }
    }

    /// mtui-hosts' `slmicro61_rm_libcurl4_problem.xml` capture, its problem
    /// details and solutions trimmed.
    const SOLVER_PROBLEM: &str = "<?xml version='1.0'?>\n<stream>\n\
        <message type=\"info\">Resolving package dependencies...</message>\n\
        <prompt id=\"1\">\n<description>Problem: 1: Detailed information: \n\
        </description>\n<text>Choose from above solutions by number or cancel</text>\n\
        <option default=\"1\" value=\"c\" desc=\"Choose no solution and cancel.\"/>\n\
        </prompt>\n</stream>\n";

    #[tokio::test]
    async fn a_classic_install_whose_dry_run_does_not_resolve_is_refused() {
        let probe = "LC_ALL=C zypper -x -n in --dry-run -y -l libfoo";
        let (t, h) = target_answering("h1", probe, "", 1, "");
        let mut group = HostsGroup::new(vec![t], false);

        let err =
            super::perform_install(&mut group, &["libfoo".to_owned()], false, &mut Vec::new())
                .await
                .expect_err("the dry run cannot be trusted");

        assert!(
            err.reason.contains("the dry run failed (exit 1)"),
            "{err:?}"
        );
        assert_eq!(h.commands(), [probe], "{:?}", h.commands());
    }

    const CHAIN_BASE_PROBE: &str = removal::CHAIN_BASE_PROBE;
    const TRANSACTIONAL_PREPARE_PROBE: &str =
        "LC_ALL=C zypper -x -n --no-refresh in --dry-run -y -l pkg-a";
    const TRANSACTIONAL_PREPARE: &str =
        "LC_ALL=C transactional-update --continue -n pkg in -l  pkg-a";

    /// The SLES 16.1 [`CHAIN_BASE_PROBE`] capture (mtui-hosts'
    /// `sles161_chain_base_pending.txt`) taken after a refresh made
    /// its own snapshot the default: equal digests, unless `same` is false.
    fn chain_base_output(same: bool) -> String {
        let captured = "/dev/vda2 / btrfs ro,relatime,discard=async,space_cache=v2,subvolid=2667,subvol=/@/.snapshots/647/snapshot 0 0\n\
        ID 2682 gen 17892 top level 265 path @/.snapshots/648/snapshot\n\
        booted 2f068fb3f26f7b239a7f83f61ec33fcd1c5e0e018529457d71304fb68b82e147\n\
        default 2f068fb3f26f7b239a7f83f61ec33fcd1c5e0e018529457d71304fb68b82e147\n";
        if same {
            captured.to_owned()
        } else {
            captured.replace("default 2f06", "default 0f06")
        }
    }

    const DEFAULT_DIFFERS: &str = "h1: the default snapshot (subvolume 2682) does not hold \
        the same packages as the booted one (subvolume 2667), which the dry run reads, so \
        what the transaction removes was not checked";

    async fn prepare_pkg_a(
        product: (&str, &str),
        answers: &[(&str, &str, i16)],
    ) -> (Result<(), UpdateError>, MockConnection, Vec<Diagnostic>) {
        let (t, h) = transactional_answering(product, answers);
        let mut group = HostsGroup::new(vec![t], false);
        let mut diagnostics = Vec::new();
        let res = super::perform_prepare(
            &mut group,
            &transactional_report(),
            None,
            &["pkg-a".to_owned()],
            false,
            false,
            false,
            false,
            &mut diagnostics,
        )
        .await;
        (res, h, diagnostics)
    }

    /// The position of `command` in `handle`'s commands.
    fn position(handle: &MockConnection, command: &str) -> Option<usize> {
        handle.commands().iter().position(|c| c == command)
    }

    #[tokio::test]
    async fn a_transactional_prepare_is_judged_by_its_dry_run_after_its_refresh() {
        let base = chain_base_output(true);
        for product in TRANSACTIONAL_PRODUCTS {
            let removes = dry_run_removing(&["glibc"]);
            let (res, h, _) = prepare_pkg_a(
                product,
                &[
                    (CHAIN_BASE_PROBE, &base, 0),
                    (TRANSACTIONAL_PREPARE_PROBE, &removes, 0),
                ],
            )
            .await;
            let err = res.expect_err("the dry run removes glibc");
            assert_eq!(err.host.as_deref(), Some("h1"), "{product:?}: {err:?}");
            assert!(
                err.reason.contains("protected package(s) glibc ("),
                "{err:?}"
            );
            assert!(
                position(&h, TRANSACTIONAL_PREPARE_PROBE).is_some(),
                "{product:?}: {:?}",
                h.commands()
            );
            assert_eq!(position(&h, TRANSACTIONAL_PREPARE), None, "{product:?}");
            assert!(!rebooted(&h), "{product:?}: {:?}", h.fired_commands());

            let clean = dry_run_removing(&[]);
            let (res, h, diagnostics) = prepare_pkg_a(
                product,
                &[
                    (CHAIN_BASE_PROBE, &base, 0),
                    (TRANSACTIONAL_PREPARE_PROBE, &clean, 0),
                ],
            )
            .await;
            assert!(res.is_ok(), "{product:?}: {res:?}");
            let order: Vec<Option<usize>> = [
                TRANSACTIONAL_REFRESH,
                CHAIN_BASE_PROBE,
                TRANSACTIONAL_PREPARE_PROBE,
                TRANSACTIONAL_PREPARE,
            ]
            .into_iter()
            .map(|c| position(&h, c))
            .collect();
            assert!(
                order.iter().all(Option::is_some) && order.is_sorted(),
                "{product:?}: {order:?} in {:?}",
                h.commands()
            );
            assert!(diagnostics.is_empty(), "{product:?}: {diagnostics:?}");
        }
    }

    #[tokio::test]
    async fn a_transactional_prepare_off_its_chain_base_runs_unchecked_and_says_why() {
        let differs = chain_base_output(false);
        let removes = dry_run_removing(&["glibc"]);
        for (stdout, exit, why) in [
            (differs.as_str(), 0, DEFAULT_DIFFERS),
            (
                "",
                1,
                "h1: whether the default snapshot holds the booted one's packages could not \
                 be read (the check exited 1), so what the transaction removes was not checked",
            ),
        ] {
            for product in TRANSACTIONAL_PRODUCTS {
                let (res, h, diagnostics) = prepare_pkg_a(
                    product,
                    &[
                        (CHAIN_BASE_PROBE, stdout, exit),
                        (TRANSACTIONAL_PREPARE_PROBE, &removes, 0),
                    ],
                )
                .await;

                assert!(res.is_ok(), "{product:?}: {res:?}");
                assert_eq!(
                    position(&h, TRANSACTIONAL_PREPARE_PROBE),
                    None,
                    "{product:?}"
                );
                let (chain, prepare) = (
                    position(&h, CHAIN_BASE_PROBE),
                    position(&h, TRANSACTIONAL_PREPARE),
                );
                assert!(
                    matches!((chain, prepare), (Some(a), Some(b)) if a < b),
                    "{product:?}: {:?}",
                    h.commands()
                );
                assert_eq!(degradations(&diagnostics), vec![why], "{product:?}");
            }
        }
    }

    fn transactional_downgrade_probe() -> String {
        format!(
            "LC_ALL=C zypper -x -n --no-refresh in --dry-run --oldpackage -y {}",
            quote_args(&["pkg-a=1.0-1"])
        )
    }

    fn transactional_downgrade(force: bool) -> String {
        let force = if force { " --force-resolution" } else { "" };
        format!(
            "LC_ALL=C transactional-update --continue -n pkg in{force} --oldpackage -y {}",
            quote_args(&["pkg-a=1.0-1"])
        )
    }

    /// Downgrades `pkg-a` on a transactional host whose version probe lists
    /// `pkg-a = 1.0-1`, so a downgrade command is built unless the guard stops it.
    async fn downgrade_pkg_a(
        product: (&str, &str),
        answers: &[(&str, &str, i16)],
    ) -> (Result<(), UpdateError>, MockConnection, Vec<Diagnostic>) {
        let (t, h) = transactional_host("h1", product, "pkg-a = 1.0-1\n", answers);
        let mut group = HostsGroup::new(vec![t], false);
        let mut diagnostics = Vec::new();
        let res = super::perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            None,
            false,
            &mut diagnostics,
        )
        .await;
        (res, h, diagnostics)
    }

    #[tokio::test]
    async fn a_transactional_downgrade_is_judged_by_its_dry_run() {
        let base = chain_base_output(true);
        let probe = transactional_downgrade_probe();
        let downgrade = transactional_downgrade(false);
        for product in TRANSACTIONAL_PRODUCTS {
            let removes = dry_run_removing(&["openssh-server"]);
            let (res, h, _) = downgrade_pkg_a(
                product,
                &[(CHAIN_BASE_PROBE, &base, 0), (&probe, &removes, 0)],
            )
            .await;
            let err = res.expect_err("the dry run removes openssh-server");
            assert_eq!(err.host.as_deref(), Some("h1"), "{product:?}: {err:?}");
            assert!(err.reason.contains("openssh-server"), "{err:?}");
            assert!(
                position(&h, &probe).is_some(),
                "{product:?}: {:?}",
                h.commands()
            );
            assert_eq!(position(&h, &downgrade), None, "{product:?}");
            assert!(!rebooted(&h), "{product:?}: {:?}", h.fired_commands());

            let clean = dry_run_removing(&[]);
            let (res, h, diagnostics) = downgrade_pkg_a(
                product,
                &[(CHAIN_BASE_PROBE, &base, 0), (&probe, &clean, 0)],
            )
            .await;
            assert!(res.is_ok(), "{product:?}: {res:?}");
            let order: Vec<Option<usize>> = [CHAIN_BASE_PROBE, &probe, &downgrade]
                .into_iter()
                .map(|c| position(&h, c))
                .collect();
            assert!(
                order.iter().all(Option::is_some) && order.is_sorted(),
                "{product:?}: {order:?} in {:?}",
                h.commands()
            );
            assert!(diagnostics.is_empty(), "{product:?}: {diagnostics:?}");
        }
    }

    /// Catches a transactional downgrade dispatched although its dry run
    /// removes an unprotected package the update does not ship.
    #[tokio::test]
    async fn a_transactional_downgrade_refuses_a_removal_outside_the_update() {
        let base = chain_base_output(true);
        let probe = transactional_downgrade_probe();
        let removes = dry_run_removing(&["docker"]);
        for product in TRANSACTIONAL_PRODUCTS {
            let (res, h, _) = downgrade_pkg_a(
                product,
                &[(CHAIN_BASE_PROBE, &base, 0), (&probe, &removes, 0)],
            )
            .await;
            let err = res.expect_err("the dry run removes docker");
            assert_eq!(err.host.as_deref(), Some("h1"), "{product:?}: {err:?}");
            assert!(
                err.reason.contains("package(s) docker that are not"),
                "{err:?}"
            );
            assert!(
                position(&h, &probe).is_some(),
                "{product:?}: {:?}",
                h.commands()
            );
            assert_eq!(
                position(&h, &transactional_downgrade(false)),
                None,
                "{product:?}"
            );
            assert!(!rebooted(&h), "{product:?}: {:?}", h.fired_commands());
        }
    }

    #[tokio::test]
    async fn a_transactional_downgrade_off_its_chain_base_runs_unchecked_and_says_why() {
        let differs = chain_base_output(false);
        let probe = transactional_downgrade_probe();
        let removes = dry_run_removing(&["openssh-server"]);
        for product in TRANSACTIONAL_PRODUCTS {
            let (res, h, diagnostics) = downgrade_pkg_a(
                product,
                &[(CHAIN_BASE_PROBE, &differs, 0), (&probe, &removes, 0)],
            )
            .await;

            assert!(res.is_ok(), "{product:?}: {res:?}");
            assert_eq!(position(&h, &probe), None, "{product:?}");
            assert!(
                position(&h, &transactional_downgrade(false)).is_some(),
                "{product:?}: {:?}",
                h.commands()
            );
            assert_eq!(
                degradations(&diagnostics),
                vec![DEFAULT_DIFFERS],
                "{product:?}"
            );
        }
    }

    /// `update`'s prepare is guarded on a transactional host like the
    /// standalone one: the refused host is left out of the update.
    #[tokio::test]
    async fn update_excludes_the_transactional_host_whose_prepare_dry_run_is_refused() {
        let report = transactional_report();
        let packages = report.get_package_list();
        let base = chain_base_output(true);
        let refusing = dry_run_removing(&["glibc"]);
        let clean = dry_run_removing(&[]);
        let product = TRANSACTIONAL_PRODUCTS[0];
        let (t1, h1) = transactional_host(
            "h1",
            product,
            "",
            &[
                (CHAIN_BASE_PROBE, &base, 0),
                (TRANSACTIONAL_PREPARE_PROBE, &refusing, 0),
            ],
        );
        let (t2, h2) = transactional_host(
            "h2",
            product,
            "",
            &[
                (CHAIN_BASE_PROBE, &base, 0),
                (TRANSACTIONAL_PREPARE_PROBE, &clean, 0),
            ],
        );
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let mut diagnostics = Vec::new();

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default(),
            &mut diagnostics,
        )
        .await;

        let Err(UpdateFailure::Excluded(err)) = res else {
            panic!("h1's prepare was refused: {res:?}");
        };
        assert_eq!(err.host.as_deref(), Some("h1"), "{err:?}");
        assert!(err.reason.contains("its prepare was refused"), "{err:?}");
        assert_eq!(err.completed(), ["h2".to_owned()]);
        assert_eq!(refusals_named(&diagnostics), 1, "{diagnostics:?}");
        assert_eq!(
            position(&h1, TRANSACTIONAL_PREPARE),
            None,
            "{:?}",
            h1.commands()
        );
        assert!(!was_patched(&h1), "{:?}", h1.commands());
        assert!(
            position(&h2, TRANSACTIONAL_PREPARE).is_some(),
            "{:?}",
            h2.commands()
        );
        assert!(was_patched(&h2), "{:?}", h2.commands());
    }

    /// A failed `update --noprepare` on one transactional host whose rollback
    /// chain-base check answers `base`, whose rollback dry run answers
    /// `dry_run`, and which answers each of `answers`.
    async fn transactional_rollback(
        base: &str,
        dry_run: &str,
        answers: &[(&str, &str, i16)],
    ) -> (UpdateError, Vec<Diagnostic>, MockConnection) {
        let report = transactional_report();
        let patch = slmicro_patch_command();
        let probe = transactional_downgrade_probe();
        let mut all = vec![
            (CHAIN_BASE_PROBE, base, 0),
            (probe.as_str(), dry_run, 0),
            (patch.as_str(), "", 1),
        ];
        all.extend_from_slice(answers);
        let (t, h) = transactional_host("h1", TRANSACTIONAL_PRODUCTS[0], "pkg-a = 1.0-1\n", &all);
        let mut group = HostsGroup::new(vec![t], false);
        let mut diagnostics = Vec::new();
        let err = report
            .perform_update(
                &mut group,
                UpdateOptions::default().noprepare(),
                &mut diagnostics,
            )
            .await
            .expect_err("the patch failed its check");
        (err, diagnostics, h)
    }

    /// Mutations caught: the rollback skipping the guard (no chain-base check,
    /// a forced downgrade), or an unchecked host not rolled back or not rebooted.
    #[tokio::test]
    async fn a_transactional_rollback_off_its_chain_base_runs_unchecked_and_unforced() {
        let removes = dry_run_removing(&["docker"]);
        let (_, diagnostics, h) =
            transactional_rollback(&chain_base_output(false), &removes, &[]).await;

        let cmds = h.commands();
        assert!(ran(&h, CHAIN_BASE_PROBE), "{cmds:?}");
        assert!(!ran(&h, &transactional_downgrade_probe()), "{cmds:?}");
        assert!(ran(&h, &transactional_downgrade(false)), "{cmds:?}");
        assert!(!ran(&h, TRANSACTIONAL_ROLLBACK), "{cmds:?}");
        assert!(rebooted(&h), "{:?}", h.fired_commands());
        let named = degradations(&diagnostics);
        assert!(named.contains(&DEFAULT_DIFFERS), "{named:?}");
        assert!(
            !named.iter().any(|d| d.contains("automatic rollback")),
            "{named:?}"
        );
    }

    /// Mutations caught: a transactional rollback sent although its dry run
    /// removes a package outside the update, or the refused host rebooted.
    #[tokio::test]
    async fn a_transactional_rollback_refused_by_its_dry_run_is_not_sent_or_rebooted() {
        let removes = dry_run_removing(&["docker"]);
        let (_, diagnostics, h) =
            transactional_rollback(&chain_base_output(true), &removes, &[]).await;

        let cmds = h.commands();
        assert!(ran(&h, &transactional_downgrade_probe()), "{cmds:?}");
        assert!(
            !cmds
                .iter()
                .any(|c| c.contains("transactional-update") && c.contains("--oldpackage")),
            "{cmds:?}"
        );
        assert!(!rebooted(&h), "{:?}", h.fired_commands());
        assert!(
            degradations(&diagnostics)
                .iter()
                .any(|d| d.contains("automatic rollback also failed") && d.contains("docker")),
            "{diagnostics:?}"
        );
    }

    /// Mutations caught: a failed unforced rollback transaction leaving the
    /// failed update as the default snapshot (no reset), the host rebooted
    /// into it, or the host left out of the degradation.
    #[tokio::test]
    async fn a_failed_transactional_rollback_resets_the_default_snapshot() {
        let removes = dry_run_removing(&["docker"]);
        let downgrade = transactional_downgrade(false);
        let (_, diagnostics, h) = transactional_rollback(
            &chain_base_output(false),
            &removes,
            &[(downgrade.as_str(), "", 1)],
        )
        .await;

        let cmds = h.commands();
        let sent = cmds.iter().position(|c| *c == downgrade);
        let reset = cmds.iter().position(|c| c == TRANSACTIONAL_ROLLBACK);
        assert!(sent.is_some() && reset > sent, "{cmds:?}");
        assert!(!rebooted(&h), "{:?}", h.fired_commands());
        assert!(
            degradations(&diagnostics).iter().any(|d| d
                .contains("automatic rollback also failed (h1: downgrade command failed: staged snapshot dropped)")),
            "{diagnostics:?}"
        );
    }

    /// Mutations caught: a failed reset after a failed rollback transaction
    /// not saying that the failed update could still be activated.
    #[tokio::test]
    async fn a_failed_reset_after_a_failed_transactional_rollback_is_named() {
        let removes = dry_run_removing(&["docker"]);
        let downgrade = transactional_downgrade(false);
        let (_, diagnostics, h) = transactional_rollback(
            &chain_base_output(false),
            &removes,
            &[(downgrade.as_str(), "", 1), (TRANSACTIONAL_ROLLBACK, "", 1)],
        )
        .await;

        assert!(ran(&h, TRANSACTIONAL_ROLLBACK), "{:?}", h.commands());
        assert!(!rebooted(&h), "{:?}", h.fired_commands());
        assert!(
            degradations(&diagnostics).iter().any(|d| d.contains("h1")
                && d.contains("a staged snapshot could remain, and a reboot could activate it")),
            "{diagnostics:?}"
        );
    }

    /// A connection whose guard dry run `probe` answers `stdout`, `stderr` and
    /// `exit`, and every other command an empty success.
    fn dry_run_conn(
        hostname: &str,
        probe: &str,
        stdout: &str,
        stderr: &str,
        exit: i16,
    ) -> MockConnection {
        MockConnection::new(hostname)
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_response(probe, CommandLog::new(probe, stdout, stderr, exit, 0))
    }

    /// A SLES 15 target named `hostname` on `conn`.
    fn sles15_on(hostname: &str, conn: MockConnection) -> (Target, MockConnection) {
        let handle = conn.clone();
        let mut t = Target::with_connection(hostname, TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        (t, handle)
    }

    /// A SLES 15 host whose guard dry run `probe` finds nothing to remove,
    /// exiting `exit` with `stderr`, and lands a cancel on the group's token
    /// while it runs.
    fn target_cancelling_during_with(
        probe: &str,
        exit: i16,
        stderr: &str,
    ) -> (HostsGroup, MockConnection) {
        let token = HostsGroup::new(Vec::new(), false).cancel_token();
        let (t, handle) = sles15_on(
            "h1",
            dry_run_conn("h1", probe, &dry_run_removing(&[]), stderr, exit)
                .with_cancel_on_command(probe, token.clone()),
        );
        let mut group = HostsGroup::new(vec![t], false);
        group.set_cancel_token(token);
        (group, handle)
    }

    fn target_cancelling_during(probe: &str) -> (HostsGroup, MockConnection) {
        target_cancelling_during_with(probe, 0, "")
    }

    #[tokio::test]
    async fn neither_a_refused_nor_a_cancelled_install_is_recorded() {
        let probe = "LC_ALL=C zypper -x -n in --dry-run -y -l libfoo";
        let packages = ["libfoo".to_owned()];
        let (t1, _h1) = sles15_on(
            "h1",
            dry_run_conn("h1", probe, &dry_run_removing(&["glibc"]), "", 0),
        );
        let (t2, _h2) = sles15_on(
            "h2",
            dry_run_conn("h2", probe, &dry_run_removing(&[]), "", 0),
        );
        let mut group = HostsGroup::new(vec![t1, t2], false);

        super::perform_install(&mut group, &packages, false, &mut Vec::new())
            .await
            .expect_err("h1 was refused");

        assert!(group.get("h1").unwrap().leftovers().installed.is_empty());
        assert_eq!(group.get("h2").unwrap().leftovers().installed, packages);

        let (mut group, _h) = target_cancelling_during(probe);
        let err = super::perform_install(&mut group, &packages, false, &mut Vec::new())
            .await
            .expect_err("cancelled");

        assert!(err.is_cancelled(), "{err:?}");
        assert!(group.get("h1").unwrap().leftovers().installed.is_empty());
    }

    #[tokio::test]
    async fn a_refusal_collected_before_the_cancel_outranks_it() {
        let probe = "LC_ALL=C zypper -x -n rm --dry-run libfoo";
        let token = HostsGroup::new(Vec::new(), false).cancel_token();
        let (t1, h1) = sles15_on(
            "h1",
            dry_run_conn("h1", probe, &dry_run_removing(&["libfoo", "glibc"]), "", 0),
        );
        let (t2, h2) = sles15_on(
            "h2",
            dry_run_conn("h2", probe, &dry_run_removing(&["libfoo"]), "", 0)
                .with_cancel_on_command(probe, token.clone()),
        );
        let mut group = HostsGroup::new(vec![t1, t2], false);
        group.set_cancel_token(token);

        let err =
            super::perform_uninstall(&mut group, &["libfoo".to_owned()], false, &mut Vec::new())
                .await
                .expect_err("h1 was refused");

        assert!(!err.is_cancelled(), "{err:?}");
        assert_eq!(err.host.as_deref(), Some("h1"), "{err:?}");
        assert!(err.reason.contains("glibc"), "{err:?}");
        for h in [&h1, &h2] {
            assert_eq!(h.commands(), vec![probe.to_owned()]);
        }
    }

    #[tokio::test]
    async fn a_cancel_during_the_install_dry_run_installs_nothing_and_unlocks() {
        let probe = "LC_ALL=C zypper -x -n in --dry-run -y -l libfoo";
        let (mut group, h) = target_cancelling_during(probe);

        let err =
            super::perform_install(&mut group, &["libfoo".to_owned()], false, &mut Vec::new())
                .await
                .expect_err("cancelled");

        assert!(err.is_cancelled(), "{err:?}");
        assert!(err.completed().is_empty(), "{err:?}");
        assert_eq!(h.commands(), vec![probe.to_owned()]);
        assert!(
            h.file_contents(HISTORY_LOG).is_none(),
            "nothing ran to record"
        );
        assert!(
            h.sftp_ops().iter().any(
                |op| matches!(op, MockSftpOp::Remove(p) if p.to_string_lossy() == TARGET_LOCK_PATH)
            ),
            "the operation lock is released: {:?}",
            h.sftp_ops()
        );
        assert!(h.file_contents(TARGET_LOCK_PATH).is_none());
    }

    /// A SLES 15 host whose version probe lists `pkg-a = 1.0-1` and whose
    /// downgrade dry run removes `removes`, cancelling `cancel` while it runs.
    fn downgrade_dry_run_host(
        hostname: &str,
        removes: &[&str],
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> (Target, MockConnection) {
        let probe = format!(
            "LC_ALL=C zypper -x -n in --dry-run -C --oldpackage -y {}",
            quote_args(&["pkg-a=1.0-1"])
        );
        let conn = MockConnection::new(hostname)
            .with_default(CommandLog::new("", "pkg-a = 1.0-1\n", "", 0, 0))
            .with_response(
                probe.clone(),
                CommandLog::new(&probe, dry_run_removing(removes), "", 0, 0),
            );
        let conn = match cancel {
            Some(token) => conn.with_cancel_on_command(probe, token.clone()),
            None => conn,
        };
        sles15_on(hostname, conn)
    }

    fn sent_a_downgrade(h: &MockConnection) -> bool {
        h.commands()
            .iter()
            .any(|c| c.contains("--oldpackage") && !c.contains("--dry-run"))
    }

    #[tokio::test]
    async fn a_cancel_during_the_downgrade_dry_run_sends_nothing() {
        let token = HostsGroup::new(Vec::new(), false).cancel_token();
        let (t, h) = downgrade_dry_run_host("h1", &[], Some(&token));
        let mut group = HostsGroup::new(vec![t], false);
        group.set_cancel_token(token);

        let err = super::perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            None,
            false,
            &mut Vec::new(),
        )
        .await
        .expect_err("cancelled");

        assert!(err.is_cancelled(), "{err:?}");
        assert!(!sent_a_downgrade(&h), "{:?}", h.commands());
        assert!(
            downgrade_events(&h).is_empty(),
            "{:?}",
            downgrade_events(&h)
        );
    }

    #[tokio::test]
    async fn a_downgrade_refusal_collected_before_the_cancel_outranks_it() {
        let token = HostsGroup::new(Vec::new(), false).cancel_token();
        let (t1, h1) = downgrade_dry_run_host("h1", &["glibc"], None);
        let (t2, h2) = downgrade_dry_run_host("h2", &[], Some(&token));
        let mut group = HostsGroup::new(vec![t1, t2], false);
        group.set_cancel_token(token);

        let err = super::perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            None,
            false,
            &mut Vec::new(),
        )
        .await
        .expect_err("h1 was refused");

        assert!(!err.is_cancelled(), "{err:?}");
        assert_eq!(err.host.as_deref(), Some("h1"), "{err:?}");
        assert!(err.reason.contains("glibc"), "{err:?}");
        for h in [&h1, &h2] {
            assert!(!sent_a_downgrade(h), "{:?}", h.commands());
        }
    }

    #[tokio::test]
    async fn a_cancel_during_the_prepare_dry_run_prepares_nothing() {
        let probe = "LC_ALL=C zypper -x -n in --dry-run -y -l pkg-a";
        // An accepted dry run that exits 106 or warns on stderr is not the prepare's failure.
        for (exit, stderr) in [(0, ""), (106, ""), (0, "a repository warning")] {
            let (mut group, h) = target_cancelling_during_with(probe, exit, stderr);

            let err = super::perform_prepare(
                &mut group,
                &NoopRepo,
                None,
                &["pkg-a".to_owned()],
                false,
                false,
                false,
                false,
                &mut Vec::new(),
            )
            .await
            .expect_err("cancelled");

            assert!(err.is_cancelled(), "exit {exit} {stderr:?}: {err:?}");
            assert_eq!(err.host, None, "exit {exit} {stderr:?}: {err:?}");
            assert!(group.get("h1").unwrap().leftovers().prepared.is_empty());
            assert!(
                !h.commands()
                    .iter()
                    .any(|c| c.starts_with("LC_ALL=C zypper -n in")),
                "{:?}",
                h.commands()
            );
            assert!(
                h.file_contents(HISTORY_LOG).is_none(),
                "nothing ran to record"
            );
        }
    }

    #[tokio::test]
    async fn prepare_refuses_only_the_host_whose_dry_run_removes_a_protected_package() {
        let probe = "LC_ALL=C zypper -x -n in --dry-run -y -l pkg-a";
        let (t1, h1) = target_answering("h1", probe, &dry_run_removing(&["glibc"]), 0, "");
        let (t2, h2) = target_answering("h2", probe, &dry_run_removing(&[]), 0, "");
        let mut group = HostsGroup::new(vec![t1, t2], false);

        let err = super::perform_prepare(
            &mut group,
            &NoopRepo,
            None,
            &["pkg-a".to_owned()],
            false,
            false,
            false,
            false,
            &mut Vec::new(),
        )
        .await
        .expect_err("h1 was refused");

        assert_eq!(err.host.as_deref(), Some("h1"), "{err:?}");
        assert!(err.reason.contains("glibc"), "{err:?}");
        assert_eq!(err.completed(), ["h2".to_owned()]);
        assert!(
            !ran(&h1, "LC_ALL=C zypper -n in -y -l  pkg-a"),
            "{:?}",
            h1.commands()
        );
        assert!(
            ran(&h2, "LC_ALL=C zypper -n in -y -l  pkg-a"),
            "{:?}",
            h2.commands()
        );
        assert!(
            h1.file_contents(HISTORY_LOG).is_none(),
            "h1 prepared nothing"
        );
    }

    /// Mutations caught: the stamp placed after the dispatch, or on every
    /// host of the group, the refused one included.
    #[tokio::test]
    async fn prepare_stamps_the_first_install_of_the_hosts_it_dispatches_to() {
        let probe = "LC_ALL=C zypper -x -n in --dry-run -y -l pkg-a";
        let (t1, _h1) = target_answering("h1", probe, &dry_run_removing(&["glibc"]), 0, "");
        let (t2, h2) = target_answering("h2", probe, &dry_run_removing(&[]), 0, "");
        let mut group = HostsGroup::new(vec![t1, t2], false);

        let _ = super::perform_prepare(
            &mut group,
            &NoopRepo,
            None,
            &["pkg-a".to_owned()],
            false,
            false,
            false,
            false,
            &mut Vec::new(),
        )
        .await
        .expect_err("h1 was refused");

        let ran = h2.commands();
        let prepare = ran
            .iter()
            .position(|c| c == "LC_ALL=C zypper -n in -y -l  pkg-a")
            .unwrap();
        let log = group.get("h2").unwrap().out();
        assert_eq!(log.len(), ran.len(), "{ran:?}");
        assert_eq!(log.first_install().unwrap().at, prepare, "{ran:?}");
        assert_eq!(group.get("h1").unwrap().out().first_install(), None);
    }

    /// A host whose prepare command failed installed nothing to hide.
    /// Mutation caught: every host the prepare was dispatched to stamped.
    #[tokio::test]
    async fn a_failed_prepare_leaves_no_stamp() {
        let probe = "LC_ALL=C zypper -x -n in --dry-run -y -l pkg-a";
        let install = "LC_ALL=C zypper -n in -y -l  pkg-a";
        let failing = MockConnection::new("h1")
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_response(
                probe,
                CommandLog::new(probe, dry_run_removing(&[]), "", 0, 0),
            )
            .with_response(install, CommandLog::new(install, "", "error", 1, 0))
            .with_changing_boot_id();
        let mut t1 = Target::with_connection("h1", TargetState::Enabled, Box::new(failing));
        t1.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        let (t2, h2) = target_answering("h2", probe, &dry_run_removing(&[]), 0, "");
        let mut group = HostsGroup::new(vec![t1, t2], false);

        let _ = super::perform_prepare(
            &mut group,
            &NoopRepo,
            None,
            &["pkg-a".to_owned()],
            false,
            false,
            false,
            false,
            &mut Vec::new(),
        )
        .await
        .expect_err("h1's install failed");

        assert_eq!(group.get("h1").unwrap().out().first_install(), None);
        let ran = h2.commands();
        let at = ran.iter().position(|c| c == install).unwrap();
        let log = group.get("h2").unwrap().out();
        assert_eq!(log.first_install().unwrap().at, at, "{ran:?}");
    }

    #[tokio::test]
    async fn prepare_shell_quotes_a_malicious_package_name_in_the_dry_run() {
        let probe = "LC_ALL=C zypper -x -n in --dry-run -y -l 'foo; rm -rf /'";
        let (t1, h1) = target_answering("h1", probe, &dry_run_removing(&[]), 0, "");
        let mut group = HostsGroup::new(vec![t1], false);

        let _ = super::perform_prepare(
            &mut group,
            &NoopRepo,
            None,
            &["foo; rm -rf /".to_owned()],
            false,
            false,
            false,
            false,
            &mut Vec::new(),
        )
        .await;

        let dry_runs: Vec<String> = h1
            .commands()
            .into_iter()
            .filter(|c| c.starts_with("LC_ALL=C zypper -x "))
            .collect();
        assert_eq!(dry_runs, [probe.to_owned()]);
    }

    #[tokio::test]
    async fn downgrade_refuses_only_the_host_whose_dry_run_removes_a_protected_package() {
        let probe = format!(
            "LC_ALL=C zypper -x -n in --dry-run -C --oldpackage -y {}",
            quote_args(&["pkg-a=1.0-1"])
        );
        let versions = "pkg-a = 1.0-1\n";
        let (t1, h1) = target_answering(
            "h1",
            &probe,
            &dry_run_removing(&["openssh-server"]),
            0,
            versions,
        );
        let (t2, h2) = target_answering("h2", &probe, &dry_run_removing(&[]), 0, versions);
        let mut group = HostsGroup::new(vec![t1, t2], false);

        let err = super::perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            None,
            false,
            &mut Vec::new(),
        )
        .await
        .expect_err("h1 was refused");

        assert_eq!(err.host.as_deref(), Some("h1"), "{err:?}");
        assert!(err.reason.contains("openssh-server"), "{err:?}");
        let downgraded = |h: &MockConnection| {
            h.commands()
                .iter()
                .any(|c| c.contains("&& LC_ALL=C zypper -n in -C --oldpackage"))
        };
        assert!(!downgraded(&h1), "{:?}", h1.commands());
        assert!(downgraded(&h2), "{:?}", h2.commands());
    }

    /// Catches a downgrade dispatched on a host whose dry run removes an
    /// unprotected package the update does not ship, or one refused for
    /// removing a package it does ship.
    #[tokio::test]
    async fn downgrade_refuses_a_host_whose_dry_run_removes_a_package_outside_the_update() {
        let probe = format!(
            "LC_ALL=C zypper -x -n in --dry-run -C --oldpackage -y {}",
            quote_args(&["pkg-a=1.0-1"])
        );
        let versions = "pkg-a = 1.0-1\n";
        let (t1, h1) = target_answering(
            "h1",
            &probe,
            &dry_run_removing(&["docker", "container-selinux"]),
            0,
            versions,
        );
        let (t2, h2) = target_answering("h2", &probe, &dry_run_removing(&["pkg-b"]), 0, versions);
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let mut diagnostics = Vec::new();

        let err = super::perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned(), "pkg-b".to_owned()],
            None,
            false,
            &mut diagnostics,
        )
        .await
        .expect_err("h1 was refused");

        assert_eq!(err.host.as_deref(), Some("h1"), "{err:?}");
        assert!(
            err.reason
                .contains("package(s) docker, container-selinux that are not"),
            "{err:?}"
        );
        assert!(err.reason.contains("--allow-removal"), "{err:?}");
        let downgraded = |h: &MockConnection| {
            h.commands()
                .iter()
                .any(|c| c.contains("&& LC_ALL=C zypper -n in -C --oldpackage"))
        };
        assert!(!downgraded(&h1), "{:?}", h1.commands());
        assert!(downgraded(&h2), "{:?}", h2.commands());
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
    }

    #[tokio::test]
    async fn a_probe_listing_only_unrequested_packages_sends_no_downgrade() {
        let (t, h) = sles_target("h1", "pkg-b = 1.0-1\n");
        let mut group = HostsGroup::new(vec![t], false);

        perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            None,
            &mut Vec::new(),
        )
        .await
        .expect("nothing to roll back");

        assert!(
            !h.commands().iter().any(|c| c.contains("--oldpackage")),
            "{:?}",
            h.commands()
        );
    }

    /// The SLES 15 downgrade transaction over `specs`, rendered through the
    /// registry the flow uses.
    fn zypper_downgrade(force: bool, specs: &[&str]) -> String {
        let names: Vec<&str> = specs.iter().map(|s| s.split('=').next().unwrap()).collect();
        let (names, specs) = (quote_args(&names), quote_args(specs));
        let rendered = WorkflowRegistry::new(force, false)
            .action_commands(Role::Downgrade, "15", false)
            .unwrap()
            .render_command(
                &[("packages", names.as_str()), ("specs", specs.as_str())]
                    .into_iter()
                    .collect(),
            )
            .unwrap();
        // The same registry renders the flow's command, so pin the flag here.
        assert_eq!(
            rendered.contains(" --force-resolution "),
            force,
            "{rendered}"
        );
        rendered
    }

    /// Mutations caught: one transaction per package, a set other than the one
    /// the dry run judged, and `--force-resolution` without `--allow-removal`.
    #[tokio::test]
    async fn a_zypper_downgrade_sends_one_transaction_over_the_set_its_dry_run_judged() {
        let specs = ["pkg-a=1.0-1", "pkg-c=3.0-1"];
        let probe = WorkflowRegistry::default()
            .dry_run(Role::Downgrade, "15", false)
            .unwrap()
            .with_packages(&quote_args(&specs))
            .command()
            .to_owned();
        let (t, h) = target_answering(
            "h1",
            &probe,
            &dry_run_removing(&[]),
            0,
            "pkg-a = 1.0-1\npkg-c = 3.0-1\n",
        );
        let mut group = HostsGroup::new(vec![t], false);
        let packages = ["pkg-a", "pkg-b", "pkg-c"].map(str::to_owned);

        super::perform_downgrade(
            &mut group,
            &NoopRepo,
            &packages,
            None,
            false,
            &mut Vec::new(),
        )
        .await
        .unwrap();

        let cmds = h.commands();
        let sent: Vec<&String> = cmds
            .iter()
            .filter(|c| c.contains("--oldpackage") && !c.contains("--dry-run"))
            .collect();
        assert_eq!(sent, [&zypper_downgrade(false, &specs)], "{cmds:?}");
        assert!(
            matches!((position(&h, &probe), position(&h, sent[0])), (Some(a), Some(b)) if a < b),
            "{cmds:?}"
        );
        assert!(
            !cmds.iter().any(|c| c.contains("--force-resolution")),
            "{cmds:?}"
        );
        assert_eq!(
            downgrade_events(&h),
            ["downgrade-sent:pkg-a pkg-c", "downgrade:pkg-a pkg-c"]
        );
    }

    /// Mutations caught: `--allow-removal` still running the dry run, or not
    /// forcing the transaction it sends instead.
    #[tokio::test]
    async fn downgrade_with_allow_removal_forces_one_transaction_and_runs_no_dry_run() {
        let (t, h) = sles_target("h1", "pkg-a = 1.0-1\npkg-c = 3.0-1\n");
        let mut group = HostsGroup::new(vec![t], false);
        let packages = ["pkg-a", "pkg-b", "pkg-c"].map(str::to_owned);

        super::perform_downgrade(
            &mut group,
            &NoopRepo,
            &packages,
            None,
            true,
            &mut Vec::new(),
        )
        .await
        .unwrap();

        let cmds = h.commands();
        assert!(!cmds.iter().any(|c| c.contains("--dry-run")), "{cmds:?}");
        let sent: Vec<&String> = cmds.iter().filter(|c| c.contains("--oldpackage")).collect();
        assert_eq!(
            sent,
            [&zypper_downgrade(true, &["pkg-a=1.0-1", "pkg-c=3.0-1"])],
            "{cmds:?}"
        );
    }

    /// The downgrade transaction on `h1` answering `exit`, with no `required`
    /// version loaded, so only the check can fail it.
    async fn zypper_downgrade_exiting(exit: i16) -> (Result<(), UpdateError>, MockConnection) {
        let downgrade = zypper_downgrade(true, &["pkg-a=1.0-1"]);
        let (t, h) = target_answering("h1", &downgrade, "", exit, "pkg-a = 1.0-1\n");
        let mut group = HostsGroup::new(vec![t], false);
        let res = perform_downgrade(
            &mut group,
            &NoopRepo,
            &["pkg-a".to_owned()],
            None,
            &mut Vec::new(),
        )
        .await;
        assert!(h.commands().contains(&downgrade), "{:?}", h.commands());
        (res, h)
    }

    /// Mutation caught: the zypper check failing an informational status.
    #[tokio::test]
    async fn a_zypper_rollback_exiting_107_is_verified() {
        let (res, h) = zypper_downgrade_exiting(107).await;
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(
            downgrade_events(&h),
            ["downgrade-sent:pkg-a", "downgrade:pkg-a"]
        );
    }

    /// Mutation caught: the zypper check passing a status it cannot vouch for.
    #[tokio::test]
    async fn a_zypper_rollback_exiting_8_is_not_verified() {
        let (res, h) = zypper_downgrade_exiting(8).await;
        let err = res.expect_err("exit 8 is a failed transaction");
        assert_eq!(err.reason, "downgrade command failed");
        assert_eq!(err.host.as_deref(), Some("h1"));
        assert!(err.completed().is_empty(), "{err:?}");
        assert_eq!(downgrade_events(&h), ["downgrade-sent:pkg-a"]);
    }

    const PREPARE_PROBE: &str = "LC_ALL=C zypper -x -n in --dry-run -y -l pkg-a";

    /// `update`'s embedded prepare is guarded like the standalone one: the
    /// refused host is left out of the update, its peer is patched.
    #[tokio::test]
    async fn update_excludes_the_host_whose_prepare_dry_run_removes_a_protected_package() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t1, h1) = target_answering("h1", PREPARE_PROBE, &dry_run_removing(&["glibc"]), 0, "");
        let (t2, h2) = target_answering("h2", PREPARE_PROBE, &dry_run_removing(&[]), 0, "");
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let mut diagnostics = Vec::new();

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default(),
            &mut diagnostics,
        )
        .await;

        let Err(UpdateFailure::Excluded(err)) = res else {
            panic!("h1's prepare was refused: {res:?}");
        };
        assert_eq!(err.host.as_deref(), Some("h1"), "{err:?}");
        assert!(
            err.reason.ends_with("it was excluded from the update"),
            "{err:?}"
        );
        assert_eq!(err.completed(), ["h2".to_owned()]);
        assert!(ran(&h1, PREPARE_PROBE) && ran(&h2, PREPARE_PROBE));
        assert!(
            !ran(&h1, "LC_ALL=C zypper -n in -y -l  pkg-a"),
            "{:?}",
            h1.commands()
        );
        assert!(!was_patched(&h1), "{:?}", h1.commands());
        assert!(was_patched(&h2), "{:?}", h2.commands());
        // The reason is given once: in the diagnostic, not again in the verdict.
        assert_eq!(refusals_named(&diagnostics), 1, "{diagnostics:?}");
        assert!(!err.reason.contains("glibc"), "{err:?}");
    }

    /// How many degradations name h1's refusal with its reason.
    fn refusals_named(diagnostics: &[Diagnostic]) -> usize {
        degradations(diagnostics)
            .iter()
            .filter(|d| {
                d.starts_with("h1: its prepare was refused: ")
                    && d.contains("protected package(s) glibc")
            })
            .count()
    }

    /// An update that ends before its verdict lists the exclusions still names
    /// the host its prepare refused, with the reason: here the lock is lost to
    /// another tester between the prepare and the update.
    #[tokio::test]
    async fn a_refusal_is_named_when_the_update_lock_then_fails() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t1, _h1) = target_answering("h1", PREPARE_PROBE, &dry_run_removing(&["glibc"]), 0, "");
        let (t2, h2) = target_answering("h2", PREPARE_PROBE, &dry_run_removing(&[]), 0, "");
        let repo = ContendingRepo::new(
            vec![(
                SystemProduct::new("SLES", "15.5", "x86_64"),
                names(&["pkg-a"]),
            )],
            h2.clone(),
        );
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let mut diagnostics = Vec::new();

        let res = perform_update(
            &mut group,
            &repo,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default(),
            &mut diagnostics,
        )
        .await;

        assert!(matches!(res, Err(UpdateFailure::LockFailed(_))), "{res:?}");
        assert_eq!(refusals_named(&diagnostics), 1, "{diagnostics:?}");
    }

    /// As above, when a peer the prepare could build no command for has no
    /// updater either.
    #[tokio::test]
    async fn a_refusal_is_named_when_a_peer_then_has_no_updater() {
        let packages = vec!["pkg-a".to_owned()];
        let (t1, _h1) = target_answering("h1", PREPARE_PROBE, &dry_run_removing(&["glibc"]), 0, "");
        let conn = MockConnection::new("h2").with_default(CommandLog::new("", "", "", 0, 0));
        let mut t2 = Target::with_connection("h2", TargetState::Enabled, Box::new(conn));
        t2.set_system(
            System::new(
                SystemProduct::new("gentoo", "1", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let mut diagnostics = Vec::new();

        let res = perform_update(
            &mut group,
            &RecordingRepo::default(),
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default(),
            &mut diagnostics,
        )
        .await;

        assert!(
            matches!(res, Err(UpdateFailure::MissingUpdater(_))),
            "{res:?}"
        );
        assert_eq!(refusals_named(&diagnostics), 1, "{diagnostics:?}");
    }

    /// As above, when the patch then fails its check on the peer.
    #[tokio::test]
    async fn a_refusal_is_named_when_the_patch_then_fails() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let patch = zypper_patch_command(&packages);
        let (t1, _h1) = target_answering("h1", PREPARE_PROBE, &dry_run_removing(&["glibc"]), 0, "");
        let conn = MockConnection::new("h2")
            .with_default(CommandLog::new("", "pkg-a = 1.0-1\n", "", 0, 0))
            .with_response(
                PREPARE_PROBE,
                CommandLog::new(PREPARE_PROBE, dry_run_removing(&[]), "", 0, 0),
            )
            .with_response(patch.clone(), CommandLog::new(patch, "", "", 104, 0));
        let (t2, _h2) = sles15_on("h2", conn);
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let mut diagnostics = Vec::new();

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default(),
            &mut diagnostics,
        )
        .await;

        assert!(matches!(res, Err(UpdateFailure::Check(..))), "{res:?}");
        assert_eq!(refusals_named(&diagnostics), 1, "{diagnostics:?}");
        // No repository was added to the refused host, so no record names it.
        assert_eq!(
            group.get("h1").unwrap().leftovers().test_repos,
            TestRepos::NotAdded
        );
        assert!(
            !degradations(&diagnostics)
                .iter()
                .any(|d| d.contains("configured on h1")),
            "{diagnostics:?}"
        );
    }

    /// zypper's `104` "not found" stream: complete, with no summary.
    const NOT_FOUND_STREAM: &str = "<?xml version='1.0'?>\n<stream>\n\
        <message type=\"error\">No provider of 'pkg-a' found.</message>\n</stream>\n";

    /// A host whose dry run of installing `pkg-a` answers `104`, as does the
    /// real install; `patch` exits 0.
    fn not_found_target(hostname: &str) -> (Target, MockConnection) {
        let install = "LC_ALL=C zypper -n in -y -l  pkg-a";
        sles15_on(
            hostname,
            MockConnection::new(hostname)
                .with_default(CommandLog::new("", "", "", 0, 0))
                .with_response(
                    PREPARE_PROBE,
                    CommandLog::new(PREPARE_PROBE, NOT_FOUND_STREAM, "", 104, 0),
                )
                .with_response(install, CommandLog::new(install, "", "", 104, 0)),
        )
    }

    /// An update that adds a package is in no enabled repository during the
    /// first prepare, whose dry run then exits `104` and commits nothing: the
    /// host is still patched, with the prepare's failure as a warning.
    #[tokio::test]
    async fn an_update_whose_prepare_finds_no_provider_still_patches_the_host() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t, h) = not_found_target("h1");
        let mut group = HostsGroup::new(vec![t], false);
        let mut diagnostics = Vec::new();

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default(),
            &mut diagnostics,
        )
        .await;

        assert!(res.is_ok(), "{res:?}");
        assert!(
            ran(&h, "LC_ALL=C zypper -n in -y -l  pkg-a"),
            "{:?}",
            h.commands()
        );
        assert!(was_patched(&h), "{:?}", h.commands());
        assert!(
            degradations(&diagnostics)
                .iter()
                .any(|d| d.starts_with("prepare before update reported a host failure (h1: ")),
            "{diagnostics:?}"
        );
    }

    /// The standalone commands take a `104` dry run to the real command, which
    /// fails there as it would without the guard.
    #[tokio::test]
    async fn a_not_found_dry_run_runs_the_real_install_and_prepare() {
        let packages = ["pkg-a".to_owned()];
        let (t, h) = sles15_on(
            "h1",
            MockConnection::new("h1")
                .with_default(CommandLog::new("", "", "", 0, 0))
                .with_response(
                    PREPARE_PROBE,
                    CommandLog::new(PREPARE_PROBE, NOT_FOUND_STREAM, "", 104, 0),
                )
                .with_response(
                    "LC_ALL=C zypper -n in -y -l pkg-a",
                    CommandLog::new("LC_ALL=C zypper -n in -y -l pkg-a", "", "", 104, 0),
                ),
        );
        let mut group = HostsGroup::new(vec![t], false);
        let err = super::perform_install(&mut group, &packages, false, &mut Vec::new())
            .await
            .expect_err("the install itself finds no provider");
        assert_eq!(err.host.as_deref(), Some("h1"), "{err:?}");
        assert!(!err.reason.contains("dry run"), "{err:?}");
        assert!(
            ran(&h, "LC_ALL=C zypper -n in -y -l pkg-a"),
            "{:?}",
            h.commands()
        );

        let (t, h) = not_found_target("h1");
        let mut group = HostsGroup::new(vec![t], false);
        let err = super::perform_prepare(
            &mut group,
            &NoopRepo,
            None,
            &packages,
            false,
            false,
            false,
            false,
            &mut Vec::new(),
        )
        .await
        .expect_err("the prepare itself finds no provider");
        assert_eq!(err.host.as_deref(), Some("h1"), "{err:?}");
        assert!(!err.reason.contains("dry run"), "{err:?}");
        assert!(
            ran(&h, "LC_ALL=C zypper -n in -y -l  pkg-a"),
            "{:?}",
            h.commands()
        );
    }

    #[tokio::test]
    async fn update_with_allow_removal_prepares_without_a_dry_run() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t, h) = target_answering("h1", PREPARE_PROBE, &dry_run_removing(&["glibc"]), 0, "");
        let mut group = HostsGroup::new(vec![t], false);

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().allow_removal(),
            &mut Vec::new(),
        )
        .await;

        assert!(res.is_ok(), "{res:?}");
        assert!(
            !h.commands().iter().any(|c| c.contains("--dry-run")),
            "{:?}",
            h.commands()
        );
        assert!(
            ran(&h, "LC_ALL=C zypper -n in -y -l  pkg-a"),
            "{:?}",
            h.commands()
        );
        assert!(was_patched(&h), "{:?}", h.commands());
    }

    /// Two SLES hosts whose `update --noprepare` fails h1's patch check (exit
    /// `104`) and passes h2's, and whose rollback dry run removes `h1_removes`
    /// on h1 and nothing on h2. Returns the update's error and diagnostics.
    async fn rollback_after_h1s_failed_patch(
        h1_removes: &[&str],
        options: UpdateOptions,
    ) -> (UpdateError, Vec<Diagnostic>, MockConnection, MockConnection) {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let patch = zypper_patch_command(&packages);
        let probe = rollback_dry_run();
        let host = |name: &str, patch_exit: i16, removes: &[&str]| {
            sles15_on(
                name,
                MockConnection::new(name)
                    .with_default(CommandLog::new("", "pkg-a = 1.0-1\n", "", 0, 0))
                    .with_response(
                        patch.clone(),
                        CommandLog::new(patch.clone(), "", "", patch_exit, 0),
                    )
                    .with_response(
                        probe.clone(),
                        CommandLog::new(probe.clone(), dry_run_removing(removes), "", 0, 0),
                    ),
            )
        };
        let (t1, h1) = host("h1", 104, h1_removes);
        let (t2, h2) = host("h2", 0, &[]);
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let mut diagnostics = Vec::new();
        let err = report
            .perform_update(&mut group, options.noprepare(), &mut diagnostics)
            .await
            .expect_err("h1's patch failed its check");
        (err, diagnostics, h1, h2)
    }

    /// The SLES 15 rollback dry run over `pkg-a=1.0-1`, rendered through the
    /// registry the flow uses.
    fn rollback_dry_run() -> String {
        WorkflowRegistry::default()
            .dry_run(Role::Downgrade, "15", false)
            .unwrap()
            .with_packages(&quote_args(&["pkg-a=1.0-1"]))
            .command()
            .to_owned()
    }

    /// Mutations caught: the rollback run unguarded (h1 downgraded and forced),
    /// a refusal that also stops h2's rollback, and a refused host left out of
    /// the failed-rollback degradation or the update error replaced by it.
    #[tokio::test]
    async fn a_failed_updates_rollback_is_refused_where_its_dry_run_removes_outside_the_update() {
        let (err, diagnostics, h1, h2) =
            rollback_after_h1s_failed_patch(&["docker"], UpdateOptions::default()).await;

        assert_eq!(err.host.as_deref(), Some("h1"), "{err:?}");
        assert!(
            !err.reason.contains("docker"),
            "the update's error: {err:?}"
        );
        let probe = rollback_dry_run();
        assert!(ran(&h1, &probe), "{:?}", h1.commands());
        assert!(
            !h1.commands()
                .iter()
                .any(|c| c.contains("--oldpackage") && !c.contains("--dry-run")),
            "{:?}",
            h1.commands()
        );
        assert!(
            downgrade_events(&h1).is_empty(),
            "{:?}",
            downgrade_events(&h1)
        );
        let sent: Vec<String> = h2
            .commands()
            .into_iter()
            .filter(|c| c.contains("--oldpackage") && !c.contains("--dry-run"))
            .collect();
        assert_eq!(sent, [zypper_downgrade(false, &["pkg-a=1.0-1"])]);
        assert_eq!(
            downgrade_events(&h2),
            [
                "downgrade-sent:SUSE:Maintenance:42:7:pkg-a",
                "downgrade:SUSE:Maintenance:42:7:pkg-a"
            ]
        );
        let failed: Vec<&str> = degradations(&diagnostics)
            .into_iter()
            .filter(|d| d.contains("automatic rollback also failed"))
            .collect();
        assert_eq!(failed.len(), 1, "{diagnostics:?}");
        assert!(
            failed[0].contains("h1: ")
                && failed[0].contains("docker")
                && failed[0].ends_with("; h1 may be left partly updated"),
            "{failed:?}"
        );
    }

    /// Mutations caught: `update --allow-removal` still dry-running its
    /// rollback, or no longer forcing it.
    #[tokio::test]
    async fn update_with_allow_removal_rolls_back_unguarded_and_forced() {
        let (_, diagnostics, h1, h2) =
            rollback_after_h1s_failed_patch(&["docker"], UpdateOptions::default().allow_removal())
                .await;

        for h in [&h1, &h2] {
            let cmds = h.commands();
            assert!(!cmds.iter().any(|c| c.contains("--dry-run")), "{cmds:?}");
            assert!(
                cmds.contains(&zypper_downgrade(true, &["pkg-a=1.0-1"])),
                "{cmds:?}"
            );
            assert_eq!(downgrade_events(h).len(), 2, "{:?}", downgrade_events(h));
        }
        assert!(
            !degradations(&diagnostics)
                .iter()
                .any(|d| d.contains("automatic rollback")),
            "{diagnostics:?}"
        );
    }

    /// A refusal in the embedded prepare outranks a cancel that lands during
    /// its dry run: the reply names the refused host, and nothing is patched.
    #[tokio::test]
    async fn an_update_prepare_refusal_collected_before_the_cancel_outranks_it() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let token = HostsGroup::new(Vec::new(), false).cancel_token();
        let (t1, h1) = sles15_on(
            "h1",
            dry_run_conn("h1", PREPARE_PROBE, &dry_run_removing(&["glibc"]), "", 0),
        );
        let (t2, h2) = sles15_on(
            "h2",
            dry_run_conn("h2", PREPARE_PROBE, &dry_run_removing(&[]), "", 0)
                .with_cancel_on_command(PREPARE_PROBE, token.clone()),
        );
        let mut group = HostsGroup::new(vec![t1, t2], false);
        group.set_cancel_token(token);
        let mut diagnostics = Vec::new();

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default(),
            &mut diagnostics,
        )
        .await;

        let Err(UpdateFailure::Excluded(err)) = res else {
            panic!("h1's refusal outranks the cancel: {res:?}");
        };
        assert!(!err.is_cancelled(), "{err:?}");
        assert!(err.completed().is_empty(), "{err:?}");
        assert_eq!(refusals_named(&diagnostics), 1, "{diagnostics:?}");
        assert!(
            err.reason.starts_with("update failed on h1 (h1: ")
                && err.reason.contains(
                    "cancelled during the prepare, before the update's repositories were added"
                ),
            "{err:?}"
        );
        for h in [&h1, &h2] {
            assert!(!was_patched(h), "{:?}", h.commands());
            assert!(
                !ran(h, "LC_ALL=C zypper -n in -y -l  pkg-a"),
                "{:?}",
                h.commands()
            );
            assert!(
                !h.commands().iter().any(|c| c.starts_with("zypper -n ar ")),
                "no test repository is added after the cancel: {:?}",
                h.commands()
            );
            assert_eq!(
                lock_takes(h),
                1,
                "only the prepare's lock: {:?}",
                h.sftp_ops()
            );
        }
    }

    /// Any host failure collected before a cancel outranks it, not only a
    /// refusal: here a host the update's repositories do not reach.
    #[tokio::test]
    async fn an_unreached_host_outranks_a_cancel_during_the_update_prepare() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let token = HostsGroup::new(Vec::new(), false).cancel_token();
        let (t1, _h1) = sles_aarch64_target("h1", "");
        let (t2, h2) = sles15_on(
            "h2",
            dry_run_conn("h2", PREPARE_PROBE, &dry_run_removing(&[]), "", 0)
                .with_cancel_on_command(PREPARE_PROBE, token.clone()),
        );
        let mut group = HostsGroup::new(vec![t1, t2], false);
        group.set_cancel_token(token);

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default(),
            &mut Vec::new(),
        )
        .await;

        let Err(UpdateFailure::Excluded(err)) = res else {
            panic!("h1's exclusion outranks the cancel: {res:?}");
        };
        assert!(!err.is_cancelled(), "{err:?}");
        assert!(
            err.reason.starts_with("update failed on h1 (h1: "),
            "{err:?}"
        );
        assert!(!was_patched(&h2), "{:?}", h2.commands());
    }

    /// The `--newpackage` prepare after the patch is guarded too; a refusal
    /// there leaves the update standing and names the refused host once.
    #[tokio::test]
    async fn update_newpackage_prepare_refuses_a_protected_removal() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t1, h1) = target_answering("h1", PREPARE_PROBE, &dry_run_removing(&["glibc"]), 0, "");
        let (t2, h2) = target_answering("h2", PREPARE_PROBE, &dry_run_removing(&[]), 0, "");
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let mut diagnostics = Vec::new();

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().newpackage(),
            &mut diagnostics,
        )
        .await;

        assert!(res.is_ok(), "the update stands: {res:?}");
        assert!(was_patched(&h1) && was_patched(&h2));
        assert!(
            !ran(&h1, "LC_ALL=C zypper -n in -y -l  pkg-a"),
            "{:?}",
            h1.commands()
        );
        assert!(
            ran(&h2, "LC_ALL=C zypper -n in -y -l  pkg-a"),
            "{:?}",
            h2.commands()
        );
        let naming: Vec<&str> = degradations(&diagnostics)
            .into_iter()
            .filter(|d| d.contains("h1"))
            .collect();
        assert_eq!(naming.len(), 1, "{diagnostics:?}");
        assert!(
            naming[0].starts_with("newpackage prepare after update failed (h1: ")
                && naming[0].contains("protected package(s) glibc"),
            "{naming:?}"
        );
    }

    #[tokio::test]
    async fn update_newpackage_prepare_with_allow_removal_runs_no_dry_run() {
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (t, h) = target_answering("h1", PREPARE_PROBE, &dry_run_removing(&["glibc"]), 0, "");
        let mut group = HostsGroup::new(vec![t], false);

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default()
                .noprepare()
                .newpackage()
                .allow_removal(),
            &mut Vec::new(),
        )
        .await;

        assert!(res.is_ok(), "{res:?}");
        assert!(
            !h.commands().iter().any(|c| c.contains("--dry-run")),
            "{:?}",
            h.commands()
        );
        assert!(
            ran(&h, "LC_ALL=C zypper -n in -y -l  pkg-a"),
            "{:?}",
            h.commands()
        );
    }

    /// A RHEL host, which takes the `YUM` entries.
    fn rhel_target(hostname: &str) -> (Target, MockConnection) {
        let conn = MockConnection::new(hostname).with_default(CommandLog::new("", "", "", 0, 0));
        let handle = conn.clone();
        let mut t = Target::with_connection(hostname, TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("rhel", "8", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        (t, handle)
    }

    /// A host the embedded prepare could not check is named in `update`'s
    /// diagnostics, which the command renders into its reply, and named once
    /// though the `--newpackage` prepare cannot check it either.
    #[tokio::test]
    async fn update_names_the_host_its_prepare_could_not_check() {
        let yum_report = || {
            let mut report = report_with_rrid();
            report.base_mut().update_repos.insert(
                SystemProduct::new("rhel", "8", "x86_64"),
                "https://example/rhel".to_owned(),
            );
            report
        };
        for options in [
            UpdateOptions::default(),
            UpdateOptions::default().newpackage(),
        ] {
            // A transactional host whose chain-base check prints nothing.
            let unreadable = Diagnostic::degradation(
                "h1: whether the default snapshot holds the booted one's packages could not \
                 be read (0 root mounts were listed), so what the transaction removes was \
                 not checked",
            );
            let mut cases: Vec<(String, SlReport, (Target, MockConnection), Diagnostic)> =
                TRANSACTIONAL_PRODUCTS
                    .into_iter()
                    .map(|product| {
                        (
                            format!("{product:?}"),
                            transactional_report(),
                            transactional_target("h1", product, ""),
                            unreadable.clone(),
                        )
                    })
                    .collect();
            cases.push((
                "YUM".to_owned(),
                yum_report(),
                rhel_target("h1"),
                unchecked_note("h1"),
            ));
            for (label, report, (t, h), note) in cases {
                let packages = report.get_package_list();
                let mut group = HostsGroup::new(vec![t], false);
                let mut diagnostics = Vec::new();

                let res = perform_update(
                    &mut group,
                    &report,
                    &packages,
                    "42",
                    "7",
                    None,
                    options,
                    &mut diagnostics,
                )
                .await;

                assert!(res.is_ok(), "{label} {options:?}: {res:?}");
                assert!(
                    !h.commands().iter().any(|c| c.contains("--dry-run")),
                    "{label} {options:?}: {:?}",
                    h.commands()
                );
                assert_eq!(
                    diagnostics
                        .iter()
                        .filter(|d| d.degradation)
                        .cloned()
                        .collect::<Vec<_>>(),
                    vec![note],
                    "{label} {options:?}"
                );
            }
        }
    }

    /// No captured `yum`/`dnf` output pins a parser, so a YUM host's transaction
    /// runs unchecked and the result says so.
    #[tokio::test]
    async fn a_yum_transaction_runs_unchecked_and_says_so() {
        let packages = ["pkg-a".to_owned()];
        for (verb, command) in [
            ("install", "LC_ALL=C yum -y install pkg-a"),
            ("uninstall", "LC_ALL=C yum -y remove pkg-a"),
            (
                "prepare",
                "LC_ALL=C yum -y --disablerepo=*testing* install pkg-a",
            ),
        ] {
            let (t, h) = rhel_target("h1");
            let mut group = HostsGroup::new(vec![t], false);
            let mut diagnostics = Vec::new();

            let res = match verb {
                "install" => {
                    super::perform_install(&mut group, &packages, false, &mut diagnostics).await
                }
                "uninstall" => {
                    super::perform_uninstall(&mut group, &packages, false, &mut diagnostics).await
                }
                _ => {
                    super::perform_prepare(
                        &mut group,
                        &NoopRepo,
                        None,
                        &packages,
                        false,
                        false,
                        false,
                        false,
                        &mut diagnostics,
                    )
                    .await
                }
            };

            assert!(res.is_ok(), "{verb}: {res:?}");
            assert!(
                h.commands().iter().any(|c| c.contains(command)),
                "{verb}: {:?}",
                h.commands()
            );
            assert!(
                !h.commands()
                    .iter()
                    .any(|c| c.contains("--dry-run") || c.contains("--assumeno")),
                "{verb}: {:?}",
                h.commands()
            );
            assert_eq!(diagnostics, vec![unchecked_note("h1")], "{verb}");
        }
    }

    // --- post-update package versions ---------------------------------------

    /// The `rpm -q` version query `package_check` sends for `names`.
    fn version_query(names: &[&str]) -> String {
        let names: Vec<String> = names.iter().map(|n| (*n).to_owned()).collect();
        format!(
            "LC_ALL=C rpm -q --queryformat \"%{{Name}} %{{Version}}-%{{Release}}\n\" {}",
            quote_args(&names)
        )
    }

    /// An answer to `query` printing `out`; an empty one exits 1, as a query
    /// that did not answer.
    fn query_answer(query: &str, out: &str) -> CommandLog {
        CommandLog::new(query, out, "", i16::from(out.is_empty()), 0)
    }

    /// `pkg-a` queried as `before` up to the patch and `after` from the
    /// post-update check on, at `required` in the update's metadata (`None`:
    /// unreadable). A transactional host is SL Micro and answers `after` only
    /// once its reboot was dispatched, so a check made before the reboot reads
    /// `before`.
    fn versioned_target(
        hostname: &str,
        transactional: bool,
        before: &str,
        after: &str,
        required: Option<&str>,
    ) -> (Target, MockConnection) {
        let query = version_query(&["pkg-a"]);
        let conn = MockConnection::new(hostname)
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_response(query.clone(), query_answer(&query, before))
            .with_changing_boot_id();
        let conn = if transactional {
            conn.with_response_after_reboot(query.clone(), query_answer(&query, after))
        } else {
            conn.with_response_from(query.clone(), 2, query_answer(&query, after))
        };
        let handle = conn.clone();
        let mut t = Target::with_connection(hostname, TargetState::Enabled, Box::new(conn));
        let product = if transactional {
            SystemProduct::new("SL-Micro", "6.0", "x86_64")
        } else {
            SystemProduct::new("SLES", "15.5", "x86_64")
        };
        t.set_system(
            System::new(product, BTreeSet::new(), transactional),
            transactional,
        );
        let mut pkg = mtui_types::package::Package::new("pkg-a");
        pkg.set_required(required).unwrap();
        t.set_packages(vec![pkg]);
        (t, handle)
    }

    /// Runs a `--noprepare` update of `report` over `targets` and returns its
    /// result and its degradations' texts.
    async fn update_with(
        report: &SlReport,
        targets: Vec<Target>,
    ) -> (Result<(), UpdateFailure>, Vec<String>) {
        let packages = report.get_package_list();
        let mut group = HostsGroup::new(targets, false);
        let mut diagnostics = Vec::new();
        let res = perform_update(
            &mut group,
            report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default().noprepare().allow_removal(),
            &mut diagnostics,
        )
        .await;
        let texts = degradations(&diagnostics)
            .into_iter()
            .map(str::to_owned)
            .collect();
        (res, texts)
    }

    async fn update_over(targets: Vec<Target>) -> (Result<(), UpdateFailure>, Vec<String>) {
        update_with(&report_with_rrid(), targets).await
    }

    /// A version check as `rpm -q` output renders it: `-` unanswered, `none`
    /// not installed, anything else a version.
    fn check(spec: &str) -> VersionCheck {
        match spec {
            "-" => VersionCheck::NotChecked,
            "none" => VersionCheck::NotInstalled,
            v => VersionCheck::Installed(RPMVersion::parse(v).unwrap()),
        }
    }

    /// The `rpm -q` answer for `pkg-a` in the state `spec` names (see [`check`]).
    fn answer_for(spec: &str) -> String {
        match spec {
            "-" => String::new(),
            "none" => "package pkg-a is not installed\n".to_owned(),
            v => format!("pkg-a {v}\n"),
        }
    }

    /// The degradation line for `pkg-a` on `host`.
    fn finding_line(
        host: &str,
        finding: VersionFinding,
        before: &str,
        after: &str,
        required: Option<&str>,
    ) -> String {
        let required = required.map(|r| RPMVersion::parse(r).unwrap());
        PackageFinding {
            host,
            package: "pkg-a",
            finding,
            before: &check(before),
            after: &check(after),
            required: required.as_ref(),
        }
        .to_string()
    }

    /// Whether any of `texts` is a version finding about `host`.
    fn names_a_finding(texts: &[String], host: &str) -> bool {
        texts.iter().any(|t| {
            t.starts_with(&format!("{host}: "))
                && (t.contains("(before the patch: ") || t.contains("with a version finding"))
        })
    }

    use VersionFinding::{
        AboveUpdate, AfterUnanswered, BeforeUnanswered, BelowUpdate, Removed, Unchanged, WentDown,
    };

    /// `(before, after, required, finding)`: the after-state decides, the
    /// before-state is context.
    const CLASSES: &[(&str, &str, Option<&str>, Option<VersionFinding>)] = &[
        ("1.0-1", "2.0-1", Some("2.0-1"), None),
        ("1.0-1", "1.5-1", Some("2.0-1"), Some(BelowUpdate)),
        ("1.0-1", "2.1-1", Some("2.0-1"), Some(AboveUpdate)),
        ("2.0-1", "2.1-1", Some("2.0-1"), Some(AboveUpdate)),
        ("2.1-1", "2.2-1", Some("2.0-1"), Some(AboveUpdate)),
        ("1.0-1", "1.0-1", Some("2.0-1"), Some(Unchanged)),
        ("2.0-1", "2.0-1", Some("2.0-1"), Some(Unchanged)),
        ("2.1-1", "2.1-1", Some("2.0-1"), Some(Unchanged)),
        ("1.5-1", "1.0-1", Some("2.0-1"), Some(WentDown)),
        ("2.1-1", "2.0-1", Some("2.0-1"), Some(WentDown)),
        ("1.0-1", "none", Some("2.0-1"), Some(Removed)),
        ("2.1-1", "none", Some("2.0-1"), Some(Removed)),
        ("1.0-1", "-", Some("2.0-1"), Some(AfterUnanswered)),
        ("none", "-", Some("2.0-1"), Some(AfterUnanswered)),
        ("-", "-", Some("2.0-1"), Some(AfterUnanswered)),
        ("-", "2.0-1", Some("2.0-1"), Some(BeforeUnanswered)),
        ("-", "none", Some("2.0-1"), Some(BeforeUnanswered)),
        ("none", "none", Some("2.0-1"), None),
        ("none", "1.0-1", Some("2.0-1"), None),
        ("none", "2.1-1", Some("2.0-1"), None),
        ("1.0-1", "1.0-1", None, Some(Unchanged)),
        ("1.0-1", "0.9-1", None, Some(WentDown)),
        ("1.0-1", "none", None, Some(Removed)),
        ("1.0-1", "-", None, Some(AfterUnanswered)),
        ("-", "1.0-1", None, Some(BeforeUnanswered)),
        ("1.0-1", "2.0-1", None, None),
        ("none", "1.0-1", None, None),
        // Compared as read: `2.0` `ESC [2J` is above the `2.0` it prints as.
        ("2.0-1", "2.0\u{1b}[2J-1", Some("2.0-1"), Some(AboveUpdate)),
    ];

    #[test]
    fn a_package_is_classified_by_its_state_after_the_patch() {
        for &(before, after, required, want) in CLASSES {
            let required = required.map(|r| RPMVersion::parse(r).unwrap());
            assert_eq!(
                VersionFinding::classify(&check(before), &check(after), required.as_ref()),
                want,
                "{before} -> {after} (update: {required:?})"
            );
        }
    }

    #[test]
    fn each_finding_names_what_was_observed_with_all_three_versions() {
        let r = Some("2.0-1");
        let cases = [
            (
                finding_line("h1", BeforeUnanswered, "-", "2.0-1", r),
                "h1: pkg-a could not be judged: the version query before the patch did not \
                 answer (before the patch: unknown; after it: 2.0-1; the update's version: 2.0-1)",
            ),
            (
                finding_line("h1", AfterUnanswered, "1.0-1", "-", r),
                "h1: pkg-a could not be judged: the version query after the patch did not answer \
                 (before the patch: 1.0-1; after it: unknown; the update's version: 2.0-1)",
            ),
            (
                finding_line("h1", Removed, "1.0-1", "none", r),
                "h1: pkg-a is no longer installed after the patch (before the patch: 1.0-1; \
                 after it: not installed; the update's version: 2.0-1)",
            ),
            (
                finding_line("h1", Unchanged, "1.0-1", "1.0-1", r),
                "h1: pkg-a was not updated by the patch (before the patch: 1.0-1; after it: \
                 1.0-1; the update's version: 2.0-1)",
            ),
            (
                finding_line("h1", Unchanged, "2.0-1", "2.0-1", r),
                "h1: pkg-a was already at the update's version before the patch, which did not \
                 change it (before the patch: 2.0-1; after it: 2.0-1; the update's version: \
                 2.0-1)",
            ),
            (
                finding_line("h1", Unchanged, "2.1-1", "2.1-1", r),
                "h1: pkg-a was already above the update's version before the patch, which did \
                 not change it (before the patch: 2.1-1; after it: 2.1-1; the update's version: \
                 2.0-1)",
            ),
            (
                finding_line("h1", Unchanged, "1.0-1", "1.0-1", None),
                "h1: pkg-a was not changed by the patch (before the patch: 1.0-1; after it: \
                 1.0-1; the update's version: could not be read)",
            ),
            (
                finding_line("h1", WentDown, "2.1-1", "2.0-1", r),
                "h1: pkg-a went down with the patch (before the patch: 2.1-1; after it: 2.0-1; \
                 the update's version: 2.0-1)",
            ),
            (
                finding_line("h1", BelowUpdate, "1.0-1", "1.5-1", r),
                "h1: pkg-a rose with the patch, but not to the update's version (before the \
                 patch: 1.0-1; after it: 1.5-1; the update's version: 2.0-1)",
            ),
            (
                finding_line("h1", AboveUpdate, "1.0-1", "2.1-1", r),
                "h1: pkg-a rose with the patch above the update's version; the update's own \
                 build is not what is installed (before the patch: 1.0-1; after it: 2.1-1; the \
                 update's version: 2.0-1)",
            ),
        ];
        for (got, want) in cases {
            assert_eq!(got, want);
        }
    }

    #[test]
    fn a_finding_shows_hostile_versions_as_one_clean_bounded_line() {
        use mtui_types::fixtures::{hostile_inline, hostile_inline_shown};
        let (hostile, shown) = (hostile_inline(300), hostile_inline_shown(300));
        assert_eq!(
            finding_line("h1", Unchanged, &hostile, &hostile, Some("2.0-1")),
            format!(
                "h1: pkg-a was not updated by the patch (before the patch: {shown}; after it: \
                 {shown}; the update's version: 2.0-1)"
            )
        );
        assert_eq!(
            finding_line("h1", Removed, "1.0-1", "none", Some(&hostile)),
            format!(
                "h1: pkg-a is no longer installed after the patch (before the patch: 1.0-1; after \
                 it: not installed; the update's version: {shown})"
            )
        );
        let above = "2.0\u{1b}[2J-1";
        assert_eq!(
            finding_line("h1", Unchanged, above, above, Some("2.0-1")),
            "h1: pkg-a was already above the update's version before the patch, which did not \
             change it (before the patch: 2.0-1; after it: 2.0-1; the update's version: 2.0-1)"
        );
    }

    #[tokio::test]
    async fn a_version_that_only_prints_as_the_updates_is_still_a_finding() {
        let (t, _) = versioned_target(
            "h1",
            false,
            "pkg-a 1.0\u{202e}-1\n",
            "pkg-a 2.0\u{1b}[2J-1\n",
            Some("2.0-1"),
        );
        let (res, texts) = update_over(vec![t]).await;
        assert_eq!(res, Ok(()), "{texts:?}");
        assert_eq!(
            texts,
            [
                "h1: pkg-a rose with the patch above the update's version; the update's own \
                 build is not what is installed (before the patch: 1.0-1; after it: 2.0-1; the \
                 update's version: 2.0-1)"
            ]
        );
    }

    /// The verdict `export` records for a host tracking only `pkg`.
    fn export_verdict(
        pkg: &mtui_types::package::Package,
    ) -> Option<mtui_types::report_document::Verdict> {
        let install = mtui_types::report_document::Install {
            repository: String::new(),
            targets: Vec::new(),
            test_platforms: Vec::new(),
            no_targets: None,
            not_composed: None,
        };
        let host = crate::export::ManualHost {
            hostname: "h1".into(),
            product: SystemProduct::new("SLES", "15.5", "x86_64"),
            packages: vec![pkg.clone()],
            hostlog: mtui_types::hostlog::HostLog::new(),
        };
        let install = crate::authoring::manual::install_from_hosts(&[host], &install);
        install.checks[0].verdict.0
    }

    /// When every version prints as read, a host `export` records FAILED or
    /// undecided gets no bare confirmation: every such triple draws a finding.
    #[test]
    fn every_triple_export_does_not_pass_draws_a_finding() {
        use mtui_types::report_document::Verdict;

        let states = ["-", "none", "1.0-1", "2.0-1", "3.0-1"];
        let mut judged = 0;
        for before in states {
            for after in states {
                for required in [None, Some("2.0-1")] {
                    let mut pkg = mtui_types::package::Package::new("pkg-a");
                    pkg.set_before_check(check(before));
                    pkg.set_after_check(check(after));
                    pkg.set_required(required).unwrap();
                    let verdict = export_verdict(&pkg);
                    if verdict == Some(Verdict::Passed) {
                        continue;
                    }
                    judged += 1;
                    assert!(
                        VersionFinding::classify(
                            pkg.before_check(),
                            pkg.after_check(),
                            pkg.required()
                        )
                        .is_some(),
                        "export says {verdict:?} for {before} -> {after} (update: {required:?})"
                    );
                }
            }
        }
        assert!(judged > 0, "the export rule must reach a failing triple");
    }

    /// `update` judges the version as read, here equal to its own; only
    /// `export` leaves the host undecided for how it prints.
    #[tokio::test]
    async fn update_confirms_a_version_export_leaves_undecided() {
        let (before, after, required) = ("1.0-1", "2.0-1\u{202e}", Some("2.0-1"));
        let mut pkg = mtui_types::package::Package::new("pkg-a");
        pkg.set_before_check(check(before));
        pkg.set_after_check(check(after));
        assert_eq!(export_verdict(&pkg), None);

        let (before, after) = (answer_for(before), answer_for(after));
        let (t, _) = versioned_target("h1", false, &before, &after, required);
        let (res, texts) = update_over(vec![t]).await;
        assert_eq!((res, texts), (Ok(()), Vec::new()));
    }

    #[tokio::test]
    async fn each_version_state_reaches_the_result_as_its_finding() {
        for &(before, after, required, want) in CLASSES {
            let (t, _) = versioned_target(
                "h1",
                false,
                &answer_for(before),
                &answer_for(after),
                required,
            );
            let (res, texts) = update_over(vec![t]).await;
            assert_eq!(res, Ok(()), "{texts:?}");
            let want: Vec<String> = want
                .map(|f| finding_line("h1", f, before, after, required))
                .into_iter()
                .collect();
            assert_eq!(texts, want, "{before} -> {after} (update: {required:?})");
        }
    }

    #[tokio::test]
    async fn a_host_tracking_no_package_is_no_degradation() {
        let (mut t, handle) = versioned_target("h1", false, "", "", Some("2.0-1"));
        t.set_packages(Vec::new());
        let (res, texts) = update_over(vec![t]).await;
        assert_eq!(res, Ok(()));
        assert_eq!(texts, Vec::<String>::new());
        assert_eq!(version_queries(&handle), 0, "{:?}", handle.commands());
    }

    #[tokio::test]
    async fn a_transactional_host_is_judged_on_the_version_it_booted_into() {
        let (t, handle) =
            versioned_target("h1", true, "pkg-a 1.0-1\n", "pkg-a 2.0-1\n", Some("2.0-1"));
        let (res, texts) = update_over(vec![t]).await;
        assert_eq!(res, Ok(()), "{texts:?}");
        assert!(rebooted(&handle), "{:?}", handle.fired_commands());
        assert_eq!(texts, Vec::<String>::new());
    }

    #[tokio::test]
    async fn only_the_host_that_did_not_reach_the_version_is_named() {
        let r = Some("2.0-1");
        let (t1, _) = versioned_target("h1", false, "pkg-a 1.0-1\n", "pkg-a 2.0-1\n", r);
        let (t2, _) = versioned_target("h2", false, "pkg-a 1.0-1\n", "pkg-a 1.0-1\n", r);
        // A disabled host runs nothing, so its empty answers must not read as
        // a query that did not answer.
        let (mut t3, _) = versioned_target("h3", false, "pkg-a 1.0-1\n", "pkg-a 1.0-1\n", r);
        t3.set_state(TargetState::Disabled);
        let (res, texts) = update_over(vec![t1, t2, t3]).await;
        assert_eq!(res, Ok(()), "{texts:?}");
        assert_eq!(texts, [finding_line("h2", Unchanged, "1.0-1", "1.0-1", r)]);
    }

    #[tokio::test]
    async fn a_partial_update_names_the_completed_host_that_did_not_reach_the_version() {
        let r = Some("2.0-1");
        let (t1, _) = lost_update_target("h1");
        let (t2, _) = versioned_target("h2", false, "pkg-a 1.0-1\n", "pkg-a 1.5-1\n", r);
        let (res, texts) = update_over(vec![t1, t2]).await;
        let Err(UpdateFailure::NotRun(e)) = res else {
            panic!("h1's lost patch is NotRun: {res:?}");
        };
        assert_eq!(e.completed(), ["h2"], "{e:?}");
        assert!(
            texts.contains(&finding_line("h2", BelowUpdate, "1.0-1", "1.5-1", r)),
            "{texts:?}"
        );
        assert!(!names_a_finding(&texts, "h1"), "{texts:?}");
    }

    #[tokio::test]
    async fn a_host_whose_prepare_was_refused_draws_no_version_finding() {
        // h1 answers no version query, so judging it would name both queries.
        let report = report_with_rrid();
        let packages = report.get_package_list();
        let (mut t1, _) =
            target_answering("h1", PREPARE_PROBE, &dry_run_removing(&["glibc"]), 0, "");
        let mut pkg = mtui_types::package::Package::new("pkg-a");
        pkg.set_required(Some("2.0-1")).unwrap();
        t1.set_packages(vec![pkg]);
        let (t2, _) = target_answering("h2", PREPARE_PROBE, &dry_run_removing(&[]), 0, "");
        let mut group = HostsGroup::new(vec![t1, t2], false);
        let mut diagnostics = Vec::new();

        let res = perform_update(
            &mut group,
            &report,
            &packages,
            "42",
            "7",
            None,
            UpdateOptions::default(),
            &mut diagnostics,
        )
        .await;

        let Err(UpdateFailure::Excluded(err)) = res else {
            panic!("h1's prepare was refused: {res:?}");
        };
        assert_eq!(err.completed(), ["h2".to_owned()]);
        let texts: Vec<String> = degradations(&diagnostics)
            .into_iter()
            .map(str::to_owned)
            .collect();
        assert!(!names_a_finding(&texts, "h1"), "{texts:?}");
    }

    /// A SLES host tracking `pkg-a` and `pkg-b`, both at `1.0-1` before and
    /// after the patch, which ships them at `2.0-1`.
    fn two_package_target() -> Target {
        let query = version_query(&["pkg-a", "pkg-b"]);
        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_response(
                query.clone(),
                query_answer(&query, "pkg-a 1.0-1\npkg-b 1.0-1\n"),
            );
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        t.set_packages(
            ["pkg-a", "pkg-b"]
                .iter()
                .map(|n| {
                    let mut pkg = mtui_types::package::Package::new(*n);
                    pkg.set_required(Some("2.0-1")).unwrap();
                    pkg
                })
                .collect(),
        );
        t
    }

    #[tokio::test]
    async fn a_package_the_update_does_not_compose_for_the_host_is_not_judged() {
        // A product change can leave a checked package tracked although the
        // host's products no longer compose it.
        let mut report = report_with_rrid();
        report.base_mut().composed = HashMap::from([(
            SystemProduct::new("SLES", "15.5", "x86_64"),
            BTreeSet::from(["pkg-b".to_owned()]),
        )]);
        let (res, texts) = update_with(&report, vec![two_package_target()]).await;
        assert_eq!(res, Ok(()), "{texts:?}");
        assert_eq!(texts.len(), 1, "{texts:?}");
        assert!(
            texts[0].starts_with("h1: pkg-b was not updated"),
            "{texts:?}"
        );

        // A composition that names none of the host's products composes all.
        report.base_mut().composed = HashMap::from([(
            SystemProduct::new("SLES", "12.5", "x86_64"),
            BTreeSet::from(["pkg-b".to_owned()]),
        )]);
        let (_, texts) = update_with(&report, vec![two_package_target()]).await;
        assert_eq!(texts.len(), 2, "{texts:?}");
    }

    #[tokio::test]
    async fn a_host_with_many_findings_lists_a_bounded_few_and_counts_the_rest() {
        let names: Vec<String> = (0..12).map(|i| format!("pkg-{i:02}")).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let query = version_query(&refs);
        let out: String = names.iter().map(|n| format!("{n} 1.0-1\n")).collect();
        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_response(query.clone(), query_answer(&query, &out));
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        t.set_packages(
            names
                .iter()
                .map(|n| {
                    let mut pkg = mtui_types::package::Package::new(n);
                    pkg.set_required(Some("2.0-1")).unwrap();
                    pkg
                })
                .collect(),
        );
        let (res, texts) = update_over(vec![t]).await;
        assert_eq!(res, Ok(()), "{texts:?}");
        assert_eq!(texts.len(), 11, "{texts:?}");
        assert!(
            texts[..10]
                .iter()
                .zip(&names)
                .all(|(t, n)| t.starts_with(&format!("h1: {n} was not updated"))),
            "{texts:?}"
        );
        assert_eq!(
            texts[10],
            "h1: 2 more tracked packages with a version finding, not listed here (see \
             `list_packages`)"
        );
    }
}
