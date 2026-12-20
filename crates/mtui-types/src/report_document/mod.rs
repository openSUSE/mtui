//! The typed JSON report document (TeReGen `report.json`, schema v1.0,
//! `$id` `https://qam.suse.de/schema/report-template-v1.json`, served live at
//! `GET /api/v2/schema`).
//!
//! Pure data: no I/O.
//!
//! # Rules every struct in this module follows
//!
//! - **Required** (schema `required`): a plain field, never `#[serde(default)]`
//!   nor `skip_serializing_if` — always emitted; missing on input is a parse
//!   error. Tolerating a missing key would silently construct a report with no
//!   packages and no targets.
//! - **Optional** (may be genuinely absent): `Option<T>` +
//!   `#[serde(default, skip_serializing_if = "Option::is_none")]` — an absent
//!   key stays absent on the round trip.
//! - **Required-nullable** (always present, value may be `null`): [`Req<T>`],
//!   never a plain `Option<T>`. serde's derive special-cases any field whose
//!   *declared type* is `Option<T>` (or any type whose `Deserialize` impl calls
//!   `deserialize_option`) to silently default to `None` on a **missing** key,
//!   indistinguishable from a present `null`. With `Req<T>` a missing key is a
//!   parse error, a present `null` deserializes to `Req(None)`, and it
//!   serializes back to `null` (never omitted). No field in this schema is both
//!   optional and nullable, so `Req<T>` is unambiguous.
//! - Maps are `BTreeMap` for deterministic, server-matching key order:
//!   `issues`, `target.binaries`, `install.not_composed`,
//!   `install_check.before`/`after`.
//! - Two objects — `testing` and `testing.openqa` — are schema-**open**
//!   (`additionalProperties: true`): their `extra: BTreeMap<String, Value>`
//!   catch-all preserves an unknown key across a round trip rather than
//!   silently dropping schema-legal server data. Every other object is
//!   schema-**closed** in the typed model: an unknown key is dropped from
//!   `ReportDocument` but kept beside it by [`Unmodelled`] and grafted back
//!   on upload, never edited.

/// The report document's JSON Schema (draft 2019-09), as served by
/// `GET /api/v2/schema`.
pub const SCHEMA_JSON: &str = include_str!("../../schema/report-template-v1.json");

pub mod check;
pub mod control;
pub mod install;
pub mod issues;
pub mod lint;
pub mod patch;
pub mod policy;
pub mod review;
pub mod schema_diff;
pub mod sections;
pub mod statistics;
pub mod testing;
pub mod unmodelled;
pub mod update;

use std::fmt;
use std::ops::Deref;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use serde_path_to_error::{Path, Segment};
use thiserror::Error;

pub use install::{ComposedOn, Install, NoTargets, PlatformRef, Target, TestPlatform};
pub use issues::{
    Issue, IssueKey, IssueKeyParseError, IssueStatus, Issues, L3, NewIssue, NotAFiledBugId,
    Severity, project_new_issues,
};
pub use review::{
    BuildLog, BuildLogResult, BuildResult, People, Review, ReviewSource, Reviewer, SlackRef,
    TesterEntry, Tristate,
};
pub use schema_diff::{SchemaDrift, classify_drift, schema_diffs};
pub use sections::{
    Completeness, FieldRefusal, Section, SectionSummary, SectionWriteError, UnknownSectionError,
    null_pointers,
};
pub use testing::{
    InstallCheck, Openqa, OpenqaFailure, OpenqaIncident, OpenqaInstall, OpenqaJob,
    OpenqaSummaryRow, OpenqaVerdict, Regression, TargetRef, Testing, TestingInstall,
};
pub use unmodelled::{KeptKeys, Unmodelled, UploadBody};
pub use update::{Origin, Patch, Product, Update};

use crate::enums::RequestKind;
use crate::update_source::UpdateSource;

/// Wrapper for a **required-nullable** field: the JSON key must be present,
/// but its value may be `null`.
///
/// Plain `Option<T>` cannot express this (see the module doc's "Rules").
/// `Req<T>` never delegates to `Option<T>`'s own `Deserialize` impl, so a
/// missing key is a parse error while a present `null` deserializes to
/// `Req(None)`. `Deref`s to `Option<T>` for reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Req<T>(pub Option<T>);

impl<T> Req<T> {
    /// Unwraps into the inner `Option<T>`.
    #[must_use]
    pub fn into_inner(self) -> Option<T> {
        self.0
    }
}

impl<T> From<Option<T>> for Req<T> {
    fn from(value: Option<T>) -> Self {
        Self(value)
    }
}

impl<T> From<Req<T>> for Option<T> {
    fn from(value: Req<T>) -> Self {
        value.0
    }
}

impl<T> Deref for Req<T> {
    type Target = Option<T>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T: Serialize> Serialize for Req<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // `Option<T>`'s own (non-derive) `Serialize` impl always emits `null`
        // for `None` — exactly what a required-nullable field needs.
        self.0.serialize(serializer)
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Req<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Via `serde_json::Value`, not `Option::<T>::deserialize`: that calls
        // `deserialize_option`, the hook serde's missing-field handling
        // special-cases to `None`, reintroducing the hazard `Req` closes.
        let value = serde_json::Value::deserialize(deserializer)?;
        if value.is_null() {
            Ok(Self(None))
        } else {
            T::deserialize(value)
                .map(|v| Self(Some(v)))
                .map_err(serde::de::Error::custom)
        }
    }
}

/// Root of the schema-v1.0 report document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReportDocument {
    pub schema_version: SchemaVersion,
    /// Normalized review request id (schema pattern `^[A-Za-z0-9:._-]+$`).
    /// Kept as a plain string; parsing it into a
    /// [`RequestReviewID`](crate::RequestReviewID) is the ingest layer's job.
    pub id: String,
    pub kind: DocumentKind,
    pub workflow: DocWorkflow,
    /// Time the pipeline produced this document, RFC 3339, kept as a string
    /// (`chrono` is not a `mtui-types` dependency).
    pub generated_at: String,
    /// Overall tester verdict from the log's `SUMMARY:` line, null until
    /// decided.
    pub verdict: Req<Verdict>,
    /// Report-level free text, from the `comment:` under `SUMMARY:`.
    pub comment: Req<String>,
    pub people: People,
    pub update: Update,
    pub install: Install,
    pub issues: Issues,
    /// The server's view of the `new: true` entries of `issues`. `None` only
    /// for a server that does not send it; while present it always equals
    /// [`project_new_issues`] of `issues`, because the server compares it with
    /// its stored view and silently reverts any edit a stale copy disagrees
    /// with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_issues: Option<Vec<NewIssue>>,
    pub testing: Testing,
    /// Absent for `kind: pi` (the schema's first `allOf` conditional requires
    /// it for `maintenance`/`slfo`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<Review>,
}

impl ReportDocument {
    /// Re-derives `new_issues` from `issues` when the document carries it.
    pub(crate) fn sync_new_issues(&mut self) {
        if self.new_issues.is_some() {
            self.new_issues = Some(project_new_issues(&self.issues));
        }
    }

    /// `true` when this document already carries tester-authored content:
    /// a non-null `verdict`/`comment`, any entry in `people.testers`, a
    /// non-null `people.reviewer.name`, an `issues.*` entry with a
    /// non-null `reproducer`/`status`/`comment` or any tester-filed (`new`) issue, a
    /// `testing.install` block, a
    /// `testing.regression` with a non-null `verdict`/`comment`, or a
    /// non-null `review.source.comment`/`review.build_log.comment`.
    ///
    /// The leaf list follows the editable set in [`policy`], minus what
    /// `export` writes and minus the `review` yes/no answers: the pipeline
    /// pre-fills those in generated documents, so a set one is not evidence of
    /// tester input.
    ///
    /// `testing.openqa` is deliberately excluded: the pipeline pre-fills it in
    /// every freshly generated document, so its presence is not evidence of
    /// tester content — `regenerate`'s discard-guard consults this, and
    /// gating on `openqa` there would refuse every regenerate.
    #[must_use]
    pub fn has_tester_content(&self) -> bool {
        self.verdict.is_some()
            || self.comment.is_some()
            || !self.people.testers.is_empty()
            || self.people.reviewer.name.is_some()
            || self.issues.values().any(|i| {
                i.new == Some(true)
                    || i.reproducer.is_some()
                    || i.status.is_some()
                    || i.comment.is_some()
            })
            || self.testing.install.is_some()
            || self
                .testing
                .regression
                .as_ref()
                .is_some_and(|r| r.verdict.is_some() || r.comment.is_some())
            || self
                .review
                .as_ref()
                .is_some_and(|r| r.source.comment.is_some() || r.build_log.comment.is_some())
    }
}

impl FromStr for ReportDocument {
    type Err = DocumentError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let mut de = serde_json::Deserializer::from_str(raw);
        let mut doc: ReportDocument =
            serde_path_to_error::deserialize(&mut de).map_err(DocumentError::from)?;
        de.end().map_err(|source| DocumentError {
            pointer: "/".to_owned(),
            source,
        })?;
        doc.sync_new_issues();
        Ok(doc)
    }
}

/// The schema version literal this crate understands. Only `"1.0"`
/// deserializes; the value always serializes back to `"1.0"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SchemaVersion;

/// The one schema-version string [`SchemaVersion`] accepts and emits.
pub const SCHEMA_VERSION_STR: &str = "1.0";

impl Serialize for SchemaVersion {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(SCHEMA_VERSION_STR)
    }
}

impl<'de> Deserialize<'de> for SchemaVersion {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        if raw == SCHEMA_VERSION_STR {
            Ok(Self)
        } else {
            Err(serde::de::Error::custom(format!(
                "unsupported schema_version {raw:?}, expected {SCHEMA_VERSION_STR:?}"
            )))
        }
    }
}

impl fmt::Display for SchemaVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(SCHEMA_VERSION_STR)
    }
}

/// Update format (`kind`). Wire values are the exact lowercase schema tokens
/// `maintenance`/`slfo`/`pi` — distinct from [`RequestKind`]'s
/// `Maintenance`/`SLFO`/`PI` wire form.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DocumentKind {
    Maintenance,
    Slfo,
    Pi,
}

impl From<DocumentKind> for RequestKind {
    fn from(kind: DocumentKind) -> Self {
        match kind {
            DocumentKind::Maintenance => Self::Maintenance,
            DocumentKind::Slfo => Self::Slfo,
            DocumentKind::Pi => Self::Pi,
        }
    }
}

impl From<RequestKind> for DocumentKind {
    fn from(kind: RequestKind) -> Self {
        match kind {
            RequestKind::Maintenance => Self::Maintenance,
            // The schema's `kind` enum is closed: a kernel document is `slfo`.
            RequestKind::Slfo | RequestKind::SlfoKernel => Self::Slfo,
            RequestKind::Pi => Self::Pi,
        }
    }
}

/// Pipeline that produced the update (`workflow`), selecting the shape of
/// `update.origin`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DocWorkflow {
    Obs,
    Gitea,
}

impl From<DocWorkflow> for UpdateSource {
    fn from(workflow: DocWorkflow) -> Self {
        match workflow {
            DocWorkflow::Obs => Self::Obs,
            DocWorkflow::Gitea => Self::Git,
        }
    }
}

/// Overall tester verdict (`verdict`, `testing.install.verdict`,
/// `testing.regression.verdict`, `install_check.verdict`): the
/// `PASSED`/`FAILED` vocabulary. Distinct from [`OpenqaVerdict`]'s lowercase
/// `passed`/`failed`; sharing one type across both is how a `422` gets shipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Verdict {
    #[serde(rename = "PASSED")]
    Passed,
    #[serde(rename = "FAILED")]
    Failed,
}

/// Error produced when a raw JSON document fails to parse into a
/// [`ReportDocument`]: a missing required key is a typed error, never a silent
/// default. Carries the same RFC 6901 pointer vocabulary as a
/// `422 {pointers: [...]}`.
///
/// A missing-*field* error (the field's key itself was never present) is only
/// tracked to the *object* that was missing it — the field name is not a
/// distinct path segment there, since deserialization never descended into
/// it. `source`'s message names the missing field in that case.
#[derive(Debug, Error)]
pub struct DocumentError {
    /// RFC 6901 pointer to the offending location, e.g.
    /// `/install/targets/0/arch`. `/` (root) when the error occurred before
    /// descending into any field.
    pub pointer: String,
    #[source]
    source: serde_json::Error,
}

/// One sanitised line: the pointer's keys and the value serde quotes come from
/// the server's document.
impl fmt::Display for DocumentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let raw = format!("{}: {}", self.pointer, self.source);
        f.write_str(&crate::sanitize::one_line(&raw, None))
    }
}

impl From<serde_path_to_error::Error<serde_json::Error>> for DocumentError {
    fn from(err: serde_path_to_error::Error<serde_json::Error>) -> Self {
        let pointer = pointer_from_path(err.path());
        Self {
            pointer,
            source: err.into_inner(),
        }
    }
}

/// `token` escaped as one RFC 6901 pointer segment (`~` → `~0`, `/` → `~1`).
pub(crate) fn escape_token(token: &str) -> String {
    token.replace('~', "~0").replace('/', "~1")
}

/// Render a `serde_path_to_error::Path` as an RFC 6901 JSON pointer
/// (`~`→`~0`, `/`→`~1` in map keys; a sequence segment renders as its plain
/// index).
fn pointer_from_path(path: &Path) -> String {
    let mut out = String::new();
    for segment in path {
        match segment {
            Segment::Map { key } => {
                out.push('/');
                out.push_str(&escape_token(key));
            }
            Segment::Seq { index } => {
                out.push('/');
                out.push_str(&index.to_string());
            }
            Segment::Enum { variant } => {
                out.push('/');
                out.push_str(variant);
            }
            Segment::Unknown => {}
        }
    }
    if out.is_empty() { "/".to_owned() } else { out }
}

/// Every RFC 6901 pointer present in `original` but absent from
/// `round_tripped` (the "unknown key dropped" signal). Object keys are
/// compared recursively; a key whose value merely *differs* is not reported
/// here, as that is a round-trip-correctness bug [`ReportDocument`]'s own
/// round-trip test catches.
#[must_use]
pub fn dropped_pointers(original: &Value, round_tripped: &Value) -> Vec<String> {
    let mut out = Vec::new();
    collect_dropped(original, round_tripped, &mut String::new(), &mut out);
    out
}

fn collect_dropped(
    original: &Value,
    round_tripped: &Value,
    path: &mut String,
    out: &mut Vec<String>,
) {
    match (original, round_tripped) {
        (Value::Object(orig_map), Value::Object(rt_map)) => {
            for (key, orig_val) in orig_map {
                let mark = path.len();
                path.push('/');
                path.push_str(&escape_token(key));
                match rt_map.get(key) {
                    Some(rt_val) => collect_dropped(orig_val, rt_val, path, out),
                    None => out.push(path.clone()),
                }
                path.truncate(mark);
            }
        }
        (Value::Array(orig_arr), Value::Array(rt_arr)) => {
            for (index, orig_val) in orig_arr.iter().enumerate() {
                let mark = path.len();
                path.push('/');
                path.push_str(&index.to_string());
                if let Some(rt_val) = rt_arr.get(index) {
                    collect_dropped(orig_val, rt_val, path, out);
                }
                path.truncate(mark);
            }
        }
        _ => {}
    }
}

/// Parses `raw` into a [`ReportDocument`], then logs (`tracing::debug!`,
/// once per pointer) every key `dropped_for_keep` finds between the raw
/// document and the model's re-serialised form: an explicit `null` on a key
/// the model omits reserializes to nothing, so it is not reported. The two
/// schema-open objects (`testing`, `testing.openqa`) never trigger this:
/// their typed `extra: BTreeMap<String, Value>` catch-all round-trips every
/// key they see. Those keys are kept beside the typed document by
/// [`Unmodelled`] and sent back on upload, so they are only a diagnostic. A
/// list entry with no content twin in the re-serialised form is logged at
/// `debug` too, by its own pointer or its unknown keys': those are not kept.
/// Like the per-key lines, these are uncapped by design, one line per pointer:
/// they exist only at `debug`, and a count would hide which entries to look at. A
/// body that cannot be read whole is a `tracing::warn!`: its unmodelled keys
/// are unknown and cannot be kept. Neither is a validation gate — the parsed
/// document is returned unchanged.
///
/// # Errors
///
/// Returns the same [`DocumentError`] [`ReportDocument::from_str`] would.
pub fn parse_and_log_dropped_keys(raw: &str) -> Result<ReportDocument, DocumentError> {
    let doc: ReportDocument = raw.parse()?;
    // The typed parse skips an unknown key's value unchecked; this one rejects
    // some (`1e400`, a lone surrogate), and that is not worth failing for.
    let original: Value = match serde_json::from_str(raw) {
        Ok(original) => original,
        Err(e) => {
            tracing::warn!(
                error = %e,
                "report document: could not be read whole, so keys this mtui \
                 does not model cannot be kept"
            );
            return Ok(doc);
        }
    };
    let round_tripped = serde_json::to_value(&doc).expect("ReportDocument always serializes");
    log_dropped_keys(&original, &round_tripped);
    Ok(doc)
}

fn log_dropped_keys(original: &Value, round_tripped: &Value) {
    let (dropped, unmatched) = unmodelled::dropped_for_keep(original, round_tripped);
    for pointer in dropped {
        tracing::debug!(
            pointer = %crate::sanitize::sanitize_log(&pointer, None),
            "report document: key not modelled by this mtui"
        );
    }
    for pointer in unmatched {
        tracing::debug!(
            pointer = %crate::sanitize::one_line(&pointer, Some(crate::sanitize::POINTER_LIMIT)),
            "report document: list entry has no content twin; any unmodelled keys under it \
             are not kept"
        );
    }
}

#[cfg(test)]
#[path = "../../tests/log_capture.rs"]
mod log_capture;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{
        MAINTENANCE_ADDON, MAINTENANCE_OBS, MAINTENANCE_OPENQA_L3, PI, SLFO_GITEA,
    };

    #[test]
    fn schema_version_rejects_unsupported_value() {
        let err = "\"1.1\"".parse::<serde_json::Value>().unwrap();
        let result: Result<SchemaVersion, _> = serde_json::from_value(err);
        assert!(result.is_err());
    }

    #[test]
    fn schema_version_accepts_and_round_trips_1_0() {
        let v: SchemaVersion = serde_json::from_str("\"1.0\"").unwrap();
        assert_eq!(serde_json::to_string(&v).unwrap(), "\"1.0\"");
        assert_eq!(v.to_string(), "1.0");
    }

    #[test]
    fn document_kind_wrong_case_is_rejected_lowercase_parses() {
        assert!(serde_json::from_str::<DocumentKind>("\"PI\"").is_err());
        let kind: DocumentKind = serde_json::from_str("\"pi\"").unwrap();
        assert_eq!(kind, DocumentKind::Pi);
    }

    #[test]
    fn verdict_null_round_trips_and_absent_is_an_error() {
        #[derive(Debug, Serialize, Deserialize)]
        struct Holder {
            verdict: Req<Verdict>,
        }
        let h: Holder = serde_json::from_str(r#"{"verdict": null}"#).unwrap();
        assert_eq!(h.verdict.into_inner(), None);
        assert_eq!(serde_json::to_string(&h).unwrap(), r#"{"verdict":null}"#);
        assert!(serde_json::from_str::<Holder>("{}").is_err());
    }

    #[test]
    fn req_rejects_missing_key_where_plain_option_would_not() {
        // Pin the exact hazard `Req<T>` exists to close: a plain `Option<T>`
        // field parses a missing key as `None` regardless of attributes.
        #[derive(Debug, Deserialize)]
        struct PlainOption {
            #[allow(dead_code)]
            verdict: Option<Verdict>,
        }
        assert!(serde_json::from_str::<PlainOption>("{}").is_ok());

        #[derive(Debug, Deserialize)]
        struct WithReq {
            #[allow(dead_code)]
            verdict: Req<Verdict>,
        }
        assert!(serde_json::from_str::<WithReq>("{}").is_err());
    }

    #[test]
    fn req_rejects_wrong_type_for_the_inner_value() {
        #[derive(Debug, Deserialize)]
        struct Holder {
            #[allow(dead_code)]
            verdict: Req<Verdict>,
        }
        assert!(serde_json::from_str::<Holder>(r#"{"verdict": 42}"#).is_err());
    }

    #[test]
    fn req_derefs_to_option_and_converts_back() {
        let req = Req(Some(Verdict::Passed));
        // Deref: ergonomic reads without unwrapping the newtype.
        assert!(req.is_some());
        assert_eq!(*req, Some(Verdict::Passed));
        // The reverse `From` conversion.
        let back: Option<Verdict> = req.into();
        assert_eq!(back, Some(Verdict::Passed));
    }

    #[test]
    fn parse_and_log_dropped_keys_returns_the_document_and_reports_drops() {
        let clean = r#"{
            "schema_version": "1.0", "id": "x", "kind": "pi",
            "workflow": "obs", "generated_at": "2026-01-01T00:00:00Z",
            "verdict": null, "comment": null,
            "people": {"testers": [], "reviewer": {"name": null}},
            "update": {"packager": "p", "source_packages": ["a"], "origin": {},
                       "products": [{"name": "n", "version": "v", "archs": ["x86_64"]}],
                       "patches": [{"id": "1", "title": "t"}]},
            "install": {"repository": "http://x/", "targets": [{
                "product": "n", "version": "v", "arch": "x86_64",
                "repository": "http://x/r", "binaries": {"a": "1-1.x86_64"}
            }], "test_platforms": []},
            "issues": {}, "testing": {}
        }"#;
        let doc = parse_and_log_dropped_keys(clean).unwrap();
        assert_eq!(doc.id, "x");

        let with_stray = clean.replace(
            "\"issues\": {}",
            "\"issues\": {}, \"stray_top_level_key\": true",
        );
        // A stray key on the closed root object is dropped, not rejected —
        // the same call still returns the parsed document.
        let doc = parse_and_log_dropped_keys(&with_stray).unwrap();
        assert_eq!(doc.id, "x");
    }

    #[test]
    fn doc_workflow_gitea_converts_to_update_source_git() {
        assert_eq!(UpdateSource::from(DocWorkflow::Gitea), UpdateSource::Git);
        assert_eq!(UpdateSource::from(DocWorkflow::Obs), UpdateSource::Obs);
    }

    #[test]
    fn document_kind_round_trips_through_request_kind() {
        for (kind, req) in [
            (DocumentKind::Maintenance, RequestKind::Maintenance),
            (DocumentKind::Slfo, RequestKind::Slfo),
            (DocumentKind::Pi, RequestKind::Pi),
        ] {
            assert_eq!(RequestKind::from(kind), req);
            assert_eq!(DocumentKind::from(req), kind);
        }
    }

    /// The derived kernel document is the form TeReGen is asked to serve.
    #[test]
    fn the_derived_kernel_document_is_an_slfo_gitea_pull_request() {
        let doc: ReportDocument = crate::fixtures::slfo_kernel_gitea().parse().unwrap();
        assert_eq!(doc.id, "SUSE:SLFO_Kernel:1.0:420");
        assert_eq!(doc.kind, DocumentKind::Slfo);
        assert_eq!(UpdateSource::from(doc.workflow), UpdateSource::Git);
        let origin = &doc.update.origin;
        assert_eq!(
            origin.api.as_deref(),
            Some("https://src.suse.de/api/v1/repos/products/SLFO_Kernel/pulls/420")
        );
        assert_eq!(
            origin.pull_request.as_deref(),
            Some("https://src.suse.de/products/SLFO_Kernel/pulls/420")
        );
    }

    #[test]
    fn slfo_kernel_request_kind_maps_one_way_to_slfo_document_kind() {
        assert_eq!(
            DocumentKind::from(RequestKind::SlfoKernel),
            DocumentKind::Slfo
        );
    }

    #[test]
    fn from_str_reports_pointer_for_a_missing_nested_required_field() {
        // `install.targets[0]` is missing its required `arch` key: the path
        // tracker descends into the map before the missing-field check fires,
        // so the pointer names the containing object.
        let raw = r#"{
            "schema_version": "1.0", "id": "x", "kind": "pi",
            "workflow": "obs", "generated_at": "2026-01-01T00:00:00Z",
            "verdict": null, "comment": null,
            "people": {"testers": [], "reviewer": {"name": null}},
            "update": {"packager": "p", "source_packages": ["a"], "origin": {},
                       "products": [{"name": "n", "version": "v", "archs": ["x86_64"]}]},
            "install": {"repository": "http://x/", "targets": [{
                "product": "n", "version": "v",
                "repository": "http://x/r", "binaries": {"a": "1-1.x86_64"}
            }], "test_platforms": []},
            "issues": {}, "testing": {}
        }"#;
        let err = raw.parse::<ReportDocument>().unwrap_err();
        assert_eq!(err.pointer, "/install/targets/0");
    }

    /// Bytes after the document used to parse as a `ReportDocument` but not as
    /// JSON, so the second parse in `parse_and_log_dropped_keys` panicked.
    #[test]
    fn trailing_characters_after_the_document_are_an_error_not_a_panic() {
        let raw = format!("{SLFO_GITEA} x");
        let err = raw.parse::<ReportDocument>().unwrap_err();
        assert_eq!(err.pointer, "/");
        assert!(err.to_string().contains("trailing characters"), "{err}");
        assert!(parse_and_log_dropped_keys(&raw).is_err());

        assert!(format!("{SLFO_GITEA} \n").parse::<ReportDocument>().is_ok());
    }

    /// The error quotes the server's value, so it displays as one clean line.
    #[test]
    fn a_parse_error_displays_the_bad_value_on_one_clean_line() {
        let mut doc: Value = serde_json::from_str(SLFO_GITEA).unwrap();
        doc["kind"] = Value::from("bad\u{1b}[2J\u{202e}\nkind");
        let err = doc.to_string().parse::<ReportDocument>().unwrap_err();
        let shown = err.to_string();
        assert!(
            shown.starts_with("/kind: unknown variant `bad kind`, expected one of"),
            "{shown:?}"
        );
        assert!(!shown.contains(['\u{1b}', '\u{202e}', '\n']), "{shown:?}");
    }

    /// The typed parse skips an unknown key's value unchecked; a `Value` parse
    /// rejects some of those values, and used to panic the second parse.
    #[test]
    fn an_unknown_key_only_a_value_parse_rejects_is_not_a_panic() {
        let body = SLFO_GITEA.trim_end().strip_suffix('}').unwrap();
        for extra in [r#""zz": 1e400"#, r#""zz": -1e400"#, r#""zz": "\ud800""#] {
            let raw = format!("{body}, {extra}}}");
            assert!(
                serde_json::from_str::<Value>(&raw).is_err(),
                "{extra} no longer separates the two parses"
            );
            let doc = parse_and_log_dropped_keys(&raw).expect(extra);
            assert_eq!(doc, SLFO_GITEA.parse::<ReportDocument>().unwrap());
        }
    }

    /// A number in an open `extra` object that serde_json's default float
    /// parse reads inexactly must still survive a serialize/parse round trip.
    /// An integer literal beyond `u64` stays an `f64`, so its text is rewritten
    /// (`2.4e+98`) but the value no longer drifts.
    #[test]
    fn a_number_beyond_f64_exactness_in_an_open_object_survives_a_round_trip() {
        let huge = format!("24{}", "0".repeat(97));
        let probe = format!(r#""testing":{{"zz":{{"job":{huge},"ratio":2.339241}},"#);
        let raw = MAINTENANCE_OPENQA_L3.replacen(r#""testing":{"#, &probe, 1);
        assert_ne!(raw, MAINTENANCE_OPENQA_L3, "the probe was not inserted");

        let doc: ReportDocument = raw.parse().unwrap();
        assert!(doc.testing.extra.contains_key("zz"), "probe not parsed");

        let json = serde_json::to_string(&doc).unwrap();
        let again: ReportDocument = json.parse().unwrap();
        assert_eq!(again, doc, "the document changed across a round trip");
    }

    // --- has_tester_content ---

    /// Every freshly generated (server-produced) fixture: none of them carry
    /// tester content yet. `maximal.json` is deliberately excluded — it *is*
    /// tester-authored, by construction.
    #[test]
    fn has_tester_content_is_false_for_every_freshly_generated_fixture() {
        for (name, raw) in [
            ("maintenance_obs", MAINTENANCE_OBS),
            ("maintenance_addon", MAINTENANCE_ADDON),
            ("slfo_gitea", SLFO_GITEA),
            ("maintenance_openqa_l3", MAINTENANCE_OPENQA_L3),
            ("pi", PI),
        ] {
            let doc: ReportDocument = raw.parse().unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(
                !doc.has_tester_content(),
                "{name} should carry no tester content"
            );
        }
    }

    /// A minimal, schema-valid document with no tester content anywhere.
    fn bare_document(id: &str) -> String {
        format!(
            r#"{{
                "schema_version": "1.0", "id": "{id}", "kind": "pi",
                "workflow": "obs", "generated_at": "2026-01-01T00:00:00Z",
                "verdict": null, "comment": null,
                "people": {{"testers": [], "reviewer": {{"name": null}}}},
                "update": {{"packager": "p", "source_packages": ["a"], "origin": {{}},
                           "products": [{{"name": "n", "version": "v", "archs": ["x86_64"]}}],
                           "patches": [{{"id": "1", "title": "t"}}]}},
                "install": {{"repository": "http://x/", "targets": [{{
                    "product": "n", "version": "v", "arch": "x86_64",
                    "repository": "http://x/r", "binaries": {{"a": "1-1.x86_64"}}
                }}], "test_platforms": []}},
                "issues": {{}}, "testing": {{}}
            }}"#
        )
    }

    #[test]
    fn has_tester_content_false_for_bare_document() {
        let doc: ReportDocument = bare_document("x").parse().unwrap();
        assert!(!doc.has_tester_content());
    }

    #[test]
    fn has_tester_content_true_for_verdict() {
        let raw = bare_document("x").replace("\"verdict\": null", "\"verdict\": \"PASSED\"");
        assert!(raw.parse::<ReportDocument>().unwrap().has_tester_content());
    }

    #[test]
    fn has_tester_content_true_for_comment() {
        let raw = bare_document("x").replace("\"comment\": null", "\"comment\": \"note\"");
        assert!(raw.parse::<ReportDocument>().unwrap().has_tester_content());
    }

    #[test]
    fn has_tester_content_true_for_a_tester_entry() {
        let raw = bare_document("x").replace(
            "\"people\": {\"testers\": [], \"reviewer\": {\"name\": null}}",
            "\"people\": {\"testers\": [{\"name\": \"tester1\"}], \"reviewer\": {\"name\": null}}",
        );
        assert!(raw.parse::<ReportDocument>().unwrap().has_tester_content());
    }

    #[test]
    fn has_tester_content_true_for_testing_install() {
        let raw = bare_document("x").replace(
            "\"issues\": {}, \"testing\": {}",
            "\"issues\": {}, \"testing\": {\"install\": {\"verdict\": null, \"checks\": [], \
             \"comment\": null}}",
        );
        assert!(raw.parse::<ReportDocument>().unwrap().has_tester_content());
    }

    #[test]
    fn has_tester_content_true_for_regression_verdict() {
        let raw = bare_document("x").replace(
            "\"issues\": {}, \"testing\": {}",
            "\"issues\": {}, \"testing\": {\"regression\": {\"verdict\": \"PASSED\", \
             \"comment\": null}}",
        );
        assert!(raw.parse::<ReportDocument>().unwrap().has_tester_content());
    }

    #[test]
    fn has_tester_content_true_for_regression_comment() {
        let raw = bare_document("x").replace(
            "\"issues\": {}, \"testing\": {}",
            "\"issues\": {}, \"testing\": {\"regression\": {\"verdict\": null, \
             \"comment\": \"note\"}}",
        );
        assert!(raw.parse::<ReportDocument>().unwrap().has_tester_content());
    }

    fn with_issue_leaf(leaf: &str, value: &str) -> String {
        let field = |k: &str| if k == leaf { value } else { "null" };
        bare_document("x").replace(
            "\"issues\": {}",
            &format!(
                "\"issues\": {{\"bsc#1\": {{\"title\": \"t\", \"reproducer\": {}, \
                 \"status\": {}, \"comment\": {}}}}}",
                field("reproducer"),
                field("status"),
                field("comment"),
            ),
        )
    }

    fn with_review_leaf(leaf: &str, value: &str) -> String {
        let v = |k: &str| if k == leaf { value } else { "null" };
        let review = format!(
            "\"testing\": {{}}, \"review\": {{\"source\": {{\
             \"new_version_or_package\": {}, \"all_tracked_issues_documented\": {}, \
             \"untracked_changes\": {}, \"comment\": {}}}, \"build_log\": {{\
             \"test_suite_present\": {}, \"test_suite_sufficient\": {}, \
             \"test_suite_passed\": {}, \"comment\": {}}}}}",
            v("new_version_or_package"),
            v("all_tracked_issues_documented"),
            v("untracked_changes"),
            v("source_comment"),
            v("test_suite_present"),
            v("test_suite_sufficient"),
            v("test_suite_passed"),
            v("build_log_comment"),
        );
        bare_document("x").replace("\"testing\": {}", &review)
    }

    #[test]
    fn has_tester_content_false_for_a_review_and_issue_with_every_leaf_null() {
        let raw = with_review_leaf("", "null");
        assert!(!raw.parse::<ReportDocument>().unwrap().has_tester_content());
        let raw = with_issue_leaf("", "null");
        assert!(!raw.parse::<ReportDocument>().unwrap().has_tester_content());
    }

    #[test]
    fn has_tester_content_true_for_a_reviewer_name() {
        let raw = bare_document("x").replace(
            "\"reviewer\": {\"name\": null}",
            "\"reviewer\": {\"name\": \"alice\"}",
        );
        assert!(raw.parse::<ReportDocument>().unwrap().has_tester_content());
    }

    #[test]
    fn has_tester_content_true_for_each_issue_leaf() {
        for (leaf, value) in [
            ("reproducer", "true"),
            ("status", "\"FIXED\""),
            ("comment", "\"note\""),
        ] {
            let doc: ReportDocument = with_issue_leaf(leaf, value).parse().unwrap();
            assert!(doc.has_tester_content(), "issue {leaf}");
        }
    }

    #[test]
    fn has_tester_content_true_for_each_review_comment() {
        for leaf in ["source_comment", "build_log_comment"] {
            let doc: ReportDocument = with_review_leaf(leaf, "\"note\"").parse().unwrap();
            assert!(doc.has_tester_content(), "review {leaf}");
        }
    }

    /// The pipeline pre-fills these answers in generated documents, so a set
    /// one must not read as tester input.
    #[test]
    fn has_tester_content_false_for_the_pipeline_filled_review_answers() {
        for leaf in [
            "new_version_or_package",
            "all_tracked_issues_documented",
            "untracked_changes",
            "test_suite_present",
            "test_suite_sufficient",
            "test_suite_passed",
        ] {
            let doc: ReportDocument = with_review_leaf(leaf, "true").parse().unwrap();
            assert!(!doc.has_tester_content(), "review {leaf}");
        }
    }

    /// `testing.openqa` alone is never evidence of tester content — the
    /// pipeline pre-fills it in every freshly generated document.
    #[test]
    fn has_tester_content_false_for_openqa_only() {
        let raw = bare_document("x").replace(
            "\"issues\": {}, \"testing\": {}",
            "\"issues\": {}, \"testing\": {\"openqa\": {}}",
        );
        assert!(!raw.parse::<ReportDocument>().unwrap().has_tester_content());
    }

    /// The logs for an item at `/people/testers/0` the round trip changed
    /// beyond its unknown keys, so content pairing finds it no twin.
    fn unpaired_tester_logs(item: Value) -> String {
        let original = serde_json::json!({"people": {"testers": [item, {"name": "gone"}]}});
        let round_tripped = serde_json::json!({"people": {"testers": [{"name": "other"}]}});
        super::log_capture::capture_logs(|| log_dropped_keys(&original, &round_tripped))
    }

    #[test]
    fn an_unpaired_list_entry_is_logged_at_debug() {
        let logs = unpaired_tester_logs(serde_json::json!({"name": "t1", "zz": 1}));

        let unmatched: Vec<&str> = logs
            .lines()
            .filter(|l| l.contains("no content twin"))
            .collect();
        assert_eq!(unmatched.len(), 2, "{logs}");
        assert!(
            unmatched
                .iter()
                .all(|l| l.starts_with("DEBUG ") && !l.contains("pointer=/people/testers/0 ")),
            "{logs}"
        );
        assert!(
            unmatched[0].contains("pointer=/people/testers/0/zz "),
            "{logs}"
        );
        assert!(
            unmatched[1].contains("pointer=/people/testers/1 "),
            "{logs}"
        );
        assert!(!logs.contains("not modelled"), "{logs}");
    }

    #[test]
    fn an_unpaired_entry_key_is_logged_on_one_bounded_line() {
        let key = format!("{}\n\u{1b}[31m{}", "k".repeat(150), "j".repeat(150));
        let logs = unpaired_tester_logs(serde_json::json!({"name": "t1", key: 1}));

        let line = logs
            .lines()
            .find(|l| l.contains("/people/testers/0/"))
            .unwrap_or_else(|| panic!("{logs}"));
        assert!(line.contains(crate::sanitize::TRUNCATION_MARK), "{logs}");
        assert!(
            !line.contains('\u{1b}') && !line.contains(&"j".repeat(150)),
            "{logs}"
        );
        assert_eq!(logs.lines().count(), 2, "{logs}");
    }

    /// An unpaired entry whose same-index re-serialised entry is paired with
    /// another one is logged by its own pointer: diffing it against that
    /// entry would report keys that are not lost.
    #[test]
    fn an_unpaired_entry_whose_index_twin_is_paired_elsewhere_is_logged_whole() {
        let original =
            serde_json::json!({"people": {"testers": [{"name": "a"}, {"name": "b", "zz": 1}]}});
        let round_tripped =
            serde_json::json!({"people": {"testers": [{"name": "c"}, {"name": "a"}]}});
        let logs = super::log_capture::capture_logs(|| log_dropped_keys(&original, &round_tripped));

        assert!(
            logs.starts_with("DEBUG ")
                && logs.contains("no content twin")
                && logs.contains("pointer=/people/testers/1 "),
            "{logs}"
        );
        assert!(!logs.contains("/people/testers/1/"), "{logs}");
        assert_eq!(logs.lines().count(), 1, "{logs}");
    }
}
