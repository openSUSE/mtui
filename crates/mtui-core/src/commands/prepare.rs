//! The `prepare` command.

use std::sync::LazyLock;

use async_trait::async_trait;
use clap::{Arg, ArgAction, ArgMatches};

use super::perform::{PerformOp, add_allow_removal_arg, drive};
use super::review_hold::add_allow_unassigned_arg;
use super::support::{
    CompletionFlags, add_hosts_arg, complete_fanout_flags, completion_flags, require_packages,
};
use crate::command::{Command, Scope};
use crate::error::CommandResult;
use crate::session::Session;

static FLAGS: LazyLock<CompletionFlags> = LazyLock::new(|| {
    completion_flags(
        &Prepare,
        &[
            "hosts",
            "installed",
            "force",
            "update",
            "allow_removal",
            "allow_unassigned",
            "template",
            "all_templates",
        ],
    )
});

/// Installs missing packages and updates existing packages.
///
/// Drives
/// [`TestReport::perform_prepare`](mtui_testreport::TestReport::perform_prepare).
/// It is also run by the update procedure before applying the updates.
///
/// * `-f/--force` forces package installation (`--force-resolution`).
/// * `-i/--installed` prepares only already-installed packages.
/// * `-u/--update` enables the test update repositories.
pub struct Prepare;

#[async_trait]
impl Command for Prepare {
    fn name(&self) -> &'static str {
        "prepare"
    }

    fn about(&self) -> Option<&'static str> {
        Some("Installs missing packages and updates existing packages.")
    }

    fn scope(&self) -> Scope {
        Scope::Explicit
    }

    fn configure(&self, cmd: clap::Command) -> clap::Command {
        add_allow_unassigned_arg(add_allow_removal_arg(add_hosts_arg(cmd)))
            .arg(
                Arg::new("force")
                    .short('f')
                    .long("force")
                    .action(ArgAction::SetTrue)
                    .help("force package installation"),
            )
            .arg(
                Arg::new("installed")
                    .short('i')
                    .long("installed")
                    .action(ArgAction::SetTrue)
                    .help("prepare only installed packages"),
            )
            .arg(
                Arg::new("update")
                    .short('u')
                    .long("update")
                    .action(ArgAction::SetTrue)
                    .help("enable test update repositories"),
            )
    }

    fn complete(&self, session: &Session, text: &str, line: &str) -> Vec<String> {
        complete_fanout_flags(session, &FLAGS, line, text)
    }

    async fn call(&self, session: &mut Session, args: &ArgMatches) -> CommandResult {
        let packages = require_packages(session, "prepare")?;
        drive(
            session,
            args,
            PerformOp::Prepare {
                packages,
                force: args.get_flag("force"),
                testing: args.get_flag("update"),
                installed_only: args.get_flag("installed"),
            },
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::testkit::{
        empty_session, matches, seed_package, session_with_failing_perform, session_with_hosts,
    };
    use crate::error::CommandError;

    #[test]
    fn complete_offers_own_flags_target_and_hosts() {
        let (session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "linux");
        let out = Prepare.complete(&session, "", "prepare ");
        for f in ["-t", "-i", "--installed", "-f", "--force", "-u", "--update"] {
            assert!(out.contains(&f.to_owned()), "missing {f}: {out:?}");
        }
        assert!(out.contains(&"h1".to_owned()), "{out:?}");
    }

    fn prepare_complete(text: &str, line: &str) -> Vec<String> {
        let (session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1", "h2"], "linux");
        Prepare.complete(&session, text, line)
    }

    #[test]
    fn complete_menu_order_offers_installed_before_force() {
        assert_eq!(
            prepare_complete("", "prepare "),
            [
                "-t",
                "--target",
                "-i",
                "--installed",
                "-f",
                "--force",
                "-u",
                "--update",
                "--allow-removal",
                "--allow-unassigned",
                "-T",
                "--template",
                "--all-templates",
                "SUSE:Maintenance:1:1",
                "h1",
                "h2",
            ]
        );
        assert_eq!(
            prepare_complete("--", "prepare --"),
            [
                "--target",
                "--installed",
                "--force",
                "--update",
                "--allow-removal",
                "--allow-unassigned",
                "--template",
                "--all-templates"
            ]
        );
    }

    #[test]
    fn complete_drops_used_flags_including_bundled_shorts() {
        assert_eq!(
            prepare_complete("-", "prepare -if -"),
            [
                "-t",
                "--target",
                "-u",
                "--update",
                "--allow-removal",
                "--allow-unassigned",
                "-T",
                "--template",
                "--all-templates"
            ]
        );
        assert_eq!(
            prepare_complete("-", "prepare --installed -u -"),
            [
                "-t",
                "--target",
                "-f",
                "--force",
                "--allow-removal",
                "--allow-unassigned",
                "-T",
                "--template",
                "--all-templates"
            ]
        );
    }

    #[test]
    fn complete_ignores_the_spelling_of_the_command_word() {
        assert_eq!(
            prepare_complete("-", "prep -t h1 -"),
            [
                "-i",
                "--installed",
                "-f",
                "--force",
                "-u",
                "--update",
                "--allow-removal",
                "--allow-unassigned",
                "-T",
                "--template",
                "--all-templates"
            ]
        );
    }

    #[test]
    fn complete_exact_flag_short_circuits_and_prefixes_reach_dynamic_names() {
        assert_eq!(prepare_complete("-u", "prepare "), ["-u"]);
        assert_eq!(prepare_complete("--force", "prepare "), ["--force"]);
        assert_eq!(
            prepare_complete("SUSE", "prepare SUSE"),
            ["SUSE:Maintenance:1:1"]
        );
        assert_eq!(prepare_complete("h", "prepare h"), ["h1", "h2"]);
        assert_eq!(prepare_complete("h1", "prepare h1"), ["h1"]);
    }

    #[test]
    fn name_and_fanout_scope() {
        assert_eq!(Prepare.name(), "prepare");
        assert_eq!(Prepare.scope(), Scope::Explicit);
    }

    #[test]
    fn flags_default_false_and_parse() {
        let d = matches(&Prepare, &[]);
        assert!(!d.get_flag("force") && !d.get_flag("installed") && !d.get_flag("update"));
        let a = matches(&Prepare, &["-f", "-i", "-u"]);
        assert!(a.get_flag("force") && a.get_flag("installed") && a.get_flag("update"));
    }

    #[tokio::test]
    async fn over_loaded_report_succeeds() {
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        seed_package(&mut session);
        let args = matches(&Prepare, &["-u"]);
        Prepare.call(&mut session, &args).await.unwrap();
        assert_eq!(session.targets().names(), vec!["h1"]);
        assert!(
            buf.contents().contains("prepare completed on h1"),
            "{}",
            buf.contents()
        );
    }

    #[tokio::test]
    async fn failure_errors_and_names_host() {
        let (mut session, buf) = session_with_failing_perform("SUSE:Maintenance:1:1", &["h1"]);
        seed_package(&mut session);
        let args = matches(&Prepare, &[]);
        let err = Prepare.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(m) if m.contains("h1")));
        assert!(!buf.contents().contains("completed"), "{}", buf.contents());
    }

    /// #396: a metadata-empty report must refuse, not print `prepare completed
    /// on h1`.
    #[tokio::test]
    async fn empty_package_list_errors_instead_of_success() {
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let args = matches(&Prepare, &[]);
        let err = Prepare.call(&mut session, &args).await.unwrap_err();
        assert!(
            matches!(&err, CommandError::Other(m) if m.contains("names no package")),
            "{err:?}"
        );
        assert!(
            !buf.contents().contains("completed"),
            "no success line: {}",
            buf.contents()
        );
    }

    #[tokio::test]
    async fn no_hosts_is_no_refhosts_defined() {
        // Past the requires_update guard, the empty selection is the error.
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &[], "ok");
        seed_package(&mut session);
        let args = matches(&Prepare, &[]);
        let err = Prepare.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::NoRefhostsDefined));
    }

    #[tokio::test]
    async fn no_template_loaded_errors() {
        // The requires_update guard fires first.
        let (mut session, _buf) = empty_session();
        let args = matches(&Prepare, &[]);
        let err = Prepare.call(&mut session, &args).await.unwrap_err();
        // The not-loaded guard outranks the #396 empty-metadata refusal, so
        // the message never claims a report is loaded when none is.
        assert!(
            matches!(&err, CommandError::Other(m) if m.contains("Metadata not loaded")),
            "{err:?}"
        );
        assert!(matches!(err, CommandError::Other(_)));
    }

    #[tokio::test]
    async fn a_minimal_report_is_refused_and_its_host_gets_no_command() {
        let (mut session, buf, conns) = crate::commands::testkit::no_targets_session(&["h1"]);
        // Unheld: a hold read placed before the refusal would fail first.
        session.hold_assumed = false;
        let args = matches(&Prepare, &[]);
        let err = Prepare.call(&mut session, &args).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "SUSE:SLFO:1.2:7819 is a minimal report: no product composes this update, so there is nothing to install; prepare ran nothing on any host"
        );
        assert!(conns[0].events().is_empty(), "{:?}", conns[0].events());
        assert_eq!(buf.contents(), "");
    }
}
