//! The error family for the native OBS/IBS backend.
//!
//! One [`ObsError`] enum covers every failure in the backend — transport,
//! timeout, config/credential, XML parse and workflow-precondition — so the
//! `OSC` facade can match it exhaustively with a single `Err(_)` arm and fold
//! it into a logged `false`, as it does for [`crate::error::GiteaError`].
//! `#[non_exhaustive]` keeps further additions additive.

use mtui_types::sanitize::one_line;
use thiserror::Error;

use crate::error::HttpError;
use crate::sshsig::SshSigError;
use crate::teregen::verdict::VerdictRefusal;

/// The OBS backend error family.
///
/// The `OSC(config, rrid)` facade converts *every* member of this family into a
/// logged `false`, so its bare callers never see a panic — one enum keeps that
/// catch a single `Err(_)` arm.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ObsError {
    /// An OBS API call returned a non-2xx HTTP response.
    ///
    /// `OBS API returned {status} for {url}`, with a `": {summary}"` suffix only
    /// when the `<status><summary>` error envelope carried one. The fields stay
    /// inspectable so callers can branch on them.
    #[error("OBS API returned {status} for {url}{}", summary_suffix(summary))]
    Api {
        /// The HTTP status code of the failing response.
        status: u16,
        /// The request URL that produced the error.
        url: String,
        /// The `<status><summary>` text as one printable line, cut at
        /// [`MESSAGE_LIMIT`](mtui_types::sanitize::MESSAGE_LIMIT) characters,
        /// or empty when absent/unparseable.
        summary: String,
    },

    /// A native OBS operation exceeded its coarse between-calls time budget.
    ///
    /// An operation makes a few calls and the deadline is checked *before* each
    /// (there is no safe in-process mid-call hard kill), so the payload names
    /// the URL the budget was exhausted before.
    #[error("{0}")]
    Timeout(String),

    /// A configuration/credential fault from `[obs] sshkey`, the oscrc or the
    /// SSH-signature signer.
    ///
    /// A fail-closed, secret-safe message naming the failing oscrc
    /// file/section. [`crate::obs::oscrc`] never interpolates a parser error's
    /// own text here, so a malformed oscrc's offending source line — possibly a
    /// password — is never leaked.
    #[error("{0}")]
    Config(String),

    /// No OBS credentials are configured for the API: an unset `[obs]` key, and
    /// no oscrc file, section, `user` or `sshkey` to supply it. Distinct from
    /// [`Config`](ObsError::Config), a configured but unusable setup.
    #[error("{0}")]
    NoCredentials(String),

    /// A malformed OBS XML payload, or a payload refused by the DTD/XXE guard.
    ///
    /// A reader failure and the pre-parse `<!DOCTYPE`/`<!ENTITY` refusal share
    /// this variant, so one `Err(_)` arm folds either into a logged `false`. The
    /// DTD-refusal message contains `"DTD"`.
    #[error("{0}")]
    Parse(String),

    /// A QAM operation refused a workflow precondition: an empty comment, an
    /// ambiguous auto-inferred group, a request not open for review, a
    /// missing/wrong-`SUMMARY` testreport, the previous-decline guard, the
    /// group-approve refusal, or an assign onto an approved or held group.
    ///
    /// Distinct from [`Parse`](ObsError::Parse) (malformed XML) so the `OSC`
    /// facade can tell a workflow refusal apart from a transport/parse fault
    /// while still folding both into a logged `false`.
    #[error("{0}")]
    Op(String),

    /// A review accept/decline timed out and re-reading the request shows it
    /// was not applied, with no time left in the budget to send it again.
    #[error(
        "{what} was not applied: OBS did not answer within the write timeout \
         ({attempts} attempt(s)) and the review still reads {state:?}; it is safe to retry"
    )]
    WriteNotApplied {
        /// The change, e.g. `declining qamuser's review on request 1`.
        what: String,
        /// How many times it was sent.
        attempts: u32,
        /// The review state the last read-back saw.
        state: String,
    },

    /// A review accept/decline timed out and re-reading the request failed, so
    /// whether OBS applied it is unknown. Nothing was resent.
    #[error(
        "{what} timed out and whether OBS applied it is unknown ({reason}); \
         check the request before retrying"
    )]
    WriteUnknown {
        /// The change, e.g. `declining qamuser's review on request 1`.
        what: String,
        /// Why the read-back gave no answer.
        reason: String,
    },

    /// The session was cancelled before a write was sent.
    #[error("{0}")]
    Cancelled(String),

    /// A maintenance `reject` failed after it had appended its reason to the
    /// source project's `MAINT:RejectReason`, which a re-run appends again.
    #[error("{}", after_reject_reason(source, project, value))]
    AfterRejectReason {
        /// Why the decline failed.
        source: Box<ObsError>,
        /// The source project whose attribute holds the reason.
        project: String,
        /// The appended `<reqid>:<reason>`.
        value: String,
    },

    /// Appending the reject reason to the source project's
    /// `MAINT:RejectReason` timed out: OBS may still have appended it.
    #[error("{}", reject_reason_unknown(source, project, value))]
    RejectReasonUnknown {
        /// The timed-out write.
        source: Box<ObsError>,
        /// The source project whose attribute may hold the reason.
        project: String,
        /// The `<reqid>:<reason>` that may have been appended.
        value: String,
    },

    /// A multi-group `assign` failed after it had assigned some groups; those
    /// stay assigned.
    #[error("{}", assign_partial(taken, failed, pending, source))]
    AssignPartial {
        /// The groups assigned before the failure.
        taken: Vec<String>,
        /// The group whose assign failed.
        failed: String,
        /// The groups not tried after it.
        pending: Vec<String>,
        /// Why it failed.
        source: Box<ObsError>,
    },

    /// The report document's verdict does not allow the approve or reject.
    #[error(transparent)]
    Verdict(#[from] VerdictRefusal),

    /// A transport failure, a non-2xx surfaced by the shared HTTP layer, or a
    /// client-build failure (e.g. an unreadable CA bundle).
    #[error(transparent)]
    Http(#[from] HttpError),
}

impl From<SshSigError> for ObsError {
    /// Folds an [`SshSigError`] into [`ObsError::Config`], preserving its
    /// `Display` text verbatim — the native OBS backend's fail-closed
    /// messages ("no key matching fingerprint", "passphrase-protected", the
    /// agent's own error text) come from here unchanged.
    fn from(e: SshSigError) -> Self {
        Self::Config(e.to_string())
    }
}

impl ObsError {
    /// Whether the operation stopped on a cancel rather than failing.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        match self {
            Self::Cancelled(_) => true,
            Self::AfterRejectReason { source, .. } => source.is_cancelled(),
            // The groups already taken make it a failure, whatever stopped it.
            Self::AssignPartial { .. } => false,
            _ => false,
        }
    }

    /// A read timeout of a sent request: OBS may still apply it. A connect
    /// timeout never reached OBS, and an error status is OBS's own answer.
    #[must_use]
    pub fn is_read_timeout(&self) -> bool {
        match self {
            Self::Http(HttpError::Request(e)) => e.is_timeout() && !e.is_connect(),
            Self::AssignPartial { .. } => false,
            _ => false,
        }
    }
}

/// The decline's own error, then the reason a re-run would append again. A
/// not-applied decline is safe to retry only as a review change, so its
/// unqualified "safe to retry" is replaced.
fn after_reject_reason(source: &ObsError, project: &str, value: &str) -> String {
    let note = one_line(
        &format!(
            "the reject reason {value} was already added to {project}'s MAINT:RejectReason, \
             so running reject again would add it a second time"
        ),
        Some(500),
    );
    match source {
        ObsError::WriteNotApplied {
            what,
            attempts,
            state,
        } => format!(
            "{what} was not applied: OBS did not answer within the write timeout \
             ({attempts} attempt(s)) and the review still reads {state:?}; the review change \
             is safe to retry, but {note}"
        ),
        other => format!("{other}; {note}"),
    }
}

fn assign_partial(taken: &[String], failed: &str, pending: &[String], source: &ObsError) -> String {
    let taken = group_names(taken);
    let retry: Vec<&str> = std::iter::once(failed)
        .chain(pending.iter().map(String::as_str))
        .collect();
    // Cut, a name would be no group to assign.
    let retry = retry
        .iter()
        .map(|g| one_line(g, None))
        .collect::<Vec<_>>()
        .join(", ");
    let failed = group_names(&[failed]);
    format!(
        "assigned {taken} but assigning {failed} failed: {source}; {taken} stay assigned — \
         re-run assign for {retry} (assign --all-groups takes whatever is still open), or \
         unassign to hand them back"
    )
}

/// Group names as OBS served them, each one bounded line, joined by `, `.
pub(crate) fn group_names<S: AsRef<str>>(groups: &[S]) -> String {
    groups
        .iter()
        .map(|g| one_line(g.as_ref(), Some(60)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn reject_reason_unknown(source: &ObsError, project: &str, value: &str) -> String {
    let note = one_line(
        &format!(
            "the reject reason {value} may already be in {project}'s MAINT:RejectReason: \
             check it before running reject again"
        ),
        Some(500),
    );
    format!("{source}; {note}")
}

/// Render the `": {summary}"` suffix for [`ObsError::Api`], empty when the
/// summary is empty.
fn summary_suffix(summary: &str) -> String {
    if summary.is_empty() {
        String::new()
    } else {
        format!(": {summary}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mtui_types::sanitize::TRUNCATION_MARK;

    #[test]
    fn api_error_display_includes_summary_suffix() {
        let e = ObsError::Api {
            status: 404,
            url: "https://api.suse.de/request/9".to_owned(),
            summary: "Request 9 not found".to_owned(),
        };
        assert_eq!(
            e.to_string(),
            "OBS API returned 404 for https://api.suse.de/request/9: Request 9 not found"
        );
    }

    #[test]
    fn api_error_display_omits_suffix_when_summary_empty() {
        let e = ObsError::Api {
            status: 500,
            url: "https://api.suse.de/x".to_owned(),
            summary: String::new(),
        };
        assert_eq!(
            e.to_string(),
            "OBS API returned 500 for https://api.suse.de/x"
        );
    }

    #[test]
    fn timeout_display_is_verbatim_message() {
        let e = ObsError::Timeout(
            "OBS operation exceeded its between-calls time budget before \
             https://api.suse.de/request/1"
                .to_owned(),
        );
        assert_eq!(
            e.to_string(),
            "OBS operation exceeded its between-calls time budget before \
             https://api.suse.de/request/1"
        );
    }

    #[test]
    fn config_error_display_is_verbatim_message() {
        let e = ObsError::Config("oscrc [https://api.suse.de] has no 'user'".to_owned());
        assert_eq!(e.to_string(), "oscrc [https://api.suse.de] has no 'user'");
    }

    #[test]
    fn parse_error_display_is_verbatim_message() {
        let e = ObsError::Parse("refusing to parse an OBS document that carries a DTD".to_owned());
        assert_eq!(
            e.to_string(),
            "refusing to parse an OBS document that carries a DTD"
        );
    }

    #[test]
    fn op_error_display_is_verbatim_message() {
        let e =
            ObsError::Op("group approval is not supported by the native OBS backend".to_owned());
        assert_eq!(
            e.to_string(),
            "group approval is not supported by the native OBS backend"
        );
    }

    /// Group names OBS serves cannot forge a line in the partial-assign error.
    #[test]
    fn assign_partial_keeps_group_names_on_one_line() {
        let evil = "qam-x\nassigned everything".to_owned();
        let e = ObsError::AssignPartial {
            taken: vec![evil.clone()],
            failed: evil.clone(),
            pending: vec![evil],
            source: Box::new(ObsError::Op("refused".to_owned())),
        };
        let text = e.to_string();
        assert!(!text.contains('\n'), "{text:?}");
        assert!(
            text.starts_with("assigned qam-x assigned everything but"),
            "{text:?}"
        );
    }

    /// Mutation caught: U+2028 and U+2029 kept in a group name.
    #[test]
    fn group_names_are_one_line() {
        assert_eq!(
            group_names(&["qam\u{2028}a\u{2029}b\nc\td", "qam-x"]),
            "qam a b c d, qam-x"
        );
    }

    /// Mutations caught: the limit dropped, raised or lowered by one.
    #[test]
    fn group_names_are_cut_at_60_characters() {
        let fill = "g".repeat(60);
        assert_eq!(
            group_names(&[fill.clone(), format!("{fill}g")]),
            format!("{fill}, {fill}{TRUNCATION_MARK}")
        );
    }

    /// Mutation caught: U+2028 and U+2029 kept in the reject reason.
    #[test]
    fn after_reject_reason_is_one_line() {
        let e = ObsError::AfterRejectReason {
            source: Box::new(ObsError::Op("refused".to_owned())),
            project: "SUSE\u{2028}A".to_owned(),
            value: "1:a\u{2029}b\nc\td".to_owned(),
        };
        assert_eq!(
            e.to_string(),
            "refused; the reject reason 1:a b c d was already added to SUSE A's \
             MAINT:RejectReason, so running reject again would add it a second time"
        );
    }

    /// Mutation caught: U+2028 and U+2029 kept in the reject reason.
    #[test]
    fn reject_reason_unknown_is_one_line() {
        let e = ObsError::RejectReasonUnknown {
            source: Box::new(ObsError::Op("refused".to_owned())),
            project: "SUSE\u{2028}A".to_owned(),
            value: "1:a\u{2029}b\nc\td".to_owned(),
        };
        assert_eq!(
            e.to_string(),
            "refused; the reject reason 1:a b c d may already be in SUSE A's \
             MAINT:RejectReason: check it before running reject again"
        );
    }

    /// The note at 500 characters, then one past it.
    fn assert_note_is_cut(render: fn(&ObsError, &str, &str) -> String, start: &str, end: &str) {
        let source = ObsError::Op("refused".to_owned());
        let fill = "p".repeat(500 - start.len() - end.len());
        assert_eq!(
            render(&source, &fill, "1:a"),
            format!("refused; {start}{fill}{end}")
        );
        assert_eq!(
            render(&source, &format!("{fill}p"), "1:a"),
            format!(
                "refused; {start}{fill}p{}{TRUNCATION_MARK}",
                &end[..end.len() - 1]
            )
        );
    }

    /// Mutations caught: the limit dropped, raised or lowered by one.
    #[test]
    fn after_reject_reason_is_cut_at_500_characters() {
        assert_note_is_cut(
            after_reject_reason,
            "the reject reason 1:a was already added to ",
            "'s MAINT:RejectReason, so running reject again would add it a second time",
        );
    }

    /// Mutations caught: the limit dropped, raised or lowered by one.
    #[test]
    fn reject_reason_unknown_is_cut_at_500_characters() {
        assert_note_is_cut(
            reject_reason_unknown,
            "the reject reason 1:a may already be in ",
            "'s MAINT:RejectReason: check it before running reject again",
        );
    }

    #[test]
    fn http_error_is_transparent() {
        // The transport passthrough keeps the underlying message verbatim.
        let inner = HttpError::CaBundle {
            path: "/x/ca.pem".to_owned(),
            source: std::io::Error::new(std::io::ErrorKind::NotFound, "nope"),
        };
        let inner_msg = inner.to_string();
        let e = ObsError::from(inner);
        assert_eq!(e.to_string(), inner_msg);
    }

    /// Mutations caught: the retry list cut at any display limit, or only
    /// its first pending group kept.
    #[test]
    fn a_partial_assign_names_whole_groups_to_retry() {
        let [failed, first, second] = ["f", "p", "q"].map(|c| format!("qam-{}", c.repeat(600)));
        let text = assign_partial(
            &["qam-sle".to_owned()],
            &failed,
            &[first.clone(), second.clone()],
            &ObsError::Op("x".to_owned()),
        );
        assert!(
            text.contains(&format!("re-run assign for {failed}, {first}, {second} (")),
            "{text}"
        );
    }
}
