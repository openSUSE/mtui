//! C0 control characters in report text: TeReGen cannot read back a report
//! holding one, so writes and `commit` refuse them and log blocks render them.

use std::borrow::Cow;
use std::fmt;

use serde_json::Value;

use super::sections::{Section, SectionWriteError};
use super::{DocumentError, escape_token, policy};
use crate::sanitize::{POINTER_LIMIT, one_line};

/// Whether `c` is a C0 control report text may not hold: all but tab, LF, CR.
#[must_use]
pub fn is_refused(c: char) -> bool {
    c < ' ' && !matches!(c, '\t' | '\n' | '\r')
}

/// `text` with each refused control shown as `\xNN` (lowercase hex).
#[must_use]
pub fn render(text: &str) -> Cow<'_, str> {
    if !text.chars().any(is_refused) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        if is_refused(c) {
            use std::fmt::Write as _;
            let _ = write!(out, "\\x{:02x}", u32::from(c));
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
}

/// The first refused control of one string, where it stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlChar {
    /// RFC 6901 pointer of the string, or of the key holding it, rendered.
    pub pointer: String,
    /// 1-based line of `text` the control is on.
    pub line: usize,
    pub ch: char,
}

impl fmt::Display for ControlChar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} line {}: U+{:04X}",
            one_line(&self.pointer, Some(POINTER_LIMIT)),
            self.line,
            u32::from(self.ch)
        )
    }
}

/// The refusal of a write that newly holds `found`. [`SectionWriteError`] is
/// exhaustive, so it travels as a document error at the field's pointer, which
/// is where the report editor looks for it.
pub(crate) fn refusal(found: ControlChar) -> SectionWriteError {
    let message = format!(
        "line {}: U+{:04X} is a control character, which makes the report unreadable on \
         TeReGen; text may hold tab, newline and carriage return, no other C0 control",
        found.line,
        u32::from(found.ch)
    );
    SectionWriteError::Invalid(DocumentError {
        pointer: found.pointer,
        source: <serde_json::Error as serde::de::Error>::custom(message),
    })
}

fn first_in(text: &str, pointer: &str) -> Option<ControlChar> {
    let (at, ch) = text.char_indices().find(|(_, c)| is_refused(*c))?;
    Some(ControlChar {
        pointer: pointer.to_owned(),
        line: text[..at].matches('\n').count() + 1,
        ch,
    })
}

fn child(base: &str, key: &str) -> String {
    format!("{base}/{}", escape_token(&render(key)))
}

/// Every string and key under `value`, which sits at `base`, holding a
/// refused control: its first one each.
#[must_use]
pub fn all(value: &Value, base: &str) -> Vec<ControlChar> {
    match value {
        Value::String(text) => first_in(text, base).into_iter().collect(),
        Value::Array(items) => items
            .iter()
            .enumerate()
            .flat_map(|(i, item)| all(item, &format!("{base}/{i}")))
            .collect(),
        Value::Object(map) => map
            .iter()
            .flat_map(|(key, item)| {
                let pointer = child(base, key);
                first_in(key, &pointer)
                    .into_iter()
                    .chain(all(item, &pointer))
                    .collect::<Vec<_>>()
            })
            .collect(),
        Value::Null | Value::Bool(_) | Value::Number(_) => Vec::new(),
    }
}

/// The stored entry a written array item stands for: the one with the same
/// `id`, else the one at the same index. A stored entry pairs with at most one
/// written item, so a duplicated `id` past the first is new text and is judged.
fn paired_once<'a>(
    item: &Value,
    i: usize,
    stored: Option<&'a Value>,
    used: &mut [bool],
) -> Option<&'a Value> {
    match item.get("id") {
        Some(id) => {
            let entries = stored?.as_array()?;
            let (at, entry) = entries
                .iter()
                .enumerate()
                .find(|(j, entry)| !used[*j] && entry.get("id") == Some(id))?;
            used[at] = true;
            Some(entry)
        }
        None => stored?.get(i),
    }
}

/// The first string or key under `value`, at `base`, holding a refused control
/// and differing from the one at the same place in `stored` (a stored array
/// entry pairs with at most one written item); text sent back as stored is
/// not the writer's.
#[must_use]
pub fn first_written(value: &Value, stored: Option<&Value>, base: &str) -> Option<ControlChar> {
    match value {
        Value::String(text) => {
            if stored.and_then(Value::as_str) != Some(text.as_str()) {
                first_in(text, base)
            } else {
                None
            }
        }
        Value::Array(items) => {
            let mut used = vec![false; stored.and_then(Value::as_array).map_or(0, Vec::len)];
            items.iter().enumerate().find_map(|(i, item)| {
                first_written(
                    item,
                    paired_once(item, i, stored, &mut used),
                    &format!("{base}/{i}"),
                )
            })
        }
        Value::Object(map) => map.iter().find_map(|(key, item)| {
            let pointer = child(base, key);
            if stored.and_then(|s| s.get(key)).is_none()
                && let Some(found) = first_in(key, &pointer)
            {
                return Some(found);
            }
            first_written(item, stored.and_then(|s| s.get(key)), &pointer)
        }),
        Value::Null | Value::Bool(_) | Value::Number(_) => None,
    }
}

/// Who can change the text a [`Found`] stands in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    /// A tester-writable field: writes, `commit` and `report_check` refuse it.
    Tester,
    /// Pipeline-owned text no mtui write changes; only reported.
    Pipeline,
}

/// A control in the whole document and who owns its text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub at: ControlChar,
    pub owner: Owner,
}

/// Every control in the document `doc` (its JSON), in walk order. A
/// tester-filed bug's `title` and `comment` are mirrored in `new_issues` and
/// reported there only; its other fields are judged where they stand.
#[must_use]
pub fn in_document(doc: &Value) -> Vec<Found> {
    let mirrored = doc.get("new_issues").is_some();
    all(doc, "")
        .into_iter()
        .filter_map(|at| {
            let mut tokens = at.pointer.split('/').skip(1);
            let top = tokens.next().unwrap_or_default();
            if top == "issues" {
                let Some(k) = tokens.next() else {
                    return Some(Found {
                        at,
                        owner: Owner::Pipeline,
                    });
                };
                let key = k.replace("~1", "/").replace("~0", "~");
                let filed = doc
                    .get("issues")
                    .and_then(|issues| issues.get(&key))
                    .and_then(|e| e.get("new"))
                    == Some(&Value::Bool(true));
                // Only `title` and `comment` travel in `new_issues`
                // (`project_new_issues`); any other field of a filed bug is
                // judged where it stands.
                let mirrored_field =
                    matches!(tokens.next().unwrap_or_default(), "title" | "comment");
                if filed && mirrored && mirrored_field {
                    return None;
                }
                let owner = if (filed && mirrored_field) || policy::is_editable(&at.pointer) {
                    Owner::Tester
                } else {
                    Owner::Pipeline
                };
                Some(Found { at, owner })
            } else if top
                .parse::<Section>()
                .is_ok_and(Section::is_tester_writable)
            {
                Some(Found {
                    at,
                    owner: Owner::Tester,
                })
            } else {
                Some(Found {
                    at,
                    owner: Owner::Pipeline,
                })
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn c(n: u32) -> char {
        char::from_u32(n).unwrap()
    }

    #[test]
    fn render_shows_each_refused_control_as_lowercase_hex() {
        let text = format!("a{}b{}{}\t\n\r{}", c(0), c(0x1b), c(0x1f), c(0x7f));
        let want = format!("a\\x00b\\x1b\\x1f\t\n\r{}", c(0x7f));
        assert_eq!(render(&text), want);
        assert!(matches!(render("plain\ttext\n"), Cow::Borrowed(_)));
    }

    #[test]
    fn all_names_each_leaf_and_key_with_its_line_and_code_point() {
        let mut map = serde_json::Map::new();
        map.insert("a".to_owned(), json!(format!("x\ny{}", c(7))));
        map.insert(
            "b".to_owned(),
            json!([json!("ok"), json!(c(0).to_string())]),
        );
        map.insert(format!("k{}", c(1)), json!("v"));
        let found = all(&Value::Object(map), "");
        assert_eq!(
            found,
            vec![
                ControlChar {
                    pointer: "/a".to_owned(),
                    line: 2,
                    ch: c(7)
                },
                ControlChar {
                    pointer: "/b/1".to_owned(),
                    line: 1,
                    ch: c(0)
                },
                ControlChar {
                    pointer: "/k\\x01".to_owned(),
                    line: 1,
                    ch: c(1)
                },
            ]
        );
        assert!(all(&json!({"t": "tab\there\r\n"}), "").is_empty());
    }

    #[test]
    fn first_written_skips_text_sent_back_as_stored() {
        let stored = json!({
            "c": format!("a{}b", c(0)),
            "l": [{"id": "x", "t": format!("q{}", c(0))}],
        });
        assert_eq!(first_written(&stored, Some(&stored), ""), None);
        let added = json!({
            "c": format!("a{}b", c(0)),
            "l": [{"id": "x", "t": format!("q{}", c(0))}],
            "d": c(0x1b).to_string(),
        });
        assert_eq!(
            first_written(&added, Some(&stored), ""),
            Some(ControlChar {
                pointer: "/d".to_owned(),
                line: 1,
                ch: c(0x1b)
            })
        );
        let reordered = json!({
            "c": format!("a{}b", c(0)),
            "l": [
                {"id": "y", "t": c(0).to_string()},
                {"id": "x", "t": format!("q{}", c(0))},
            ],
        });
        assert_eq!(
            first_written(&reordered, Some(&stored), ""),
            Some(ControlChar {
                pointer: "/l/0/t".to_owned(),
                line: 1,
                ch: c(0)
            })
        );
    }

    /// A duplicated `id` pairs its stored entry only once: the copy is new
    /// text. Mutation caught: pairing by `id` without consuming the entry.
    #[test]
    fn a_duplicated_id_past_the_first_is_judged_as_new_text() {
        let stored = json!([{"id": "x", "t": format!("q{}", c(0))}]);
        let written = json!([
            {"id": "x", "t": format!("q{}", c(0))},
            {"id": "x", "t": format!("q{}", c(0))},
        ]);
        assert_eq!(
            first_written(&written, Some(&stored), "/l"),
            Some(ControlChar {
                pointer: "/l/1/t".to_owned(),
                line: 1,
                ch: c(0)
            })
        );
    }

    /// A control in a newly added object key is the writer's, even though
    /// the value beside it is clean. Mutation caught: judging only values.
    #[test]
    fn a_control_in_a_new_key_is_the_writers() {
        let mut map = serde_json::Map::new();
        map.insert(format!("k{}", c(1)), json!("v"));
        map.insert("ok".to_owned(), json!("v"));
        let stored = json!({"ok": "v"});
        assert_eq!(
            first_written(&Value::Object(map), Some(&stored), ""),
            Some(ControlChar {
                pointer: "/k\\x01".to_owned(),
                line: 1,
                ch: c(1)
            })
        );
    }

    /// A control in a string standing where a section object should be still
    /// yields one finding, pipeline-owned: only the tester-writable sections
    /// are tester text. Mutation caught: defaulting it to tester-owned.
    #[test]
    fn a_control_where_a_section_object_should_be_is_pipeline_owned() {
        let doc = json!({"issues": format!("x{}", c(0))});
        let found = in_document(&doc);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].at.pointer, "/issues");
        assert_eq!(found[0].owner, Owner::Pipeline);
    }

    #[test]
    fn a_control_character_displays_its_pointer_line_and_code_point() {
        let at = ControlChar {
            pointer: "/comment".into(),
            line: 3,
            ch: c(0x1b),
        };
        assert_eq!(at.to_string(), "/comment line 3: U+001B");
    }

    #[test]
    fn in_document_tells_tester_text_from_pipeline_text() {
        let doc = json!({
            "comment": format!("a{}", c(0)),
            "update": {"packager": format!("p{}", c(0))},
            "id": format!("i{}", c(0)),
            "issues": {"bsc#1": {
                "title": format!("t{}", c(0x1b)),
                "comment": format!("c{}", c(0)),
            }},
            "testing": {"install": {"checks": [{"refhost": format!("h{}", c(0x1b))}]}},
        });
        let found = in_document(&doc);
        let pairs: Vec<(&str, Owner)> = found
            .iter()
            .map(|f| (f.at.pointer.as_str(), f.owner))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("/comment", Owner::Tester),
                ("/id", Owner::Pipeline),
                ("/issues/bsc#1/comment", Owner::Tester),
                ("/issues/bsc#1/title", Owner::Pipeline),
                ("/testing/install/checks/0/refhost", Owner::Tester),
                ("/update/packager", Owner::Pipeline),
            ]
        );
    }

    #[test]
    fn in_document_reports_a_filed_bug_once_under_new_issues() {
        let doc = json!({
            "new_issues": [{
                "id": "bsc#9",
                "title": "t",
                "comment": format!("c{}", c(0)),
            }],
            "issues": {"bsc#9": {
                "new": true,
                "title": "t",
                "comment": format!("c{}", c(0)),
            }},
        });
        let found = in_document(&doc);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].at.pointer, "/new_issues/0/comment");
        assert_eq!(found[0].owner, Owner::Tester);

        let legacy = json!({
            "issues": {"bsc#9": {
                "new": true,
                "title": format!("t{}", c(0x1b)),
                "comment": format!("c{}", c(0)),
            }},
        });
        let found = in_document(&legacy);
        let pairs: Vec<(&str, Owner)> = found
            .iter()
            .map(|f| (f.at.pointer.as_str(), f.owner))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("/issues/bsc#9/comment", Owner::Tester),
                ("/issues/bsc#9/title", Owner::Tester),
            ]
        );
    }

    /// Only `title` and `comment` travel in `new_issues`: a control in any
    /// other field of a filed bug is judged where it stands, even when the
    /// bug is mirrored. Mutation caught: dropping every `/issues/<filed>/…`
    /// finding while `new_issues` exists.
    #[test]
    fn a_filed_bugs_unmirrored_field_is_judged_where_it_stands() {
        let nul = c(0);
        let doc = json!({
            "new_issues": [{"id": "bsc#9", "title": "t"}],
            "issues": {"bsc#9": {
                "new": true,
                "title": "t",
                "comment": Value::Null,
                "l3": {"incident": 1, "summary": format!("s{nul}")},
            }},
        });
        let found = in_document(&doc);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].at.pointer, "/issues/bsc#9/l3/summary");
        assert_eq!(found[0].owner, Owner::Pipeline);
    }

    /// Without `new_issues` nothing is mirrored, but an unmirrored field
    /// still falls through to `is_editable`. Mutation caught: the filed-bug
    /// Tester boost covering every field.
    #[test]
    fn a_filed_bugs_unmirrored_field_is_pipeline_without_new_issues() {
        let nul = c(0);
        let doc = json!({
            "issues": {"bsc#9": {
                "new": true,
                "title": "t",
                "comment": Value::Null,
                "l3": {"incident": 1, "summary": format!("s{nul}")},
            }},
        });
        let found = in_document(&doc);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].at.pointer, "/issues/bsc#9/l3/summary");
        assert_eq!(found[0].owner, Owner::Pipeline);
    }
}
