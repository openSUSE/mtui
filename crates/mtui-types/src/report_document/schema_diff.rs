//! Comparing a live report schema against the one this build ships.
//!
//! By **value**, never by bytes: the server serves Mojo::JSON's compact,
//! key-sorted encoding while the committed copy is pretty-printed, so a byte
//! comparison would report drift permanently.
//!
//! Additive differences are tolerated by writes; anything else refuses
//! them.

use std::collections::BTreeSet;

use serde_json::Value;

use super::statistics::STATISTICS_DEFS;
use super::{SCHEMA_JSON, escape_token};

/// Human-readable `pointer: detail` lines for every value that differs between
/// `committed` and `live`; empty when they are equal.
#[must_use]
pub fn schema_diffs(committed: &Value, live: &Value) -> Vec<String> {
    let mut out = Vec::new();
    collect_diffs(committed, live, &mut String::new(), &mut out);
    out
}

/// How `live` differs from the schema this build ships: `breaking` refuses
/// writes, `additive` is tolerated (added optional properties outside
/// `new_issues` items, new `$defs` entries without addressing keywords,
/// annotation changes). Each entry is `pointer: detail` with an RFC 6901
/// escaped pointer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaDrift {
    /// Differences that refuse writes: removed or changed properties, new
    /// required or enum values, relaxed constraints, conditional additions,
    /// additions under `new_issues` items, addressing new `$defs` entries.
    pub breaking: Vec<String>,
    /// Tolerated differences: added optional properties (outside `new_issues`
    /// items), new `$defs` entries, annotation (`title`/`description`/
    /// `$comment`/`examples`/`default`/`deprecated`) changes.
    pub additive: Vec<String>,
    /// Whether the live schema serves the `statistics` section. One lacking
    /// exactly that section (a rollback or staging server) is not drift.
    pub statistics_served: bool,
    /// Whether the live schema serves `install.no_targets`. One lacking
    /// exactly that change (a server not yet upgraded) is not drift.
    pub no_targets_served: bool,
}

impl Default for SchemaDrift {
    fn default() -> Self {
        Self {
            breaking: Vec::new(),
            additive: Vec::new(),
            statistics_served: true,
            no_targets_served: true,
        }
    }
}

impl SchemaDrift {
    /// The first [`breaking`](Self::breaking) difference, if any.
    #[must_use]
    pub fn first_breaking(&self) -> Option<&str> {
        self.breaking.first().map(String::as_str)
    }
}

/// Classifies `live` against the schema this build ships (see [`SchemaDrift`]).
/// A `live` lacking `install.not_composed` is not drift and is not recorded.
#[must_use]
pub fn classify_drift(live: &Value) -> SchemaDrift {
    let committed: Value =
        serde_json::from_str(SCHEMA_JSON).expect("the committed schema is valid JSON");
    let mut out = SchemaDrift::default();
    let mut restored = live.clone();
    if lacks_statistics(live) {
        out.statistics_served = false;
        restored["properties"]["statistics"] = committed["properties"]["statistics"].clone();
        for name in STATISTICS_DEFS {
            restored["$defs"][name] = committed["$defs"][name].clone();
        }
    }
    if lacks_no_targets(live) {
        out.no_targets_served = false;
        restore_no_targets(&committed, &mut restored);
    }
    if lacks_not_composed(live) {
        restored["$defs"]["install"]["properties"]["not_composed"] =
            committed["$defs"]["install"]["properties"]["not_composed"].clone();
    }
    walk(&committed, &restored, &mut String::new(), false, &mut out);
    out
}

/// Whether `live` lacks the whole `statistics` section and nothing more of it
/// is left: its root property and every one of its `$defs`.
fn lacks_statistics(live: &Value) -> bool {
    live.get("properties")
        .and_then(Value::as_object)
        .is_some_and(|props| !props.contains_key("statistics"))
        && live
            .get("$defs")
            .and_then(Value::as_object)
            .is_some_and(|defs| STATISTICS_DEFS.iter().all(|name| !defs.contains_key(*name)))
}

const TARGETS: &str = "/$defs/install/properties/targets";
const PRODUCTS: &str = "/$defs/update/properties/products";

/// Whether `live` lacks `install.no_targets` and nothing more of that change
/// is there: no such property, and both lists still bounded by `minItems: 1`.
fn lacks_no_targets(live: &Value) -> bool {
    let at_least_one = |list: &str| {
        live.pointer(list)
            .and_then(|node| node.get("minItems"))
            .and_then(Value::as_u64)
            == Some(1)
    };
    live.pointer("/$defs/install/properties")
        .and_then(Value::as_object)
        .is_some_and(|props| !props.contains_key("no_targets"))
        && at_least_one(TARGETS)
        && at_least_one(PRODUCTS)
}

/// Puts the committed `install.no_targets` change into `restored`, a clone of
/// a schema for which [`lacks_no_targets`] holds. The rule is appended
/// whatever `allOf` holds, so one already there stays a difference; the two
/// live descriptions are overwritten, so they are never reported.
fn restore_no_targets(committed: &Value, restored: &mut Value) {
    restored["$defs"]["install"]["properties"]["no_targets"] =
        committed["$defs"]["install"]["properties"]["no_targets"].clone();
    if let Some(rules) = restored.get_mut("allOf").and_then(Value::as_array_mut) {
        rules.push(committed["allOf"][2].clone());
    }
    for list in [TARGETS, PRODUCTS] {
        if let Some(node) = restored.pointer_mut(list).and_then(Value::as_object_mut) {
            node.remove("minItems");
            node.insert(
                "description".to_owned(),
                committed
                    .pointer(list)
                    .map_or(Value::Null, |c| c["description"].clone()),
            );
        }
    }
}

/// Whether `live` (a rollback or staging server) lacks `install.not_composed`.
/// Not recorded: mtui only sends the key back as served.
fn lacks_not_composed(live: &Value) -> bool {
    live.pointer("/$defs/install/properties")
        .and_then(Value::as_object)
        .is_some_and(|props| !props.contains_key("not_composed"))
}

/// Keywords whose change never affects validation.
fn is_annotation(keyword: &str) -> bool {
    matches!(
        keyword,
        "title" | "description" | "$comment" | "examples" | "default" | "deprecated"
    )
}

/// Whether `path` lies under `new_issues` items, whose typed model denies
/// unknown fields: an addition there fails the whole load, so it refuses
/// writes rather than being tolerated.
fn strict_items(path: &str) -> bool {
    path == "/$defs/new_issues/items" || path.starts_with("/$defs/new_issues/items/")
}

/// Whether the added `$defs` entry's subtree carries an addressing keyword
/// (`$anchor`, `$id`, `$recursiveAnchor`), which can change how references
/// resolve: such a definition is never inert.
fn has_addressing_keyword(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.iter().any(|(key, child)| {
            matches!(key.as_str(), "$anchor" | "$id" | "$recursiveAnchor")
                || has_addressing_keyword(child)
        }),
        Value::Array(items) => items.iter().any(has_addressing_keyword),
        _ => false,
    }
}

/// Pushes one `pointer: detail` entry into `breaking`.
fn push_breaking(path: &str, detail: &str, out: &mut SchemaDrift) {
    let pointer = if path.is_empty() { "/" } else { path };
    out.breaking.push(format!("{pointer}: {detail}"));
}

/// Pushes one `pointer: detail` entry into `additive`.
fn push_additive(path: &str, detail: &str, out: &mut SchemaDrift) {
    let pointer = if path.is_empty() { "/" } else { path };
    out.additive.push(format!("{pointer}: {detail}"));
}

/// Renders a changed leaf the way [`collect_diffs`] does.
fn changed_detail(committed: &Value, live: &Value) -> String {
    format!("{committed} != {live}")
}

/// `true` when both arrays hold the same values regardless of order.
fn same_set(committed: &[Value], live: &[Value]) -> bool {
    committed.len() == live.len()
        && committed.iter().all(|c| live.iter().any(|l| l == c))
        && live.iter().all(|l| committed.iter().any(|c| c == l))
}

fn push_segment(path: &mut String, segment: &str) -> usize {
    let mark = path.len();
    path.push('/');
    path.push_str(segment);
    mark
}

/// Walks two schemas as **schema nodes**: keys are keywords, except under
/// [`walk_names`] where they are property or definition names.
fn walk(
    committed: &Value,
    live: &Value,
    path: &mut String,
    conditional: bool,
    out: &mut SchemaDrift,
) {
    if committed == live {
        return;
    }
    let (Value::Object(a), Value::Object(b)) = (committed, live) else {
        match (committed, live) {
            (Value::Array(a), Value::Array(b)) if a.len() == b.len() => {
                for (index, (av, bv)) in a.iter().zip(b.iter()).enumerate() {
                    let mark = push_segment(path, &index.to_string());
                    walk(av, bv, path, conditional, out);
                    path.truncate(mark);
                }
            }
            _ => push_breaking(path, &changed_detail(committed, live), out),
        }
        return;
    };
    let mut keys: BTreeSet<&String> = a.keys().collect();
    keys.extend(b.keys());
    for key in keys {
        let mark = push_segment(path, &escape_token(key));
        match (a.get(key), b.get(key)) {
            (Some(av), Some(bv)) if av == bv => {}
            (Some(av), Some(bv)) => match key.as_str() {
                "properties" | "$defs" => match (av.as_object(), bv.as_object()) {
                    (Some(ac), Some(bc)) => {
                        let required = if key.as_str() == "properties" {
                            b.get("required").and_then(Value::as_array)
                        } else {
                            None
                        };
                        walk_names(ac, bc, key.as_str(), required, path, conditional, out);
                    }
                    _ => push_breaking(path, &changed_detail(av, bv), out),
                },
                "required" | "enum" => match (av.as_array(), bv.as_array()) {
                    (Some(ac), Some(bc)) if same_set(ac, bc) => {}
                    _ => push_breaking(path, &changed_detail(av, bv), out),
                },
                _ if is_annotation(key) => push_additive(path, "annotation changed", out),
                "items"
                | "additionalProperties"
                | "propertyNames"
                | "contains"
                | "unevaluatedProperties"
                | "unevaluatedItems" => {
                    if av.is_object() && bv.is_object() {
                        walk(av, bv, path, conditional, out);
                    } else {
                        push_breaking(path, &changed_detail(av, bv), out);
                    }
                }
                "if" | "then" | "else" | "not" => {
                    if av.is_object() && bv.is_object() {
                        walk(av, bv, path, true, out);
                    } else {
                        push_breaking(path, &changed_detail(av, bv), out);
                    }
                }
                "allOf" | "anyOf" | "oneOf" => match (av.as_array(), bv.as_array()) {
                    (Some(ac), Some(bc)) if ac.len() == bc.len() => {
                        for (index, (av, bv)) in ac.iter().zip(bc.iter()).enumerate() {
                            let mark = push_segment(path, &index.to_string());
                            walk(av, bv, path, true, out);
                            path.truncate(mark);
                        }
                    }
                    _ => push_breaking(path, &changed_detail(av, bv), out),
                },
                _ => push_breaking(path, &changed_detail(av, bv), out),
            },
            (Some(_), None) => {
                if is_annotation(key) {
                    push_additive(path, "annotation changed", out);
                } else {
                    push_breaking(path, "removed from live", out);
                }
            }
            (None, Some(_)) => {
                if is_annotation(key) {
                    push_additive(path, "annotation changed", out);
                } else {
                    push_breaking(path, "added to live", out);
                }
            }
            (None, None) => unreachable!("key came from one of the two maps"),
        }
        path.truncate(mark);
    }
}

/// Walks the name maps under `properties` or `$defs`: keys are property or
/// definition names, never keywords. `required` is the live parent node's
/// `required` array, consulted only for `properties`.
fn walk_names(
    committed: &serde_json::Map<String, Value>,
    live: &serde_json::Map<String, Value>,
    keyword: &str,
    required: Option<&Vec<Value>>,
    path: &mut String,
    conditional: bool,
    out: &mut SchemaDrift,
) {
    let mut keys: BTreeSet<&String> = committed.keys().collect();
    keys.extend(live.keys());
    for key in keys {
        let mark = push_segment(path, &escape_token(key));
        match (committed.get(key), live.get(key)) {
            (Some(av), Some(bv)) => walk(av, bv, path, conditional, out),
            (Some(_), None) => push_breaking(path, "removed from live", out),
            (None, Some(added)) => {
                if strict_items(path) {
                    push_breaking(
                        path,
                        "added under new_issues items, which deny unknown fields",
                        out,
                    );
                } else if keyword == "$defs" {
                    if has_addressing_keyword(added) {
                        push_breaking(
                            path,
                            "added with an addressing keyword ($anchor/$id/$recursiveAnchor)",
                            out,
                        );
                    } else {
                        push_additive(path, "added to live", out);
                    }
                } else if conditional {
                    push_breaking(path, "added under a conditional", out);
                } else if required.is_some_and(|r| r.iter().any(|v| v == key)) {
                    push_breaking(path, "added to live as required", out);
                } else {
                    push_additive(path, "added to live as optional", out);
                }
            }
            (None, None) => unreachable!("key came from one of the two maps"),
        }
        path.truncate(mark);
    }
}

fn collect_diffs(committed: &Value, live: &Value, path: &mut String, out: &mut Vec<String>) {
    if committed == live {
        return;
    }
    match (committed, live) {
        (Value::Object(a), Value::Object(b)) => {
            let mut keys: BTreeSet<&String> = a.keys().collect();
            keys.extend(b.keys());
            for key in keys {
                let mark = path.len();
                path.push('/');
                path.push_str(key);
                match (a.get(key), b.get(key)) {
                    (Some(av), Some(bv)) => collect_diffs(av, bv, path, out),
                    (Some(_), None) => out.push(format!("{path}: removed from live")),
                    (None, Some(_)) => out.push(format!("{path}: added to live")),
                    (None, None) => unreachable!("key came from one of the two maps"),
                }
                path.truncate(mark);
            }
        }
        (Value::Array(a), Value::Array(b)) if a.len() == b.len() => {
            for (index, (av, bv)) in a.iter().zip(b.iter()).enumerate() {
                let mark = path.len();
                path.push('/');
                path.push_str(&index.to_string());
                collect_diffs(av, bv, path, out);
                path.truncate(mark);
            }
        }
        _ => {
            let pointer = if path.is_empty() { "/" } else { path.as_str() };
            out.push(format!("{pointer}: {committed} != {live}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn committed() -> Value {
        serde_json::from_str(SCHEMA_JSON).unwrap()
    }

    #[test]
    fn identical_values_produce_no_diffs() {
        let v = serde_json::json!({"a": 1, "b": [1, 2, {"c": "x"}]});
        assert!(schema_diffs(&v, &v).is_empty());
    }

    #[test]
    fn a_changed_leaf_reports_its_pointer() {
        let committed = serde_json::json!({"properties": {"kind": {"const": "1.0"}}});
        let live = serde_json::json!({"properties": {"kind": {"const": "1.1"}}});
        assert_eq!(
            schema_diffs(&committed, &live),
            vec!["/properties/kind/const: \"1.0\" != \"1.1\""]
        );
    }

    #[test]
    fn an_added_key_is_reported() {
        let committed = serde_json::json!({"a": 1});
        let live = serde_json::json!({"a": 1, "b": 2});
        assert_eq!(schema_diffs(&committed, &live), vec!["/b: added to live"]);
    }

    #[test]
    fn a_removed_key_is_reported() {
        let committed = serde_json::json!({"a": 1, "b": 2});
        let live = serde_json::json!({"a": 1});
        assert_eq!(
            schema_diffs(&committed, &live),
            vec!["/b: removed from live"]
        );
    }

    #[test]
    fn the_shipped_schema_does_not_drift_from_itself() {
        assert_eq!(classify_drift(&committed()), SchemaDrift::default());
    }

    /// The live form is compact where the committed copy is pretty-printed.
    #[test]
    fn a_reformatted_but_equal_schema_is_not_drift() {
        let compact = serde_json::to_string(&committed()).unwrap();
        assert_ne!(compact, SCHEMA_JSON, "the two forms must differ as bytes");
        let live: Value = serde_json::from_str(&compact).unwrap();
        assert_eq!(classify_drift(&live), SchemaDrift::default());
    }

    #[test]
    fn a_changed_description_reports_its_pointer() {
        let mut live = committed();
        let (pointer, original) = first_description(&live).expect("the schema has descriptions");
        *live.pointer_mut(&pointer).unwrap() = Value::String(format!("{original} (changed)"));

        assert!(
            schema_diffs(&committed(), &live)
                .iter()
                .any(|d| d.starts_with(&pointer)),
            "schema_diffs still reports {pointer}"
        );
        let drift = classify_drift(&live);
        assert!(drift.breaking.is_empty(), "{}", drift.breaking.join(", "));
        assert!(
            drift.additive.iter().any(|d| d.starts_with(&pointer)),
            "{}",
            drift.additive.join(", ")
        );
    }

    #[test]
    fn an_added_optional_top_level_property_is_additive() {
        let mut live = committed();
        live["properties"]["zz_top"] = serde_json::json!({"type": "object"});

        let drift = classify_drift(&live);
        assert!(drift.breaking.is_empty(), "{}", drift.breaking.join(", "));
        assert_eq!(
            drift.additive,
            vec!["/properties/zz_top: added to live as optional"]
        );
    }

    #[test]
    fn an_added_required_property_is_breaking() {
        let mut live = committed();
        live["properties"]["zz_top"] = serde_json::json!({"type": "object"});
        live["required"]
            .as_array_mut()
            .unwrap()
            .push(Value::from("zz_top"));

        let drift = classify_drift(&live);
        assert!(
            drift
                .breaking
                .iter()
                .any(|d| d.starts_with("/properties/zz_top")),
            "{}",
            drift.breaking.join(", ")
        );
        assert!(
            !drift
                .additive
                .iter()
                .any(|d| d.starts_with("/properties/zz_top")),
            "{}",
            drift.additive.join(", ")
        );
    }

    #[test]
    fn an_added_nested_optional_property_is_additive() {
        let mut live = committed();
        live["$defs"]["issue"]["properties"]["zz"] = serde_json::json!({"type": "string"});

        let drift = classify_drift(&live);
        assert!(drift.breaking.is_empty(), "{}", drift.breaking.join(", "));
        assert_eq!(
            drift.additive,
            vec!["/$defs/issue/properties/zz: added to live as optional"]
        );
    }

    #[test]
    fn a_removed_property_is_breaking() {
        let mut live = committed();
        live["$defs"]["issue"]["properties"]
            .as_object_mut()
            .unwrap()
            .remove("comment");

        let drift = classify_drift(&live);
        assert!(
            drift
                .breaking
                .iter()
                .any(|d| d.starts_with("/$defs/issue/properties/comment")),
            "{}",
            drift.breaking.join(", ")
        );
    }

    #[test]
    fn a_changed_property_type_is_breaking() {
        let mut live = committed();
        live["$defs"]["issue"]["properties"]["title"]["type"] = serde_json::json!("integer");

        let drift = classify_drift(&live);
        assert!(
            drift
                .breaking
                .iter()
                .any(|d| d.starts_with("/$defs/issue/properties/title/type")),
            "{}",
            drift.breaking.join(", ")
        );
    }

    #[test]
    fn a_new_enum_value_is_breaking() {
        let mut live = committed();
        live["$defs"]["issue"]["properties"]["status"]["enum"]
            .as_array_mut()
            .unwrap()
            .push(Value::from("NEEDS_RETEST"));

        let drift = classify_drift(&live);
        assert!(
            drift
                .breaking
                .iter()
                .any(|d| d.starts_with("/$defs/issue/properties/status/enum")),
            "{}",
            drift.breaking.join(", ")
        );
    }

    #[test]
    fn a_relaxed_constraint_is_breaking() {
        let mut without_min_length = committed();
        without_min_length["$defs"]["update"]["properties"]["category"]
            .as_object_mut()
            .unwrap()
            .remove("minLength");
        let drift = classify_drift(&without_min_length);
        assert!(
            drift
                .breaking
                .iter()
                .any(|d| d.starts_with("/$defs/update/properties/category/minLength")),
            "{}",
            drift.breaking.join(", ")
        );

        let mut without_required = committed();
        without_required["$defs"]["issue"]["required"] = serde_json::json!(["title"]);
        let drift = classify_drift(&without_required);
        assert!(
            drift
                .breaking
                .iter()
                .any(|d| d.starts_with("/$defs/issue/required")),
            "{}",
            drift.breaking.join(", ")
        );
    }

    #[test]
    fn a_property_added_under_a_conditional_is_breaking() {
        let mut live = committed();
        live["allOf"][0]["if"]["properties"]["zz"] = serde_json::json!({"type": "string"});

        let drift = classify_drift(&live);
        assert!(
            drift
                .breaking
                .iter()
                .any(|d| d.starts_with("/allOf/0/if/properties/zz")),
            "{}",
            drift.breaking.join(", ")
        );
        assert!(
            !drift.additive.iter().any(|d| d.contains("zz")),
            "{}",
            drift.additive.join(", ")
        );
    }

    #[test]
    fn a_new_def_is_additive() {
        let mut live = committed();
        live["$defs"]["zz"] = serde_json::json!({"type": "object"});

        let drift = classify_drift(&live);
        assert!(drift.breaking.is_empty(), "{}", drift.breaking.join(", "));
        assert_eq!(drift.additive, vec!["/$defs/zz: added to live"]);
    }

    #[test]
    fn an_annotation_change_is_additive_but_listed() {
        let mut live = committed();
        let (pointer, original) = first_description(&live).expect("the schema has descriptions");
        *live.pointer_mut(&pointer).unwrap() = Value::String(format!("{original} (changed)"));

        let drift = classify_drift(&live);
        assert!(drift.breaking.is_empty(), "{}", drift.breaking.join(", "));
        assert!(
            drift.additive.iter().any(|d| d.starts_with(&pointer)),
            "{}",
            drift.additive.join(", ")
        );
        assert!(
            schema_diffs(&committed(), &live)
                .iter()
                .any(|d| d.starts_with(&pointer)),
            "schema_diffs still reports {pointer}"
        );
    }

    #[test]
    fn a_property_named_like_a_keyword_is_a_property() {
        let mut live = committed();
        live["$defs"]["issue"]["properties"]["description"] = serde_json::json!({"type": "string"});
        live["$defs"]["issue"]["properties"]["minLength"] = serde_json::json!({"type": "string"});

        let drift = classify_drift(&live);
        assert!(drift.breaking.is_empty(), "{}", drift.breaking.join(", "));
        assert_eq!(drift.additive.len(), 2, "{}", drift.additive.join(", "));

        let mut live = committed();
        live["$defs"]["issue"]["properties"]["comment"]["type"] = serde_json::json!("integer");
        let drift = classify_drift(&live);
        assert!(
            drift
                .breaking
                .iter()
                .any(|d| d.starts_with("/$defs/issue/properties/comment/type")),
            "{}",
            drift.breaking.join(", ")
        );
    }

    #[test]
    fn a_reordered_required_is_not_drift() {
        let mut live = committed();
        let required = live["required"].as_array().unwrap().clone();
        live["required"] = Value::Array(required.into_iter().rev().collect());

        assert_eq!(classify_drift(&live), SchemaDrift::default());
    }

    #[test]
    fn an_added_keyword_is_breaking() {
        let mut live = committed();
        live["$defs"]["issue"]["properties"]["title"]["minLength"] = serde_json::json!(1);

        let drift = classify_drift(&live);
        assert!(
            drift
                .breaking
                .iter()
                .any(|d| d.starts_with("/$defs/issue/properties/title/minLength")),
            "{}",
            drift.breaking.join(", ")
        );
    }

    #[test]
    fn an_added_new_issues_item_property_is_breaking() {
        // `NewIssue` denies unknown fields: a live property the model cannot
        // parse fails the whole load, so it is never tolerated.
        let mut live = committed();
        live["$defs"]["new_issues"]["items"]["properties"]["zz"] =
            serde_json::json!({"type": "string"});

        let drift = classify_drift(&live);
        assert!(drift.additive.is_empty(), "{}", drift.additive.join(", "));
        assert!(
            drift
                .breaking
                .iter()
                .any(|d| d.starts_with("/$defs/new_issues/items/properties/zz")),
            "{}",
            drift.breaking.join(", ")
        );
    }

    #[test]
    fn an_added_new_issues_item_annotation_is_still_additive() {
        let mut live = committed();
        live["$defs"]["new_issues"]["items"]["properties"]["title"]["description"] =
            serde_json::json!("changed");

        let drift = classify_drift(&live);
        assert!(drift.breaking.is_empty(), "{}", drift.breaking.join(", "));
        assert!(
            drift
                .additive
                .iter()
                .any(|d| d.starts_with("/$defs/new_issues/items/properties/title/description")),
            "{}",
            drift.additive.join(", ")
        );
    }

    #[test]
    fn annotation_keywords_default_and_deprecated_are_additive() {
        let mut live = committed();
        live["$defs"]["issue"]["properties"]["title"]["default"] = serde_json::json!("t");
        live["$defs"]["issue"]["properties"]["title"]["deprecated"] = serde_json::json!(true);

        let drift = classify_drift(&live);
        assert!(drift.breaking.is_empty(), "{}", drift.breaking.join(", "));
        assert_eq!(drift.additive.len(), 2, "{}", drift.additive.join(", "));
    }

    #[test]
    fn an_added_read_only_keyword_is_breaking() {
        let mut live = committed();
        live["$defs"]["issue"]["properties"]["title"]["readOnly"] = serde_json::json!(true);

        let drift = classify_drift(&live);
        assert!(
            drift
                .breaking
                .iter()
                .any(|d| d.starts_with("/$defs/issue/properties/title/readOnly")),
            "{}",
            drift.breaking.join(", ")
        );
    }

    #[test]
    fn a_new_def_with_an_anchor_keyword_is_breaking() {
        for (keyword, value) in [
            ("$anchor", serde_json::json!("zz")),
            ("$id", serde_json::json!("https://example.invalid/zz")),
            ("$recursiveAnchor", serde_json::json!(true)),
        ] {
            let mut live = committed();
            let mut def = serde_json::json!({"type": "object"});
            def[keyword] = value;
            live["$defs"]["zz"] = def;

            let drift = classify_drift(&live);
            assert!(
                drift.breaking.iter().any(|d| d.starts_with("/$defs/zz")),
                "{keyword}: {}",
                drift.breaking.join(", ")
            );
            assert!(
                !drift.additive.iter().any(|d| d.starts_with("/$defs/zz")),
                "{keyword}: {}",
                drift.additive.join(", ")
            );
        }

        // Nested under objects and arrays alike.
        for def in [
            serde_json::json!({"type": "object", "properties": {"p": {"$anchor": "zz"}}}),
            serde_json::json!({"anyOf": [{"$id": "https://example.invalid/zz"}]}),
        ] {
            let mut live = committed();
            live["$defs"]["zz"] = def;

            let drift = classify_drift(&live);
            assert!(
                drift.breaking.iter().any(|d| d.starts_with("/$defs/zz")),
                "{}",
                drift.breaking.join(", ")
            );
        }
    }

    /// The first schema served with `statistics`, the last without
    /// `install.no_targets`.
    fn deployed() -> Value {
        serde_json::from_str(crate::fixtures::SCHEMA_DEPLOYED).unwrap()
    }

    fn breaking_pointers(drift: &SchemaDrift) -> Vec<&str> {
        drift
            .breaking
            .iter()
            .map(|d| d.split_once(": ").expect("pointer: detail").0)
            .collect()
    }

    fn without_statistics(mut live: Value) -> Value {
        live["properties"]
            .as_object_mut()
            .unwrap()
            .remove("statistics")
            .expect("the schema has /properties/statistics");
        for name in STATISTICS_DEFS {
            live["$defs"]
                .as_object_mut()
                .unwrap()
                .remove(name)
                .expect("the schema has every statistics $def");
        }
        live
    }

    /// Mutations caught: the tolerance removed (four breaking entries), or the
    /// two descriptions not restored (two additive ones).
    #[test]
    fn deployed_schema_is_not_drift() {
        assert_eq!(
            classify_drift(&deployed()),
            SchemaDrift {
                no_targets_served: false,
                ..SchemaDrift::default()
            }
        );
    }

    /// Mutation caught: the test for the absent property dropped.
    #[test]
    fn no_targets_added_alone_is_breaking() {
        let mut live = deployed();
        live["$defs"]["install"]["properties"]["no_targets"] =
            committed()["$defs"]["install"]["properties"]["no_targets"].clone();

        let drift = classify_drift(&live);
        assert_eq!(
            breaking_pointers(&drift),
            [
                "/$defs/install/properties/targets/minItems",
                "/$defs/update/properties/products/minItems",
                "/allOf"
            ]
        );
        assert!(drift.no_targets_served);
    }

    /// Mutation caught: the test of `targets.minItems` dropped.
    #[test]
    fn targets_min_items_removed_alone_is_breaking() {
        let mut live = deployed();
        live.pointer_mut(TARGETS)
            .and_then(Value::as_object_mut)
            .unwrap()
            .remove("minItems")
            .expect("the deployed schema bounds targets");

        let drift = classify_drift(&live);
        assert_eq!(
            breaking_pointers(&drift),
            [
                "/$defs/install/properties/no_targets",
                "/$defs/update/properties/products/minItems",
                "/allOf"
            ]
        );
        assert!(drift.no_targets_served);
    }

    /// Mutation caught: the test of `products.minItems` dropped.
    #[test]
    fn products_min_items_removed_alone_is_breaking() {
        let mut live = deployed();
        live.pointer_mut(PRODUCTS)
            .and_then(Value::as_object_mut)
            .unwrap()
            .remove("minItems")
            .expect("the deployed schema bounds products");

        let drift = classify_drift(&live);
        assert_eq!(
            breaking_pointers(&drift),
            [
                "/$defs/install/properties/no_targets",
                "/$defs/install/properties/targets/minItems",
                "/allOf"
            ]
        );
        assert!(drift.no_targets_served);
    }

    /// Mutation caught: the rule pushed only when the live schema has none.
    #[test]
    fn the_no_targets_rule_added_alone_is_breaking() {
        let mut live = deployed();
        live["allOf"]
            .as_array_mut()
            .unwrap()
            .push(committed()["allOf"][2].clone());

        assert_eq!(breaking_pointers(&classify_drift(&live)), ["/allOf"]);
    }

    /// Mutation caught: `allOf` replaced wholesale by the committed one.
    #[test]
    fn a_changed_rule_beside_a_missing_no_targets_is_breaking() {
        let mut live = deployed();
        live["allOf"][0]["then"]["required"] = serde_json::json!(["review", "comment"]);

        assert_eq!(
            breaking_pointers(&classify_drift(&live)),
            ["/allOf/0/then/required"]
        );
    }

    /// Mutation caught: `minItems` tested for presence, not for `1`.
    #[test]
    fn a_min_items_other_than_one_is_breaking() {
        for bound in [TARGETS, PRODUCTS] {
            let mut live = deployed();
            live.pointer_mut(bound).unwrap()["minItems"] = serde_json::json!(2);

            let drift = classify_drift(&live);
            assert!(
                breaking_pointers(&drift).contains(&format!("{bound}/minItems").as_str()),
                "{bound}: {}",
                drift.breaking.join(", ")
            );
            assert!(drift.no_targets_served, "{bound}");
        }
    }

    /// Mutation caught: a list node replaced whole by the committed one.
    #[test]
    fn another_keyword_beside_min_items_is_breaking() {
        for list in [TARGETS, PRODUCTS] {
            let mut live = deployed();
            live.pointer_mut(list).unwrap()["maxItems"] = serde_json::json!(5);

            let drift = classify_drift(&live);
            assert_eq!(
                breaking_pointers(&drift),
                [format!("{list}/maxItems")],
                "{list}"
            );
            assert!(!drift.no_targets_served, "{list}");
        }
    }

    #[test]
    fn another_removal_beside_a_missing_no_targets_is_breaking() {
        let mut live = deployed();
        live["properties"].as_object_mut().unwrap().remove("review");

        let drift = classify_drift(&live);
        assert_eq!(
            drift.breaking,
            vec!["/properties/review: removed from live"]
        );
        assert!(drift.additive.is_empty(), "{}", drift.additive.join(", "));
    }

    /// Mutation caught: a mis-vendored hunk of the schema.
    #[test]
    fn the_shipped_schema_carries_the_no_targets_rule_and_definition() {
        let schema = committed();
        assert_eq!(
            schema["allOf"][2],
            serde_json::json!({
                "$comment": "Nothing to install is said explicitly, never by an empty list alone.",
                "if": {"required": ["install"], "properties": {"install": {"required": ["no_targets"]}}},
                "then": {"properties": {
                    "workflow": {"const": "gitea"},
                    "install": {"properties": {"targets": {"maxItems": 0}}},
                    "update": {"properties": {"products": {"maxItems": 0}}}
                }},
                "else": {"properties": {
                    "install": {"properties": {"targets": {"minItems": 1}}},
                    "update": {"properties": {"products": {"minItems": 1}}}
                }}
            })
        );
        assert_eq!(schema["allOf"].as_array().unwrap().len(), 3);
        assert_eq!(
            schema["$defs"]["install"]["properties"]["no_targets"],
            serde_json::json!({
                "description": "Present when the update has nothing to install, so `targets` and `update.products` are empty.",
                "type": "object",
                "additionalProperties": false,
                "required": ["reason", "searched"],
                "properties": {
                    "reason": {
                        "description": "`not_composed`: no product repository of the pull request holds any of its RPMs.",
                        "enum": ["not_composed"]
                    },
                    "searched": {
                        "description": "Product repositories that were searched.",
                        "type": "array",
                        "minItems": 1,
                        "items": {"type": "string", "format": "uri"}
                    }
                }
            })
        );
        for bound in [TARGETS, PRODUCTS] {
            assert_eq!(
                schema.pointer(bound).unwrap().get("minItems"),
                None,
                "{bound}"
            );
        }
    }

    /// Mutation caught: one tolerance applied instead of the other.
    #[test]
    fn a_schema_lacking_statistics_and_no_targets_is_not_drift() {
        assert_eq!(
            classify_drift(&without_statistics(deployed())),
            SchemaDrift {
                statistics_served: false,
                no_targets_served: false,
                ..SchemaDrift::default()
            }
        );
    }

    /// The schema served with `install.not_composed`.
    fn with_not_composed() -> Value {
        serde_json::from_str(crate::fixtures::SCHEMA_NOT_COMPOSED).unwrap()
    }

    fn without_not_composed(mut live: Value) -> Value {
        live["$defs"]["install"]["properties"]
            .as_object_mut()
            .unwrap()
            .remove("not_composed")
            .expect("the schema has install.not_composed");
        live
    }

    /// Mutation caught: a mis-vendored `install.not_composed`, its
    /// description included.
    #[test]
    fn the_shipped_not_composed_is_the_served_one() {
        assert_eq!(
            classify_drift(&with_not_composed()),
            SchemaDrift {
                no_targets_served: false,
                ..SchemaDrift::default()
            }
        );
    }

    /// Alone and beside each tolerated gap. Mutation caught: the property not
    /// restored.
    #[test]
    fn a_schema_lacking_not_composed_is_not_drift() {
        let alone = without_not_composed(committed());
        let no_targets_too = without_not_composed(with_not_composed());
        for (name, live, statistics_served, no_targets_served) in [
            ("alone", alone.clone(), true, true),
            ("statistics", without_statistics(alone), false, true),
            ("no_targets", no_targets_too.clone(), true, false),
            ("both", without_statistics(no_targets_too), false, false),
        ] {
            assert_eq!(
                classify_drift(&live),
                SchemaDrift {
                    statistics_served,
                    no_targets_served,
                    ..SchemaDrift::default()
                },
                "{name}"
            );
        }
    }

    /// Mutation caught: the committed property restored over a served one.
    #[test]
    fn a_not_composed_of_another_constraint_is_breaking() {
        const AT: &str = "/$defs/install/properties/not_composed";
        for (keyword, value) in [
            (
                "/additionalProperties/items/pattern",
                serde_json::json!("^.+$"),
            ),
            ("/additionalProperties/minItems", serde_json::json!(0)),
            (
                "/additionalProperties/uniqueItems",
                serde_json::json!(false),
            ),
            ("/type", serde_json::json!("array")),
        ] {
            for served in [committed(), with_not_composed()] {
                let mut live = served;
                *live
                    .pointer_mut(&format!("{AT}{keyword}"))
                    .expect("the served property has the keyword") = value.clone();

                assert_eq!(
                    breaking_pointers(&classify_drift(&live)),
                    [format!("{AT}{keyword}")],
                );
            }
        }
    }

    /// Mutation caught: the whole `install` definition restored.
    #[test]
    fn another_removal_beside_a_missing_not_composed_is_breaking() {
        let mut live = without_not_composed(committed());
        live["$defs"]["install"]["properties"]
            .as_object_mut()
            .unwrap()
            .remove("test_platforms")
            .unwrap();

        assert_eq!(
            classify_drift(&live).breaking,
            vec!["/$defs/install/properties/test_platforms: removed from live"]
        );
    }

    #[test]
    fn missing_statistics_is_tolerated_and_unserved() {
        let drift = classify_drift(&without_statistics(committed()));
        assert!(drift.breaking.is_empty(), "{}", drift.breaking.join(", "));
        assert!(drift.additive.is_empty(), "{}", drift.additive.join(", "));
        assert!(!drift.statistics_served);
    }

    #[test]
    fn another_removal_is_still_breaking() {
        let mut beside = without_statistics(committed());
        beside["properties"]
            .as_object_mut()
            .unwrap()
            .remove("review");
        let drift = classify_drift(&beside);
        assert_eq!(
            drift.breaking,
            vec!["/properties/review: removed from live"]
        );

        let mut one_def = committed();
        one_def["$defs"].as_object_mut().unwrap().remove("seconds");
        let drift = classify_drift(&one_def);
        assert_eq!(drift.breaking, vec!["/$defs/seconds: removed from live"]);
        assert!(drift.statistics_served);

        let mut property_only = committed();
        property_only["properties"]
            .as_object_mut()
            .unwrap()
            .remove("statistics");
        let drift = classify_drift(&property_only);
        assert_eq!(
            drift.breaking,
            vec!["/properties/statistics: removed from live"]
        );

        let mut partial = property_only;
        partial["$defs"].as_object_mut().unwrap().remove("seconds");
        let drift = classify_drift(&partial);
        assert_eq!(
            drift.breaking,
            vec![
                "/$defs/seconds: removed from live",
                "/properties/statistics: removed from live"
            ]
        );
        assert!(drift.statistics_served);
    }

    #[test]
    fn pointers_are_escaped() {
        let mut live = committed();
        live["properties"]["a/b"] = serde_json::json!({"type": "object"});

        let drift = classify_drift(&live);
        assert!(drift.breaking.is_empty(), "{}", drift.breaking.join(", "));
        assert_eq!(
            drift.additive,
            vec!["/properties/a~1b: added to live as optional"]
        );
    }

    /// JSON pointer and text of some `description` in `v`.
    fn first_description(v: &Value) -> Option<(String, String)> {
        fn walk(v: &Value, path: &mut String) -> Option<(String, String)> {
            match v {
                Value::Object(map) => {
                    for (key, child) in map {
                        let mark = path.len();
                        path.push('/');
                        path.push_str(&crate::report_document::escape_token(key));
                        if key == "description"
                            && let Value::String(text) = child
                        {
                            return Some((path.clone(), text.clone()));
                        }
                        if let Some(found) = walk(child, path) {
                            return Some(found);
                        }
                        path.truncate(mark);
                    }
                    None
                }
                Value::Array(items) => {
                    for (index, child) in items.iter().enumerate() {
                        let mark = path.len();
                        path.push_str(&format!("/{index}"));
                        if let Some(found) = walk(child, path) {
                            return Some(found);
                        }
                        path.truncate(mark);
                    }
                    None
                }
                _ => None,
            }
        }
        walk(v, &mut String::new())
    }
}
