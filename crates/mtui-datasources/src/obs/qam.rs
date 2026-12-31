//! The five QAM review operations as direct OBS REST calls (no `osc`).
//!
//! Each function performs the OBS calls for one operation and returns `Err` on
//! any failure or refused precondition; the never-raise `OSC` facade folds that
//! into the `false` its callers expect. The workflow is deliberately
//! conservative: single-group auto-inference, the ">=1 own assignment"
//! unassign guard, the refused group-approve, `by_user` reject with the
//! `MAINT:RejectReason` read-modify-write, the preconditions (`assign`: the
//! `qam.suse.de` text log exists; `approve`/`reject`: the report document's
//! verdict on TeReGen v2 — both skipped for PI), and `assign`'s refusal of a
//! group review already approved or held, by someone else or by the caller
//! (OBS's `assignreview` checks only that the request is open). The `[oscqam] `
//! prefix goes on approve/reject comments only.
//!
//! Like [`ObsClient`], these functions take explicit URL values rather than a
//! `Config`; the facade binds them from a resolved `Config`, and the TLS
//! posture travels with the injected client.

use std::collections::HashSet;
use std::time::Duration;

use mtui_types::sanitize::{QUOTE_LIMIT, one_line};
use mtui_types::{RequestKind, RequestReviewID, Workflow};

use futures::stream::{self, StreamExt};

use crate::obs::client::ObsClient;
use crate::obs::errors::{ObsError, group_names};
use crate::obs::hold::{GroupHold, group_hold};
use crate::obs::inference::assignments_for_user;
use crate::obs::models;
use crate::obs::models::{
    ObsComment, REJECT_REASON_NAME, REJECT_REASON_NAMESPACE, build_reject_reason_body,
    is_qam_automation_group, is_qam_group, parse_group_directory, parse_reject_reason_values,
    parse_request, parse_request_collection, parse_request_comments,
};

use crate::teregen::document::TeregenV2;
use crate::teregen::verdict::{ApprovalRead, Decision, gate, verdict_gate};
use crate::teregen::{document_viewer_url, report_log_url};

const PREFIX: &str = "[oscqam] ";

/// Concurrent per-request reads in [`requests_extras`]: neither `[connection]`
/// knob fits (`max_parallel` bounds SSH fan-out, default 50, far too wide for
/// two GETs per row against the shared OBS API; `max_oqa_parallel` is scoped to
/// the oqa-search overview), so the fan-out owns its bound.
const REQUESTS_CONCURRENCY: usize = 8;

/// Whether the request carries no maintenance testreport or `MAINT` attribute,
/// so the `qam.suse.de` preconditions do not apply: true for PI requests only.
fn skips_maintenance_testreport(rrid: &RequestReviewID) -> bool {
    matches!(rrid.kind, RequestKind::Pi)
}

/// Whether `approve`/`reject` read the verdict from the report document: every
/// request that has a maintenance testreport. The command layer's pre-flight
/// shares this predicate so it cannot drift from the gate.
#[must_use]
pub fn gates_on_report_document(rrid: &RequestReviewID) -> bool {
    !skips_maintenance_testreport(rrid)
}

/// The request id used in OBS paths (`rrid.review_id`).
fn reqid(rrid: &RequestReviewID) -> String {
    rrid.review_id.to_string()
}

/// A name, date or id OBS served, as one bounded line for a message.
fn shown(text: &str) -> String {
    one_line(text, Some(QUOTE_LIMIT))
}

/// The report URL for approve/reject comments, selected by request kind.
fn comment_report_url(fancy_reports_url: &str, rrid: &RequestReviewID) -> String {
    if gates_on_report_document(rrid) {
        document_viewer_url(fancy_reports_url, &rrid.to_string())
    } else {
        report_log_url(fancy_reports_url, &rrid.to_string())
    }
}

/// GET `request/{id}?withfullhistory=1` and parse it: the one read the gate
/// and the open-review views share.
pub(crate) async fn get_request(
    client: &ObsClient,
    rrid: &RequestReviewID,
) -> Result<models::Request, ObsError> {
    let response = client
        .get(
            &format!("request/{}", reqid(rrid)),
            &[("withfullhistory", "1".to_owned())],
        )
        .await?;
    parse_request(&response)
}

/// GET `request/{id}` without history and parse it: the read path for fields
/// that need no reviews (the `updates -F` fallback), sparing the
/// full-history payload the mutate ops' inference requires.
pub(crate) async fn get_request_bare(
    client: &ObsClient,
    rrid: &RequestReviewID,
) -> Result<models::Request, ObsError> {
    let response = client.get(&format!("request/{}", reqid(rrid)), &[]).await?;
    parse_request(&response)
}

/// How a review accept/decline went through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewChange {
    /// OBS answered the first request.
    Applied,
    /// A request timed out, and re-reading the request shows OBS applied it.
    AppliedAfterSlowAnswer,
    /// Earlier requests timed out unapplied; this attempt was answered.
    AppliedOnRetry {
        /// How many times the change was sent.
        attempts: u32,
    },
}

/// The first wait before resending a timed-out review change; it doubles up to
/// [`MAX_BACKOFF`].
const FIRST_BACKOFF: Duration = Duration::from_secs(30);
const MAX_BACKOFF: Duration = Duration::from_secs(120);

/// What re-reading the request says about a review change.
enum ReadBack {
    Applied,
    NotApplied(String),
}

/// Re-read `user`'s review on the request. A missing review or a failed read
/// is [`ObsError::WriteUnknown`]: it says nothing about whether OBS applied it.
async fn read_back_review(
    client: &ObsClient,
    rrid: &RequestReviewID,
    user: &str,
    newstate: &str,
    what: &str,
) -> Result<ReadBack, ObsError> {
    let unknown = |reason: String| ObsError::WriteUnknown {
        what: what.to_owned(),
        reason,
    };
    let body = client
        .read_back(&format!("request/{}", reqid(rrid)), &[])
        .await
        .map_err(|e| unknown(format!("re-reading the request failed: {e}")))?;
    let request =
        parse_request(&body).map_err(|e| unknown(format!("re-reading the request failed: {e}")))?;
    let mut own = request
        .reviews
        .iter()
        .filter(|r| r.by_group.is_none() && r.by_user.as_deref() == Some(user));
    let Some(first) = own.clone().next() else {
        return Err(unknown(format!("the request shows no review by {user}")));
    };
    if own.any(|r| r.state == newstate) {
        Ok(ReadBack::Applied)
    } else {
        Ok(ReadBack::NotApplied(first.state.clone()))
    }
}

/// POST a `changereviewstate` (accept/decline) `by_user`.
///
/// A read timeout is ambiguous, so the review is re-read: applied ends it,
/// still pending waits a growing backoff within the budget, re-reads, and
/// resends. Nothing is sent after a cancel or once a read-back has failed,
/// except that a `committed` change is sent once whatever the cancel.
async fn changereviewstate(
    client: &ObsClient,
    rrid: &RequestReviewID,
    newstate: &str,
    user: &str,
    comment: &str,
    committed: bool,
) -> Result<ReviewChange, ObsError> {
    let verb = if newstate == "accepted" {
        "accepting"
    } else {
        "declining"
    };
    let what = format!("{verb} {user}'s review on request {}", reqid(rrid));
    let mut backoff = FIRST_BACKOFF;
    let mut attempts = 0;
    let mut state = None;
    loop {
        if client.cancelled() && (attempts > 0 || !committed) {
            return Err(ObsError::Cancelled(if attempts == 0 {
                format!("cancelled before {what} was sent; the review was not changed")
            } else {
                format!("cancelled while retrying {what}; it had not been applied when last read")
            }));
        }
        attempts += 1;
        let sent = client
            .post_write(
                &format!("request/{}", reqid(rrid)),
                &[
                    ("cmd", "changereviewstate".to_owned()),
                    ("newstate", newstate.to_owned()),
                    ("by_user", user.to_owned()),
                ],
                comment,
            )
            .await;
        match sent {
            Ok(_) if attempts == 1 => return Ok(ReviewChange::Applied),
            Ok(_) => return Ok(ReviewChange::AppliedOnRetry { attempts }),
            Err(e) if e.is_read_timeout() => {
                tracing::warn!("{what} timed out (attempt {attempts}); reading the review back");
            }
            // The budget refused the resend before it went out.
            Err(ObsError::Timeout(_)) if state.is_some() => {
                return Err(ObsError::WriteNotApplied {
                    what,
                    attempts: attempts - 1,
                    state: state.unwrap_or_default(),
                });
            }
            Err(e) => return Err(e),
        }
        let now = match read_back_review(client, rrid, user, newstate, &what).await? {
            ReadBack::Applied => return Ok(ReviewChange::AppliedAfterSlowAnswer),
            ReadBack::NotApplied(state) => state,
        };
        if !client.fits(backoff) {
            return Err(ObsError::WriteNotApplied {
                what,
                attempts,
                state: now,
            });
        }
        if !client.pause(backoff).await {
            return Err(ObsError::Cancelled(format!(
                "cancelled while retrying {what}; it had not been applied when last read"
            )));
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
        match read_back_review(client, rrid, user, newstate, &what).await? {
            ReadBack::Applied => return Ok(ReviewChange::AppliedAfterSlowAnswer),
            ReadBack::NotApplied(now) => state = Some(now),
        }
    }
}

// --------------------------------------------------------------------------- //
// request_extras (the `updates -F` OBS fallback)                              //
// --------------------------------------------------------------------------- //

/// The OBS-side details `updates -F` cannot get from TeReGen's queue listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestExtras {
    /// The distinct `action/source/@package` values in document order: the
    /// `Package-Streams` set (bare names like `glibc`, never the
    /// `codestreams` project identifiers TeReGen carries).
    pub src_packages: Vec<String>,
    /// The request's `<issue>` references as `tracker#name` (bare `name` when
    /// OBS served no tracker).
    pub issues: Vec<String>,
    /// The `comments/request/{id}` comments in document order, plus whether
    /// that document was readable: an unreadable comments document (transport
    /// or parse failure) sets `comments_unavailable` and leaves `comments`
    /// empty, so the caller can render `unavailable` rather than `-`
    /// (chatter must still not hide packages and issues).
    pub comments: Vec<ObsComment>,
    /// True when the comments document could not be read or parsed. The row's
    /// packages and issues are still served; only Comments degrades.
    pub comments_unavailable: bool,
}

/// Format one issue reference the way the queue renders it.
fn format_issue(tracker: &str, name: &str) -> String {
    if tracker.is_empty() {
        name.to_owned()
    } else {
        format!("{tracker}#{name}")
    }
}

/// Fetch the OBS-side details `updates -F` falls back to for one request: the
/// request document (the `src_package` set, the issue refs) plus its
/// comments.
///
/// An unreadable comments document (transport failure or parse failure)
/// degrades to no comments with `comments_unavailable` set, rather than
/// failing the row; a failing request GET is an error (without the document
/// nothing is served).
///
/// # Errors
///
/// Returns [`ObsError`] on a transport/API failure of the request GET, or when
/// the request document fails to parse.
pub async fn request_extras(
    client: &ObsClient,
    rrid: &RequestReviewID,
) -> Result<RequestExtras, ObsError> {
    let request = get_request_bare(client, rrid).await?;
    let (comments, comments_unavailable) = match client
        .get(&format!("comments/request/{}", reqid(rrid)), &[])
        .await
    {
        Ok(body) => match parse_request_comments(&body) {
            Ok(comments) => (comments, false),
            Err(e) => {
                tracing::debug!("OBS comments for request {} unparseable: {e}", reqid(rrid));
                (Vec::new(), true)
            }
        },
        Err(e) => {
            tracing::debug!("OBS comments for request {} unreadable: {e}", reqid(rrid));
            (Vec::new(), true)
        }
    };
    let issues = request
        .issues
        .iter()
        .map(|i| format_issue(&i.tracker, &i.name))
        .collect();
    Ok(RequestExtras {
        src_packages: request.src_packages,
        issues,
        comments,
        comments_unavailable,
    })
}

/// Fetch [`request_extras`] for many requests with bounded concurrency, in
/// input order (position `i` of the output is position `i` of the input).
/// One row's failure is its own `Err`, never a neighbour's.
pub async fn requests_extras(
    client: &ObsClient,
    rrids: &[RequestReviewID],
) -> Vec<Result<RequestExtras, ObsError>> {
    // Bounded so a large `--limit` does not open that many connections at once;
    // `buffered` keeps the positional mapping.
    let futures: Vec<_> = rrids
        .iter()
        .map(|rrid| request_extras(client, rrid))
        .collect();
    stream::iter(futures)
        .buffered(REQUESTS_CONCURRENCY)
        .collect()
        .await
}

// --------------------------------------------------------------------------- //
// comment                                                                      //
// --------------------------------------------------------------------------- //

/// POST a raw (unprefixed) comment to the request.
///
/// # Errors
///
/// Returns [`ObsError::Op`] for a whitespace-only comment, or a transport/API
/// error from the POST.
pub async fn comment(
    client: &ObsClient,
    rrid: &RequestReviewID,
    text: &str,
) -> Result<(), ObsError> {
    if text.trim().is_empty() {
        return Err(ObsError::Op("refusing to post an empty comment".to_owned()));
    }
    client
        .post_write(&format!("comments/request/{}", reqid(rrid)), &[], text)
        .await?;
    Ok(())
}

// --------------------------------------------------------------------------- //
// assign                                                                       //
// --------------------------------------------------------------------------- //

/// The groups `user` belongs to (`GET group?login=<user>`).
pub(crate) async fn user_groups(
    client: &ObsClient,
    user: &str,
) -> Result<HashSet<String>, ObsError> {
    let directory = client.get("group", &[("login", user.to_owned())]).await?;
    Ok(parse_group_directory(&directory)?.into_iter().collect())
}

/// The qam groups (automation groups excluded) with an open (`new`) review.
fn open_qam_groups(request: &models::Request) -> Vec<String> {
    let mut groups: Vec<String> = request
        .reviews
        .iter()
        .filter(|r| r.state == "new")
        .filter_map(|r| r.by_group.as_deref())
        .filter(|g| is_qam_group(g))
        .map(ToOwned::to_owned)
        .collect();
    groups.sort();
    groups.dedup();
    groups
}

/// Resolve the group(s) to assign: explicit ones pass through; with `all`,
/// every open qam group the user is in (possibly none); otherwise auto-infer
/// the single one, refusing if that is not exactly one.
async fn resolve_assign_groups(
    client: &ObsClient,
    request: &models::Request,
    user: &str,
    groups: &[String],
    all: bool,
) -> Result<Vec<String>, ObsError> {
    if !groups.is_empty() {
        return Ok(groups.to_vec());
    }
    let user_groups = user_groups(client, user).await?;
    let candidates: Vec<String> = open_qam_groups(request)
        .into_iter()
        .filter(|g| user_groups.contains(g))
        .collect();
    if all || candidates.len() == 1 {
        return Ok(candidates);
    }
    let remedy = if candidates.is_empty() {
        "pass -g".to_owned()
    } else {
        "pass -g <group>, or --all-groups to take them all".to_owned()
    };
    let listed = if candidates.is_empty() {
        "none".to_owned()
    } else {
        group_names(&candidates)
    };
    Err(ObsError::Op(format!(
        "cannot auto-infer a single qam group to assign {user} to \
         (open groups the user is in: {listed}); {remedy}"
    )))
}

/// Refuse to assign `group` when its review is already approved, or held by
/// another user (unless `force`) or by `user` themselves: OBS's `assignreview`
/// checks none of that and would open a fresh review on an approved request.
///
/// `force` does not lift the caller's own hold, as Gitea's does: the re-assign
/// changes no OBS state and only appends a reopen, which `inference` replays as
/// a revert when the caller's user review carries no placeable assign event.
fn refuse_held(
    request: &models::Request,
    group: &str,
    user: &str,
    force: bool,
) -> Result<(), ObsError> {
    let hold = group_hold(request, group, user);
    let (whole_group, whole_id) = (one_line(group, None), one_line(&request.reqid, None));
    let (group, reqid) = (shown(group), shown(&request.reqid));
    match hold {
        GroupHold::Free => Ok(()),
        GroupHold::HeldBy { .. } if force => Ok(()),
        GroupHold::Approved { by } => {
            let by = by
                .map(|(who, when)| format!(" by {} on {}", shown(&who), shown(&when)))
                .unwrap_or_default();
            Err(ObsError::Op(format!(
                "{group} review on request {reqid} was already accepted{by}; refusing to \
                 assign (it would open a new review for {user}). If the group must test it \
                 again, re-request its review first — mtui has no command for that; \
                 `osc review add -G {whole_group} {whole_id}` does it"
            )))
        }
        GroupHold::HeldBy { user: holder } => Err(ObsError::Op(format!(
            "{group} review on request {reqid} is accepted and {} has an open review \
             on the request; refusing to assign (pass --force to override)",
            shown(&holder)
        ))),
        GroupHold::HeldByMe => Err(ObsError::Op(format!(
            "{user} already holds the {group} review on request {reqid}; nothing to do — \
             `unassign` to hand it back, unless someone else assigned {user}: OBS records \
             that against them, so `unassign` refuses too (--force does not re-assign your \
             own review)"
        ))),
    }
}

/// Refuse if a related qam request was declined and `user` was not on it.
async fn check_previous_rejects(
    client: &ObsClient,
    request: &models::Request,
    user: &str,
) -> Result<(), ObsError> {
    let Some(src_project) = request.src_project.as_deref() else {
        return Ok(());
    };
    let collection = client
        .get(
            "request",
            &[
                ("project", src_project.to_owned()),
                ("view", "collection".to_owned()),
                ("withfullhistory", "1".to_owned()),
            ],
        )
        .await?;
    let related: Vec<models::Request> = parse_request_collection(&collection)?
        .into_iter()
        .filter(|r| {
            r.reviews
                .iter()
                .any(|rev| rev.by_group.as_deref().is_some_and(is_qam_group))
        })
        .collect();
    let declined: Vec<&models::Request> =
        related.iter().filter(|r| r.state == "declined").collect();
    if declined.is_empty() {
        return Ok(());
    }
    let prior_reviewer = declined
        .iter()
        .flat_map(|r| r.reviews.iter())
        .any(|rev| rev.by_user.as_deref() == Some(user));
    if !prior_reviewer {
        return Err(ObsError::Op(format!(
            "request was previously declined and {user} was not a prior \
             reviewer; refusing to assign (a re-review needs the original \
             reviewer)"
        )));
    }
    Ok(())
}

/// What [`assign`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssignOutcome {
    /// The acting user.
    pub user: String,
    /// The groups assigned to `user` by this call, in the order posted.
    pub taken: Vec<String>,
    /// The groups `user` already held when the request was read.
    pub held: Vec<String>,
}

/// Assign the review to `user` for the resolved group(s); with `all_groups`,
/// every open qam group review of a group `user` belongs to.
///
/// # Errors
///
/// Returns [`ObsError::Op`] if the request is not open for review, the group
/// cannot be auto-inferred, its review is already accepted or held by another
/// user (unless `force`) or by `user` themselves, no testreport exists
/// (non-PI), or a previous decline blocks the re-review; or a transport/API
/// error.
pub async fn assign(
    client: &ObsClient,
    reports_url: &str,
    rrid: &RequestReviewID,
    user: &str,
    groups: &[String],
    force: bool,
    all_groups: bool,
) -> Result<AssignOutcome, ObsError> {
    let request = get_request(client, rrid).await?;
    // The plugin's Request.OPEN_STATES: OBS reports "new" while a request still
    // has an open review it has not moved on from.
    if request.state != "new" && request.state != "review" {
        return Err(ObsError::Op(format!(
            "request {} is not open for review (state={:?}); refusing to assign",
            shown(&request.reqid),
            request.state
        )));
    }
    let resolved = resolve_assign_groups(client, &request, user, groups, all_groups).await?;
    let mut held: Vec<String> = assignments_for_user(&request, user)
        .into_iter()
        .map(|a| a.group)
        .collect();
    held.sort();
    held.dedup();
    if resolved.is_empty() {
        if !held.is_empty() {
            return Ok(AssignOutcome {
                user: user.to_owned(),
                taken: Vec::new(),
                held,
            });
        }
        let open = open_qam_groups(&request);
        let open = if open.is_empty() {
            "none".to_owned()
        } else {
            group_names(&open)
        };
        return Err(ObsError::Op(format!(
            "no open qam group review on request {} is in a group {user} belongs to \
             (open qam groups: {open}); pass -g <group> to take one anyway",
            shown(&request.reqid)
        )));
    }
    // Every group before any POST: one refusal must not leave the request
    // half-assigned.
    for group in &resolved {
        refuse_held(&request, group, user, force)?;
    }
    if !skips_maintenance_testreport(rrid) {
        if super::preconditions::fetch_testreport_log(client.http(), reports_url, rrid)
            .await
            .is_none()
        {
            return Err(ObsError::Op(format!(
                "no testreport found for {rrid} on qam.suse.de; refusing to \
                 assign (the report generator may still be running)"
            )));
        }
        check_previous_rejects(client, &request, user).await?;
    }
    let mut taken: Vec<String> = Vec::new();
    for (i, group) in resolved.iter().enumerate() {
        if client.cancelled() {
            return Err(ObsError::Cancelled(if taken.is_empty() {
                format!(
                    "cancelled before assigning {}; nothing was assigned",
                    group_names(&resolved)
                )
            } else {
                format!(
                    "cancelled after assigning {}; {} not assigned",
                    group_names(&taken),
                    group_names(&resolved[i..])
                )
            }));
        }
        let posted = client
            .post_write(
                &format!("request/{}", reqid(rrid)),
                &[
                    ("cmd", "assignreview".to_owned()),
                    ("reviewer", user.to_owned()),
                    ("by_group", group.clone()),
                ],
                &format!("Assigning {user} to {group} for {rrid}."),
            )
            .await;
        match posted {
            Ok(_) => taken.push(group.clone()),
            Err(e) if taken.is_empty() => return Err(e),
            Err(e) => {
                return Err(ObsError::AssignPartial {
                    taken,
                    failed: group.clone(),
                    pending: resolved[i + 1..].to_vec(),
                    source: Box::new(e),
                });
            }
        }
    }
    Ok(AssignOutcome {
        user: user.to_owned(),
        taken,
        held,
    })
}

// --------------------------------------------------------------------------- //
// unassign                                                                     //
// --------------------------------------------------------------------------- //

/// Revert `user`'s assignment for the resolved (or explicit) group(s).
///
/// # Errors
///
/// Returns [`ObsError::Op`] if `user` holds no assignment; or a transport/API
/// error.
pub async fn unassign(
    client: &ObsClient,
    rrid: &RequestReviewID,
    user: &str,
    groups: &[String],
) -> Result<(), ObsError> {
    let request = get_request(client, rrid).await?;
    let own = assignments_for_user(&request, user);
    if own.is_empty() {
        return Err(ObsError::Op(format!(
            "{user} holds no review assignment on request {}; nothing to unassign",
            shown(&request.reqid)
        )));
    }
    let resolved = if groups.is_empty() {
        let mut inferred: Vec<String> = own.into_iter().map(|a| a.group).collect();
        inferred.sort();
        inferred.dedup();
        inferred
    } else {
        groups.to_vec()
    };
    for group in resolved {
        client
            .post_write(
                &format!("request/{}", reqid(rrid)),
                &[
                    ("cmd", "assignreview".to_owned()),
                    ("revert", "1".to_owned()),
                    ("reviewer", user.to_owned()),
                    ("by_group", group.clone()),
                ],
                &format!("Unassigning {user} from {rrid} for group {group}."),
            )
            .await?;
    }
    Ok(())
}

// --------------------------------------------------------------------------- //
// approve (user path only)                                                     //
// --------------------------------------------------------------------------- //

/// The checks [`approve`] makes that do not read the report document: no
/// groups were given, and the user holds an assignment on the request.
/// Read-only, so a caller can refuse before it publishes anything. The verdict
/// check is not part of this: it reads the server's copy of the document, which
/// the caller may be about to change.
///
/// # Errors
///
/// Returns [`ObsError::Op`] if groups are given (group-approve refused) or the
/// user is not assigned; or a transport/API error.
pub async fn approve_preflight(
    client: &ObsClient,
    rrid: &RequestReviewID,
    user: &str,
    groups: &[String],
) -> Result<(), ObsError> {
    if !groups.is_empty() {
        return Err(ObsError::Op(
            "group approval is not supported by the native OBS backend \
             (it can leave the update in an inconsistent state); take the group with \
             assign -g <group> (or assign --all-groups), then approve without -g: one \
             approval covers every group review assigned to you"
                .to_owned(),
        ));
    }
    let request = get_request(client, rrid).await?;
    if assignments_for_user(&request, user).is_empty() {
        return Err(ObsError::Op(format!(
            "{user} is not assigned to request {}; assign it to yourself before approving",
            shown(&request.reqid)
        )));
    }
    Ok(())
}

/// Accept the review by user; group-approve is refused (parity).
///
/// # Errors
///
/// Returns [`ObsError::Op`] if groups are given (group-approve refused) or the
/// user is not assigned; [`ObsError::Verdict`] if the report document's verdict
/// is not `PASSED` or, with `content_check`, it has a `report_check` error
/// (non-PI); or a transport/API error.
pub async fn approve(
    client: &ObsClient,
    v2: &TeregenV2,
    fancy_reports_url: &str,
    rrid: &RequestReviewID,
    user: &str,
    groups: &[String],
    content_check: Option<Workflow>,
) -> Result<ReviewChange, ObsError> {
    let read = ApprovalRead::Content(content_check);
    approve_reading(client, v2, fancy_reports_url, rrid, user, groups, read).await
}

/// [`approve`], its document read needing `read`.
///
/// # Errors
///
/// As [`approve`], and the revision refusals of `read`.
pub(crate) async fn approve_reading(
    client: &ObsClient,
    v2: &TeregenV2,
    fancy_reports_url: &str,
    rrid: &RequestReviewID,
    user: &str,
    groups: &[String],
    read: ApprovalRead<'_>,
) -> Result<ReviewChange, ObsError> {
    approve_preflight(client, rrid, user, groups).await?;
    // A revision binding is never skipped, the PI exemption included.
    if matches!(read, ApprovalRead::Revision(_)) || gates_on_report_document(rrid) {
        gate(v2, rrid, Decision::Approve, read).await?;
    }
    let comment = format!(
        "{PREFIX}Approving {rrid} for {user}. Testreport: {}",
        comment_report_url(fancy_reports_url, rrid)
    );
    changereviewstate(client, rrid, "accepted", user, &comment, false).await
}

/// A review still `new` on a request that keeps it from releasing: a QAM
/// group's (a tester's or an automation's), or the acting user's own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenReview {
    /// An open review by this QAM group.
    Group(String),
    /// An open review by this QAM automation group (`qam-auto`, `qam-openqa`).
    AutomatedGroup(String),
    /// An open review by this user (only ever the acting user).
    User(String),
}

impl std::fmt::Display for OpenReview {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Group(name) => write!(f, "group {name}"),
            Self::AutomatedGroup(name) => write!(f, "group {name} (automated)"),
            Self::User(name) => write!(f, "user {name}"),
        }
    }
}

/// The open QAM group reviews (automation groups included) and `user`'s own
/// open review of an already-fetched request, in document order.
#[must_use]
pub fn open_reviews_in(request: &models::Request, user: &str) -> Vec<OpenReview> {
    request
        .reviews
        .iter()
        .filter(|r| r.state == "new")
        .filter_map(|r| match (&r.by_group, &r.by_user) {
            (Some(group), _) if is_qam_group(group) => Some(OpenReview::Group(group.clone())),
            (Some(group), _) if is_qam_automation_group(group) => {
                Some(OpenReview::AutomatedGroup(group.clone()))
            }
            (Some(_), _) => None,
            (None, Some(by)) => (by == user).then(|| OpenReview::User(by.clone())),
            (None, None) => None,
        })
        .collect()
}

// --------------------------------------------------------------------------- //
// reject (always by_user)                                                      //
// --------------------------------------------------------------------------- //

/// Append `<reqid>:<reason>` to the source project's `MAINT:RejectReason`,
/// returning what was appended and where.
async fn write_reject_reason(
    client: &ObsClient,
    request: &models::Request,
    rrid: &RequestReviewID,
    reason: &str,
) -> Result<Option<(String, String)>, ObsError> {
    let Some(src_project) = request.src_project.as_deref() else {
        return Ok(None);
    };
    let path =
        format!("source/{src_project}/_attribute/{REJECT_REASON_NAMESPACE}:{REJECT_REASON_NAME}");
    let existing_body = client.get(&path, &[]).await?;
    let mut merged = parse_reject_reason_values(&existing_body)?;
    let value = format!("{}:{reason}", reqid(rrid));
    merged.push(value.clone());
    match client
        .post_write(&path, &[], &build_reject_reason_body(&merged))
        .await
    {
        Ok(_) => Ok(Some((src_project.to_owned(), value))),
        Err(e) if e.is_read_timeout() => Err(ObsError::RejectReasonUnknown {
            source: Box::new(e),
            project: src_project.to_owned(),
            value,
        }),
        Err(e) => Err(e),
    }
}

/// Carry the reason `write_reject_reason` already appended on a failed
/// decline: it appends unconditionally, so a re-run adds it again.
fn with_written_reason(e: ObsError, written: Option<(String, String)>) -> ObsError {
    match written {
        Some((project, value)) => ObsError::AfterRejectReason {
            source: Box::new(e),
            project,
            value,
        },
        None => e,
    }
}

/// Decline the review by user, recording the reject reason attribute.
///
/// `groups` is ignored (native reject is always `by_user`) and a non-empty value
/// is logged at INFO. The reviewer's `message` is required but deliberately
/// **not** recorded in the decline comment.
///
/// # Errors
///
/// Returns [`ObsError::Verdict`] if the report document's verdict is not `FAILED` or
/// it has no comment (non-PI); or a transport/API error.
// The explicit-params design (no `Config` coupling) puts `reject` one arg past
// clippy's default threshold.
#[allow(clippy::too_many_arguments)]
pub async fn reject(
    client: &ObsClient,
    v2: &TeregenV2,
    fancy_reports_url: &str,
    rrid: &RequestReviewID,
    user: &str,
    groups: &[String],
    reason: &str,
    _message: &str,
) -> Result<ReviewChange, ObsError> {
    if !groups.is_empty() {
        tracing::info!("reject ignores -g/--group (native reject is always by_user)");
    }
    let request = get_request(client, rrid).await?;
    let mut written = None;
    if gates_on_report_document(rrid) {
        verdict_gate(v2, rrid, Decision::Reject, None).await?;
        if client.cancelled() {
            return Err(ObsError::Cancelled(format!(
                "cancelled before rejecting request {}; nothing was changed",
                reqid(rrid)
            )));
        }
        written = write_reject_reason(client, &request, rrid, reason).await?;
    }
    // Parity: the reviewer's -M message is not recorded in the decline comment.
    let comment = format!(
        "{PREFIX}Declining request {rrid} for {user}. See Testreport: {}",
        comment_report_url(fancy_reports_url, rrid)
    );
    // Once the reason is written, the decline must follow it even on a cancel.
    changereviewstate(client, rrid, "declined", user, &comment, written.is_some())
        .await
        .map_err(|e| with_written_reason(e, written))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pi_skips_the_maintenance_testreport() {
        for id in ["SUSE:PI:1.1:70000", "SUSE:PI:42:99"] {
            let rrid = RequestReviewID::parse(id).unwrap();
            assert!(
                skips_maintenance_testreport(&rrid),
                "{id} must skip the qam.suse.de preconditions"
            );
        }
    }

    #[test]
    fn maintenance_still_requires_the_testreport() {
        let rrid = RequestReviewID::parse("SUSE:Maintenance:1:56789").unwrap();
        assert!(!skips_maintenance_testreport(&rrid));
    }

    #[test]
    fn review_comment_urls_follow_report_document_presence() {
        let maintenance = RequestReviewID::parse("SUSE:Maintenance:1:56789").unwrap();
        assert_eq!(
            comment_report_url("https://qam.suse.de/reports/", &maintenance),
            "https://qam.suse.de/reports/SUSE:Maintenance:1:56789/report"
        );

        let pi = RequestReviewID::parse("SUSE:PI:1:56789").unwrap();
        assert_eq!(
            comment_report_url("https://qam.suse.de/reports/", &pi),
            "https://qam.suse.de/reports/SUSE:PI:1:56789/log"
        );
    }

    /// A transport failure after the reason was written names it too.
    #[tokio::test]
    async fn a_transport_failure_after_the_reason_names_it() {
        let refused = reqwest::Client::new()
            .get("http://127.0.0.1:1/")
            .send()
            .await
            .unwrap_err();
        let written = Some((
            "SUSE:Maintenance:1".to_owned(),
            "56789:not_fixed".to_owned(),
        ));
        let err = with_written_reason(ObsError::Http(refused.into()), written);
        assert!(
            matches!(&err, ObsError::AfterRejectReason { source, .. }
                if matches!(**source, ObsError::Http(_))),
            "{err:?}"
        );
        assert!(
            err.to_string().ends_with(
                "the reject reason 56789:not_fixed was already added to SUSE:Maintenance:1's \
                 MAINT:RejectReason, so running reject again would add it a second time"
            ),
            "{err}"
        );
    }

    #[test]
    fn format_issue_without_tracker_is_the_bare_name() {
        // Kills always rendering `tracker#name`, which prints `#1` for an
        // untracked issue reference.
        assert_eq!(format_issue("bnc", "1"), "bnc#1");
        assert_eq!(format_issue("", "1"), "1");
    }
}
