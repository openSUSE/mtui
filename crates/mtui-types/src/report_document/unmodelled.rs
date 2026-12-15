//! The server copy's keys the typed [`ReportDocument`] does not model, kept to
//! send back unchanged on upload.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use serde_json::Value;

use super::ReportDocument;
use super::statistics::Section;

/// What the server copy behind the typed document carries beyond the model.
///
/// `Kept` holds the server copy the typed document was parsed from, but only
/// when that copy carries something the typed parse dropped. `Unreadable`
/// means the body parsed as a [`ReportDocument`] but not as a [`Value`] (a
/// `1e400`, a lone surrogate, or nesting past `serde_json`'s 128 levels), so
/// what it carries beyond the model is unknown.
#[derive(Debug, Clone, Default)]
pub enum Unmodelled {
    /// The server copy held nothing beyond the typed model.
    #[default]
    None,
    /// The server copy held keys the typed parse dropped; grafted back on upload.
    Kept(Arc<KeptKeys>),
    /// The server copy could not be read whole, so its extra keys are unknown:
    /// the body parsed as a [`ReportDocument`] but not as a [`Value`] (a
    /// `1e400`, a lone surrogate, or nesting past `serde_json`'s 128 levels,
    /// which the typed parse skips unchecked).
    Unreadable,
}

/// The server copy (`raw`) the typed document was parsed from, that parse
/// re-serialised (`base`), and the unknown keys between them (`pointers`).
#[derive(Debug, PartialEq)]
pub struct KeptKeys {
    raw: Value,
    base: Value,
    pointers: Vec<String>,
}

impl Unmodelled {
    /// Derives the unmodelled keys from the body `document` was parsed from.
    /// `Unreadable` when the body is not whole-JSON-readable; [`None`](Self::None)
    /// when it holds nothing the typed parse dropped. An explicit `null` on a
    /// key the model omits is not unmodelled: only `new_issues` items allow
    /// `null`, so every other one reserializes to nothing.
    #[must_use]
    pub fn of(raw: &str, document: &ReportDocument) -> Self {
        let original: Value = match serde_json::from_str(raw) {
            Ok(original) => original,
            Err(_) => return Self::Unreadable,
        };
        let base = serde_json::to_value(document).expect("ReportDocument always serializes");
        let (pointers, _) = dropped_for_keep(&original, &base);
        if pointers.is_empty() {
            Self::None
        } else {
            Self::Kept(Arc::new(KeptKeys {
                raw: original,
                base,
                pointers,
            }))
        }
    }

    /// The unknown keys' pointers; empty unless [`Kept`](Self::Kept).
    #[must_use]
    pub fn pointers(&self) -> &[String] {
        match self {
            Self::Kept(keys) => &keys.pointers,
            Self::None | Self::Unreadable => &[],
        }
    }

    /// The upload body for `edited`: today's serialisation, except `Kept`
    /// grafts the server copy's unmodelled keys back over it.
    ///
    /// # Errors
    ///
    /// When the edited document itself does not serialize.
    pub fn body(&self, edited: &ReportDocument) -> Result<UploadBody, serde_json::Error> {
        self.body_with(edited, None)
    }

    /// [`body`](Self::body), with its `statistics` member replaced by
    /// `statistics` when given.
    ///
    /// # Errors
    ///
    /// When the edited document itself does not serialize.
    pub fn body_with(
        &self,
        edited: &ReportDocument,
        statistics: Option<&Section>,
    ) -> Result<UploadBody, serde_json::Error> {
        let Some(statistics) = statistics else {
            return self.graft_body(edited);
        };
        let UploadBody { json, lost } = self.graft_body(edited)?;
        let mut body: Value = serde_json::from_str(&json)?;
        if let Value::Object(root) = &mut body {
            root.remove("statistics");
        }
        let mut json = serde_json::to_string(&body)?;
        // Spliced as text into the document's object: a section mtui cannot
        // read goes back as it came.
        if let Section::Json(section) = statistics
            && json.pop() == Some('}')
        {
            if !json.ends_with('{') {
                json.push(',');
            }
            json.push_str("\"statistics\":");
            json.push_str(section.get());
            json.push('}');
        }
        Ok(UploadBody { json, lost })
    }

    fn graft_body(&self, edited: &ReportDocument) -> Result<UploadBody, serde_json::Error> {
        match self {
            Self::Kept(keys) => {
                let mut body = serde_json::to_value(edited)?;
                let mut lost = Vec::new();
                graft(
                    &mut body,
                    &keys.raw,
                    &keys.base,
                    &keys.pointers,
                    &KeptTree::new(&keys.pointers),
                    &mut lost,
                );
                Ok(UploadBody {
                    json: serde_json::to_string(&body)?,
                    lost,
                })
            }
            Self::None | Self::Unreadable => Ok(UploadBody {
                json: serde_json::to_string(edited)?,
                lost: Vec::new(),
            }),
        }
    }
}

/// An upload body, with the kept pointers it could not carry.
#[derive(Debug)]
pub struct UploadBody {
    /// The serialised document to send.
    pub json: String,
    /// Kept pointers under an array element the edit changed or removed, or
    /// whose server twin could not be found: their keys are not sent back.
    pub lost: Vec<String>,
}

/// Like [`dropped_pointers`](super::dropped_pointers), except a raw `null`
/// whose key the model omits is not a kept key: grafting it back would add a
/// key today's serialisation drops, which the schema rejects everywhere but
/// `new_issues` items. Also feeds the load log, so explicit nulls are not
/// logged as unmodelled. Returned beside them, the pointers lost because
/// their list entry has no content twin: the keys the same-index entry lacks
/// when that one is unpaired too, else the entry itself.
pub(crate) fn dropped_for_keep(
    original: &Value,
    round_tripped: &Value,
) -> (Vec<String>, Vec<String>) {
    let mut out = Vec::new();
    let mut unmatched = Vec::new();
    collect_for_keep(
        original,
        round_tripped,
        &mut String::new(),
        &mut out,
        &mut unmatched,
    );
    (out, unmatched)
}

fn collect_for_keep(
    original: &Value,
    round_tripped: &Value,
    path: &mut String,
    out: &mut Vec<String>,
    unmatched: &mut Vec<String>,
) {
    match (original, round_tripped) {
        (Value::Object(orig_map), Value::Object(rt_map)) => {
            for (key, orig_val) in orig_map {
                let mark = path.len();
                path.push('/');
                path.push_str(&super::escape_token(key));
                match rt_map.get(key) {
                    Some(rt_val) => collect_for_keep(orig_val, rt_val, path, out, unmatched),
                    None if orig_val.is_null() => {}
                    None => out.push(path.clone()),
                }
                path.truncate(mark);
            }
        }
        (Value::Array(orig_arr), Value::Array(rt_arr)) => {
            // Pair by content like graft does: a re-derived order must not
            // report the reordered known keys as dropped. Pointers stay
            // raw-based, so the path follows the original twin.
            let rt_to_orig = pair_by_content(rt_arr, orig_arr, |rt_val, orig_val| {
                stripped_eq(orig_val, rt_val)
            });
            let mut reached = vec![false; orig_arr.len()];
            for (j, rt_val) in rt_arr.iter().enumerate() {
                if let Some(k) = rt_to_orig[j] {
                    reached[k] = true;
                    let mark = path.len();
                    path.push('/');
                    path.push_str(&k.to_string());
                    collect_for_keep(&orig_arr[k], rt_val, path, out, unmatched);
                    path.truncate(mark);
                }
            }
            for (k, _) in reached.iter().enumerate().filter(|(_, hit)| !**hit) {
                let mark = path.len();
                path.push('/');
                path.push_str(&k.to_string());
                match rt_arr.get(k) {
                    Some(rt_val) if rt_to_orig[k].is_none() => {
                        let mut dropped = Vec::new();
                        collect_for_keep(&orig_arr[k], rt_val, path, &mut dropped, unmatched);
                        unmatched.append(&mut dropped);
                    }
                    _ => unmatched.push(path.clone()),
                }
                path.truncate(mark);
            }
        }
        _ => {}
    }
}

/// For each element of `left`, the first unused element of `right`
/// satisfying `eq`, trying the same index first so ordered arrays pair in
/// linear time.
fn pair_by_content<T>(
    left: &[T],
    right: &[T],
    mut eq: impl FnMut(&T, &T) -> bool,
) -> Vec<Option<usize>> {
    let mut used = vec![false; right.len()];
    let mut out = vec![None; left.len()];
    for (i, l) in left.iter().enumerate() {
        let twin = (i < right.len() && !used[i] && eq(l, &right[i]))
            .then_some(i)
            .or_else(|| {
                right
                    .iter()
                    .enumerate()
                    .find(|(k, r)| !used[*k] && eq(l, r))
                    .map(|(k, _)| k)
            });
        if let Some(k) = twin {
            used[k] = true;
            out[i] = Some(k);
        }
    }
    out
}

/// The kept pointers as a tree of their escaped tokens. Each node holds the
/// range of `pointers` at or under it, contiguous because `collect_for_keep`
/// walks depth-first.
#[derive(Debug)]
struct KeptTree {
    range: Range<usize>,
    children: HashMap<String, KeptTree>,
}

impl KeptTree {
    fn new(pointers: &[String]) -> Self {
        let mut root = Self {
            range: 0..pointers.len(),
            children: HashMap::new(),
        };
        for (i, pointer) in pointers.iter().enumerate() {
            let mut node = &mut root;
            for token in pointer.split('/').skip(1) {
                node = node
                    .children
                    .entry(token.to_owned())
                    .or_insert_with(|| Self {
                        range: i..i,
                        children: HashMap::new(),
                    });
                debug_assert_eq!(node.range.end, i, "kept pointers are not depth-first");
                node.range.end = i + 1;
            }
        }
        root
    }
}

/// Copies every key `raw` has and `base` lacks into `edited`, at any depth.
/// Typed wins: a key the edit cleared or deleted stays cleared, and values
/// mtui models are never taken from `raw`. Callers pass the kept pointers
/// and the [`KeptTree`] node at the current path: subtrees with nothing kept
/// under them are taken from the typed value as-is, never descended into.
/// Array elements pair by content, never by index: each `base` element first
/// finds its `raw` twin with unknown keys ignored ([`stripped_eq`]), so a
/// re-derived order such as `new_issues` still pairs each element with its
/// own keys. An `edited` element pairs with the first unused typed-equal
/// `base` element. An element edited in place reads the same as one removed
/// and another added, so an unpaired element's unknown keys go and their
/// pointers are pushed to `lost`. Elements identical but for unknown keys are
/// interchangeable. An explicit `null` the model omits is never grafted: it
/// reserializes to nothing.
fn graft(
    edited: &mut Value,
    raw: &Value,
    base: &Value,
    pointers: &[String],
    kept: &KeptTree,
    lost: &mut Vec<String>,
) {
    match (edited, raw, base) {
        (Value::Object(edited_map), Value::Object(raw_map), Value::Object(base_map)) => {
            for (key, raw_val) in raw_map {
                let Some(child) = kept.children.get(&super::escape_token(key)) else {
                    continue;
                };
                match (base_map.get(key), edited_map.get_mut(key)) {
                    (None, None) => {
                        // An explicit `null` the model omits reserializes
                        // to nothing; grafting it back would add a key
                        // the schema rejects everywhere but `new_issues`
                        // items.
                        if !raw_val.is_null() {
                            edited_map.insert(key.clone(), raw_val.clone());
                        }
                    }
                    (Some(base_val), Some(edited_val)) => {
                        graft(edited_val, raw_val, base_val, pointers, child, lost);
                    }
                    _ => {}
                }
            }
        }
        (Value::Array(edited_arr), Value::Array(raw_arr), Value::Array(base_arr)) => {
            let base_to_raw = pair_by_content(base_arr, raw_arr, |base_val, raw_val| {
                stripped_eq(raw_val, base_val)
            });
            let edited_to_base = pair_by_content(edited_arr, base_arr, |edited_val, base_val| {
                edited_val == base_val
            });
            let mut reached = vec![false; raw_arr.len()];
            for (i, edited_val) in edited_arr.iter_mut().enumerate() {
                if let Some(j) = edited_to_base[i]
                    && let Some(k) = base_to_raw[j]
                {
                    reached[k] = true;
                    // Pointers are raw-based, so the tree follows the raw twin.
                    if let Some(child) = kept.children.get(&k.to_string()) {
                        graft(edited_val, &raw_arr[k], &base_arr[j], pointers, child, lost);
                    }
                }
            }
            for (k, _) in reached.iter().enumerate().filter(|(_, hit)| !**hit) {
                if let Some(child) = kept.children.get(&k.to_string()) {
                    lost.extend_from_slice(&pointers[child.range.clone()]);
                }
            }
        }
        _ => {}
    }
}

/// Whether `raw` is `base` plus unknown keys: every `base` key is present in
/// `raw`, every other `raw` key is dropped as unknown, and every shared leaf
/// is equal. The order matters: the first value may carry unknown keys, the
/// second sets the shape. Arrays pair positionally at equal length only — a
/// reordered nested array simply finds no twin, and its unknown keys go.
fn stripped_eq(raw: &Value, base: &Value) -> bool {
    match (raw, base) {
        (Value::Object(raw_map), Value::Object(base_map)) => {
            base_map.keys().all(|key| raw_map.contains_key(key))
                && raw_map.iter().all(|(key, raw_val)| {
                    base_map
                        .get(key)
                        .is_none_or(|base_val| stripped_eq(raw_val, base_val))
                })
        }
        (Value::Array(raw_arr), Value::Array(base_arr)) => {
            raw_arr.len() == base_arr.len()
                && raw_arr
                    .iter()
                    .zip(base_arr.iter())
                    .all(|(raw_val, base_val)| stripped_eq(raw_val, base_val))
        }
        _ => raw == base,
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use serde_json::json;

    use super::*;
    use crate::fixtures::{
        MAINTENANCE_ADDON, MAINTENANCE_NEW_ISSUES, MAINTENANCE_OBS, MAINTENANCE_OPENQA_L3, MAXIMAL,
        PI, SLFO_GITEA,
    };
    use crate::report_document::TesterEntry;

    fn parse(raw: &str) -> ReportDocument {
        ReportDocument::from_str(raw).expect("fixture parses")
    }

    #[test]
    fn every_fixture_has_nothing_unmodelled() {
        for (name, raw) in [
            ("maintenance_obs", MAINTENANCE_OBS),
            ("maintenance_addon", MAINTENANCE_ADDON),
            ("slfo_gitea", SLFO_GITEA),
            ("maintenance_openqa_l3", MAINTENANCE_OPENQA_L3),
            ("maintenance_new_issues", MAINTENANCE_NEW_ISSUES),
            ("maximal", MAXIMAL),
            ("pi", PI),
        ] {
            let doc = parse(raw);
            assert!(
                matches!(Unmodelled::of(raw, &doc), Unmodelled::None),
                "{name} carries unmodelled keys"
            );
        }
    }

    #[test]
    fn every_fixture_body_is_todays_serialisation() {
        for (name, raw) in [
            ("maintenance_obs", MAINTENANCE_OBS),
            ("maintenance_addon", MAINTENANCE_ADDON),
            ("slfo_gitea", SLFO_GITEA),
            ("maintenance_openqa_l3", MAINTENANCE_OPENQA_L3),
            ("maintenance_new_issues", MAINTENANCE_NEW_ISSUES),
            ("maximal", MAXIMAL),
            ("pi", PI),
        ] {
            let doc = parse(raw);
            let unmodelled = Unmodelled::of(raw, &doc);
            assert!(
                matches!(unmodelled, Unmodelled::None),
                "{name} carries unmodelled keys"
            );
            assert_eq!(
                unmodelled.body(&doc).unwrap().json,
                serde_json::to_string(&doc).unwrap(),
                "{name} serialises as today"
            );
        }
    }

    #[test]
    fn an_unknown_nested_key_survives_an_edit_of_its_issue() {
        let mut raw: Value = serde_json::from_str(MAINTENANCE_OBS).unwrap();
        raw["issues"]["bnc#1276308"]["zz_new"] = json!({"a": [1]});
        let raw = raw.to_string();

        let doc = parse(&raw);
        let unmodelled = Unmodelled::of(&raw, &doc);
        let issue = {
            let mut typed: Value = serde_json::to_value(&doc).unwrap();
            let mut issue = typed["issues"]["bnc#1276308"].take();
            issue["comment"] = json!("x");
            issue
        };
        let edited = doc.with_issue("bnc#1276308", issue).unwrap();

        let body: Value = serde_json::from_str(&unmodelled.body(&edited).unwrap().json).unwrap();
        assert_eq!(body["issues"]["bnc#1276308"]["zz_new"], json!({"a": [1]}));
        assert_eq!(body["issues"]["bnc#1276308"]["comment"], json!("x"));
    }

    #[test]
    fn an_unknown_top_level_key_survives() {
        let mut raw: Value = serde_json::from_str(MAINTENANCE_OBS).unwrap();
        raw["zz_top"] = json!(1);
        let raw = raw.to_string();

        let doc = parse(&raw);
        let body: Value =
            serde_json::from_str(&Unmodelled::of(&raw, &doc).body(&doc).unwrap().json).unwrap();
        assert_eq!(body["zz_top"], json!(1));
    }

    #[test]
    fn a_cleared_known_key_is_not_resurrected() {
        let mut raw: Value = serde_json::from_str(MAINTENANCE_OBS).unwrap();
        raw["testing"]["regression"] = json!({"verdict": null, "comment": null});
        let raw = raw.to_string();

        let doc = parse(&raw);
        let unmodelled = Unmodelled::of(&raw, &doc);
        let mut edited = doc;
        edited.testing.regression = None;

        let body: Value = serde_json::from_str(&unmodelled.body(&edited).unwrap().json).unwrap();
        assert!(body["testing"].get("regression").is_none(), "{body}");
    }

    #[test]
    fn a_deleted_issue_takes_its_unknown_key_with_it() {
        let mut raw: Value = serde_json::from_str(MAINTENANCE_NEW_ISSUES).unwrap();
        raw["issues"]["bsc#999"]["zz"] = json!(1);
        let raw = raw.to_string();

        let doc = parse(&raw);
        let unmodelled = Unmodelled::of(&raw, &doc);
        let edited = doc.without_new_issue("bsc#999").unwrap();

        let body: Value = serde_json::from_str(&unmodelled.body(&edited).unwrap().json).unwrap();
        assert!(body["issues"].get("bsc#999").is_none(), "{body}");
        assert!(!body.to_string().contains("\"zz\""), "{body}");
    }

    fn raw_with_tester_unknown() -> String {
        let mut raw: Value = serde_json::from_str(MAINTENANCE_OBS).unwrap();
        raw["people"]["testers"] = json!([{"name": "t1", "zz": 1}]);
        raw.to_string()
    }

    #[test]
    fn an_appended_array_keeps_old_elements_unknown_keys() {
        let raw = raw_with_tester_unknown();
        let doc = parse(&raw);
        let unmodelled = Unmodelled::of(&raw, &doc);
        let mut edited = doc;
        edited.people.testers.push(TesterEntry {
            name: "t2".to_owned(),
            mtui: None,
            os: None,
            kernel: None,
            at: None,
        });

        let out = unmodelled.body(&edited).unwrap();
        let body: Value = serde_json::from_str(&out.json).unwrap();
        assert_eq!(body["people"]["testers"][0]["zz"], json!(1));
        assert!(body["people"]["testers"][1].get("zz").is_none(), "{body}");
        assert!(out.lost.is_empty(), "{:?}", out.lost);
    }

    #[test]
    fn a_replacement_does_not_inherit_the_removed_elements_unknown_keys() {
        let raw = raw_with_tester_unknown();
        let doc = parse(&raw);
        let unmodelled = Unmodelled::of(&raw, &doc);
        let mut edited = doc;
        edited.people.testers.remove(0);
        edited.people.testers.push(TesterEntry {
            name: "t2".to_owned(),
            mtui: None,
            os: None,
            kernel: None,
            at: None,
        });

        let out = unmodelled.body(&edited).unwrap();
        let body: Value = serde_json::from_str(&out.json).unwrap();
        assert_eq!(body["people"]["testers"][0]["name"], json!("t2"));
        assert!(body["people"]["testers"][0].get("zz").is_none(), "{body}");
        assert_eq!(out.lost, ["/people/testers/0/zz"]);
    }

    #[test]
    fn a_reordered_new_issues_view_is_not_unmodelled() {
        // The server's `new_issues` order is the filed order; the model
        // re-derives it in issue-key order. Entries differing only in the
        // optional `comment` must not read as dropped keys.
        let mut raw: Value = serde_json::from_str(MAINTENANCE_NEW_ISSUES).unwrap();
        raw["issues"]["bsc#1000"] = json!({
            "comment": null, "new": true, "reproducer": null,
            "status": null, "title": "other bug",
        });
        raw["new_issues"] = json!([
            {"comment": "seen on s390x", "id": "bsc#999",
             "title": "regression in foo"},
            {"id": "bsc#1000", "title": "other bug"},
        ]);
        let raw = raw.to_string();

        let doc = parse(&raw);
        assert!(
            matches!(Unmodelled::of(&raw, &doc), Unmodelled::None),
            "a reordered view carries no unmodelled keys"
        );
    }

    #[test]
    fn a_large_array_with_nothing_kept_under_it_grafts_fast() {
        // 20000 testers, edited in reverse, one kept key elsewhere: the
        // array is taken from the typed value as-is instead of paired.
        let mut raw: Value = serde_json::from_str(MAINTENANCE_OBS).unwrap();
        let testers: Vec<Value> = (0..20000)
            .map(|n| json!({"name": format!("t{n:05}")}))
            .collect();
        raw["people"]["testers"] = Value::Array(testers);
        raw["zz_top"] = json!(1);
        let raw = raw.to_string();

        let doc = parse(&raw);
        let unmodelled = Unmodelled::of(&raw, &doc);
        let mut edited = doc;
        edited.people.testers.reverse();

        let body: Value = serde_json::from_str(&unmodelled.body(&edited).unwrap().json).unwrap();
        assert_eq!(body["zz_top"], json!(1));
        let testers = body["people"]["testers"].as_array().unwrap();
        assert_eq!(testers.len(), 20000);
        assert_eq!(testers[0]["name"], json!("t19999"));
        assert_eq!(testers[19999]["name"], json!("t00000"));
        assert!(
            testers.iter().all(|t| t.get("zz").is_none()),
            "nothing was kept under the array"
        );
    }

    #[test]
    fn an_explicit_null_on_a_model_omitted_key_is_not_unmodelled() {
        let mut raw: Value = serde_json::from_str(MAINTENANCE_OBS).unwrap();
        raw["issues"]["bnc#1276308"]["l3"] = Value::Null;
        raw["update"]["rating"] = Value::Null;
        let raw = raw.to_string();

        let doc = parse(&raw);
        let unmodelled = Unmodelled::of(&raw, &doc);
        assert!(
            matches!(unmodelled, Unmodelled::None),
            "{:?}",
            unmodelled.pointers()
        );
        assert_eq!(
            unmodelled.body(&doc).unwrap().json,
            serde_json::to_string(&doc).unwrap()
        );
    }

    #[test]
    fn an_explicit_null_is_not_grafted_beside_kept_keys() {
        let mut raw: Value = serde_json::from_str(MAINTENANCE_OBS).unwrap();
        raw["issues"]["bnc#1276308"]["l3"] = Value::Null;
        raw["zz_top"] = json!(1);
        let raw = raw.to_string();

        let doc = parse(&raw);
        let unmodelled = Unmodelled::of(&raw, &doc);
        let body: Value = serde_json::from_str(&unmodelled.body(&doc).unwrap().json).unwrap();
        assert_eq!(body["zz_top"], json!(1));
        assert!(body["issues"]["bnc#1276308"].get("l3").is_none(), "{body}");
    }

    #[test]
    fn array_elements_pair_by_content_across_a_rederived_order() {
        // The server's `new_issues` order is the filed order; the model
        // re-derives it in issue-key order (`bsc#1000` before `bsc#999`).
        // Index pairing would graft `bsc#999`'s comment onto `bsc#1000`
        // with no edit at all. (An unknown key in a view cannot load:
        // `NewIssue` denies unknown fields, so views only ever reorder
        // known keys.)
        let mut raw: Value = serde_json::from_str(MAINTENANCE_NEW_ISSUES).unwrap();
        raw["issues"]["bsc#1000"] = json!({
            "comment": null, "new": true, "reproducer": null,
            "status": null, "title": "other bug",
        });
        raw["new_issues"] = json!([
            {"comment": "seen on s390x", "id": "bsc#999",
             "title": "regression in foo"},
            {"id": "bsc#1000", "title": "other bug"},
        ]);
        let raw = raw.to_string();

        let doc = parse(&raw);
        let unmodelled = Unmodelled::of(&raw, &doc);
        let body: Value = serde_json::from_str(&unmodelled.body(&doc).unwrap().json).unwrap();
        let entries = body["new_issues"].as_array().unwrap();
        assert_eq!(entries.len(), 2);
        let filed = entries
            .iter()
            .find(|e| e["id"] == "bsc#999")
            .expect("the filed bug is kept");
        assert_eq!(filed["comment"], json!("seen on s390x"));
        let other = entries
            .iter()
            .find(|e| e["id"] == "bsc#1000")
            .expect("the other bug is kept");
        assert!(other.get("comment").is_none(), "{other}");
    }

    #[test]
    fn unknown_keys_do_not_follow_an_index_into_replaced_elements() {
        // [A{zz:1}, B{zz:2}] becomes [Bx, D]: neither leftover pairs by
        // position, so both unknown keys go.
        let mut raw: Value = serde_json::from_str(MAINTENANCE_OBS).unwrap();
        raw["people"]["testers"] = json!([{"name": "A", "zz": 1}, {"name": "B", "zz": 2}]);
        let raw = raw.to_string();

        let doc = parse(&raw);
        let unmodelled = Unmodelled::of(&raw, &doc);
        let mut edited = doc;
        edited.people.testers.remove(0);
        edited.people.testers[0].name = "Bx".to_owned();
        edited.people.testers.push(TesterEntry {
            name: "D".to_owned(),
            mtui: None,
            os: None,
            kernel: None,
            at: None,
        });

        let out = unmodelled.body(&edited).unwrap();
        let body: Value = serde_json::from_str(&out.json).unwrap();
        let testers = body["people"]["testers"].as_array().unwrap();
        assert_eq!(testers.len(), 2);
        assert!(testers[0].get("zz").is_none(), "{}", testers[0]);
        assert!(testers[1].get("zz").is_none(), "{}", testers[1]);
        assert_eq!(
            out.lost,
            ["/people/testers/0/zz", "/people/testers/1/zz"],
            "the keys that went are reported"
        );
    }

    #[test]
    fn two_elements_edited_in_place_report_their_unknown_keys() {
        let mut raw: Value = serde_json::from_str(MAINTENANCE_OBS).unwrap();
        raw["people"]["testers"] = json!([{"name": "A", "zz": 1}, {"name": "B", "zz": 2}]);
        let raw = raw.to_string();

        let doc = parse(&raw);
        let unmodelled = Unmodelled::of(&raw, &doc);
        let mut edited = doc;
        edited.people.testers[0].name = "Ax".to_owned();
        edited.people.testers[1].name = "Bx".to_owned();

        let out = unmodelled.body(&edited).unwrap();
        assert_eq!(out.lost, ["/people/testers/0/zz", "/people/testers/1/zz"]);
    }

    /// The linear-scan graft the [`KeptTree`] replaced: the equivalence oracle.
    mod reference {
        use serde_json::Value;

        use super::super::{pair_by_content, stripped_eq};

        fn is_under(pointer: &str, path: &str) -> bool {
            pointer == path
                || pointer
                    .strip_prefix(path)
                    .is_some_and(|rest| rest.starts_with('/'))
        }

        fn kept_under(kept: &[String], path: &str) -> bool {
            kept.iter().any(|pointer| is_under(pointer, path))
        }

        pub(super) fn graft(
            edited: &mut Value,
            raw: &Value,
            base: &Value,
            kept: &[String],
            path: &mut String,
            lost: &mut Vec<String>,
        ) {
            match (edited, raw, base) {
                (Value::Object(edited_map), Value::Object(raw_map), Value::Object(base_map)) => {
                    for (key, raw_val) in raw_map {
                        let mark = path.len();
                        path.push('/');
                        path.push_str(&crate::report_document::escape_token(key));
                        if kept_under(kept, path) {
                            match (base_map.get(key), edited_map.get_mut(key)) {
                                (None, None) => {
                                    if !raw_val.is_null() {
                                        edited_map.insert(key.clone(), raw_val.clone());
                                    }
                                }
                                (Some(base_val), Some(edited_val)) => {
                                    graft(edited_val, raw_val, base_val, kept, path, lost);
                                }
                                _ => {}
                            }
                        }
                        path.truncate(mark);
                    }
                }
                (Value::Array(edited_arr), Value::Array(raw_arr), Value::Array(base_arr)) => {
                    if !kept_under(kept, path) {
                        return;
                    }
                    let base_to_raw = pair_by_content(base_arr, raw_arr, |base_val, raw_val| {
                        stripped_eq(raw_val, base_val)
                    });
                    let edited_to_base =
                        pair_by_content(edited_arr, base_arr, |edited_val, base_val| {
                            edited_val == base_val
                        });
                    let mut reached = vec![false; raw_arr.len()];
                    for (i, edited_val) in edited_arr.iter_mut().enumerate() {
                        if let Some(j) = edited_to_base[i]
                            && let Some(k) = base_to_raw[j]
                        {
                            reached[k] = true;
                            let mark = path.len();
                            path.push('/');
                            path.push_str(&k.to_string());
                            graft(edited_val, &raw_arr[k], &base_arr[j], kept, path, lost);
                            path.truncate(mark);
                        }
                    }
                    for (k, _) in reached.iter().enumerate().filter(|(_, hit)| !**hit) {
                        let mark = path.len();
                        path.push('/');
                        path.push_str(&k.to_string());
                        lost.extend(kept.iter().filter(|p| is_under(p, path)).cloned());
                        path.truncate(mark);
                    }
                }
                _ => {}
            }
        }
    }

    fn tester(name: &str) -> TesterEntry {
        TesterEntry {
            name: name.to_owned(),
            mtui: None,
            os: None,
            kernel: None,
            at: None,
        }
    }

    /// Twelve testers, unknown keys on items 2, 10 and 11, so index `1` is a
    /// string prefix of kept `10`/`11` and `10` sorts before `2`; `people`
    /// is likewise a prefix of the kept `people-x`.
    fn raw_with_twelve_testers() -> Value {
        let mut raw: Value = serde_json::from_str(MAINTENANCE_OBS).unwrap();
        raw["people-x"] = json!(1);
        raw["people"]["testers"] = (0..12)
            .map(|n| match n {
                2 | 10 | 11 => json!({"name": format!("t{n}"), "zz": n, "aa": [n]}),
                _ => json!({"name": format!("t{n}")}),
            })
            .collect();
        raw
    }

    fn raw_with_twelve_jobs() -> Value {
        let mut raw: Value = serde_json::from_str(MAINTENANCE_OBS).unwrap();
        raw["testing-x"] = json!(1);
        raw["testing"]["openqa"] = json!({"install": {"verdict": null, "jobs": (0..12)
            .map(|n| match n {
                2 | 10 | 11 => json!({"scenario": format!("s{n}"), "result": "passed", "zz": n}),
                _ => json!({"scenario": format!("s{n}"), "result": "passed"}),
            })
            .collect::<Value>()}});
        raw
    }

    fn jobs(doc: &mut ReportDocument) -> &mut Vec<crate::report_document::OpenqaJob> {
        &mut doc
            .testing
            .openqa
            .as_mut()
            .unwrap()
            .install
            .as_mut()
            .unwrap()
            .jobs
    }

    #[test]
    fn the_kept_tree_grafts_and_loses_exactly_what_the_linear_scan_did() {
        type Edit = fn(&mut ReportDocument);
        let siblings = {
            let mut raw: Value = serde_json::from_str(MAINTENANCE_OBS).unwrap();
            for key in ["a", "a-b", "a/b", "a~1b", "a~b"] {
                raw["update"][key] = json!(key);
            }
            raw["issues"]["bnc#1276308"]["a/b"] = json!({"x": [1]});
            raw["issues-x"] = json!(1);
            raw
        };
        let new_issues = {
            let mut raw: Value = serde_json::from_str(MAINTENANCE_NEW_ISSUES).unwrap();
            raw["issues"]["bsc#1000"] = json!({
                "comment": null, "new": true, "reproducer": null,
                "status": null, "title": "other bug", "zz": 1,
            });
            raw["new_issues"] = json!([
                {"comment": "seen on s390x", "id": "bsc#999", "title": "regression in foo"},
                {"id": "bsc#1000", "title": "other bug"},
            ]);
            raw
        };
        let cases: [(&str, Value, Edit, usize); 11] = [
            ("sibling keys, unedited", siblings.clone(), |_| {}, 0),
            (
                "sibling keys, update edited",
                siblings,
                |doc| doc.update.packager.push('x'),
                0,
            ),
            ("testers unedited", raw_with_twelve_testers(), |_| {}, 0),
            (
                "testers reordered",
                raw_with_twelve_testers(),
                |doc| doc.people.testers.reverse(),
                0,
            ),
            (
                "testers 1, 2 and 10 edited",
                raw_with_twelve_testers(),
                |doc| {
                    for n in [1, 2, 10] {
                        doc.people.testers[n].name.push('x');
                    }
                },
                4,
            ),
            (
                "tester 2 removed",
                raw_with_twelve_testers(),
                |doc| drop(doc.people.testers.remove(2)),
                2,
            ),
            (
                "tester 10 replaced",
                raw_with_twelve_testers(),
                |doc| doc.people.testers[10] = tester("new"),
                2,
            ),
            (
                "tester appended",
                raw_with_twelve_testers(),
                |doc| doc.people.testers.push(tester("t12")),
                0,
            ),
            (
                "jobs reordered and 1, 2, 10 edited",
                raw_with_twelve_jobs(),
                |doc| {
                    let jobs = jobs(doc);
                    for n in [1, 2, 10] {
                        jobs[n].result.push('x');
                    }
                    jobs.reverse();
                },
                2,
            ),
            (
                "jobs removed",
                raw_with_twelve_jobs(),
                |doc| jobs(doc).clear(),
                3,
            ),
            ("new_issues re-derived", new_issues, |_| {}, 0),
        ];
        for (name, raw, edit, lost_count) in cases {
            let raw = raw.to_string();
            let doc = parse(&raw);
            let unmodelled = Unmodelled::of(&raw, &doc);
            let Unmodelled::Kept(keys) = &unmodelled else {
                panic!("{name}: nothing kept");
            };
            let mut edited = doc;
            edit(&mut edited);

            let out = unmodelled.body(&edited).unwrap();
            let mut body = serde_json::to_value(&edited).unwrap();
            let mut lost = Vec::new();
            reference::graft(
                &mut body,
                &keys.raw,
                &keys.base,
                &keys.pointers,
                &mut String::new(),
                &mut lost,
            );
            assert_eq!(out.json, serde_json::to_string(&body).unwrap(), "{name}");
            assert_eq!(out.lost, lost, "{name}");
            assert_eq!(lost.len(), lost_count, "{name}: {lost:?}");
        }
    }

    #[test]
    fn an_unreadable_body_is_unreadable() {
        let body = SLFO_GITEA.trim_end().strip_suffix('}').unwrap();
        let raw = format!("{body}, \"zz\": 1e400}}");
        assert!(
            serde_json::from_str::<Value>(&raw).is_err(),
            "1e400 no longer separates the two parses"
        );
        let doc = parse(&raw);
        let unmodelled = Unmodelled::of(&raw, &doc);
        assert!(matches!(unmodelled, Unmodelled::Unreadable));
        assert_eq!(
            unmodelled.body(&doc).unwrap().json,
            serde_json::to_string(&doc).unwrap()
        );
    }
}
