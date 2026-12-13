//! A token naming the loaded report document's content, so a client can write
//! only over the document it read.
//!
//! It is a hash of the content rather than a counter because the document is
//! replaced from many places with no single choke point a counter could hook.

use std::io;

use mtui_types::report_document::ReportDocument;
use mtui_types::sanitize::one_line;
use sha2::{Digest as _, Sha256};

use crate::testreport::TestReportBase;

/// The longest client-given revision a refusal quotes.
const GIVEN_LIMIT: usize = 40;

/// `r` and the first 12 hex digits of the SHA-256 of `doc`'s compact JSON;
/// equal documents share it. The `r` keeps it from ever reading as a number.
///
/// # Errors
/// When `doc` cannot be serialised.
pub fn document_revision(doc: &ReportDocument) -> Result<String, serde_json::Error> {
    struct Hashing(Sha256);
    impl io::Write for Hashing {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.update(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut hashing = Hashing(Sha256::new());
    serde_json::to_writer(&mut hashing, doc)?;
    let digest = hashing.0.finalize();
    Ok(digest[..6].iter().fold(String::from("r"), |mut out, byte| {
        out.push_str(&format!("{byte:02x}"));
        out
    }))
}

/// A write or commit made from a read of another document.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("the report changed since you read it (revision {given}, now {current})")]
pub struct RevisionMismatch {
    /// The revision the client sent, cleaned to one short line.
    pub given: String,
    /// The loaded document's revision.
    pub current: String,
}

/// Why [`TestReportBase::check_revision`] refused.
#[derive(Debug, thiserror::Error)]
pub enum RevisionError {
    #[error(transparent)]
    Mismatch(#[from] RevisionMismatch),
    #[error("the report's revision could not be computed: {0}")]
    Unhashable(#[from] serde_json::Error),
}

impl TestReportBase {
    /// The [`document_revision`] of the loaded document; `None` without one.
    #[must_use]
    pub fn document_revision(&self) -> Option<Result<String, serde_json::Error>> {
        self.document.as_ref().map(document_revision)
    }

    /// `Ok` when the loaded document's revision is `expected`, or when no
    /// document is loaded, which the caller refuses on its own terms.
    ///
    /// # Errors
    /// [`RevisionError::Mismatch`] for any other revision, `""` included.
    pub fn check_revision(&self, expected: &str) -> Result<(), RevisionError> {
        let Some(current) = self.document_revision().transpose()? else {
            return Ok(());
        };
        if current == expected {
            return Ok(());
        }
        Err(RevisionMismatch {
            given: one_line(expected, Some(GIVEN_LIMIT)),
            current,
        }
        .into())
    }
}

#[cfg(test)]
mod tests {
    use mtui_config::options::Config;
    use mtui_types::fixtures::MAINTENANCE_OBS;
    use mtui_types::report_document::Section;
    use serde_json::{Value, json};

    use super::*;

    fn fixture() -> ReportDocument {
        MAINTENANCE_OBS.parse().unwrap()
    }

    /// Mutations caught: a revision over anything but the content (a counter,
    /// the etag, the dirty flag), or one that ignores a change.
    #[test]
    fn equal_documents_share_a_revision_and_any_change_moves_it() {
        let first = document_revision(&fixture()).unwrap();
        assert_eq!(document_revision(&fixture()).unwrap(), first);

        let mut base = TestReportBase::new(Config::default());
        base.document = Some(fixture());
        assert_eq!(base.document_revision().unwrap().unwrap(), first);
        base.document_etag = Some("\"e9\"".to_owned());
        base.document_dirty = true;
        assert_eq!(base.document_revision().unwrap().unwrap(), first);

        let changed = fixture()
            .with_section(Section::Verdict, json!("PASSED"))
            .unwrap();
        assert_ne!(document_revision(&changed).unwrap(), first);
    }

    #[test]
    fn a_revision_is_never_a_json_number() {
        let revision = document_revision(&fixture()).unwrap();
        assert_eq!(revision.len(), 13, "{revision}");
        assert!(revision.starts_with('r'), "{revision}");
        assert!(
            revision[1..].bytes().all(|b| b.is_ascii_hexdigit()),
            "{revision}"
        );
        assert!(!matches!(
            serde_json::from_str::<Value>(&revision),
            Ok(Value::Number(_))
        ));
    }

    /// Mutations caught: an empty or stale revision accepted; the client's
    /// text quoted uncleaned.
    #[test]
    fn check_revision_accepts_only_the_current_one() {
        let mut base = TestReportBase::new(Config::default());
        assert!(base.check_revision("anything").is_ok(), "no document");
        base.document = Some(fixture());
        let current = base.document_revision().unwrap().unwrap();
        assert!(base.check_revision(&current).is_ok());
        for given in ["", "r000000000000"] {
            let err = base.check_revision(given).unwrap_err();
            assert!(
                matches!(&err, RevisionError::Mismatch(m) if m.given == given && m.current == current),
                "{err:?}"
            );
        }
        let err = base
            .check_revision(&format!("a\nb{}", "x".repeat(100)))
            .unwrap_err();
        let text = err.to_string();
        assert!(!text.contains('\n') && text.len() < 160, "{text}");
    }
}
