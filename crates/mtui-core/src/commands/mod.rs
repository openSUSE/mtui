//! The mtui command implementations.
//!
//! Every command implements [`Command`](crate::Command) and is wired into the
//! [`Registry`](crate::Registry) by [`register_all`](crate::register_all). Each
//! is a thin async adapter over the lower crates' services, reached through the
//! [`Session`](crate::Session).

pub mod support;

mod perform;

mod downgrade;
mod prepare;
mod reboot;
mod run;
mod setrepo;
pub(crate) mod showrepos;
mod update;
mod zypper;

// Host & session management.
mod addhost;
mod config;
mod hostslock;
mod hoststate;
mod hostsunlock;
mod products;
mod quit;
mod reload;
mod removehost;
mod shell;
mod switch;
mod templates;
mod unload;
mod whoami;

// Backend APIs, openQA/QEM queue & workflow.
mod apicall;
mod approve;
mod checkers;
mod gap_reasons;
mod open_groups;
mod openqa_jobs;
mod openqa_overview;
mod openqa_summary;
mod regenerate;
mod reload_openqa;
mod report_artifact_put;
mod report_check;
mod request_review;
mod review_hold;
mod review_state;
pub(crate) mod row_budget;
mod simpleset;
mod updates;

// Testreport lifecycle, metadata & host-info commands.
mod check_hosts;
mod checkout;
mod commit;
mod coverage;
mod decided_at;
mod listbugs;
mod listhistory;
mod listhosts;
mod listlocks;
mod listmetadata;
mod listpackages;
mod listsessions;
mod listtimeout;
mod listupdatecommands;
mod listversions;
mod mirror;
mod package_diff;
mod settimeout;
mod sftpget;
mod sftpput;
mod showdiff;
mod showlog;

mod export;
mod list_refhosts;
mod load_template;
mod teregen_login;

// REPL-only command-surface additions.
mod edit;
mod help;

pub use apicall::teregen_v2_writer;
pub use downgrade::Downgrade;
pub use prepare::Prepare;
pub use reboot::Reboot;
pub use run::Run;
pub use setrepo::SetRepo;
pub use showrepos::ShowUpdateRepos;
pub use update::Update;
pub use zypper::{Install, Uninstall};

pub use addhost::AddHost;
pub use config::{ConfigCmd, is_secret_attr};
pub use hostslock::HostLock;
pub use hoststate::HostState;
pub use hostsunlock::HostsUnlock;
pub use products::ListProducts;
pub use quit::Quit;
pub use reload::ReloadProducts;
pub use removehost::RemoveHost;
pub use shell::Shell;
pub use switch::Switch;
pub use templates::ListTemplates;
pub use unload::Unload;
pub use whoami::Whoami;

pub use apicall::{Assign, Comment, Reject, Unassign};
pub use approve::Approve;
pub use checkers::Checkers;
pub use openqa_jobs::OpenQAJobs;
pub use openqa_overview::OpenQAOverview;
pub use openqa_summary::OpenQASummary;
pub use regenerate::Regenerate;
pub use reload_openqa::ReloadOpenQA;
pub use report_artifact_put::{ReportArtifactPut, ReproducerNameError};
pub use report_check::{ReportCheck, ReportCheckError};
pub use request_review::RequestReview;
pub use review_hold::HoldRefusal;
pub use review_state::ReviewState;
pub use simpleset::{SetLogLevel, SetWorkflow};
pub use updates::Updates;

pub use check_hosts::CheckHosts;
pub use checkout::Checkout;
pub use commit::Commit;
pub use coverage::Coverage;
pub use edit::Edit;
pub use export::Export;
pub use help::Help;
pub use list_refhosts::ListRefhosts;
pub use listbugs::ListBugs;
pub use listhistory::ListHistory;
pub use listhosts::ListHosts;
pub use listlocks::ListLocks;
pub use listmetadata::ListMetadata;
pub use listpackages::ListPackages;
pub use listsessions::ListSessions;
pub use listtimeout::ListTimeout;
pub use listupdatecommands::ListUpdateCommands;
pub use listversions::ListVersions;
pub use load_template::{LoadTemplate, saved_edits_notice};
pub use package_diff::PackageDiff;
pub use settimeout::SetTimeout;
pub use sftpget::SftpGet;
pub use sftpput::SftpPut;
pub use showdiff::{AnalyzeDiff, ShowDiff};
pub use showlog::ShowLog;
pub use teregen_login::TeregenLogin;

#[cfg(test)]
pub(crate) mod saved_edits_testkit;

/// Shared test scaffolding: a [`Session`](crate::Session) whose active report
/// carries scripted [`MockConnection`](mtui_hosts::MockConnection) hosts and a
/// captured display, so a command's `run` runs end-to-end offline.
#[cfg(test)]
pub(crate) mod testkit {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use mtui_config::Config;
    use mtui_hosts::{HostsGroup, MockConnection, RepoOp, SetRepo, Target};
    use mtui_testreport::{HashCheck, TestReport, TestReportBase};
    use mtui_types::SystemProduct;
    use mtui_types::enums::TargetState;
    use mtui_types::hostlog::CommandLog;

    use crate::display::{ColorMode, CommandPromptDisplay};
    use crate::session::{HOST_CLOSE_TIMEOUT, Session};

    /// A target whose mock connection is scripted with `build`.
    pub(crate) fn target_with(
        host: &str,
        build: impl FnOnce(MockConnection) -> MockConnection,
    ) -> Target {
        let conn = build(MockConnection::new(host));
        Target::with_connection(host, TargetState::Enabled, Box::new(conn))
    }

    /// A target whose package listing names `first` at connect, recorded as
    /// its baseline (none when `first` is empty), and `then` afterwards.
    pub(crate) async fn baselined(host: &str, first: &str, then: &str) -> (Target, MockConnection) {
        baselined_with(host, first, then, |c| c).await
    }

    /// [`baselined`] over a mock further scripted with `build`.
    pub(crate) async fn baselined_with(
        host: &str,
        first: &str,
        then: &str,
        build: impl FnOnce(MockConnection) -> MockConnection,
    ) -> (Target, MockConnection) {
        use mtui_hosts::target::package_set::{BOOTED_PACKAGES_PROBE, PACKAGE_SET_END};
        let listing = |packages: &str| {
            CommandLog::new("", format!("{packages}{PACKAGE_SET_END}\n"), "", 0, 0)
        };
        let conn = build(MockConnection::new(host))
            .with_response(BOOTED_PACKAGES_PROBE, listing(first))
            .with_response_from(BOOTED_PACKAGES_PROBE, 2, listing(then));
        let mut t = Target::with_connection(host, TargetState::Enabled, Box::new(conn.clone()));
        t.record_package_baseline().await;
        (t, conn)
    }

    /// How many package listings `conn` ran.
    pub(crate) fn listings(conn: &MockConnection) -> usize {
        use mtui_hosts::target::package_set::PACKAGE_SET_END;
        conn.commands()
            .iter()
            .filter(|c| c.contains(PACKAGE_SET_END))
            .count()
    }

    /// The `mtui_types::fixtures` inventory with every host renamed to
    /// `<name>.<tag>.invalid`, which fails DNS at once instead of waiting out
    /// the connect timeout on a resolver search domain. `tag` keeps tests that
    /// draw the same slot from the process-wide arbiter apart.
    pub(crate) fn unreachable_refhosts(tag: &str) -> String {
        mtui_types::fixtures::REFHOSTS_YML
            .lines()
            .map(|l| match l.strip_prefix("  - name: ") {
                Some(n) => format!("  - name: {n}.{tag}.invalid\n"),
                None => format!("{l}\n"),
            })
            .collect()
    }

    /// Gets past the pre-flight that refuses a report naming no package
    /// versions.
    pub(crate) fn seed_package(session: &mut Session) {
        session.metadata_mut().base_mut().packages.insert(
            "standard".to_owned(),
            HashMap::from([("pkg-a".to_owned(), "1.0".to_owned())]),
        );
    }

    tokio::task_local! {
        /// Test-only override for [`host_op_budget`](super::support::host_op_budget),
        /// in ms. Unset means the production [`HOST_CLOSE_TIMEOUT`].
        static HOST_OP_BUDGET_MS: u64;
    }

    /// Task-local, not a process-global: a value scoped by [`with_shrunk_budget`]
    /// cannot leak into a sibling test sharing the process, so no lock is needed.
    pub(crate) fn host_op_budget_override() -> std::time::Duration {
        HOST_OP_BUDGET_MS
            .try_with(|ms| std::time::Duration::from_millis(*ms))
            .unwrap_or(HOST_CLOSE_TIMEOUT)
    }

    /// Runs `fut` with [`host_op_budget_override`] shrunk to `ms`, so a dispatch
    /// it abandons costs milliseconds instead of the full production budget.
    ///
    /// The scope does not cross a `tokio::spawn`, so `fut` must stay on this
    /// task end to end (`mtui-core`'s only spawn, in `regenerate.rs`, is off the
    /// budget path); a spawn inside it silently falls back to the production
    /// budget, hanging a bounded-abandon test instead of going red.
    pub(crate) async fn with_shrunk_budget<F: std::future::Future>(ms: u64, fut: F) -> F::Output {
        HOST_OP_BUDGET_MS.scope(ms, fut).await
    }

    /// Captures `tracing` events on the calling thread, so a command's log-only
    /// output (a `succeeded` summary field, a bare `warn!` line) can be
    /// asserted. The one shared capture for this binary.
    ///
    /// Installed **globally and permanently** rather than as a thread-local
    /// default: `tracing` caches callsite interest process-wide, so a callsite
    /// first reached with no subscriber is cached `Interest::never` for good;
    /// scoping moves to a thread-local sink instead. Two consequences:
    /// `LevelFilter::current()` goes to `TRACE` binary-wide (an unfiltered
    /// `Registry` reports no `max_level_hint`), so bound the layer with a
    /// `LevelFilter` if that ever costs rather than going back to a
    /// thread-local default; and **the logging must happen on the arming
    /// thread** — `#[tokio::test]` defaults to current-thread, but adding
    /// `flavor = "multi_thread"` would silently empty the buffer and make an
    /// assertion read as a product bug rather than a harness change.
    pub(crate) mod log_capture {
        use std::cell::RefCell;
        use std::sync::Once;

        use tracing::field::{Field, Visit};
        use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
        use tracing_subscriber::registry::Registry;

        /// The fields of one captured event that commands' tests care about.
        pub(crate) struct Captured {
            /// The event's level.
            pub level: tracing::Level,
            /// The fan-out driver's `succeeded` summary field, if present.
            pub succeeded: Option<String>,
            /// The rendered message, if the event carried a format string.
            pub message: Option<String>,
            /// The template id a per-rrid event carried, if present.
            pub rrid: Option<String>,
            /// The `error` field, if present.
            pub error: Option<String>,
            /// Every field as ` name=value`, in order.
            pub fields: String,
        }

        thread_local! {
            /// The active capture buffer for this thread, if any.
            static SINK: RefCell<Option<Vec<Captured>>> = const { RefCell::new(None) };
        }

        struct CaptureLayer;

        #[derive(Default)]
        struct CaptureVisitor {
            succeeded: Option<String>,
            message: Option<String>,
            rrid: Option<String>,
            error: Option<String>,
            fields: String,
        }

        impl Visit for CaptureVisitor {
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                self.fields
                    .push_str(&format!(" {}={value:?}", field.name()));
                // `succeeded = %…` and bare format-string messages both arrive
                // as `Display` values, already rendered for `record_debug`.
                match field.name() {
                    "succeeded" => self.succeeded = Some(format!("{value:?}")),
                    "message" => self.message = Some(format!("{value:?}")),
                    "rrid" => self.rrid = Some(format!("{value:?}")),
                    "error" => self.error = Some(format!("{value:?}")),
                    _ => {}
                }
            }
        }

        impl<S: tracing::Subscriber> Layer<S> for CaptureLayer {
            fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
                SINK.with(|s| {
                    if let Some(buf) = s.borrow_mut().as_mut() {
                        let mut v = CaptureVisitor::default();
                        event.record(&mut v);
                        if v.succeeded.is_some() || v.message.is_some() {
                            buf.push(Captured {
                                level: *event.metadata().level(),
                                succeeded: v.succeeded,
                                message: v.message,
                                rrid: v.rrid,
                                error: v.error,
                                fields: v.fields,
                            });
                        }
                    }
                });
            }
        }

        /// Arms the capture for this thread (installing the subscriber once).
        pub(crate) fn start() {
            static INSTALL: Once = Once::new();
            INSTALL.call_once(|| {
                // A pre-existing global default would leave the capture empty,
                // which a caller's assertion reports loudly.
                let _ =
                    tracing::subscriber::set_global_default(Registry::default().with(CaptureLayer));
            });
            SINK.with(|s| *s.borrow_mut() = Some(Vec::new()));
        }

        /// Every event captured on this thread since [`start`].
        pub(crate) fn take() -> Vec<Captured> {
            SINK.with(|s| s.borrow_mut().take()).unwrap_or_default()
        }
    }

    /// QEM Dashboard incident-list fixtures, in the dashboard's entry shape
    /// with invented values.
    pub(crate) mod qem {
        use serde_json::{Value, json};
        use wiremock::matchers::{any, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        /// One incident-list entry; `embargoed: None` leaves the key out.
        pub(crate) fn incident(
            number: i64,
            project: &str,
            kind: &str,
            embargoed: Option<Value>,
        ) -> Value {
            let mut e = json!({
                "approved": false, "channels": [], "emu": false, "inReview": true,
                "inReviewQAM": true, "isActive": true, "number": number,
                "packages": ["demo"], "priority": 100, "project": project,
                "rejection_reason": "", "rr_number": null, "scminfo": "",
                "type": kind, "url": "",
            });
            if let Some(flag) = embargoed {
                e["embargoed"] = flag;
            }
            e
        }

        /// A dashboard answering the incident list `reads` times with
        /// `answer` and refusing anything else.
        pub(crate) async fn dashboard(answer: ResponseTemplate, reads: u64) -> MockServer {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/api/incidents"))
                .respond_with(answer)
                .expect(reads)
                .mount(&server)
                .await;
            Mock::given(any())
                .respond_with(ResponseTemplate::new(418))
                .expect(0)
                .mount(&server)
                .await;
            server
        }
    }

    /// A mocked teregen v2 write API and report-document builders, shared by the
    /// document-path tests of `commit`, `approve` and `request_review`.
    pub(crate) mod teregen {
        use std::path::{Path, PathBuf};
        use std::str::FromStr;

        use mtui_datasources::teregen::{TeregenAuth, TeregenV2, TokenStore};
        use mtui_datasources::{HttpClient, VerifyPolicy};
        use mtui_types::report_document::{ReportDocument, Verdict};
        use wiremock::matchers::{method, path as wpath};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        use crate::session::Session;

        const NONCE: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        const PRINCIPAL: &str = "alice";

        pub(crate) fn fixture(name: &str) -> PathBuf {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/obs")
                .join(name)
        }

        pub(crate) fn minimal_document(id: &str) -> ReportDocument {
            ReportDocument::from_str(&document_json(id, "pi")).expect("fixture document parses")
        }

        /// A minimal schema-valid document of `kind` (`maintenance`, `slfo` or
        /// `pi`), as the JSON text a teregen server would send. A maintenance or
        /// SLFO document carries the `review` the schema requires, its yes/no
        /// answers pre-filled as the pipeline does and its comments `null`.
        pub(crate) fn document_json(id: &str, kind: &str) -> String {
            let workflow = if kind == "slfo" { "gitea" } else { "obs" };
            let review = if kind == "pi" {
                ""
            } else {
                r#", "review": {
                    "source": {"new_version_or_package": false,
                               "all_tracked_issues_documented": true,
                               "untracked_changes": false, "comment": null},
                    "build_log": {"test_suite_present": false, "test_suite_sufficient": false,
                                  "test_suite_passed": null, "comment": null}
                }"#
            };
            format!(
                r#"{{
                    "schema_version": "1.0", "id": "{id}", "kind": "{kind}",
                    "workflow": "{workflow}", "generated_at": "2026-01-01T00:00:00Z",
                    "verdict": null, "comment": null,
                    "people": {{"testers": [], "reviewer": {{"name": null}}}},
                    "update": {{"packager": "p", "source_packages": ["a"], "origin": {{}},
                               "products": [{{"name": "n", "version": "v", "archs": ["x86_64"]}}],
                               "patches": [{{"id": "1", "title": "t"}}]}},
                    "install": {{"repository": "http://x/", "targets": [{{
                        "product": "n", "version": "v", "arch": "x86_64",
                        "repository": "http://x/r", "binaries": {{"a": "1-1.x86_64"}}
                    }}], "test_platforms": []}},
                    "issues": {{}}, "testing": {{}}{review}
                }}"#
            )
        }

        /// The trento document (`mtui_types::fixtures::SLFO_GITEA`, composed
        /// on SLES-SAP 16.0 only) recast as `id`, naming the pull request at
        /// `api` and generated from `commit`.
        pub(crate) fn trento_document_json(id: &str, api: &str, commit: &str) -> String {
            let mut doc: serde_json::Value =
                serde_json::from_str(mtui_types::fixtures::SLFO_GITEA).expect("fixture is JSON");
            doc["id"] = serde_json::json!(id);
            doc["update"]["origin"] = serde_json::json!({"api": api, "commit": commit});
            doc.to_string()
        }

        /// [`slfo_minimal`](mtui_types::fixtures::slfo_minimal) recast as
        /// [`trento_document_json`] recasts its document.
        pub(crate) fn minimal_document_json(id: &str, api: &str, commit: &str) -> String {
            let mut doc: serde_json::Value =
                serde_json::from_str(&mtui_types::fixtures::slfo_minimal()).expect("JSON");
            doc["id"] = serde_json::json!(id);
            doc["update"]["origin"] = serde_json::json!({"api": api, "commit": commit});
            doc.to_string()
        }

        /// `doc`, install targets and all, with an `install.no_targets` beside them.
        pub(crate) fn no_targets_beside_targets(doc: &str) -> String {
            let mut doc: serde_json::Value = serde_json::from_str(doc).expect("document is JSON");
            doc["install"]["no_targets"] =
                serde_json::json!({"reason": "not_composed", "searched": ["http://x/s"]});
            doc.to_string()
        }

        /// `doc` with an `install.not_composed` naming `names`, each built once.
        pub(crate) fn with_not_composed(doc: &str, names: &[&str]) -> String {
            let mut doc: serde_json::Value = serde_json::from_str(doc).expect("document is JSON");
            doc["install"]["not_composed"] = names
                .iter()
                .map(|n| ((*n).to_owned(), serde_json::json!(["1-1.1.x86_64"])))
                .collect::<serde_json::Map<_, _>>()
                .into();
            doc.to_string()
        }

        /// `doc` with an `install.no_targets` whose reason and twelve searched
        /// URLs carry line breaks, escape sequences, userinfo and overlong text.
        pub(crate) fn hostile_no_targets(doc: &str) -> String {
            let mut doc: serde_json::Value = serde_json::from_str(doc).expect("document is JSON");
            let mut searched: Vec<String> = (0..12)
                .map(|i| format!("https://user:secret@host{i}.invalid/a\nb\u{1b}]52;c;x\u{7}"))
                .collect();
            searched[1] = format!("https://long.invalid/{}", "p".repeat(500));
            searched[2] = searched[2].replace("user", "us\u{1b}[?25ler");
            doc["install"]["no_targets"] = serde_json::json!({
                "reason": format!(
                    "see https://u\ns\u{1b}[0mer:sec\u{2028}ret@host.invalid/x\n\u{1b}[2Jforged\r\u{9b}1m {}",
                    "r".repeat(200)
                ),
                "searched": searched,
            });
            doc.to_string()
        }

        /// The reason and the searched entries [`hostile_no_targets`] must
        /// print as, two entries left out.
        pub(crate) fn hostile_no_targets_cleaned() -> (String, Vec<String>) {
            let mut searched: Vec<String> = (0..10)
                .map(|i| format!("***@host{i}.invalid/a b"))
                .collect();
            searched[1] = format!("https://long.invalid/{}…[truncated]", "p".repeat(179));
            let reason = "***@host.invalid/x forged ";
            (
                format!("{reason}{}…[truncated]", "r".repeat(80 - reason.len())),
                searched,
            )
        }

        /// A product carrying ESC, an OSC 52 clipboard write, BEL and U+202E.
        pub(crate) const HOSTILE_PRODUCT: &str = "SLES\u{1b}]52;c;ZXZpbA==\u{7}\u{202e}X";
        /// A version carrying U+009B (CSI) and U+2028.
        pub(crate) const HOSTILE_VERSION: &str = "16.0\u{9b}2J\u{2028}forged: line";
        /// How a composition of only the hostile product reads once sanitised.
        pub(crate) const HOSTILE_SUMMARY: &str = "SLESX 16.0 forged: line only";

        /// The document `doc` with every install target's product and version
        /// set to [`HOSTILE_PRODUCT`] and [`HOSTILE_VERSION`].
        pub(crate) fn hostile_targets(doc: &str) -> String {
            let mut doc: serde_json::Value = serde_json::from_str(doc).expect("document is JSON");
            for target in doc["install"]["targets"].as_array_mut().expect("targets") {
                target["product"] = serde_json::json!(HOSTILE_PRODUCT);
                target["version"] = serde_json::json!(HOSTILE_VERSION);
            }
            doc.to_string()
        }

        /// What of the hostile text is left in `out`, raw or as a JSON escape:
        /// serde escapes ESC and BEL but passes U+202E, U+009B and U+2028.
        pub(crate) fn hostile_left(out: &str) -> Vec<&'static str> {
            [
                "\u{1b}", "\u{7}", "\u{202e}", "\u{9b}", "\u{2028}", "\\u001b", "\\u0007",
                "\\u202e", "\\u009b", "\\u2028", "ZXZpbA",
            ]
            .into_iter()
            .filter(|bad| out.contains(bad))
            .collect()
        }

        /// [`document_json`] with its top `verdict` and `comment` set, and any
        /// review comments written.
        pub(crate) fn decided_document_json(
            id: &str,
            kind: &str,
            verdict: Option<Verdict>,
            comment: Option<&str>,
        ) -> String {
            let verdict = serde_json::to_value(verdict).expect("a verdict serialises");
            with_top_fields(id, kind, verdict, serde_json::json!(comment))
        }

        /// A `PASSED` [`document_json`] whose only `report_check` finding under
        /// the auto workflow is a warning: an install row whose version did not
        /// change.
        pub(crate) fn warnings_only(id: &str, kind: &str) -> String {
            let mut doc: serde_json::Value = serde_json::from_str(&decided_document_json(
                id,
                kind,
                Some(Verdict::Passed),
                Some("ok"),
            ))
            .expect("fixture is JSON");
            doc["testing"]["install"] = serde_json::json!({
                "verdict": "PASSED",
                "comment": "installed on h1",
                "checks": [{
                    "target": {"product": "n", "version": "v", "arch": "x86_64"},
                    "refhost": "h1",
                    "verdict": "PASSED",
                    "before": {"a": "1-1.x86_64"},
                    "after": {"a": "1-1.x86_64"},
                }],
            });
            doc.to_string()
        }

        /// [`document_json`] whose top `verdict` is `text`, a value outside the
        /// schema's `PASSED`/`FAILED` vocabulary, with a comment.
        pub(crate) fn unknown_verdict_document_json(id: &str, kind: &str, text: &str) -> String {
            with_top_fields(id, kind, serde_json::json!(text), serde_json::json!("ok"))
        }

        fn with_top_fields(
            id: &str,
            kind: &str,
            verdict: serde_json::Value,
            comment: serde_json::Value,
        ) -> String {
            let mut doc: serde_json::Value =
                serde_json::from_str(&document_json(id, kind)).expect("fixture is JSON");
            doc["verdict"] = verdict;
            doc["comment"] = comment;
            // A decided report has its review comments written too.
            if let Some(review) = doc.get_mut("review") {
                review["source"]["comment"] = "diff reviewed".into();
                review["build_log"]["comment"] = "no test suite".into();
            }
            doc.to_string()
        }

        /// [`slfo_minimal`](mtui_types::fixtures::slfo_minimal), a report with
        /// nothing to install, under `id` and changed by `edit`.
        pub(crate) fn minimal_report_json(
            id: &str,
            edit: impl FnOnce(&mut serde_json::Value),
        ) -> String {
            let mut doc: serde_json::Value =
                serde_json::from_str(&mtui_types::fixtures::slfo_minimal())
                    .expect("fixture is JSON");
            doc["id"] = id.into();
            edit(&mut doc);
            doc.to_string()
        }

        /// Makes the loaded document a [`minimal_report_json`] under the
        /// report's id.
        pub(crate) fn load_minimal_report(
            session: &mut Session,
            edit: impl FnOnce(&mut serde_json::Value),
        ) {
            let id = session.metadata().id();
            let doc = ReportDocument::from_str(&minimal_report_json(&id, edit))
                .expect("the edited fixture parses");
            session.metadata_mut().base_mut().document = Some(doc);
        }

        /// The refusal to record `what` onto `id`, a minimal report with no
        /// tester content.
        pub(crate) fn untouched_minimal_refusal(id: &str, verb: &str, what: &str) -> String {
            format!(
                "{verb} refused: {id} is a minimal report: no product composes this update, so \
                 there is nothing to install, and the loaded copy holds no tester content yet; \
                 recording {what} would upload it, and TeReGen replaces a minimal report with \
                 the full one only until an upload changes it. Set the verdict and `commit` \
                 first, or reload the template if it was committed elsewhere"
            )
        }

        /// Leaves the loaded report with edits no `commit` sent, as a
        /// pending saved copy or as a dirty document, and gives the refusal
        /// of recording `what` onto it; without `pending`, a minimal report's.
        pub(crate) fn hold_unsent_edits(
            session: &mut Session,
            pending: bool,
            verb: &str,
            what: &str,
        ) -> String {
            let id = session.metadata().id();
            let base = session.metadata_mut().base_mut();
            base.document_dirty = true;
            if pending {
                base.pending_uncommitted = Some(mtui_testreport::PendingEdits {
                    path: "/nowhere/document.uncommitted.json".into(),
                    saved: Err("unread".to_owned()),
                });
                return format!(
                    "{id} holds uncommitted edits an earlier run saved at \
                     /nowhere/document.uncommitted.json; load_template --restore-uncommitted \
                     restores them, --discard-authored deletes them"
                );
            }
            format!(
                "{verb} refused: {id} is a minimal report: no product composes this update, so \
                 there is nothing to install, and the loaded copy holds uncommitted edits but \
                 no tester content; recording {what} would upload it, and TeReGen replaces a \
                 minimal report with the full one only until an upload changes it. Set the \
                 verdict and `commit` first"
            )
        }

        /// A `200` serving `body` as TeReGen's stored copy of the document.
        pub(crate) fn stored(body: &str) -> ResponseTemplate {
            ResponseTemplate::new(200)
                .set_body_string(body)
                .insert_header("etag", "\"stored\"")
        }

        /// The document PUT for `id`, expected `puts` times (a 2xx, so a refused
        /// upload cannot hide one), and its GET answered with `get`.
        pub(crate) async fn mount_report(
            server: &MockServer,
            id: &str,
            kind: &str,
            puts: u64,
            get: impl wiremock::Respond + 'static,
        ) {
            Mock::given(method("PUT"))
                .and(wpath(format!("/reports/{id}")))
                .respond_with(
                    ResponseTemplate::new(202)
                        .set_body_string(document_json(id, kind))
                        .insert_header("etag", "\"fresh\""),
                )
                .expect(puts)
                .mount(server)
                .await;
            Mock::given(method("GET"))
                .and(wpath(format!("/reports/{id}")))
                .respond_with(get)
                .mount(server)
                .await;
        }

        /// A teregen mock with the auth handshake and [`mount_report`].
        pub(crate) async fn teregen_answering(
            id: &str,
            kind: &str,
            puts: u64,
            get: impl wiremock::Respond + 'static,
        ) -> MockServer {
            let server = MockServer::start().await;
            mount_auth_success(&server).await;
            mount_report(&server, id, kind, puts, get).await;
            server
        }

        /// Answers a document PUT with the document it was sent, as TeReGen
        /// stores it, under a new etag.
        pub(crate) struct EchoDocument;

        impl wiremock::Respond for EchoDocument {
            fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
                ResponseTemplate::new(202)
                    .set_body_bytes(request.body.clone())
                    .insert_header("etag", "\"fresh\"")
            }
        }

        /// Answers with its template after cancelling the token, as a cancel
        /// arriving while the request is in flight would.
        pub(crate) struct CancelWhileReading(
            pub(crate) tokio_util::sync::CancellationToken,
            pub(crate) ResponseTemplate,
        );

        impl wiremock::Respond for CancelWhileReading {
            fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
                self.0.cancel();
                self.1.clone()
            }
        }

        /// Requests that change something: anything but a `GET`.
        pub(crate) fn writes(requests: &[wiremock::Request]) -> usize {
            requests
                .iter()
                .filter(|r| r.method != wiremock::http::Method::GET)
                .count()
        }

        /// `GET /reports/{id}`: reads of TeReGen's copy of the document.
        pub(crate) fn document_reads(requests: &[wiremock::Request], id: &str) -> usize {
            requests
                .iter()
                .filter(|r| {
                    r.method == wiremock::http::Method::GET
                        && r.url.path() == format!("/reports/{id}")
                })
                .count()
        }

        /// Serves `doc_json` as `GET /reports/{id}`.
        pub(crate) async fn mount_document(server: &MockServer, id: &str, doc_json: &str) {
            Mock::given(method("GET"))
                .and(wpath(format!("/reports/{id}")))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_string(doc_json)
                        .insert_header("etag", "\"fixture\""),
                )
                .mount(server)
                .await;
        }

        /// Serves the shipped schema as `GET /schema`, so a load sees no drift.
        pub(crate) async fn mount_schema(server: &MockServer) {
            Mock::given(method("GET"))
                .and(wpath("/schema"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_string(mtui_types::report_document::SCHEMA_JSON),
                )
                .mount(server)
                .await;
        }

        pub(crate) fn auth_for(server: &MockServer, store_path: PathBuf) -> TeregenAuth {
            TeregenAuth::new(
                server.uri(),
                PRINCIPAL.to_owned(),
                Some(fixture("id_ed25519")),
                None,
                HttpClient::new(VerifyPolicy::Default(true)).expect("client builds"),
            )
            .with_store(Some(TokenStore::at(store_path)))
        }

        pub(crate) fn store_path() -> (tempfile::TempDir, PathBuf) {
            let dir = tempfile::tempdir().unwrap();
            let store_file = dir.path().join("teregen-token.json");
            (dir, store_file)
        }

        pub(crate) fn teregen_v2_client(server: &MockServer, store_file: PathBuf) -> TeregenV2 {
            let http = HttpClient::new(VerifyPolicy::Default(false)).unwrap();
            TeregenV2::with_client(http, &server.uri()).with_auth(auth_for(server, store_file))
        }

        pub(crate) async fn mount_auth_success(server: &MockServer) {
            Mock::given(method("POST"))
                .and(wpath("/auth/ssh/challenge"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"nonce": NONCE})),
                )
                .mount(server)
                .await;
            Mock::given(method("POST"))
                .and(wpath("/auth/ssh/verify"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "token": "a".repeat(64),
                })))
                .mount(server)
                .await;
        }

        /// The JSON body of the one `PUT /reports/{id}` that reached `server`.
        pub(crate) async fn document_put_body(server: &MockServer, id: &str) -> serde_json::Value {
            let requests = server.received_requests().await.expect("recording is on");
            let path = format!("/reports/{id}");
            let mut puts = requests
                .iter()
                .filter(|r| r.method.as_str() == "PUT" && r.url.path() == path);
            let put = puts.next().expect("a document PUT was sent");
            assert!(puts.next().is_none(), "exactly one document PUT");
            serde_json::from_slice(&put.body).expect("the PUT body is JSON")
        }

        /// Writes an oscrc under `dir` whose only section is `server`, signing
        /// with the fixture key, so the teregen writer resolves against a mock.
        pub(crate) fn write_oscrc(dir: &Path, server: &MockServer) -> PathBuf {
            let oscrc = dir.join("oscrc");
            std::fs::write(
                &oscrc,
                format!(
                    "[{}]\nuser = {PRINCIPAL}\nsshkey = {}\n",
                    server.uri(),
                    fixture("id_ed25519").display()
                ),
            )
            .unwrap();
            oscrc
        }

        /// Sets a loaded report's `path` to a fresh, empty working directory, so
        /// `report_wd()`/`collect_artifacts` resolve against an empty directory.
        pub(crate) fn set_bare_report_wd(session: &mut Session) -> tempfile::TempDir {
            let tmp = tempfile::tempdir().unwrap();
            session.metadata_mut().base_mut().path = Some(tmp.path().join("metadata.json"));
            tmp
        }
    }

    pub(crate) use crate::test_support::NoOscrc;

    /// Turns the review-hold check back on for a session a builder seeded as
    /// held.
    pub(crate) fn hold_live(session: &mut Session) {
        session.hold_assumed = false;
    }

    /// A minimal loaded report with a settable RRID and host group.
    pub struct FakeReport {
        base: TestReportBase,
        rrid: String,
        /// `perform_update` returns an `Err`, exercising the failure path
        /// (error toast, non-`Ok` result).
        fail_update: bool,
        /// `perform_update`'s `Err` is a cancellation, not a failure — the only
        /// way to reach `map_flow_error`'s `Cancelled` arm from the command
        /// layer, since `fail_update`'s error is not `is_cancelled()`.
        cancel_update: bool,
        /// `perform_update` excludes `h2` and completes on `h1`: an `Err` naming
        /// `h2` that carries `completed = ["h1"]`, plus the exclusion's
        /// degradation, as the real flow emits for a partial run.
        partial_update: bool,
        /// `perform_update` emits both *check-section* diagnostic shapes — the
        /// routine kind a healthy update produces. **Off by default**:
        /// a clean transaction emits none, and fabricating them unconditionally
        /// left `update`'s only display output coming from the fixture, which
        /// disarmed `mcp_nonempty_success_guard` for the one command that was
        /// silent on success (#525).
        update_diagnostics: bool,
        /// `perform_update` succeeds but records two
        /// [`Diagnostic::degradation`](mtui_testreport::Diagnostic::degradation)s
        /// — the run's result was less than asked for. Distinct from
        /// `update_diagnostics`, which is check output and means nothing failed.
        update_degradations: bool,
        /// The `perform_install`/`uninstall`/`prepare`/`downgrade` flows return
        /// an `Err` naming host `h1`, exercising `perform::drive`'s failure path.
        fail_perform: bool,
        /// The `perform_install`/`uninstall`/`prepare`/`downgrade` flows fail on
        /// `h2` and complete on `h1`: an `Err` naming `h2` that carries
        /// `completed = ["h1"]`.
        partial_perform: bool,
        /// The `perform_install`/`uninstall`/`prepare`/`downgrade` flows stop at
        /// a cancellation checkpoint, the only way to reach
        /// `map_flow_error`'s `Cancelled` arm for those ops.
        cancel_perform: bool,
        /// `perform_install` succeeds but records one
        /// [`Diagnostic::degradation`](mtui_testreport::Diagnostic::degradation),
        /// exercising `perform::drive`'s render path for the non-`update` ops,
        /// whose test double otherwise emits no diagnostics at all.
        install_degradation: bool,
        /// [`as_set_repo`](TestReport::as_set_repo) returns `Some`, so `set_repo`
        /// drives `run_zypper` over `set_repo_repos` — the only public path
        /// recording [`Target::last_repo`], hence the only way to exercise the
        /// per-host repo summary.
        set_repo_enabled: bool,
        /// The repo map `set_repo` hands `run_zypper`.
        set_repo_repos: std::collections::BTreeMap<SystemProduct, String>,
    }

    impl FakeReport {
        /// Echoes a set `--allow-removal` as a diagnostic, so a test can see
        /// that the flag reached the report.
        fn note_allow_removal(
            allow_removal: bool,
            diagnostics: &mut Vec<mtui_testreport::Diagnostic>,
        ) {
            if allow_removal {
                diagnostics.push(mtui_testreport::Diagnostic::plain("allow_removal was set"));
            }
        }

        /// The shared verdict for the `perform_install`-family overrides.
        fn perform_verdict(&self) -> Result<(), mtui_testreport::UpdateError> {
            if self.cancel_perform {
                Err(mtui_testreport::UpdateError::cancelled(
                    "stopped at a cancellation checkpoint",
                ))
            } else if self.partial_perform {
                Err(mtui_testreport::UpdateError::new("RPM Error", "h2")
                    .with_completed(vec!["h1".to_owned()]))
            } else if self.fail_perform {
                Err(mtui_testreport::UpdateError::new("RPM Error", "h1"))
            } else {
                Ok(())
            }
        }
    }

    #[async_trait]
    impl SetRepo for FakeReport {
        async fn set_repo(&self, target: &mut Target, operation: RepoOp) {
            let rrid = self.base.rrid.clone().expect("test rrid set");
            let cmd = match operation {
                RepoOp::Add => "ar",
                RepoOp::Remove => "-n rr",
            };
            target
                .repo_manager()
                .run_zypper(cmd, &self.set_repo_repos, &rrid)
                .await;
        }
    }

    #[async_trait]
    impl TestReport for FakeReport {
        fn base(&self) -> &TestReportBase {
            &self.base
        }
        fn base_mut(&mut self) -> &mut TestReportBase {
            &mut self.base
        }
        fn id(&self) -> String {
            self.rrid.clone()
        }
        async fn perform_update(
            &self,
            _targets: &mut HostsGroup,
            options: mtui_testreport::UpdateOptions,
            diagnostics: &mut Vec<mtui_testreport::Diagnostic>,
        ) -> Result<(), mtui_testreport::UpdateError> {
            Self::note_allow_removal(options.allow_removal, diagnostics);
            if self.update_diagnostics {
                // Both shapes, so the render path is exercised fully.
                diagnostics.push(mtui_testreport::Diagnostic::highlighted(
                    "\nwarning: extra rpm output\n",
                ));
                diagnostics.push(mtui_testreport::Diagnostic::plain(
                    "The following package is not supported by its vendor:\nfoo",
                ));
            }
            if self.update_degradations {
                // The two sites #534's review names, verbatim in shape.
                diagnostics.push(mtui_testreport::Diagnostic::degradation(
                    "newpackage prepare after update failed (h1: RPM Error); the update \
                     stands, the newpackage step did not happen",
                ));
                diagnostics.push(mtui_testreport::Diagnostic::degradation(
                    "failed to remove the test update repo on h1; remove it manually with \
                     `set_repo --remove`",
                ));
            }
            if self.cancel_update {
                Err(mtui_testreport::UpdateError::cancelled(
                    "update cancelled before the patch command",
                ))
            } else if self.partial_update {
                let excluded = mtui_testreport::UpdateError::new(
                    "this host's products (SLES-16.1.x86_64) compose none of the update's \
                     packages; it was excluded from the update",
                    "h2",
                );
                diagnostics.push(mtui_testreport::Diagnostic::degradation(
                    excluded.to_string(),
                ));
                Err(excluded.with_completed(vec!["h1".to_owned()]))
            } else if self.fail_update {
                Err(mtui_testreport::UpdateError::new(
                    "update stack locked",
                    "h1",
                ))
            } else {
                Ok(())
            }
        }
        async fn perform_install(
            &self,
            _targets: &mut HostsGroup,
            _packages: &[String],
            allow_removal: bool,
            diagnostics: &mut Vec<mtui_testreport::Diagnostic>,
        ) -> Result<(), mtui_testreport::UpdateError> {
            Self::note_allow_removal(allow_removal, diagnostics);
            if self.install_degradation {
                diagnostics.push(mtui_testreport::Diagnostic::degradation(
                    "install lost a hold in the reboot gap (h1)",
                ));
            }
            self.perform_verdict()
        }
        async fn perform_uninstall(
            &self,
            _targets: &mut HostsGroup,
            _packages: &[String],
            allow_removal: bool,
            diagnostics: &mut Vec<mtui_testreport::Diagnostic>,
        ) -> Result<(), mtui_testreport::UpdateError> {
            Self::note_allow_removal(allow_removal, diagnostics);
            self.perform_verdict()
        }
        async fn perform_prepare(
            &self,
            _targets: &mut HostsGroup,
            _packages: &[String],
            _force: bool,
            _testing: bool,
            _installed_only: bool,
            allow_removal: bool,
            diagnostics: &mut Vec<mtui_testreport::Diagnostic>,
        ) -> Result<(), mtui_testreport::UpdateError> {
            Self::note_allow_removal(allow_removal, diagnostics);
            self.perform_verdict()
        }
        async fn perform_downgrade(
            &self,
            _targets: &mut HostsGroup,
            _packages: &[String],
            allow_removal: bool,
            diagnostics: &mut Vec<mtui_testreport::Diagnostic>,
        ) -> Result<(), mtui_testreport::UpdateError> {
            Self::note_allow_removal(allow_removal, diagnostics);
            self.perform_verdict()
        }
        fn as_set_repo(&self) -> Option<&dyn SetRepo> {
            if self.set_repo_enabled {
                Some(self)
            } else {
                None
            }
        }
        fn update_repos_parser(&self) -> HashMap<SystemProduct, String> {
            HashMap::new()
        }
        async fn check_hash(&self, _http: &mtui_datasources::HttpClient) -> HashCheck {
            HashCheck::Ok
        }
    }

    /// A shared byte buffer used as the display sink.
    #[derive(Clone)]
    pub(crate) struct Buffer(Arc<Mutex<Vec<u8>>>);

    impl Buffer {
        /// A fresh, empty capture buffer (for tests building a custom session).
        #[must_use]
        pub(crate) fn new() -> Self {
            Self(Arc::new(Mutex::new(Vec::new())))
        }

        /// The captured output as a `String`.
        #[must_use]
        pub(crate) fn contents(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    impl std::io::Write for Buffer {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Builds a `Target` backed by a mock whose every command returns `stdout`
    /// with exit code 0.
    fn scripted_target(host: &str, stdout: &str) -> Target {
        let conn = MockConnection::new(host).with_default(CommandLog::new("", stdout, "", 0, 0));
        Target::with_connection(host, TargetState::Enabled, Box::new(conn))
    }

    /// A host over `conn` whose system names it: `sles-<host>-x86_64`.
    pub(crate) fn host_with_own_system(host: &str, conn: MockConnection) -> Target {
        let mut target = Target::with_connection(host, TargetState::Enabled, Box::new(conn));
        let base = SystemProduct::new("SLES", host, "x86_64");
        target.set_system(mtui_types::System::new(base, [].into(), false), false);
        target
    }

    /// How a listing must show [`hostile_host`]'s system.
    pub(crate) fn hostile_system_shown() -> String {
        format!(
            "sles h9: ok {}…[truncated]-modules-15 5-x86_64",
            "x".repeat(68)
        )
    }

    /// A host echoing `stdout` whose base product and one addon carry hostile fields.
    pub(crate) fn hostile_host(host: &str, stdout: &str) -> Target {
        use mtui_types::fixtures::hostile_field;
        let mut target = scripted_target(host, stdout);
        let product =
            |arch: &str| SystemProduct::new(hostile_field("SLES"), "15\u{1b}[2J\n5", arch);
        target.set_system(
            mtui_types::System::new(product("x86_64\u{202e}"), [product("x86_64")].into(), false),
            false,
        );
        target
    }

    /// A [`LoadPublisher`](crate::LoadPublisher) answering `accept`, reporting
    /// `closed`, and recording each publish with how many events `watch` had
    /// seen at that moment, and each activation. Either fires `cancel` first, as
    /// a shutdown landing just before it does.
    #[derive(Default)]
    pub(crate) struct TestPublisher {
        pub(crate) cancel: Option<tokio_util::sync::CancellationToken>,
        pub(crate) accept: bool,
        pub(crate) closed: bool,
        pub(crate) watch: Option<MockConnection>,
        pub(crate) published: Mutex<Vec<(String, crate::ReportEntry, usize)>>,
        pub(crate) activated: Mutex<Vec<String>>,
    }

    impl crate::LoadPublisher for TestPublisher {
        fn publish(
            &self,
            rrid: String,
            entry: crate::ReportEntry,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>> {
            if let Some(cancel) = &self.cancel {
                cancel.cancel();
            }
            let seen = self.watch.as_ref().map_or(0, |c| c.events().len());
            self.published.lock().unwrap().push((rrid, entry, seen));
            let accept = self.accept;
            Box::pin(async move { accept })
        }

        fn activate(
            &self,
            rrid: String,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>> {
            if let Some(cancel) = &self.cancel {
                cancel.cancel();
            }
            self.activated.lock().unwrap().push(rrid);
            let accept = self.accept;
            Box::pin(async move { accept })
        }

        fn closed(&self) -> bool {
            self.closed
        }
    }

    /// A mock host that parses as `name` `baseversion` SP `patchlevel` with
    /// `transactional-update.conf` present, and `/` mounted read-only or
    /// read-write: the mount, not the file, decides the transactional key.
    pub(crate) fn product_host(
        host: &str,
        name: &str,
        baseversion: &str,
        patchlevel: &str,
        read_only_root: bool,
    ) -> MockConnection {
        let product = format!(
            "<product><name>{name}</name><baseversion>{baseversion}</baseversion>\
             <patchlevel>{patchlevel}</patchlevel><arch>x86_64</arch></product>"
        );
        let mode = if read_only_root { "ro" } else { "rw" };
        MockConnection::new(host)
            .with_listing("/etc/products.d", [format!("{name}.prod")])
            .with_link("/etc/products.d/baseproduct", format!("{name}.prod"))
            .with_file(format!("/etc/products.d/{name}.prod"), product.into_bytes())
            .with_file("/usr/etc/transactional-update.conf", Vec::new())
            .with_file(
                "/proc/self/mounts",
                format!("/dev/vda2 / btrfs {mode},relatime 0 0\n").into_bytes(),
            )
    }

    /// A host that accepts SSH but whose products cannot be read, the error
    /// holding a line break, a CSI, U+009B, U+202E and 400 `x`.
    pub(crate) fn unreadable_products_host(host: &str) -> MockConnection {
        MockConnection::new(host).with_sftp_session_error(format!(
            "a\nb\u{1b}[2Jc\u{9b}31md\u{202e}e{}",
            "x".repeat(400)
        ))
    }

    /// The whole reason [`unreadable_products_host`] is refused with.
    pub(crate) fn unreadable_products_reason(host: &str) -> String {
        let error = format!("transport error on {host}: a bcde{}", "x".repeat(400));
        format!("products unreadable: {}…[truncated]", &error[..300])
    }

    /// A session (interactive `false`) whose active report has the named hosts,
    /// each mock echoing `stdout`, plus a captured display.
    #[must_use]
    pub(crate) fn session_with_hosts(
        rrid: &str,
        hosts: &[&str],
        stdout: &str,
    ) -> (Session, Buffer) {
        let targets: Vec<Target> = hosts.iter().map(|h| scripted_target(h, stdout)).collect();
        session_with_targets(rrid, targets)
    }

    /// One host per `(name, ok)` pair: `ok == false` wires a [`MockConnection`]
    /// whose `sftp_put` fails (host name in the reason), exercising `put`'s
    /// per-host upload aggregation.
    #[must_use]
    pub(crate) fn session_with_upload_outcomes(
        rrid: &str,
        hosts: &[(&str, bool)],
    ) -> (Session, Buffer) {
        let targets: Vec<Target> = hosts
            .iter()
            .map(|&(name, ok)| {
                let mut conn =
                    MockConnection::new(name).with_default(CommandLog::new("", "", "", 0, 0));
                if !ok {
                    conn = conn.with_sftp_put_failure(format!("{name} disk full"));
                }
                Target::with_connection(name, TargetState::Enabled, Box::new(conn))
            })
            .collect();
        session_with_targets(rrid, targets)
    }

    /// One host per `(name, ok)` pair for `reboot`: `ok == true` wires a
    /// [`MockConnection::with_changing_boot_id`] (differing pre/post reads ⇒
    /// recorded success), `ok == false` a *fixed* boot id (⇒ recorded failure).
    #[must_use]
    pub(crate) fn session_with_reboot_outcomes(
        rrid: &str,
        hosts: &[(&str, bool)],
    ) -> (Session, Buffer) {
        let targets: Vec<Target> = hosts
            .iter()
            .map(|&(name, ok)| {
                let mut conn =
                    MockConnection::new(name).with_default(CommandLog::new("", "", "", 0, 0));
                if ok {
                    conn = conn.with_changing_boot_id();
                } else {
                    // Fixed *non-empty*: an empty id reads as "could not
                    // confirm" ⇒ Ok, which would disarm the assertion.
                    conn = conn.with_response(
                        "cat /proc/sys/kernel/random/boot_id",
                        CommandLog::new(
                            "cat /proc/sys/kernel/random/boot_id",
                            "boot-fixed\n",
                            "",
                            0,
                            0,
                        ),
                    );
                }
                Target::with_connection(name, TargetState::Enabled, Box::new(conn))
            })
            .collect();
        session_with_targets(rrid, targets)
    }

    /// Which [`FakeReport`] toggles a [`session_with_fake`] session enables.
    #[derive(Default)]
    struct FakeFlags {
        fail_update: bool,
        cancel_update: bool,
        partial_update: bool,
        update_diagnostics: bool,
        update_degradations: bool,
        fail_perform: bool,
        partial_perform: bool,
        cancel_perform: bool,
        install_degradation: bool,
        set_repo_enabled: bool,
        set_repo_repos: std::collections::BTreeMap<SystemProduct, String>,
    }

    /// The one builder behind every `session_with_*` below: buffer, display,
    /// session and active [`FakeReport`] from already-built `targets`.
    #[must_use]
    fn session_with_fake(
        rrid: &str,
        targets: Vec<Target>,
        flags: FakeFlags,
        report_path: Option<PathBuf>,
    ) -> (Session, Buffer) {
        let buf = Buffer(Arc::new(Mutex::new(Vec::new())));
        let display = CommandPromptDisplay::with_sink(Box::new(buf.clone()), ColorMode::Never);
        let mut session = Session::with_display(Config::default(), false, display);

        let mut base = TestReportBase::new(Config::default());
        base.targets = HostsGroup::new(targets, false);
        base.rrid = rrid.parse().ok();
        if let Some(path) = report_path {
            base.path = Some(path);
        }
        session.templates.add(Box::new(FakeReport {
            base,
            rrid: rrid.to_owned(),
            fail_update: flags.fail_update,
            cancel_update: flags.cancel_update,
            partial_update: flags.partial_update,
            update_diagnostics: flags.update_diagnostics,
            update_degradations: flags.update_degradations,
            fail_perform: flags.fail_perform,
            partial_perform: flags.partial_perform,
            cancel_perform: flags.cancel_perform,
            install_degradation: flags.install_degradation,
            set_repo_enabled: flags.set_repo_enabled,
            set_repo_repos: flags.set_repo_repos,
        }));
        session.hold_assumed = true;
        // Install the active handle so direct `command.call()` tests (which
        // bypass the fan-out driver) read the report through `metadata()`.
        assert!(
            session.activate(rrid).is_active(),
            "seeded template must activate"
        );
        (session, buf)
    }

    /// One host per `(name, ok)` pair for `get`: `ok == false` wires a
    /// [`MockConnection::failing_sftp_get`], exercising the download
    /// aggregation's failure path. The report carries a real checkout path so
    /// `report_wd` resolves.
    #[must_use]
    pub(crate) fn session_with_download_outcomes(
        rrid: &str,
        hosts: &[(&str, bool)],
        report_wd: &std::path::Path,
    ) -> (Session, Buffer) {
        let targets: Vec<Target> = hosts
            .iter()
            .map(|&(name, ok)| {
                let mut conn =
                    MockConnection::new(name).with_default(CommandLog::new("", "", "", 0, 0));
                if !ok {
                    conn = conn.failing_sftp_get();
                }
                Target::with_connection(name, TargetState::Enabled, Box::new(conn))
            })
            .collect();
        // `report_wd` is the parent dir of the loaded report path.
        session_with_fake(
            rrid,
            targets,
            FakeFlags::default(),
            Some(report_wd.join("report.txt")),
        )
    }

    /// A session whose active report has the given already-built `targets` —
    /// the building block behind [`session_with_hosts`], for callers pre-wiring
    /// a target beyond the uniform stdout-echo mock.
    #[must_use]
    pub(crate) fn session_with_targets(rrid: &str, targets: Vec<Target>) -> (Session, Buffer) {
        session_with_fake(rrid, targets, FakeFlags::default(), None)
    }

    /// Like [`session_with_targets`], but the active report can add/remove
    /// issue repos, for commands under test that require it (`set_repo`).
    /// Every host carries [`setrepo_product`], which the update has a
    /// repository for.
    #[must_use]
    pub(crate) fn session_with_targets_and_set_repo(
        rrid: &str,
        targets: Vec<Target>,
    ) -> (Session, Buffer) {
        let product = setrepo_product();
        let targets = targets.into_iter().map(|t| carrying(t, &product)).collect();
        session_with_setrepo(rrid, targets, &[product])
    }

    /// The product a `SetRepo`-capable fixture host carries unless the test
    /// names its own.
    fn setrepo_product() -> SystemProduct {
        SystemProduct::new("SLES", "16.0", "x86_64")
    }

    /// `target` with `product` as its only installed product.
    fn carrying(mut target: Target, product: &SystemProduct) -> Target {
        target.set_system(
            mtui_types::system::System::new(
                product.clone(),
                std::collections::BTreeSet::new(),
                false,
            ),
            false,
        );
        target
    }

    /// A `SetRepo`-capable report over `targets`, with one repository per
    /// `repos` product.
    fn session_with_setrepo(
        rrid: &str,
        targets: Vec<Target>,
        repos: &[SystemProduct],
    ) -> (Session, Buffer) {
        session_with_fake(
            rrid,
            targets,
            FakeFlags {
                set_repo_enabled: true,
                set_repo_repos: repos
                    .iter()
                    .map(|p| (p.clone(), format!("https://repo.example/{p}")))
                    .collect(),
                ..Default::default()
            },
            None,
        )
    }

    /// A session whose active report's `perform_update` returns `Err`,
    /// exercising the `update` command's failure path end-to-end.
    #[must_use]
    pub(crate) fn session_with_failing_update(rrid: &str, hosts: &[&str]) -> (Session, Buffer) {
        let targets: Vec<Target> = hosts.iter().map(|h| scripted_target(h, "")).collect();
        session_with_fake(
            rrid,
            targets,
            FakeFlags {
                fail_update: true,
                ..Default::default()
            },
            None,
        )
    }

    /// A session whose active report's `perform_update` stops at a cancellation
    /// checkpoint, so the `Err` is `is_cancelled()` — unlike
    /// [`session_with_failing_update`]'s, which is a plain failure.
    #[must_use]
    pub(crate) fn session_with_cancelled_update(rrid: &str, hosts: &[&str]) -> (Session, Buffer) {
        let targets: Vec<Target> = hosts.iter().map(|h| scripted_target(h, "")).collect();
        session_with_fake(
            rrid,
            targets,
            FakeFlags {
                cancel_update: true,
                ..Default::default()
            },
            None,
        )
    }

    /// A session whose active report's `perform_update` excludes `h2` and
    /// completes on `h1`, failing with the exclusion.
    #[must_use]
    pub(crate) fn session_with_partial_update(rrid: &str, hosts: &[&str]) -> (Session, Buffer) {
        let targets: Vec<Target> = hosts.iter().map(|h| scripted_target(h, "")).collect();
        session_with_fake(
            rrid,
            targets,
            FakeFlags {
                partial_update: true,
                ..Default::default()
            },
            None,
        )
    }

    /// A session whose active report's `perform_update` emits both diagnostic
    /// shapes, succeeding or failing per `fail`.
    ///
    /// Opt-in, because a clean transaction emits none: the default fixture must
    /// stay zero-diagnostic so the non-empty-success guard reads `update`'s own
    /// output and not the double's (#525).
    #[must_use]
    pub(crate) fn session_with_update_diagnostics(
        rrid: &str,
        hosts: &[&str],
        fail: bool,
    ) -> (Session, Buffer) {
        let targets: Vec<Target> = hosts.iter().map(|h| scripted_target(h, "")).collect();
        session_with_fake(
            rrid,
            targets,
            FakeFlags {
                fail_update: fail,
                update_diagnostics: true,
                ..Default::default()
            },
            None,
        )
    }

    /// A session whose active report's `perform_update` succeeds but records
    /// two degradations — #534's review case, where the patch stands and the
    /// `--newpackage` prepare and repo cleanup around it did not.
    #[must_use]
    pub(crate) fn session_with_degraded_update(rrid: &str, hosts: &[&str]) -> (Session, Buffer) {
        let targets: Vec<Target> = hosts.iter().map(|h| scripted_target(h, "")).collect();
        session_with_fake(
            rrid,
            targets,
            FakeFlags {
                update_degradations: true,
                ..Default::default()
            },
            None,
        )
    }

    /// One host per `(name, ok)` pair for `lock`/`unlock`: `ok == false` scripts
    /// the exclusive write of `/var/lock/mtui.lock` to a hard
    /// [`HostError::Sftp`] — not a benign collision — reaching the group's
    /// [`LockOutcome::Failed`] path.
    #[must_use]
    pub(crate) fn session_with_lock_outcomes(
        rrid: &str,
        hosts: &[(&str, bool)],
    ) -> (Session, Buffer) {
        let targets: Vec<Target> = hosts
            .iter()
            .map(|&(name, ok)| {
                let mut conn =
                    MockConnection::new(name).with_default(CommandLog::new("", "", "", 0, 0));
                if !ok {
                    conn = conn.with_exclusive_write_error("/var/lock/mtui.lock");
                }
                Target::with_connection(name, TargetState::Enabled, Box::new(conn))
            })
            .collect();
        session_with_targets(rrid, targets)
    }

    /// A `SetRepo`-capable report with one host per `(name, ok)` pair for
    /// `set_repo`, each carrying [`setrepo_product`], whose repository the add
    /// registers: `ok == false` scripts the trailing `zypper -n ref` refresh to
    /// a non-zero exit so `last_repo` records a failure.
    #[must_use]
    pub(crate) fn session_with_setrepo_outcomes(
        rrid: &str,
        hosts: &[(&str, bool)],
    ) -> (Session, Buffer) {
        let product = setrepo_product();
        let targets: Vec<Target> = hosts
            .iter()
            .map(|&(name, ok)| {
                let mut conn =
                    MockConnection::new(name).with_default(CommandLog::new("", "", "", 0, 0));
                if !ok {
                    conn = conn.with_response(
                        "zypper -n ref",
                        CommandLog::new("zypper -n ref", "", "refresh failed", 1, 0),
                    );
                }
                carrying(
                    Target::with_connection(name, TargetState::Enabled, Box::new(conn)),
                    &product,
                )
            })
            .collect();
        session_with_setrepo(rrid, targets, &[product])
    }

    /// A `SetRepo`-capable report with one repo per `repos` product and one
    /// host per `(name, product)` pair carrying only that product, every
    /// command succeeding.
    #[must_use]
    pub(crate) fn session_with_setrepo_products(
        rrid: &str,
        hosts: &[(&str, SystemProduct)],
        repos: &[SystemProduct],
    ) -> (Session, Buffer) {
        let targets: Vec<Target> = hosts
            .iter()
            .map(|&(name, ref product)| {
                let conn =
                    MockConnection::new(name).with_default(CommandLog::new("", "", "", 0, 0));
                carrying(
                    Target::with_connection(name, TargetState::Enabled, Box::new(conn)),
                    product,
                )
            })
            .collect();
        session_with_setrepo(rrid, targets, repos)
    }

    /// A session whose active report's `perform_install`-family flows return
    /// `Err` (naming host `h1`), exercising `perform::drive`'s failure path.
    #[must_use]
    pub(crate) fn session_with_failing_perform(rrid: &str, hosts: &[&str]) -> (Session, Buffer) {
        let targets: Vec<Target> = hosts.iter().map(|h| scripted_target(h, "")).collect();
        session_with_fake(
            rrid,
            targets,
            FakeFlags {
                fail_perform: true,
                ..Default::default()
            },
            None,
        )
    }

    /// A session over `h1` and `h2` whose active report's
    /// `perform_install`-family flows fail on `h2` and complete on `h1`.
    #[must_use]
    pub(crate) fn session_with_partial_perform(rrid: &str) -> (Session, Buffer) {
        let targets: Vec<Target> = ["h1", "h2"]
            .iter()
            .map(|h| scripted_target(h, ""))
            .collect();
        session_with_fake(
            rrid,
            targets,
            FakeFlags {
                partial_perform: true,
                ..Default::default()
            },
            None,
        )
    }

    /// A session whose active report's `perform_install`-family flows stop at a
    /// cancellation checkpoint.
    #[must_use]
    pub(crate) fn session_with_cancelled_perform(rrid: &str, hosts: &[&str]) -> (Session, Buffer) {
        let targets: Vec<Target> = hosts.iter().map(|h| scripted_target(h, "")).collect();
        session_with_fake(
            rrid,
            targets,
            FakeFlags {
                cancel_perform: true,
                ..Default::default()
            },
            None,
        )
    }

    /// A session whose active report's `perform_install` succeeds but records
    /// one degradation, exercising `perform::drive`'s render path for the
    /// non-`update` ops end-to-end.
    #[must_use]
    pub(crate) fn session_with_degraded_install(rrid: &str, hosts: &[&str]) -> (Session, Buffer) {
        let targets: Vec<Target> = hosts.iter().map(|h| scripted_target(h, "")).collect();
        session_with_fake(
            rrid,
            targets,
            FakeFlags {
                install_degradation: true,
                ..Default::default()
            },
            None,
        )
    }

    /// A standalone loaded report with the named hosts (each mock echoing
    /// `stdout`), boxed for [`TemplateRegistry::add`](crate::TemplateRegistry);
    /// tests needing more than one loaded template `add` extra reports.
    #[must_use]
    pub(crate) fn fake_report(
        rrid: &str,
        hosts: &[&str],
        stdout: &str,
    ) -> Box<dyn TestReport + Send + Sync> {
        let mut base = TestReportBase::new(Config::default());
        let targets: Vec<Target> = hosts.iter().map(|h| scripted_target(h, stdout)).collect();
        base.targets = HostsGroup::new(targets, false);
        base.rrid = rrid.parse().ok();
        Box::new(FakeReport {
            base,
            rrid: rrid.to_owned(),
            fail_update: false,
            cancel_update: false,
            partial_update: false,
            update_diagnostics: false,
            update_degradations: false,
            fail_perform: false,
            partial_perform: false,
            cancel_perform: false,
            install_degradation: false,
            set_repo_enabled: false,
            set_repo_repos: std::collections::BTreeMap::new(),
        })
    }

    /// Boxes a caller-built [`TestReportBase`] into the shared [`FakeReport`]
    /// double — the escape hatch behind [`fake_report`] for pre-wiring the host
    /// group, e.g. a target whose mock `close` fails or wedges.
    #[must_use]
    pub(crate) fn fake_report_from_base(base: TestReportBase) -> Box<dyn TestReport + Send + Sync> {
        let rrid = base
            .rrid
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default();
        Box::new(FakeReport {
            base,
            rrid,
            fail_update: false,
            cancel_update: false,
            partial_update: false,
            update_diagnostics: false,
            update_degradations: false,
            fail_perform: false,
            partial_perform: false,
            cancel_perform: false,
            install_degradation: false,
            set_repo_enabled: false,
            set_repo_repos: std::collections::BTreeMap::new(),
        })
    }

    /// A session whose single host scripts `command` to a log that echoes the
    /// command back (as a real host does), so `lastin()` reflects what ran.
    #[must_use]
    pub(crate) fn session_scripting(
        rrid: &str,
        host: &str,
        command: &str,
        stdout: &str,
    ) -> (Session, Buffer) {
        session_scripting_multi(rrid, host, &[(command, stdout)])
    }

    /// [`session_scripting`] with several `(command, stdout)` pairs, so each log
    /// entry is attributable to its command.
    #[must_use]
    pub(crate) fn session_scripting_multi(
        rrid: &str,
        host: &str,
        cmds: &[(&str, &str)],
    ) -> (Session, Buffer) {
        session_scripting_hosts(rrid, &[host], cmds)
    }

    /// [`session_scripting_multi`] across several hosts, each scripting the same
    /// `cmds`, so a caller can drive them to differing log lengths.
    #[must_use]
    pub(crate) fn session_scripting_hosts(
        rrid: &str,
        hosts: &[&str],
        cmds: &[(&str, &str)],
    ) -> (Session, Buffer) {
        let targets = hosts
            .iter()
            .map(|host| {
                let conn = cmds
                    .iter()
                    .fold(MockConnection::new(*host), |c, (cmd, out)| {
                        c.with_response(*cmd, CommandLog::new(*cmd, *out, "", 0, 0))
                    });
                Target::with_connection(*host, TargetState::Enabled, Box::new(conn))
            })
            .collect();
        session_with_targets(rrid, targets)
    }

    /// An empty (no templates loaded) session with a captured display.
    #[must_use]
    pub(crate) fn empty_session() -> (Session, Buffer) {
        let buf = Buffer(Arc::new(Mutex::new(Vec::new())));
        let display = CommandPromptDisplay::with_sink(Box::new(buf.clone()), ColorMode::Never);
        (
            Session::with_display(Config::default(), false, display),
            buf,
        )
    }

    /// A Gitea report over [`slfo_minimal`](mtui_types::fixtures::slfo_minimal),
    /// which has nothing to install, and the recording mock of each host.
    #[must_use]
    pub(crate) fn no_targets_session(hosts: &[&str]) -> (Session, Buffer, Vec<MockConnection>) {
        no_targets_session_with(hosts, |_| {})
    }

    /// [`no_targets_session`] over a document changed by `edit` first.
    #[must_use]
    pub(crate) fn no_targets_session_with(
        hosts: &[&str],
        edit: impl FnOnce(&mut mtui_types::report_document::NoTargets),
    ) -> (Session, Buffer, Vec<MockConnection>) {
        let (mut session, buf) = empty_session();
        let mut doc: mtui_types::report_document::ReportDocument =
            mtui_types::fixtures::slfo_minimal()
                .parse()
                .expect("the fixture parses");
        edit(doc.install.no_targets.as_mut().expect("a minimal document"));
        let conns: Vec<MockConnection> = hosts
            .iter()
            .map(|h| MockConnection::new(*h).with_default(CommandLog::new("", "ok", "", 0, 0)))
            .collect();
        let targets = hosts
            .iter()
            .zip(&conns)
            .map(|(h, c)| Target::with_connection(*h, TargetState::Enabled, Box::new(c.clone())))
            .collect();
        let mut report = mtui_testreport::SlReport::new(Config::default());
        mtui_testreport::apply_document(report.base_mut(), &doc);
        report.base_mut().document = Some(doc);
        report.base_mut().targets = HostsGroup::new(targets, false);
        let rrid = report.id();
        session.templates.add(Box::new(report));
        session.hold_assumed = true;
        assert!(session.activate(&rrid).is_active());
        (session, buf, conns)
    }

    /// A session with hosts on the active report but **no template loaded** (it
    /// stays the `NullReport`, so `metadata().is_loaded()` is `false`) — the
    /// state a real REPL reaches before any checkout.
    #[must_use]
    pub(crate) fn session_host_no_template(hosts: &[&str], stdout: &str) -> (Session, Buffer) {
        let (mut session, buf) = empty_session();
        let targets: Vec<Target> = hosts.iter().map(|h| scripted_target(h, stdout)).collect();
        session.metadata_mut().base_mut().targets = HostsGroup::new(targets, false);
        (session, buf)
    }

    /// Parses `argv` into `ArgMatches` for `command`, mirroring the engine's
    /// per-command parser (base template flags + the command's own args).
    #[must_use]
    pub(crate) fn matches(command: &dyn crate::Command, argv: &[&str]) -> clap::ArgMatches {
        let base = clap::Command::new(command.name()).no_binary_name(true);
        command
            .configure(base)
            .try_get_matches_from(argv)
            .expect("argv should parse")
    }
}

/// Standing MCP-contract guard: every non-denied command reaching a successful
/// (`Ok(())`) dispatch must write **something** to the session display, since
/// the MCP tool result text is exactly that — an empty success block makes the
/// tool return an empty confirmation and the client hallucinate a result.
///
/// It belongs in `mtui-mcp`, but the only machinery driving the state-mutating
/// fan-out commands to a *real* success with per-host output is the
/// `#[cfg(test)] pub(crate)` [`testkit`] above, unreachable from another crate.
/// So it runs here over the same [`register_all`](crate::register_all) registry
/// minus the same [`MCP_DENYLIST`](crate::MCP_DENYLIST), dispatching through the
/// real engine ([`dispatch_command`](crate::dispatch_command)) rather than
/// `Command::call` so the fan-out path an MCP call takes is exercised.
#[cfg(test)]
mod mcp_nonempty_success_guard {
    use super::testkit::{
        Buffer, empty_session, matches, session_with_download_outcomes, session_with_hosts,
        session_with_setrepo_outcomes, session_with_upload_outcomes,
    };
    use crate::session::Session;
    use crate::{MCP_DENYLIST, dispatch_command, register_all};
    use wiremock::MockServer;

    const RRID: &str = "SUSE:Maintenance:1:1";

    /// Commands excluded from the non-empty-success guard, each with a `// why:`
    /// justification. Keep it as small as honestly possible: an entry is a
    /// command whose *success* path needs an external system or fixture
    /// plumbing beyond the testkit, and asserts its own success line in its
    /// per-command unit tests.
    const ALLOW_EMPTY_SUCCESS: &[&str] = &[
        // why: success needs a teregen document round trip, which their own
        // tests mock per case.
        "checkout",
        "commit",
        // why: success needs a teregen artifact upload; its own tests mock it.
        "report_artifact_put",
        // why: the QAM review workflow needs a live OBS/IBS or Gitea call.
        "approve",
        "assign",
        "unassign",
        "reject",
        "comment",
        // why: query openQA/QEM; success needs a wiremock HTTP backend their own
        // tests stand up per case.
        "checkers",
        "updates",
        "openqa_overview",
        "openqa_jobs",
        "openqa_summary",
        "reload_openqa",
        "regenerate",
        // why: reads Gitea, OBS and TeReGen; its own tests mock each per case.
        "review_state",
        // why: rebuilds the QEM incident + openQA "auto" result on every mode
        // change, so success needs both backends.
        "set_workflow",
        // why: posts to the Slack Web API (`auth.test` + `chat.postMessage`).
        "request_review",
        // why: connects a brand-new host over SSH to a reachable refhost (its
        // tests only exercise the connect-failure path).
        "add_host",
        // why: authors openQA-sourced per-host results onto the report document,
        // so success needs a loaded document + openQA/QEM backend.
        "export",
        // why: resolves the refhosts store; needs a refhosts YAML fixture.
        "list_refhosts",
        // why: renders a source.diff / spec diff from a checkout fixture.
        "show_diff",
        "analyze_diff",
        // why: succeeds only when every probe is answered healthily, which its
        // own tests script per probe command.
        "check_hosts",
    ];

    /// Build the loaded session + argv that drives `name` to a successful
    /// dispatch with output, for every command the guard *enforces*. Returns
    /// `None` for a name not enforced here (it must then be on the allow-list).
    ///
    /// `teregen` is the base URL of a mocked teregen serving the load fixture's
    /// document.
    fn fixture(name: &str, teregen: &str) -> Option<(Session, Buffer, Vec<String>)> {
        let hosts = || session_with_hosts(RRID, &["h1"], "ok");
        let argv = |a: &[&str]| a.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();

        let (session, buf, args): (Session, Buffer, Vec<String>) = match name {
            // Core workflow fan-outs.
            "run" => {
                let (s, b) = hosts();
                (s, b, argv(&["true"]))
            }
            "update" => {
                // #396 pre-flight: a report naming no package versions is refused.
                let (mut s, b) = hosts();
                super::testkit::seed_package(&mut s);
                (s, b, argv(&["--noprepare"]))
            }
            "install" => {
                let (s, b) = hosts();
                (s, b, argv(&["pkg"]))
            }
            "uninstall" => {
                let (s, b) = hosts();
                (s, b, argv(&["pkg"]))
            }
            "prepare" => {
                // Seeded for the same #396 pre-flight as `update` above.
                let (mut s, b) = hosts();
                super::testkit::seed_package(&mut s);
                (s, b, argv(&["-u"]))
            }
            "downgrade" => {
                let (mut s, b) = hosts();
                super::testkit::seed_package(&mut s);
                (s, b, argv(&[]))
            }
            "reboot" => {
                // Needs a boot-id that changes across the pre/post read.
                let (s, b) = super::testkit::session_with_reboot_outcomes(RRID, &[("h1", true)]);
                (s, b, argv(&[]))
            }
            "set_repo" => {
                let (s, b) = session_with_setrepo_outcomes(RRID, &[("h1", true)]);
                (s, b, argv(&["-A"]))
            }
            "show_update_repos" => {
                let (s, b) = hosts();
                (s, b, argv(&[]))
            }
            "list_update_commands" => {
                let (s, b) = hosts();
                (s, b, argv(&[]))
            }
            "report_check" => {
                let (mut s, b) = hosts();
                // A copy owing an error fails the command; this one owes none.
                let doc = super::testkit::teregen::decided_document_json(
                    RRID,
                    "maintenance",
                    Some(mtui_types::report_document::Verdict::Passed),
                    Some("ok"),
                );
                let base = s.metadata_mut().base_mut();
                base.workflow = mtui_types::Workflow::Auto;
                base.document = Some(doc.parse().expect("fixture parses"));
                (s, b, argv(&[]))
            }
            // Host & session management.
            "remove_host" => {
                let (s, b) = session_with_hosts(RRID, &["h1", "h2"], "ok");
                (s, b, argv(&["-t", "h1"]))
            }
            "set_host_state" => {
                let (s, b) = hosts();
                (s, b, argv(&["disabled", "-t", "h1"]))
            }
            "lock" => {
                let (s, b) = hosts();
                (s, b, argv(&[]))
            }
            "unlock" => {
                let (s, b) = hosts();
                (s, b, argv(&[]))
            }
            "list_hosts" => {
                let (s, b) = hosts();
                (s, b, argv(&[]))
            }
            "list_timeout" => {
                let (s, b) = hosts();
                (s, b, argv(&[]))
            }
            "list_products" => {
                let (s, b) = hosts();
                (s, b, argv(&["-t", "h1"]))
            }
            "reload_products" => {
                let (s, b) = hosts();
                (s, b, argv(&["-t", "h1"]))
            }
            "whoami" => {
                let (s, b) = empty_session();
                (s, b, argv(&[]))
            }
            "config" => {
                let (s, b) = empty_session();
                // Headless (`is_repl = false`): the bulk dump and operator-local
                // values are refused (#410), so drive a kept tunable instead.
                (s, b, argv(&["show", "max_parallel"]))
            }
            "unload" => {
                let (s, b) = hosts();
                (s, b, argv(&[RRID]))
            }
            "list_templates" => {
                let (s, b) = hosts();
                (s, b, argv(&[]))
            }
            // Testreport metadata & host-info.
            "list_metadata" => {
                let (mut s, b) = hosts();
                // Offline: the embargo read gets the mock's 404, not the real dashboard.
                s.config.qem_dashboard_api = format!("{teregen}/api");
                (s, b, argv(&[]))
            }
            "list_bugs" => {
                let (s, b) = hosts();
                (s, b, argv(&[]))
            }
            "coverage" => {
                // An unreadable inventory still answers: every slot owed.
                let (mut s, b) = hosts();
                s.metadata_mut().base_mut().document = Some(
                    mtui_types::fixtures::MAINTENANCE_OBS
                        .parse()
                        .expect("fixture parses"),
                );
                s.config.refhosts_resolvers = "path".to_owned();
                s.config.refhosts_path = tempfile::tempdir()
                    .expect("tempdir")
                    .path()
                    .join("absent-refhosts.yml");
                (s, b, argv(&[]))
            }
            "list_packages" => {
                let (s, b) = session_with_hosts(RRID, &["h1"], "bash 5.1-1\n");
                (s, b, argv(&["-p", "bash", "-t", "h1"]))
            }
            "list_versions" => {
                let (s, b) = session_with_hosts(RRID, &["h1"], "bash 5.1-1\n");
                (s, b, argv(&["-p", "bash", "-t", "h1"]))
            }
            "list_history" => {
                let (s, b) = hosts();
                (s, b, argv(&["-t", "h1"]))
            }
            "package_diff" => {
                let (s, b) = hosts();
                (s, b, argv(&["-t", "h1"]))
            }
            "list_locks" => {
                let (s, b) = hosts();
                (s, b, argv(&["-t", "h1"]))
            }
            "list_sessions" => {
                let (s, b) = session_with_hosts(RRID, &["h1"], "10.0.0.1\n");
                (s, b, argv(&["-t", "h1"]))
            }
            "show_log" => {
                let (s, b) = hosts();
                (s, b, argv(&["-t", "h1"]))
            }
            "set_timeout" => {
                let (s, b) = hosts();
                (s, b, argv(&["300", "-t", "h1"]))
            }
            "set_log_level" => {
                let (mut s, b) = empty_session();
                s.set_log_level_sink(Box::new(|_| {}));
                (s, b, argv(&["warning"]))
            }
            "put" => {
                let dir = tempfile::tempdir().expect("tempdir");
                let file = dir.path().join("payload.txt");
                std::fs::write(&file, b"payload").expect("write payload");
                // Leak the guard: the read is synchronous within dispatch.
                std::mem::forget(dir);
                let (s, b) = session_with_upload_outcomes(RRID, &[("h1", true)]);
                (s, b, argv(&[file.to_str().expect("utf8 path")]))
            }
            "get" => {
                let dir = tempfile::tempdir().expect("tempdir");
                let (s, b) = session_with_download_outcomes(RRID, &[("h1", true)], dir.path());
                std::mem::forget(dir);
                (s, b, argv(&["/remote/file.log"]))
            }
            "load_template" => {
                // A kernel (`-k`) load registers + activates without connecting.
                let (mut s, b) = empty_session();
                let dir = tempfile::tempdir().expect("tempdir");
                let krrid = "SUSE:Maintenance:24993:275518";
                s.config.template_dir = dir.path().to_path_buf();
                s.config.teregen_api_v2 = teregen.to_owned();
                // Leak the guard: the load is synchronous within dispatch.
                std::mem::forget(dir);
                (s, b, argv(&["-k", krrid]))
            }
            _ => return None,
        };
        Some((session, buf, args))
    }

    /// Every non-denied command has either an enforced success fixture or an
    /// allow-list entry — never both, never neither, so a newly registered
    /// command cannot slip through unguarded.
    #[test]
    fn every_non_denied_command_is_enforced_or_allow_listed() {
        let registry = register_all();
        let mut names: Vec<&str> = registry.names().collect();
        names.sort_unstable();
        for name in names {
            if MCP_DENYLIST.contains(&name) {
                continue;
            }
            let enforced = fixture(name, "").is_some();
            let allowed = ALLOW_EMPTY_SUCCESS.contains(&name);
            assert!(
                enforced ^ allowed,
                "command {name:?} must be either enforced (has a success fixture) \
                 or on ALLOW_EMPTY_SUCCESS, exactly one — enforced={enforced}, \
                 allow_listed={allowed}",
            );
        }
        // The allow-list must not name a denied or unregistered command (drift).
        for allowed in ALLOW_EMPTY_SUCCESS {
            assert!(
                registry.contains(allowed) && !MCP_DENYLIST.contains(allowed),
                "ALLOW_EMPTY_SUCCESS entry {allowed:?} is denied or not registered",
            );
        }
    }

    /// The core invariant: every enforced command reaches `Ok(())` **and**
    /// leaves a non-empty display buffer.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn enforced_commands_write_something_on_success() {
        let _oscrc = super::testkit::NoOscrc::set();
        let registry = register_all();
        let teregen = MockServer::start().await;
        let krrid = "SUSE:Maintenance:24993:275518";
        super::testkit::teregen::mount_document(
            &teregen,
            krrid,
            &super::testkit::teregen::document_json(krrid, "maintenance"),
        )
        .await;
        super::testkit::teregen::mount_schema(&teregen).await;
        let mut names: Vec<&str> = registry.names().collect();
        names.sort_unstable();
        for name in names {
            if MCP_DENYLIST.contains(&name) || ALLOW_EMPTY_SUCCESS.contains(&name) {
                continue;
            }
            let Some((mut session, buf, argv)) = fixture(name, &teregen.uri()) else {
                panic!("enforced command {name:?} has no success fixture");
            };
            let command = registry.get(name).expect("registered");
            dispatch_command(command.as_ref(), &mut session, &argv)
                .await
                .unwrap_or_else(|e| panic!("{name} should dispatch successfully: {e}"));
            let out = buf.contents();
            assert!(
                !out.trim().is_empty(),
                "successful command {name:?} wrote nothing to the display; an MCP \
                 tool would return an empty success block. Print a confirmation, \
                 or (if it legitimately produces no output) add it to \
                 ALLOW_EMPTY_SUCCESS with a `// why:` note.",
            );
        }
    }

    /// The assertion above is not a tautology: a stub returning `Ok(())`
    /// silently does leave the buffer empty, so the guard would fire on it.
    #[tokio::test]
    async fn guard_would_catch_a_silent_success() {
        use crate::command::Scope;
        use crate::{Command, CommandResult};
        use async_trait::async_trait;
        use clap::ArgMatches;

        struct Silent;
        #[async_trait]
        impl Command for Silent {
            fn name(&self) -> &'static str {
                "silent_probe"
            }
            fn scope(&self) -> Scope {
                Scope::Single
            }
            async fn call(&self, _s: &mut Session, _a: &ArgMatches) -> CommandResult {
                Ok(())
            }
        }

        let (mut session, buf) = empty_session();
        let args = matches(&Silent, &[]);
        Silent.call(&mut session, &args).await.unwrap();
        assert!(
            buf.contents().trim().is_empty(),
            "the silent stub must leave the buffer empty, so the guard's \
             non-empty assertion is a real check",
        );
    }
}

/// Registry-wide consistency check for
/// [`Command::repoints_active`](crate::Command::repoints_active): [`Command::run`](crate::Command::run)
/// only honours the opt-out on the single-template path, so a command that
/// sets the flag with a non-[`Scope::Single`] scope would silently keep
/// restoring the pointer under fan-out while the flag claimed otherwise.
#[cfg(test)]
mod repoints_active_scope_guard {
    use crate::command::Scope;
    use crate::register_all;

    #[test]
    fn every_repoints_active_command_is_single_scope() {
        let registry = register_all();
        for name in registry.names() {
            let command = registry.get(name).expect("registered");
            if command.repoints_active() {
                assert_eq!(
                    command.scope(),
                    Scope::Single,
                    "{name:?} sets repoints_active() but is not Scope::Single — \
                     run only honours the opt-out on the single-template path",
                );
            }
        }
    }
}

/// Every command that reads or writes the report document refuses, with the
/// one shared error, when none is loaded — before any I/O.
#[cfg(test)]
mod document_required_guard {
    use super::testkit::{matches, session_with_hosts};
    use crate::error::CommandError;
    use crate::register_all;
    use mtui_types::Workflow;

    #[tokio::test]
    async fn commands_refuse_without_a_document() {
        let registry = register_all();
        let table: &[(&str, &[&str])] = &[
            ("commit", &[]),
            ("checkout", &[]),
            ("export", &[]),
            ("openqa_overview", &["--export"]),
            ("approve", &["--reviewer", "x"]),
            ("report_check", &[]),
            ("report_check", &["--source", "server"]),
        ];
        for (name, argv) in table {
            let command = registry.get(name).expect("registered");
            let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
            let wd = tempfile::tempdir().unwrap();
            let base = session.metadata_mut().base_mut();
            base.workflow = Workflow::Auto;
            base.path = Some(wd.path().join("log"));
            assert!(base.document.is_none());
            session.config.template_dir = wd.path().to_path_buf();

            let args = matches(command.as_ref(), argv);
            let err = command.call(&mut session, &args).await.unwrap_err();

            assert!(matches!(err, CommandError::NoDocument), "{name}: {err:?}");
            assert!(buf.contents().is_empty(), "{name}: {}", buf.contents());
            assert_eq!(std::fs::read_dir(wd.path()).unwrap().count(), 0, "{name}");
        }
    }
}

/// Registry-wide guard pinning exactly which commands are
/// [`Scope::Explicit`] and which are (deliberately) left [`Scope::Fanout`]
/// (#575), as golden lists: a newly registered or reclassified command
/// landing on either scope must update this list by hand, rather than
/// silently defaulting into (or keeping) implicit fan-out unreviewed.
#[cfg(test)]
mod explicit_and_fanout_scope_guard {
    use crate::command::Scope;
    use crate::register_all;

    /// Host-mutating and remote-write commands (#575): never implicitly fan
    /// out; `--all-templates` is opt-in.
    const EXPLICIT: &[&str] = &[
        "update",
        "prepare",
        "downgrade",
        "install",
        "uninstall",
        "set_repo",
        "run",
        "reboot",
        "lock",
        "unlock",
        "add_host",
        "remove_host",
        "put",
        "get",
        "approve",
        "reject",
        "assign",
        "unassign",
        "request_review",
        "commit",
        "report_artifact_put",
    ];

    /// Left `Fanout` deliberately: per-template output is the point, none
    /// mutates shared remote state, and their per-host reach is a read a
    /// caller can repeat safely.
    const FANOUT: &[&str] = &[
        "check_hosts",
        "comment",
        "checkers",
        "checkout",
        "coverage",
        "export",
        "list_bugs",
        "list_history",
        "list_hosts",
        "list_locks",
        "list_metadata",
        "list_packages",
        "list_sessions",
        "list_timeout",
        "list_update_commands",
        "list_versions",
        "package_diff",
        "openqa_jobs",
        "openqa_overview",
        "openqa_summary",
        "reload_openqa",
        "show_diff",
        "analyze_diff",
        "show_log",
        "show_update_repos",
        "set_workflow",
        "report_check",
    ];

    #[test]
    fn every_golden_command_carries_its_pinned_scope() {
        let registry = register_all();
        for name in EXPLICIT {
            let command = registry
                .get(name)
                .unwrap_or_else(|| panic!("{name:?} not registered"));
            assert_eq!(
                command.scope(),
                Scope::Explicit,
                "{name:?} must be Scope::Explicit"
            );
        }
        for name in FANOUT {
            let command = registry
                .get(name)
                .unwrap_or_else(|| panic!("{name:?} not registered"));
            assert_eq!(
                command.scope(),
                Scope::Fanout,
                "{name:?} must stay Scope::Fanout"
            );
        }
    }

    #[test]
    fn no_unlisted_command_is_explicit_or_fanout() {
        let registry = register_all();
        for name in registry.names() {
            let command = registry.get(name).expect("registered");
            match command.scope() {
                Scope::Explicit => assert!(
                    EXPLICIT.contains(&name),
                    "{name:?} is Scope::Explicit but missing from the golden list — a newly \
                     reclassified command must be added here deliberately"
                ),
                Scope::Fanout => assert!(
                    FANOUT.contains(&name),
                    "{name:?} is Scope::Fanout but missing from the golden list — a newly \
                     registered command must not silently default into implicit fan-out"
                ),
                Scope::Active | Scope::Single => {}
            }
        }
    }
}

/// Registry-wide guard that every parser declares exactly the template flags
/// its scope earns (#597) — a `Scope::Single` command can never regain the
/// inert `--all-templates` — and that opting out of the resolved report
/// (`reads_resolved_report` false, pinned by name in `registry::tests`) comes
/// with `Scope::Single`, the only scope where that opt-out means anything.
#[cfg(test)]
mod session_level_scope_guard {
    use crate::command::Scope;
    use crate::engine::command_parser;
    use crate::{Command, addresses_template, register_all};

    fn has_arg(command: &dyn Command, id: &str) -> bool {
        command_parser(command)
            .get_arguments()
            .any(|a| a.get_id().as_str() == id)
    }

    #[test]
    fn report_independent_commands_are_single_scope() {
        let registry = register_all();
        for name in registry.names() {
            let command = registry.get(name).expect("registered");
            if !command.reads_resolved_report() {
                assert_eq!(
                    command.scope(),
                    Scope::Single,
                    "{name:?} ignores the resolved report but is not Scope::Single",
                );
            }
        }
    }

    /// The refusal text offers `all_templates` by this rule and the pins, never
    /// by `ArgMatches`, which accepts an undeclared id in a release build.
    #[test]
    fn takes_all_templates_agrees_with_every_parser() {
        let registry = register_all();
        for name in registry.names() {
            let command = registry.get(name).expect("registered");
            assert_eq!(
                crate::command::takes_all_templates(command.as_ref()),
                has_arg(command.as_ref(), "all_templates"),
                "{name}"
            );
        }
    }

    /// Each flag that parses alone with a dummy value takes `--all-templates` or is a declared pin.
    /// Kills a refusal hand-rolled in `invocation_scope`, and pins which of them are pins.
    /// A pin refuses `--all-templates=false` only where it refuses every selector.
    #[test]
    fn all_templates_is_refused_only_where_a_pin_declares_it() {
        use crate::command::{OneTemplate, accepts_all_templates, resolved_scope};
        let registry = register_all();
        let mut pinned = Vec::new();
        let mut refuses_false = Vec::new();
        for name in registry.names() {
            let command = registry.get(name).expect("registered");
            if !crate::command::takes_all_templates(command.as_ref()) {
                continue;
            }
            let parser = command_parser(command.as_ref());
            let required = parser
                .get_positionals()
                .filter(|a| a.is_required_set())
                .count();
            let own = parser.get_arguments().filter(|a| {
                !a.is_positional() && !["template", "all_templates"].contains(&a.get_id().as_str())
            });
            for arg in own.map(Some).chain([None]) {
                let mut argv = vec!["--all-templates".to_owned()];
                if let Some(long) = arg.and_then(clap::Arg::get_long) {
                    argv.push(format!("--{long}"));
                    if arg.is_some_and(|a| a.get_action().takes_values()) {
                        argv.push("x".to_owned());
                    }
                }
                argv.extend(std::iter::repeat_n("x".to_owned(), required));
                let Ok(all) = parser.clone().try_get_matches_from(&argv) else {
                    continue;
                };
                let alone = parser
                    .clone()
                    .try_get_matches_from(&argv[1..])
                    .expect("parses without --all-templates");
                let offered = accepts_all_templates(command.as_ref(), &alone);
                assert_eq!(
                    resolved_scope(command.as_ref(), &all, false).is_ok(),
                    offered,
                    "{name} {argv:?}"
                );
                if let Some(pin) = command.one_template(&alone) {
                    argv[0] = "--all-templates=false".to_owned();
                    let off = parser
                        .clone()
                        .try_get_matches_from(&argv)
                        .expect("parses with --all-templates=false");
                    let own = matches!(pin, OneTemplate::Own(_));
                    assert_eq!(
                        resolved_scope(command.as_ref(), &off, false).ok(),
                        (!own).then_some(Scope::Explicit),
                        "{name} {argv:?}"
                    );
                    if own {
                        refuses_false.push((name, arg.map(|a| a.get_id().as_str().to_owned())));
                    }
                }
                if !offered {
                    pinned.push((name, arg.map(|a| a.get_id().as_str().to_owned())));
                }
            }
        }
        assert_eq!(refuses_false, [("checkers", Some("rrid".to_owned()))]);
        pinned.retain(|(name, arg)| *name != "report_artifact_put" || arg.is_none());
        pinned.sort();
        let expected = [
            ("approve", Some("if_revision")),
            ("check_hosts", Some("json")),
            ("checkers", Some("rrid")),
            ("commit", Some("if_revision")),
            ("export", Some("if_revision")),
            ("list_metadata", Some("json")),
            ("report_artifact_put", None),
            ("report_check", Some("json")),
            ("request_review", Some("if_revision")),
            ("show_log", Some("timing")),
        ]
        .map(|(name, arg)| (name, arg.map(str::to_owned)));
        assert_eq!(pinned, expected);
    }

    #[test]
    fn every_parser_declares_the_flags_its_scope_earns() {
        let registry = register_all();
        for name in registry.names() {
            let command = registry.get(name).expect("registered");
            assert_eq!(
                has_arg(command.as_ref(), "template"),
                addresses_template(command.as_ref()),
                "{name:?}: -T/--template must follow addresses_template()",
            );
            assert_eq!(
                has_arg(command.as_ref(), "all_templates"),
                command.scope() != Scope::Single,
                "{name:?}: --all-templates is inert on Scope::Single",
            );
        }
    }
}

/// Registry-wide guard that every command's full parser — base template flags
/// plus its own [`Command::configure`](crate::Command::configure) surface —
/// builds without a clap arg-id/short/long collision. `testkit::matches`
/// deliberately builds a bare `clap::Command` and is not a substitute: only
/// [`crate::engine::command_parser`] assembles the same parser dispatch uses.
#[cfg(test)]
mod parser_construction_guard {
    use crate::engine::command_parser;
    use crate::register_all;

    #[test]
    fn every_command_parser_builds_without_collision() {
        let registry = register_all();
        for name in registry.names() {
            let command = registry.get(name).expect("registered");
            command_parser(command.as_ref()).debug_assert();
        }
    }
}

/// Driver-level tests for the cancellation seam (`Session::cancel` +
/// [`Command::run`](crate::Command::run) checkpoints), here rather than in
/// `command.rs` because the [`testkit`] multi-template builders are
/// `#[cfg(test)] pub(crate)` in this module.
#[cfg(test)]
mod cancellation_seam {
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use clap::ArgMatches;

    use super::testkit::{fake_report, matches, session_with_hosts};
    use crate::command::{Command, Scope};
    use crate::error::{CommandError, CommandResult};
    use crate::session::Session;

    const RRID_A: &str = "SUSE:Maintenance:1:1";
    const RRID_B: &str = "SUSE:Maintenance:2:2";
    const RRID_C: &str = "SUSE:Maintenance:3:3";
    const RRID_D: &str = "SUSE:Maintenance:4:4";

    /// A fan-out probe that records each template it runs on and cancels the
    /// session's token from inside its first `call`.
    struct CancelAfterFirst {
        ran: Arc<Mutex<Vec<String>>>,
    }

    /// A probe that runs one host command, so the driver's origin mark (or
    /// its absence) is observable in the log.
    struct MarkProbe {
        name: &'static str,
        exempt: bool,
    }

    #[async_trait]
    impl Command for MarkProbe {
        fn name(&self) -> &'static str {
            self.name
        }
        fn scope(&self) -> Scope {
            if self.exempt {
                Scope::Single
            } else {
                Scope::Active
            }
        }
        fn reads_resolved_report(&self) -> bool {
            !self.exempt
        }
        async fn call(&self, session: &mut Session, _args: &ArgMatches) -> CommandResult {
            session.targets_mut().run("true").await;
            Ok(())
        }
    }

    /// A fan-out probe recording each template's hosts' first-entry origin.
    struct FanoutMarkProbe {
        seen: Arc<Mutex<Vec<TemplateOrigins>>>,
    }

    /// One template's hosts with the origin of each host's first log entry.
    type TemplateOrigins = (String, Vec<(String, Option<&'static str>)>);

    #[async_trait]
    impl Command for FanoutMarkProbe {
        fn name(&self) -> &'static str {
            "fanout_mark_probe"
        }
        fn scope(&self) -> Scope {
            Scope::Fanout
        }
        async fn call(&self, session: &mut Session, _args: &ArgMatches) -> CommandResult {
            session.targets_mut().run("true").await;
            let rrid = session.templates.active_rrid().unwrap_or("").to_owned();
            let origins = session
                .targets()
                .names()
                .into_iter()
                .map(|h| {
                    let origin = session.targets().get(&h).and_then(|t| t.out().origin_of(0));
                    (h, origin)
                })
                .collect();
            self.seen
                .lock()
                .expect("probe log poisoned")
                .push((rrid, origins));
            Ok(())
        }
    }

    /// The driver marks the claimed template's hosts before `call`; an
    /// exempt command leaves no mark.
    /// Mutations caught: the mark placed after `call`, or marking exempt commands.
    #[tokio::test]
    async fn driver_marks_the_claimed_templates_hosts() {
        let (mut session, _buf) = session_with_hosts(RRID_A, &["h1"], "ok");
        let cmd = MarkProbe {
            name: "mark_probe",
            exempt: false,
        };
        cmd.run(&mut session, &matches(&cmd, &[])).await.unwrap();
        assert_eq!(
            session
                .targets()
                .get("h1")
                .expect("h1 connected")
                .out()
                .origin_of(0),
            Some("mark_probe")
        );

        let (mut session, _buf) = session_with_hosts(RRID_A, &["h1"], "ok");
        let cmd = MarkProbe {
            name: "mark_probe",
            exempt: true,
        };
        cmd.run(&mut session, &matches(&cmd, &[])).await.unwrap();
        assert_eq!(
            session
                .targets()
                .get("h1")
                .expect("h1 connected")
                .out()
                .origin_of(0),
            None
        );
    }

    /// The fan-out path marks every template it dispatches.
    /// Mutation caught: the fan-out path not marked.
    #[tokio::test]
    async fn fanout_marks_each_template() {
        let (mut session, _buf) = session_with_hosts(RRID_A, &["h1"], "ok");
        session.templates.add(fake_report(RRID_B, &["h2"], "ok"));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let cmd = FanoutMarkProbe {
            seen: Arc::clone(&seen),
        };
        cmd.run(&mut session, &matches(&cmd, &[])).await.unwrap();
        let mut seen = seen.lock().expect("probe log poisoned").clone();
        seen.sort();
        assert_eq!(
            seen,
            [
                (
                    RRID_A.to_owned(),
                    vec![("h1".to_owned(), Some("fanout_mark_probe"))],
                ),
                (
                    RRID_B.to_owned(),
                    vec![("h2".to_owned(), Some("fanout_mark_probe"))],
                ),
            ]
        );
    }
    #[async_trait]
    impl Command for CancelAfterFirst {
        fn name(&self) -> &'static str {
            "cancel_probe"
        }
        fn scope(&self) -> Scope {
            Scope::Fanout
        }
        async fn call(&self, session: &mut Session, _args: &ArgMatches) -> CommandResult {
            self.ran
                .lock()
                .expect("probe log poisoned")
                .push(session.templates.active_rrid().unwrap_or("").to_owned());
            // A job_cancel mid-call: the driver stops at the next boundary.
            session.cancel_token().cancel();
            Ok(())
        }
    }

    /// A fan-out probe returning a scripted per-template verdict, pinning the
    /// driver's classification of a body-level cancel independently of the
    /// session token.
    struct ScriptedBody {
        ran: Arc<Mutex<Vec<String>>>,
        /// Template whose body fails with a *real* error.
        fail_on: Option<&'static str>,
        /// Template whose body stops at its own cancellation checkpoint (what
        /// `perform.rs::map_flow_error` produces).
        cancel_on: &'static str,
        /// Template whose body also fires the session token (the `job_cancel`
        /// coincidence): `None` pins that a `cancel_on` verdict needs no token;
        /// set on a `fail_on` run it produces the *other* stop shape, the
        /// loop-top checkpoint breaking the fan-out with a failure banked.
        fire_token_on: Option<&'static str>,
    }

    #[async_trait]
    impl Command for ScriptedBody {
        fn name(&self) -> &'static str {
            "scripted_probe"
        }
        fn scope(&self) -> Scope {
            Scope::Fanout
        }
        async fn call(&self, session: &mut Session, _args: &ArgMatches) -> CommandResult {
            let rrid = session.templates.active_rrid().unwrap_or("").to_owned();
            self.ran
                .lock()
                .expect("probe log poisoned")
                .push(rrid.clone());
            // Fired first so it composes with the failing body: a token cancel
            // banked alongside a real failure is the loop-top stop.
            if self.fire_token_on == Some(rrid.as_str()) {
                session.cancel_token().cancel();
            }
            if self.fail_on == Some(rrid.as_str()) {
                return Err(CommandError::Other("boom".into()));
            }
            if rrid == self.cancel_on {
                return Err(CommandError::Cancelled("flow stopped mid-body".into()));
            }
            Ok(())
        }
    }

    /// Three templates, the second's *body* stopping at its own checkpoint with
    /// the session token never fired: the verdict is [`CommandError::Cancelled`]
    /// carrying the flow's own detail and an honest count, not a `FanOut`
    /// aggregate with the cancel impersonating a broken template (#404).
    #[tokio::test]
    async fn fanout_body_cancel_reports_cancelled_not_fanout() {
        let (mut session, _buf) = session_with_hosts(RRID_A, &["h1"], "ok");
        session.templates.add(fake_report(RRID_B, &["h2"], "ok"));
        session.templates.add(fake_report(RRID_C, &["h3"], "ok"));

        let ran = Arc::new(Mutex::new(Vec::new()));
        let cmd = ScriptedBody {
            ran: Arc::clone(&ran),
            fail_on: None,
            cancel_on: RRID_B,
            // Deliberately never cancelled: the verdict may only come from the
            // body's own error variant, never from sniffing the token.
            fire_token_on: None,
        };
        let args = matches(&cmd, &[]);

        let err = cmd
            .run(&mut session, &args)
            .await
            .expect_err("a body-level cancel must not report success");
        assert!(
            matches!(
                &err,
                CommandError::Cancelled(m)
                    if *m == format!("stopped after 1 of 3 templates; {RRID_B}: flow stopped mid-body")
            ),
            "got: {err}"
        );
        assert_eq!(
            *ran.lock().expect("probe log poisoned"),
            vec![RRID_A.to_owned(), RRID_B.to_owned()],
            "the third template must never run after the body-level cancel"
        );
    }

    /// A real per-template failure collected *before* a body-level cancel
    /// outranks it: the verdict stays the `FanOut` aggregate and the cancel does
    /// not pad the failure list. The token *is* fired, so a verdict derived from
    /// it rather than the error variant would bury the broken template; the
    /// outranked cancel survives as the aggregate's `stop` note, without which
    /// the interrupted B and never-attempted C read as clean.
    #[tokio::test]
    async fn real_failure_before_body_cancel_still_outranks_it() {
        let (mut session, _buf) = session_with_hosts(RRID_A, &["h1"], "ok");
        session.templates.add(fake_report(RRID_B, &["h2"], "ok"));
        session.templates.add(fake_report(RRID_C, &["h3"], "ok"));

        let ran = Arc::new(Mutex::new(Vec::new()));
        let cmd = ScriptedBody {
            ran: Arc::clone(&ran),
            fail_on: Some(RRID_A),
            cancel_on: RRID_B,
            fire_token_on: Some(RRID_B),
        };
        let args = matches(&cmd, &[]);

        let err = cmd
            .run(&mut session, &args)
            .await
            .expect_err("a failed template must not report success");
        // Asserted on the rendered string: the note's point is reaching a caller
        // (REPL output / MCP error envelope), not the `tracing` log.
        assert_eq!(
            err.to_string(),
            format!(
                "fan-out failed on {RRID_A} ({RRID_A}: boom); \
                 stopped after 0 of 3 templates; {RRID_B}: flow stopped mid-body"
            ),
            "the aggregate must name the interrupted template and how far the \
             fan-out got"
        );
        match err {
            CommandError::FanOut { failures, stop } => {
                assert_eq!(failures.len(), 1, "the cancel must not pad the aggregate");
                assert_eq!(failures[0].0, RRID_A);
                assert!(
                    matches!(failures[0].1, CommandError::Other(_)),
                    "got: {}",
                    failures[0].1
                );
                assert_eq!(
                    stop.as_deref(),
                    Some(
                        format!("stopped after 0 of 3 templates; {RRID_B}: flow stopped mid-body")
                            .as_str()
                    ),
                    "the interrupted flow's own detail must survive the outranking \
                     failure, not just the count"
                );
            }
            other => panic!("expected FanOut, got {other:?}"),
        }
        assert_eq!(
            *ran.lock().expect("probe log poisoned"),
            vec![RRID_A.to_owned(), RRID_B.to_owned()],
            "the outranked cancel must still stop the fan-out at the boundary"
        );
    }

    /// The sibling stop shape: a *token* cancel fired while the first template
    /// was failing, so the loop-top checkpoint — not a body verdict — breaks the
    /// fan-out with a failure already banked. With no interrupted body the stop
    /// note is the bare count; a `; rrid: detail` suffix would mean the driver
    /// invented a detail no flow reported.
    #[tokio::test]
    async fn real_failure_before_token_cancel_keeps_the_stop_note() {
        let (mut session, _buf) = session_with_hosts(RRID_A, &["h1"], "ok");
        session.templates.add(fake_report(RRID_B, &["h2"], "ok"));
        session.templates.add(fake_report(RRID_C, &["h3"], "ok"));

        let ran = Arc::new(Mutex::new(Vec::new()));
        let cmd = ScriptedBody {
            ran: Arc::clone(&ran),
            fail_on: Some(RRID_A),
            // No body ever returns `Cancelled` here: RRID_D is not loaded.
            cancel_on: RRID_D,
            fire_token_on: Some(RRID_A),
        };
        let args = matches(&cmd, &[]);

        let err = cmd
            .run(&mut session, &args)
            .await
            .expect_err("a failed template must not report success");
        assert_eq!(
            err.to_string(),
            format!("fan-out failed on {RRID_A} ({RRID_A}: boom); stopped after 0 of 3 templates"),
            "the aggregate must say how far the fan-out got"
        );
        assert_eq!(
            *ran.lock().expect("probe log poisoned"),
            vec![RRID_A.to_owned()],
            "the token cancel must stop the fan-out at the next boundary"
        );
    }

    /// The `succeeded` summary log names only templates that completed. A real
    /// failure *and* a body-level cancel is the one shape where a list derived
    /// as `resolved` minus `failures` minus `skipped` lies: the body-cancelled
    /// template is in no failure list and the one after the break never ran, yet
    /// both would be reported as succeeded.
    #[tokio::test]
    async fn succeeded_log_names_only_completed_templates() {
        let (mut session, _buf) = session_with_hosts(RRID_A, &["h1"], "ok");
        session.templates.add(fake_report(RRID_B, &["h2"], "ok"));
        session.templates.add(fake_report(RRID_C, &["h3"], "ok"));
        session.templates.add(fake_report(RRID_D, &["h4"], "ok"));

        let ran = Arc::new(Mutex::new(Vec::new()));
        let cmd = ScriptedBody {
            ran: Arc::clone(&ran),
            fail_on: Some(RRID_B),
            cancel_on: RRID_C,
            fire_token_on: None,
        };
        let args = matches(&cmd, &[]);

        super::testkit::log_capture::start();
        let err = cmd
            .run(&mut session, &args)
            .await
            .expect_err("a failed template must not report success");
        let logged: Vec<String> = super::testkit::log_capture::take()
            .into_iter()
            .filter_map(|c| c.succeeded)
            .collect();

        // Exact equality, not `contains`: the defect is *extra* names, which a
        // substring check would sail past.
        assert_eq!(
            logged,
            vec![RRID_A.to_owned()],
            "the fan-out summary must name only the template that completed"
        );
        assert!(
            matches!(
                &err,
                CommandError::FanOut { failures, stop }
                    if failures.len() == 1
                        && failures[0].0 == RRID_B
                        && stop.as_deref()
                            == Some(
                                format!(
                                    "stopped after 1 of 4 templates; {RRID_C}: flow stopped mid-body"
                                )
                                .as_str()
                            )
            ),
            "got: {err}"
        );
        assert_eq!(
            *ran.lock().expect("probe log poisoned"),
            vec![RRID_A.to_owned(), RRID_B.to_owned(), RRID_C.to_owned()],
            "the fourth template must never run after the body-level cancel"
        );
    }

    /// Two loaded templates, cancel fired during the first `call`: the driver
    /// stops at the boundary — the second template never runs — and reports
    /// [`CommandError::Cancelled`], not a `FanOut` aggregate.
    #[tokio::test]
    async fn fanout_driver_stops_at_template_boundary_on_cancel() {
        let (mut session, _buf) = session_with_hosts(RRID_A, &["h1"], "ok");
        session.templates.add(fake_report(RRID_B, &["h2"], "ok"));

        let ran = Arc::new(Mutex::new(Vec::new()));
        let cmd = CancelAfterFirst {
            ran: Arc::clone(&ran),
        };
        let args = matches(&cmd, &[]);

        let err = cmd
            .run(&mut session, &args)
            .await
            .expect_err("cancel mid-fan-out reports Cancelled");
        assert!(matches!(err, CommandError::Cancelled(_)), "got: {err}");
        assert_eq!(
            *ran.lock().expect("probe log poisoned"),
            vec![RRID_A.to_owned()],
            "the second template must never run after the cancel"
        );
    }

    /// A token cancelled *before* dispatch: the pre-flight check bails without
    /// running any template at all.
    #[tokio::test]
    async fn driver_preflight_bails_before_dispatch_when_cancelled() {
        let (mut session, _buf) = session_with_hosts(RRID_A, &["h1"], "ok");
        session.cancel_token().cancel();

        let ran = Arc::new(Mutex::new(Vec::new()));
        let cmd = CancelAfterFirst {
            ran: Arc::clone(&ran),
        };
        let args = matches(&cmd, &[]);

        let err = cmd
            .run(&mut session, &args)
            .await
            .expect_err("pre-cancelled dispatch reports Cancelled");
        assert!(matches!(err, CommandError::Cancelled(_)), "got: {err}");
        assert!(
            ran.lock().expect("probe log poisoned").is_empty(),
            "no template body may run after a pre-dispatch cancel"
        );
    }
}
