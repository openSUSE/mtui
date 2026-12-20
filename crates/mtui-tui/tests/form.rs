use mtui_tui::form::Widget;
use mtui_tui::{Form, Schema};
use mtui_types::report_document::{ReportDocument, SCHEMA_JSON, Verdict, project_new_issues};
use serde_json::{Value, json};

const MAXIMAL: &str = mtui_types::fixtures::MAXIMAL;
const PI: &str = mtui_types::fixtures::PI;
const OPENQA_L3: &str = mtui_types::fixtures::MAINTENANCE_OPENQA_L3;

fn doc(raw: &str) -> ReportDocument {
    raw.parse().expect("fixture parses")
}

fn form(raw: &str) -> Form {
    Form::new(&Schema::load().unwrap(), &doc(raw))
}

fn tab_names(form: &Form) -> Vec<&'static str> {
    form.tabs().iter().map(|t| t.name).collect()
}

fn field(form: &Form, pointer: &str) -> mtui_tui::Field {
    (0..form.tabs().len())
        .flat_map(|tab| form.fields(tab))
        .find(|f| f.pointer == pointer)
        .unwrap_or_else(|| panic!("no field {pointer}"))
}

#[test]
fn a_verdict_edit_saves_as_a_document_with_one_touched_section() {
    let mut form = form(OPENQA_L3);

    form.set("/verdict", json!("PASSED")).unwrap();
    let saved = form.save().unwrap();

    assert_eq!(*saved.document.verdict, Some(Verdict::Passed));
    assert_eq!(saved.touched, ["/verdict"]);
}

/// The editor cannot expand a log reference, so it must not store one.
/// Mutation caught: dropping the check saves the placeholder as typed.
#[test]
fn a_save_holding_a_log_reference_is_refused_at_its_field() {
    let mut form = form(OPENQA_L3);

    form.set_text("/comment", "see {{log:h1:3}}").unwrap();
    let refused = form.save().unwrap_err();

    assert_eq!(refused.pointer, "/comment");
    assert!(
        refused
            .message
            .starts_with("`{{log:` references are expanded only by the MCP"),
        "{refused:?}"
    );
}

/// The refusal names the reference kind it found. Mutation caught: a fixed
/// `{{log:` in the message misnames a `{{file:` reference.
#[test]
fn a_save_holding_a_file_reference_names_it() {
    let mut form = form(OPENQA_L3);

    form.set_text("/comment", "ran {{file:h1:/tmp/t.sh}}")
        .unwrap();
    let refused = form.save().unwrap_err();

    assert_eq!(refused.pointer, "/comment");
    assert!(
        refused
            .message
            .starts_with("`{{file:` references are expanded only by the MCP"),
        "{refused:?}"
    );
}

/// A pipeline title the editor shows read-only is not the tester's text.
/// Mutation caught: judging the whole changed section refuses the save.
#[test]
fn a_comment_edit_saves_beside_a_referencing_pipeline_title() {
    let title = "smc-tools: {{log:h1:1}} printed literally";
    let raw = mtui_types::fixtures::MAINTENANCE_OBS
        .replace("SLES 15 SP7 - Add patches from smc-tools 1.8.8", title);
    let mut form = form(&raw);

    form.set_text("/issues/bnc#1276308/comment", "checked")
        .unwrap();
    let saved = form.save().unwrap();

    let issue = &serde_json::to_value(&saved.document).unwrap()["issues"]["bnc#1276308"];
    assert_eq!(issue["title"], title);
    assert_eq!(issue["comment"], "checked");
    assert_eq!(saved.touched, ["/issues"]);
}

/// Deleting a filed bug moves the next one up a place, where it is still
/// paired with its loaded entry by `id`. Mutation caught: pairing by index
/// refuses the next bug's stored reference as typed.
#[test]
fn deleting_a_filed_bug_saves_beside_the_next_ones_stored_reference() {
    let mut doc: serde_json::Value = serde_json::from_str(NEW_ISSUES).unwrap();
    let comment = "see {{log:h2:1}}";
    doc["issues"]["bsc#99999"] = serde_json::json!({
        "title": "second regression", "comment": comment,
        "new": true, "reproducer": null, "status": null
    });
    doc["new_issues"].as_array_mut().unwrap().push(
        serde_json::json!({"id": "bsc#99999", "title": "second regression", "comment": comment}),
    );
    let mut form = form(&doc.to_string());

    form.remove_new_issue("/new_issues/0").unwrap();
    let saved = form.save().unwrap();

    let saved = serde_json::to_value(&saved.document).unwrap();
    assert_eq!(saved["issues"]["bsc#99999"]["comment"], comment);
    assert!(saved["issues"].get("bsc#999").is_none(), "{saved}");
}

#[test]
fn an_untouched_form_saves_a_byte_equal_document() {
    for raw in [
        MAXIMAL,
        PI,
        OPENQA_L3,
        mtui_types::fixtures::MAINTENANCE_NEW_ISSUES,
    ] {
        let original = doc(raw);
        let form = Form::new(&Schema::load().unwrap(), &original);

        let saved = form.save().unwrap();

        assert!(saved.touched.is_empty());
        assert_eq!(
            serde_json::to_string(&saved.document).unwrap(),
            serde_json::to_string(&original).unwrap()
        );
        assert!(!form.is_dirty());
    }
}

#[test]
fn a_tristate_cycles_null_true_false_and_back() {
    let mut form = form(MAXIMAL);
    let pointer = "/review/source/untracked_changes";
    assert_eq!(field(&form, pointer).value, json!(false));

    form.cycle(pointer, true).unwrap();
    assert_eq!(field(&form, pointer).value, Value::Null);
    form.cycle(pointer, true).unwrap();
    assert_eq!(field(&form, pointer).value, json!(true));
    form.cycle(pointer, true).unwrap();
    assert_eq!(field(&form, pointer).value, json!(false));

    assert!(!form.is_dirty(), "a full turn lands on the starting value");
    form.cycle(pointer, false).unwrap();
    assert_eq!(field(&form, pointer).value, json!(true));
}

#[test]
fn an_issue_status_set_to_null_is_written_as_null_not_dropped() {
    let mut form = form(MAXIMAL);

    form.set_null("/issues/bsc#1234567/status").unwrap();
    let saved = form.save().unwrap();

    let value = serde_json::to_value(&saved.document).unwrap();
    assert_eq!(value["issues"]["bsc#1234567"]["status"], Value::Null);
    assert!(
        value["issues"]["bsc#1234567"]
            .as_object()
            .unwrap()
            .contains_key("status")
    );
    assert_eq!(saved.touched, ["/issues"]);
}

#[test]
fn a_pi_has_no_review_tab_and_no_review_fields() {
    let form = form(PI);

    assert!(!tab_names(&form).contains(&"review"));
    assert!(
        (0..form.tabs().len())
            .flat_map(|tab| form.fields(tab))
            .all(|f| !f.pointer.starts_with("/review"))
    );
}

#[test]
fn a_maintenance_report_lists_writable_tabs_before_read_only_ones() {
    let form = form(MAXIMAL);

    assert_eq!(
        tab_names(&form),
        [
            "summary", "people", "issues", "testing", "review", "update", "install"
        ]
    );
    let writable: Vec<_> = form.tabs().iter().map(|t| t.writable).collect();
    assert_eq!(writable, [true, true, true, true, true, false, false]);
}

#[test]
fn a_regression_block_can_be_created_but_an_install_block_cannot() {
    let mut form = form(OPENQA_L3);
    assert_eq!(
        field(&form, "/testing/regression").widget,
        Widget::Absent { creatable: true }
    );
    assert_eq!(
        field(&form, "/testing/install").widget,
        Widget::Absent { creatable: false }
    );

    form.create("/testing/regression").unwrap();
    let refused = form.create("/testing/install").unwrap_err();

    assert_eq!(refused.pointer, "/testing/install");
    assert!(
        refused.message.contains("export builds it"),
        "{}",
        refused.message
    );
    let saved = form.save().unwrap();
    assert_eq!(saved.touched, ["/testing"]);
    let regression = saved.document.testing.regression.expect("created");
    assert!(regression.verdict.is_none() && regression.comment.is_none());
    assert!(saved.document.testing.install.is_none());
    assert_eq!(
        field(&form, "/testing/regression/verdict").widget,
        Widget::Picker { nullable: true }
    );
}

#[test]
fn creating_follows_the_schema_the_form_was_given() {
    let mut schema: Value = serde_json::from_str(SCHEMA_JSON).unwrap();
    let regression = &mut schema["$defs"]["testing"]["properties"]["regression"];
    regression["properties"]["extra"] = json!({"type": "string"});
    regression["required"]
        .as_array_mut()
        .unwrap()
        .push(json!("extra"));
    let mut form = Form::new(
        &Schema::parse(&schema.to_string()).unwrap(),
        &doc(OPENQA_L3),
    );

    assert_eq!(
        field(&form, "/testing/regression").widget,
        Widget::Absent { creatable: false }
    );
    let refused = form.create("/testing/regression").unwrap_err();
    assert!(
        refused.message.contains("export builds it"),
        "{}",
        refused.message
    );
}

#[test]
fn creating_what_is_already_there_is_refused() {
    let mut form = form(MAXIMAL);

    assert!(form.create("/testing/regression").is_err());
}

#[test]
fn a_read_only_leaf_refuses_an_edit_and_stays_put() {
    let mut form = form(MAXIMAL);

    for pointer in [
        "/issues/bsc#1234567/title",
        "/people/testers",
        "/update/packager",
        "/testing/openqa/install/verdict",
        "/review/build_log/results",
    ] {
        let err = form.set(pointer, json!("x")).unwrap_err();
        assert_eq!(err.message, "read-only", "{pointer}");
    }
    assert!(!form.is_dirty());
    assert!(!field(&form, "/issues/bsc#1234567/title").editable);
    assert!(field(&form, "/issues/bsc#1234567/status").editable);
}

/// Mutation caught: `install.no_targets` listed among the editable leaves.
#[test]
fn no_targets_is_read_only() {
    let mut form = form(&mtui_types::fixtures::slfo_minimal());
    assert!(!field(&form, "/install/no_targets/reason").editable);

    let err = form
        .set("/install/no_targets/reason", json!("not_composed"))
        .unwrap_err();

    assert_eq!(err.message, "read-only");
    assert!(!form.is_dirty());
}

/// Mutations caught: `install.not_composed` listed among the editable leaves,
/// or left out of the form.
#[test]
fn not_composed_is_shown_read_only() {
    for (value, leaf) in [
        (json!({"b": ["1-1.noarch"]}), "/install/not_composed/b/0"),
        (json!({}), "/install/not_composed"),
    ] {
        let mut raw: Value = serde_json::from_str(&mtui_types::fixtures::slfo_minimal()).unwrap();
        raw["install"]["not_composed"] = value;
        let mut form = form(&raw.to_string());
        form.locate(leaf).expect("the form shows it");
        assert!(!field(&form, leaf).editable, "{leaf}");

        let err = form.set(leaf, json!("2-1.noarch")).unwrap_err();

        assert_eq!(err.message, "read-only", "{leaf}");
        assert!(!form.is_dirty());
    }
}

#[test]
fn a_value_outside_an_enum_is_refused_at_the_field() {
    let mut form = form(MAXIMAL);

    let err = form.set("/verdict", json!("MAYBE")).unwrap_err();

    assert_eq!(err.pointer, "/verdict");
    assert!(err.message.contains("PASSED, FAILED"), "{}", err.message);
    assert!(!form.is_dirty());
}

#[test]
fn a_null_is_refused_where_the_schema_does_not_allow_one() {
    let mut form = form(MAXIMAL);

    // `/review/build_log/results` is read-only, so use a field that is
    // editable but whose node is not nullable: none exists in the shipped
    // schema, hence the pattern-bearing copy below.
    let mut schema: Value = serde_json::from_str(SCHEMA_JSON).unwrap();
    schema["properties"]["comment"]["type"] = json!("string");
    let strict = Form::new(&Schema::parse(&schema.to_string()).unwrap(), &doc(MAXIMAL));
    let mut strict = strict;

    assert_eq!(
        strict.set_null("/comment").unwrap_err().message,
        "cannot be null"
    );
    assert!(form.set_null("/comment").is_ok());
}

#[test]
fn text_that_breaks_a_pattern_is_refused_at_the_field() {
    let mut schema: Value = serde_json::from_str(SCHEMA_JSON).unwrap();
    schema["properties"]["comment"]["pattern"] = json!("^[a-z ]+$");
    let mut form = Form::new(&Schema::parse(&schema.to_string()).unwrap(), &doc(MAXIMAL));

    let err = form.set_text("/comment", "SHOUTING!").unwrap_err();

    assert_eq!(err.pointer, "/comment");
    assert!(err.message.contains("^[a-z ]+$"), "{}", err.message);
    form.set_text("/comment", "calm words").unwrap();
    assert_eq!(field(&form, "/comment").value, json!("calm words"));
}

#[test]
fn text_shorter_than_min_length_is_refused_at_the_field() {
    let mut schema: Value = serde_json::from_str(SCHEMA_JSON).unwrap();
    schema["properties"]["comment"]["minLength"] = json!(3);
    let mut form = Form::new(&Schema::parse(&schema.to_string()).unwrap(), &doc(MAXIMAL));

    assert!(
        form.set_text("/comment", "ab")
            .unwrap_err()
            .message
            .contains("at least 3")
    );
    assert!(form.set_text("/comment", "abc").is_ok());
}

#[test]
fn an_integer_field_refuses_text_that_is_not_an_integer() {
    let mut schema: Value = serde_json::from_str(SCHEMA_JSON).unwrap();
    schema["properties"]["comment"] = json!({"type": ["integer", "null"]});
    let mut form = Form::new(&Schema::parse(&schema.to_string()).unwrap(), &doc(MAXIMAL));

    assert_eq!(
        form.set_text("/comment", "4x").unwrap_err().message,
        "must be an integer"
    );
    assert_eq!(
        form.set("/comment", json!(1.5)).unwrap_err().message,
        "must be an integer"
    );
    form.set_text("/comment", " 42 ").unwrap();
    assert_eq!(field(&form, "/comment").value, json!(42));
}

#[test]
fn a_save_the_document_refuses_names_the_offending_field() {
    // The walker is looser than the typed model here: it offers a status the
    // document cannot hold, so the refusal comes from the save.
    let mut schema: Value = serde_json::from_str(SCHEMA_JSON).unwrap();
    schema["$defs"]["issue"]["properties"]["status"]["enum"]
        .as_array_mut()
        .unwrap()
        .push(json!("BOGUS"));
    let mut form = Form::new(&Schema::parse(&schema.to_string()).unwrap(), &doc(MAXIMAL));
    form.set("/verdict", json!("FAILED")).unwrap();
    form.set("/issues/bsc#1234567/status", json!("BOGUS"))
        .unwrap();

    let err = form.save().unwrap_err();

    assert_eq!(err.pointer, "/issues/bsc#1234567/status");
}

#[test]
fn a_comment_field_is_multi_line_and_other_text_is_not() {
    let form = form(MAXIMAL);

    assert_eq!(
        field(&form, "/comment").widget,
        Widget::Text {
            multiline: true,
            nullable: true
        }
    );
    assert_eq!(
        field(&form, "/people/reviewer/name").widget,
        Widget::Text {
            multiline: false,
            nullable: true
        }
    );
}

#[test]
fn unfilled_counts_the_null_leaves_left_after_edits() {
    let mut form = form(OPENQA_L3);
    let before = form.unfilled();

    form.set("/verdict", json!("PASSED")).unwrap();

    assert_eq!(form.unfilled(), before - 1);
}

#[test]
fn open_groups_list_keys_the_schema_does_not_declare_as_fixed_rows() {
    let form = form(MAXIMAL);

    let extra = field(&form, "/testing/an_unknown_testing_key");

    assert_eq!(extra.widget, Widget::Fixed);
    assert!(!extra.editable);
}

#[test]
fn a_collapsed_group_hides_its_children_until_toggled() {
    let mut form = form(MAXIMAL);
    let tab = form
        .tabs()
        .iter()
        .position(|t| t.name == "testing")
        .unwrap();
    let pointer = "/testing/install/checks/0/target";
    let shown = |form: &Form| {
        form.fields(tab)
            .iter()
            .any(|f| f.pointer == format!("{pointer}/arch"))
    };
    assert!(form.fields(tab).iter().any(|f| f.pointer == pointer));
    assert!(!shown(&form));

    form.toggle_group(pointer);
    assert!(shown(&form));

    form.toggle_group(pointer);
    assert!(!shown(&form));
}

#[test]
fn locate_opens_the_groups_above_a_hidden_field() {
    let mut form = form(MAXIMAL);

    let pointer = "/testing/install/checks/0/before/examplepkg";
    let tab = form
        .tabs()
        .iter()
        .position(|t| t.name == "testing")
        .unwrap();
    assert!(!form.fields(tab).iter().any(|f| f.pointer == pointer));

    let (found, row) = form.locate(pointer).unwrap();

    assert_eq!(found, tab);
    assert_eq!(form.fields(tab)[row].pointer, pointer);
}

#[test]
fn locate_falls_back_to_the_nearest_enclosing_field() {
    let mut form = form(MAXIMAL);

    let (tab, row) = form.locate("/people/reviewer/nothing/here").unwrap();

    assert_eq!(form.fields(tab)[row].pointer, "/people/reviewer");
}

// ---- tester-filed issues ---------------------------------------------- //

const NEW_ISSUES: &str = mtui_types::fixtures::MAINTENANCE_NEW_ISSUES;

fn pointers(form: &Form, tab: &str) -> Vec<String> {
    let tab = form.tabs().iter().position(|t| t.name == tab).unwrap();
    form.fields(tab).into_iter().map(|f| f.pointer).collect()
}

fn assert_view_in_sync(doc: &ReportDocument) {
    assert_eq!(
        doc.new_issues.as_deref(),
        Some(project_new_issues(&doc.issues).as_slice())
    );
}

#[test]
fn a_filed_bug_is_listed_once_under_new_issues_not_among_the_issues() {
    let form = form(NEW_ISSUES);
    let rows = pointers(&form, "issues");

    assert!(rows.contains(&"/issues/bnc#1276308".to_owned()), "{rows:?}");
    assert!(
        !rows.iter().any(|p| p.starts_with("/issues/bsc#999")),
        "{rows:?}"
    );
    assert!(rows.contains(&"/new_issues/0".to_owned()), "{rows:?}");
}

#[test]
fn a_filed_bugs_title_and_comment_are_editable_but_not_its_id() {
    let form = form(NEW_ISSUES);

    assert!(field(&form, "/new_issues/0/title").editable);
    assert!(field(&form, "/new_issues/0/comment").editable);
    assert!(!field(&form, "/new_issues/0/id").editable);
}

#[test]
fn an_empty_comment_is_listed_so_it_can_be_filled_in() {
    let mut form = form(NEW_ISSUES);
    form.set_null("/new_issues/0/comment").unwrap();
    let saved = form.save().unwrap();
    assert_view_in_sync(&saved.document);

    let mut form = Form::new(&Schema::load().unwrap(), &saved.document);
    assert_eq!(field(&form, "/new_issues/0/comment").value, Value::Null);
    assert!(!form.is_dirty());
    form.set_text("/new_issues/0/comment", "now filled")
        .unwrap();
    let saved = form.save().unwrap();
    let issue = &saved.document.issues[&"bsc#999".parse().unwrap()];
    assert_eq!(issue.comment.as_deref(), Some("now filled"));
}

#[test]
fn a_filed_bug_is_never_counted_as_unfilled() {
    let mut form = form(NEW_ISSUES);
    let before = form.unfilled();
    form.set_null("/new_issues/0/comment").unwrap();
    assert_eq!(form.unfilled(), before);
}

#[test]
fn retitling_a_filed_bug_saves_through_new_issues() {
    let mut form = form(NEW_ISSUES);

    form.set_text("/new_issues/0/title", "retitled").unwrap();
    let saved = form.save().unwrap();

    assert_eq!(saved.touched, ["/new_issues"]);
    let issue = &saved.document.issues[&"bsc#999".parse().unwrap()];
    assert_eq!(issue.title, "retitled");
    assert_eq!(issue.new, Some(true));
    assert_view_in_sync(&saved.document);
}

#[test]
fn filing_a_bug_adds_it_in_key_order_and_saves_as_a_new_issue() {
    let mut form = form(NEW_ISSUES);

    let pointer = form.add_new_issue("bsc#100", "first", Some("c")).unwrap();
    assert_eq!(pointer, "/new_issues/0", "bsc#100 sorts before bsc#999");
    assert!(form.is_dirty());
    assert_eq!(field(&form, "/new_issues/0/title").value, json!("first"));
    let saved = form.save().unwrap();

    assert_eq!(saved.touched, ["/new_issues"]);
    let issue = &saved.document.issues[&"bsc#100".parse().unwrap()];
    assert_eq!((issue.new, issue.title.as_str()), (Some(true), "first"));
    assert_eq!(issue.comment.as_deref(), Some("c"));
    assert_eq!(saved.document.issues.len(), 3);
    assert_view_in_sync(&saved.document);
}

#[test]
fn an_issue_edit_and_a_filed_bug_save_together() {
    let mut form = form(NEW_ISSUES);
    form.set("/issues/bnc#1276308/status", json!("FIXED"))
        .unwrap();
    form.add_new_issue("bsc#5", "t", None).unwrap();

    let saved = form.save().unwrap();

    assert_eq!(saved.touched, ["/issues", "/new_issues"]);
    assert_eq!(saved.document.issues.len(), 3);
    assert_view_in_sync(&saved.document);
}

#[test]
fn filing_a_bug_refuses_a_bad_id_a_taken_id_an_empty_title_and_a_report_without_the_list() {
    let mut form = form(NEW_ISSUES);
    for (id, title) in [
        ("cve#1", "t"),
        ("bsc#999", "t"),
        ("bnc#1276308", "t"),
        ("bsc#1", "  "),
    ] {
        form.add_new_issue(id, title, None).unwrap_err();
    }
    assert!(!form.is_dirty());

    let err = form.add_new_issue("bsc#TBD", "t", None).unwrap_err();
    assert_eq!(err.pointer, "/new_issues");
    assert!(
        err.message.starts_with("\"bsc#TBD\" is not a bug id"),
        "{err}"
    );
    assert!(!form.is_dirty());

    let mut bare = self::form(MAXIMAL);
    let err = bare.add_new_issue("bsc#1", "t", None).unwrap_err();
    assert!(err.message.contains("cannot carry"), "{err}");
}

#[test]
fn only_a_filed_bug_can_be_deleted() {
    let mut form = form(NEW_ISSUES);

    for pointer in [
        "/issues/bnc#1276308",
        "/issues/bnc#1276308/title",
        "/verdict",
    ] {
        let err = form.remove_new_issue(pointer).unwrap_err();
        assert_eq!(
            err.message, "only tester-filed issues can be deleted",
            "{pointer}"
        );
    }
    assert!(form.remove_new_issue("/new_issues/7").is_err());
    assert!(!form.is_dirty());

    form.remove_new_issue("/new_issues/0/title").unwrap();
    let saved = form.save().unwrap();
    assert!(
        !saved
            .document
            .issues
            .contains_key(&"bsc#999".parse().unwrap())
    );
    assert_view_in_sync(&saved.document);
}

#[test]
fn a_bug_filed_on_a_report_without_new_issues_still_shows_among_the_issues() {
    let form = form(MAXIMAL);

    let rows = pointers(&form, "issues");
    assert!(rows.contains(&"/issues/bsc#1234567".to_owned()), "{rows:?}");
}

#[test]
fn an_empty_new_issues_list_still_shows_its_header_row() {
    let mut form = form(NEW_ISSUES);
    form.remove_new_issue("/new_issues/0").unwrap();

    assert_eq!(
        field(&form, "/new_issues").widget,
        Widget::Group {
            expanded: true,
            len: 0
        }
    );
}

/// A C0 control the form cannot leave in place is refused at its own field.
/// Mutation caught: the default arm reports the whole section instead.
#[test]
fn a_save_holding_a_control_character_is_refused_at_its_field() {
    let mut form = form(OPENQA_L3);
    let nul = char::from_u32(0).unwrap();

    form.set_text("/issues/bnc#1253357/comment", &format!("a{nul}b"))
        .unwrap();
    let refused = form.save().unwrap_err();

    assert_eq!(refused.pointer, "/issues/bnc#1253357/comment");
    assert!(
        refused
            .message
            .contains("/issues/bnc#1253357/comment line 1: U+0000"),
        "{refused:?}"
    );
}
