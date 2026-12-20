//! Self-declared writer tags: which client is writing a loaded template's
//! report document. A courtesy between clients of one session, not a
//! security boundary.

use std::sync::{Mutex as StdMutex, Weak};

use serde_json::{Map, Value, json};

use crate::session::{EntryCell, McpCommandError};
use crate::tool_args::{opt_str, refuse};
use crate::util::lock_unpoisoned;

/// The longest tag, in bytes.
const MAX_TAG: usize = 64;

/// A write's `writer` and `takeover` tags.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Claim<'a> {
    writer: Option<&'a str>,
    takeover: Option<&'a str>,
}

impl<'a> Claim<'a> {
    /// Reads both tags off a call's arguments.
    ///
    /// # Errors
    /// A tag that is not 1 to 64 of `[A-Za-z0-9._:@-]`, which is never echoed,
    /// or `takeover` without `writer`.
    pub(crate) fn from_kwargs(kwargs: &'a Map<String, Value>) -> Result<Self, McpCommandError> {
        let claim = Self {
            writer: tag(kwargs, "writer")?,
            takeover: tag(kwargs, "takeover")?,
        };
        if claim.takeover.is_some() && claim.writer.is_none() {
            return Err(refuse(
                "`takeover` needs `writer`, the tag that takes the template over",
            ));
        }
        Ok(claim)
    }
}

fn tag<'a>(kwargs: &'a Map<String, Value>, key: &str) -> Result<Option<&'a str>, McpCommandError> {
    let Some(tag) = opt_str(kwargs, key)? else {
        return Ok(None);
    };
    let clean = (1..=MAX_TAG).contains(&tag.len())
        && tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:@-".contains(&b));
    if clean {
        Ok(Some(tag))
    } else {
        Err(refuse(format!(
            "`{key}` must be 1 to {MAX_TAG} ASCII letters, digits or `._:@-`"
        )))
    }
}

/// The schema of a tag property: what [`Claim::from_kwargs`] accepts.
pub(crate) fn tag_schema(description: &str) -> Value {
    json!({
        "type": "string",
        "minLength": 1,
        "maxLength": MAX_TAG,
        "pattern": "^[A-Za-z0-9._:@-]+$",
        "description": description,
    })
}

/// The tag holding each loaded template. Entries are held weakly, so an
/// unloaded or reloaded template drops its hold.
#[derive(Default)]
pub(crate) struct WriterBoard(StdMutex<Vec<(Weak<EntryCell>, String)>>);

impl WriterBoard {
    /// The tag holding `entry`.
    pub(crate) fn holder(&self, entry: &Weak<EntryCell>) -> Option<String> {
        // A dead row's `Weak` keeps its address reserved, so it matches no newer entry.
        lock_unpoisoned(&self.0)
            .iter()
            .find(|(held, _)| held.ptr_eq(entry))
            .map(|(_, tag)| tag.clone())
    }

    /// Whether `claim` may write `entry`, the template `rrid`: nobody holds
    /// it, or the holder is `claim`'s `writer` or its `takeover`.
    ///
    /// # Errors
    /// A refusal naming the holder and how to take over.
    pub(crate) fn admit(
        &self,
        rrid: &str,
        entry: &Weak<EntryCell>,
        claim: Claim<'_>,
    ) -> Result<(), McpCommandError> {
        let Some(holder) = self.holder(entry) else {
            return Ok(());
        };
        if [claim.writer, claim.takeover].contains(&Some(&holder)) {
            return Ok(());
        }
        Err(refuse(format!(
            "template {rrid} is held by writer `{holder}`; nothing was written. To replace \
             that writer, repeat the write with your own `writer` and `takeover=\"{holder}\"`"
        )))
    }

    /// Gives `entry` to `claim`'s writer, if it names one.
    pub(crate) fn hold(&self, entry: Weak<EntryCell>, claim: Claim<'_>) {
        let Some(tag) = claim.writer else { return };
        let mut held = lock_unpoisoned(&self.0);
        held.retain(|(other, _)| other.strong_count() > 0 && !other.ptr_eq(&entry));
        held.push((entry, tag.to_owned()));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn entry() -> Arc<EntryCell> {
        let report = mtui_testreport::ObsReport::new(mtui_config::Config::default());
        Arc::new(EntryCell::new(Box::new(report)))
    }

    fn writer(tag: &str) -> Claim<'_> {
        Claim {
            writer: Some(tag),
            takeover: None,
        }
    }

    fn rows(board: &WriterBoard) -> Vec<String> {
        let held = lock_unpoisoned(&board.0);
        held.iter().map(|(_, tag)| tag.clone()).collect()
    }

    /// Mutations caught: the row of a dropped entry kept, so the board grows
    /// with every load, tag and unload; a second row for an entry that
    /// changes hands.
    #[test]
    fn a_hold_prunes_the_rows_of_dropped_entries() {
        let board = WriterBoard::default();
        let first = entry();
        board.hold(Arc::downgrade(&first), writer("agent-a"));
        assert_eq!(rows(&board), ["agent-a"]);
        drop(first);

        let second = entry();
        board.hold(Arc::downgrade(&second), writer("agent-b"));
        assert_eq!(rows(&board), ["agent-b"]);
        let third = entry();
        board.hold(Arc::downgrade(&third), writer("agent-c"));
        assert_eq!(rows(&board), ["agent-b", "agent-c"]);
        board.hold(Arc::downgrade(&second), writer("agent-d"));
        assert_eq!(rows(&board), ["agent-c", "agent-d"]);
    }

    /// Mutations caught: a character added to or taken from the set, in the
    /// validator or in the schema's `pattern`; a length bound that differs
    /// between the two; `takeover` checked more loosely than `writer`.
    #[test]
    fn the_schema_and_the_validator_accept_the_same_tags() {
        let schema = tag_schema("");
        let pattern = regex::Regex::new(schema["pattern"].as_str().unwrap()).unwrap();
        let bound = |key: &str| usize::try_from(schema[key].as_u64().unwrap()).unwrap();
        let lengths = bound("minLength")..=bound("maxLength");

        let ascii = (0..=0x7f_u8)
            .map(char::from)
            .flat_map(|c| [format!("a{c}"), format!("{c}a")]);
        let other = ["", "\u{1b}", "a\n", "\na", "é", "a\u{9b}", "a\u{2028}"].map(String::from);
        let sized = [1, 63, 64, 65].map(|n| "a".repeat(n));
        for tag in ascii.chain(other).chain(sized) {
            let by_schema = lengths.contains(&tag.chars().count()) && pattern.is_match(&tag);
            let documented = (1..=64).contains(&tag.len())
                && tag
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "._:@-".contains(c));
            for kwargs in [
                json!({"writer": tag}),
                json!({"writer": "a", "takeover": tag}),
            ] {
                let accepted = Claim::from_kwargs(kwargs.as_object().unwrap()).is_ok();
                assert_eq!((by_schema, accepted), (documented, documented), "{tag:?}");
            }
        }
    }
}
