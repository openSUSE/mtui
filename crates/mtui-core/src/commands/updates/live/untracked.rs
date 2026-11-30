//! The untracked list of `updates --live`: open pull requests of the
//! `[gitea] pulls_repo` repository that request a judged group's review and
//! that TeReGen's testing list has no row for, each read as a shown row is.
//!
//! A tracked row is paired with a pull request by its SLFO review id alone:
//! every SLFO document mtui has seen names a pull request of one repository,
//! and a queue row names none.

use std::collections::HashSet;
use std::time::Duration;

use mtui_datasources::gitea::{DEFAULT_GROUP, OpenPull, open_pulls_page};
use mtui_datasources::{HttpClient, TeReGen, UpdatesQuery, sanitize_url};
use mtui_types::url_redaction::sanitize_urls_in_text;
use mtui_types::{RequestKind, RequestReviewID};
use serde::Serialize;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::{Standing, classify};
use crate::commands::apicall::{teregen_client, teregen_failure};
use crate::commands::review_state::{SOURCE_BUDGET, until_cancelled};
use crate::commands::support::{one_line, unless_cancelled};
use crate::review::{ReadContext, TEXT_LIMIT, Target, UpdateReview, read_update};
use crate::session::Session;

/// How much the untracked list may read.
#[derive(Debug, Clone, Copy)]
pub(super) struct Limits {
    /// Listing pages: 30 pages of 50.
    pub(super) pages: u32,
    /// Candidates kept (verdict not given) before reading stops.
    pub(super) kept: usize,
    /// Candidates read at most, kept or not.
    pub(super) reads: usize,
    /// The wall-clock budget of the whole listing, and of each candidate's
    /// read of one source.
    pub(super) budget: Duration,
    /// Candidates read at once.
    pub(super) batch: usize,
}

/// The limits `--live` reads with. A page answers in about the time of one
/// row's read, so the listing gets the budget of one source.
pub(super) const LIMITS: Limits = Limits {
    pages: 30,
    kept: 20,
    reads: 60,
    budget: SOURCE_BUDGET,
    batch: 4,
};

/// How far the untracked list got.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Status {
    /// Nothing was asked: no repository is set.
    NotRead,
    /// Every open pull request was listed and every candidate read.
    Complete,
    /// The listing or the reads were cut short; the list is not complete.
    Partial,
    /// The listing could not be read; the list is unknown, not empty.
    Failed,
    /// A cancel stopped it.
    Cancelled,
}

/// What the untracked list read, without its rows.
#[derive(Debug, Clone, Serialize)]
pub(super) struct Untracked {
    pub(super) status: Status,
    /// Why it is not read, failed or partial.
    pub(super) reason: Option<String>,
    pub(super) repository: Option<String>,
    /// The groups whose review a candidate requests.
    pub(super) groups: Vec<String>,
    /// Distinct open pull requests the listing returned.
    pub(super) open_read: usize,
    /// Gitea's `X-Total-Count` on the last page read.
    pub(super) open_total: Option<u64>,
    /// Not drafts, requesting a group's review, absent from TeReGen's
    /// testing list.
    pub(super) candidates: usize,
    /// Drafts that would otherwise be candidates; not part of the list.
    pub(super) drafts: usize,
    /// Candidates read live.
    pub(super) read: usize,
    /// Candidates not read: past a limit, or left by a cancel.
    pub(super) not_read: usize,
}

impl Untracked {
    pub(super) fn not_read(reason: &str) -> Self {
        Self::empty(Status::NotRead, Some(reason.to_owned()))
    }

    pub(super) fn cancelled() -> Self {
        Self::empty(Status::Cancelled, None)
    }

    fn empty(status: Status, reason: Option<String>) -> Self {
        Self {
            status,
            reason,
            repository: None,
            groups: Vec::new(),
            open_read: 0,
            open_total: None,
            candidates: 0,
            drafts: 0,
            read: 0,
            not_read: 0,
        }
    }

    pub(super) fn fail(&mut self, reason: &str) {
        self.status = Status::Failed;
        self.reason = Some(one_line(&sanitize_urls_in_text(reason), Some(TEXT_LIMIT)));
    }

    /// The one line the text listing prints for it, a partial list said so
    /// up front.
    pub(super) fn line(&self) -> String {
        let reason = self.reason.as_deref().unwrap_or("");
        match self.status {
            Status::NotRead => format!("the untracked list was not read: {reason}"),
            Status::Failed => {
                format!("the untracked list could not be read: {reason}; it is unknown, not empty")
            }
            Status::Cancelled => format!(
                "the untracked list was cancelled after listing {} open pull requests and \
                 reading {} of {} candidates; it is unknown, not complete",
                self.open_read, self.read, self.candidates
            ),
            Status::Complete | Status::Partial => {
                let lead = if self.status == Status::Partial {
                    format!("untracked list PARTIAL ({reason}): ")
                } else {
                    "untracked list: ".to_owned()
                };
                let total = self
                    .open_total
                    .map_or_else(|| "?".to_owned(), |t| t.to_string());
                format!(
                    "{lead}{} of {total} open pull requests in {} listed; {} request the review \
                     of {} and are not in TeReGen's testing list; {} read live, {} not read; \
                     drafts are not part of the list ({} skipped)",
                    self.open_read,
                    self.repository.as_deref().unwrap_or("?"),
                    self.candidates,
                    self.groups.join(", "),
                    self.read,
                    self.not_read,
                    self.drafts
                )
            }
        }
    }
}

/// One candidate, read.
pub(super) struct Candidate {
    pub(super) number: u64,
    /// Its web URL, as shown.
    pub(super) url: String,
    pub(super) review: UpdateReview,
}

/// The untracked candidates read, with the summary.
pub(super) struct Found {
    pub(super) summary: Untracked,
    pub(super) reads: Vec<Candidate>,
    pub(super) cancelled: bool,
}

impl Found {
    fn summary(summary: Untracked, cancelled: bool) -> Self {
        Self {
            summary,
            reads: Vec::new(),
            cancelled,
        }
    }
}

/// The groups a candidate must request: the `-G` groups, else the default.
/// `--live` refuses a `-G` naming an automation group before this runs.
fn groups_for(filter: &[String]) -> Vec<String> {
    let judged = super::judged_filter(filter);
    if judged.is_empty() {
        vec![DEFAULT_GROUP.to_owned()]
    } else {
        judged
    }
}

/// The SLFO review ids of TeReGen's rows: an SLFO RRID's pull request is the
/// one whose number is its review id, as the live read pairs them.
pub(super) fn tracked_numbers(rows: &[Value]) -> HashSet<u64> {
    rows.iter()
        .filter_map(|r| r.get("id").and_then(Value::as_str))
        .filter_map(|id| RequestReviewID::parse(id).ok())
        .filter(|rrid| rrid.kind == RequestKind::Slfo)
        .map(|rrid| rrid.review_id)
        .collect()
}

/// The open pull requests that request one of `groups` (logins compare
/// ignoring ASCII case, as Gitea's do) and are not tracked, newest first;
/// and how many drafts were left out.
fn candidates(pulls: &[OpenPull], groups: &[String], tracked: &HashSet<u64>) -> (Vec<u64>, usize) {
    let logins: Vec<String> = groups.iter().map(|g| format!("{g}-review")).collect();
    let mut wanted: Vec<&OpenPull> = pulls
        .iter()
        .filter(|p| {
            p.requested
                .iter()
                .any(|r| logins.iter().any(|l| l.eq_ignore_ascii_case(r)))
        })
        .filter(|p| !tracked.contains(&p.number))
        .collect();
    wanted.sort_by_key(|p| std::cmp::Reverse(p.number));
    wanted.dedup_by_key(|p| p.number);
    let drafts = wanted.iter().filter(|p| p.draft == Some(true)).count();
    let numbers = wanted
        .into_iter()
        .filter(|p| p.draft != Some(true))
        .map(|p| p.number)
        .collect();
    (numbers, drafts)
}

/// How a listing ended.
#[derive(Debug, PartialEq, Eq)]
enum End {
    /// Gitea named no further page.
    Last,
    /// Stopped early: why.
    Cut(String),
    /// A page with pull requests and no `Link` header, as Gitea answers a
    /// listing that fits on one page: only the count can say it is complete.
    NoLink,
    /// Failed: why.
    Failed(String),
    Cancelled,
}

struct Listed {
    pulls: Vec<OpenPull>,
    /// Entries read, duplicates included.
    entries: usize,
    /// `X-Total-Count` on the first page that sent one.
    first_total: Option<u64>,
    /// `X-Total-Count` on the last page that sent one.
    total: Option<u64>,
    end: End,
}

/// Every page of open pull requests, bounded by `limits`, stopped by a cancel
/// between and during pages.
async fn list(
    http: &HttpClient,
    token: &str,
    gitea_url: &str,
    repo: &str,
    limits: Limits,
    cancel: &CancellationToken,
) -> Listed {
    let deadline = tokio::time::Instant::now() + limits.budget;
    let mut out = Listed {
        pulls: Vec::new(),
        entries: 0,
        first_total: None,
        total: None,
        end: End::Last,
    };
    for page in 1..=limits.pages {
        let read = tokio::time::timeout_at(
            deadline,
            open_pulls_page(http.clone(), token, gitea_url, repo, page),
        );
        let result = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                out.end = End::Cancelled;
                return out;
            }
            r = read => r,
        };
        let read = match result {
            Err(_) => {
                out.end = End::Failed(format!("no full listing within {:?}", limits.budget));
                return out;
            }
            Ok(Err(e)) => {
                out.end = End::Failed(e.to_string());
                return out;
            }
            Ok(Ok(read)) => read,
        };
        if let Some(reason) = read.unreadable.first() {
            out.end = End::Failed(format!(
                "{} listed pull request(s) could not be read, first: {reason}",
                read.unreadable.len()
            ));
            return out;
        }
        out.first_total = out.first_total.or(read.total);
        out.total = read.total.or(out.total);
        out.entries += read.pulls.len();
        let empty = read.pulls.is_empty();
        out.pulls.extend(read.pulls);
        match read.next {
            Some(true) if page == limits.pages => {
                out.end = End::Cut(format!("stopped at the cap of {} pages", limits.pages));
                return out;
            }
            Some(true) => {}
            Some(false) => return out,
            None if empty => return out,
            None => {
                out.end = End::NoLink;
                return out;
            }
        }
    }
    out
}

/// Read the untracked list. `filter` is the `-G` list as given, `tracked` the
/// review ids the shown rows already pair. Never fails the call itself: a
/// failure is in the summary, for the caller to report after the listing.
pub(super) async fn find(
    session: &mut Session,
    filter: &[String],
    mut tracked: HashSet<u64>,
    limits: Limits,
) -> Found {
    let repo = session.config.gitea_pulls_repo.clone();
    if repo.is_empty() {
        return Found::summary(
            Untracked::not_read(
                "no [gitea] pulls_repo is set; set it to list the open pull requests TeReGen \
                 has not ingested",
            ),
            false,
        );
    }
    let groups = groups_for(filter);
    let mut summary = Untracked {
        repository: Some(repo.clone()),
        groups: groups.clone(),
        ..Untracked::empty(Status::Complete, None)
    };
    let cancel = session.cancel_token();
    if session.config.gitea_token.is_empty() {
        summary.fail("no [gitea] token is set");
        return Found::summary(summary, false);
    }
    let teregen = match teregen_client(session) {
        Ok(t) => t,
        Err(e) => {
            summary.fail(&e.to_string());
            return Found::summary(summary, false);
        }
    };
    let testing = match testing_list(&teregen, &cancel).await {
        Ok(Some(rows)) => rows,
        Ok(None) => {
            summary.status = Status::Cancelled;
            return Found::summary(summary, true);
        }
        Err(reason) => {
            summary.fail(&reason);
            return Found::summary(summary, false);
        }
    };
    tracked.extend(tracked_numbers(&testing));
    let http = match session.http_client() {
        Ok(h) => h,
        Err(e) => {
            summary.fail(&format!("could not build an HTTP client: {e}"));
            return Found::summary(summary, false);
        }
    };
    let gitea_url = session.config.gitea_url.clone();
    let token = session.config.gitea_token.clone();
    let listed = list(&http, &token, &gitea_url, &repo, limits, &cancel).await;
    let distinct: HashSet<u64> = listed.pulls.iter().map(|p| p.number).collect();
    summary.open_read = distinct.len();
    summary.open_total = listed.total;
    let mut cut = Vec::new();
    match listed.end {
        End::Cancelled => {
            summary.status = Status::Cancelled;
            return Found::summary(summary, true);
        }
        End::Failed(reason) => {
            summary.fail(&reason);
            return Found::summary(summary, false);
        }
        End::Cut(reason) => cut.push(reason),
        End::NoLink if listed.total.is_none() => {
            cut.push("Gitea sent no Link header and no count, so more pages may exist".to_owned());
        }
        End::NoLink | End::Last => {}
    }
    if let (Some(first), Some(last)) = (listed.first_total, listed.total)
        && first != last
    {
        // A pull request closed while the pages are read shifts the later
        // ones back, so one is never listed though nothing repeats.
        cut.push(format!(
            "Gitea's count of open pull requests went from {first} to {last} while the pages \
             were read"
        ));
    }
    if listed.entries > distinct.len() {
        cut.push(format!(
            "{} pull request(s) listed twice, so the pages moved while read",
            listed.entries - distinct.len()
        ));
    }
    if cut.is_empty()
        && let Some(total) = listed.total
        && (distinct.len() as u64) < total
    {
        cut.push(format!(
            "Gitea counts {total} open pull requests but its pages held {}",
            distinct.len()
        ));
    }
    let (numbers, drafts) = candidates(&listed.pulls, &groups, &tracked);
    summary.candidates = numbers.len();
    summary.drafts = drafts;
    let ctx = ReadContext {
        config: session.config.clone(),
        http,
        budget: limits.budget,
    };
    let base = gitea_url.trim_end_matches('/').to_owned();
    let (reads, cancelled) =
        read_candidates(ctx, &base, &repo, &numbers, &groups, limits, cancel).await;
    summary.read = reads.len();
    summary.not_read = numbers.len() - reads.len();
    if cancelled {
        summary.status = Status::Cancelled;
        return Found {
            summary,
            reads,
            cancelled,
        };
    }
    if summary.not_read > 0 {
        cut.push(format!(
            "{} candidate(s) not read past {} kept or {} read",
            summary.not_read, limits.kept, limits.reads
        ));
    }
    if !cut.is_empty() {
        summary.status = Status::Partial;
        summary.reason = Some(cut.join("; "));
    }
    Found {
        summary,
        reads,
        cancelled,
    }
}

/// TeReGen's testing list for every assignee and every group: `Ok(None)` on a
/// cancel, `Err` when it cannot be read or has no `updates` array.
async fn testing_list(
    teregen: &TeReGen,
    cancel: &CancellationToken,
) -> Result<Option<Vec<Value>>, String> {
    let query = UpdatesQuery {
        review_groups: &[],
        status: Some("testing"),
        assignee: None,
        unassigned: false,
        with_assignment: true,
        no_cache: false,
    };
    let Some(answer) = unless_cancelled(cancel, teregen.updates(&query)).await else {
        return Ok(None);
    };
    match answer {
        Ok(Some(Value::Array(rows))) => Ok(Some(rows)),
        Ok(_) => Err("TeReGen's testing list came without an updates array".to_owned()),
        Err(e) => Err(format!(
            "TeReGen's testing list could not be read: {}",
            teregen_failure(&e)
        )),
    }
}

/// Read candidates newest first, a batch at a time, until `limits.kept` of
/// them still owe a verdict or `limits.reads` were read: a given verdict does
/// not use up the room of an owed one. Owned inputs only: `Session` is
/// `!Sync`, so it cannot be held across the reads.
async fn read_candidates(
    ctx: ReadContext,
    base: &str,
    repo: &str,
    numbers: &[u64],
    groups: &[String],
    limits: Limits,
    cancel: CancellationToken,
) -> (Vec<Candidate>, bool) {
    let mut out = Vec::new();
    let mut kept = 0;
    let mut next = 0;
    while next < numbers.len() && kept < limits.kept && out.len() < limits.reads {
        let take = limits
            .batch
            .min(limits.reads - out.len())
            .min(limits.kept - kept)
            .min(numbers.len() - next);
        let batch: Vec<_> = numbers[next..next + take]
            .iter()
            .map(|&number| {
                let ctx = ctx.clone();
                let groups = groups.to_vec();
                let url = one_line(
                    &sanitize_url(&format!("{base}/{repo}/pulls/{number}")),
                    Some(TEXT_LIMIT),
                );
                let api = format!("{base}/api/v1/repos/{repo}/pulls/{number}");
                async move {
                    let review =
                        read_update(&ctx, url.clone(), Target::Pull { api }, &groups).await;
                    Candidate {
                        number,
                        url,
                        review,
                    }
                }
            })
            .collect();
        next += take;
        let (done, cancelled) = until_cancelled(batch, &cancel).await;
        for candidate in done {
            let given = matches!(
                classify(&candidate.review, Some(groups)).map(|j| j.standing),
                Ok(Standing::Given(_))
            );
            if !given {
                kept += 1;
            }
            out.push(candidate);
        }
        if cancelled {
            return (out, true);
        }
    }
    (out, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pull(number: u64, draft: Option<bool>, requested: &[&str]) -> OpenPull {
        OpenPull {
            number,
            draft,
            requested: requested.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    #[test]
    fn candidates_request_a_group_are_untracked_and_drafts_count_apart() {
        let pulls = [
            pull(5, Some(false), &["qam-sle-review"]),
            pull(9, Some(false), &["QAM-SLE-Review", "reviewer-a"]),
            pull(7, Some(false), &["qam-sle-review"]),
            pull(6, Some(true), &["qam-sle-review"]),
            pull(8, Some(false), &["qam-openqa-review"]),
            pull(4, None, &["qam-sle-review"]),
            pull(5, Some(false), &["qam-sle-review"]),
        ];
        let tracked: HashSet<u64> = [7].into_iter().collect();
        let (numbers, drafts) = candidates(&pulls, &["qam-sle".to_owned()], &tracked);
        assert_eq!(numbers, [9, 5, 4]);
        assert_eq!(drafts, 1);
    }

    #[test]
    fn tracked_numbers_are_slfo_review_ids_only() {
        let rows = [
            json!({"id": "SUSE:SLFO:1.2:7"}),
            json!({"id": "SUSE:Maintenance:1:8"}),
            json!({"id": "not an rrid"}),
            json!({}),
        ];
        assert_eq!(tracked_numbers(&rows), [7].into_iter().collect());
    }

    #[test]
    fn candidates_are_asked_for_the_judged_g_groups_or_the_default() {
        assert_eq!(groups_for(&[]), vec!["qam-sle".to_owned()]);
        assert_eq!(
            groups_for(&["qam-cloud-review".to_owned(), "qam-cloud".to_owned()]),
            vec!["qam-cloud".to_owned()]
        );
    }

    #[test]
    fn a_partial_list_says_so_first() {
        let mut u = Untracked {
            repository: Some("products/SLFO".to_owned()),
            groups: vec!["qam-sle".to_owned()],
            open_read: 1500,
            open_total: Some(1600),
            candidates: 3,
            drafts: 1,
            read: 2,
            not_read: 1,
            ..Untracked::empty(Status::Partial, Some("stopped at the cap".to_owned()))
        };
        assert!(
            u.line()
                .starts_with("untracked list PARTIAL (stopped at the cap): 1500 of 1600"),
            "{}",
            u.line()
        );
        u.status = Status::Complete;
        assert!(
            u.line().starts_with("untracked list: 1500 of 1600"),
            "{}",
            u.line()
        );
    }
}
