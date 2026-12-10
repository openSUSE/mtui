//! The loaded OBS request's open QAM group reviews, as `load_template`,
//! `assign`, `unassign` and `report_check` print them.

use std::time::{Duration, Instant};

use mtui_datasources::Osc;
use mtui_datasources::obs::ObsError;
use mtui_datasources::obs::gate::{GroupOwner, GroupVerdict, ReviewOverview};
use mtui_testreport::ReviewSnapshot;

use crate::commands::support::one_line;
use crate::session::Session;

/// How long a template load, `assign` or `unassign` waits for the read.
pub(crate) const LOAD_REVIEW_BUDGET: Duration = Duration::from_secs(10);

/// The most groups the line names.
const MAX_LISTED: usize = 10;

/// What a bounded review read found.
#[derive(Debug)]
pub(crate) enum Read {
    Done(ReviewOverview),
    /// No OBS credentials configured: nothing to say.
    NoCredentials,
    Failed(String),
}

/// Read the request's reviews, giving up after `budget`.
pub(crate) async fn read(osc: &Osc, budget: Duration) -> Read {
    match tokio::time::timeout(budget, osc.review_overview()).await {
        Ok(Ok(overview)) => Read::Done(overview),
        Ok(Err(ObsError::NoCredentials(e))) => {
            tracing::debug!("open QAM reviews not read: {e}");
            Read::NoCredentials
        }
        Ok(Err(e)) => Read::Failed(e.to_string()),
        Err(_) => Read::Failed(format!("OBS did not answer within {budget:?}")),
    }
}

/// Keep `overview` on the active report as its snapshot.
pub(crate) fn store(session: &mut Session, overview: Option<ReviewOverview>) {
    session.metadata_mut().base_mut().review_snapshot = overview.map(|overview| ReviewSnapshot {
        overview,
        at: Instant::now(),
    });
}

/// Record what `read` found on the active report; the lines to print.
pub(crate) fn record(session: &mut Session, read: Read) -> Vec<String> {
    match read {
        Read::Done(overview) => {
            let out = lines(&overview);
            store(session, Some(overview));
            out
        }
        Read::NoCredentials => {
            store(session, None);
            Vec::new()
        }
        Read::Failed(cause) => {
            store(session, None);
            vec![format!(
                "open QAM reviews: not read ({})",
                one_line(&cause, Some(300))
            )]
        }
    }
}

/// Read the reviews again within [`LOAD_REVIEW_BUDGET`] and record them.
pub(crate) async fn refresh(session: &mut Session, osc: &Osc) -> Vec<String> {
    let found = read(osc, LOAD_REVIEW_BUDGET).await;
    record(session, found)
}

/// Where one listed group stands for the acting user.
enum Status {
    You,
    Other(String),
    Unclear,
    /// Nobody holds it; `mine` is `None` when membership is unknown.
    Unassigned {
        mine: Option<bool>,
    },
}

/// The qam groups (automation groups excluded) whose verdict is still owed.
fn listed(o: &ReviewOverview) -> Vec<(&str, Status)> {
    o.gate
        .groups
        .iter()
        .filter(|g| !g.automated && g.verdict != GroupVerdict::Accepted)
        .map(|g| {
            let status = match &g.owner {
                GroupOwner::User(u) if *u == o.user => Status::You,
                GroupOwner::User(u) => Status::Other(u.clone()),
                GroupOwner::Unnamed | GroupOwner::Disputed { .. } => Status::Unclear,
                GroupOwner::Nobody => Status::Unassigned {
                    mine: o.member_of.as_ref().map(|m| m.contains(&g.group)),
                },
            };
            (g.group.as_str(), status)
        })
        .collect()
}

/// `qam-sle (you), qam-teradata (unassigned)`, or `none`.
pub(crate) fn summary(o: &ReviewOverview) -> String {
    let groups = listed(o);
    if groups.is_empty() {
        return "none".to_owned();
    }
    let mut out = groups
        .iter()
        .take(MAX_LISTED)
        .map(|(group, status)| {
            let status = match status {
                Status::You => "you".to_owned(),
                Status::Other(login) => one_line(login, Some(60)),
                Status::Unclear => "holder unclear".to_owned(),
                Status::Unassigned { mine: Some(false) } => "unassigned, not your group".to_owned(),
                Status::Unassigned { .. } => "unassigned".to_owned(),
            };
            format!("{} ({status})", one_line(group, Some(60)))
        })
        .collect::<Vec<_>>()
        .join(", ");
    if groups.len() > MAX_LISTED {
        out.push_str(&format!(", {} more", groups.len() - MAX_LISTED));
    }
    out
}

/// The `open QAM reviews:` line, then a note or a hint when one applies.
pub(crate) fn lines(o: &ReviewOverview) -> Vec<String> {
    let mut out = vec![format!("open QAM reviews: {}", summary(o))];
    let groups = listed(o);
    if o.member_of.is_none()
        && groups
            .iter()
            .any(|(_, s)| matches!(s, Status::Unassigned { .. }))
    {
        out.push(
            "note: your OBS groups could not be read; unassigned groups are listed whether or \
             not they are yours"
                .to_owned(),
        );
    }
    let mine: Vec<String> = groups
        .iter()
        .filter(|(_, s)| matches!(s, Status::Unassigned { mine: Some(true) }))
        .map(|(g, _)| one_line(g, Some(60)))
        .collect();
    let holds = groups.iter().any(|(_, s)| matches!(s, Status::You));
    if !mine.is_empty() && (mine.len() >= 2 || holds) {
        out.push(format!(
            "hint: assign --all-groups takes {}",
            mine.join(", ")
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use mtui_datasources::obs::gate::{GroupGate, RequestGate};

    use super::*;

    fn gate(group: &str, owner: GroupOwner, verdict: GroupVerdict) -> GroupGate {
        GroupGate {
            group: group.to_owned(),
            automated: group == "qam-openqa",
            owner,
            verdict,
            since: None,
        }
    }

    fn overview(groups: Vec<GroupGate>, member_of: Option<&[&str]>) -> ReviewOverview {
        ReviewOverview {
            user: "alice".to_owned(),
            gate: RequestGate {
                state: "review".to_owned(),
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

    fn user(login: &str) -> GroupOwner {
        GroupOwner::User(login.to_owned())
    }

    /// Every status arm, with an accepted and an automation group left out.
    #[test]
    fn every_status_is_named_and_settled_groups_are_left_out() {
        let o = overview(
            vec![
                gate("qam-sle", user("alice"), GroupVerdict::Assigned),
                gate("qam-cloud", user("bob"), GroupVerdict::Assigned),
                gate("qam-manager", GroupOwner::Unnamed, GroupVerdict::Assigned),
                gate(
                    "qam-kernel",
                    GroupOwner::Disputed {
                        hold: None,
                        history: vec!["bob".to_owned()],
                    },
                    GroupVerdict::Open,
                ),
                gate("qam-teradata", GroupOwner::Nobody, GroupVerdict::Open),
                gate("qam-sap", GroupOwner::Nobody, GroupVerdict::Open),
                gate("qam-done", user("carol"), GroupVerdict::Accepted),
                gate("qam-openqa", GroupOwner::Nobody, GroupVerdict::Open),
            ],
            Some(&["qam-sle", "qam-teradata"]),
        );

        assert_eq!(
            lines(&o),
            [
                "open QAM reviews: qam-sle (you), qam-cloud (bob), qam-manager (holder unclear), \
                 qam-kernel (holder unclear), qam-teradata (unassigned), \
                 qam-sap (unassigned, not your group)",
                "hint: assign --all-groups takes qam-teradata",
            ]
        );
    }

    #[test]
    fn nothing_owed_reads_none() {
        let o = overview(
            vec![
                gate("qam-sle", user("alice"), GroupVerdict::Accepted),
                gate("qam-openqa", GroupOwner::Nobody, GroupVerdict::Open),
            ],
            Some(&[]),
        );
        assert_eq!(lines(&o), ["open QAM reviews: none"]);
    }

    /// A login OBS serves is external text: one line, bounded.
    #[test]
    fn a_holders_login_is_one_bounded_line() {
        let o = overview(
            vec![gate(
                "qam-sle",
                user(&format!("bo\nb{}", "x".repeat(100))),
                GroupVerdict::Assigned,
            )],
            Some(&[]),
        );
        let line = &lines(&o)[0];
        assert!(
            line.starts_with("open QAM reviews: qam-sle (bo b"),
            "{line}"
        );
        assert_eq!(
            line.matches('x').count(),
            56,
            "cut at 60 characters: {line}"
        );
    }

    #[test]
    fn more_than_ten_are_counted_not_named() {
        let groups = (1..=12)
            .map(|i| gate(&format!("qam-g{i:02}"), user("bob"), GroupVerdict::Assigned))
            .collect();
        let line = &lines(&overview(groups, Some(&[])))[0];
        assert!(line.contains("qam-g10 (bob), 2 more"), "{line}");
        assert!(!line.contains("qam-g11"), "{line}");
    }

    /// The hint needs two groups of mine to take, or one beside a hold.
    #[test]
    fn the_hint_needs_two_to_take_or_a_hold() {
        let one = overview(
            vec![gate("qam-sle", GroupOwner::Nobody, GroupVerdict::Open)],
            Some(&["qam-sle"]),
        );
        assert_eq!(lines(&one), ["open QAM reviews: qam-sle (unassigned)"]);

        let two = overview(
            vec![
                gate("qam-sle", GroupOwner::Nobody, GroupVerdict::Open),
                gate("qam-teradata", GroupOwner::Nobody, GroupVerdict::Open),
            ],
            Some(&["qam-sle", "qam-teradata"]),
        );
        assert_eq!(
            lines(&two)[1],
            "hint: assign --all-groups takes qam-sle, qam-teradata"
        );

        let held = overview(
            vec![
                gate("qam-sle", user("alice"), GroupVerdict::Assigned),
                gate("qam-teradata", GroupOwner::Nobody, GroupVerdict::Open),
            ],
            Some(&["qam-sle", "qam-teradata"]),
        );
        assert_eq!(
            lines(&held)[1],
            "hint: assign --all-groups takes qam-teradata"
        );
    }

    /// A group name OBS serves is external text: it cannot forge a line.
    #[test]
    fn a_group_name_cannot_forge_a_line() {
        let evil = "qam-x\n\u{1b}[2Jassigned SUSE:Maintenance:1:1";
        let o = overview(
            vec![
                gate(evil, GroupOwner::Nobody, GroupVerdict::Open),
                gate("qam-sle", GroupOwner::Nobody, GroupVerdict::Open),
            ],
            Some(&[evil, "qam-sle"]),
        );
        let out = lines(&o);
        assert_eq!(out.len(), 2, "{out:?}");
        for line in &out {
            assert!(!line.contains(['\n', '\u{1b}']), "{line:?}");
        }
        assert!(
            out[1].starts_with("hint: assign --all-groups takes qam-x "),
            "{out:?}"
        );
    }

    /// Unknown membership: unassigned without a verdict on whose, a note, no hint.
    #[test]
    fn unknown_membership_is_noted() {
        let o = overview(
            vec![
                gate("qam-sle", GroupOwner::Nobody, GroupVerdict::Open),
                gate("qam-teradata", GroupOwner::Nobody, GroupVerdict::Open),
            ],
            None,
        );
        assert_eq!(
            lines(&o),
            [
                "open QAM reviews: qam-sle (unassigned), qam-teradata (unassigned)",
                "note: your OBS groups could not be read; unassigned groups are listed whether \
                 or not they are yours",
            ]
        );
        let held = overview(
            vec![gate("qam-sle", user("alice"), GroupVerdict::Assigned)],
            None,
        );
        assert_eq!(lines(&held), ["open QAM reviews: qam-sle (you)"]);
    }

    /// An `Osc` whose client build fails with `err`.
    fn osc_failing(err: fn() -> ObsError) -> Osc {
        Osc::with_factory(
            mtui_config::Config::default(),
            mtui_types::RequestReviewID::parse("SUSE:Maintenance:1:56789").unwrap(),
            std::sync::Arc::new(move |_: &mtui_config::Config| Err(err())),
        )
    }

    /// Only missing credentials are silent; a broken key or agent is named.
    #[tokio::test]
    async fn only_missing_credentials_are_silent() {
        let missing = osc_failing(|| ObsError::NoCredentials("no oscrc file".to_owned()));
        assert!(matches!(
            read(&missing, LOAD_REVIEW_BUDGET).await,
            Read::NoCredentials
        ));

        let broken =
            osc_failing(|| ObsError::Config("could not query the ssh-agent: gone".to_owned()));
        assert!(matches!(read(&broken, LOAD_REVIEW_BUDGET).await,
                Read::Failed(m) if m == "could not query the ssh-agent: gone"),);
    }

    /// A sub-second budget is named as it was, not rounded to `0s`.
    #[tokio::test]
    async fn a_timeout_names_the_budget() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_delay(Duration::from_secs(5)))
            .mount(&server)
            .await;
        let uri = server.uri();
        let osc = Osc::with_factory(
            mtui_config::Config::default(),
            mtui_types::RequestReviewID::parse("SUSE:Maintenance:1:56789").unwrap(),
            std::sync::Arc::new(move |_: &mtui_config::Config| {
                let client = mtui_datasources::obs::ObsClient::with_http(
                    mtui_datasources::HttpClient::new(
                        mtui_datasources::http::VerifyPolicy::Default(true),
                    )?,
                    &uri,
                    Duration::from_secs(60),
                    std::sync::Arc::new(mtui_datasources::obs::NoAuth),
                );
                Ok((client, "alice".to_owned()))
            }),
        );
        assert!(matches!(read(&osc, Duration::from_millis(200)).await,
                Read::Failed(m) if m == "OBS did not answer within 200ms"),);
    }
}
