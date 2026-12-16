//! Which leaves of the report document a tester may edit.
//!
//! A pointer pattern is a `/`-separated list of tokens where `*` stands for
//! exactly one token. Everything not listed is shown read-only: the pipeline
//! owns it, or `export` rewrites it.
//!
//! The report editor and the MCP field write share this one set.

use std::sync::LazyLock;

use serde_json::{Map, Value};

use super::SCHEMA_JSON;

const EDITABLE: &[&str] = &[
    "/verdict",
    "/comment",
    "/people/reviewer/name",
    "/issues/*/reproducer",
    "/issues/*/status",
    "/issues/*/comment",
    "/new_issues/*/title",
    "/new_issues/*/comment",
    "/testing/install/verdict",
    "/testing/install/comment",
    "/testing/install/checks/*/verdict",
    "/testing/regression/verdict",
    "/testing/regression/comment",
    "/review/source/*",
    "/review/build_log/test_suite_present",
    "/review/build_log/test_suite_sufficient",
    "/review/build_log/test_suite_passed",
    "/review/build_log/comment",
];

/// Opens a reference to the command log, `{{log:<host>:<n>}}`; only the MCP
/// report writers expand one, and never into a leaf [`quotes_log`] refuses.
pub const LOG_REF_OPEN: &str = "{{log:";

/// Opens a reference to a recorded upload, `{{file:<host>:<path>}}`;
/// expanded and refused where [`LOG_REF_OPEN`] is.
pub const FILE_REF_OPEN: &str = "{{file:";

/// Where the first reference of either kind opens in `text`.
#[must_use]
pub fn find_ref_open(text: &str) -> Option<usize> {
    first_ref(text).map(|(at, _)| at)
}

/// The opener ([`LOG_REF_OPEN`] or [`FILE_REF_OPEN`]) of the first reference
/// in `text`.
#[must_use]
pub fn ref_open(text: &str) -> Option<&'static str> {
    first_ref(text).map(|(_, open)| open)
}

fn first_ref(text: &str) -> Option<(usize, &'static str)> {
    [LOG_REF_OPEN, FILE_REF_OPEN]
        .into_iter()
        .filter_map(|open| text.find(open).map(|at| (at, open)))
        .min()
}

/// The free-text leaves a log reference may expand into: the schema's
/// `comment` fields. Every other string is one line or a fixed word.
const LOG_QUOTABLE: &[&str] = &[
    "/comment",
    "/issues/*/comment",
    "/new_issues/*/comment",
    "/testing/install/comment",
    "/testing/regression/comment",
    "/review/source/comment",
    "/review/build_log/comment",
];

/// Optional subtrees the editor lists even when absent.
pub const CREATABLE_ROOTS: &[&str] = &["/testing/install", "/testing/regression"];

fn matches(pattern: &str, pointer: &str) -> bool {
    let mut pattern = pattern.split('/');
    let mut pointer = pointer.split('/');
    loop {
        match (pattern.next(), pointer.next()) {
            (None, None) => return true,
            (Some(p), Some(t)) if p == "*" || p == t => {}
            _ => return false,
        }
    }
}

/// Whether the leaf at `pointer` may be edited.
#[must_use]
pub fn is_editable(pointer: &str) -> bool {
    EDITABLE.iter().any(|pattern| matches(pattern, pointer))
}

/// Whether the leaf at `pointer` may hold an expanded log reference.
#[must_use]
pub fn quotes_log(pointer: &str) -> bool {
    LOG_QUOTABLE.iter().any(|pattern| matches(pattern, pointer))
}

/// The item of the stored array `stored` that `item`, written at index `i`,
/// is compared with: the one with the same `id` when `item` carries one, so
/// a removed entry does not shift the rest, else the one at `i`.
#[must_use]
pub fn stored_item<'a>(item: &Value, i: usize, stored: Option<&'a Value>) -> Option<&'a Value> {
    match item.get("id") {
        Some(id) => stored?
            .as_array()?
            .iter()
            .find(|entry| entry.get("id") == Some(id)),
        None => stored?.get(i),
    }
}

/// The pointer of the first string under `value`, which sits at `base`,
/// holding a reference ([`ref_open`]) and differing from the string at the same place
/// in `stored` (array items paired by [`stored_item`]), or of the first
/// object key holding it, with that reference's opener.
/// Text sent back as stored is not the writer's, so it is not judged.
#[must_use]
pub fn log_placeholder(
    value: &Value,
    stored: Option<&Value>,
    base: &str,
) -> Option<(String, &'static str)> {
    match value {
        Value::String(text) => ref_open(text)
            .filter(|_| stored.and_then(Value::as_str) != Some(text.as_str()))
            .map(|open| (base.to_owned(), open)),
        Value::Array(items) => items.iter().enumerate().find_map(|(i, item)| {
            log_placeholder(item, stored_item(item, i, stored), &format!("{base}/{i}"))
        }),
        Value::Object(map) => map.iter().find_map(|(key, item)| {
            let pointer = format!("{base}/{}", key.replace('~', "~0").replace('/', "~1"));
            if let Some(open) = ref_open(key) {
                Some((pointer, open))
            } else {
                log_placeholder(item, stored.and_then(|s| s.get(key)), &pointer)
            }
        }),
        Value::Null | Value::Bool(_) | Value::Number(_) => None,
    }
}

/// The pointer of the first comment field ([`quotes_log`]) under `value`,
/// which sits at `base`, holding a reference ([`ref_open`]), with that
/// reference's opener.
#[must_use]
pub fn unexpanded_log_comment(value: &Value, base: &str) -> Option<(String, &'static str)> {
    match value {
        Value::String(text) => ref_open(text)
            .filter(|_| quotes_log(base))
            .map(|open| (base.to_owned(), open)),
        Value::Array(items) => items
            .iter()
            .enumerate()
            .find_map(|(i, item)| unexpanded_log_comment(item, &format!("{base}/{i}"))),
        Value::Object(map) => map.iter().find_map(|(key, item)| {
            let pointer = format!("{base}/{}", key.replace('~', "~0").replace('/', "~1"));
            unexpanded_log_comment(item, &pointer)
        }),
        Value::Null | Value::Bool(_) | Value::Number(_) => None,
    }
}

/// Whether `pointer` holds an editable leaf below it rather than being one.
#[must_use]
pub fn is_editable_parent(pointer: &str) -> bool {
    let depth = pointer.split('/').count();
    EDITABLE.iter().any(|pattern| {
        let mut tokens = pattern.split('/');
        let head: Vec<&str> = tokens.by_ref().take(depth).collect();
        tokens.next().is_some() && matches(&head.join("/"), pointer)
    })
}

/// Whether the entry `value` of the map at `parent` is listed elsewhere: a
/// tester-filed issue shows once, in `new_issues`, not again among `issues`.
#[must_use]
pub fn is_hidden_entry(parent: &str, value: &Value) -> bool {
    parent == "/issues" && value.get("new") == Some(&Value::Bool(true))
}

/// Whether an absent subtree at `pointer` is worth listing (and, when a
/// minimal value can be built, creating).
#[must_use]
pub fn is_creatable_root(pointer: &str) -> bool {
    CREATABLE_ROOTS.contains(&pointer)
}

/// The value a creatable subtree at `pointer` starts as: every required key
/// `null`. `None` when `pointer` is not creatable, or when a required key
/// cannot be `null`, so only `export` can build it.
#[must_use]
pub fn creatable_skeleton(pointer: &str) -> Option<Value> {
    if !is_creatable_root(pointer) {
        return None;
    }
    let node = schema_node(pointer)?;
    let props = node.get("properties")?;
    let mut map = Map::new();
    for name in node.get("required")?.as_array()? {
        let name = name.as_str()?;
        if !admits_null(resolve_ref(props.get(name)?)?) {
            return None;
        }
        map.insert(name.to_owned(), Value::Null);
    }
    Some(Value::Object(map))
}

/// The bundled schema node at the document `pointer`, through `$ref`s.
fn schema_node(pointer: &str) -> Option<&'static Value> {
    pointer
        .split('/')
        .skip(1)
        .try_fold(schema(), |node, token| {
            resolve_ref(node.get("properties")?.get(token)?)
        })
}

fn schema() -> &'static Value {
    static SCHEMA: LazyLock<Value> =
        LazyLock::new(|| serde_json::from_str(SCHEMA_JSON).expect("the bundled schema parses"));
    &SCHEMA
}

fn resolve_ref(node: &'static Value) -> Option<&'static Value> {
    let Some(target) = node.get("$ref").and_then(Value::as_str) else {
        return Some(node);
    };
    schema().get("$defs")?.get(target.strip_prefix("#/$defs/")?)
}

fn admits_null(node: &Value) -> bool {
    let in_enum = node
        .get("enum")
        .and_then(Value::as_array)
        .is_some_and(|options| options.contains(&Value::Null));
    let in_type = match node.get("type") {
        Some(Value::String(t)) => t == "null",
        Some(Value::Array(types)) => types.iter().any(|t| t == "null"),
        _ => false,
    };
    in_enum || in_type
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_creatable_root_whose_required_keys_admit_null_has_a_skeleton() {
        assert_eq!(
            creatable_skeleton("/testing/regression"),
            Some(serde_json::json!({"verdict": null, "comment": null}))
        );
        assert_eq!(creatable_skeleton("/testing/install"), None);
        assert_eq!(creatable_skeleton("/testing/openqa"), None);
    }

    #[test]
    fn a_parent_of_an_editable_leaf_is_told_apart_from_a_leaf() {
        for pointer in [
            "",
            "/testing",
            "/testing/regression",
            "/testing/install/checks/0",
            "/review/source",
        ] {
            assert!(is_editable_parent(pointer), "{pointer}");
        }
        for pointer in [
            "/verdict",
            "/testing/install/checks/0/before",
            "/update",
            "/testing/openqa",
        ] {
            assert!(!is_editable_parent(pointer), "{pointer}");
        }
    }

    #[test]
    fn a_star_stands_for_exactly_one_token() {
        assert!(is_editable("/issues/bsc#1/status"));
        assert!(!is_editable("/issues/status"));
        assert!(!is_editable("/issues/bsc#1/extra/status"));
        assert!(is_editable("/review/source/comment"));
    }

    #[test]
    fn a_tester_filed_issue_is_hidden_only_among_the_issues() {
        let new = serde_json::json!({"new": true});
        assert!(is_hidden_entry("/issues", &new));
        assert!(!is_hidden_entry(
            "/issues",
            &serde_json::json!({"title": "t"})
        ));
        assert!(!is_hidden_entry("/new_issues", &new));
    }

    #[test]
    fn a_filed_bugs_title_and_comment_are_editable_but_not_its_id() {
        assert!(is_editable("/new_issues/0/title"));
        assert!(is_editable("/new_issues/0/comment"));
        assert!(!is_editable("/new_issues/0/id"));
    }

    #[test]
    fn only_comment_fields_quote_the_log() {
        for pointer in [
            "/comment",
            "/issues/bsc#1/comment",
            "/new_issues/0/comment",
            "/testing/install/comment",
            "/testing/regression/comment",
            "/review/source/comment",
            "/review/build_log/comment",
        ] {
            assert!(quotes_log(pointer), "{pointer}");
        }
        for pointer in [
            "/verdict",
            "/people/reviewer/name",
            "/issues/bsc#1/title",
            "/issues/bsc#1/l3/reproducer",
            "/new_issues/0/title",
            "/testing/install/checks/0/refhost",
            "/issues/bsc#1/comment/x",
        ] {
            assert!(!quotes_log(pointer), "{pointer}");
        }
    }

    #[test]
    fn a_placeholder_is_found_in_a_string_or_a_key_by_its_pointer() {
        let value = serde_json::json!({
            "a": ["x", {"b/c": "see {{log:h1:1}}"}],
            "z": "{{log:h1:2}}",
        });
        assert_eq!(
            log_placeholder(&value, None, "/s"),
            Some(("/s/a/1/b~1c".to_owned(), LOG_REF_OPEN))
        );
        let key = serde_json::json!({"k": {"{{log:h1:1}}": 1}});
        assert_eq!(
            log_placeholder(&key, None, ""),
            Some(("/k/{{log:h1:1}}".to_owned(), LOG_REF_OPEN))
        );
        assert_eq!(
            log_placeholder(&serde_json::json!({"a": "{log:"}), None, ""),
            None
        );
    }

    #[test]
    fn a_placeholder_names_the_opener_of_its_first_reference() {
        let file = serde_json::json!({"comment": "{{file:h1:/t.sh}} then {{log:h1:1}}"});
        assert_eq!(
            unexpanded_log_comment(&file, ""),
            Some(("/comment".to_owned(), FILE_REF_OPEN))
        );
        assert_eq!(
            log_placeholder(&file, None, ""),
            Some(("/comment".to_owned(), FILE_REF_OPEN))
        );
        assert_eq!(
            ref_open("{{log:h1:1}} {{file:h1:/t.sh}}"),
            Some(LOG_REF_OPEN)
        );
    }

    /// Mutation caught: pairing items by index judges `b`'s stored comment
    /// once `a` is removed.
    #[test]
    fn items_with_an_id_are_paired_with_the_stored_item_of_that_id() {
        let stored = serde_json::json!([
            {"id": "a", "comment": "x"},
            {"id": "b", "comment": "see {{log:h1:1}}"},
        ]);
        let shifted = serde_json::json!([{"id": "b", "comment": "see {{log:h1:1}}"}]);
        assert_eq!(log_placeholder(&shifted, Some(&stored), "/n"), None);
        let unknown = serde_json::json!([{"id": "c", "comment": "see {{log:h1:1}}"}]);
        assert_eq!(
            log_placeholder(&unknown, Some(&stored), "/n"),
            Some(("/n/0/comment".to_owned(), LOG_REF_OPEN))
        );
        let plain = serde_json::json!(["see {{log:h1:1}}"]);
        let stored_plain = serde_json::json!(["x", "see {{log:h1:1}}"]);
        assert_eq!(
            log_placeholder(&plain, Some(&stored_plain), "/n"),
            Some(("/n/0".to_owned(), LOG_REF_OPEN))
        );
    }

    #[test]
    fn statistics_is_not_editable() {
        for pointer in [
            "/statistics",
            "/statistics/time",
            "/statistics/time/wall/total",
            "/statistics/time/by_phase/validate",
            "/statistics/tokens/model",
            "/statistics/tokens/by_tool/0/tool",
        ] {
            assert!(!is_editable(pointer), "{pointer}");
            assert!(!is_editable_parent(pointer), "{pointer}");
            assert!(!is_creatable_root(pointer), "{pointer}");
            assert!(!quotes_log(pointer), "{pointer}");
        }
    }

    #[test]
    fn pipeline_facts_and_export_output_are_not_editable() {
        for pointer in [
            "/people/testers",
            "/people/reviewer/slack/ts",
            "/issues/bsc#1/title",
            "/issues/bsc#1/severity",
            "/testing/install/checks/0/refhost",
            "/testing/install/checks/0/after/foo",
            "/testing/openqa/install/verdict",
            "/review/build_log/results",
            "/update/packager",
        ] {
            assert!(!is_editable(pointer), "{pointer}");
        }
    }
}
