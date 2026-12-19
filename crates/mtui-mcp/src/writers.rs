//! Self-declared writer tags: which client is writing a loaded template's
//! report document. A courtesy between clients of one session, not a
//! security boundary.

use std::sync::{Mutex as StdMutex, Weak};

use serde_json::{Map, Value};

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

/// The tag holding each loaded template. Entries are held weakly, so an
/// unloaded or reloaded template drops its hold.
#[derive(Default)]
pub(crate) struct WriterBoard(StdMutex<Vec<(Weak<EntryCell>, String)>>);

impl WriterBoard {
    /// The tag holding `entry`.
    pub(crate) fn holder(&self, entry: &Weak<EntryCell>) -> Option<String> {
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
