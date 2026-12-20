//! The `downgrade` command.

use async_trait::async_trait;
use clap::ArgMatches;

use super::perform::{PerformOp, add_allow_removal_arg, drive};
use super::review_hold::add_allow_unassigned_arg;
use super::support::{add_hosts_arg, complete_fanout, require_packages};
use crate::command::{Command, Scope};
use crate::error::CommandResult;
use crate::session::Session;

/// Downgrades all related packages to the last released version.
///
/// Drives
/// [`TestReport::perform_downgrade`](mtui_testreport::TestReport::perform_downgrade):
/// remove the issue repos, probe each package's available downgrade version in
/// one `zypper se -s`, downgrade in one transaction per host over the set its
/// dry run judged (forced with `--force-resolution` only under
/// `--allow-removal`, which skips the dry run), check, and reboot transactional
/// hosts.
///
/// It reaches its own verdict and **aborts loudly** rather than half-rolling
/// back silently: a dead version probe (an SSH no-output timeout records exit
/// `-1`) or downgrade command fails the host, and any package still at or above
/// `required` is named per host at ERROR. `drive` maps that
/// [`UpdateError`](mtui_testreport::UpdateError) onto a `CommandError`, so a
/// half-rollback fails the command on both surfaces.
///
/// Warning: it cannot work for new packages — with no released version to go
/// back to they always appear in the not-downgraded list.
pub struct Downgrade;

#[async_trait]
impl Command for Downgrade {
    fn name(&self) -> &'static str {
        "downgrade"
    }

    fn about(&self) -> Option<&'static str> {
        Some("Downgrades all related packages to the last released version.")
    }

    fn scope(&self) -> Scope {
        Scope::Explicit
    }

    fn configure(&self, cmd: clap::Command) -> clap::Command {
        add_allow_unassigned_arg(add_allow_removal_arg(add_hosts_arg(cmd))).mut_arg(
            "allow_removal",
            |arg| {
                arg.help(
                    "skip the rollback's dry run and let the solver remove packages to resolve \
                     it (--force-resolution), even ones outside the update's package list or \
                     protected ones",
                )
            },
        )
    }

    fn complete(&self, session: &Session, text: &str, line: &str) -> Vec<String> {
        complete_fanout(session, &[], Vec::new(), line, text)
    }

    async fn call(&self, session: &mut Session, args: &ArgMatches) -> CommandResult {
        let packages = require_packages(session, "downgrade")?;
        drive(session, args, PerformOp::Downgrade(packages)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::testkit::{
        empty_session, matches, no_targets_session, seed_package, session_with_failing_perform,
        session_with_hosts,
    };
    use crate::error::CommandError;

    #[test]
    fn complete_offers_target_and_hosts() {
        let (session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let out = Downgrade.complete(&session, "", "downgrade ");
        assert!(
            out.contains(&"-t".to_owned()) && out.contains(&"h1".to_owned()),
            "{out:?}"
        );
    }

    #[test]
    fn name_and_fanout_scope() {
        assert_eq!(Downgrade.name(), "downgrade");
        assert_eq!(Downgrade.scope(), Scope::Explicit);
    }

    #[tokio::test]
    async fn over_loaded_report_succeeds() {
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        seed_package(&mut session);
        let args = matches(&Downgrade, &[]);
        Downgrade.call(&mut session, &args).await.unwrap();
        assert_eq!(session.targets().names(), vec!["h1"]);
        assert!(
            buf.contents().contains("downgrade completed on h1"),
            "{}",
            buf.contents()
        );
    }

    #[tokio::test]
    async fn failure_errors_and_names_host() {
        let (mut session, buf) = session_with_failing_perform("SUSE:Maintenance:1:1", &["h1"]);
        seed_package(&mut session);
        let args = matches(&Downgrade, &[]);
        let err = Downgrade.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(m) if m.contains("h1")));
        assert!(!buf.contents().contains("completed"), "{}", buf.contents());
    }

    #[tokio::test]
    async fn no_hosts_is_no_refhosts_defined() {
        // Past the requires_update guard, the empty selection is the error.
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &[], "ok");
        seed_package(&mut session);
        let args = matches(&Downgrade, &[]);
        let err = Downgrade.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::NoRefhostsDefined));
    }

    #[tokio::test]
    async fn a_report_naming_no_packages_is_refused_not_completed() {
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let args = matches(&Downgrade, &[]);
        let err = Downgrade.call(&mut session, &args).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "the loaded report names no package versions, so downgrade has nothing to \
             roll back; refusing to report success — check `list_packages -w` and the \
             report metadata"
        );
        assert_eq!(buf.contents(), "");
    }

    /// A real report: its flow returns `Ok` for an empty package list.
    #[tokio::test]
    async fn a_minimal_report_is_refused_and_its_host_gets_no_command() {
        let (mut session, buf, conns) = no_targets_session(&["h1"]);
        // Unheld: a hold read placed before the refusal would fail first.
        session.hold_assumed = false;
        let args = matches(&Downgrade, &[]);
        let err = Downgrade.call(&mut session, &args).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "SUSE:SLFO:1.2:7819 is a minimal report: no product composes this update, so there is nothing to install; downgrade ran nothing on any host"
        );
        assert!(conns[0].events().is_empty(), "{:?}", conns[0].events());
        assert_eq!(buf.contents(), "");
    }

    #[tokio::test]
    async fn no_template_loaded_errors() {
        let (mut session, _buf) = empty_session();
        let args = matches(&Downgrade, &[]);
        let err = Downgrade.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(_)));
    }
}
