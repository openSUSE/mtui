//! TeReGen's SVN mirror state for one report (`GET /reports/{id}/mirror`).
//!
//! Parsed leniently: unknown keys are ignored, an unrecognised `state` reads as
//! [`MirrorState::Unknown`] carrying it, and a field of the wrong type reads as
//! absent.
//! Server text (`job.result`, `last_failure.error`) is kept as received; the
//! caller bounds it to one line before display.

use serde_json::Value;

/// The mirror's verdict for a report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MirrorState {
    /// No SVN is configured on the server.
    Disabled,
    /// A commit is queued or running, an automatic retry included.
    Pending,
    /// The newest commit used up its attempts.
    Failed,
    /// The last success is newer than the report, and nothing newer is queued
    /// or failed.
    Published,
    /// `None`: the server reported `unknown` (no recent success, or the
    /// report was rewritten since) or no state at all. `Some`: a state this
    /// mtui does not know, as received.
    Unknown(Option<String>),
}

impl MirrorState {
    /// The wire spelling, `unknown` for an unrecognised state.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Pending => "pending",
            Self::Failed => "failed",
            Self::Published => "published",
            Self::Unknown(_) => "unknown",
        }
    }

    fn parse(text: Option<&str>) -> Self {
        match text {
            Some("disabled") => Self::Disabled,
            Some("pending") => Self::Pending,
            Some("failed") => Self::Failed,
            Some("published") => Self::Published,
            None | Some("unknown") => Self::Unknown(None),
            Some(other) => Self::Unknown(Some(other.to_owned())),
        }
    }
}

/// The report's current mirror job.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MirrorJob {
    /// The job id.
    pub id: Option<i64>,
    /// The job's own state.
    pub state: Option<String>,
    /// When the job was created.
    pub created: Option<String>,
    /// When the job finished.
    pub finished: Option<String>,
    /// How many times it was retried.
    pub retries: Option<i64>,
    /// Attempts left.
    pub attempts: Option<i64>,
    /// The job's result, a non-string one as compact JSON.
    pub result: Option<String>,
}

/// The newest failed mirror commit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MirrorFailure {
    /// The failed job's id.
    pub job: Option<i64>,
    /// The server's one-line error.
    pub error: Option<String>,
    /// When the job finished.
    pub finished: Option<String>,
}

/// The newest successful mirror commit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MirrorSuccess {
    /// The job id.
    pub job: Option<i64>,
    /// When it finished.
    pub finished: Option<String>,
}

/// A report's SVN mirror state as TeReGen reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorStatus {
    /// The verdict.
    pub state: MirrorState,
    /// The ETag of the document the state describes, as `If-Match` takes it.
    pub document_etag: Option<String>,
    /// The current job.
    pub job: Option<MirrorJob>,
    /// The newest failure.
    pub last_failure: Option<MirrorFailure>,
    /// The newest success.
    pub last_success: Option<MirrorSuccess>,
    /// The server's mirror queue as a whole is degraded.
    pub queue_degraded: bool,
}

impl MirrorStatus {
    /// Parses a `200` body; `None` when it is not a JSON object.
    #[must_use]
    pub fn from_json(body: &Value) -> Option<Self> {
        let body = body.as_object()?;
        let object = |key: &str| body.get(key).and_then(Value::as_object);
        Some(Self {
            state: MirrorState::parse(body.get("state").and_then(Value::as_str)),
            document_etag: text(body.get("document_etag")),
            job: object("job").map(|j| MirrorJob {
                id: j.get("id").and_then(Value::as_i64),
                state: text(j.get("state")),
                created: text(j.get("created")),
                finished: text(j.get("finished")),
                retries: j.get("retries").and_then(Value::as_i64),
                attempts: j.get("attempts").and_then(Value::as_i64),
                result: match j.get("result") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(s)) => Some(s.clone()),
                    Some(other) => Some(other.to_string()),
                },
            }),
            last_failure: object("last_failure").map(|f| MirrorFailure {
                job: f.get("job").and_then(Value::as_i64),
                error: text(f.get("error")),
                finished: text(f.get("finished")),
            }),
            last_success: object("last_success").map(|s| MirrorSuccess {
                job: s.get("job").and_then(Value::as_i64),
                finished: text(s.get("finished")),
            }),
            queue_degraded: object("queue")
                .and_then(|q| q.get("degraded"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
        })
    }
}

/// Whether two ETags name the same document, ignoring the quotes and weak
/// prefix one spelling may carry and the other not.
#[must_use]
pub fn same_etag(a: &str, b: &str) -> bool {
    let bare = |e: &str| {
        e.trim()
            .trim_start_matches("W/")
            .trim_matches('"')
            .to_owned()
    };
    bare(a) == bare(b)
}

fn text(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_full_body_parses() {
        let s = MirrorStatus::from_json(&json!({
            "id": "SUSE:SLFO:1.2:11456",
            "state": "failed",
            "document_etag": "abc",
            "job": {"id": 7, "state": "failed", "created": "c", "finished": "f",
                    "retries": 2, "attempts": 0, "result": {"x": 1}},
            "last_failure": {"job": 7, "error": "svn: E1", "finished": "f"},
            "last_success": {"job": 3, "finished": "s"},
            "queue": {"degraded": true},
            "extra": 1,
        }))
        .unwrap();
        assert_eq!(s.state, MirrorState::Failed);
        assert_eq!(s.document_etag.as_deref(), Some("abc"));
        let job = s.job.unwrap();
        assert_eq!(
            (job.id, job.retries, job.attempts),
            (Some(7), Some(2), Some(0))
        );
        assert_eq!(job.result.as_deref(), Some(r#"{"x":1}"#));
        assert_eq!(s.last_failure.unwrap().error.as_deref(), Some("svn: E1"));
        assert_eq!(s.last_success.unwrap().job, Some(3));
        assert!(s.queue_degraded);
    }

    /// Mutation caught: an unknown state, or a field of the wrong type, failing
    /// the parse instead of degrading.
    #[test]
    fn drift_degrades_instead_of_failing() {
        let s = MirrorStatus::from_json(&json!({
            "state": "mirroring", "document_etag": 5, "job": "x", "queue": [],
        }))
        .unwrap();
        assert_eq!(s.state, MirrorState::Unknown(Some("mirroring".to_owned())));
        assert_eq!(s.document_etag, None);
        assert_eq!(s.job, None);
        assert!(!s.queue_degraded);
        let absent = MirrorStatus::from_json(&json!({})).unwrap();
        assert_eq!(absent.state, MirrorState::Unknown(None));
        assert_eq!(MirrorStatus::from_json(&json!([1])), None);
    }

    #[test]
    fn etags_compare_without_quotes() {
        assert!(same_etag("\"abc\"", "abc"));
        assert!(same_etag("W/\"abc\"", "abc"));
        assert!(!same_etag("\"abc\"", "abx"));
    }

    #[test]
    fn the_live_sample_parses() {
        let s = MirrorStatus::from_json(&json!({
            "document_etag": "355063", "id": "SUSE:SLFO:1.2:11456", "job": null,
            "last_failure": null, "last_success": null, "queue": {"degraded": false},
            "state": "unknown"
        }))
        .unwrap();
        assert_eq!(s.state, MirrorState::Unknown(None));
        assert_eq!((s.job, s.last_failure, s.last_success), (None, None, None));
    }
}
