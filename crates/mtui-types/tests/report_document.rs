//! Round-trip, conformance, key-set and unknown-key tests for
//! [`ReportDocument`].

use std::collections::{BTreeMap, BTreeSet};

use mtui_types::fixtures::slfo_minimal;
use mtui_types::report_document::{
    BuildLog, DocWorkflow, DocumentKind, Install, NoTargets, Origin, People, Product,
    ReportDocument, Review, ReviewSource, Reviewer, SchemaVersion, Target, Testing, Unmodelled,
    Update, dropped_pointers, parse_and_log_dropped_keys, project_new_issues,
};
use serde_json::{Value, json};

use crate::log_capture::capture_logs;
use crate::schema_conformance::validate_against_schema;

const MAINTENANCE_OBS: &str = include_str!("fixtures/document/maintenance_obs.json");
const MAINTENANCE_ADDON: &str = include_str!("fixtures/document/maintenance_addon.json");
const SLFO_GITEA: &str = include_str!("fixtures/document/slfo_gitea.json");
const MAINTENANCE_OPENQA_L3: &str = include_str!("fixtures/document/maintenance_openqa_l3.json");
const MAINTENANCE_NEW_ISSUES: &str = include_str!("fixtures/document/maintenance_new_issues.json");
const MAXIMAL: &str = include_str!("fixtures/document/maximal.json");
const PI: &str = include_str!("fixtures/document/pi.json");

/// Every fixture this phase's four properties are checked against.
const FIXTURES: [(&str, &str); 7] = [
    ("maintenance_obs", MAINTENANCE_OBS),
    ("maintenance_addon", MAINTENANCE_ADDON),
    ("slfo_gitea", SLFO_GITEA),
    ("maintenance_openqa_l3", MAINTENANCE_OPENQA_L3),
    ("maintenance_new_issues", MAINTENANCE_NEW_ISSUES),
    ("maximal", MAXIMAL),
    ("pi", PI),
];

/// [`FIXTURES`] and the derived report with nothing to install.
fn fixtures() -> Vec<(&'static str, String)> {
    FIXTURES
        .into_iter()
        .map(|(name, raw)| (name, raw.to_owned()))
        .chain([("slfo_minimal", slfo_minimal())])
        .collect()
}

// --- Property 1: semantic round-trip (P1-D3). ---

#[test]
fn every_fixture_round_trips_to_an_identical_value() {
    for (name, raw) in fixtures() {
        let doc: ReportDocument = raw
            .parse()
            .unwrap_or_else(|e| panic!("{name}: failed to parse: {e}"));
        let round_tripped = serde_json::to_value(&doc).unwrap();
        let original: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(round_tripped, original, "{name}: round-trip mismatch");
    }
}

/// The fixture must hold what the round trip above is meant to keep.
#[test]
fn the_minimal_fixture_says_there_is_nothing_to_install() {
    let doc: ReportDocument = slfo_minimal().parse().unwrap();
    let full: ReportDocument = SLFO_GITEA.parse().unwrap();

    assert!(doc.install.targets.is_empty());
    assert!(doc.install.test_platforms.is_empty());
    assert!(doc.update.products.is_empty());
    let no_targets = doc.install.no_targets.expect("no_targets is modelled");
    assert_eq!(no_targets.reason, "not_composed");
    let [searched] = no_targets.searched.as_slice() else {
        panic!("one repository searched: {:?}", no_targets.searched);
    };
    assert!(
        full.install.targets[0]
            .repository
            .strip_prefix(searched.as_str())
            .is_some_and(|rest| rest.starts_with('/')),
        "{searched}"
    );
    assert_eq!(full.install.no_targets, None);
}

/// Mutation caught: `reason` narrowed to the values this build knows.
#[test]
fn an_unknown_no_targets_reason_loads_and_goes_back_unchanged() {
    let mut value: Value = serde_json::from_str(&slfo_minimal()).unwrap();
    value["install"]["no_targets"]["reason"] = json!("zz");

    let doc: ReportDocument = value.to_string().parse().unwrap();

    assert_eq!(
        doc.install.no_targets,
        Some(NoTargets {
            reason: "zz".to_owned(),
            searched: doc.install.no_targets.as_ref().unwrap().searched.clone(),
        })
    );
    assert_eq!(serde_json::to_value(&doc).unwrap(), value);
}

/// Mutation caught: unknown keys denied inside `install.no_targets`.
#[test]
fn an_unknown_key_inside_no_targets_loads_and_goes_back_unchanged() {
    let mut value: Value = serde_json::from_str(&slfo_minimal()).unwrap();
    value["install"]["no_targets"]["zz"] = json!(1);
    let raw = value.to_string();

    let doc: ReportDocument = raw.parse().unwrap();

    let body = Unmodelled::of(&raw, &doc).body(&doc).unwrap();
    assert!(body.lost.is_empty(), "{:?}", body.lost);
    assert_eq!(serde_json::from_str::<Value>(&body.json).unwrap(), value);
}

/// A full and a minimal report, each without `install.not_composed`, with an
/// empty one and with names.
fn not_composed_documents() -> Vec<(String, Value)> {
    let names = json!({"a-doc": ["1-1.noarch"], "b": ["1-1.aarch64", "1-1.x86_64"]});
    let mut out = Vec::new();
    for (report, raw) in [("full", SLFO_GITEA.to_owned()), ("minimal", slfo_minimal())] {
        for (key, served) in [
            ("absent", None),
            ("empty", Some(json!({}))),
            ("names", Some(names.clone())),
        ] {
            let mut value: Value = serde_json::from_str(&raw).unwrap();
            if let Some(served) = served {
                value["install"]["not_composed"] = served;
            }
            out.push((format!("{report}, {key}"), value));
        }
    }
    out
}

/// Mutations caught: an empty map skipped like an absent one, an absent one
/// written as empty or `null`.
#[test]
fn not_composed_absent_empty_and_named_each_round_trip() {
    for (name, value) in not_composed_documents() {
        let doc: ReportDocument = value.to_string().parse().unwrap();

        let round_tripped = serde_json::to_value(&doc).unwrap();
        assert_eq!(round_tripped, value, "{name}");
        assert_eq!(validate_against_schema(&round_tripped), Ok(()), "{name}");
    }
}

/// Mutation caught: a field that refuses `null`.
#[test]
fn a_null_not_composed_loads_as_unknown() {
    let mut value: Value = serde_json::from_str(SLFO_GITEA).unwrap();
    value["install"]["not_composed"] = Value::Null;

    let doc: ReportDocument = value.to_string().parse().unwrap();

    assert_eq!(doc.install.not_composed, None);
}

// --- Property 2: schema conformance. ---

#[test]
fn every_fixture_serialised_form_validates_against_the_schema() {
    for (name, raw) in fixtures() {
        let doc: ReportDocument = raw.parse().unwrap();
        let value = serde_json::to_value(&doc).unwrap();
        assert_eq!(
            validate_against_schema(&value),
            Ok(()),
            "{name}: serialised form does not validate"
        );
    }
}

/// Mutations caught: any one bound of the schema's `no_targets` rule, or its
/// `workflow` constant, left out when vendoring.
#[test]
fn nothing_to_install_is_valid_only_when_said_and_only_when_true() {
    let minimal: Value = serde_json::from_str(&slfo_minimal()).unwrap();
    let full: Value = serde_json::from_str(SLFO_GITEA).unwrap();
    assert_eq!(validate_against_schema(&minimal), Ok(()));

    let mut with_target = minimal.clone();
    with_target["install"]["targets"] = json!([full["install"]["targets"][0]]);
    let mut with_product = minimal.clone();
    with_product["update"]["products"] = json!([full["update"]["products"][0]]);
    let mut obs = minimal.clone();
    obs["workflow"] = json!("obs");
    let mut no_targets_unsaid = full.clone();
    no_targets_unsaid["install"]["targets"] = json!([]);
    let mut no_products_unsaid = full.clone();
    no_products_unsaid["update"]["products"] = json!([]);
    for (name, doc, pointer) in [
        ("a target", with_target, "/install/targets"),
        ("a product", with_product, "/update/products"),
        ("workflow obs", obs, "/workflow"),
        ("empty targets", no_targets_unsaid, "/install/targets"),
        ("empty products", no_products_unsaid, "/update/products"),
    ] {
        let errors = validate_against_schema(&doc).expect_err(name);
        assert!(
            errors.iter().any(|(at, _)| at == pointer),
            "{name}: {errors:?}"
        );
    }
}

// --- Property 3: required/optional key-set table. ---

/// A document with every optional field absent — the executable form of the
/// module's B rules. `kind: maintenance` is chosen deliberately: it is the
/// one allOf-conditional branch that requires `review`, so building this
/// with `review: None` would itself be schema-invalid and this test would be
/// validating a document real teregen could never emit.
fn minimal_document() -> ReportDocument {
    ReportDocument {
        schema_version: SchemaVersion,
        id: "SUSE:Maintenance:1:2".to_owned(),
        kind: DocumentKind::Maintenance,
        workflow: DocWorkflow::Obs,
        generated_at: "2026-01-01T00:00:00Z".to_owned(),
        verdict: None.into(),
        comment: None.into(),
        people: People {
            testers: vec![],
            reviewer: Reviewer {
                name: None.into(),
                slack: None,
            },
        },
        update: Update {
            packager: "someone@suse.com".to_owned(),
            source_packages: vec!["pkg".to_owned()],
            origin: Origin::default(),
            products: vec![Product {
                name: "SLES".to_owned(),
                version: "15".to_owned(),
                archs: vec!["x86_64".to_owned()],
            }],
            category: None,
            rating: None,
            patches: None,
        },
        install: Install {
            repository: "http://example.com/".to_owned(),
            targets: vec![Target {
                product: "SLES".to_owned(),
                version: "15".to_owned(),
                arch: "x86_64".to_owned(),
                repository: "http://example.com/repo".to_owned(),
                binaries: BTreeMap::from([("pkg".to_owned(), "1.0-1.x86_64".to_owned())]),
            }],
            test_platforms: vec![],
            no_targets: None,
            not_composed: None,
        },
        issues: BTreeMap::new(),
        new_issues: None,
        testing: Testing::default(),
        review: Some(Review {
            source: ReviewSource {
                new_version_or_package: None.into(),
                all_tracked_issues_documented: None.into(),
                untracked_changes: None.into(),
                comment: None.into(),
            },
            build_log: BuildLog {
                test_suite_present: None.into(),
                test_suite_sufficient: None.into(),
                test_suite_passed: None.into(),
                results: None,
                comment: None.into(),
            },
        }),
    }
}

/// The committed schema, parsed once for the key-set walk.
fn schema() -> Value {
    serde_json::from_str(mtui_types::report_document::SCHEMA_JSON).unwrap()
}

/// Resolve a `$ref` (e.g. `#/$defs/people`) against `root`; returns `schema`
/// unchanged if it carries no `$ref`.
fn resolve<'a>(root: &'a Value, schema: &'a Value) -> &'a Value {
    match schema.get("$ref").and_then(Value::as_str) {
        Some(r) => {
            let pointer = r.strip_prefix('#').expect("schema $ref is a fragment");
            root.pointer(pointer)
                .unwrap_or_else(|| panic!("unresolvable $ref {r}"))
        }
        None => schema,
    }
}

/// Recursively assert that every object `instance` matches, wherever the
/// resolved schema declares a `required` list, that `instance`'s key set is
/// *exactly* that list — the schema's own required/optional split, applied to
/// the minimal document. `extra_required` names keys this specific object may
/// carry beyond its unconditional `required` list (only ever the root
/// document's `review`, added by an `allOf` conditional rather than the
/// top-level `required` array).
fn assert_required_key_sets(
    root: &Value,
    schema: &Value,
    instance: &Value,
    path: &str,
    extra_required: &[&str],
) {
    let schema = resolve(root, schema);
    let Some(obj) = instance.as_object() else {
        return;
    };
    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        let mut expected: BTreeSet<&str> = required.iter().filter_map(Value::as_str).collect();
        expected.extend(extra_required);
        let actual: BTreeSet<&str> = obj.keys().map(String::as_str).collect();
        assert_eq!(actual, expected, "{path}: emitted key set mismatch");
    }
    if let Some(props) = schema.get("properties").and_then(Value::as_object) {
        for (key, subschema) in props {
            if let Some(subvalue) = obj.get(key) {
                let subpath = format!("{path}/{key}");
                recurse_into(root, subschema, subvalue, &subpath);
            }
        }
    }
}

fn recurse_into(root: &Value, schema: &Value, instance: &Value, path: &str) {
    let resolved = resolve(root, schema);
    if resolved.get("type").and_then(Value::as_str) == Some("array") {
        if let (Some(items), Some(arr)) = (resolved.get("items"), instance.as_array()) {
            for (i, item) in arr.iter().enumerate() {
                assert_required_key_sets(root, items, item, &format!("{path}/{i}"), &[]);
            }
        }
    } else {
        assert_required_key_sets(root, schema, instance, path, &[]);
    }
}

#[test]
fn minimal_document_emits_exactly_the_schema_required_keys_at_every_level() {
    let doc = minimal_document();
    let value = serde_json::to_value(&doc).unwrap();
    // Sanity: the minimal document must itself be schema-valid — otherwise
    // this test would be pinning a shape teregen could never emit.
    assert_eq!(validate_against_schema(&value), Ok(()));

    let root = schema();
    assert_required_key_sets(&root, &root, &value, "", &["review"]);
}

// --- Property 4: unknown-key diff (P1-D2). ---

#[test]
fn unknown_key_on_a_closed_object_is_dropped_and_reported() {
    let mut value = serde_json::to_value(minimal_document()).unwrap();
    value["update"]["bogus_key"] = json!("nope");
    let raw = serde_json::to_string(&value).unwrap();

    let doc: ReportDocument = raw.parse().unwrap();
    let round_tripped = serde_json::to_value(&doc).unwrap();
    let dropped = dropped_pointers(&value, &round_tripped);

    assert_eq!(dropped, vec!["/update/bogus_key".to_owned()]);
    // And it never reappears in the serialised form.
    assert!(round_tripped["update"].get("bogus_key").is_none());
}

#[test]
fn a_consistent_new_issues_view_is_not_reported_as_dropped() {
    let logs = capture_logs(|| {
        parse_and_log_dropped_keys(MAINTENANCE_NEW_ISSUES).unwrap();
    });

    assert!(logs.is_empty(), "{logs}");
}

#[test]
fn a_stray_key_is_still_reported_as_dropped() {
    let mut value: Value = serde_json::from_str(MAINTENANCE_NEW_ISSUES).unwrap();
    value["stray_key"] = json!(true);
    let raw = serde_json::to_string(&value).unwrap();

    let logs = capture_logs(|| {
        parse_and_log_dropped_keys(&raw).unwrap();
    });

    assert!(logs.contains("/stray_key"), "{logs}");
    assert!(!logs.contains("new_issues"), "{logs}");
}

#[test]
fn a_paired_entry_with_an_unknown_key_is_logged_once_and_not_as_unmatched() {
    let mut value: Value = serde_json::from_str(MAINTENANCE_NEW_ISSUES).unwrap();
    value["people"]["testers"] = json!([{"name": "t1", "zz": 1}, {"name": "t2"}]);
    let raw = serde_json::to_string(&value).unwrap();

    let logs = capture_logs(|| {
        parse_and_log_dropped_keys(&raw).unwrap();
    });

    assert_eq!(logs.matches("not modelled").count(), 1, "{logs}");
    assert!(logs.contains("pointer=/people/testers/0/zz "), "{logs}");
    assert!(!logs.contains("no content twin"), "{logs}");
}

#[test]
fn a_stale_new_issues_entry_is_logged_as_unmatched() {
    let mut value: Value = serde_json::from_str(MAINTENANCE_NEW_ISSUES).unwrap();
    value["new_issues"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id": "bsc#1", "title": "gone"}));
    let raw = serde_json::to_string(&value).unwrap();

    let logs = capture_logs(|| {
        parse_and_log_dropped_keys(&raw).unwrap();
    });

    assert!(
        logs.starts_with("DEBUG ")
            && logs.contains("no content twin")
            && logs.contains("pointer=/new_issues/1 "),
        "{logs}"
    );
    assert_eq!(logs.lines().count(), 1, "{logs}");
}

#[test]
fn a_body_that_cannot_be_read_whole_is_a_warning() {
    let body = MAINTENANCE_NEW_ISSUES.trim_end().strip_suffix('}').unwrap();
    let raw = format!("{body}, \"zz\": 1e400}}");

    let logs = capture_logs(|| {
        parse_and_log_dropped_keys(&raw).unwrap();
    });

    assert!(
        logs.contains("WARN") && logs.contains("could not be read whole"),
        "{logs}"
    );
}

#[test]
fn new_issues_with_an_unknown_key_or_bad_id_is_a_parse_error() {
    for bad in [
        json!({"id": "bsc#999", "title": "t", "extra": 1}),
        json!({"id": "cve#999", "title": "t"}),
    ] {
        let mut value: Value = serde_json::from_str(MAINTENANCE_NEW_ISSUES).unwrap();
        value["new_issues"] = json!([bad]);
        let err = serde_json::to_string(&value)
            .unwrap()
            .parse::<ReportDocument>()
            .unwrap_err();
        assert!(err.pointer.starts_with("/new_issues/0"), "{}", err.pointer);
    }
}

#[test]
fn a_stale_new_issues_view_is_reprojected_on_load() {
    let mut value: Value = serde_json::from_str(MAINTENANCE_NEW_ISSUES).unwrap();
    value["new_issues"][0]["title"] = json!("stale");
    let doc: ReportDocument = serde_json::to_string(&value).unwrap().parse().unwrap();

    assert_eq!(doc.new_issues, Some(project_new_issues(&doc.issues)));
    assert_eq!(doc.new_issues.unwrap()[0].title, "regression in foo");
}

#[test]
fn an_absent_new_issues_key_stays_absent_even_with_a_new_issue() {
    let mut value: Value = serde_json::from_str(MAINTENANCE_NEW_ISSUES).unwrap();
    value.as_object_mut().unwrap().remove("new_issues");
    let doc: ReportDocument = serde_json::to_string(&value).unwrap().parse().unwrap();

    assert_eq!(doc.new_issues, None);
    assert!(
        serde_json::to_value(&doc)
            .unwrap()
            .get("new_issues")
            .is_none()
    );
}

#[test]
fn unknown_key_under_testing_and_testing_openqa_survives_and_is_never_reported() {
    let mut value = serde_json::to_value(minimal_document()).unwrap();
    value["testing"] = json!({
        "an_unknown_testing_key": "survives",
        "openqa": { "an_unknown_openqa_key": 42 }
    });
    let raw = serde_json::to_string(&value).unwrap();

    let doc: ReportDocument = raw.parse().unwrap();
    let round_tripped = serde_json::to_value(&doc).unwrap();
    let dropped = dropped_pointers(&value, &round_tripped);

    assert!(dropped.is_empty(), "unexpected drops: {dropped:?}");
    assert_eq!(
        round_tripped["testing"]["an_unknown_testing_key"],
        json!("survives")
    );
    assert_eq!(
        round_tripped["testing"]["openqa"]["an_unknown_openqa_key"],
        json!(42)
    );
}

// --- Step 10: the two synthesised fixtures the wild cannot supply. ---

#[test]
fn maximal_document_snapshot() {
    let doc: ReportDocument = MAXIMAL.parse().unwrap();
    let pretty = serde_json::to_string_pretty(&doc).unwrap();
    insta::assert_snapshot!(pretty);
}

#[test]
fn empty_testing_object_parses() {
    // The shape 150 of 166 live documents have.
    let mut value = serde_json::to_value(minimal_document()).unwrap();
    value["testing"] = json!({});
    let raw = serde_json::to_string(&value).unwrap();
    let doc: ReportDocument = raw.parse().unwrap();
    assert!(doc.testing.openqa.is_none());
}
