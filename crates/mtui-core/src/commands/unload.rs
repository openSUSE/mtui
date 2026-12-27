//! The `unload` command.

use async_trait::async_trait;
use clap::{Arg, ArgAction, ArgMatches};
use mtui_hosts::CloseRelease;

use crate::command::{Command, Scope};
use crate::commands::support::{
    Removal, discard_saved_copy, document_edits_guard, leftover_notices, package_diff_notices,
    update_left_guard,
};
use crate::error::{CommandError, CommandResult};
use crate::session::{ReportAccess, Session};
use crate::template_registry::RemoveReport;
use crate::template_scope::canonical_template_name;

/// Unloads one loaded template, closing only its host connections.
///
/// Other templates are untouched; unloading the active one promotes the next
/// remaining. It names its own target RRID, so it runs once ([`Scope::Single`])
/// — otherwise it would fan out under MCP and fail the second pass with a
/// not-loaded error.
///
/// A template whose report document holds edits no `commit` has uploaded is
/// refused before anything is torn down, unless `--discard-authored` is passed;
/// so is one whose update this session applied, or packages its `prepare` ran
/// for, are not rolled back on one of its hosts, unless `--force` is passed.
/// The reply warns about each enabled host whose packages changed since
/// connect or could not be compared.
pub struct Unload;

#[async_trait]
impl Command for Unload {
    fn name(&self) -> &'static str {
        "unload"
    }

    fn about(&self) -> Option<&'static str> {
        Some("Unloads one loaded template, closing only its host connections.")
    }

    fn scope(&self) -> Scope {
        Scope::Single
    }

    fn reads_resolved_report(&self) -> bool {
        // Names its own RRID and drops the guard before removing the entry.
        false
    }

    fn requires_canonical_session(&self, _argv: &[String]) -> bool {
        true
    }

    fn configure(&self, cmd: clap::Command) -> clap::Command {
        cmd.arg(
            Arg::new("rrid")
                .required(true)
                .value_name("RRID")
                .help("RRID of the loaded template to unload"),
        )
        .arg(
            Arg::new("discard_authored")
                .long("discard-authored")
                .action(ArgAction::SetTrue)
                .help(
                    "unload even though the report document holds edits that were never committed",
                ),
        )
        .arg(
            Arg::new("force")
                .long("force")
                .action(ArgAction::SetTrue)
                .help(
                    "unload even though an update this session applied, or packages its prepare \
                     ran for, were not rolled back on one of its hosts",
                ),
        )
    }

    fn complete(&self, session: &Session, text: &str, _line: &str) -> Vec<String> {
        let mut out: Vec<String> = ["--discard-authored", "--force"]
            .iter()
            .filter(|f| f.starts_with(text))
            .map(|s| (*s).to_owned())
            .collect();
        out.extend(
            session
                .templates
                .rrids()
                .into_iter()
                .filter(|r| r.starts_with(text)),
        );
        out
    }

    async fn call(&self, session: &mut Session, args: &ArgMatches) -> CommandResult {
        let rrid =
            canonical_template_name(args.get_one::<String>("rrid").expect("rrid is required"));
        if !session.templates.contains(&rrid) {
            return Err(CommandError::TemplateNotLoaded(rrid));
        }
        let discard = args.get_flag("discard_authored");
        document_edits_guard(session, &rrid, discard)?;
        if !args.get_flag("force") {
            match session.with_report(&rrid, |r| r.base().targets.leftovers()) {
                Ok(leftovers) => {
                    update_left_guard(session, &leftovers, Removal::Template(&rrid), false)?;
                }
                Err(ReportAccess::Busy) => return Err(CommandError::TemplateBusy(rrid)),
                Err(ReportAccess::NotLoaded) => return Err(CommandError::TemplateNotLoaded(rrid)),
            }
        }
        // Through the report, which holds the saved copy's lock if it owns one.
        let discarded = if discard {
            discard_saved_copy(session, &rrid).await
        } else {
            None
        };
        session.unsaved_logs(&rrid).write().await;
        // `remove` locks the target entry to tear it down, self-deadlocking when
        // that is the entry this session's guard holds. The registry pointer is
        // left alone, so `remove` still promotes the survivor.
        session.release_active_guard();
        // Removal releases the arbiter claim + remote pool/operation locks and
        // closes the hosts (bounded) before the entry drops. As in `quit`,
        // teardown failures are logged and unload still succeeds; an entry
        // another call holds past the budget is refused and stays loaded.
        let removed = session.templates.remove(&rrid).await?;
        session.close_command_logs(&rrid);
        session.forget_detached_logs(&rrid);
        match discarded {
            Some((_, Err(e))) => session.display.println(&format!("warning: {e}")),
            Some((Some(path), Ok(mtui_testreport::Discarded::Held))) => {
                session.display.println(&format!(
                    "warning: the uncommitted edits in {} belong to another running mtui and \
                     were not deleted",
                    path.display()
                ));
            }
            _ => {}
        }
        for (host, err) in &removed.failed {
            tracing::warn!("failed to disconnect from {host}: {err}");
        }
        for host in &removed.stragglers {
            tracing::warn!("still disconnecting from {host}");
        }
        session.display.println(&summary(&rrid, &removed));
        for line in leftover_notices(&removed.leftovers)
            .into_iter()
            .chain(package_diff_notices(&removed.package_diffs))
        {
            session.display.println(&line);
        }
        Ok(())
    }
}

/// The one-line `unload` result, counting each kind of unfinished teardown.
fn summary(rrid: &str, removed: &RemoveReport) -> String {
    let mut msg = format!("unloaded {rrid}");
    if !removed.release_unfinished.is_empty()
        || !removed.failed.is_empty()
        || !removed.stragglers.is_empty()
    {
        let unfinished = removed
            .release_unfinished
            .values()
            .filter(|why| **why == CloseRelease::Unfinished)
            .count();
        msg.push_str(&format!(" ({unfinished} lock release unfinished, "));
        let failed = removed.release_unfinished.len() - unfinished;
        if failed > 0 {
            msg.push_str(&format!("{failed} lock release failed, "));
        }
        msg.push_str(&format!(
            "{} failed to disconnect, {} still disconnecting)",
            removed.failed.len(),
            removed.stragglers.len()
        ));
    }
    msg
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::testkit::{empty_session, fake_report, matches, session_with_hosts};

    #[test]
    fn summary_counts_an_unfinished_pool_claim_release() {
        let removed = RemoveReport {
            release_unfinished: [("hung".to_owned(), CloseRelease::Unfinished)].into(),
            ..RemoveReport::default()
        };
        assert_eq!(
            summary("SUSE:Maintenance:1:1", &removed),
            "unloaded SUSE:Maintenance:1:1 (1 lock release unfinished, 0 failed to disconnect, 0 still disconnecting)"
        );
        assert_eq!(
            summary("SUSE:Maintenance:1:1", &RemoveReport::default()),
            "unloaded SUSE:Maintenance:1:1"
        );
    }

    #[test]
    fn summary_counts_a_failed_only_unload() {
        let removed = RemoveReport {
            failed: vec![("h1".to_owned(), "boom".to_owned())],
            ..RemoveReport::default()
        };
        assert_eq!(
            summary("SUSE:Maintenance:1:1", &removed),
            "unloaded SUSE:Maintenance:1:1 (0 lock release unfinished, 1 failed to disconnect, 0 still disconnecting)"
        );
    }

    #[test]
    fn summary_keeps_each_count_in_its_own_slot() {
        let removed = RemoveReport {
            release_unfinished: [("r1".to_owned(), CloseRelease::Unfinished)].into(),
            failed: vec![
                ("f1".to_owned(), "boom".to_owned()),
                ("f2".to_owned(), "boom".to_owned()),
            ],
            stragglers: vec!["s1".to_owned(), "s2".to_owned(), "s3".to_owned()],
            ..RemoveReport::default()
        };
        assert_eq!(
            summary("SUSE:Maintenance:1:1", &removed),
            "unloaded SUSE:Maintenance:1:1 (1 lock release unfinished, 2 failed to disconnect, 3 still disconnecting)"
        );
    }

    #[test]
    fn name_and_single_scope() {
        assert_eq!(Unload.name(), "unload");
        assert_eq!(Unload.scope(), Scope::Single);
    }

    #[tokio::test]
    async fn unload_loaded_template_removes_it() {
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        session
            .templates
            .add(fake_report("SUSE:Maintenance:2:2", &["h2"], "ok"));
        let args = matches(&Unload, &["SUSE:Maintenance:2:2"]);
        Unload.call(&mut session, &args).await.unwrap();
        assert!(!session.templates.contains("SUSE:Maintenance:2:2"));
        assert!(session.templates.contains("SUSE:Maintenance:1:1"));
        // A success line reaches the display so the MCP result is never empty.
        assert!(
            buf.contents().contains("unloaded SUSE:Maintenance:2:2"),
            "{:?}",
            buf.contents()
        );
    }

    #[tokio::test]
    async fn short_rrid_unloads_the_canonical_entry() {
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        session
            .templates
            .add(fake_report("SUSE:Maintenance:2:2", &["h2"], "ok"));
        let args = matches(&Unload, &["S:M:2:2"]);
        Unload.call(&mut session, &args).await.unwrap();
        assert!(!session.templates.contains("SUSE:Maintenance:2:2"));
        let out = buf.contents();
        assert!(out.contains("unloaded SUSE:Maintenance:2:2"), "{out:?}");
        assert!(!out.contains("S:M:"), "{out:?}");
    }

    #[tokio::test]
    async fn short_rrid_miss_reports_the_canonical_id() {
        let (mut session, _buf) = empty_session();
        let args = matches(&Unload, &["S:M:9:9"]);
        let err = Unload.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(
            err,
            CommandError::TemplateNotLoaded(r) if r == "SUSE:Maintenance:9:9"
        ));
    }

    #[tokio::test]
    async fn unload_releases_pool_claims_and_closes_hosts() {
        // Unload must release the arbiter ownership, not just drop the entry.
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        session
            .templates
            .add(fake_report("SUSE:Maintenance:2:2", &["h2"], "ok"));

        let owner = (
            session.templates.id().to_owned(),
            "SUSE:Maintenance:1:1".to_owned(),
        );
        let arbiter = mtui_hosts::get_arbiter();
        assert!(arbiter.try_acquire("unload-claim-h1", &owner));
        // The active template, so mutate it through the session's handle rather
        // than a locked registry entry.
        session
            .metadata_mut()
            .base_mut()
            .pool_claims
            .insert("unload-claim-h1".to_owned());

        let args = matches(&Unload, &["SUSE:Maintenance:1:1"]);
        Unload.call(&mut session, &args).await.unwrap();

        assert!(!session.templates.contains("SUSE:Maintenance:1:1"));
        assert_eq!(
            session.templates.active_rrid(),
            Some("SUSE:Maintenance:2:2"),
            "the survivor is promoted"
        );
        assert!(
            arbiter.owner_of("unload-claim-h1").is_none(),
            "the unloaded report's arbiter claim is released"
        );
    }

    /// Only a release cut off by its budget counts as unfinished.
    #[tokio::test(start_paused = true)]
    async fn unload_counts_a_failed_lock_release_apart_from_an_unfinished_one() {
        use std::sync::atomic::Ordering;

        use mtui_hosts::MockConnection;

        use crate::commands::testkit::target_with;
        use crate::template_registry::tests::{CLOSE_TIMEOUT_LOCK, CLOSE_TIMEOUT_MS};

        let _budget = CLOSE_TIMEOUT_LOCK.lock().await;
        CLOSE_TIMEOUT_MS.store(50, Ordering::SeqCst);
        let mut replies = Vec::new();
        for (failing, hung) in [(1, 0), (0, 1), (2, 1)] {
            let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
            for i in 0..failing + hung {
                let mut target = target_with(&format!("left{i}"), |c: MockConnection| {
                    if i < failing {
                        c.failing_sftp_remove()
                    } else {
                        c.with_blocking_sftp_remove(std::sync::Arc::default())
                    }
                });
                target.lock("").await.expect("operation lock taken");
                let left = mtui_testreport::Unattached {
                    target,
                    pool: false,
                };
                session.metadata_mut().base_mut().unattached.push(left);
            }
            let args = matches(&Unload, &["SUSE:Maintenance:1:1"]);
            Unload.call(&mut session, &args).await.unwrap();
            replies.push(buf.contents().lines().next().unwrap().to_owned());
        }
        CLOSE_TIMEOUT_MS.store(u64::MAX, Ordering::SeqCst);

        assert_eq!(
            replies,
            [
                "unloaded SUSE:Maintenance:1:1 (0 lock release unfinished, 1 lock release \
                 failed, 0 failed to disconnect, 0 still disconnecting)",
                "unloaded SUSE:Maintenance:1:1 (1 lock release unfinished, 0 failed to disconnect, 0 \
                 still disconnecting)",
                "unloaded SUSE:Maintenance:1:1 (1 lock release unfinished, 2 lock release \
                 failed, 0 failed to disconnect, 0 still disconnecting)",
            ]
        );
    }

    /// The lock is taken over a link that is down by the close, so the
    /// release is skipped and the hold survives the teardown.
    #[tokio::test]
    async fn unload_names_a_lock_left_on_a_host() {
        use mtui_hosts::{MockConnection, Target};
        use mtui_types::enums::TargetState;

        let mut down = Target::with_connection(
            "h1",
            TargetState::Enabled,
            Box::new(MockConnection::new("h1").inactive()),
        );
        down.lock("").await.expect("operation lock taken");
        let mut clean = Target::with_connection(
            "h2",
            TargetState::Enabled,
            Box::new(MockConnection::new("h2")),
        );
        clean.lock("").await.expect("operation lock taken");
        let (mut session, buf) = crate::commands::testkit::session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![down, clean],
        );

        let args = matches(&Unload, &["SUSE:Maintenance:1:1"]);
        Unload.call(&mut session, &args).await.unwrap();

        let out = buf.contents();
        assert!(out.contains("unloaded SUSE:Maintenance:1:1"), "{out}");
        assert!(
            out.contains(
                "warning: h1: operation lock not released (link down); unless the host \
                 reboots, it stays until it is older than [lock] stale_age or someone runs \
                 `unlock -t h1 -f` once the host is attached (`add_host -t h1` with \
                 no update loaded)"
            ),
            "{out}"
        );
        assert!(!out.contains("h2:"), "h2 released its lock: {out}");
    }

    /// Catches an unload that skips the comparison, warns on an unchanged
    /// host, or refuses on a host it could not compare.
    #[tokio::test]
    async fn unload_names_each_changed_or_uncompared_host() {
        use crate::commands::testkit::{baselined, listings, session_with_targets};

        let (changed, c1) = baselined("h1", "a 0:1-1 x86_64\n", "a 0:1-2 x86_64\n").await;
        let (same, c2) = baselined("h2", "a 0:1-1 x86_64\n", "a 0:1-1 x86_64\n").await;
        let (unread, _) = baselined("h3", "", "a 0:1-1 x86_64\n").await;
        let (mut session, buf) =
            session_with_targets("SUSE:Maintenance:1:1", vec![changed, same, unread]);

        let args = matches(&Unload, &["SUSE:Maintenance:1:1"]);
        Unload.call(&mut session, &args).await.unwrap();

        assert!(!session.templates.contains("SUSE:Maintenance:1:1"));
        assert_eq!(
            buf.contents(),
            "unloaded SUSE:Maintenance:1:1\n\
             warning: h1: packages changed since mtui connected it: added 0, removed 0, \
             changed 1\n\
             warning: h3: packages not compared with those at connect: no package baseline: \
             the listing named no package\n"
        );
        assert_eq!((listings(&c1), listings(&c2)), (2, 2));
    }

    /// Catches a comparison outside the close budget, which would hold the
    /// call, and the report's entry, for the whole 10 s listing.
    #[tokio::test(start_paused = true)]
    async fn unload_names_a_host_that_answers_past_the_budget() {
        use std::sync::atomic::Ordering;
        use std::time::Duration;

        use crate::commands::testkit::{baselined_with, session_with_targets};
        use crate::template_registry::tests::{CLOSE_TIMEOUT_LOCK, CLOSE_TIMEOUT_MS};

        let _budget = CLOSE_TIMEOUT_LOCK.lock().await;
        let slow = |c: mtui_hosts::MockConnection| c.with_run_delay(Duration::from_secs(10));
        let (t, _) = baselined_with("h1", "a 0:1-1 x86_64\n", "a 0:1-2 x86_64\n", slow).await;
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", vec![t]);

        CLOSE_TIMEOUT_MS.store(50, Ordering::SeqCst);
        let start = tokio::time::Instant::now();
        let args = matches(&Unload, &["SUSE:Maintenance:1:1"]);
        let unloaded = Unload.call(&mut session, &args).await;
        let elapsed = start.elapsed();
        CLOSE_TIMEOUT_MS.store(u64::MAX, Ordering::SeqCst);

        unloaded.unwrap();
        assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
        assert!(!session.templates.contains("SUSE:Maintenance:1:1"));
        assert!(
            buf.contents().contains(
                "warning: h1: packages not compared with those at connect: no answer within \
                 the budget\n"
            ),
            "{}",
            buf.contents()
        );
    }

    /// A template other than the active one is compared through its own entry.
    #[tokio::test]
    async fn unload_compares_a_non_active_template() {
        use crate::commands::testkit::{baselined, listings};

        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let (t, conn) = baselined("h2", "a 0:1-1 x86_64\n", "b 0:1-1 noarch\n").await;
        let mut base = mtui_testreport::TestReportBase::new(mtui_config::Config::default());
        base.targets = mtui_hosts::HostsGroup::new(vec![t], false);
        base.rrid = "SUSE:Maintenance:2:2".parse().ok();
        session
            .templates
            .add(crate::commands::testkit::fake_report_from_base(base));

        let args = matches(&Unload, &["SUSE:Maintenance:2:2"]);
        Unload.call(&mut session, &args).await.unwrap();

        assert_eq!(listings(&conn), 2);
        assert_eq!(
            buf.contents(),
            "unloaded SUSE:Maintenance:2:2\n\
             warning: h2: packages changed since mtui connected it: added 1, removed 1, \
             changed 0\n"
        );
    }

    fn applied(host: &str) -> mtui_hosts::Target {
        let mut t = mtui_hosts::Target::with_connection(
            host,
            mtui_types::enums::TargetState::Enabled,
            Box::new(mtui_hosts::MockConnection::new(host)),
        );
        t.note_update_applied(
            Some("SUSE:Maintenance:1:1"),
            &["pkg-a".to_owned()],
            mtui_hosts::Applied::Partly,
        );
        t
    }

    fn refusal(rrid: &str, hosts: &str) -> String {
        format!(
            "unload refused, {rrid} stays loaded: this session's update or `prepare` is still \
             on {hosts}; run `downgrade` there first (`uninstall` also settles packages only \
             `prepare` ran for), or pass --force (force=true over MCP) to unload anyway"
        )
    }

    const PARTLY_LINE: &str =
        "h1: SUSE:Maintenance:1:1 may be partly applied (pkg-a) and not rolled back";

    #[tokio::test]
    async fn unload_refuses_a_template_with_an_update_left_applied() {
        let (mut session, buf) = crate::commands::testkit::session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![applied("h1")],
        );
        let args = matches(&Unload, &["SUSE:Maintenance:1:1"]);
        let err = Unload.call(&mut session, &args).await.unwrap_err();
        assert!(
            matches!(&err, CommandError::Other(m) if *m == refusal("SUSE:Maintenance:1:1", "h1")),
            "{err:?}"
        );
        assert!(session.templates.contains("SUSE:Maintenance:1:1"));
        assert!(session.targets().contains("h1"));
        assert_eq!(buf.contents().trim_end(), PARTLY_LINE);
    }

    #[tokio::test]
    async fn force_unloads_and_still_warns() {
        let (mut session, buf) = crate::commands::testkit::session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![applied("h1")],
        );
        let args = matches(&Unload, &["SUSE:Maintenance:1:1", "--force"]);
        Unload.call(&mut session, &args).await.unwrap();
        assert!(!session.templates.contains("SUSE:Maintenance:1:1"));
        assert_eq!(
            buf.contents(),
            format!("unloaded SUSE:Maintenance:1:1\nwarning: {PARTLY_LINE}\n")
        );
    }

    #[tokio::test]
    async fn a_non_active_template_is_judged_by_its_own_hosts() {
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        session
            .templates
            .add(fake_report("SUSE:Maintenance:2:2", &["h2"], "ok"));
        session
            .with_report_mut("SUSE:Maintenance:2:2", |r| {
                r.base_mut().targets.targets_mut().for_each(|t| {
                    t.note_update_applied(
                        None,
                        &["pkg-a".to_owned()],
                        mtui_hosts::Applied::Confirmed,
                    );
                });
            })
            .unwrap();

        let args = matches(&Unload, &["SUSE:Maintenance:2:2"]);
        let err = Unload.call(&mut session, &args).await.unwrap_err();
        assert!(
            matches!(&err, CommandError::Other(m) if *m == refusal("SUSE:Maintenance:2:2", "h2")),
            "{err:?}"
        );
        assert!(session.templates.contains("SUSE:Maintenance:2:2"));

        let args = matches(&Unload, &["SUSE:Maintenance:1:1"]);
        Unload.call(&mut session, &args).await.unwrap();
        assert!(!session.templates.contains("SUSE:Maintenance:1:1"));
    }

    /// `--discard-authored` skips the edits check, so only this guard reads the
    /// entry: a held one must refuse at once rather than pass as clean and wait
    /// out the teardown budget.
    #[tokio::test(start_paused = true)]
    async fn a_held_template_is_busy_not_clean() {
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        session
            .templates
            .add(fake_report("SUSE:Maintenance:2:2", &["h2"], "ok"));
        let entry = session.templates.handle("SUSE:Maintenance:2:2").unwrap();
        let _held = entry.lock().await;

        let start = tokio::time::Instant::now();
        let args = matches(&Unload, &["SUSE:Maintenance:2:2", "--discard-authored"]);
        let err = Unload.call(&mut session, &args).await.unwrap_err();
        assert!(
            matches!(&err, CommandError::TemplateBusy(r) if r == "SUSE:Maintenance:2:2"),
            "{err:?}"
        );
        assert_eq!(tokio::time::Instant::now(), start, "refused at once");
        assert!(session.templates.contains("SUSE:Maintenance:2:2"));
    }

    #[tokio::test]
    async fn unload_missing_template_errors() {
        let (mut session, _buf) = empty_session();
        let args = matches(&Unload, &["SUSE:Maintenance:9:9"]);
        let err = Unload.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(
            err,
            CommandError::TemplateNotLoaded(r) if r == "SUSE:Maintenance:9:9"
        ));
    }

    #[tokio::test]
    async fn unload_of_a_dirty_template_is_refused_and_keeps_it_loaded() {
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        session.metadata_mut().base_mut().document_dirty = true;

        let args = matches(&Unload, &["SUSE:Maintenance:1:1"]);
        let err = Unload.call(&mut session, &args).await.unwrap_err();

        assert!(
            matches!(&err, CommandError::Other(m) if m.contains("--discard-authored")),
            "{err:?}"
        );
        assert!(session.templates.contains("SUSE:Maintenance:1:1"));
        assert!(!buf.contents().contains("unloaded"));
    }

    #[tokio::test]
    async fn discard_authored_unloads_a_dirty_template() {
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        session.metadata_mut().base_mut().document_dirty = true;

        let args = matches(&Unload, &["SUSE:Maintenance:1:1", "--discard-authored"]);
        Unload.call(&mut session, &args).await.unwrap();

        assert!(!session.templates.contains("SUSE:Maintenance:1:1"));
    }

    #[test]
    fn complete_offers_loaded_rrids() {
        let (session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let candidates = Unload.complete(&session, "SUSE", "unload SUSE");
        assert_eq!(candidates, vec!["SUSE:Maintenance:1:1".to_owned()]);
    }

    #[test]
    fn complete_offers_the_force_flag() {
        let (session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let candidates = Unload.complete(&session, "--f", "unload --f");
        assert_eq!(candidates, vec!["--force".to_owned()]);
    }

    #[test]
    fn complete_offers_the_discard_flag() {
        let (session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let candidates = Unload.complete(&session, "--d", "unload --d");
        assert_eq!(candidates, vec!["--discard-authored".to_owned()]);
    }

    /// `unload` and `checkout` with `--discard-authored` and the saved copy.
    mod saved_edits {
        use crate::commands::saved_edits_testkit::*;

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn checkout_and_unload_with_discard_delete_the_copy() {
            let _oscrc = crate::commands::testkit::NoOscrc::set();
            let tmp = tempfile::tempdir().unwrap();
            let server = serving().await;
            let (mut session, _buf) = session_in(tmp.path(), &server);
            load(&mut session, &[]).await.unwrap();
            let mark = |session: &mut Session| {
                session
                    .with_report_mut(RRID, |r| r.base_mut().mark_document_authored(&["/comment"]))
                    .unwrap()
                    .expect("saved");
            };

            mark(&mut session);
            assert!(saved_file(tmp.path()).is_file());
            let args = matches(&crate::commands::Checkout, &["--discard-authored"]);
            crate::commands::Checkout
                .call(&mut session, &args)
                .await
                .unwrap();
            assert!(!saved_file(tmp.path()).exists(), "checkout");

            mark(&mut session);
            let args = matches(&crate::commands::Unload, &[RRID, "--discard-authored"]);
            crate::commands::Unload
                .call(&mut session, &args)
                .await
                .unwrap();
            assert!(!saved_file(tmp.path()).exists(), "unload");
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn the_refusal_precedes_the_discard() {
            let _oscrc = crate::commands::testkit::NoOscrc::set();
            let tmp = tempfile::tempdir().unwrap();
            let server = serving().await;
            let (mut session, _buf) = session_in(tmp.path(), &server);
            load(&mut session, &[]).await.unwrap();
            session
                .with_report_mut(RRID, |r| {
                    let base = r.base_mut();
                    base.mark_document_authored(&["/comment"]).expect("saved");
                    let mut t = mtui_hosts::Target::with_connection(
                        "h1",
                        mtui_types::enums::TargetState::Enabled,
                        Box::new(mtui_hosts::MockConnection::new("h1")),
                    );
                    t.note_prepared(&["pkg-a".to_owned()]);
                    base.targets.add(t);
                })
                .unwrap();
            assert!(saved_file(tmp.path()).is_file());

            let args = matches(&crate::commands::Unload, &[RRID, "--discard-authored"]);
            let err = crate::commands::Unload
                .call(&mut session, &args)
                .await
                .unwrap_err();
            assert!(
                matches!(&err, CommandError::Other(m) if m.starts_with("unload refused")),
                "{err:?}"
            );
            assert!(saved_file(tmp.path()).is_file(), "the saved copy is kept");
            assert!(session.templates.contains(RRID));
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn unload_reports_a_failed_delete() {
            let _oscrc = crate::commands::testkit::NoOscrc::set();
            let tmp = tempfile::tempdir().unwrap();
            let server = serving().await;
            let path_ = saved_file(tmp.path());
            std::fs::create_dir_all(path_.join("keep")).unwrap();
            let (mut session, buf) = session_in(tmp.path(), &server);
            load(&mut session, &[]).await.unwrap();

            let args = matches(&crate::commands::Unload, &[RRID, "--discard-authored"]);
            crate::commands::Unload
                .call(&mut session, &args)
                .await
                .unwrap();

            let want = format!(
                "warning: could not delete the saved edits in {}",
                path_.display()
            );
            assert!(buf.contents().contains(&want), "{}", buf.contents());
        }
    }
}
