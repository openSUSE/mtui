//! Sections of a [`ReportDocument`]: the named top-level slices a tester reads
//! and edits, the completeness walk over them, and validated writes.
//!
//! A write never mutates in place: it splices the new value into a serialised
//! copy, re-parses the whole candidate, and only then hands back the new
//! document, so a rejected write leaves the caller's document untouched.

use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

use serde::Serialize;
use serde_json::Value;
use thiserror::Error;

use super::patch::PatchError;
use crate::sanitize::{MESSAGE_LIMIT, POINTER_LIMIT, QUOTE_LIMIT, one_line, one_line_list};

use super::{
    DocumentError, Issue, IssueKey, IssueKeyParseError, NewIssue, NotAFiledBugId, ReportDocument,
    Req,
    control::{self, ControlChar},
    dropped_pointers, policy, project_new_issues,
};

/// A top-level section of the report document.
///
/// Not every top-level key is a section: `schema_version`, `id`, `kind`,
/// `workflow` and `generated_at` are identity and provenance, not content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Section {
    Verdict,
    Comment,
    People,
    Update,
    Install,
    Issues,
    NewIssues,
    Testing,
    Review,
}

impl Section {
    /// Every section, in the server's listing order.
    pub const ALL: [Self; 9] = [
        Self::Verdict,
        Self::Comment,
        Self::People,
        Self::Update,
        Self::Install,
        Self::Issues,
        Self::NewIssues,
        Self::Testing,
        Self::Review,
    ];

    /// The section's document key.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Verdict => "verdict",
            Self::Comment => "comment",
            Self::People => "people",
            Self::Update => "update",
            Self::Install => "install",
            Self::Issues => "issues",
            Self::NewIssues => "new_issues",
            Self::Testing => "testing",
            Self::Review => "review",
        }
    }

    /// Whether a tester may write this section. `update` and `install` are
    /// owned by the pipeline and feed derived report state, so they are
    /// read-only here.
    #[must_use]
    pub const fn is_tester_writable(self) -> bool {
        !matches!(self, Self::Update | Self::Install)
    }

    /// Whether the whole section may be `null`, i.e. unanswered.
    #[must_use]
    pub const fn is_nullable(self) -> bool {
        matches!(self, Self::Verdict | Self::Comment)
    }
}

impl fmt::Display for Section {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Error returned when a string names no [`Section`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error(
    "unknown section {:?}; valid sections: {}",
    one_line(.raw, Some(QUOTE_LIMIT)),
    Section::ALL.map(Section::as_str).join(", ")
)]
pub struct UnknownSectionError {
    raw: String,
}

impl FromStr for Section {
    type Err = UnknownSectionError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|section| section.as_str() == s)
            .ok_or_else(|| UnknownSectionError { raw: s.to_owned() })
    }
}

/// One row of [`ReportDocument::section_summaries`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SectionSummary {
    pub name: &'static str,
    /// Byte length of the section's compact JSON. Advisory: another
    /// implementation may count escapes differently.
    pub size: usize,
    /// Whether the section still holds a `null` leaf.
    pub has_unanswered: bool,
}

/// Result of [`ReportDocument::completeness`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Completeness {
    pub complete: bool,
    /// RFC 6901 pointer of every `null` leaf in the document.
    pub unfilled: Vec<String>,
}

/// Why a section or issue write was refused. The document is unchanged in
/// every case.
#[derive(Debug, Error)]
pub enum SectionWriteError {
    #[error("section {0} is pipeline-owned and read-only")]
    ReadOnly(Section),
    #[error("section {0} is not present in this report")]
    Absent(Section),
    #[error(
        "value does not fit the report schema: {}",
        one_line(&.0.to_string(), Some(MESSAGE_LIMIT))
    )]
    Invalid(#[source] DocumentError),
    #[error(
        "value carries keys the schema does not allow: {}",
        one_line_list(.0, POINTER_LIMIT)
    )]
    Dropped(Vec<String>),
    #[error(
        "issues write must keep the same keys (added: [{}], removed: [{}]); \
         use report_issue_write to change one entry",
        one_line_list(.added, QUOTE_LIMIT),
        one_line_list(.removed, QUOTE_LIMIT)
    )]
    IssueKeysChanged {
        added: Vec<String>,
        removed: Vec<String>,
    },
    #[error("no issue {:?} in this report", one_line(.0, Some(QUOTE_LIMIT)))]
    UnknownIssue(String),
    #[error(
        "issue {:?} is not tester-filed (`new: true`); use report_issue_write to edit it",
        one_line(.0, Some(QUOTE_LIMIT))
    )]
    NotNewIssue(String),
    #[error(
        "new_issues entries clash with a pipeline issue or repeat an id at: {}",
        one_line_list(.pointers, POINTER_LIMIT)
    )]
    NewIssueConflict { pointers: Vec<String> },
    #[error(transparent)]
    BadIssueKey(#[from] IssueKeyParseError),
    #[error(transparent)]
    NotAFiledBugId(#[from] NotAFiledBugId),
    #[error("{}: {reason}", one_line(.pointer, Some(POINTER_LIMIT)))]
    Field {
        pointer: String,
        reason: FieldRefusal,
    },
    #[error(
        "{0} is a control character, which makes the report unreadable on TeReGen; \
         text may hold tab, newline and carriage return, no other C0 control"
    )]
    ControlCharacter(ControlChar),
}

/// Why [`ReportDocument::with_field`] refused a pointer before validating.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum FieldRefusal {
    #[error("not an RFC 6901 pointer")]
    NotAPointer,
    #[error("names no section of the report")]
    NoSection,
    #[error("not a field: it holds fields, so address one of them")]
    NotAField,
    #[error("read-only: the pipeline or export owns it, and the report editor shows it read-only")]
    ReadOnly,
    #[error("a tester-filed bug; change it under /new_issues or with report_new_issue_write")]
    FiledBug,
    #[error("{0} cannot be created by hand; export builds it")]
    NotCreatable(&'static str),
    #[error("not present in this report")]
    Absent,
}

/// RFC 6901 pointer of every `null` leaf under `value`, each prefixed with
/// `prefix`. A root `null` yields `prefix` itself; object keys are visited in
/// sorted order and escaped (`~`→`~0`, `/`→`~1`).
#[must_use]
pub fn null_pointers(value: &Value, prefix: &str) -> Vec<String> {
    let mut out = Vec::new();
    collect_nulls(value, &mut prefix.to_owned(), &mut out);
    out
}

fn collect_nulls(value: &Value, path: &mut String, out: &mut Vec<String>) {
    match value {
        Value::Null => out.push(path.clone()),
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for key in keys {
                let mark = path.len();
                path.push('/');
                path.push_str(&super::escape_token(key));
                collect_nulls(&map[key], path, out);
                path.truncate(mark);
            }
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                let mark = path.len();
                path.push('/');
                path.push_str(&index.to_string());
                collect_nulls(item, path, out);
                path.truncate(mark);
            }
        }
        _ => {}
    }
}

impl ReportDocument {
    fn to_value(&self) -> Value {
        serde_json::to_value(self).expect("ReportDocument always serializes")
    }

    /// The document as JSON without the tester-filed issues, which start out
    /// unanswered by design and so never count as unfilled.
    fn answerable(&self) -> Value {
        let mut value = self.to_value();
        if let Some(issues) = value.get_mut("issues").and_then(Value::as_object_mut) {
            issues.retain(|_, issue| issue.get("new") != Some(&Value::Bool(true)));
        }
        value
    }

    /// The JSON of one section, or `None` when this document lacks it
    /// (`review` on a `pi` report).
    #[must_use]
    pub fn section(&self, section: Section) -> Option<Value> {
        match section {
            Section::Verdict => Some(serialize_section(&self.verdict)),
            Section::Comment => Some(serialize_section(&self.comment)),
            Section::People => Some(serialize_section(&self.people)),
            Section::Update => Some(serialize_section(&self.update)),
            Section::Install => Some(serialize_section(&self.install)),
            Section::Issues => Some(serialize_section(&self.issues)),
            Section::NewIssues => self.new_issues.as_ref().map(serialize_section),
            Section::Testing => Some(serialize_section(&self.testing)),
            Section::Review => self.review.as_ref().map(serialize_section),
        }
    }

    /// One summary per section this document has, in [`Section::ALL`] order.
    #[must_use]
    pub fn section_summaries(&self) -> Vec<SectionSummary> {
        let Value::Object(map) = self.to_value() else {
            return Vec::new();
        };
        let answerable = self.answerable();
        Section::ALL
            .into_iter()
            .filter_map(|section| {
                let value = map.get(section.as_str())?;
                let unanswered = answerable
                    .get(section.as_str())
                    .is_some_and(|v| !null_pointers(v, "").is_empty());
                Some(SectionSummary {
                    name: section.as_str(),
                    size: serde_json::to_vec(value).map_or(0, |bytes| bytes.len()),
                    has_unanswered: unanswered,
                })
            })
            .collect()
    }

    /// Every `null` leaf across the whole document.
    #[must_use]
    pub fn completeness(&self) -> Completeness {
        let unfilled = null_pointers(&self.answerable(), "");
        Completeness {
            complete: unfilled.is_empty(),
            unfilled,
        }
    }

    /// A copy of this document with `section` replaced by `value`.
    ///
    /// # Errors
    ///
    /// Refused when the section is read-only or absent, when an `issues`
    /// write adds or drops a key, when the candidate no longer parses as a
    /// [`ReportDocument`], when it carries keys the schema drops, or when it
    /// newly writes a C0 control character other than tab, newline or carriage
    /// return.
    pub fn with_section(&self, section: Section, value: Value) -> Result<Self, SectionWriteError> {
        if !section.is_tester_writable() {
            return Err(SectionWriteError::ReadOnly(section));
        }
        let mut candidate = self.to_value();
        let Some(map) = candidate.as_object_mut() else {
            return Err(SectionWriteError::Absent(section));
        };
        let Some(current) = map.get(section.as_str()) else {
            return Err(SectionWriteError::Absent(section));
        };
        if section == Section::Issues {
            check_issue_keys(current, &value)?;
        }
        if let Some(found) =
            control::first_written(&value, Some(current), &format!("/{}", section.as_str()))
        {
            return Err(SectionWriteError::ControlCharacter(found));
        }
        map.insert(section.as_str().to_owned(), value);
        let mut document = validated(candidate)?;
        if section == Section::Issues {
            self.keep_filed(&mut document);
        }
        if section == Section::NewIssues {
            let items = document.new_issues.clone().unwrap_or_default();
            document.fold_new_issues(&items)?;
        }
        document.sync_new_issues();
        Ok(document)
    }

    /// A copy of this document with the existing issue `issue_id` replaced by
    /// `value`. A tester-filed issue stays filed when `value` leaves `new` out.
    ///
    /// # Errors
    ///
    /// Refused when `issue_id` is malformed or names no issue in this
    /// document, or for the same validation reasons as
    /// [`with_section`](Self::with_section).
    pub fn with_issue(&self, issue_id: &str, value: Value) -> Result<Self, SectionWriteError> {
        let key: IssueKey = issue_id.parse()?;
        if !self.issues.contains_key(&key) {
            return Err(SectionWriteError::UnknownIssue(issue_id.to_owned()));
        }
        let mut candidate = self.to_value();
        if let Some(issues) = candidate.get_mut("issues").and_then(Value::as_object_mut) {
            let at = format!("/issues/{}", super::escape_token(key.as_str()));
            if let Some(found) = control::first_written(&value, issues.get(key.as_str()), &at) {
                return Err(SectionWriteError::ControlCharacter(found));
            }
            issues.insert(key.as_str().to_owned(), value);
        }
        let mut document = validated(candidate)?;
        self.keep_filed(&mut document);
        document.sync_new_issues();
        Ok(document)
    }

    /// A copy of this document with the tester-filed issue `issue_id` created
    /// or, when it already is one, given `title` and `comment`. The entry's
    /// reproducer, status, severity and L3 record are kept; an empty comment
    /// is stored as none.
    ///
    /// # Errors
    ///
    /// Refused when `issue_id` is malformed or names a pipeline issue, when
    /// it would file a new bug under an id that fails
    /// [`IssueKey::check_filable`], or when it newly writes a C0 control
    /// character other than tab, newline or carriage return.
    pub fn with_new_issue(
        &self,
        issue_id: &str,
        title: &str,
        comment: Option<&str>,
    ) -> Result<Self, SectionWriteError> {
        let key: IssueKey = issue_id.parse()?;
        let comment = Req(comment.filter(|c| !c.is_empty()).map(str::to_owned));
        let at = format!("/issues/{}", super::escape_token(key.as_str()));
        let stored = self
            .issues
            .get(&key)
            .map(|i| serde_json::json!({"title": &i.title, "comment": i.comment.as_deref()}));
        let written = serde_json::json!({"title": title, "comment": comment.as_deref()});
        if let Some(found) = control::first_written(&written, stored.as_ref(), &at) {
            return Err(SectionWriteError::ControlCharacter(found));
        }
        let mut document = self.clone();
        match document.issues.get_mut(&key) {
            Some(issue) if issue.new != Some(true) => {
                return Err(SectionWriteError::NotNewIssue(issue_id.to_owned()));
            }
            Some(issue) => {
                title.clone_into(&mut issue.title);
                issue.comment = comment;
            }
            None => {
                key.check_filable()?;
                document.issues.insert(
                    key,
                    Issue {
                        title: title.to_owned(),
                        severity: None,
                        new: Some(true),
                        reproducer: Req(None),
                        status: Req(None),
                        comment,
                        l3: None,
                    },
                );
            }
        }
        document.sync_new_issues();
        Ok(document)
    }

    /// A copy of this document without the tester-filed issue `issue_id`.
    ///
    /// # Errors
    ///
    /// Refused when `issue_id` is malformed, names no issue, or names a
    /// pipeline issue.
    pub fn without_new_issue(&self, issue_id: &str) -> Result<Self, SectionWriteError> {
        let key: IssueKey = issue_id.parse()?;
        match self.issues.get(&key) {
            None => return Err(SectionWriteError::UnknownIssue(issue_id.to_owned())),
            Some(issue) if issue.new != Some(true) => {
                return Err(SectionWriteError::NotNewIssue(issue_id.to_owned()));
            }
            Some(_) => {}
        }
        let mut document = self.clone();
        document.issues.remove(&key);
        document.sync_new_issues();
        Ok(document)
    }

    /// A copy of this document with the leaf at the RFC 6901 `pointer` set to
    /// `value`, the rest of its section kept as it is. An absent
    /// [creatable](policy::is_creatable_root) subtree above the leaf is first
    /// created with its required keys `null`.
    ///
    /// # Errors
    ///
    /// Refused when `pointer` names no section, is not
    /// [editable](policy::is_editable), lies under an issue listed in
    /// `new_issues` or under a subtree that cannot be created, or is not
    /// present in this report; and for the same validation reasons as
    /// [`with_section`](Self::with_section), which the changed section goes
    /// through.
    pub fn with_field(&self, pointer: &str, value: Value) -> Result<Self, SectionWriteError> {
        let refused = |reason| SectionWriteError::Field {
            pointer: pointer.to_owned(),
            reason,
        };
        let mut candidate = self.to_value();
        let section = field_section(&candidate, pointer)?;
        for &root in policy::CREATABLE_ROOTS {
            if pointer.starts_with(&format!("{root}/")) && candidate.pointer(root).is_none() {
                let skeleton = policy::creatable_skeleton(root)
                    .ok_or_else(|| refused(FieldRefusal::NotCreatable(root)))?;
                let (parent, key) = root.rsplit_once('/').unwrap_or_default();
                candidate
                    .pointer_mut(parent)
                    .and_then(Value::as_object_mut)
                    .ok_or_else(|| refused(FieldRefusal::Absent))?
                    .insert(key.to_owned(), skeleton);
            }
        }
        // An optional leaf cleared to null is not serialised; setting it again re-adds it.
        if candidate.pointer(pointer).is_none()
            && let Some((parent, key)) = pointer.rsplit_once('/')
            && let Some(map) = candidate.pointer_mut(parent).and_then(Value::as_object_mut)
        {
            map.insert(key.replace("~1", "/").replace("~0", "~"), Value::Null);
        }
        let slot = candidate
            .pointer_mut(pointer)
            .ok_or_else(|| refused(FieldRefusal::Absent))?;
        *slot = value;
        let section_value = candidate
            .get(section.as_str())
            .cloned()
            .ok_or(SectionWriteError::Absent(section))?;
        self.with_section(section, section_value)
    }

    /// The document with the text at `pointer` replaced by what `patch`
    /// makes of it, refused for the same reasons as
    /// [`with_field`](Self::with_field), and before `patch` runs when the
    /// field is not editable or holds no text.
    ///
    /// # Errors
    /// [`PatchError::NotText`] for a field holding no text, else what
    /// `patch` or [`with_field`](Self::with_field) refuses.
    pub fn with_field_patched<T>(
        &self,
        pointer: &str,
        patch: impl FnOnce(&str) -> Result<(String, T), PatchError>,
    ) -> Result<(Self, T), PatchError> {
        let value = self.to_value();
        field_section(&value, pointer)?;
        let stored = value
            .pointer(pointer)
            .and_then(Value::as_str)
            .ok_or_else(|| PatchError::NotText {
                pointer: pointer.to_owned(),
            })?;
        let (text, out) = patch(stored)?;
        Ok((self.with_field(pointer, Value::String(text))?, out))
    }

    /// Keeps `new: true` on each issue this document has filed whose rewrite
    /// in `document` left it out, so answering a filed bug does not demote it.
    fn keep_filed(&self, document: &mut ReportDocument) {
        for (key, issue) in &mut document.issues {
            if issue.new.is_none() && self.issues.get(key).is_some_and(|i| i.new == Some(true)) {
                issue.new = Some(true);
            }
        }
    }

    /// Replaces the `new: true` issues with `items`, as the server does when
    /// `items` differs from its stored view: an entry already there keeps its
    /// reproducer, status, severity and L3 record, and only title and comment
    /// come from the item. A new entry's id must pass [`IssueKey::check_filable`].
    fn fold_new_issues(&mut self, items: &[NewIssue]) -> Result<(), SectionWriteError> {
        if items == project_new_issues(&self.issues) {
            return Ok(());
        }
        let mut old = Vec::new();
        self.issues.retain(|key, issue| {
            let new = issue.new == Some(true);
            if new {
                old.push((key.clone(), issue.clone()));
            }
            !new
        });
        let mut pointers = Vec::new();
        for (i, item) in items.iter().enumerate() {
            if self.issues.contains_key(&item.id) {
                pointers.push(format!("/new_issues/{i}/id"));
                continue;
            }
            let filed = old.iter().find(|(key, _)| *key == item.id);
            if filed.is_none() {
                item.id.check_filable()?;
            }
            let mut issue = filed.map_or_else(
                || Issue {
                    title: String::new(),
                    severity: None,
                    new: Some(true),
                    reproducer: Req(None),
                    status: Req(None),
                    comment: Req(None),
                    l3: None,
                },
                |(_, issue)| issue.clone(),
            );
            item.title.clone_into(&mut issue.title);
            issue.comment = Req(item.comment.clone().filter(|c| !c.is_empty()));
            self.issues.insert(item.id.clone(), issue);
        }
        if pointers.is_empty() {
            Ok(())
        } else {
            Err(SectionWriteError::NewIssueConflict { pointers })
        }
    }
}

fn serialize_section<T: Serialize>(field: &T) -> Value {
    serde_json::to_value(field).expect("report document fields always serialize")
}

fn check_issue_keys(current: &Value, proposed: &Value) -> Result<(), SectionWriteError> {
    let (Some(current), Some(proposed)) = (current.as_object(), proposed.as_object()) else {
        return Ok(());
    };
    let old: BTreeSet<&String> = current.keys().collect();
    let new: BTreeSet<&String> = proposed.keys().collect();
    let added: Vec<String> = new.difference(&old).map(|k| (*k).clone()).collect();
    let removed: Vec<String> = old.difference(&new).map(|k| (*k).clone()).collect();
    if added.is_empty() && removed.is_empty() {
        Ok(())
    } else {
        Err(SectionWriteError::IssueKeysChanged { added, removed })
    }
}

/// The section of the field `pointer` names in `document`, refused unless
/// a tester may edit it.
fn field_section(document: &Value, pointer: &str) -> Result<Section, SectionWriteError> {
    let refused = |reason| SectionWriteError::Field {
        pointer: pointer.to_owned(),
        reason,
    };
    if pointer.is_empty() {
        return Err(refused(FieldRefusal::NotAField));
    }
    let token = pointer
        .strip_prefix('/')
        .map(|rest| rest.split('/').next().unwrap_or_default())
        .ok_or_else(|| refused(FieldRefusal::NotAPointer))?;
    let section: Section = token
        .parse()
        .map_err(|_| refused(FieldRefusal::NoSection))?;
    if !policy::is_editable(pointer) {
        return Err(refused(if policy::is_editable_parent(pointer) {
            FieldRefusal::NotAField
        } else {
            FieldRefusal::ReadOnly
        }));
    }
    // As in the editor: without a `new_issues` list a filed bug is edited in place.
    if document.get("new_issues").is_some()
        && let Some(issue) = issue_entry(pointer).and_then(|entry| document.pointer(&entry))
        && policy::is_hidden_entry("/issues", issue)
    {
        return Err(refused(FieldRefusal::FiledBug));
    }
    Ok(section)
}

/// `/issues/<key>` when `pointer` lies under one entry of `issues`.
fn issue_entry(pointer: &str) -> Option<String> {
    let key = pointer.strip_prefix("/issues/")?.split('/').next()?;
    Some(format!("/issues/{key}"))
}

fn is_new_issue_comment(pointer: &str) -> bool {
    pointer
        .strip_prefix("/new_issues/")
        .and_then(|rest| rest.strip_suffix("/comment"))
        .is_some_and(|index| !index.is_empty() && index.bytes().all(|b| b.is_ascii_digit()))
}

fn validated(candidate: Value) -> Result<ReportDocument, SectionWriteError> {
    let document: ReportDocument = serde_path_to_error::deserialize(&candidate)
        .map_err(|e| SectionWriteError::Invalid(DocumentError::from(e)))?;
    // The schema allows `comment: null` on a new issue and the server stores
    // it as no comment, so the model dropping it is not a lost key.
    let dropped: Vec<String> = dropped_pointers(&candidate, &document.to_value())
        .into_iter()
        .filter(|pointer| !is_new_issue_comment(pointer))
        .collect();
    if dropped.is_empty() {
        Ok(document)
    } else {
        Err(SectionWriteError::Dropped(dropped))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::fixtures::{
        MAINTENANCE_ADDON, MAINTENANCE_NEW_ISSUES, MAINTENANCE_OBS, MAINTENANCE_OPENQA_L3, MAXIMAL,
        PI, SLFO_GITEA,
    };

    fn doc(raw: &str) -> ReportDocument {
        raw.parse().expect("fixture parses")
    }

    fn section_of(doc: &ReportDocument, section: Section) -> Value {
        doc.section(section).expect("section present")
    }

    // --- Section ---

    #[test]
    fn section_names_round_trip_and_are_case_sensitive() {
        for section in Section::ALL {
            assert_eq!(section.as_str().parse::<Section>().unwrap(), section);
        }
        let err = "Verdict".parse::<Section>().unwrap_err().to_string();
        assert!(err.contains("\"Verdict\""), "{err}");
        assert!(err.contains("verdict, comment, people"), "{err}");
    }

    #[test]
    fn only_update_and_install_are_read_only() {
        let read_only: Vec<_> = Section::ALL
            .into_iter()
            .filter(|s| !s.is_tester_writable())
            .collect();
        assert_eq!(read_only, [Section::Update, Section::Install]);
    }

    fn admits_null(schema: &Value, spec: &Value) -> bool {
        if let Some(target) = spec.get("$ref").and_then(Value::as_str) {
            let target = schema
                .pointer(target.trim_start_matches('#'))
                .expect("$ref resolves");
            return admits_null(schema, target);
        }
        let typed = match spec.get("type") {
            Some(Value::String(t)) => t == "null",
            Some(Value::Array(types)) => types.contains(&json!("null")),
            _ => false,
        };
        let listed = spec
            .get("enum")
            .and_then(Value::as_array)
            .is_some_and(|values| values.contains(&Value::Null));
        let arm = ["anyOf", "oneOf"]
            .into_iter()
            .filter_map(|key| spec.get(key).and_then(Value::as_array))
            .flatten()
            .any(|arm| admits_null(schema, arm));
        typed || listed || arm
    }

    #[test]
    fn a_section_is_nullable_exactly_where_the_schema_admits_null() {
        let schema: Value = serde_json::from_str(crate::report_document::SCHEMA_JSON).unwrap();
        for section in Section::ALL {
            let spec = &schema["properties"][section.as_str()];
            assert!(spec.is_object(), "{section} is a schema property");
            assert_eq!(
                section.is_nullable(),
                admits_null(&schema, spec),
                "{section}"
            );
        }
        let nullable: Vec<_> = Section::ALL
            .into_iter()
            .filter(|s| s.is_nullable())
            .collect();
        assert_eq!(nullable, [Section::Verdict, Section::Comment]);
    }

    const ALL_FIXTURES: [(&str, &str); 7] = [
        ("maintenance_new_issues", MAINTENANCE_NEW_ISSUES),
        ("maintenance_obs", MAINTENANCE_OBS),
        ("maintenance_addon", MAINTENANCE_ADDON),
        ("maintenance_openqa_l3", MAINTENANCE_OPENQA_L3),
        ("slfo_gitea", SLFO_GITEA),
        ("maximal", MAXIMAL),
        ("pi", PI),
    ];

    // --- section ---

    #[test]
    fn section_equals_the_key_of_the_serialized_document() {
        for (name, raw) in ALL_FIXTURES {
            let doc = doc(raw);
            let whole = serde_json::to_value(&doc).unwrap();
            let whole = whole.as_object().unwrap();
            for section in Section::ALL {
                let expected = whole.get(section.as_str()).cloned();
                let got = doc.section(section);
                assert_eq!(got, expected, "{name}/{section}");
                assert_eq!(
                    got.map(|v| serde_json::to_vec(&v).unwrap()),
                    expected.map(|v| serde_json::to_vec(&v).unwrap()),
                    "{name}/{section} bytes"
                );
            }
        }
    }

    #[test]
    fn reading_a_section_leaves_the_document_untouched() {
        let doc = doc(MAXIMAL);
        let before = serde_json::to_vec(&doc).unwrap();
        for section in Section::ALL {
            let _ = doc.section(section);
        }
        assert_eq!(serde_json::to_vec(&doc).unwrap(), before);
    }

    #[test]
    fn unanswered_required_leaves_are_present_sections_holding_null() {
        let obs = doc(MAINTENANCE_OBS);
        assert_eq!(obs.section(Section::Verdict), Some(Value::Null));
        assert_eq!(obs.section(Section::Comment), Some(Value::Null));
    }

    #[test]
    fn review_is_absent_on_pi_and_present_on_maintenance() {
        assert_eq!(doc(PI).section(Section::Review), None);
        assert!(
            doc(MAINTENANCE_OBS)
                .section(Section::Review)
                .is_some_and(|v| v.is_object())
        );
    }

    #[test]
    fn every_section_selects_its_own_field() {
        let doc = doc(MAXIMAL);
        let values: Vec<(Section, Value)> = Section::ALL
            .into_iter()
            .filter_map(|s| Some((s, doc.section(s)?)))
            .collect();
        for (i, (a, va)) in values.iter().enumerate() {
            for (b, vb) in &values[i + 1..] {
                assert_ne!(va, vb, "{a} and {b} select the same value");
            }
        }
        assert!(matches!(
            section_of(&doc, Section::Verdict),
            Value::String(_)
        ));
        assert!(matches!(
            section_of(&doc, Section::Comment),
            Value::String(_)
        ));
        assert!(section_of(&doc, Section::People).get("reviewer").is_some());
        assert!(section_of(&doc, Section::Testing).is_object());
    }

    // --- null_pointers ---

    #[test]
    fn null_pointers_sorts_keys_and_escapes_tokens() {
        let value = json!({
            "b": null,
            "a": {"z": null, "m~n": null, "x/y": null},
            "list": [1, null, {"k": null}],
            "full": 1,
        });
        assert_eq!(
            null_pointers(&value, ""),
            ["/a/m~0n", "/a/x~1y", "/a/z", "/b", "/list/1", "/list/2/k"]
        );
    }

    #[test]
    fn null_pointers_of_a_root_null_is_the_prefix() {
        assert_eq!(null_pointers(&Value::Null, ""), [""]);
        assert_eq!(null_pointers(&Value::Null, "/verdict"), ["/verdict"]);
        assert!(null_pointers(&json!("x"), "/p").is_empty());
    }

    // --- summaries and completeness ---

    #[test]
    fn a_section_the_document_lacks_is_missing_from_the_summaries() {
        let pi = doc(PI);
        assert!(pi.section(Section::Review).is_none());
        let names: Vec<_> = pi.section_summaries().iter().map(|s| s.name).collect();
        assert_eq!(
            names,
            [
                "verdict", "comment", "people", "update", "install", "issues", "testing"
            ]
        );
    }

    #[test]
    fn summaries_report_size_and_unanswered_per_section() {
        let obs = doc(MAINTENANCE_OBS);
        let rows = obs.section_summaries();
        assert_eq!(rows.len(), 8);
        for row in &rows {
            let section: Section = row.name.parse().unwrap();
            let value = section_of(&obs, section);
            assert_eq!(row.size, serde_json::to_vec(&value).unwrap().len());
            assert_eq!(row.has_unanswered, !null_pointers(&value, "").is_empty());
        }
        let unanswered: Vec<_> = rows
            .iter()
            .filter(|r| r.has_unanswered)
            .map(|r| r.name)
            .collect();
        assert_eq!(
            unanswered,
            ["verdict", "comment", "people", "issues", "review"]
        );
    }

    #[test]
    fn completeness_lists_every_null_leaf_in_sorted_key_order() {
        let obs = doc(MAINTENANCE_OBS);
        let got = obs.completeness();
        assert!(!got.complete);
        assert_eq!(
            got.unfilled,
            [
                "/comment",
                "/issues/bnc#1276308/comment",
                "/issues/bnc#1276308/reproducer",
                "/issues/bnc#1276308/status",
                "/people/reviewer/name",
                "/review/build_log/comment",
                "/review/build_log/test_suite_sufficient",
                "/review/source/comment",
                "/review/source/untracked_changes",
                "/verdict",
            ]
        );
    }

    #[test]
    fn a_document_with_no_null_leaf_is_complete() {
        let got = doc(MAXIMAL).completeness();
        assert!(got.complete, "{:?}", got.unfilled);
        assert!(got.unfilled.is_empty());
    }

    // --- with_section ---

    #[test]
    fn a_valid_testing_write_changes_only_that_section() {
        let before = doc(MAINTENANCE_OBS);
        let value =
            json!({"an_extra_key": "kept", "regression": {"verdict": "PASSED", "comment": null}});
        let after = before
            .with_section(Section::Testing, value.clone())
            .unwrap();

        assert_eq!(section_of(&after, Section::Testing), value);
        for section in Section::ALL.into_iter().filter(|s| *s != Section::Testing) {
            assert_eq!(
                serde_json::to_vec(&after.section(section)).unwrap(),
                serde_json::to_vec(&before.section(section)).unwrap(),
                "{section} changed"
            );
        }
    }

    #[test]
    fn a_scalar_section_write_lands() {
        let after = doc(MAINTENANCE_OBS)
            .with_section(Section::Verdict, json!("FAILED"))
            .unwrap();
        assert_eq!(section_of(&after, Section::Verdict), json!("FAILED"));
    }

    #[test]
    fn pipeline_owned_sections_are_read_only() {
        let obs = doc(MAINTENANCE_OBS);
        for section in [Section::Update, Section::Install] {
            let current = section_of(&obs, section);
            let err = obs.with_section(section, current).unwrap_err();
            assert!(
                matches!(err, SectionWriteError::ReadOnly(s) if s == section),
                "{err}"
            );
        }
    }

    #[test]
    fn a_section_absent_from_the_document_cannot_be_written() {
        let err = doc(PI)
            .with_section(Section::Review, json!({}))
            .unwrap_err();
        assert!(
            matches!(err, SectionWriteError::Absent(Section::Review)),
            "{err}"
        );
    }

    #[test]
    fn a_value_outside_the_enum_is_invalid_and_names_its_pointer() {
        let err = doc(MAINTENANCE_OBS)
            .with_section(Section::Verdict, json!("MAYBE"))
            .unwrap_err();
        match err {
            SectionWriteError::Invalid(e) => assert_eq!(e.pointer, "/verdict"),
            other => panic!("expected Invalid, got {other}"),
        }
    }

    #[test]
    fn an_unknown_key_in_a_closed_object_is_dropped_and_refused() {
        let mut people = section_of(&doc(MAINTENANCE_OBS), Section::People);
        people["reviewer"]["bogus"] = json!(1);
        let err = doc(MAINTENANCE_OBS)
            .with_section(Section::People, people)
            .unwrap_err();
        match err {
            SectionWriteError::Dropped(pointers) => {
                assert_eq!(pointers, ["/people/reviewer/bogus"]);
            }
            other => panic!("expected Dropped, got {other}"),
        }
    }

    #[test]
    fn an_unknown_key_in_the_open_testing_object_is_preserved() {
        let after = doc(MAINTENANCE_OBS)
            .with_section(Section::Testing, json!({"brand_new": [1, 2]}))
            .unwrap();
        assert_eq!(
            section_of(&after, Section::Testing),
            json!({"brand_new": [1, 2]})
        );
    }

    #[test]
    fn null_on_an_optional_field_is_dropped_and_refused() {
        let obs = doc(MAINTENANCE_OBS);
        let mut issues = section_of(&obs, Section::Issues);
        issues["bnc#1276308"]["severity"] = Value::Null;
        let err = obs.with_section(Section::Issues, issues).unwrap_err();
        match err {
            SectionWriteError::Dropped(pointers) => {
                assert_eq!(pointers, ["/issues/bnc#1276308/severity"]);
            }
            other => panic!("expected Dropped, got {other}"),
        }
    }

    #[test]
    fn an_issues_write_that_adds_or_drops_a_key_is_refused() {
        let obs = doc(MAINTENANCE_OBS);
        let mut added = section_of(&obs, Section::Issues);
        added["bsc#1"] = added["bnc#1276308"].clone();
        match obs.with_section(Section::Issues, added).unwrap_err() {
            SectionWriteError::IssueKeysChanged { added, removed } => {
                assert_eq!(added, ["bsc#1"]);
                assert!(removed.is_empty());
            }
            other => panic!("expected IssueKeysChanged, got {other}"),
        }

        match obs.with_section(Section::Issues, json!({})).unwrap_err() {
            SectionWriteError::IssueKeysChanged { added, removed } => {
                assert!(added.is_empty());
                assert_eq!(removed, ["bnc#1276308"]);
            }
            other => panic!("expected IssueKeysChanged, got {other}"),
        }
    }

    #[test]
    fn a_non_object_issues_write_is_invalid_not_a_key_change() {
        let err = doc(MAINTENANCE_OBS)
            .with_section(Section::Issues, json!([1]))
            .unwrap_err();
        assert!(matches!(err, SectionWriteError::Invalid(_)), "{err}");
    }

    // --- refusal text ---

    const MARK: &str = crate::sanitize::TRUNCATION_MARK;

    fn assert_one_clean_line(text: &str) {
        assert!(!text.contains(['\u{1b}', '\n']), "{text:?}");
    }

    #[test]
    fn a_field_refusal_keeps_the_pointer_on_one_bounded_line() {
        let obs = doc(MAINTENANCE_OBS);
        let forged = obs
            .with_field("/bogus/\u{1b}[2J\nx", json!(1))
            .unwrap_err()
            .to_string();
        assert_one_clean_line(&forged);
        assert_eq!(forged, "/bogus/ x: names no section of the report");

        let long = obs
            .with_field(&format!("/{}", "x".repeat(5000)), json!(1))
            .unwrap_err()
            .to_string();
        assert!(long.contains(MARK), "{long}");
        assert!(long.ends_with("names no section of the report"), "{long}");
        assert!(long.len() < 600, "{}", long.len());
    }

    #[test]
    fn statistics_is_no_section_and_no_field() {
        assert!("statistics".parse::<Section>().is_err());
        let err = doc(MAINTENANCE_OBS)
            .with_field("/statistics/time/wall/total", json!(1))
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "/statistics/time/wall/total: names no section of the report"
        );
    }

    #[test]
    fn an_unknown_section_is_bounded() {
        let err = "x".repeat(5000).parse::<Section>().unwrap_err().to_string();
        assert!(err.contains(MARK), "{err}");
        assert!(err.contains("valid sections: verdict"), "{err}");
        assert!(err.len() < 600, "{}", err.len());
    }

    #[test]
    fn dropped_keys_are_cleaned_and_counted() {
        let mut people = section_of(&doc(MAINTENANCE_OBS), Section::People);
        people["reviewer"]["b\u{9b}2Jad\nkey"] = json!(1);
        for i in 0..11 {
            people["reviewer"][format!("k{i:02}")] = json!(1);
        }
        let err = doc(MAINTENANCE_OBS)
            .with_section(Section::People, people)
            .unwrap_err();
        assert!(matches!(err, SectionWriteError::Dropped(_)), "{err}");
        let text = err.to_string();
        assert_one_clean_line(&text);
        assert!(text.contains("/people/reviewer/bad key"), "{text}");
        assert!(text.ends_with(", and 2 more"), "{text}");
    }

    /// Mutation caught: the control refusal printing its pointer raw.
    #[test]
    fn a_control_refusal_keeps_the_pointer_on_one_bounded_line() {
        let mut people = section_of(&doc(MAINTENANCE_OBS), Section::People);
        let key = format!("\u{1b}[2Jbad\nkey{}", "x".repeat(5000));
        people["reviewer"][key.as_str()] = json!(1);
        let err = doc(MAINTENANCE_OBS)
            .with_section(Section::People, people)
            .unwrap_err();
        assert!(
            matches!(err, SectionWriteError::ControlCharacter(_)),
            "{err}"
        );
        let text = err.to_string();
        assert_one_clean_line(&text);
        assert!(
            text.starts_with("/people/reviewer/\\x1b[2Jbad key"),
            "{text}"
        );
        assert!(text.contains(MARK), "{text}");
        assert!(text.len() < 600, "{}", text.len());
    }

    #[test]
    fn added_issue_keys_are_cleaned() {
        let obs = doc(MAINTENANCE_OBS);
        let mut added = section_of(&obs, Section::Issues);
        added["x\ny"] = added["bnc#1276308"].clone();
        let err = obs.with_section(Section::Issues, added).unwrap_err();
        assert!(
            matches!(err, SectionWriteError::IssueKeysChanged { .. }),
            "{err}"
        );
        let text = err.to_string();
        assert_one_clean_line(&text);
        assert!(text.contains("added: [x y]"), "{text}");
    }

    #[test]
    fn an_unknown_issue_id_is_bounded() {
        let id = format!("bsc#{}", "9".repeat(5000));
        let err = doc(MAINTENANCE_OBS).with_issue(&id, json!({})).unwrap_err();
        assert!(matches!(err, SectionWriteError::UnknownIssue(_)), "{err}");
        let text = err.to_string();
        assert!(text.contains(MARK), "{text}");
        assert!(text.len() < 200, "{}", text.len());
    }

    #[test]
    fn an_invalid_value_is_bounded() {
        let err = doc(MAINTENANCE_OBS)
            .with_section(Section::Verdict, json!("x".repeat(5000)))
            .unwrap_err();
        assert!(matches!(err, SectionWriteError::Invalid(_)), "{err}");
        let text = err.to_string();
        assert!(
            text.starts_with("value does not fit the report schema: /verdict"),
            "{text}"
        );
        assert!(text.contains(MARK), "{text}");
        assert!(text.len() < 600, "{}", text.len());
    }

    // --- with_issue ---

    #[test]
    fn an_unknown_issue_is_refused() {
        let err = doc(MAINTENANCE_OBS)
            .with_issue("bsc#999", json!({}))
            .unwrap_err();
        assert!(
            matches!(err, SectionWriteError::UnknownIssue(ref id) if id == "bsc#999"),
            "{err}"
        );
    }

    #[test]
    fn a_malformed_issue_key_is_refused() {
        let err = doc(MAINTENANCE_OBS)
            .with_issue("cve#1", json!({}))
            .unwrap_err();
        assert!(matches!(err, SectionWriteError::BadIssueKey(_)), "{err}");
    }

    #[test]
    fn a_valid_issue_edit_leaves_the_other_issues_byte_equal() {
        let before = doc(MAXIMAL);
        let key = before.issues.keys().next().unwrap().to_string();
        let mut issue = section_of(&before, Section::Issues)[&key].clone();
        issue["status"] = json!("NOT_FIXED");

        let after = before.with_issue(&key, issue).unwrap();

        assert_eq!(
            section_of(&after, Section::Issues)[&key]["status"],
            json!("NOT_FIXED")
        );
        let (mut a, mut b) = (
            section_of(&after, Section::Issues),
            section_of(&before, Section::Issues),
        );
        a.as_object_mut().unwrap().remove(&key);
        b.as_object_mut().unwrap().remove(&key);
        assert_eq!(
            serde_json::to_vec(&a).unwrap(),
            serde_json::to_vec(&b).unwrap()
        );
    }

    #[test]
    fn an_issue_edit_that_does_not_fit_the_schema_is_refused() {
        let before = doc(MAXIMAL);
        let key = before.issues.keys().next().unwrap().to_string();
        let mut issue = section_of(&before, Section::Issues)[&key].clone();
        issue["status"] = json!("WHATEVER");
        let err = before.with_issue(&key, issue).unwrap_err();
        match err {
            SectionWriteError::Invalid(e) => assert_eq!(e.pointer, format!("/issues/{key}/status")),
            other => panic!("expected Invalid, got {other}"),
        }
    }

    // --- new_issues ---

    fn with_new() -> ReportDocument {
        doc(MAINTENANCE_NEW_ISSUES)
    }

    /// Whatever write produced `doc`, a document carrying `new_issues` keeps
    /// it equal to the projection of `issues`.
    fn assert_view_in_sync(doc: &ReportDocument) {
        assert_eq!(
            doc.new_issues.as_deref(),
            Some(project_new_issues(&doc.issues).as_slice())
        );
    }

    #[test]
    fn a_new_issues_write_adds_the_entry_to_issues() {
        let after = with_new()
            .with_section(
                Section::NewIssues,
                json!([
                    {"id": "bsc#1000", "title": "second", "comment": "c"},
                    {"id": "bsc#999", "title": "regression in foo", "comment": "seen on s390x"},
                ]),
            )
            .unwrap();

        let added = &after.issues[&"bsc#1000".parse::<IssueKey>().unwrap()];
        assert_eq!(added.new, Some(true));
        assert_eq!(added.title, "second");
        assert_eq!(added.comment.0.as_deref(), Some("c"));
        assert_view_in_sync(&after);
        assert_eq!(after.new_issues.as_ref().unwrap().len(), 2);
    }

    #[test]
    fn a_new_issues_write_keeps_the_answers_of_an_entry_it_retitles() {
        let key: IssueKey = "bsc#999".parse().unwrap();
        let mut issue = section_of(&with_new(), Section::Issues)["bsc#999"].clone();
        issue["status"] = json!("FIXED");
        issue["reproducer"] = json!(true);
        let answered = with_new().with_issue("bsc#999", issue).unwrap();

        let after = answered
            .with_section(
                Section::NewIssues,
                json!([{"id": "bsc#999", "title": "retitled"}]),
            )
            .unwrap();

        let kept = &after.issues[&key];
        assert_eq!(kept.title, "retitled");
        assert_eq!(kept.comment.0, None);
        assert_eq!(
            *kept.status,
            Some(crate::report_document::IssueStatus::Fixed)
        );
        assert_eq!(*kept.reproducer, Some(true));
        assert_view_in_sync(&after);
    }

    #[test]
    fn a_new_issues_write_without_an_entry_deletes_it() {
        let after = with_new()
            .with_section(Section::NewIssues, json!([]))
            .unwrap();
        assert!(!after.issues.contains_key(&"bsc#999".parse().unwrap()));
        assert_eq!(after.new_issues, Some(Vec::new()));
        assert_eq!(after.issues.len(), 1);
    }

    #[test]
    fn a_new_issues_write_clashing_with_a_pipeline_issue_or_repeating_an_id_is_refused() {
        let clash = with_new()
            .with_section(
                Section::NewIssues,
                json!([{"id": "bnc#1276308", "title": "x"}]),
            )
            .unwrap_err();
        assert!(
            matches!(&clash, SectionWriteError::NewIssueConflict { pointers } if pointers == &["/new_issues/0/id"]),
            "{clash}"
        );

        let repeat = with_new()
            .with_section(
                Section::NewIssues,
                json!([{"id": "bsc#5", "title": "a"}, {"id": "bsc#5", "title": "b"}]),
            )
            .unwrap_err();
        assert!(
            matches!(&repeat, SectionWriteError::NewIssueConflict { pointers } if pointers == &["/new_issues/1/id"]),
            "{repeat}"
        );
    }

    #[test]
    fn a_new_issues_item_with_a_null_comment_is_accepted_but_an_unknown_key_is_not() {
        let after = with_new()
            .with_section(
                Section::NewIssues,
                json!([{"id": "bsc#999", "title": "t", "comment": null}]),
            )
            .unwrap();
        assert_view_in_sync(&after);

        let err = with_new()
            .with_section(
                Section::NewIssues,
                json!([{"id": "bsc#999", "title": "t", "extra": 1}]),
            )
            .unwrap_err();
        assert!(matches!(err, SectionWriteError::Invalid(_)), "{err}");
    }

    #[test]
    fn new_issues_cannot_be_written_to_a_document_that_never_carried_it() {
        let err = doc(MAINTENANCE_OBS)
            .with_section(Section::NewIssues, json!([]))
            .unwrap_err();
        assert!(
            matches!(err, SectionWriteError::Absent(Section::NewIssues)),
            "{err}"
        );
    }

    /// The server folds a `new_issues` that differs from its stored view, so a
    /// stale copy would silently revert this edit.
    #[test]
    fn editing_a_new_issue_through_issues_re_projects_the_view() {
        let before = with_new();
        let mut issue = section_of(&before, Section::Issues)["bsc#999"].clone();
        issue["comment"] = json!("edited");

        let after = before.with_issue("bsc#999", issue).unwrap();
        assert_view_in_sync(&after);
        assert_eq!(
            after.new_issues.as_ref().unwrap()[0].comment.as_deref(),
            Some("edited")
        );

        let mut issues = section_of(&before, Section::Issues);
        issues["bsc#999"]["title"] = json!("renamed");
        let after = before.with_section(Section::Issues, issues).unwrap();
        assert_view_in_sync(&after);
        assert_eq!(after.new_issues.as_ref().unwrap()[0].title, "renamed");
    }

    #[test]
    fn with_new_issue_creates_updates_and_keeps_the_answers() {
        let created = doc(MAINTENANCE_OBS)
            .with_new_issue("bsc#7", "found it", Some("details"))
            .unwrap();
        let key: IssueKey = "bsc#7".parse().unwrap();
        assert_eq!(created.issues[&key].new, Some(true));
        assert_eq!(created.new_issues, None, "the key stays absent");

        let answered = {
            let mut issue = section_of(&created, Section::Issues)["bsc#7"].clone();
            issue["reproducer"] = json!(false);
            created.with_issue("bsc#7", issue).unwrap()
        };
        let updated = answered.with_new_issue("bsc#7", "again", Some("")).unwrap();
        assert_eq!(updated.issues[&key].title, "again");
        assert_eq!(updated.issues[&key].comment.0, None);
        assert_eq!(*updated.issues[&key].reproducer, Some(false));

        let synced = with_new().with_new_issue("bsc#8", "t", None).unwrap();
        assert_view_in_sync(&synced);
        assert_eq!(synced.new_issues.as_ref().unwrap().len(), 2);
    }

    #[test]
    fn with_new_issue_refuses_a_pipeline_issue_and_a_bad_id() {
        let err = with_new()
            .with_new_issue("bnc#1276308", "t", None)
            .unwrap_err();
        assert!(matches!(err, SectionWriteError::NotNewIssue(_)), "{err}");
        let err = with_new().with_new_issue("cve#1", "t", None).unwrap_err();
        assert!(matches!(err, SectionWriteError::BadIssueKey(_)), "{err}");
    }

    #[test]
    fn filing_a_bug_refuses_a_placeholder_id_and_names_it() {
        for id in [
            "bsc#pending",
            "bsc#TBD",
            "bsc#0",
            "bnc#0123",
            "boo#12a",
            "jsc#PED",
            "jsc#ped-1",
            "jsc#Ped-1",
            "jsc#PED-0",
            "ijsc#PED-",
            "ijsc#-12",
            "jsc#1-2",
        ] {
            let err = with_new().with_new_issue(id, "t", None).unwrap_err();
            assert!(
                matches!(&err, SectionWriteError::NotAFiledBugId(e) if e.id() == id),
                "{id}: {err}"
            );
            assert!(err.to_string().starts_with(&format!("{id:?} ")), "{err}");

            let err = with_new()
                .with_section(Section::NewIssues, json!([{"id": id, "title": "t"}]))
                .unwrap_err();
            assert!(
                matches!(&err, SectionWriteError::NotAFiledBugId(e) if e.id() == id),
                "{id}: {err}"
            );
        }
        for id in [
            "bsc#1",
            "bnc#1276309",
            "boo#90",
            "jsc#PED-1234",
            "ijsc#SLE2-1",
        ] {
            with_new().with_new_issue(id, "t", None).unwrap();
        }
    }

    /// The rule is for filing: a placeholder the server already holds stays
    /// readable, editable and deletable.
    #[test]
    fn a_placeholder_already_filed_can_still_be_retitled_and_deleted() {
        let mut raw: Value = serde_json::from_str(MAINTENANCE_NEW_ISSUES).unwrap();
        let issues = raw["issues"].as_object_mut().unwrap();
        let entry = issues.remove("bsc#999").unwrap();
        issues.insert("bsc#pending".to_owned(), entry);
        let held: ReportDocument = raw.to_string().parse().unwrap();

        let retitled = held.with_new_issue("bsc#pending", "renamed", None).unwrap();
        assert_eq!(
            retitled.issues[&"bsc#pending".parse().unwrap()].title,
            "renamed"
        );
        held.with_section(
            Section::NewIssues,
            json!([{"id": "bsc#pending", "title": "renamed"}]),
        )
        .unwrap();
        held.without_new_issue("bsc#pending").unwrap();
    }

    /// Answering a filed bug with a value that leaves `new` out must not demote
    /// it to a pipeline issue: the commit would upload it without the flag.
    #[test]
    fn answering_a_filed_bug_keeps_it_filed_across_commit_and_reload() {
        let key: IssueKey = "bsc#7".parse().unwrap();
        let filed = with_new()
            .with_new_issue("bsc#7", "found it", None)
            .unwrap();
        let answer = json!({
            "title": "found it", "reproducer": true, "status": "NOT_FIXED", "comment": "seen",
        });
        let mut issues = section_of(&filed, Section::Issues);
        issues["bsc#7"] = answer.clone();
        for answered in [
            filed.with_issue("bsc#7", answer).unwrap(),
            filed.with_section(Section::Issues, issues).unwrap(),
        ] {
            let committed = serde_json::to_string(&answered).unwrap();
            let reloaded: ReportDocument = committed.parse().unwrap();
            assert_eq!(reloaded.issues[&key].new, Some(true));
            assert_eq!(*reloaded.issues[&key].reproducer, Some(true));
            assert_view_in_sync(&reloaded);
            reloaded.without_new_issue("bsc#7").unwrap();
        }
    }

    /// Only a filed bug keeps the flag: an issue write leaves a pipeline issue
    /// a pipeline issue.
    #[test]
    fn an_issue_write_does_not_file_a_pipeline_issue() {
        let mut issue = section_of(&with_new(), Section::Issues)["bnc#1276308"].clone();
        issue["status"] = json!("FIXED");
        let after = with_new().with_issue("bnc#1276308", issue).unwrap();
        assert_eq!(after.issues[&"bnc#1276308".parse().unwrap()].new, None);
    }

    #[test]
    fn without_new_issue_deletes_only_a_tester_filed_issue() {
        let after = with_new().without_new_issue("bsc#999").unwrap();
        assert!(!after.issues.contains_key(&"bsc#999".parse().unwrap()));
        assert_eq!(after.new_issues, Some(Vec::new()));

        let err = with_new().without_new_issue("bnc#1276308").unwrap_err();
        assert!(matches!(err, SectionWriteError::NotNewIssue(_)), "{err}");
        let err = with_new().without_new_issue("bsc#1").unwrap_err();
        assert!(matches!(err, SectionWriteError::UnknownIssue(_)), "{err}");
        let err = with_new().without_new_issue("cve#1").unwrap_err();
        assert!(matches!(err, SectionWriteError::BadIssueKey(_)), "{err}");
    }

    #[test]
    fn a_tester_filed_issue_is_never_unfilled_or_unanswered() {
        let bare = with_new().without_new_issue("bsc#999").unwrap();
        let with = with_new();
        assert_eq!(with.completeness(), bare.completeness());
        assert!(
            !with
                .completeness()
                .unfilled
                .iter()
                .any(|p| p.contains("bsc#999"))
        );

        let mut value = serde_json::to_value(&with).unwrap();
        value["issues"] = json!({"bsc#999": value["issues"]["bsc#999"].clone()});
        value["new_issues"] = json!([{"id": "bsc#999", "title": "regression in foo"}]);
        let only: ReportDocument = serde_json::from_value(value).unwrap();
        let row = |d: &ReportDocument, name: &str| {
            d.section_summaries()
                .into_iter()
                .find(|r| r.name == name)
                .unwrap()
        };
        assert!(!row(&only, "issues").has_unanswered);
        assert!(row(&with, "issues").has_unanswered, "the pipeline issue is");
        assert!(!row(&with, "new_issues").has_unanswered);
    }

    #[test]
    fn a_tester_filed_issue_counts_as_tester_content() {
        let mut value = serde_json::to_value(doc(MAINTENANCE_OBS)).unwrap();
        assert!(
            !serde_json::from_value::<ReportDocument>(value.clone())
                .unwrap()
                .has_tester_content()
        );
        value["issues"]["bsc#1"] = json!({
            "title": "t", "new": true, "reproducer": null, "status": null, "comment": null
        });
        let doc: ReportDocument = serde_json::from_value(value).unwrap();
        assert!(doc.has_tester_content());
    }

    fn ctl(n: u32) -> char {
        char::from_u32(n).unwrap()
    }

    #[test]
    fn every_writer_refuses_a_new_control_naming_pointer_line_and_code_point() {
        let obs = doc(MAINTENANCE_OBS);
        let nul = ctl(0);
        let esc = ctl(0x1b);
        let bel = ctl(7);

        let err = obs
            .with_field("/issues/bnc#1276308/comment", json!(format!("a{nul}b")))
            .unwrap_err();
        assert!(
            matches!(&err, SectionWriteError::ControlCharacter(c)
                if c.pointer == "/issues/bnc#1276308/comment" && c.line == 1 && c.ch == nul),
            "{err:?}"
        );
        assert!(!err.to_string().contains(nul));

        let err = obs
            .with_section(Section::Comment, json!(format!("ok\n{esc}[31m")))
            .unwrap_err();
        assert!(
            matches!(&err, SectionWriteError::ControlCharacter(c)
                if c.pointer == "/comment" && c.line == 2 && c.ch == esc),
            "{err:?}"
        );

        let mut issue = section_of(&obs, Section::Issues)["bnc#1276308"].clone();
        issue["comment"] = json!(format!("x{bel}"));
        let err = obs.with_issue("bnc#1276308", issue).unwrap_err();
        assert!(
            matches!(&err, SectionWriteError::ControlCharacter(c)
                if c.pointer == "/issues/bnc#1276308/comment" && c.line == 1 && c.ch == bel),
            "{err:?}"
        );

        let err = obs
            .with_new_issue("bsc#1234567", &format!("t{nul}"), None)
            .unwrap_err();
        assert!(
            matches!(&err, SectionWriteError::ControlCharacter(c)
                if c.pointer == "/issues/bsc#1234567/title" && c.line == 1 && c.ch == nul),
            "{err:?}"
        );

        obs.with_field("/issues/bnc#1276308/comment", json!("a\tb\r\nc"))
            .expect("tab, LF and CR stay writable");
    }

    #[test]
    fn a_stored_control_does_not_block_other_writes_and_can_be_removed() {
        let nul = ctl(0);
        let mut raw: Value = serde_json::from_str(MAINTENANCE_OBS).unwrap();
        raw["issues"]["bnc#1276308"]["comment"] = json!(format!("bad{nul}"));
        let dirty: ReportDocument = serde_json::from_value(raw).unwrap();
        dirty
            .with_field("/issues/bnc#1276308/reproducer", json!(true))
            .expect("an unrelated write still passes");
        let fixed = dirty
            .with_field("/issues/bnc#1276308/comment", json!("fixed"))
            .expect("removing the control passes");
        assert!(!serde_json::to_string(&fixed).unwrap().contains(nul));
    }
}
