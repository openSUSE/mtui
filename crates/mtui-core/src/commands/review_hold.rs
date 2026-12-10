//! The review-hold check: `update`, `prepare`, `install`, `downgrade` and
//! `add_host` refuse host work on a loaded update whose review the caller does
//! not hold.
//!
//! The holder is read fresh on every call, the way `approve` reads it: on Gitea
//! the group's last assign marker, on OBS every open qam group review of a
//! group the caller belongs to. A read that fails, times out or has no
//! credentials refuses; it never counts as held.

use std::future::Future;
use std::time::Duration;

use clap::{Arg, ArgAction, ArgMatches};
use mtui_datasources::PullHold;
use mtui_datasources::obs::gate::{GroupGate, GroupOwner, GroupVerdict, ReviewOverview};
use mtui_types::RequestReviewID;
use thiserror::Error;
use tokio_util::sync::CancellationToken;

use crate::commands::apicall::{gitea_client, is_gitea_workflow, osc_client};
use crate::commands::open_groups;
use crate::commands::support::{one_line, require_update};
use crate::error::{CommandError, CommandResult};
use crate::session::Session;

/// The id of `--allow-unassigned`.
pub(crate) const ALLOW_UNASSIGNED: &str = "allow_unassigned";

/// How long the check waits for the holder to be read.
pub(crate) const HOLD_READ_BUDGET: Duration = Duration::from_secs(30);

/// The most groups a refusal names.
const MAX_LISTED: usize = 10;

/// Adds `--allow-unassigned` to a command the check guards.
pub(super) fn add_allow_unassigned_arg(cmd: clap::Command) -> clap::Command {
    cmd.arg(
        Arg::new(ALLOW_UNASSIGNED)
            .long("allow-unassigned")
            .alias("not-assigned-ok")
            .action(ArgAction::SetTrue)
            .help(
                "run although you do not hold the update's review (nobody assigned, held by \
                 another user, or unreadable); every use is logged",
            ),
    )
}

/// Whether `--allow-unassigned` was given.
pub(super) fn allow_unassigned(args: &ArgMatches) -> bool {
    matches!(args.try_get_one::<bool>(ALLOW_UNASSIGNED), Ok(Some(true)))
}

fn override_hint(verb: &str) -> String {
    format!(
        "pass --allow-unassigned (allow_unassigned=true over MCP) to run {verb} without holding it"
    )
}

fn membership_note(unknown: bool) -> &'static str {
    if unknown {
        " (your OBS groups could not be read, so every open group counts)"
    } else {
        ""
    }
}

fn not_held_remedy(unassigned: bool) -> &'static str {
    if unassigned {
        "assign it first (assign --all-groups takes every open group of yours)"
    } else {
        "have it unassigned or take it over with assign -g <group> --force"
    }
}

/// Why host work on a loaded update was refused.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum HoldRefusal {
    /// Nobody holds the Gitea group review.
    #[error(
        "{verb} refused: nobody holds the {group} review of {rrid}; assign it first (run \
         assign), or {}",
        override_hint(verb)
    )]
    Nobody {
        /// The refused command.
        verb: &'static str,
        /// The update.
        rrid: String,
        /// The review group.
        group: String,
    },
    /// Another user holds the Gitea group review.
    #[error(
        "{verb} refused: the {group} review of {rrid} is held by {holder}, not by {user}; have \
         it unassigned or take it over with assign --force, or {}",
        override_hint(verb)
    )]
    HeldByOther {
        /// The refused command.
        verb: &'static str,
        /// The update.
        rrid: String,
        /// The review group.
        group: String,
        /// Who holds it.
        holder: String,
        /// The acting user.
        user: String,
    },
    /// Open OBS qam reviews of the user's groups that the user does not hold.
    #[error(
        "{verb} refused: {user} does not hold every open QAM review of {rrid}: {items}{}; {}, \
         or {}",
        membership_note(*membership_unknown),
        not_held_remedy(*unassigned),
        override_hint(verb)
    )]
    GroupsNotHeld {
        /// The refused command.
        verb: &'static str,
        /// The update.
        rrid: String,
        /// The acting user.
        user: String,
        /// The groups not held, each with where it stands.
        items: String,
        /// The user's groups could not be read, so every open group counted.
        membership_unknown: bool,
        /// At least one of them is unassigned.
        unassigned: bool,
    },
    /// The user holds no OBS qam review and none is open in a group of theirs.
    #[error(
        "{verb} refused: {user} holds no QAM review of {rrid}, and no open one is in a group \
         of yours (QAM reviews: {reviews}); assign it first with assign -g <group>, or {}",
        override_hint(verb)
    )]
    NoHold {
        /// The refused command.
        verb: &'static str,
        /// The update.
        rrid: String,
        /// The acting user.
        user: String,
        /// Every qam group review with where it stands, or `none`.
        reviews: String,
    },
    /// The OBS request is past review.
    #[error(
        "{verb} refused: request {id} ({rrid}) is {state}, so no review of it can be held; {}",
        override_hint(verb)
    )]
    NotInReview {
        /// The refused command.
        verb: &'static str,
        /// The update.
        rrid: String,
        /// The OBS request id.
        id: u64,
        /// The request's state.
        state: String,
    },
    /// The holder could not be read.
    #[error(
        "{verb} refused: could not read who holds the review of {rrid} ({cause}); a failed \
         read never counts as held: retry, or {}",
        override_hint(verb)
    )]
    Unreadable {
        /// The refused command.
        verb: &'static str,
        /// The update.
        rrid: String,
        /// Why the read failed.
        cause: String,
    },
}

fn server_name(name: &str) -> String {
    one_line(name, Some(60))
}

/// Where one tester group stands, as a refusal names it.
fn standing(g: &GroupGate) -> String {
    if g.verdict == GroupVerdict::Accepted {
        return "accepted".to_owned();
    }
    match &g.owner {
        GroupOwner::Nobody => "unassigned".to_owned(),
        GroupOwner::User(u) => format!("held by {}", server_name(u)),
        GroupOwner::Unnamed | GroupOwner::Disputed { .. } => "holder unclear".to_owned(),
    }
}

/// `qam-sle (unassigned), qam-teradata (held by alice)`, or `none`.
fn listing(groups: &[&GroupGate]) -> String {
    if groups.is_empty() {
        return "none".to_owned();
    }
    let mut out = groups
        .iter()
        .take(MAX_LISTED)
        .map(|g| format!("{} ({})", server_name(&g.group), standing(g)))
        .collect::<Vec<_>>()
        .join(", ");
    if groups.len() > MAX_LISTED {
        out.push_str(&format!(", {} more", groups.len() - MAX_LISTED));
    }
    out
}

/// Whether `o.user` may do host work on the OBS request `o` describes.
pub(crate) fn obs_verdict(
    verb: &'static str,
    rrid: &RequestReviewID,
    o: &ReviewOverview,
) -> Result<(), HoldRefusal> {
    if !matches!(o.gate.state.as_str(), "new" | "review") {
        return Err(HoldRefusal::NotInReview {
            verb,
            rrid: rrid.to_string(),
            id: rrid.review_id,
            state: server_name(&o.gate.state),
        });
    }
    let testers: Vec<&GroupGate> = o.gate.groups.iter().filter(|g| !g.automated).collect();
    let mine = |g: &GroupGate| o.member_of.as_ref().is_none_or(|m| m.contains(&g.group));
    let held = |g: &GroupGate| {
        g.verdict == GroupVerdict::Assigned
            && matches!(&g.owner, GroupOwner::User(u) if *u == o.user)
    };
    let offending: Vec<&GroupGate> = testers
        .iter()
        .copied()
        .filter(|g| g.verdict != GroupVerdict::Accepted && !held(g) && mine(g))
        .collect();
    if !offending.is_empty() {
        return Err(HoldRefusal::GroupsNotHeld {
            verb,
            rrid: rrid.to_string(),
            user: server_name(&o.user),
            items: listing(&offending),
            membership_unknown: o.member_of.is_none(),
            unassigned: offending.iter().any(|g| g.owner == GroupOwner::Nobody),
        });
    }
    if !testers.iter().any(|g| held(g)) {
        return Err(HoldRefusal::NoHold {
            verb,
            rrid: rrid.to_string(),
            user: server_name(&o.user),
            reviews: listing(&testers),
        });
    }
    Ok(())
}

/// Whether `hold.user` may do host work on the Gitea pull request.
pub(crate) fn gitea_verdict(
    verb: &'static str,
    rrid: &str,
    hold: &PullHold,
) -> Result<(), HoldRefusal> {
    match hold.holder.as_deref() {
        Some(holder) if holder == hold.user => Ok(()),
        None => Err(HoldRefusal::Nobody {
            verb,
            rrid: rrid.to_owned(),
            group: server_name(&hold.group),
        }),
        Some(holder) => Err(HoldRefusal::HeldByOther {
            verb,
            rrid: rrid.to_owned(),
            group: server_name(&hold.group),
            holder: if holder.trim().is_empty() {
                "an unnamed user".to_owned()
            } else {
                server_name(holder)
            },
            user: server_name(&hold.user),
        }),
    }
}

/// `read` within `budget`, or `None` once `cancel` fires.
async fn raced<F: Future>(
    cancel: &CancellationToken,
    budget: Duration,
    read: F,
) -> Option<Result<F::Output, tokio::time::error::Elapsed>> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => None,
        done = tokio::time::timeout(budget, read) => Some(done),
    }
}

/// Refuses `verb` unless the caller holds the active update's review; a no-op
/// with nothing loaded or with `allow`.
pub(crate) async fn require_hold(
    session: &mut Session,
    verb: &'static str,
    allow: bool,
) -> CommandResult {
    require_hold_within(session, verb, allow, HOLD_READ_BUDGET).await
}

/// [`require_hold`], waiting at most `budget` for the read.
pub(crate) async fn require_hold_within(
    session: &mut Session,
    verb: &'static str,
    allow: bool,
    budget: Duration,
) -> CommandResult {
    if !session.metadata().is_loaded() {
        return Ok(());
    }
    let rrid = require_update(session)?;
    if allow {
        tracing::warn!(
            command = verb,
            rrid = %rrid,
            user = %session.config.session_user,
            "review-hold check skipped: --allow-unassigned"
        );
        return Ok(());
    }
    #[cfg(test)]
    if session.hold_assumed {
        return Ok(());
    }
    let name = rrid.to_string();
    let unreadable = |cause: &str| -> CommandError {
        HoldRefusal::Unreadable {
            verb,
            rrid: name.clone(),
            cause: one_line(cause, Some(300)),
        }
        .into()
    };
    let cancelled = || {
        CommandError::Cancelled(format!(
            "{verb} stopped while reading who holds the review of {name}; no host was touched"
        ))
    };
    let timed_out = format!("no answer within {budget:?}");
    let cancel = session.cancel_token();
    if is_gitea_workflow(session) {
        let gitea = gitea_client(session).map_err(|e| unreadable(&e.to_string()))?;
        return match raced(&cancel, budget, gitea.hold()).await {
            None => Err(cancelled()),
            Some(Err(_)) => Err(unreadable(&timed_out)),
            Some(Ok(Err(e))) => Err(unreadable(&e.to_string())),
            Some(Ok(Ok(hold))) => gitea_verdict(verb, &name, &hold).map_err(Into::into),
        };
    }
    let osc = osc_client(session, &rrid).map_err(|e| unreadable(&e.to_string()))?;
    let overview = match raced(&cancel, budget, osc.review_overview()).await {
        None => return Err(cancelled()),
        Some(Err(_)) => return Err(unreadable(&timed_out)),
        Some(Ok(Err(e))) if e.is_cancelled() => return Err(cancelled()),
        Some(Ok(Err(e))) => return Err(unreadable(&e.to_string())),
        Some(Ok(Ok(overview))) => overview,
    };
    let verdict = obs_verdict(verb, &rrid, &overview);
    open_groups::store(session, Some(overview));
    verdict.map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use mtui_datasources::obs::gate::RequestGate;
    use mtui_hosts::{HostsGroup, MockConnection, Target};
    use mtui_testreport::{ObsReport, TestReport};
    use mtui_types::enums::TargetState;
    use mtui_types::hostlog::CommandLog;
    use mtui_types::system::{System, SystemProduct};
    use mtui_types::{UpdateSource, Workflow};
    use wiremock::matchers::{any, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate, Times};

    use super::*;
    use crate::command::Command;
    use crate::commands::addhost::AddHost;
    use crate::commands::downgrade::Downgrade;
    use crate::commands::prepare::Prepare;
    use crate::commands::testkit::teregen::{CancelWhileReading, write_oscrc};
    use crate::commands::testkit::{
        Buffer, NoOscrc, empty_session, fake_report, hold_live, log_capture, matches, product_host,
        session_host_no_template, session_with_hosts,
    };
    use crate::commands::update::Update;
    use crate::commands::zypper::{Install, Uninstall};

    const RRID: &str = "SUSE:Maintenance:42:4242";
    const SLFO: &str = "SUSE:SLFO:1.2:77";

    // ---------------------------------------------------------- pure verdicts

    fn gate(group: &str, owner: GroupOwner, verdict: GroupVerdict) -> GroupGate {
        GroupGate {
            group: group.to_owned(),
            automated: group == "qam-openqa",
            owner,
            verdict,
            since: None,
        }
    }

    fn user(login: &str) -> GroupOwner {
        GroupOwner::User(login.to_owned())
    }

    fn overview(state: &str, groups: Vec<GroupGate>, member_of: Option<&[&str]>) -> ReviewOverview {
        ReviewOverview {
            user: "me".to_owned(),
            gate: RequestGate {
                state: state.to_owned(),
                state_since: None,
                created: None,
                source_project: None,
                groups,
            },
            open: Vec::new(),
            member_of: member_of
                .map(|m| m.iter().map(|g| (*g).to_owned()).collect::<BTreeSet<_>>()),
        }
    }

    /// `groups` beside an accepted group and an open automation group.
    fn with_settled(mut groups: Vec<GroupGate>) -> Vec<GroupGate> {
        groups.push(gate("qam-done", user("carol"), GroupVerdict::Accepted));
        groups.push(gate("qam-openqa", GroupOwner::Nobody, GroupVerdict::Open));
        groups
    }

    fn obs(groups: Vec<GroupGate>, member_of: Option<&[&str]>) -> Result<(), String> {
        let rrid: RequestReviewID = RRID.parse().unwrap();
        obs_verdict(
            "install",
            &rrid,
            &overview("review", with_settled(groups), member_of),
        )
        .map_err(|e| e.to_string())
    }

    const MINE: &[&str] = &["qam-sle", "qam-teradata", "qam-done", "qam-openqa"];

    /// Mutation caught: an accepted group counted as not held.
    #[test]
    fn a_held_review_passes_beside_settled_and_foreign_groups() {
        assert_eq!(
            obs(
                vec![
                    gate("qam-sle", user("me"), GroupVerdict::Assigned),
                    gate("qam-cloud", GroupOwner::Nobody, GroupVerdict::Open),
                ],
                Some(MINE)
            ),
            Ok(())
        );
    }

    #[test]
    fn an_open_group_of_mine_is_unassigned() {
        let e = obs(
            vec![gate("qam-sle", GroupOwner::Nobody, GroupVerdict::Open)],
            Some(MINE),
        )
        .unwrap_err();
        assert!(
            e.contains(
                "me does not hold every open QAM review of SUSE:Maintenance:42:4242: qam-sle \
                 (unassigned); assign it first (assign --all-groups"
            ),
            "{e}"
        );
    }

    #[test]
    fn a_group_of_mine_held_by_another_is_named() {
        let e = obs(
            vec![gate("qam-sle", user("alice"), GroupVerdict::Assigned)],
            Some(MINE),
        )
        .unwrap_err();
        assert!(
            e.contains(": qam-sle (held by alice); have it unassigned or take it over"),
            "{e}"
        );
    }

    #[test]
    fn of_two_groups_only_the_unheld_one_is_named() {
        let e = obs(
            vec![
                gate("qam-sle", user("me"), GroupVerdict::Assigned),
                gate("qam-teradata", user("alice"), GroupVerdict::Assigned),
            ],
            Some(MINE),
        )
        .unwrap_err();
        assert!(e.contains(": qam-teradata (held by alice);"), "{e}");
        assert!(!e.contains("qam-sle"), "{e}");
    }

    /// Mutation caught: the membership filter dropped (the foreign group would
    /// refuse in `a_held_review_passes_…` and here it must).
    #[test]
    fn unknown_membership_counts_every_open_group() {
        let e = obs(
            vec![
                gate("qam-sle", user("me"), GroupVerdict::Assigned),
                gate("qam-cloud", GroupOwner::Nobody, GroupVerdict::Open),
            ],
            None,
        )
        .unwrap_err();
        assert!(
            e.contains(
                ": qam-cloud (unassigned) (your OBS groups could not be read, so every open \
                 group counts);"
            ),
            "{e}"
        );
    }

    #[test]
    fn a_disputed_holder_is_unclear() {
        let e = obs(
            vec![gate(
                "qam-sle",
                GroupOwner::Disputed {
                    hold: None,
                    history: vec!["bob".to_owned()],
                },
                GroupVerdict::Open,
            )],
            Some(MINE),
        )
        .unwrap_err();
        assert!(e.contains(": qam-sle (holder unclear);"), "{e}");
    }

    /// Mutation caught: the held-nothing check dropped (all settled passes).
    #[test]
    fn holding_nothing_refuses() {
        let e = obs(Vec::new(), Some(MINE)).unwrap_err();
        assert!(
            e.contains(
                "me holds no QAM review of SUSE:Maintenance:42:4242, and no open one is in a \
                 group of yours (QAM reviews: qam-done (accepted));"
            ),
            "{e}"
        );
        let e = obs(
            vec![gate("qam-cloud", GroupOwner::Nobody, GroupVerdict::Open)],
            Some(MINE),
        )
        .unwrap_err();
        assert!(
            e.contains("(QAM reviews: qam-cloud (unassigned), qam-done (accepted))"),
            "{e}"
        );
        assert!(
            !e.contains("qam-openqa"),
            "an automation group is named: {e}"
        );
    }

    /// Mutation caught: the request state not checked.
    #[test]
    fn a_request_past_review_is_refused() {
        let rrid: RequestReviewID = RRID.parse().unwrap();
        let o = overview(
            "accepted",
            vec![gate("qam-sle", user("me"), GroupVerdict::Assigned)],
            Some(&["qam-sle"]),
        );
        assert!(matches!(
            obs_verdict("update", &rrid, &o),
            Err(HoldRefusal::NotInReview { id: 4242, ref state, .. }) if state == "accepted"
        ));
    }

    #[test]
    fn more_than_ten_groups_are_counted() {
        let groups = (1..=12)
            .map(|i| {
                gate(
                    &format!("qam-g{i:02}"),
                    GroupOwner::Nobody,
                    GroupVerdict::Open,
                )
            })
            .collect();
        let e = obs(groups, None).unwrap_err();
        assert!(e.contains("qam-g10 (unassigned), 2 more"), "{e}");
        assert!(!e.contains("qam-g11"), "{e}");
    }

    fn pull(holder: Option<&str>) -> Result<(), String> {
        gitea_verdict(
            "update",
            SLFO,
            &PullHold {
                group: "qam-sle".to_owned(),
                user: "me".to_owned(),
                holder: holder.map(str::to_owned),
            },
        )
        .map_err(|e| e.to_string())
    }

    #[test]
    fn gitea_verdict_table() {
        assert_eq!(pull(Some("me")), Ok(()));
        assert!(pull(None).unwrap_err().contains("assign it first"));
        assert!(
            pull(Some("bob"))
                .unwrap_err()
                .contains("held by bob, not by me")
        );
        assert!(
            pull(Some(" "))
                .unwrap_err()
                .contains("held by an unnamed user, not by me")
        );
    }

    #[test]
    fn every_refusal_renders() {
        let rrid = || RRID.to_owned();
        let all = [
            HoldRefusal::Nobody {
                verb: "update",
                rrid: SLFO.to_owned(),
                group: "qam-sle".to_owned(),
            },
            HoldRefusal::HeldByOther {
                verb: "update",
                rrid: SLFO.to_owned(),
                group: "qam-sle".to_owned(),
                holder: "bob".to_owned(),
                user: "me".to_owned(),
            },
            HoldRefusal::GroupsNotHeld {
                verb: "install",
                rrid: rrid(),
                user: "me".to_owned(),
                items: "qam-sle (unassigned), qam-teradata (held by alice)".to_owned(),
                membership_unknown: false,
                unassigned: true,
            },
            HoldRefusal::GroupsNotHeld {
                verb: "install",
                rrid: rrid(),
                user: "me".to_owned(),
                items: "qam-x (holder unclear)".to_owned(),
                membership_unknown: true,
                unassigned: false,
            },
            HoldRefusal::NoHold {
                verb: "prepare",
                rrid: rrid(),
                user: "me".to_owned(),
                reviews: "qam-sle (accepted)".to_owned(),
            },
            HoldRefusal::NotInReview {
                verb: "downgrade",
                rrid: rrid(),
                id: 4242,
                state: "accepted".to_owned(),
            },
            HoldRefusal::Unreadable {
                verb: "add_host",
                rrid: rrid(),
                cause: "no answer within 30s".to_owned(),
            },
        ];
        let text = all
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        insta::assert_snapshot!(text);
    }

    // ------------------------------------------------------- command wiring

    const HELD: &str = "<request id='4242'><state name='review'/>\
         <review state='accepted' by_group='qam-sle'>\
         <history who='alice' when='2020-01-01T00:00:00'>\
         <description>Review got accepted</description></history></review>\
         <review state='new' by_user='alice'/></request>";

    const UNASSIGNED: &str = "<request id='4242'><state name='review'/>\
         <review state='new' by_group='qam-sle'/></request>";

    fn xml(body: &str) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_string(body)
    }

    /// Request `id` answered with `request`, `reads` times; alice is in qam-sle.
    async fn mount_request(
        obs: &MockServer,
        id: u64,
        request: impl wiremock::Respond + 'static,
        reads: impl Into<Times>,
    ) {
        Mock::given(method("GET"))
            .and(path(format!("/request/{id}")))
            .respond_with(request)
            .expect(reads)
            .mount(obs)
            .await;
        Mock::given(method("GET"))
            .and(path("/group"))
            .respond_with(xml("<directory><entry name='qam-sle'/></directory>"))
            .mount(obs)
            .await;
    }

    /// The session and `$OSC_CONFIG` pointed at `obs`, signing in as alice.
    fn use_obs(session: &mut Session, dir: &std::path::Path, obs: &MockServer) -> NoOscrc {
        session.config.obs_api_url = obs.uri();
        NoOscrc::set_to(&write_oscrc(dir, obs))
    }

    /// An OBS answering request `id` with `request`, expected `reads` times.
    async fn obs_answering(
        session: &mut Session,
        dir: &std::path::Path,
        id: u64,
        request: impl wiremock::Respond + 'static,
        reads: impl Into<Times>,
    ) -> (MockServer, NoOscrc) {
        let obs = MockServer::start().await;
        mount_request(&obs, id, request, reads).await;
        let oscrc = use_obs(session, dir, &obs);
        (obs, oscrc)
    }

    /// An OBS that must not be asked anything.
    async fn obs_silent(session: &mut Session, dir: &std::path::Path) -> (MockServer, NoOscrc) {
        let obs = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&obs)
            .await;
        let oscrc = use_obs(session, dir, &obs);
        (obs, oscrc)
    }

    /// A loaded [`ObsReport`] over one SLES host whose every command exits 0,
    /// so an unguarded flow runs commands on it; the returned mock shares its
    /// command log.
    fn obs_report_session(rrid: &str) -> (Session, Buffer, MockConnection) {
        let probe = MockConnection::new("h1").with_default(CommandLog::new("", "", "", 0, 0));
        let mut target =
            Target::with_connection("h1", TargetState::Enabled, Box::new(probe.clone()));
        target.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        let (mut session, buf) = empty_session();
        let mut report = ObsReport::new(session.config.clone());
        report.base_mut().rrid = Some(rrid.parse().unwrap());
        report.base_mut().packages.insert(
            "SLES:15".to_owned(),
            [("pkg-a".to_owned(), "2.0-1".to_owned())]
                .into_iter()
                .collect(),
        );
        report.base_mut().update_repos.insert(
            SystemProduct::new("SLES", "15.5", "x86_64"),
            "https://example.invalid/repo".to_owned(),
        );
        report.base_mut().targets = HostsGroup::new(vec![target], false);
        session.templates.add(Box::new(report));
        assert!(session.activate(rrid).is_active());
        (session, buf, probe)
    }

    fn refusal(err: &CommandError) -> &HoldRefusal {
        match err {
            CommandError::ReviewNotHeld(r) => r,
            other => panic!("expected a hold refusal, got {other:?}"),
        }
    }

    /// Mutations caught: the check after the flow; the check removed from
    /// `drive`.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn install_refuses_an_unassigned_obs_request_before_any_host_command() {
        let dir = tempfile::tempdir().unwrap();
        let (mut session, buf, probe) = obs_report_session(RRID);
        let _obs = obs_answering(&mut session, dir.path(), 4242, xml(UNASSIGNED), 1).await;

        let args = matches(&Install, &["pkg-a"]);
        let err = Install.call(&mut session, &args).await.unwrap_err();

        assert!(
            matches!(refusal(&err), HoldRefusal::GroupsNotHeld { items, .. }
                if items == "qam-sle (unassigned)"),
            "{err}"
        );
        assert!(probe.commands().is_empty(), "{:?}", probe.commands());
        assert!(buf.contents().is_empty(), "{:?}", buf.contents());
    }

    /// Mutation caught: one op's `guard_verb` returning `None`.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn update_prepare_and_downgrade_refuse_before_any_host_command() {
        let cases: [(&dyn Command, &str); 3] = [
            (&Update, "update"),
            (&Prepare, "prepare"),
            (&Downgrade, "downgrade"),
        ];
        for (command, verb) in cases {
            let dir = tempfile::tempdir().unwrap();
            let (mut session, _buf, probe) = obs_report_session(RRID);
            let _obs = obs_answering(&mut session, dir.path(), 4242, xml(UNASSIGNED), 1).await;

            let args = matches(command, &[]);
            let err = command.call(&mut session, &args).await.unwrap_err();

            assert!(
                matches!(refusal(&err), HoldRefusal::GroupsNotHeld { verb: v, .. } if *v == verb),
                "{verb}: {err}"
            );
            assert!(
                probe.commands().is_empty(),
                "{verb}: {:?}",
                probe.commands()
            );
        }
    }

    /// Mutation caught: `guard_verb` covering `Uninstall`.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn uninstall_is_not_guarded() {
        let dir = tempfile::tempdir().unwrap();
        let (mut session, _buf, probe) = obs_report_session(RRID);
        let (obs, _oscrc) = obs_silent(&mut session, dir.path()).await;

        let args = matches(&Uninstall, &["pkg-a"]);
        let out = Uninstall.call(&mut session, &args).await;

        assert!(
            !matches!(out, Err(CommandError::ReviewNotHeld(_))),
            "{out:?}"
        );
        assert!(!probe.commands().is_empty(), "uninstall ran nothing");
        obs.verify().await;
    }

    /// `update`'s own prepare does not read again. Mutation caught: a second
    /// check on the update path.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn update_reads_the_hold_once() {
        let dir = tempfile::tempdir().unwrap();
        let (mut session, _buf, probe) = obs_report_session(RRID);
        let (obs, _oscrc) = obs_answering(&mut session, dir.path(), 4242, xml(HELD), 1).await;

        let args = matches(&Update, &[]);
        let out = Update.call(&mut session, &args).await;

        assert!(
            !matches!(out, Err(CommandError::ReviewNotHeld(_))),
            "{out:?}"
        );
        assert!(!probe.commands().is_empty(), "the held update did not run");
        obs.verify().await;
    }

    /// Mutation caught: a failed read counted as held.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_failed_read_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let (mut session, _buf, probe) = obs_report_session(RRID);
        let _obs = obs_answering(
            &mut session,
            dir.path(),
            4242,
            ResponseTemplate::new(500),
            1..,
        )
        .await;

        let args = matches(&Install, &["pkg-a"]);
        let err = Install.call(&mut session, &args).await.unwrap_err();

        assert!(
            matches!(refusal(&err), HoldRefusal::Unreadable { .. }),
            "{err}"
        );
        assert!(probe.commands().is_empty(), "{:?}", probe.commands());
    }

    /// Mutation caught: missing credentials passing silently.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn no_credentials_refuses() {
        let (mut session, _buf, probe) = obs_report_session(RRID);
        let _oscrc = NoOscrc::set();

        let args = matches(&Install, &["pkg-a"]);
        let err = Install.call(&mut session, &args).await.unwrap_err();

        assert!(
            matches!(refusal(&err), HoldRefusal::Unreadable { .. }),
            "{err}"
        );
        assert!(probe.commands().is_empty(), "{:?}", probe.commands());
    }

    /// Mutation caught: the budget not applied.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_slow_read_refuses_within_the_budget() {
        let dir = tempfile::tempdir().unwrap();
        let (mut session, _buf, _probe) = obs_report_session(RRID);
        let _obs = obs_answering(
            &mut session,
            dir.path(),
            4242,
            xml(HELD).set_delay(Duration::from_secs(5)),
            1,
        )
        .await;

        let started = std::time::Instant::now();
        let err = require_hold_within(&mut session, "install", false, Duration::from_millis(50))
            .await
            .unwrap_err();

        assert!(started.elapsed() < Duration::from_secs(4));
        assert!(
            matches!(refusal(&err), HoldRefusal::Unreadable { cause, .. }
                if cause == "no answer within 50ms"),
            "{err}"
        );
    }

    /// Mutation caught: the cancel arm removed (the read's own answer wins).
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_cancel_during_the_read_is_cancelled_not_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (mut session, _buf, probe) = obs_report_session(RRID);
        let token = tokio_util::sync::CancellationToken::new();
        session.set_cancel_token(token.clone());
        let _obs = obs_answering(
            &mut session,
            dir.path(),
            4242,
            CancelWhileReading(token, xml(UNASSIGNED)),
            1..,
        )
        .await;

        let args = matches(&Install, &["pkg-a"]);
        let err = Install.call(&mut session, &args).await.unwrap_err();

        assert!(
            matches!(&err, CommandError::Cancelled(m) if m ==
                "install stopped while reading who holds the review of \
                 SUSE:Maintenance:42:4242; no host was touched"),
            "{err:?}"
        );
        assert!(probe.commands().is_empty(), "{:?}", probe.commands());
    }

    /// Mutations caught: the read made before the flag is checked; the warn
    /// dropped.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn allow_unassigned_runs_without_a_read() {
        let dir = tempfile::tempdir().unwrap();
        let (mut session, buf, probe) = obs_report_session(RRID);
        let (obs, _oscrc) = obs_silent(&mut session, dir.path()).await;

        log_capture::start();
        let args = matches(&Install, &["--allow-unassigned", "pkg-a"]);
        let out = Install.call(&mut session, &args).await;
        let logged = log_capture::take();

        assert!(
            !matches!(out, Err(CommandError::ReviewNotHeld(_))),
            "{out:?}"
        );
        assert!(!probe.commands().is_empty(), "install ran nothing");
        assert!(!buf.contents().contains("refused"), "{}", buf.contents());
        assert!(
            logged.iter().any(|c| c.message.as_deref()
                == Some("review-hold check skipped: --allow-unassigned")
                && c.fields.contains("command=\"install\"")
                && c.fields.contains(&format!("rrid={RRID}"))),
            "{:?}",
            logged.iter().map(|c| &c.fields).collect::<Vec<_>>()
        );
        obs.verify().await;
    }

    #[test]
    fn the_issue_alias_parses() {
        let commands: [(&dyn Command, &[&str]); 5] = [
            (&Install, &["--not-assigned-ok", "pkg"]),
            (&Update, &["--not-assigned-ok"]),
            (&Prepare, &["--not-assigned-ok"]),
            (&Downgrade, &["--not-assigned-ok"]),
            (&AddHost, &["--not-assigned-ok"]),
        ];
        for (command, argv) in commands {
            assert!(
                allow_unassigned(&matches(command, argv)),
                "{}",
                command.name()
            );
        }
        assert!(!allow_unassigned(&matches(&Update, &[])));
    }

    // ------------------------------------------------------------ Gitea

    /// A Gitea serving `markers` in order (an assign marker for the named
    /// user, or `None` for an unassign) with `me` as the token owner.
    async fn gitea_with(session: &mut Session, markers: &[Option<&str>]) -> MockServer {
        let gitea = MockServer::start().await;
        let comments: Vec<serde_json::Value> = markers
            .iter()
            .enumerate()
            .map(|(i, m)| {
                let body = match m {
                    Some(u) => mtui_datasources::assign_marker(u, "qam-sle"),
                    None => "<MTUI: PR - UV unassigned user: me - group: qam-sle >".to_owned(),
                };
                serde_json::json!({
                    "id": i, "body": body,
                    "updated_at": format!("2024-01-0{}T00:00:00+00:00", i + 1),
                })
            })
            .collect();
        Mock::given(method("GET"))
            .and(path("/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(comments))
            .mount(&gitea)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/user"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"login": "me"})),
            )
            .mount(&gitea)
            .await;
        let base = session.metadata_mut().base_mut();
        base.giteaprapi = Some(gitea.uri());
        base.update_source = UpdateSource::Git;
        session.config.gitea_url = gitea.uri();
        session.config.gitea_token = "tok".to_owned();
        gitea
    }

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn gitea_refuses_a_review_nobody_holds() {
        let dir = tempfile::tempdir().unwrap();
        let (mut session, _buf, probe) = obs_report_session(SLFO);
        let _obs = obs_silent(&mut session, dir.path()).await;
        let _gitea = gitea_with(&mut session, &[Some("me"), None]).await;

        let args = matches(&Install, &["pkg-a"]);
        let err = Install.call(&mut session, &args).await.unwrap_err();

        assert!(matches!(refusal(&err), HoldRefusal::Nobody { .. }), "{err}");
        assert!(probe.commands().is_empty());
    }

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn gitea_refuses_a_review_another_user_holds() {
        let dir = tempfile::tempdir().unwrap();
        let (mut session, _buf, probe) = obs_report_session(SLFO);
        let _obs = obs_silent(&mut session, dir.path()).await;
        let _gitea = gitea_with(&mut session, &[Some("me"), Some("bob")]).await;

        let args = matches(&Install, &["pkg-a"]);
        let err = Install.call(&mut session, &args).await.unwrap_err();

        assert!(
            matches!(refusal(&err), HoldRefusal::HeldByOther { holder, user, .. }
                if holder == "bob" && user == "me"),
            "{err}"
        );
        assert!(probe.commands().is_empty());
    }

    /// Mutation caught: a failed token-owner read falling back to the
    /// session user.
    #[tokio::test]
    async fn gitea_refuses_when_the_token_owner_cannot_be_read() {
        let (mut session, _buf, probe) = obs_report_session(SLFO);
        let gitea = gitea_with(&mut session, &[Some("zed")]).await;
        Mock::given(method("GET"))
            .and(path("/api/v1/user"))
            .respond_with(ResponseTemplate::new(500))
            .with_priority(1)
            .mount(&gitea)
            .await;
        session.config.session_user = "zed".to_owned();

        let args = matches(&Install, &["pkg-a"]);
        let err = Install.call(&mut session, &args).await.unwrap_err();

        assert!(
            matches!(refusal(&err), HoldRefusal::Unreadable { .. }),
            "{err}"
        );
        assert!(probe.commands().is_empty());
    }

    /// Mutation caught: a Gitea update routed to OBS.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn an_slfo_update_held_on_gitea_sends_no_obs_request() {
        let dir = tempfile::tempdir().unwrap();
        let (mut session, _buf, probe) = obs_report_session(SLFO);
        let (obs, _oscrc) = obs_silent(&mut session, dir.path()).await;
        let _gitea = gitea_with(&mut session, &[Some("bob"), Some("me")]).await;

        let args = matches(&Install, &["pkg-a"]);
        let out = Install.call(&mut session, &args).await;

        assert!(
            !matches!(out, Err(CommandError::ReviewNotHeld(_))),
            "{out:?}"
        );
        assert!(!probe.commands().is_empty(), "install ran nothing");
        obs.verify().await;
    }

    /// An SLFO update on the OBS workflow is read on OBS. Mutation caught:
    /// routing by the RRID's kind instead of the report's source.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn an_obs_workflow_slfo_update_is_read_on_obs() {
        let dir = tempfile::tempdir().unwrap();
        let (mut session, _buf, probe) = obs_report_session(SLFO);
        let (obs, _oscrc) = obs_answering(&mut session, dir.path(), 77, xml(UNASSIGNED), 1).await;

        let args = matches(&Install, &["pkg-a"]);
        let err = Install.call(&mut session, &args).await.unwrap_err();

        assert!(
            matches!(refusal(&err), HoldRefusal::GroupsNotHeld { .. }),
            "{err}"
        );
        assert!(probe.commands().is_empty());
        obs.verify().await;
    }

    // ---------------------------------------------------------- add_host

    /// Mutation caught: the check after the workflow switch.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn add_host_refusal_keeps_the_automatic_workflow() {
        let dir = tempfile::tempdir().unwrap();
        let (mut session, _buf) = session_with_hosts(RRID, &["h1"], "ok");
        hold_live(&mut session);
        let _obs = obs_answering(&mut session, dir.path(), 4242, xml(UNASSIGNED), 1).await;
        session.set_workflow(Workflow::Auto);

        let args = matches(&AddHost, &["-t", "refused-add.invalid"]);
        let err = AddHost.call(&mut session, &args).await.unwrap_err();

        assert!(
            matches!(
                refusal(&err),
                HoldRefusal::GroupsNotHeld {
                    verb: "add_host",
                    ..
                }
            ),
            "{err}"
        );
        assert_eq!(session.metadata().workflow(), Workflow::Auto);
        assert_eq!(session.targets().names(), ["h1"]);
    }

    /// Mutation caught: the nothing-loaded skip dropped.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn add_host_without_a_template_is_not_checked() {
        let dir = tempfile::tempdir().unwrap();
        let (mut session, buf) = session_host_no_template(&[], "ok");
        let (obs, _oscrc) = obs_silent(&mut session, dir.path()).await;
        let host = "unloaded-hold-add.invalid";
        session.inject_mock_connection(host, product_host(host, "SLES", "15", "6", false));

        let args = matches(&AddHost, &["-t", host]);
        AddHost.call(&mut session, &args).await.unwrap();

        assert_eq!(buf.contents(), format!("added {host}\n"));
        obs.verify().await;
    }

    /// Mutation caught: the snapshot not stored.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_pass_stores_the_review_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let (mut session, _buf) = session_with_hosts(RRID, &["h1"], "ok");
        hold_live(&mut session);
        let _obs = obs_answering(&mut session, dir.path(), 4242, xml(HELD), 1).await;

        require_hold(&mut session, "install", false).await.unwrap();

        let snapshot = session.metadata().base().review_snapshot.as_ref();
        assert_eq!(snapshot.map(|s| s.overview.user.as_str()), Some("alice"));
    }

    /// Mutation caught: the read made for a fixed template rather than the one
    /// being run.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_fanout_judges_each_template_on_its_own() {
        const HELD_RRID: &str = "SUSE:Maintenance:1:101";
        const OPEN_RRID: &str = "SUSE:Maintenance:2:102";
        let dir = tempfile::tempdir().unwrap();
        let (mut session, buf) = empty_session();
        session.templates.add(fake_report(HELD_RRID, &["h1"], "ok"));
        session.templates.add(fake_report(OPEN_RRID, &["h2"], "ok"));
        let obs = MockServer::start().await;
        mount_request(&obs, 101, xml(&HELD.replace("4242", "101")), 1).await;
        mount_request(&obs, 102, xml(&UNASSIGNED.replace("4242", "102")), 1).await;
        let _oscrc = use_obs(&mut session, dir.path(), &obs);

        let args = crate::engine::command_parser(&Install)
            .try_get_matches_from(["--all-templates", "pkg"])
            .expect("argv should parse");
        let err = Install.run(&mut session, &args).await.unwrap_err();

        assert!(
            matches!(&err, CommandError::FanOut { failures, .. }
                if failures.len() == 1 && failures[0].0 == OPEN_RRID
                    && matches!(failures[0].1, CommandError::ReviewNotHeld(_))),
            "{err}"
        );
        assert!(
            buf.contents().contains("install completed on h1"),
            "{}",
            buf.contents()
        );
    }
}
