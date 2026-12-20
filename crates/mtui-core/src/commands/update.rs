//! The `update` command.

use std::sync::LazyLock;

use async_trait::async_trait;
use clap::{Arg, ArgAction, ArgMatches};

use super::perform::{PerformOp, add_allow_removal_arg, drive};
use super::review_hold::add_allow_unassigned_arg;
use super::support::{
    CompletionFlags, add_hosts_arg, complete_fanout_flags, completion_flags, require_packages,
};
use crate::command::{Command, Scope};
use crate::error::{CommandError, CommandResult};
use crate::session::Session;

static FLAGS: LazyLock<CompletionFlags> = LazyLock::new(|| {
    completion_flags(
        &Update,
        &[
            "hosts",
            "noprepare",
            "newpackage",
            "allow_removal",
            "allow_unassigned",
            "template",
            "all_templates",
        ],
    )
});

/// Applies the testing update to the target hosts.
///
/// Drives
/// [`TestReport::perform_update`](mtui_testreport::TestReport::perform_update):
/// optional prepare, pre/post package checks, repo add, per-host update + check,
/// transactional reboot, two-phase repo cleanup.
///
/// * `--noprepare` skips the initial prepare procedure.
/// * `--newpackage` installs new packages (a testing prepare) after the update.
/// * `--allow-removal` skips the removal guard on both prepares, the initial
///   one and the `--newpackage` one, and on the rollback of a failed update,
///   which then forces its downgrade (`--force-resolution`).
pub struct Update;

#[async_trait]
impl Command for Update {
    fn name(&self) -> &'static str {
        "update"
    }

    fn about(&self) -> Option<&'static str> {
        Some("Applies the testing update to the target hosts.")
    }

    fn scope(&self) -> Scope {
        Scope::Explicit
    }

    fn configure(&self, cmd: clap::Command) -> clap::Command {
        add_allow_unassigned_arg(add_allow_removal_arg(add_hosts_arg(cmd)))
            .mut_arg("allow_removal", |arg| {
                arg.help(
                    "commit both prepares even when their dry run would remove a protected \
                     package or cannot be read, and roll a failed update back without its dry \
                     run, forcing the solver's removals",
                )
            })
            .arg(
                Arg::new("newpackage")
                    .long("newpackage")
                    .action(ArgAction::SetTrue)
                    .help("Install new packages after update"),
            )
            .arg(
                Arg::new("noprepare")
                    .long("noprepare")
                    .action(ArgAction::SetTrue)
                    .help("Skip prepare procedure"),
            )
    }

    fn complete(&self, session: &Session, text: &str, line: &str) -> Vec<String> {
        complete_fanout_flags(session, &FLAGS, line, text)
    }

    async fn call(&self, session: &mut Session, args: &ArgMatches) -> CommandResult {
        tracing::info!("Updating");
        require_packages(session, "update")?;
        let noprepare = args.get_flag("noprepare");
        let newpackage = args.get_flag("newpackage");
        // Read before the drive so it survives an error path.
        let rrid = session.metadata().id();
        let result = drive(
            session,
            args,
            PerformOp::Update {
                noprepare,
                newpackage,
            },
        )
        .await;
        match &result {
            Ok(()) => {
                session.notify_user(&format!("updating {rrid} finished"), false);
                tracing::info!("done");
            }
            // Refused before any host was touched: nothing to notify.
            Err(CommandError::ReviewNotHeld(_)) => {}
            Err(_) => {
                session.notify_user(&format!("updating {rrid} failed"), true);
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::testkit::{
        empty_session, matches, seed_package, session_with_failing_update, session_with_hosts,
    };

    #[test]
    fn complete_offers_own_flags_target_and_hosts() {
        let (session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "linux");
        let out = Update.complete(&session, "", "update ");
        for f in ["-t", "--noprepare", "--newpackage"] {
            assert!(out.contains(&f.to_owned()), "missing {f}: {out:?}");
        }
        assert!(out.contains(&"h1".to_owned()), "{out:?}");
    }

    fn update_complete(text: &str, line: &str) -> Vec<String> {
        let (session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1", "h2"], "linux");
        Update.complete(&session, text, line)
    }

    #[test]
    fn complete_menu_order_is_target_own_flags_templates_rrids_hosts() {
        assert_eq!(
            update_complete("", "update "),
            [
                "-t",
                "--target",
                "--noprepare",
                "--newpackage",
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
            update_complete("--", "update --"),
            [
                "--target",
                "--noprepare",
                "--newpackage",
                "--allow-removal",
                "--allow-unassigned",
                "--template",
                "--all-templates"
            ]
        );
    }

    #[test]
    fn complete_drops_a_used_flag_under_either_spelling() {
        assert_eq!(
            update_complete("-", "update -t h1 --noprepare -"),
            [
                "--newpackage",
                "--allow-removal",
                "--allow-unassigned",
                "-T",
                "--template",
                "--all-templates"
            ]
        );
        assert_eq!(
            update_complete("-", "update --target h1 --newpackage -"),
            [
                "--noprepare",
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
            update_complete("-", "upd --noprepare -"),
            [
                "-t",
                "--target",
                "--newpackage",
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
        assert_eq!(update_complete("-t", "update "), ["-t"]);
        assert_eq!(
            update_complete("--all-templates", "update "),
            ["--all-templates"]
        );
        assert_eq!(
            update_complete("SUSE", "update SUSE"),
            ["SUSE:Maintenance:1:1"]
        );
        assert_eq!(update_complete("h", "update h"), ["h1", "h2"]);
        assert_eq!(update_complete("h1", "update h1"), ["h1"]);
    }

    #[test]
    fn name_and_fanout_scope() {
        assert_eq!(Update.name(), "update");
        assert_eq!(Update.scope(), Scope::Explicit);
    }

    #[test]
    fn flags_default_false_and_parse() {
        let d = matches(&Update, &[]);
        assert!(!d.get_flag("noprepare") && !d.get_flag("newpackage"));
        assert!(!d.get_flag("allow_removal"));
        let a = matches(&Update, &["--noprepare", "--newpackage", "--allow-removal"]);
        assert!(a.get_flag("noprepare") && a.get_flag("newpackage"));
        assert!(a.get_flag("allow_removal"));
    }

    #[tokio::test]
    async fn over_loaded_report_succeeds() {
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        seed_package(&mut session);
        let args = matches(&Update, &["--noprepare"]);
        Update.call(&mut session, &args).await.unwrap();
        assert_eq!(session.targets().names(), vec!["h1"]);
    }

    #[tokio::test]
    async fn success_fires_finished_notification() {
        use std::sync::{Arc, Mutex};
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        seed_package(&mut session);
        let seen = Arc::new(Mutex::new(Vec::<(String, bool)>::new()));
        let sink = Arc::clone(&seen);
        session.set_notify_sink(Box::new(move |msg: &str, err: bool| {
            sink.lock().unwrap().push((msg.to_owned(), err));
        }));
        let args = matches(&Update, &["--noprepare"]);
        Update.call(&mut session, &args).await.unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "expected exactly one toast: {seen:?}");
        assert!(seen[0].0.contains("finished"), "got: {:?}", seen[0]);
        assert!(!seen[0].1, "success toast must not be error-class");
    }

    #[tokio::test]
    async fn no_notification_when_sink_unset() {
        // Headless (no sink): notify_user is a no-op and the command succeeds.
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        seed_package(&mut session);
        let args = matches(&Update, &["--noprepare"]);
        assert!(!session.notify_user("probe", false));
        Update.call(&mut session, &args).await.unwrap();
    }

    #[tokio::test]
    async fn failure_fires_failed_notification_and_returns_err() {
        use std::sync::{Arc, Mutex};
        // A failing perform_update must surface as Err and fire exactly one
        // *error*-class toast.
        let (mut session, _buf) = session_with_failing_update("SUSE:Maintenance:1:1", &["h1"]);
        seed_package(&mut session);
        let seen = Arc::new(Mutex::new(Vec::<(String, bool)>::new()));
        let sink = Arc::clone(&seen);
        session.set_notify_sink(Box::new(move |msg: &str, err: bool| {
            sink.lock().unwrap().push((msg.to_owned(), err));
        }));
        let args = matches(&Update, &["--noprepare"]);
        let err = Update.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(_)), "got: {err:?}");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "expected exactly one toast: {seen:?}");
        assert!(seen[0].0.contains("failed"), "got: {:?}", seen[0]);
        assert!(seen[0].1, "failure toast must be error-class");
    }

    /// #396: a metadata-empty report refuses rather than printing success.
    #[tokio::test]
    async fn empty_package_list_errors_instead_of_success() {
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let args = matches(&Update, &[]);
        let err = Update.call(&mut session, &args).await.unwrap_err();
        assert!(
            matches!(&err, CommandError::Other(m) if m.contains("names no package")),
            "{err:?}"
        );
        assert!(!buf.contents().contains("completed"), "{}", buf.contents());
    }

    #[tokio::test]
    async fn no_hosts_is_no_refhosts_defined() {
        // Past the requires_update guard, the empty selection is the error.
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &[], "ok");
        seed_package(&mut session);
        let args = matches(&Update, &[]);
        let err = Update.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::NoRefhostsDefined));
    }

    #[tokio::test]
    async fn no_template_loaded_errors() {
        let (mut session, _buf) = empty_session();
        let args = matches(&Update, &[]);
        let err = Update.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(_)));
    }

    #[tokio::test]
    async fn a_minimal_report_is_refused_and_its_host_gets_no_command() {
        let (mut session, buf, conns) = crate::commands::testkit::no_targets_session(&["h1"]);
        // Unheld: a hold read placed before the refusal would fail first.
        session.hold_assumed = false;
        let args = matches(&Update, &[]);
        let err = Update.call(&mut session, &args).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "SUSE:SLFO:1.2:7819 is a minimal report: no product composes this update, so there is nothing to install; update ran nothing on any host"
        );
        assert!(conns[0].events().is_empty(), "{:?}", conns[0].events());
        assert_eq!(buf.contents(), "");
    }
}
