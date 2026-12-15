//! TeReGen's SVN mirror of an uploaded report: the line `commit`, `approve`
//! and `reject` print after an upload, and `commit --wait-published`'s wait.

use std::future::Future;
use std::time::Duration;

use mtui_datasources::teregen::{MirrorState, MirrorStatus, TeregenV2Error, same_etag};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::support::one_line;
use crate::review::TEXT_LIMIT;

/// One read of the mirror state.
pub(crate) type MirrorRead = Result<MirrorStatus, TeregenV2Error>;

/// How `commit --wait-published` waits.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PublishWait {
    pub timeout: Duration,
    pub interval: Duration,
}

/// The wait between two reads of `commit --wait-published`.
pub(crate) const POLL_INTERVAL: Duration = Duration::from_secs(10);

/// What a single read after an upload prints. `ours` is the ETag the upload
/// stored; a published state for another document does not count as ours.
pub(crate) fn report_lines(read: &MirrorRead, ours: Option<&str>) -> Vec<String> {
    let status = match read {
        Ok(status) => status,
        Err(TeregenV2Error::Generating | TeregenV2Error::Busy) => {
            return vec![
                "SVN mirror: state not available yet (TeReGen is busy with this report)".to_owned(),
            ];
        }
        Err(TeregenV2Error::NotFound) => {
            return vec![
                "SVN mirror: mirror state unavailable (no mirror endpoint on this TeReGen)"
                    .to_owned(),
            ];
        }
        Err(e) => {
            return vec![format!(
                "SVN mirror: mirror state unavailable (read failed: {})",
                one_line(&e.to_string(), Some(TEXT_LIMIT))
            )];
        }
    };
    let mut lines = vec![match &status.state {
        MirrorState::Disabled => "SVN mirror: disabled on this TeReGen".to_owned(),
        MirrorState::Pending => format!("SVN mirror: commit pending{}", job_of(status)),
        MirrorState::Failed => failed_line(status),
        MirrorState::Published if ours_published(status, ours) => {
            "SVN mirror: published".to_owned()
        }
        MirrorState::Published => format!(
            "SVN mirror: published, but for another document than this upload (etag {})",
            etag_text(status.document_etag.as_deref())
        ),
        MirrorState::Unknown(None) => {
            "SVN mirror: state unknown (no recent mirror commit of this document recorded)"
                .to_owned()
        }
        MirrorState::Unknown(Some(_)) => format!(
            "SVN mirror: state {} (not known to this mtui)",
            state_text(&status.state)
        ),
    }];
    if status.queue_degraded {
        lines.push(
            "warning: TeReGen's SVN mirror queue is degraded; mirror commits may be delayed"
                .to_owned(),
        );
    }
    lines
}

/// How a [`wait_published`] ended.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum WaitOutcome {
    /// The mirror holds this upload.
    Published,
    /// Waiting cannot succeed; why.
    Stopped(String),
    /// The session was cancelled between reads; the last state seen.
    Cancelled(String),
}

/// Consecutive failed reads, a `503` and a `404` aside, a wait reads past;
/// the next one stops it.
const READ_FAILURES_TOLERATED: u32 = 3;

/// Reads the mirror state, starting from `first`, until it is published for
/// `ours`, fails, names another document, or `wait.timeout` passes. A `503`
/// is retried, and so are up to [`READ_FAILURES_TOLERATED`] other failed
/// reads in a row; a `404` stops the wait. `cancel` is observed between reads.
pub(crate) async fn wait_published<F, Fut>(
    mut read: F,
    first: MirrorRead,
    ours: Option<&str>,
    wait: PublishWait,
    cancel: &CancellationToken,
) -> WaitOutcome
where
    F: FnMut() -> Fut,
    Fut: Future<Output = MirrorRead>,
{
    let Some(ours) = ours else {
        return WaitOutcome::Stopped(
            "TeReGen returned no ETag for this upload, so no mirror state can be tied to it"
                .to_owned(),
        );
    };
    // `None` only for a timeout no clock reaches: the wait then has no deadline.
    let deadline = Instant::now().checked_add(wait.timeout);
    let mut current = first;
    let mut last = "not read".to_owned();
    let mut failures = 0;
    loop {
        match &current {
            Ok(status) => {
                failures = 0;
                last = state_text(&status.state);
                if let Some(theirs) = &status.document_etag
                    && !same_etag(theirs, ours)
                {
                    return WaitOutcome::Stopped(format!(
                        "TeReGen's document changed after this upload (etag {} now, {} \
                         uploaded); its mirror state no longer describes this upload",
                        etag_text(Some(theirs)),
                        etag_text(Some(ours))
                    ));
                }
                match status.state {
                    MirrorState::Published if status.document_etag.is_some() => {
                        return WaitOutcome::Published;
                    }
                    MirrorState::Published => {
                        return WaitOutcome::Stopped(
                            "TeReGen reports the mirror published but names no document ETag, \
                             so it cannot be tied to this upload"
                                .to_owned(),
                        );
                    }
                    MirrorState::Failed => return WaitOutcome::Stopped(failed_line(status)),
                    MirrorState::Disabled => {
                        return WaitOutcome::Stopped(
                            "the SVN mirror is disabled on this TeReGen; nothing will be published"
                                .to_owned(),
                        );
                    }
                    MirrorState::Pending | MirrorState::Unknown(_) => {}
                }
            }
            Err(TeregenV2Error::Generating | TeregenV2Error::Busy) => {
                "not available yet (TeReGen busy)".clone_into(&mut last);
            }
            Err(TeregenV2Error::NotFound) => {
                return WaitOutcome::Stopped(
                    "mirror state unavailable: TeReGen answered 404 (no report on disk, or a \
                     TeReGen without the mirror endpoint)"
                        .to_owned(),
                );
            }
            Err(e) => {
                let why = format!(
                    "mirror state unavailable: {}",
                    one_line(&e.to_string(), Some(TEXT_LIMIT))
                );
                failures += 1;
                if failures > READ_FAILURES_TOLERATED {
                    return WaitOutcome::Stopped(why);
                }
                last = why;
            }
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return WaitOutcome::Stopped(format!(
                "timed out after {}s waiting for the SVN mirror (last state: {last})",
                wait.timeout.as_secs()
            ));
        }
        let pause = deadline.map_or(wait.interval, |d| {
            wait.interval
                .min(d.saturating_duration_since(Instant::now()))
        });
        tokio::select! {
            biased;
            () = cancel.cancelled() => return WaitOutcome::Cancelled(last),
            () = tokio::time::sleep(pause) => {}
        }
        current = read().await;
    }
}

fn ours_published(status: &MirrorStatus, ours: Option<&str>) -> bool {
    match (status.document_etag.as_deref(), ours) {
        (Some(theirs), Some(ours)) => same_etag(theirs, ours),
        _ => false,
    }
}

fn failed_line(status: &MirrorStatus) -> String {
    let failure = status.last_failure.as_ref();
    let job = failure
        .and_then(|f| f.job)
        .or_else(|| status.job.as_ref().and_then(|j| j.id));
    let error = failure
        .and_then(|f| f.error.as_deref())
        .or_else(|| status.job.as_ref().and_then(|j| j.result.as_deref()))
        .map(|e| one_line(e, Some(TEXT_LIMIT)));
    let detail = match (job, error) {
        (Some(job), Some(error)) => format!(" (job {job}: {error})"),
        (Some(job), None) => format!(" (job {job})"),
        (None, Some(error)) => format!(" ({error})"),
        (None, None) => String::new(),
    };
    format!(
        "warning: SVN mirror commit failed{detail}; TeReGen re-queues failed mirror commits \
         itself, a few times, so it may still be retried by the server"
    )
}

fn job_of(status: &MirrorStatus) -> String {
    status
        .job
        .as_ref()
        .and_then(|j| j.id)
        .map(|id| format!(" (job {id})"))
        .unwrap_or_default()
}

/// The wire spelling, or an unrecognised state as received, on one line.
fn state_text(state: &MirrorState) -> String {
    match state {
        MirrorState::Unknown(Some(raw)) => one_line(raw, Some(80)),
        known => known.as_str().to_owned(),
    }
}

fn etag_text(etag: Option<&str>) -> String {
    etag.map_or_else(|| "<none>".to_owned(), |e| one_line(e, Some(80)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending() -> MirrorRead {
        MirrorStatus::from_json(&serde_json::json!({"state": "pending", "document_etag": "e"}))
            .ok_or(TeregenV2Error::NotFound)
    }

    fn read(body: serde_json::Value) -> MirrorRead {
        MirrorStatus::from_json(&body).ok_or(TeregenV2Error::NotFound)
    }

    /// Server text forging a screen clear and a second line.
    fn forged() -> TeregenV2Error {
        TeregenV2Error::Transport("boom\n\u{1b}[2Jforged".to_owned())
    }

    fn wait() -> PublishWait {
        PublishWait {
            timeout: Duration::from_secs(900),
            interval: POLL_INTERVAL,
        }
    }

    /// Waits on `reads`, in order, then on `pending` reads; `first` is read
    /// before the wait. Returns the outcome and how many reads it made.
    async fn wait_on(
        first: MirrorRead,
        reads: Vec<MirrorRead>,
        ours: Option<&str>,
    ) -> (WaitOutcome, usize) {
        let mut reads = std::collections::VecDeque::from(reads);
        let mut count = 0;
        let outcome = wait_published(
            || {
                count += 1;
                std::future::ready(reads.pop_front().unwrap_or_else(pending))
            },
            first,
            ours,
            wait(),
            &CancellationToken::new(),
        )
        .await;
        (outcome, count)
    }

    fn assert_one_clean_line(text: &str) {
        assert!(!text.contains(['\n', '\u{1b}']), "{text:?}");
    }

    /// Mutation caught: the error printed without `one_line`.
    #[test]
    fn a_failed_single_read_is_one_line() {
        let lines = report_lines(&Err(forged()), Some("e"));
        assert_eq!(
            lines,
            [
                "SVN mirror: mirror state unavailable (read failed: teregen v2 request failed: \
              boom forged)"
            ]
        );
    }

    /// Mutation caught: the error printed without `one_line`.
    #[tokio::test(start_paused = true)]
    async fn a_failed_read_stopping_the_wait_is_one_line() {
        let (outcome, _) = wait_on(
            Err(forged()),
            vec![Err(forged()), Err(forged()), Err(forged())],
            Some("e"),
        )
        .await;
        let WaitOutcome::Stopped(why) = outcome else {
            panic!("{outcome:?}");
        };
        assert_one_clean_line(&why);
        assert_eq!(
            why,
            "mirror state unavailable: teregen v2 request failed: boom forged"
        );
    }

    /// Mutation caught: `etag_text` without `one_line`.
    #[test]
    fn a_served_etag_is_one_line() {
        let lines = report_lines(
            &read(serde_json::json!({"state": "published", "document_etag": "x\n\u{1b}[2Jy"})),
            Some("fresh"),
        );
        assert_eq!(
            lines,
            ["SVN mirror: published, but for another document than this upload (etag x y)"]
        );
    }

    /// Three failed reads in a row are read past, and a good read starts the
    /// count again. Mutations caught: a lower bound, or no reset (the sixth
    /// failure would stop the wait).
    #[tokio::test(start_paused = true)]
    async fn three_failed_reads_in_a_row_are_tolerated() {
        let published = || read(serde_json::json!({"state": "published", "document_etag": "e"}));
        let (outcome, count) = wait_on(
            Err(forged()),
            vec![
                Err(forged()),
                Err(forged()),
                pending(),
                Err(forged()),
                Err(forged()),
                Err(forged()),
                published(),
            ],
            Some("e"),
        )
        .await;
        assert_eq!(outcome, WaitOutcome::Published);
        assert_eq!(count, 7);
    }

    /// Mutation caught: a higher bound (the wait would read on to `published`).
    #[tokio::test(start_paused = true)]
    async fn a_fourth_failed_read_in_a_row_stops_the_wait() {
        let published = read(serde_json::json!({"state": "published", "document_etag": "e"}));
        let (outcome, count) = wait_on(
            Err(forged()),
            vec![Err(forged()), Err(forged()), Err(forged()), published],
            Some("e"),
        )
        .await;
        let WaitOutcome::Stopped(why) = outcome else {
            panic!("{outcome:?}");
        };
        assert!(why.starts_with("mirror state unavailable: "), "{why}");
        assert_eq!(count, 3);
    }

    /// A 503 between failed reads does not count. Mutation caught: counting
    /// it (the second busy would be a fourth failure and stop the wait).
    #[tokio::test(start_paused = true)]
    async fn a_busy_read_is_not_counted_as_a_failure() {
        let published = read(serde_json::json!({"state": "published", "document_etag": "e"}));
        let (outcome, count) = wait_on(
            Err(forged()),
            vec![
                Err(TeregenV2Error::Busy),
                Err(forged()),
                Err(TeregenV2Error::Busy),
                Err(forged()),
                Err(TeregenV2Error::Busy),
                published,
            ],
            Some("e"),
        )
        .await;
        assert_eq!(outcome, WaitOutcome::Published);
        assert_eq!(count, 6);
    }

    /// A 503 does not reset the count either. Mutation caught: resetting it
    /// (the wait would read on to `published`).
    #[tokio::test(start_paused = true)]
    async fn a_busy_read_does_not_reset_the_failure_count() {
        let published = read(serde_json::json!({"state": "published", "document_etag": "e"}));
        let (outcome, count) = wait_on(
            Err(forged()),
            vec![
                Err(forged()),
                Err(TeregenV2Error::Busy),
                Err(forged()),
                Err(forged()),
                published,
            ],
            Some("e"),
        )
        .await;
        let WaitOutcome::Stopped(why) = outcome else {
            panic!("{outcome:?}");
        };
        assert!(why.starts_with("mirror state unavailable: "), "{why}");
        assert_eq!(count, 4);
    }

    /// A 404 is no transient failure. Mutation caught: counting it as one.
    #[tokio::test(start_paused = true)]
    async fn a_missing_endpoint_stops_the_wait_at_once() {
        let published = read(serde_json::json!({"state": "published", "document_etag": "e"}));
        let (outcome, count) =
            wait_on(Err(TeregenV2Error::NotFound), vec![published], Some("e")).await;
        let WaitOutcome::Stopped(why) = outcome else {
            panic!("{outcome:?}");
        };
        assert!(why.contains("TeReGen answered 404"), "{why}");
        assert_eq!(count, 0);
    }

    /// An unrecognised state is named, one line; only `unknown` or no state
    /// at all mean nothing was recorded. Mutation caught: every unknown state
    /// printed as "no recent mirror commit".
    #[test]
    fn an_unrecognised_state_is_named() {
        let line = |body| report_lines(&read(body), Some("e")).remove(0);
        assert_eq!(
            line(serde_json::json!({"state": "retrying", "document_etag": "e"})),
            "SVN mirror: state retrying (not known to this mtui)"
        );
        assert_eq!(
            line(serde_json::json!({"state": "re\u{1b}[2Jtry\ning"})),
            "SVN mirror: state retry ing (not known to this mtui)"
        );
        for nothing in [
            serde_json::json!({"state": "unknown"}),
            serde_json::json!({"document_etag": "e"}),
        ] {
            assert_eq!(
                line(nothing),
                "SVN mirror: state unknown (no recent mirror commit of this document recorded)"
            );
        }
    }

    /// Mutation caught: the wait's last state given as the wire spelling
    /// `unknown` instead of the state served.
    #[tokio::test(start_paused = true)]
    async fn a_wait_on_an_unrecognised_state_names_it() {
        let retrying = || read(serde_json::json!({"state": "retrying", "document_etag": "e"}));
        let (outcome, _) =
            wait_on(retrying(), (0..90).map(|_| retrying()).collect(), Some("e")).await;
        let WaitOutcome::Stopped(why) = outcome else {
            panic!("{outcome:?}");
        };
        assert!(why.ends_with("(last state: retrying)"), "{why}");
    }

    /// Mutation caught: `Disabled` treated as pending (the wait would time out).
    #[tokio::test(start_paused = true)]
    async fn a_disabled_mirror_stops_the_wait() {
        let (outcome, count) = wait_on(
            read(serde_json::json!({"state": "disabled"})),
            vec![],
            Some("e"),
        )
        .await;
        assert_eq!(
            outcome,
            WaitOutcome::Stopped(
                "the SVN mirror is disabled on this TeReGen; nothing will be published".to_owned()
            )
        );
        assert_eq!(count, 0);
    }

    /// Mutation caught: a `published` naming no document taken as this
    /// upload's.
    #[tokio::test(start_paused = true)]
    async fn published_without_a_document_etag_is_not_ours() {
        let (outcome, _) = wait_on(
            read(serde_json::json!({"state": "published"})),
            vec![],
            Some("e"),
        )
        .await;
        let WaitOutcome::Stopped(why) = outcome else {
            panic!("{outcome:?}");
        };
        assert!(why.contains("names no document ETag"), "{why}");
    }

    /// Mutation caught: a missing upload ETag read as `""`, which would stop on
    /// a "document changed" instead.
    #[tokio::test(start_paused = true)]
    async fn an_upload_without_an_etag_cannot_be_waited_on() {
        let first = read(serde_json::json!({"state": "published", "document_etag": "e"}));
        let (outcome, count) = wait_on(first, vec![], None).await;
        assert_eq!(
            outcome,
            WaitOutcome::Stopped(
                "TeReGen returned no ETag for this upload, so no mirror state can be tied to it"
                    .to_owned()
            )
        );
        assert_eq!(count, 0);
    }

    /// Without an upload ETag no `published` state is ours. Mutation caught:
    /// `ours_published` true when either ETag is missing.
    #[test]
    fn a_published_state_is_not_ours_without_an_upload_etag() {
        for (served, etag) in [(None, "<none>"), (Some("e"), "e")] {
            let lines = report_lines(
                &read(serde_json::json!({"state": "published", "document_etag": served})),
                None,
            );
            assert_eq!(
                lines,
                [format!(
                    "SVN mirror: published, but for another document than this upload \
                     (etag {etag})"
                )]
            );
        }
    }

    /// A `published` naming no document is not this upload's. Mutation
    /// caught: `ours_published` true when only the served ETag is missing.
    #[test]
    fn a_published_state_without_a_served_etag_is_not_ours() {
        let lines = report_lines(&read(serde_json::json!({"state": "published"})), Some("e"));
        assert_eq!(
            lines,
            ["SVN mirror: published, but for another document than this upload (etag <none>)"]
        );
    }

    /// Mutation caught: a wait that never checks its deadline, which would
    /// hang here (the test runs on paused time, so a 900 s wait is instant).
    #[tokio::test(start_paused = true)]
    async fn a_pending_mirror_times_out() {
        let start = Instant::now();
        let mut reads = 0;
        let outcome = wait_published(
            || {
                reads += 1;
                std::future::ready(pending())
            },
            pending(),
            Some("\"e\""),
            PublishWait {
                timeout: Duration::from_secs(900),
                interval: POLL_INTERVAL,
            },
            &CancellationToken::new(),
        )
        .await;

        let WaitOutcome::Stopped(why) = outcome else {
            panic!("{outcome:?}");
        };
        assert!(why.contains("timed out after 900s"), "{why}");
        assert!(why.contains("last state: pending"), "{why}");
        assert_eq!(start.elapsed(), Duration::from_secs(900));
        assert_eq!(reads, 90);
    }

    /// A timeout too large for an `Instant` waits without a deadline instead
    /// of panicking. Mutation caught: `Instant::now() + timeout`.
    #[tokio::test(start_paused = true)]
    async fn an_unrepresentable_timeout_does_not_panic() {
        let published = MirrorStatus::from_json(
            &serde_json::json!({"state": "published", "document_etag": "e"}),
        )
        .ok_or(TeregenV2Error::NotFound);
        let mut next = Some(published);
        let outcome = wait_published(
            || std::future::ready(next.take().unwrap_or_else(pending)),
            pending(),
            Some("\"e\""),
            PublishWait {
                timeout: Duration::from_secs(u64::MAX),
                interval: POLL_INTERVAL,
            },
            &CancellationToken::new(),
        )
        .await;

        assert_eq!(outcome, WaitOutcome::Published);
    }
}
