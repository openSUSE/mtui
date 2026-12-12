//! Changing part of one text field: an exact-match replace.
//!
//! What is replaced is exactly what the caller names, the text itself or a
//! quoted log block by its header, and only when it occurs the expected
//! number of times; anything else refuses and changes nothing.

use std::ops::Range;

use thiserror::Error;

use super::lint::block_spans;
use super::sections::SectionWriteError;

/// How many match lines a count refusal lists.
const LINES_LISTED: usize = 10;
/// How many quoted blocks a missing-block refusal lists.
const BLOCKS_LISTED: usize = 20;

/// What a patch replaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Selector<'a> {
    /// Every occurrence of this text, byte for byte.
    Text(&'a str),
    /// Every fenced block a log reference wrote for this host and entry.
    Block {
        /// The host its header names.
        host: &'a str,
        /// The 1-based entry its header names.
        entry: usize,
    },
}

impl<'a> Selector<'a> {
    /// The block `<host>:<n>`, as a block's header names it.
    ///
    /// # Errors
    /// [`PatchError::BadBlock`] when `text` is not `<host>:<n>` with `n >= 1`.
    pub fn block(text: &'a str) -> Result<Self, PatchError> {
        let (host, entry) = text.rsplit_once(':').ok_or(PatchError::BadBlock)?;
        let entry = (!entry.is_empty() && entry.bytes().all(|b| b.is_ascii_digit()))
            .then(|| entry.parse::<usize>().ok())
            .flatten()
            .filter(|n| *n > 0)
            .ok_or(PatchError::BadBlock)?;
        if host.is_empty() {
            return Err(PatchError::BadBlock);
        }
        Ok(Self::Block { host, entry })
    }
}

/// Whether the new text opens and closes with a fenced block, which must
/// start and end on a line of its own.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Seams {
    /// The new text opens with a block.
    pub start: bool,
    /// The new text closes with a block.
    pub end: bool,
}

/// A patched field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Patched {
    /// The whole new text.
    pub text: String,
    /// How many occurrences were replaced.
    pub replaced: usize,
    /// The 1-based line of the new text where each replacement starts.
    pub at_lines: Vec<usize>,
    /// `<host>:<n>` of each quoted block a replacement touched in the old text.
    pub blocks_removed: Vec<String>,
    /// `<host>:<n>` of each quoted block a replacement touches in the new text.
    pub blocks_added: Vec<String>,
}

/// Why a patch was refused; the document is unchanged in every case.
#[derive(Debug, Error)]
pub enum PatchError {
    #[error("old_text is empty; to set the whole field use report_field_write")]
    EmptyOld,
    #[error("old_text and new_text are equal; nothing to change")]
    Unchanged,
    #[error("{pointer} holds no text to patch; set it with report_field_write")]
    NotText { pointer: String },
    #[error(
        "old_text does not occur in {pointer} ({bytes} bytes, {lines} lines); nothing was \
         changed. It must match byte for byte, spaces and line ends included: read the lines \
         again with report_field_read"
    )]
    NotFound {
        pointer: String,
        bytes: usize,
        lines: usize,
    },
    #[error(
        "old_text occurs {found} times in {pointer}, at lines {}, not {expected}; nothing was \
         changed. Add surrounding text until it is unique, or set expected_occurrences to \
         {found} to replace every one",
        listed(.lines)
    )]
    TextCount {
        pointer: String,
        found: usize,
        expected: usize,
        lines: Vec<usize>,
    },
    #[error(
        "{pointer} quotes block {block} {found} times, at lines {}, not {expected}; nothing was \
         changed. Name one with old_text and surrounding text, or set expected_occurrences to \
         {found} to replace every one",
        listed(.lines)
    )]
    BlockCount {
        pointer: String,
        block: String,
        found: usize,
        expected: usize,
        lines: Vec<usize>,
    },
    #[error("old_block must be <host>:<n>, as the block's header names it (log:<host>:<n>)")]
    BadBlock,
    #[error("{pointer} quotes no block of {host} entry {entry}; it quotes: {}", quoted_list(.quoted))]
    NoBlock {
        pointer: String,
        host: String,
        entry: usize,
        quoted: Vec<String>,
    },
    #[error(transparent)]
    Write(#[from] SectionWriteError),
}

fn listed(lines: &[usize]) -> String {
    let mut out: Vec<String> = lines
        .iter()
        .take(LINES_LISTED)
        .map(ToString::to_string)
        .collect();
    if lines.len() > LINES_LISTED {
        out.push("…".to_owned());
    }
    out.join(", ")
}

fn quoted_list(quoted: &[String]) -> String {
    if quoted.is_empty() {
        return "none".to_owned();
    }
    let mut out: Vec<&str> = quoted
        .iter()
        .take(BLOCKS_LISTED)
        .map(String::as_str)
        .collect();
    if quoted.len() > BLOCKS_LISTED {
        out.push("…");
    }
    out.join(", ")
}

/// The 1-based line of byte `at` in `text`.
fn line_of(text: &str, at: usize) -> usize {
    text.as_bytes()[..at]
        .iter()
        .filter(|b| **b == b'\n')
        .count()
        + 1
}

/// Whether `block` overlaps `range`; an empty range overlaps the block it
/// falls strictly inside.
fn touches(block: &Range<usize>, range: &Range<usize>) -> bool {
    if range.is_empty() {
        block.start < range.start && range.start < block.end
    } else {
        block.start < range.end && range.start < block.end
    }
}

fn touched(text: &str, ranges: &[Range<usize>]) -> Vec<String> {
    block_spans(text)
        .into_iter()
        .filter(|(span, ..)| ranges.iter().any(|r| touches(span, r)))
        .map(|(_, host, entry)| format!("{host}:{entry}"))
        .collect()
}

/// Replaces what `selector` names in `stored`, the text at `pointer`, with
/// `new`, refusing unless it occurs exactly `expected` times. A line break is
/// added at a seam `seams` names where the neighbouring text does not already
/// break the line; a block replaced by nothing takes its line break with it.
///
/// # Errors
/// [`PatchError`] for an empty or unchanged `old_text`, a selector that does
/// not occur `expected` times, or a block `stored` does not quote.
pub fn apply(
    pointer: &str,
    stored: &str,
    selector: Selector<'_>,
    new: &str,
    expected: usize,
    seams: Seams,
) -> Result<Patched, PatchError> {
    let matches: Vec<Range<usize>> = match selector {
        Selector::Text("") => return Err(PatchError::EmptyOld),
        Selector::Text(old) if old == new => return Err(PatchError::Unchanged),
        Selector::Text(old) => stored
            .match_indices(old)
            .map(|(at, _)| at..at + old.len())
            .collect(),
        Selector::Block { host, entry } => {
            let spans = block_spans(stored);
            let found: Vec<Range<usize>> = spans
                .iter()
                .filter(|(_, h, n)| h == host && *n == entry)
                .map(|(span, ..)| span.clone())
                .collect();
            if found.is_empty() {
                return Err(PatchError::NoBlock {
                    pointer: pointer.to_owned(),
                    host: host.to_owned(),
                    entry,
                    quoted: spans.iter().map(|(_, h, n)| format!("{h}:{n}")).collect(),
                });
            }
            found
                .into_iter()
                .map(|span| {
                    let eats_break = new.is_empty() && stored[span.end..].starts_with('\n');
                    span.start..span.end + usize::from(eats_break)
                })
                .collect()
        }
    };
    if matches.is_empty() {
        return Err(PatchError::NotFound {
            pointer: pointer.to_owned(),
            bytes: stored.len(),
            lines: stored.split_inclusive('\n').count(),
        });
    }
    if matches.len() != expected {
        let lines = matches.iter().map(|m| line_of(stored, m.start)).collect();
        return Err(match selector {
            Selector::Text(_) => PatchError::TextCount {
                pointer: pointer.to_owned(),
                found: matches.len(),
                expected,
                lines,
            },
            Selector::Block { host, entry } => PatchError::BlockCount {
                pointer: pointer.to_owned(),
                block: format!("{host}:{entry}"),
                found: matches.len(),
                expected,
                lines,
            },
        });
    }

    let mut text = String::with_capacity(stored.len() + new.len() * matches.len());
    let mut inserted = Vec::with_capacity(matches.len());
    let mut last = 0;
    for m in &matches {
        text.push_str(&stored[last..m.start]);
        let start = text.len();
        if seams.start && !(m.start == 0 || stored[..m.start].ends_with('\n')) {
            text.push('\n');
        }
        text.push_str(new);
        if seams.end && !(m.end == stored.len() || stored[m.end..].starts_with('\n')) {
            text.push('\n');
        }
        inserted.push(start..text.len());
        last = m.end;
    }
    text.push_str(&stored[last..]);

    Ok(Patched {
        replaced: matches.len(),
        at_lines: inserted.iter().map(|r| line_of(&text, r.start)).collect(),
        blocks_removed: touched(stored, &matches),
        blocks_added: touched(&text, &inserted),
        text,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: &str = "/testing/regression/comment";

    fn block(host: &str, n: usize, fence: &str, out: &str) -> String {
        format!(
            "{fence}text\n{host} (log:{host}:{n})\n$ cmd{n}\n{out}[exit code 0, runtime 1 s]\n{fence}"
        )
    }

    fn patch(stored: &str, sel: Selector<'_>, new: &str, expected: usize) -> Patched {
        apply(P, stored, sel, new, expected, Seams::default()).unwrap()
    }

    fn refused(stored: &str, sel: Selector<'_>, new: &str, expected: usize) -> String {
        apply(P, stored, sel, new, expected, Seams::default())
            .unwrap_err()
            .to_string()
    }

    /// Mutations caught: replacing every occurrence, or splicing at an
    /// offset off by one.
    #[test]
    fn a_unique_match_in_a_large_field_leaves_the_rest_byte_identical() {
        let line = "Ran the glibc testsuite on every host — no regressions. ñ\n";
        let prefix = line.repeat(1000);
        let suffix = line.repeat(900);
        let sentence = "The nscd cache was flushed before the run.";
        let stored = format!("{prefix}{sentence}\n{suffix}");
        assert!(stored.len() > 112_000, "{}", stored.len());

        let new = "The nscd cache was flushed before and after the run.";
        let out = patch(&stored, Selector::Text(sentence), new, 1);
        assert_eq!(out.text, format!("{prefix}{new}\n{suffix}"));
        assert_eq!(out.replaced, 1);
        assert_eq!(out.at_lines, [1001]);
        assert!(out.blocks_removed.is_empty() && out.blocks_added.is_empty());
    }

    #[test]
    fn an_absent_old_text_is_refused_with_the_field_size() {
        let stored = "one\ntwo\nthree";
        assert_eq!(
            refused(stored, Selector::Text("two "), "x", 1),
            format!(
                "old_text does not occur in {P} (13 bytes, 3 lines); nothing was changed. It \
                 must match byte for byte, spaces and line ends included: read the lines again \
                 with report_field_read"
            )
        );
    }

    /// Mutations caught: no count check, or one that only checks `> 0`.
    #[test]
    fn a_count_other_than_expected_is_refused_naming_the_lines() {
        let stored = "x needle\ny\nneedle z\nneedle\n";
        for expected in [1, 2] {
            assert_eq!(
                refused(stored, Selector::Text("needle"), "pin", expected),
                format!(
                    "old_text occurs 3 times in {P}, at lines 1, 3, 4, not {expected}; nothing \
                     was changed. Add surrounding text until it is unique, or set \
                     expected_occurrences to 3 to replace every one"
                )
            );
        }
        let out = patch(stored, Selector::Text("needle"), "pin", 3);
        assert_eq!(out.text, "x pin\ny\npin z\npin\n");
        assert_eq!((out.replaced, out.at_lines), (3, vec![1, 3, 4]));
    }

    #[test]
    fn a_count_refusal_lists_at_most_ten_lines() {
        let stored = "n\n".repeat(12);
        let msg = refused(&stored, Selector::Text("n"), "m", 1);
        assert!(
            msg.contains("at lines 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, …, not 1"),
            "{msg}"
        );
    }

    #[test]
    fn an_empty_or_unchanged_old_text_is_refused() {
        assert_eq!(
            refused("a", Selector::Text(""), "b", 1),
            "old_text is empty; to set the whole field use report_field_write"
        );
        assert_eq!(
            refused("a", Selector::Text("a"), "a", 1),
            "old_text and new_text are equal; nothing to change"
        );
    }

    /// Mutations caught: a span that stops short of the closing fence, or
    /// one that runs into the next block; and the 4-backtick fence closed
    /// by the ``` inside its output.
    #[test]
    fn old_block_removes_exactly_one_fenced_block() {
        let first = block("h1", 1, "````", "has ``` inside\n");
        let second = block("h1", 2, "```", "out\n");
        let stored = format!("before\n{first}\n{second}\nafter");

        let out = patch(
            &stored,
            Selector::Block {
                host: "h1",
                entry: 1,
            },
            "",
            1,
        );
        assert_eq!(out.text, format!("before\n{second}\nafter"));
        assert_eq!(out.blocks_removed, ["h1:1"]);
        assert!(out.blocks_added.is_empty());

        let out = patch(
            &stored,
            Selector::Block {
                host: "h1",
                entry: 2,
            },
            "gone",
            1,
        );
        assert_eq!(out.text, format!("before\n{first}\ngone\nafter"));
        assert_eq!(out.blocks_removed, ["h1:2"]);
        assert_eq!(out.at_lines, [8]);
    }

    #[test]
    fn an_entry_quoted_twice_is_a_count_refusal() {
        let b = block("h1", 1, "```", "out\n");
        let stored = format!("{b}\nmid\n{b}\n");
        let sel = Selector::Block {
            host: "h1",
            entry: 1,
        };
        assert_eq!(
            refused(&stored, sel, "", 1),
            format!(
                "{P} quotes block h1:1 2 times, at lines 1, 8, not 1; nothing was changed. Name \
                 one with old_text and surrounding text, or set expected_occurrences to 2 to \
                 replace every one"
            )
        );
        assert_eq!(patch(&stored, sel, "", 2).text, "mid\n");
    }

    #[test]
    fn a_block_the_field_does_not_quote_is_refused_naming_the_ones_it_does() {
        let stored = format!(
            "{}\n{}",
            block("h1", 1, "```", ""),
            block("fe80::1", 3, "```", "")
        );
        assert_eq!(
            refused(
                &stored,
                Selector::Block {
                    host: "h2",
                    entry: 1
                },
                "",
                1
            ),
            format!("{P} quotes no block of h2 entry 1; it quotes: h1:1, fe80::1:3")
        );
        assert_eq!(
            refused(
                "plain",
                Selector::Block {
                    host: "h2",
                    entry: 1
                },
                "",
                1
            ),
            format!("{P} quotes no block of h2 entry 1; it quotes: none")
        );
    }

    #[test]
    fn old_block_parses_host_and_a_positive_entry() {
        assert_eq!(
            Selector::block("fe80::1:12").unwrap(),
            Selector::Block {
                host: "fe80::1",
                entry: 12
            }
        );
        for bad in ["h1", "h1:0", "h1:+1", ":1", "h1:", "h1:x"] {
            assert!(
                matches!(Selector::block(bad), Err(PatchError::BadBlock)),
                "{bad}"
            );
        }
    }

    /// Mutation caught: no seam line break, so the fence opens or closes
    /// mid-line and no longer reads as a block.
    #[test]
    fn a_block_spliced_mid_line_gets_its_own_lines() {
        let b = block("h1", 1, "```", "out\n");
        let seams = Seams {
            start: true,
            end: true,
        };
        let out = apply(P, "see HERE then", Selector::Text("HERE"), &b, 1, seams).unwrap();
        assert_eq!(out.text, format!("see \n{b}\n then"));
        assert_eq!(out.blocks_added, ["h1:1"]);
        assert_eq!(out.at_lines, [1]);

        let out = apply(P, "a\nHERE\nb", Selector::Text("HERE"), &b, 1, seams).unwrap();
        assert_eq!(out.text, format!("a\n{b}\nb"));
    }

    #[test]
    fn an_edit_inside_a_block_is_removed_and_added() {
        let stored = block("h1", 1, "```", "out\n");
        let out = patch(&stored, Selector::Text("out"), "OUT", 1);
        assert_eq!(out.blocks_removed, ["h1:1"]);
        assert_eq!(out.blocks_added, ["h1:1"]);
    }
}
