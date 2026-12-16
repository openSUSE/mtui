//! Instance-marked job ids and session handles, and the answer for one this
//! process cannot resolve.
//!
//! A job id is `<stem>-<n>.<instance>` and a handle `mtui_s_<instance>.<secret>`,
//! so an id or handle of another instance is told apart from this one's: it can
//! never name a job of this process, and its refusal names that instance and
//! says the outcome is unknown here, rather than "no such job".

use mtui_core::Instance;
use mtui_types::sanitize::{QUOTE_LIMIT, one_line};

/// The remedy for an outcome this process cannot see.
const CHECK_HOSTS: &str =
    "its outcome is unknown here, so check the hosts (list_locks, list_history)";

/// The job id for the `n`th job `stem` of `instance`.
pub(crate) fn job_id(stem: &str, n: u64, instance: &Instance) -> String {
    format!("{stem}-{n}.{}", instance.id())
}

/// The instance id a job id or handle body ends in, if it ends in one.
fn instance_of(value: &str) -> Option<&str> {
    value
        .rsplit_once('.')
        .map(|(_, tail)| tail)
        .filter(|tail| Instance::is_id(tail))
}

/// `this is <id>, started <time>`.
fn this(instance: &Instance) -> String {
    format!(
        "this is {}, started {}",
        instance.id(),
        instance.started_utc()
    )
}

/// The refusal for `id`, which is not in this session's job table.
///
/// `evicted`: the session dropped `id` to stay within `max_completed_jobs`.
pub(crate) fn unknown_job(
    id: &str,
    instance: &Instance,
    evicted: bool,
    max_completed_jobs: usize,
) -> String {
    let other = instance_of(id);
    let id = one_line(id, Some(QUOTE_LIMIT));
    match other {
        Some(other) if other != instance.id() => format!(
            "job {id} belonged to another mtui-mcp instance {other} ({}); {CHECK_HOSTS}",
            this(instance)
        ),
        Some(_) if evicted => format!(
            "no such job: {id} (evicted: only the {max_completed_jobs} most recently finished \
             jobs are kept, see max_completed_jobs)"
        ),
        Some(_) => format!("no such job: {id}"),
        None => format!(
            "no such job: {id} (every job id of this mtui-mcp instance ends in `.{}`; {}; \
             if the id is from an earlier process, {CHECK_HOSTS})",
            instance.id(),
            this(instance)
        ),
    }
}

/// The prefix of every session handle.
pub(crate) const HANDLE_PREFIX: &str = "mtui_s_";

/// A handle for `instance` around the URL-safe `secret`.
pub(crate) fn handle(instance: &Instance, secret: &str) -> String {
    format!("{HANDLE_PREFIX}{}.{secret}", instance.id())
}

/// The refusal for a presented handle that resolves to no live session.
pub(crate) fn unknown_handle(presented: &str, instance: &Instance) -> String {
    let other = presented
        .strip_prefix(HANDLE_PREFIX)
        .and_then(|body| body.split_once('.'))
        .map(|(head, _)| head)
        .filter(|head| Instance::is_id(head) && *head != instance.id());
    match other {
        Some(other) => format!(
            "session handle belonged to another mtui-mcp instance {other} ({}), so its \
             templates, hosts and jobs are not reachable here; for any job it ran, \
             {CHECK_HOSTS}; call `session_open` for a new one and pass its handle as `session`",
            this(instance)
        ),
        None => "unknown or expired session: call `session_open` for a new one and pass its \
                 handle as `session`"
            .to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use mtui_core::register_all;

    use super::*;
    use crate::session::{JobState, McpSession};
    use crate::testkit::{Probe, registry_with, test_config};

    const WAIT: Duration = Duration::from_secs(30);

    /// Two process lifetimes, each starting its counter at 1.
    fn two_lifetimes() -> (Arc<McpSession>, Arc<McpSession>) {
        let old = Instance::mint();
        let mut new = Instance::mint();
        while new.id() == old.id() {
            new = Instance::mint();
        }
        (
            McpSession::with_instance(test_config(), old),
            McpSession::with_instance(test_config(), new),
        )
    }

    fn foreign_text(id: &str, owner: &McpSession, current: &McpSession) -> String {
        format!(
            "job {id} belonged to another mtui-mcp instance {} (this is {}, started {}); \
             its outcome is unknown here, so check the hosts (list_locks, list_history)",
            owner.instance().id(),
            current.instance().id(),
            current.instance().started_utc()
        )
    }

    /// Kills: minting without the instance suffix (both lifetimes then mint
    /// `endless-1`, and the new one answers the old id with its own job).
    #[tokio::test]
    async fn two_lifetimes_never_mint_colliding_ids() {
        let (old, new) = two_lifetimes();
        let registry = registry_with(Probe::forever("endless"));
        let mut old_ids = Vec::new();
        let mut new_ids = Vec::new();
        for _ in 0..3 {
            old_ids.push(
                old.start_job(Arc::clone(&registry), "endless", Vec::new())
                    .unwrap(),
            );
            new_ids.push(
                new.start_job(Arc::clone(&registry), "endless", Vec::new())
                    .unwrap(),
            );
        }
        for id in &old_ids {
            assert!(!new_ids.contains(id), "{id} minted by both: {new_ids:?}");
        }
        let err = new
            .job_status_wait(&old_ids[0], Duration::ZERO)
            .await
            .expect_err("the old id names no job of the new lifetime");
        assert_eq!(err.stderr, foreign_text(&old_ids[0], &old, &new));
    }

    /// `job_status`, `job_result` and `job_cancel` of a previous instance's id
    /// answer with the previous-instance text, never the current instance's
    /// same-numbered job, which keeps running.
    ///
    /// Kills: the foreign arm of [`unknown_job`] folded into `no such job`.
    #[tokio::test]
    async fn a_previous_instance_id_is_named_as_such_by_every_job_tool() {
        let (old, new) = two_lifetimes();
        let registry = registry_with(Probe::forever("endless"));
        let old_id = old
            .start_job(Arc::clone(&registry), "endless", Vec::new())
            .unwrap();
        let new_id = new.start_job(registry, "endless", Vec::new()).unwrap();
        let expected = foreign_text(&old_id, &old, &new);

        let status = new.job_status_wait(&old_id, Duration::ZERO).await;
        assert_eq!(status.expect_err("status").stderr, expected);
        let result = new.job_result_wait(&old_id, Duration::ZERO).await;
        assert_eq!(result.expect_err("result").stderr, expected);
        let cancel = new.job_cancel(&old_id).await;
        assert_eq!(cancel.expect_err("cancel").stderr, expected);

        let mine = new.job_status_wait(&new_id, Duration::ZERO).await.unwrap();
        assert_eq!(
            mine.state,
            JobState::Running,
            "the cancel touched no job here"
        );
    }

    /// Kills: not recording the id at eviction (it then reads as plain `no
    /// such job`), and inferring eviction from the job number alone (`probe-1`,
    /// never minted but numbered within the count, would read as evicted).
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn an_evicted_id_says_evicted_and_an_unminted_one_does_not() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let mut config = test_config();
        config.mcp_max_completed_jobs = 1;
        let session = McpSession::with_instance(config, Instance::mint());
        let registry = Arc::new(register_all());
        let first = session
            .start_job(Arc::clone(&registry), "whoami", Vec::new())
            .unwrap();
        session.job_status_wait(&first, WAIT).await.unwrap();
        let second = session.start_job(registry, "whoami", Vec::new()).unwrap();
        session.job_status_wait(&second, WAIT).await.unwrap();

        let err = session.job_status_wait(&first, Duration::ZERO).await;
        assert_eq!(
            err.expect_err("evicted").stderr,
            format!(
                "no such job: {first} (evicted: only the 1 most recently finished jobs are \
                 kept, see max_completed_jobs)"
            )
        );
        let unminted = job_id("whoami", 3, session.instance());
        let err = session.job_status_wait(&unminted, Duration::ZERO).await;
        assert_eq!(
            err.expect_err("unminted").stderr,
            format!("no such job: {unminted}")
        );
        // Numbered within this session's count, but never minted here.
        let foreign = job_id("probe", 1, session.instance());
        let err = session.job_status_wait(&foreign, Duration::ZERO).await;
        assert_eq!(
            err.expect_err("never minted").stderr,
            format!("no such job: {foreign}")
        );
    }

    /// Only the newest `max_completed_jobs` evicted ids are remembered; an older
    /// one degrades to plain `no such job`.
    ///
    /// Kills: an unbounded evicted-id record (the oldest still reads as
    /// evicted).
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn the_evicted_record_keeps_only_the_newest_ids() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let mut config = test_config();
        config.mcp_max_completed_jobs = 1;
        let session = McpSession::with_instance(config, Instance::mint());
        let registry = Arc::new(register_all());
        let mut ids = Vec::new();
        for _ in 0..3 {
            let id = session
                .start_job(Arc::clone(&registry), "whoami", Vec::new())
                .unwrap();
            session.job_status_wait(&id, WAIT).await.unwrap();
            ids.push(id);
        }
        let err = session.job_status_wait(&ids[0], Duration::ZERO).await;
        assert_eq!(
            err.expect_err("forgotten").stderr,
            format!("no such job: {}", ids[0])
        );
        let err = session.job_status_wait(&ids[1], Duration::ZERO).await;
        assert!(
            err.expect_err("remembered")
                .stderr
                .starts_with(&format!("no such job: {} (evicted: ", ids[1])),
        );
    }

    #[tokio::test]
    async fn an_unknown_job_id_is_echoed_clean_and_bounded() {
        let session = McpSession::with_instance(test_config(), Instance::mint());
        let err = session
            .job_status_wait(&crate::testkit::hostile_text(), Duration::ZERO)
            .await
            .expect_err("unknown");
        assert!(
            err.stderr.starts_with("no such job: ab FORGED y"),
            "{}",
            err.stderr
        );
        crate::testkit::assert_cleaned_and_bounded(&err.stderr);
    }

    /// An id with no instance at all (an older release's shape) is still `no
    /// such job`, with the hint.
    ///
    /// Kills: treating a missing instance as this instance's (bare `no such
    /// job` without the hint).
    #[tokio::test]
    async fn an_unmarked_id_points_at_the_instance_suffix() {
        let session = McpSession::with_instance(test_config(), Instance::mint());
        let err = session
            .job_status_wait("update-1", Duration::ZERO)
            .await
            .expect_err("unknown");
        let instance = session.instance();
        assert_eq!(
            err.stderr,
            format!(
                "no such job: update-1 (every job id of this mtui-mcp instance ends in `.{}`; \
                 this is {}, started {}; if the id is from an earlier process, its outcome is \
                 unknown here, so check the hosts (list_locks, list_history))",
                instance.id(),
                instance.id(),
                instance.started_utc()
            )
        );
    }

    #[test]
    fn job_ids_and_handles_carry_the_instance() {
        let instance = Instance::mint();
        let id = job_id("update", 3, &instance);
        assert_eq!(id, format!("update-3.{}", instance.id()));
        assert_eq!(instance_of(&id), Some(instance.id()));
        let h = handle(&instance, "c2VjcmV0_-x");
        assert_eq!(h, format!("mtui_s_{}.c2VjcmV0_-x", instance.id()));
    }

    /// An RRID token's dots stay out of the instance: only the last `.`-field
    /// is read, and it must have the instance shape.
    #[test]
    fn a_dotted_rrid_token_is_not_an_instance() {
        assert_eq!(instance_of("update-SUSE_SLFO_1.1_99-3"), None);
        let instance = Instance::mint();
        let id = job_id("update-SUSE_SLFO_1.1_99", 3, &instance);
        assert_eq!(instance_of(&id), Some(instance.id()));
    }
}
