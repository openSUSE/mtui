//! The `list_metadata` command.

use async_trait::async_trait;
use clap::{Arg, ArgAction, ArgMatches};
use mtui_datasources::qem_dashboard::{Embargo, EmbargoUnknown};
use mtui_datasources::{QemDashboardClient, sanitize_url};
use mtui_types::RequestReviewID;
use mtui_types::sanitize::{QUOTE_LIMIT, one_line_list};

use crate::command::{Command, OneTemplate, Scope};
use crate::commands::support::{
    NothingToInstall, json_pin, one_line, one_line_or_mark, session_http, unless_cancelled,
};
use crate::error::{CommandError, CommandResult};
use crate::review::{Composition, TEXT_LIMIT};
use crate::session::Session;

/// Lists the patchinfo metadata for the loaded test report: the QEM
/// Dashboard's embargo state first, then each non-empty `(label, value)` row
/// from [`show_yourself_data`](mtui_testreport::TestReport), as
/// `{label:15}: {value}`, each value one clean line.
pub struct ListMetadata;

#[async_trait]
impl Command for ListMetadata {
    fn name(&self) -> &'static str {
        "list_metadata"
    }

    fn about(&self) -> Option<&'static str> {
        Some(
            "Lists the patchinfo metadata for the loaded test report, and the products \
             composing an SLFO update's binaries.",
        )
    }

    fn scope(&self) -> Scope {
        Scope::Fanout
    }

    fn one_template(&self, args: &ArgMatches) -> Option<OneTemplate> {
        json_pin(args)
    }

    fn configure(&self, cmd: clap::Command) -> clap::Command {
        cmd.arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help(
                    "print one JSON object {rrid, embargoed, embargoed_reason, metadata: \
                     [{label, value}]} for one template: with --json the command never fans \
                     out, so --all-templates is refused and, with several templates loaded, \
                     -T picks one. The first metadata row is Composed, the products composing \
                     a loaded SLFO update's binaries; when it reads none, the object also has \
                     nothing_to_install {reason, searched, searched_omitted?}, the report's \
                     install.no_targets",
                ),
        )
    }

    fn complete(&self, _session: &Session, text: &str, line: &str) -> Vec<String> {
        super::support::complete_choices(&[&["--json"]], Vec::new(), line, text)
    }

    async fn call(&self, session: &mut Session, args: &ArgMatches) -> CommandResult {
        let rrid = session.metadata().rrid().cloned();
        let embargo = match &rrid {
            None => None,
            Some(rrid) => Some(read_embargo(session, rrid).await),
        };
        let reason = match &embargo {
            None => Some("no update is loaded".to_owned()),
            Some(e) => e.reason().map(ToString::to_string),
        };
        let state = embargo.as_ref().map_or("unknown", Embargo::as_str);
        let mut rows = session.metadata().show_yourself_data();
        let (composed, nothing) = composed(session);
        rows.insert(0, ("Composed".to_owned(), composed));
        if args.get_flag("json") {
            let metadata: Vec<serde_json::Value> = rows
                .iter()
                .map(|(label, value)| serde_json::json!({"label": label, "value": value}))
                .collect();
            let mut doc = serde_json::json!({
                "rrid": rrid.as_ref().map(ToString::to_string),
                "embargoed": state,
                "embargoed_reason": reason,
                "metadata": metadata,
            });
            if let Some(nothing) = nothing {
                doc["nothing_to_install"] = serde_json::json!(nothing);
            }
            session.display.println(
                &serde_json::to_string_pretty(&doc)
                    .expect("serialising a serde_json::Value is infallible"),
            );
        } else {
            let value = match &reason {
                Some(reason) => format!("{state} ({reason})"),
                None => state.to_owned(),
            };
            session
                .display
                .println(&format!("{:15}: {}", "Embargoed", one_line(&value, None)));
            for (label, value) in rows {
                let value = shown(&label, &value);
                session.display.println(&format!("{label:15}: {value}"));
            }
        }
        if embargo == Some(Embargo::Unknown(EmbargoUnknown::Cancelled)) {
            return Err(CommandError::Cancelled(
                "list_metadata cancelled while waiting for the QEM Dashboard".to_owned(),
            ));
        }
        Ok(())
    }
}

/// A row's `value` as one clean line, or `?` when nothing printable is left,
/// with a URL's credentials masked.
/// Only the rows of one short text are cut: a cut URL does not open, a cut list
/// hides a package or an issue, and `Composed` comes bounded.
fn shown(label: &str, value: &str) -> String {
    let line = match label {
        "Category" | "Rating" | "Packager" | "Reviewer" | "Slack Review" | "Products"
        | "Testplatform" => return one_line_or_mark(value, TEXT_LIMIT),
        // Folded first: `sanitize_url` drops a line break, which can join two
        // parts into another valid link.
        "Gitea PR" | "Repository" | "Build checks" | "Testreport" => one_line(
            &sanitize_url(&value.replace(['\n', '\r', '\t', '\u{2028}', '\u{2029}'], " ")),
            None,
        ),
        _ => one_line(value, None),
    };
    if line.trim().is_empty() {
        "?".to_owned()
    } else {
        line
    }
}

/// Said after a known `Composed` value.
const BUILT_SET_UNKNOWN: &str = "built set unknown: binaries no product composes are not shown";

/// Which products compose the loaded update's binaries, as one line, and the
/// `install.no_targets` behind a `none`.
fn composed(session: &Session) -> (String, Option<NothingToInstall>) {
    let base = session.metadata().base();
    let composition = match &base.document {
        None => match &base.rrid {
            None => Composition::unknown("no update is loaded"),
            Some(rrid) if !rrid.kind.is_gitea_pull() => Composition::NotApplicable,
            Some(_) => Composition::unknown("the loaded update carries no report document"),
        },
        Some(doc) => match Composition::of(doc) {
            Composition::Known { .. } if base.stale_hash_warning.is_some() => Composition::unknown(
                "the loaded template was generated from another commit than the pull \
                     request head",
            ),
            known => known,
        },
    };
    let text = match composition {
        Composition::Unknown { reason } => format!("unknown ({reason})"),
        known @ Composition::Known { .. } => {
            let doc = base.document.as_ref();
            if let Some(nothing) = doc.and_then(NothingToInstall::beside) {
                let text = match known.not_composed() {
                    None => nothing.composed(true),
                    Some([]) => {
                        format!(
                            "{} (every built binary is composed)",
                            nothing.composed(true)
                        )
                    }
                    Some(names) => format!(
                        "{} (not composed: {})",
                        nothing.composed(true),
                        one_line_list(names, QUOTE_LIMIT)
                    ),
                };
                return (text, Some(nothing));
            }
            match known.not_composed() {
                None => format!("{known} ({BUILT_SET_UNKNOWN})"),
                Some([]) => format!("{known} (every built binary is composed)"),
                Some(names) => format!(
                    "{known} (not composed: {})",
                    one_line_list(names, QUOTE_LIMIT)
                ),
            }
        }
        Composition::NotApplicable => Composition::NotApplicable.to_string(),
    };
    (text, None)
}

/// The dashboard's embargo state for the loaded update. Never fails: every
/// failure, a cancel included, is an unknown state with its reason. Takes what
/// it needs up front: `Session` is `!Sync`, so no borrow of it may cross the
/// await.
fn read_embargo(
    session: &Session,
    rrid: &RequestReviewID,
) -> impl std::future::Future<Output = Embargo> + Send + use<> {
    let client = session_http(session).map(|http| {
        QemDashboardClient::with_client(http, session.config.qem_dashboard_api.clone())
    });
    let source = session.metadata().update_source();
    let pr_url = session.metadata().base().giteapr.clone();
    let cancel = session.cancel_token();
    let rrid = rrid.clone();
    async move {
        let client = match client {
            Ok(client) => client,
            Err(e) => return Embargo::Unknown(EmbargoUnknown::Unreadable(e.to_string())),
        };
        unless_cancelled(
            &cancel,
            client.embargo(&rrid, source, pr_url.as_deref(), &[]),
        )
        .await
        .unwrap_or(Embargo::Unknown(EmbargoUnknown::Cancelled))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::testkit::qem::{dashboard, incident as entry};
    use crate::commands::testkit::teregen::CancelWhileReading;
    use crate::commands::testkit::{empty_session, matches, session_with_hosts};
    use serde_json::{Value, json};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn name_and_fanout_scope() {
        assert_eq!(ListMetadata.name(), "list_metadata");
        assert_eq!(ListMetadata.scope(), Scope::Fanout);
    }

    #[test]
    fn completes_json() {
        let (session, _buf) = empty_session();
        assert_eq!(
            ListMetadata.complete(&session, "--j", "list_metadata --j"),
            ["--json"]
        );
    }

    #[tokio::test]
    async fn renders_only_nonempty_aligned_rows() {
        // The null report's Category/Reviewer/... are empty and dropped; its
        // report-URL rows never are.
        let (mut session, buf) = empty_session();
        let args = matches(&ListMetadata, &[]);
        ListMetadata.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("Build checks   :"), "{out}");
        assert!(out.contains("Testreport     :"), "{out}");
        assert!(!out.contains("Category"), "{out}");
        assert!(
            out.starts_with("Embargoed      : unknown (no update is loaded)\n"),
            "{out}"
        );
    }

    const RRID: &str = "SUSE:Maintenance:4100:900001";

    /// The `Composed` row for a loaded `document`, with the hash check
    /// `stale` or not.
    async fn composed_row(document: &str, stale: bool) -> String {
        let (mut session, buf) = session_with_hosts("SUSE:SLFO:1.2:7819", &["h1"], "ok");
        session.config.qem_dashboard_api = "http://127.0.0.1:9".to_owned();
        let base = session.metadata_mut().base_mut();
        base.document = Some(document.parse().unwrap());
        if stale {
            base.stale_hash_warning = Some("stale".to_owned());
        }
        ListMetadata
            .call(&mut session, &matches(&ListMetadata, &[]))
            .await
            .unwrap();
        let out = buf.contents();
        let row = out.lines().find(|l| l.starts_with("Composed "));
        row.unwrap_or_else(|| panic!("{out}")).to_owned()
    }

    #[tokio::test]
    async fn a_loaded_slfo_update_names_the_products_composing_it() {
        assert_eq!(
            composed_row(mtui_types::fixtures::SLFO_GITEA, false).await,
            "Composed       : SLES-SAP 16.0 only (built set unknown: binaries no product \
             composes are not shown)"
        );
    }

    #[tokio::test]
    async fn hostile_product_text_does_not_reach_the_composed_row() {
        use crate::commands::testkit::teregen::{HOSTILE_SUMMARY, hostile_targets};
        let doc = hostile_targets(mtui_types::fixtures::SLFO_GITEA);
        assert_eq!(
            composed_row(&doc, false).await,
            format!(
                "Composed       : {HOSTILE_SUMMARY} (built set unknown: binaries no product \
                 composes are not shown)"
            )
        );
    }

    #[tokio::test]
    async fn a_loaded_slfo_update_without_a_document_is_unknown() {
        let (mut session, buf) = session_with_hosts("SUSE:SLFO:1.2:7819", &["h1"], "ok");
        session.config.qem_dashboard_api = "http://127.0.0.1:9".to_owned();
        session.metadata_mut().base_mut().document = None;
        ListMetadata
            .call(&mut session, &matches(&ListMetadata, &[]))
            .await
            .unwrap();
        let out = buf.contents();
        let want = "Composed       : unknown (the loaded update carries no report document)";
        assert!(out.lines().any(|l| l == want), "{out}");
    }

    #[tokio::test]
    async fn a_stale_loaded_template_leaves_the_composition_unknown() {
        assert_eq!(
            composed_row(mtui_types::fixtures::SLFO_GITEA, true).await,
            "Composed       : unknown (the loaded template was generated from another commit \
             than the pull request head)"
        );
    }

    const MINIMAL_COMPOSED: &str = "none (minimal report with nothing to install: no product \
         composes this update; TeReGen searched \
         https://download.suse.de/ibs/SUSE:/SLFO:/1.2:/PullRequest:/7819:/SLES/product/repo)";

    /// `list_metadata --json` of a loaded `document`.
    async fn json_of(document: &str, stale: bool) -> Value {
        let (mut session, buf) = session_with_hosts("SUSE:SLFO:1.2:7819", &["h1"], "ok");
        session.config.qem_dashboard_api = "http://127.0.0.1:9".to_owned();
        let base = session.metadata_mut().base_mut();
        base.document = Some(document.parse().unwrap());
        if stale {
            base.stale_hash_warning = Some("stale".to_owned());
        }
        ListMetadata
            .call(&mut session, &matches(&ListMetadata, &["--json"]))
            .await
            .unwrap();
        serde_json::from_str(buf.contents().trim()).unwrap()
    }

    /// A full and a minimal report side by side, as text and as JSON.
    #[tokio::test]
    async fn a_loaded_minimal_report_is_composed_by_none() {
        let minimal = mtui_types::fixtures::slfo_minimal();
        assert_eq!(
            composed_row(&minimal, false).await,
            format!("Composed       : {MINIMAL_COMPOSED}")
        );
        let doc = json_of(&minimal, false).await;
        assert_eq!(
            doc["metadata"][0],
            json!({"label": "Composed", "value": MINIMAL_COMPOSED})
        );
        assert_eq!(
            doc["nothing_to_install"],
            json!({"reason": "not_composed", "searched": [
                "https://download.suse.de/ibs/SUSE:/SLFO:/1.2:/PullRequest:/7819:/SLES/product/repo"
            ]})
        );

        let full = json_of(mtui_types::fixtures::SLFO_GITEA, false).await;
        assert_eq!(
            full["metadata"][0]["value"],
            "SLES-SAP 16.0 only (built set unknown: binaries no product composes are not shown)"
        );
        assert_eq!(
            full.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["embargoed", "embargoed_reason", "metadata", "rrid"]
        );
    }

    #[tokio::test]
    async fn a_hostile_minimal_report_stays_one_bounded_line() {
        use crate::commands::testkit::teregen::{hostile_no_targets, hostile_no_targets_cleaned};
        let doc = hostile_no_targets(&mtui_types::fixtures::slfo_minimal());
        let (reason, searched) = hostile_no_targets_cleaned();
        let value = format!(
            "none (minimal report with nothing to install: TeReGen gave the reason \
             \"{reason}\"; TeReGen searched {})",
            searched.join(", ") + ", and 2 more"
        );
        assert_eq!(
            composed_row(&doc, false).await,
            format!("Composed       : {value}")
        );
        let out = json_of(&doc, false).await;
        assert_eq!(out["metadata"][0]["value"], value.as_str());
        assert_eq!(
            out["nothing_to_install"],
            json!({"reason": reason, "searched": searched, "searched_omitted": 2})
        );
    }

    /// A document with `no_targets` and a target is shown by its composition.
    #[tokio::test]
    async fn no_targets_beside_a_target_changes_nothing() {
        use crate::commands::testkit::teregen::no_targets_beside_targets;
        let doc = no_targets_beside_targets(mtui_types::fixtures::SLFO_GITEA);
        let value =
            "SLES-SAP 16.0 only (built set unknown: binaries no product composes are not shown)";
        assert_eq!(
            composed_row(&doc, false).await,
            format!("Composed       : {value}")
        );
        let out = json_of(&doc, false).await;
        assert_eq!(out["metadata"][0]["value"], value);
        assert_eq!(out.get("nothing_to_install"), None, "{out}");

        let mut bare: Value = serde_json::from_str(&doc).unwrap();
        for target in bare["install"]["targets"].as_array_mut().unwrap() {
            target["binaries"] = json!({});
        }
        let out = json_of(&bare.to_string(), false).await;
        assert_eq!(
            out["metadata"][0]["value"],
            "no install targets in the document (built set unknown: binaries no product \
             composes are not shown)"
        );
        assert_eq!(out.get("nothing_to_install"), None, "{out}");
    }

    /// A minimal report that names no searched repository says nothing of them.
    #[tokio::test]
    async fn a_minimal_report_that_searched_nothing_names_no_repository() {
        let mut doc: Value = serde_json::from_str(&mtui_types::fixtures::slfo_minimal()).unwrap();
        doc["install"]["no_targets"]["searched"] = json!([]);
        let doc = doc.to_string();
        let value = "none (minimal report with nothing to install: no product composes this \
                     update)";
        assert_eq!(
            composed_row(&doc, false).await,
            format!("Composed       : {value}")
        );
        assert_eq!(
            json_of(&doc, false).await["nothing_to_install"],
            json!({"reason": "not_composed", "searched": []})
        );
    }

    /// The suffix says what the document says of the built set; a stale
    /// template shows none of its names.
    #[tokio::test]
    async fn the_composed_row_names_what_no_product_composes() {
        use crate::commands::testkit::teregen::with_not_composed;
        let full = mtui_types::fixtures::SLFO_GITEA;
        let minimal = mtui_types::fixtures::slfo_minimal();
        let eleven: Vec<String> = (0..11).map(|i| format!("bin{i:02}")).collect();
        let refs: Vec<&str> = eleven.iter().map(String::as_str).collect();
        let cases = [
            (
                with_not_composed(full, &refs),
                format!(
                    "SLES-SAP 16.0 only (not composed: {}, and 1 more)",
                    eleven[..10].join(", ")
                ),
            ),
            (
                with_not_composed(full, &["b", "a\u{1b}[2J\nx"]),
                "SLES-SAP 16.0 only (not composed: a x, b)".to_owned(),
            ),
            (
                with_not_composed(full, &[]),
                "SLES-SAP 16.0 only (every built binary is composed)".to_owned(),
            ),
            (
                with_not_composed(&minimal, &["a"]),
                format!("{MINIMAL_COMPOSED} (not composed: a)"),
            ),
            (
                with_not_composed(&minimal, &[]),
                format!("{MINIMAL_COMPOSED} (every built binary is composed)"),
            ),
            (minimal.clone(), MINIMAL_COMPOSED.to_owned()),
        ];
        for (doc, value) in cases {
            assert_eq!(
                composed_row(&doc, false).await,
                format!("Composed       : {value}")
            );
            assert_eq!(json_of(&doc, false).await["metadata"][0]["value"], value);
            let stale = composed_row(&doc, true).await;
            assert!(stale.starts_with("Composed       : unknown ("), "{stale}");
        }
        // A listed name that cleans to nothing is still a listed name.
        let unprintable = composed_row(&with_not_composed(full, &["\u{1b}[2J"]), false).await;
        assert!(
            unprintable.starts_with("Composed       : SLES-SAP 16.0 only (not composed:"),
            "{unprintable}"
        );
    }

    /// A stale minimal template is unknown like any other, in both forms.
    #[tokio::test]
    async fn a_stale_minimal_template_leaves_the_composition_unknown() {
        let minimal = mtui_types::fixtures::slfo_minimal();
        let unknown = "unknown (the loaded template was generated from another commit than the \
                       pull request head)";
        assert_eq!(
            composed_row(&minimal, true).await,
            format!("Composed       : {unknown}")
        );
        let doc = json_of(&minimal, true).await;
        assert_eq!(doc["metadata"][0]["value"], unknown);
        assert_eq!(doc.get("nothing_to_install"), None, "{doc}");
    }

    #[tokio::test]
    async fn a_loaded_maintenance_update_has_no_composition() {
        assert_eq!(
            composed_row(mtui_types::fixtures::MAINTENANCE_OBS, false).await,
            "Composed       : n/a"
        );
    }

    /// A loaded maintenance update has no composition, document or not.
    #[tokio::test]
    async fn a_maintenance_update_without_a_document_has_no_composition() {
        let (mut session, buf) = session_with_hosts(RRID, &["h1"], "ok");
        session.config.qem_dashboard_api = "http://127.0.0.1:9".to_owned();
        session.metadata_mut().base_mut().document = None;
        ListMetadata
            .call(&mut session, &matches(&ListMetadata, &[]))
            .await
            .unwrap();
        let out = buf.contents();
        assert!(out.lines().any(|l| l == "Composed       : n/a"), "{out}");
    }

    #[tokio::test]
    async fn no_document_leaves_the_composition_unknown() {
        let (mut session, buf) = empty_session();
        ListMetadata
            .call(&mut session, &matches(&ListMetadata, &["--json"]))
            .await
            .unwrap();
        let doc: Value = serde_json::from_str(buf.contents().trim()).unwrap();
        assert_eq!(
            doc["metadata"][0],
            json!({"label": "Composed", "value": "unknown (no update is loaded)"})
        );
    }

    fn list(entries: Vec<Value>) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(Value::Array(entries))
    }

    /// `list_metadata` and `list_metadata --json` of a loaded update against
    /// `apiurl`: the first text line and the JSON document.
    async fn both(apiurl: &str) -> (String, Value) {
        let (mut session, buf) = session_with_hosts(RRID, &["h1"], "ok");
        session.config.qem_dashboard_api = apiurl.to_owned();
        ListMetadata
            .call(&mut session, &matches(&ListMetadata, &[]))
            .await
            .unwrap();
        let text = buf.contents();
        let first = text.lines().next().unwrap().to_owned();
        assert!(text.contains("ReviewRequestID: "), "{text}");
        let (mut session, buf) = session_with_hosts(RRID, &["h1"], "ok");
        session.config.qem_dashboard_api = apiurl.to_owned();
        ListMetadata
            .call(&mut session, &matches(&ListMetadata, &["--json"]))
            .await
            .unwrap();
        (first, serde_json::from_str(buf.contents().trim()).unwrap())
    }

    async fn served(answer: ResponseTemplate) -> (String, Value) {
        // The text and the JSON call read once each.
        let server = dashboard(answer, 2).await;
        both(&format!("{}/api", server.uri())).await
    }

    fn assert_state(got: &(String, Value), state: &str, reason: Option<&str>) {
        let (line, doc) = got;
        match reason {
            None => assert_eq!(line, &format!("Embargoed      : {state}")),
            Some(r) => assert_eq!(line, &format!("Embargoed      : {state} ({r})")),
        }
        assert_eq!(doc["rrid"], RRID, "{doc}");
        assert_eq!(doc["embargoed"], state, "{doc}");
        assert_eq!(doc["embargoed_reason"], json!(reason), "{doc}");
        assert!(
            doc["metadata"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["label"] == "ReviewRequestID" && r["value"] == RRID),
            "{doc}"
        );
    }

    #[tokio::test]
    async fn a_true_flag_shows_yes() {
        let got = served(list(vec![
            entry(4099, "SUSE:Maintenance:4099", "smelt", Some(json!(false))),
            entry(4100, "SUSE:Maintenance:4100", "smelt", Some(json!(true))),
        ]))
        .await;
        assert_state(&got, "yes", None);
    }

    #[tokio::test]
    async fn a_false_flag_shows_no() {
        let got = served(list(vec![entry(
            4100,
            "SUSE:Maintenance:4100",
            "smelt",
            Some(json!(false)),
        )]))
        .await;
        assert_state(&got, "no", None);
    }

    /// Kills treating a missing entry as `no`.
    #[tokio::test]
    async fn no_entry_shows_unknown() {
        let got = served(list(vec![entry(
            4099,
            "SUSE:Maintenance:4099",
            "smelt",
            Some(json!(false)),
        )]))
        .await;
        assert_state(
            &got,
            "unknown",
            Some("the QEM Dashboard lists no incident for it"),
        );
    }

    #[tokio::test]
    async fn a_missing_or_non_boolean_flag_shows_unknown() {
        for flag in [None, Some(json!("false"))] {
            let got = served(list(vec![entry(
                4100,
                "SUSE:Maintenance:4100",
                "smelt",
                flag,
            )]))
            .await;
            assert_state(
                &got,
                "unknown",
                Some("its QEM Dashboard incident has no boolean embargoed flag"),
            );
        }
    }

    /// Kills treating a failed read as `no`, and failing the command on one.
    #[tokio::test]
    async fn a_server_error_shows_unknown_with_the_reason_and_succeeds() {
        let server = dashboard(ResponseTemplate::new(500), 2).await;
        let got = both(&format!("{}/api", server.uri())).await;
        let (line, doc) = &got;
        assert!(
            line.starts_with("Embargoed      : unknown (the QEM Dashboard could not be read: ")
                && line.contains("500")
                && !line.contains("fetch failed"),
            "{line}"
        );
        assert_eq!(doc["embargoed"], "unknown", "{doc}");
        let reason = doc["embargoed_reason"].as_str().unwrap();
        assert!(
            reason.contains("500") && !reason.contains(&server.uri()),
            "{reason}"
        );
    }

    #[tokio::test]
    async fn a_transport_failure_shows_unknown() {
        let (line, doc) = both("http://127.0.0.1:1/api").await;
        assert!(
            line.starts_with("Embargoed      : unknown (the QEM Dashboard could not be read: "),
            "{line}"
        );
        assert_eq!(doc["embargoed"], "unknown", "{doc}");
    }

    /// A git update pairs on its pull request's repository.
    #[tokio::test]
    async fn a_git_update_pairs_on_its_repository() {
        let server = dashboard(
            list(vec![
                entry(41, "other/repo", "git", Some(json!(true))),
                entry(41, "products/SLFO", "git", Some(json!(false))),
            ]),
            1,
        )
        .await;
        let (mut session, buf) = session_with_hosts("SUSE:SLFO:1.2:41", &["h1"], "ok");
        session.config.qem_dashboard_api = format!("{}/api", server.uri());
        let base = session.metadata_mut().base_mut();
        base.update_source = mtui_types::UpdateSource::Git;
        base.giteapr = Some("https://src.example.com/products/SLFO/pulls/41".to_owned());
        ListMetadata
            .call(&mut session, &matches(&ListMetadata, &[]))
            .await
            .unwrap();
        assert!(
            buf.contents().starts_with("Embargoed      : no\n"),
            "{}",
            buf.contents()
        );
    }

    /// A cancel during the read shows unknown, then reports the cancel.
    #[tokio::test]
    async fn a_cancel_during_the_read_is_unknown_and_cancelled() {
        let (mut session, buf) = session_with_hosts(RRID, &["h1"], "ok");
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/incidents"))
            .respond_with(CancelWhileReading(
                session.cancel_token(),
                list(vec![entry(
                    4100,
                    "SUSE:Maintenance:4100",
                    "smelt",
                    Some(json!(false)),
                )])
                .set_delay(std::time::Duration::from_secs(30)),
            ))
            .expect(1)
            .mount(&server)
            .await;
        session.config.qem_dashboard_api = format!("{}/api", server.uri());
        let err = ListMetadata
            .call(&mut session, &matches(&ListMetadata, &[]))
            .await
            .unwrap_err();
        assert!(matches!(err, CommandError::Cancelled(_)), "{err:?}");
        assert!(
            buf.contents()
                .starts_with("Embargoed      : unknown (the QEM Dashboard read was cancelled)\n"),
            "{}",
            buf.contents()
        );
    }

    /// `list_metadata` with `flags` of a loaded update whose base `set` changed.
    async fn shown_with(
        flags: &[&str],
        set: impl FnOnce(&mut mtui_testreport::TestReportBase),
    ) -> String {
        let (mut session, buf) = session_with_hosts(RRID, &["h1"], "ok");
        session.config.qem_dashboard_api = "http://127.0.0.1:9".to_owned();
        set(session.metadata_mut().base_mut());
        ListMetadata
            .call(&mut session, &matches(&ListMetadata, flags))
            .await
            .unwrap();
        buf.contents()
    }

    /// Fills every row taken from the report's own fields, each text made by
    /// `text` from a plain one.
    fn fill(base: &mut mtui_testreport::TestReportBase, text: impl Fn(&str) -> String) {
        base.category = text("security");
        base.rating = Some(text("important"));
        base.packager = text("p@example.com");
        base.reviewer = text("alice");
        base.giteapr = Some(text("https://alice:s3cret@src.example.com/pulls/1"));
        base.repository = text("https://bob:hunter2@download.example.com/repo/");
        base.slack_review = Some(mtui_testreport::SlackReviewMarker {
            channel: text("C1"),
            ts: text("1.2"),
        });
        base.bugs = [(text("1200000"), String::new())].into();
        base.jira = [(text("PED-1"), String::new())].into();
        base.packages = [(
            "15".to_owned(),
            [(text("bash"), "1".to_owned())].into_iter().collect(),
        )]
        .into();
        base.products = vec![text("SLES 15 (x86_64)")];
        base.testplatforms = vec![text("base=sles")];
    }

    /// The rows after `Embargoed`, which depends on the system's error text.
    fn after_embargoed(out: &str) -> &str {
        let (first, rest) = out.split_once('\n').unwrap();
        assert!(first.starts_with("Embargoed      : unknown ("), "{out}");
        rest
    }

    fn hostile(text: &str) -> String {
        format!("{text}\u{1b}[2J\nRating\t: \u{202e}forged\u{2028}x")
    }

    #[tokio::test]
    async fn every_row_is_one_clean_line_whatever_the_report_holds() {
        let out = shown_with(&[], |base| fill(base, hostile)).await;
        let reports = mtui_config::Config::default().reports_url;
        let tail = "Rating : forged x";
        assert_eq!(
            after_embargoed(&out),
            format!(
                "Composed       : n/a\n\
                 Bugs           : 1200000 {tail}\n\
                 Build checks   : {reports}/{RRID}/build_checks\n\
                 Category       : security {tail}\n\
                 Gitea PR       : https://***@src.example.com/pulls/1 {tail}\n\
                 Jira           : PED-1 {tail}\n\
                 Packager       : p@example.com {tail}\n\
                 Packages       : bash {tail}\n\
                 Products       : SLES 15 (x86_64) {tail}\n\
                 Rating         : important {tail}\n\
                 Repository     : https://***@download.example.com/repo/ {tail}\n\
                 ReviewRequestID: {RRID}\n\
                 Reviewer       : alice {tail}\n\
                 Slack Review   : C1 {tail} 1.2 {tail}\n\
                 Testplatform   : base=sles {tail}\n\
                 Testreport     : {reports}/{RRID}/log\n"
            )
        );
    }

    /// The report links are built from the configured URLs.
    #[tokio::test]
    async fn a_configured_url_is_cleaned_masked_and_not_cut() {
        let host = format!("carol:pw@reports.example.com/{}", "r".repeat(300));
        let out = shown_with(&[], |base| {
            let mut config = mtui_config::Config::default();
            config.reports_url = hostile(&format!("https://{host}"));
            let old = std::mem::replace(base, mtui_testreport::TestReportBase::new(config));
            base.rrid = old.rrid;
        })
        .await;
        let shown = "https://***@reports.example.com/".to_owned() + &"r".repeat(300);
        let tail = " Rating : forged x";
        let rows: Vec<&str> = after_embargoed(&out)
            .lines()
            .filter(|l| l.starts_with("Build checks") || l.starts_with("Testreport"))
            .collect();
        assert_eq!(
            rows,
            [
                format!("Build checks   : {shown}{tail}/{RRID}/build_checks"),
                format!("Testreport     : {shown}{tail}/{RRID}/log"),
            ],
            "{out}"
        );
    }

    #[tokio::test]
    async fn json_keeps_the_values_as_they_came() {
        for text in [
            hostile as fn(&str) -> String,
            |_| "\u{200b}".to_owned(),
            |t| format!("{t}{}", "x".repeat(301)),
        ] {
            let out = shown_with(&["--json"], |base| fill(base, text)).await;
            let doc: Value = serde_json::from_str(out.trim()).unwrap();
            for (label, value) in [
                ("Bugs", text("1200000")),
                ("Category", text("security")),
                (
                    "Gitea PR",
                    text("https://alice:s3cret@src.example.com/pulls/1"),
                ),
                ("Jira", text("PED-1")),
                ("Packager", text("p@example.com")),
                ("Packages", text("bash")),
                ("Products", text("SLES 15 (x86_64)")),
                ("Rating", text("important")),
                (
                    "Repository",
                    text("https://bob:hunter2@download.example.com/repo/"),
                ),
                ("Reviewer", text("alice")),
                ("Slack Review", format!("{} {}", text("C1"), text("1.2"))),
                ("Testplatform", text("base=sles")),
            ] {
                let row = json!({"label": label, "value": value});
                assert!(doc["metadata"].as_array().unwrap().contains(&row), "{doc}");
            }
        }
    }

    #[test]
    fn a_line_break_in_a_url_is_a_space_not_a_join() {
        for brk in ["\n", "\r", "\r\n", "\t", "\u{2028}", "\u{2029}"] {
            for label in ["Gitea PR", "Repository", "Build checks", "Testreport"] {
                let url = format!("https://src.example.com/pulls/1{brk}2345");
                assert_eq!(
                    shown(label, &url),
                    if brk == "\r\n" {
                        "https://src.example.com/pulls/1  2345"
                    } else {
                        "https://src.example.com/pulls/1 2345"
                    },
                    "{label} {brk:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_value_with_nothing_printable_is_marked() {
        for blank in [
            "\u{1b}[2J\u{200b}\n".to_owned(),
            " ".repeat(301),
            "\n".repeat(301),
        ] {
            let out = shown_with(&[], |base| fill(base, |_| blank.clone())).await;
            assert_eq!(marked(&out), MARKED, "{blank:?}: {out}");
        }
    }

    const MARKED: [&str; 12] = [
        "Bugs",
        "Category",
        "Gitea PR",
        "Jira",
        "Packager",
        "Packages",
        "Products",
        "Rating",
        "Repository",
        "Reviewer",
        "Slack Review",
        "Testplatform",
    ];

    /// The labels of the rows shown as `?`.
    fn marked(out: &str) -> Vec<&str> {
        out.lines()
            .filter_map(|l| l.strip_suffix(": ?"))
            .map(str::trim_end)
            .collect()
    }

    /// A cut URL does not open, and a cut list hides a package or an issue.
    #[tokio::test]
    async fn only_single_texts_are_cut() {
        let long = "x".repeat(301);
        let out = shown_with(&[], |base| fill(base, |_| long.clone())).await;
        let cut = format!("{}{}", &long[..300], mtui_types::sanitize::TRUNCATION_MARK);
        let rows: Vec<(&str, &str)> = out
            .lines()
            .filter_map(|l| l.split_once(": "))
            .filter(|(_, v)| v.starts_with("xx"))
            .map(|(l, v)| (l.trim_end(), v))
            .collect();
        assert_eq!(
            rows,
            [
                ("Bugs", long.as_str()),
                ("Category", &cut),
                ("Gitea PR", &long),
                ("Jira", &long),
                ("Packager", &cut),
                ("Packages", &long),
                ("Products", &cut),
                ("Rating", &cut),
                ("Repository", &long),
                ("Reviewer", &cut),
                ("Slack Review", &cut),
                ("Testplatform", &cut),
            ]
        );
        let exact = "y".repeat(300);
        let out = shown_with(&[], |base| base.category = exact.clone()).await;
        assert!(
            out.contains(&format!("Category       : {exact}\n")),
            "{out}"
        );
    }

    /// The reason can name the configured CA bundle, whose path is kept whole.
    #[tokio::test]
    async fn the_embargoed_reason_is_one_clean_line() {
        let dir = format!("/nonexistent/{}", "c".repeat(400));
        let path = format!("{dir}/ca\u{1b}[2J\nRating: forged");
        for json in [false, true] {
            let (mut session, buf) = session_with_hosts(RRID, &["h1"], "ok");
            session.config.ssl_verify = mtui_config::SslVerify::CaBundle(path.as_str().into());
            let flags: &[&str] = if json { &["--json"] } else { &[] };
            ListMetadata
                .call(&mut session, &matches(&ListMetadata, flags))
                .await
                .unwrap();
            let out = buf.contents();
            if json {
                let doc: Value = serde_json::from_str(out.trim()).unwrap();
                let reason = doc["embargoed_reason"].as_str().unwrap();
                assert!(reason.contains(&path), "{reason}");
            } else {
                let first = out.lines().next().unwrap();
                assert!(
                    first.contains(&format!("{dir}/ca Rating: forged: ")) && first.ends_with(')'),
                    "{out}"
                );
            }
        }
    }

    #[test]
    fn json_never_fans_out() {
        let parsed = |argv: &[&str]| {
            crate::engine::command_parser(&ListMetadata)
                .try_get_matches_from(argv)
                .unwrap()
        };
        let scope = |argv: &[&str], repl| {
            crate::command::resolved_scope(&ListMetadata, &parsed(argv), repl)
        };
        assert_eq!(
            scope(&["--json", "--all-templates"], true)
                .unwrap_err()
                .to_string(),
            "--json reports one template; drop --all-templates and pick one with -T"
        );
        assert_eq!(
            scope(&["--json", "--all-templates"], false)
                .unwrap_err()
                .to_string(),
            "json reports one template; drop all_templates and pick one with template=<RRID>"
        );
        assert_eq!(scope(&["--json"], false).unwrap(), Scope::Explicit);
        assert_eq!(scope(&[], false).unwrap(), Scope::Fanout);
    }
}
