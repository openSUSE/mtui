//! Post-prepare check.

use crate::update_workflow::checks::{
    CheckArgs, CheckFn, Diagnostic, ExitClass, ZYPPER_EXIT_INF_CAP_NOT_FOUND,
    ZYPPER_EXIT_INF_REPO_SKIPPED, classify_exit, dependency_prompt, not_run, stack_locked,
};
use crate::update_workflow::{Family, UpdateError, family};

/// The zypper prepare check.
///
/// # Errors
///
/// Returns [`UpdateError`] with a reason of "update stack locked",
/// "Dependency Error", or "RPM Error" depending on the stderr/stdout markers.
/// The [`Diagnostic`]s [`markers`](super::update::markers) also yields are
/// dropped: `prepare_body` has no sink for them.
fn zypper(args: CheckArgs<'_>) -> Result<Vec<Diagnostic>, UpdateError> {
    let stderr = after_skipped_repos(args.exitcode, args.stderr);
    super::update::markers(CheckArgs { stderr, ..args }).map(|_| Vec::new())
}

/// The transactional-update prepare check, for `("slmicro", true)` and
/// `("16", true)`.
///
/// Two rules, and the *absence* of a third is the load-bearing part.
///
/// * **`-1`**, mtui's "timed out / connection lost / not connected" sentinel:
///   the transcript is empty, so no marker would catch it. Its own verdict
///   because "prepare command failed" says the command ran, `-1` says it did
///   not, and the operator's next step differs. `prepare_body` drops its coarser
///   entry for a host this check has named.
/// * **The shared [`markers`](super::update::markers)**, closing the hole this
///   check exists for: `transactional-update` can report a locked update stack,
///   a dependency prompt or an RPM error and still exit `0`, and the reboot
///   gate reads exit codes and check verdicts, not stderr, so the host rebooted
///   into the failed transaction. The markers' `Error:`-from-a-sibling-command
///   caveat does not arise: a prepare command is a single invocation.
///
/// **No bare non-zero-exit arm, on purpose.** `prepare_body` owns exit codes
/// (`note_dispatch` feeds them to the reboot gate, `host_command_failures`
/// reports them), and an arm here could only reword that while changing the
/// reason string `perform_prepare_skips_the_reboot_of_a_host_whose_prepare_failed`
/// pins.
///
/// # Errors
///
/// Returns [`UpdateError`] with a reason of "prepare command timed out or
/// failed to run" (exit `-1`), "update stack locked", "Dependency Error", or
/// "RPM Error".
fn transactional_update(args: CheckArgs<'_>) -> Result<Vec<Diagnostic>, UpdateError> {
    not_run(args, NOT_RUN_REASON)?;
    super::update::markers(args)
}

/// The yum prepare check.
///
/// Gates **only** on the `-1` sentinel and claims nothing else:
///
/// * **The exit code** is `prepare_body`'s to report, as for
///   [`transactional_update`].
/// * **The markers**, as for the yum *update* check: they are zypper vocabulary.
///
/// # Errors
///
/// Returns [`UpdateError`] with a reason of "prepare command timed out or
/// failed to run" when the command recorded exit `-1`.
fn yum(args: CheckArgs<'_>) -> Result<Vec<Diagnostic>, UpdateError> {
    not_run(args, NOT_RUN_REASON)?;
    Ok(Vec::new())
}

const NOT_RUN_REASON: &str = "prepare command timed out or failed to run";

/// The prepare check for `(release, transactional)`, or `None` for an unknown
/// key.
#[must_use]
pub(crate) fn prepare_check(release: &str, transactional: bool) -> Option<CheckFn> {
    family(release, transactional).map(|f| -> CheckFn {
        match f {
            Family::Zypper => Box::new(zypper),
            Family::Yum => Box::new(yum),
            Family::Transactional => Box::new(transactional_update),
        }
    })
}

/// Whether `exitcode` is a success for `(release, transactional)`'s prepare.
///
/// Only zypper has an informational band: `transactional-update` flattens it to
/// `1`, and to `yum` those codes mean nothing.
#[must_use]
pub(crate) fn exited_clean(release: &str, transactional: bool, exitcode: i32) -> bool {
    match family(release, transactional) {
        Some(Family::Zypper) => classify_exit(exitcode) == ExitClass::Success,
        _ => exitcode == 0,
    }
}

/// The part of a prepare's `stderr` its verdict reads: all of it, less what
/// [`after_skipped_repos`] drops for zypper.
#[must_use]
pub(crate) fn own_stderr<'a>(
    release: &str,
    transactional: bool,
    exitcode: i32,
    stderr: &'a str,
) -> &'a str {
    match family(release, transactional) {
        Some(Family::Zypper) => after_skipped_repos(exitcode, stderr),
        _ => stderr,
    }
}

/// On a clean zypper exit, what follows its report of skipped repositories,
/// which it prints before it resolves anything; else all of `stderr`.
fn after_skipped_repos(exitcode: i32, stderr: &str) -> &str {
    match stderr.split_once(REPOS_SKIPPED) {
        Some((_, rest)) if classify_exit(exitcode) == ExitClass::Success => rest.trim_start(),
        _ => stderr,
    }
}

/// The repositories a zypper prepare skipped because of an error, or `None`
/// when it skipped none. Empty when the output does not name them.
#[must_use]
pub(crate) fn skipped_repos<'a>(
    release: &str,
    transactional: bool,
    exitcode: i32,
    stdout: &'a str,
    stderr: &str,
) -> Option<Vec<&'a str>> {
    let skipped = exitcode == ZYPPER_EXIT_INF_REPO_SKIPPED || stderr.contains(REPOS_SKIPPED);
    if family(release, transactional) != Some(Family::Zypper) || !skipped {
        return None;
    }
    let names = stdout.lines().filter_map(|line| {
        let (_, rest) = line.split_once("Skipping repository '")?;
        rest.trim_end()
            .strip_suffix("' because of the above error.")
    });
    Some(names.collect())
}

/// The line zypper ends its report of skipped repositories with, on stderr.
const REPOS_SKIPPED: &str = "Some of the repositories have not been refreshed because of an error.";

/// Whether a prepare or an install that ended like this may have put packages
/// on the host, whatever its verdict.
///
/// An exit this does not know, `-1` included, may have. zypper's `2`-`7` end it
/// before the commit, `1` is an internal error taken as the same, and `104`
/// found no package. On `1`, `transactional-update` discards its snapshot;
/// `yum`'s `1` is any error, a failed transaction included, so its message
/// decides.
#[must_use]
pub(crate) fn may_have_installed(
    release: &str,
    transactional: bool,
    exitcode: i32,
    stdout: &str,
    stderr: &str,
) -> bool {
    match family(release, transactional) {
        Some(Family::Zypper) => {
            // A held lock is exit `7`, so its message beside another exit is not zypper's.
            !matches!(exitcode, 1..=7 | ZYPPER_EXIT_INF_CAP_NOT_FOUND) && !dependency_prompt(stdout)
        }
        Some(Family::Yum) => !["Unable to find a match", "Nothing to do"]
            .iter()
            .any(|m| stderr.contains(m)),
        _ => exitcode != 1 && !stack_locked(stderr) && !dependency_prompt(stdout),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update_workflow::checks::EXIT_NOT_RUN;

    fn args<'a>(stdout: &'a str, stderr: &'a str) -> CheckArgs<'a> {
        CheckArgs {
            hostname: "h1",
            stdout,
            stdin: "zypper -n in -y -l pkg",
            stderr,
            exitcode: 0,
        }
    }

    /// Like [`args`] but with the command text and the exit code spelled out,
    /// for the keys whose verdict depends on either.
    fn args_for<'a>(
        stdin: &'a str,
        stdout: &'a str,
        stderr: &'a str,
        exitcode: i32,
    ) -> CheckArgs<'a> {
        CheckArgs {
            hostname: "h1",
            stdout,
            stdin,
            stderr,
            exitcode,
        }
    }

    /// The rendered `("YUM", false)` prepare command, so the tests judge the
    /// command the flow really sends rather than a hand-written approximation.
    fn yum_templates() -> String {
        use std::collections::HashMap;
        let cmds = crate::update_workflow::actions::prepare::preparer("YUM", false, false, false)
            .expect("the YUM key has a preparer");
        let vars: HashMap<&str, &str> = [("package", "pkg-a")].into_iter().collect();
        cmds.render_command(&vars).expect("renders")
    }

    #[test]
    fn clean_output_passes() {
        assert!(zypper(args("ok", "")).is_ok());
    }

    #[test]
    fn zypp_in_progress_is_stack_locked() {
        let err = zypper(args("", "A ZYpp transaction is already in progress.")).unwrap_err();
        assert_eq!(err.reason, "update stack locked");
    }

    #[test]
    fn system_management_locked_is_stack_locked() {
        let err = zypper(args("", "System management is locked")).unwrap_err();
        assert_eq!(err.reason, "update stack locked");
    }

    #[test]
    fn dependency_error_from_stdout() {
        let err = zypper(args("(c): c", "")).unwrap_err();
        assert_eq!(err.reason, "Dependency Error");
    }

    #[test]
    fn rpm_error_from_stderr() {
        let err = zypper(args("", "Error: boom")).unwrap_err();
        assert_eq!(err.reason, "RPM Error");
    }

    #[test]
    fn slmicro_lock_message_on_a_clean_exit_is_stack_locked() {
        // The exact hole #406 names: `transactional-update` exited `0` and
        // still reported a locked stack, which neither `note_dispatch`'s
        // exit-code rule nor `host_command_failures`' stderr rule (ignored by
        // the reboot gate) can see — only the markers.
        let err = transactional_update(args_for(
            "transactional-update --continue -n pkg in -l  pkg-a",
            "",
            "System management is locked",
            0,
        ))
        .expect_err("a locked stack must fail the check whatever the exit code");
        assert_eq!(err.reason, "update stack locked");
        assert_eq!(err.host.as_deref(), Some("h1"));

        // The other two markers reach it on a clean exit too.
        let err = transactional_update(args_for(
            "transactional-update --continue -n pkg in -l  pkg-a",
            "choose (c): c",
            "",
            0,
        ))
        .unwrap_err();
        assert_eq!(err.reason, "Dependency Error");
        let err = transactional_update(args_for(
            "transactional-update --continue -n pkg in -l  pkg-a",
            "",
            "Error: boom",
            0,
        ))
        .unwrap_err();
        assert_eq!(err.reason, "RPM Error");
    }

    #[test]
    fn slmicro_clean_exit_with_progress_on_stderr_passes() {
        // No `!stderr.is_empty()` rule: `transactional-update` writes progress
        // to stderr on a successful run, and failing here would strand the
        // healthy staged snapshot by skipping its reboot. The string is the one
        // `perform_prepare_still_reboots_a_host_that_only_wrote_to_stderr`
        // feeds the flow.
        assert!(
            transactional_update(args_for(
                "transactional-update --continue -n pkg in -l  pkg-a",
                "",
                "1 issue found. see the log",
                0,
            ))
            .is_ok()
        );
    }

    #[test]
    fn slmicro_prepare_does_not_judge_a_bare_non_zero_exit() {
        // Exit codes are `prepare_body`'s to report, and it reports them
        // accurately. A verdict here could only reword "prepare command
        // failed", changing the reason string
        // `perform_prepare_skips_the_reboot_of_a_host_whose_prepare_failed`
        // pins — so a clean transcript with a failing status passes *this*
        // check while the flow still fails the host.
        assert!(
            transactional_update(args_for(
                "transactional-update --continue -n pkg in -l  pkg-a",
                "",
                "",
                1,
            ))
            .is_ok()
        );
    }

    #[test]
    fn timed_out_prepare_raises_on_both_new_keys() {
        // The transcript on `-1` is empty, so without the gate the slmicro
        // key's markers match nothing and the YUM key has no other rule at all
        // — both would report a prepare that never ran as a success.
        for (name, check) in [
            ("slmicro", prepare_check("slmicro", true).unwrap()),
            ("yum", prepare_check("YUM", false).unwrap()),
        ] {
            let Err(err) = check(args_for("some prepare command", "", "", EXIT_NOT_RUN)) else {
                panic!("{name} must fail on exit -1");
            };
            assert_eq!(
                err.reason, "prepare command timed out or failed to run",
                "{name}"
            );
            assert_eq!(err.host.as_deref(), Some("h1"), "{name}");
        }
    }

    #[test]
    fn yum_prepare_judges_only_whether_the_command_ran() {
        let plain = yum_templates();
        // No marker copying: `Error:` is zypper vocabulary, while `yum`
        // prints its own errors in a transcript these strings were never
        // written against.
        assert!(
            yum(args_for(
                &plain,
                "",
                "Error: Cannot retrieve repository metadata for repo 'x'",
                1,
            ))
            .is_ok()
        );
        // Nor are zypper's exit-code classes transferable: `104` means nothing
        // to yum, so the shared classifier would fail this host.
        assert!(yum(args_for(&plain, "", "", ZYPPER_EXIT_INF_CAP_NOT_FOUND)).is_ok());

        // What it does catch: the command never ran to completion.
        let err = yum(args_for(&plain, "", "", EXIT_NOT_RUN)).unwrap_err();
        assert_eq!(err.reason, "prepare command timed out or failed to run");
    }

    #[test]
    fn table_lookup() {
        assert!(prepare_check("11", false).is_some());
        // Both keys have a preparer; with no check `run_checks_where` skipped
        // them, so a prepare on an SL Micro or RHEL host contributed no verdict
        // — and the transactional reboot gate is fed by check verdicts, so a
        // prepare that failed with exit `0` rebooted into the failed
        // transaction.
        assert!(prepare_check("YUM", false).is_some());
        assert!(prepare_check("slmicro", true).is_some());
        // The key shape still matters: `slmicro` is never read-write, and of
        // the zypper releases only `16` has a read-only-root entry.
        assert!(prepare_check("slmicro", false).is_none());
        assert!(prepare_check("15", true).is_none());
        assert!(prepare_check("nonesuch", false).is_none());
    }

    #[test]
    fn the_new_arms_resolve_to_their_own_check_not_a_sibling() {
        // `is_some()` above pins that the arm exists, not *what* it binds to:
        // every behaviour test here calls the functions directly and both new
        // ones answer identically on `-1`, so merging them onto one function
        // would keep the suite green. A clean exit carrying a zypper lock
        // marker discriminates all three.

        // YUM reads no markers, so this transcript passes; `zypper` and
        // `transactional_update` both fail it, and binding either here would
        // fail a RHEL host whose successful `yum` run printed the string.
        let yum_fn = prepare_check("YUM", false).expect("the YUM key has a prepare check");
        assert!(
            yum_fn(args_for(
                "yum -y install pkg-a",
                "",
                "System management is locked",
                0
            ))
            .is_ok(),
            "the YUM arm must bind the marker-blind yum check"
        );

        // slmicro reads them, so the same transcript fails — ruling out `yum`;
        // `timed_out_prepare_raises_on_both_new_keys` rules out `zypper`, which
        // has no `-1` gate.
        let slmicro_fn =
            prepare_check("slmicro", true).expect("the slmicro key has a prepare check");
        let err = slmicro_fn(args_for(
            "transactional-update --continue -n pkg in -l  pkg-a",
            "",
            "System management is locked",
            0,
        ))
        .expect_err("the slmicro arm must bind the marker-reading check");
        assert_eq!(err.reason, "update stack locked");
    }
}
