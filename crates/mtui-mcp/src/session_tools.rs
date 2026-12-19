//! The session-lifecycle tools: `session_open`, `session_close`, `session_info`.
//!
//! Revision 2026-07-28 has no protocol session, so a client that speaks it
//! addresses its loaded templates, hosts and jobs through an explicit handle:
//! `session_open` mints one, every other tool takes it as `session`. A stdio
//! process and a legacy HTTP connection already have exactly one session, so
//! there `session_open` hands back that session's own handle and `session` may
//! be omitted.

use std::sync::Arc;

use serde_json::{Map, Value, json};

use crate::document_tools::uint_arg;
use crate::provider::SessionRegistry;
use crate::session::{JobState, McpCommandError, McpSession, SessionKind};
use crate::tool_args::{opt_str, refuse, reject_unknown_for, schema};
use crate::tools::ToolDescriptor;
use crate::writers::WriterBoard;
use mtui_core::{ReportAccess, Session};
use mtui_types::sanitize::{QUOTE_LIMIT, one_line};

/// The `_meta` key that carries a handle when a client cannot add a tool argument.
pub(crate) const SESSION_META_KEY: &str = "org.opensuse.mtui/session";

/// The tool argument injected into every served schema except `session_open`'s.
pub(crate) const SESSION_ARG: &str = "session";

pub(crate) const SESSION_OPEN: &str = "session_open";
pub(crate) const SESSION_CLOSE: &str = "session_close";

pub fn session_tool_descriptors() -> Vec<ToolDescriptor> {
    vec![
        ToolDescriptor {
            name: SESSION_OPEN.to_owned(),
            description: format!(
                "Open a session and return its handle as `session`; pass it as the `session` \
                 argument of every other tool (or in `_meta` under `{SESSION_META_KEY}`). \
                 Required on stateless HTTP; over stdio and a legacy connection it returns \
                 that connection's own handle and `session` may be omitted. Handles are \
                 secret. A handle session is closed between 1 and 1.5 times \
                 `idle_timeout_s` seconds after its last call; over stdio `idle_timeout_s` \
                 is 0 and it never expires."
            ),
            input_schema: schema(vec![], &[]),
            read_only: false,
        },
        ToolDescriptor {
            name: SESSION_CLOSE.to_owned(),
            description: "Close the session: release its pool claims, disconnect its hosts and \
                          invalidate the handle. Refused for a stdio or legacy connection's own \
                          session, which ends with the connection."
                .to_owned(),
            input_schema: schema(vec![], &[]),
            read_only: false,
        },
        ToolDescriptor {
            name: "session_info".to_owned(),
            description: "Describe the session: `instance` (this mtui-mcp process's id, which \
                          every job id and session handle carries; a change means the server \
                          restarted) and `instance_started`, `kind` (process, connection, \
                          handle), \
                          `transport`, `idle_timeout_s`, `idle_remaining_s` (null when nothing \
                          sweeps it), loaded `templates`, the `active` one, `reports`: every \
                          loaded template's report document (`rrid`; `revision`, null without \
                          a document; `dirty`; `busy`, true with `revision` and `dirty` null \
                          while a running call has the template locked; `writer`, the writer \
                          tag that holds its report writes, or null when none does), \
                          `jobs_running` \
                          and `locks`: every call holding or waiting on the session's registry \
                          gate, a template lock or the session itself (`tool`, `rrid`, `job`, \
                          `gate`, `state`, `started_ms`, `elapsed_s`), `waiting_exclusive`: \
                          every exclusive call waiting for the gate, which shared calls \
                          arriving after it wait for (`tool`, `rrid`, `job`, `waited_s`), and \
                          `faults`: every \
                          template a non-read-only tool panicked on (`rrid`, `tool`, \
                          `location`), which refuses all but read-only tools, `unlock` and \
                          `unload` until it is unloaded or loaded again. Waits for none of them."
                .to_owned(),
            input_schema: schema(vec![], &[]),
            read_only: true,
        },
        ToolDescriptor {
            name: "call_log".to_owned(),
            description: "Per-template log of this session's tool calls, kept in memory since \
                          the session opened (each template's last 2048): `tool` (capped, \
                          `\"<unknown>\"` for an unrecognised tool), `started` (UTC), \
                          `duration_ms`, `queued_ms` (time waiting to hold the session's \
                          locks, `0` if it never waited, its wait until refusal if refused), \
                          `result_bytes` (`null` for a protocol error), `refused` (the call \
                          was refused as `session busy`/`template busy` and never ran), \
                          `outcome`, plus `job_id`; a background job also appends a terminal \
                          entry (`\"terminal\": true`) with the whole job's duration and its \
                          worker's wait. `fanout` marks a call that addressed several \
                          templates. Without `template`, a per-tool summary of every \
                          template (`calls`, errors, durations and `queued_ms` counting \
                          foreground entries only, the `fanout` copy count, and background \
                          finishes under `jobs`). A template's `queued_ms` plus \
                          `jobs.queued_ms` is the time its calls lost to a busy session; a \
                          call over several templates is filed only as `fanout` copies that \
                          each carry its whole wait, so across templates the sum over every \
                          template is an upper bound and the sum over non-`fanout` entries \
                          a lower one. With it, that template's calls in absolute \
                          `[offset, offset + limit)` position (`next_offset` continues; \
                          `\"gap\": true` marks a page starting past dropped entries) or \
                          its summary with `summary`. `template: \"\"` is the calls that \
                          resolved no template. `dropped`: calls this template's ring has \
                          discarded (summaries cover only the kept calls; offsets count from \
                          the first discarded call). `evicted_templates`: whole template \
                          rings discarded past 64 templates, least recently written first. \
                          Waits for nothing."
                .to_owned(),
            input_schema: schema(
                vec![
                    (
                        "template",
                        json!({
                            "type": "string",
                            "description": "RRID whose calls to show; `\"\"` shows the calls that resolved no template. Without it, a per-tool summary of every template.",
                        }),
                    ),
                    (
                        "summary",
                        json!({
                            "type": "boolean",
                            "default": false,
                            "description": "With `template`, show its per-tool summary instead of its calls.",
                        }),
                    ),
                    (
                        "offset",
                        json!({
                            "type": "integer",
                            "minimum": 0,
                            "default": 0,
                            "description": "Absolute position of the first call (entry N of the ring, oldest first); pass back `next_offset` to continue. A page starting past dropped entries carries `\"gap\": true`.",
                        }),
                    ),
                    (
                        "limit",
                        json!({
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 1000,
                            "default": 200,
                            "description": "Calls per page (at most 1000).",
                        }),
                    ),
                ],
                &[],
            ),
            read_only: true,
        },
    ]
}

/// What a session tool acts on.
pub(crate) struct SessionToolCtx<'a> {
    pub(crate) session: &'a Arc<McpSession>,
    /// `None` on stdio, where no registry tracks sessions.
    pub(crate) sessions: Option<&'a SessionRegistry>,
}

/// # Errors
///
/// An unknown argument, or `session_close` of a session that ends with its
/// connection.
pub(crate) async fn dispatch_session_tool(
    ctx: SessionToolCtx<'_>,
    name: &str,
    kwargs: &Map<String, Value>,
) -> Result<Value, McpCommandError> {
    reject_unknown_for(kwargs, session_tool_descriptors(), name)?;
    let session = ctx.session;
    match name {
        SESSION_OPEN => Ok(json!({
            "session": session.handle().expose(),
            "idle_timeout_s": session.idle_timeout_s(),
        })),
        SESSION_CLOSE => close(ctx).await,
        "session_info" => Ok(info(session).await),
        "call_log" => call_log(session, kwargs),
        other => Err(refuse(format!("unknown session tool: {other}"))),
    }
}

async fn close(ctx: SessionToolCtx<'_>) -> Result<Value, McpCommandError> {
    match (ctx.session.kind(), ctx.sessions) {
        (SessionKind::Handle, Some(sessions)) => {
            if sessions.close_handle(ctx.session).await {
                Ok(json!({ "closed": true }))
            } else {
                Ok(json!({
                    "closed": false,
                    "note": "the session accepts no new calls, but its hosts are not all \
                             released yet: a running call or job holds it, or a host did not \
                             disconnect in time; the next sweep or shutdown tries again",
                }))
            }
        }
        _ => Err(refuse(
            "this is the connection's own session; it ends when the connection does",
        )),
    }
}

/// Render the session's in-memory call log: one template's calls (or its
/// per-tool summary with `summary`), or every template's summary without
/// `template`.
fn call_log(
    session: &Arc<McpSession>,
    kwargs: &Map<String, Value>,
) -> Result<Value, McpCommandError> {
    let template = opt_str(kwargs, "template")?;
    let summary = bool_arg(kwargs, "summary")?;
    let offset = uint_arg(kwargs, "offset")?.unwrap_or(0);
    let limit = uint_arg(kwargs, "limit")?.unwrap_or(200);
    if !(1..=1000).contains(&limit) {
        return Err(refuse(format!("limit must be 1..=1000 (got {limit})")));
    }
    Ok(session.call_log_view(
        template,
        summary || template.is_none(),
        offset as u64,
        limit,
    ))
}

/// `false` when absent/null; refuses anything but a boolean.
fn bool_arg(kwargs: &Map<String, Value>, key: &str) -> Result<bool, McpCommandError> {
    match kwargs.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(other) => Err(refuse(format!(
            "{key} must be a boolean, got {}",
            one_line(&other.to_string(), Some(QUOTE_LIMIT))
        ))),
    }
}

async fn info(session: &Arc<McpSession>) -> Value {
    let timeout_s = session.idle_timeout_s();
    let idle_remaining_s = (timeout_s > 0).then(|| {
        let idle_s =
            crate::provider::mono_millis().saturating_sub(session.last_touch_millis()) / 1000;
        timeout_s.saturating_sub(idle_s)
    });
    let jobs_running = session
        .job_list()
        .iter()
        .filter(|j| j.state == JobState::Running)
        .count();

    // A call holding the session exclusively must not stall a status read.
    let (templates, active, reports) = match session.session().try_lock() {
        Ok(guard) => (
            json!(guard.templates.rrids()),
            json!(guard.templates.active_rrid()),
            json!(report_rows(&guard, session.writers())),
        ),
        Err(_) => (Value::Null, Value::Null, Value::Null),
    };
    json!({
        "instance": session.instance().id(),
        "instance_started": session.instance().started_utc(),
        "kind": session.kind().as_str(),
        "transport": session.transport(),
        "idle_timeout_s": timeout_s,
        "idle_remaining_s": idle_remaining_s,
        "templates": templates,
        "active": active,
        "reports": reports,
        "jobs_running": jobs_running,
        "locks": session.lock_view(),
        "faults": session.fault_view(),
        "waiting_exclusive": session.waiting_exclusive_view(),
    })
}

/// One row per loaded template: its document's revision and dirty flag, or
/// `busy` when a running call holds its entry, and its writer tag either
/// way. Never waits.
fn report_rows(session: &Session, writers: &WriterBoard) -> Vec<Value> {
    let rrids = session.templates.rrids();
    let rows = rrids.into_iter().filter_map(|rrid| {
        let writer = writers.holder(&Arc::downgrade(&session.templates.handle(&rrid)?));
        // Read through the session: it holds its own guard on the active entry.
        let read = session.with_report(&rrid, |report| {
            let base = report.base();
            let revision = base.document_revision().and_then(Result::ok);
            (revision, base.document_dirty)
        });
        match read {
            Ok((revision, dirty)) => Some(json!({
                "rrid": rrid, "revision": revision, "dirty": dirty, "busy": false,
                "writer": writer,
            })),
            Err(ReportAccess::Busy) => Some(json!({
                "rrid": rrid, "revision": null, "dirty": null, "busy": true,
                "writer": writer,
            })),
            Err(ReportAccess::NotLoaded) => None,
        }
    });
    rows.collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mtui_config::Config;
    use mtui_core::register_all;

    fn none() -> Map<String, Value> {
        Map::new()
    }

    fn registry(idle_s: u64) -> SessionRegistry {
        let mut config = Config::default();
        config.mcp_session_idle_timeout = idle_s;
        SessionRegistry::new(Arc::new(register_all()), config)
    }

    #[tokio::test]
    async fn open_returns_the_sessions_own_handle_every_time() {
        let session = McpSession::new(Config::default());
        let ctx = || SessionToolCtx {
            session: &session,
            sessions: None,
        };
        let first = dispatch_session_tool(ctx(), SESSION_OPEN, &none())
            .await
            .unwrap();
        let second = dispatch_session_tool(ctx(), SESSION_OPEN, &none())
            .await
            .unwrap();
        assert_eq!(first, second);
        assert_eq!(first["session"], session.handle().expose());
        assert_eq!(
            first["idle_timeout_s"], 0,
            "nothing sweeps the stdio session"
        );
    }

    #[tokio::test]
    async fn close_refuses_a_session_that_ends_with_its_connection() {
        let reg = registry(0);
        let process = McpSession::new(Config::default());
        let (connection, _guard) = reg.mint_connection().expect("connection");
        for (session, sessions) in [(&process, None), (&connection, Some(&reg))] {
            let err = dispatch_session_tool(
                SessionToolCtx { session, sessions },
                "session_close",
                &none(),
            )
            .await
            .expect_err("refused");
            assert!(
                err.stderr.contains("ends when the connection does"),
                "{err:?}"
            );
        }
        assert_eq!(reg.live_count(), 1, "the connection is untouched");
        assert!(reg.resolve(connection.handle().expose()).is_some());
    }

    #[tokio::test]
    async fn close_ends_a_handle_session() {
        let reg = registry(0);
        let session = reg.mint_handle_session().expect("mint");
        let out = dispatch_session_tool(
            SessionToolCtx {
                session: &session,
                sessions: Some(&reg),
            },
            "session_close",
            &none(),
        )
        .await
        .expect("closes");
        assert_eq!(out, json!({ "closed": true }));
        assert_eq!(reg.live_count(), 0);
        assert!(reg.resolve(session.handle().expose()).is_none());
    }

    #[tokio::test]
    async fn info_reports_kind_scope_and_idle_clock() {
        let reg = registry(600);
        let session = reg.mint_handle_session().expect("mint");
        let info = dispatch_session_tool(
            SessionToolCtx {
                session: &session,
                sessions: Some(&reg),
            },
            "session_info",
            &none(),
        )
        .await
        .expect("info");
        let keys: std::collections::BTreeSet<&str> = info
            .as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            [
                "active",
                "faults",
                "idle_remaining_s",
                "idle_timeout_s",
                "instance",
                "instance_started",
                "jobs_running",
                "kind",
                "locks",
                "reports",
                "templates",
                "transport",
                "waiting_exclusive",
            ]
            .into()
        );
        assert!(
            !info.to_string().contains(session.handle().expose()),
            "session_info never echoes the handle"
        );
        // Kills: dropping either field, or naming another instance than the
        // one its job ids carry.
        assert_eq!(info["instance"], session.instance().id());
        assert_eq!(info["instance_started"], session.instance().started_utc());
        assert_eq!(info["kind"], "handle");
        assert_eq!(info["transport"], "http");
        assert_eq!(info["idle_timeout_s"], 600);
        let remaining = info["idle_remaining_s"].as_u64().expect("a number");
        assert!((599..=600).contains(&remaining), "{info}");
        assert_eq!(info["templates"], json!([]));
        assert_eq!(info["reports"], json!([]));
        assert_eq!(info["active"], Value::Null);
        assert_eq!(info["jobs_running"], 0);
        assert_eq!(info["locks"], json!([]));
        assert_eq!(info["faults"], json!([]));
        assert_eq!(info["waiting_exclusive"], json!([]));
    }

    /// Kills: `waiting_exclusive` not read from the session's lock board.
    #[tokio::test(start_paused = true)]
    async fn info_lists_a_waiting_exclusive_request() {
        let session = McpSession::new(Config::default());
        let _held = session.scoped_lock(Some("SUSE:Maintenance:1:1")).await;
        let waiter = tokio::spawn({
            let session = Arc::clone(&session);
            crate::lock_board::Caller::tool("unload")
                .scope(async move { session.exclusive_lock().await.map(drop) })
        });
        session.await_exclusive_waiter().await;
        let ctx = SessionToolCtx {
            session: &session,
            sessions: None,
        };
        let info = dispatch_session_tool(ctx, "session_info", &none())
            .await
            .expect("info");
        assert_eq!(info["waiting_exclusive"][0]["tool"], "unload", "{info}");
        waiter.abort();
        let _ = waiter.await;
    }

    #[tokio::test]
    async fn info_has_no_idle_clock_when_nothing_sweeps() {
        let process = McpSession::new(Config::default());
        let swept_never = {
            let reg = registry(0);
            reg.mint_handle_session().expect("mint")
        };
        for session in [&process, &swept_never] {
            let info = info(session).await;
            assert_eq!(info["idle_remaining_s"], Value::Null, "{info}");
        }
    }

    #[tokio::test]
    async fn info_lists_templates_and_counts_running_jobs() {
        use mtui_testreport::{ObsReport, TestReport};
        use mtui_types::RequestReviewID;

        let session = McpSession::new(Config::default());
        {
            let mut guard = session.session().lock().await;
            let mut report = ObsReport::new(guard.config.clone());
            report.base_mut().rrid = Some(RequestReviewID::parse("SUSE:Maintenance:1:1").unwrap());
            guard.templates.add(Box::new(report));
            guard.templates.set_active("SUSE:Maintenance:1:1");
        }
        let registry = crate::testkit::registry_with(crate::testkit::Probe::forever("endless"));
        session
            .start_job(registry, "endless", Vec::new())
            .expect("job starts");

        let info = info(&session).await;
        assert_eq!(info["templates"], json!(["SUSE:Maintenance:1:1"]));
        assert_eq!(info["active"], "SUSE:Maintenance:1:1");
        assert_eq!(info["jobs_running"], 1);
    }

    #[tokio::test]
    async fn info_does_not_wait_on_a_busy_session() {
        let session = McpSession::new(Config::default());
        let _held = session.session().lock().await;
        let info = tokio::time::timeout(std::time::Duration::from_secs(2), info(&session))
            .await
            .expect("must not block behind an exclusive dispatch");
        assert_eq!(info["templates"], Value::Null);
        assert_eq!(info.get("reports"), Some(&Value::Null));
        assert_eq!(info["active"], Value::Null);
    }

    const RRID_A: &str = "SUSE:Maintenance:1:1";
    const RRID_B: &str = "SUSE:Maintenance:2:2";

    /// A session holding one report per `(rrid, document)`, none of them guarded.
    async fn loaded(reports: &[(&str, Option<&str>)]) -> Arc<McpSession> {
        use mtui_testreport::{ObsReport, TestReport};
        use mtui_types::RequestReviewID;

        let session = McpSession::new(Config::default());
        {
            let mut guard = session.session().lock().await;
            for (rrid, document) in reports {
                let mut report = ObsReport::new(guard.config.clone());
                report.base_mut().rrid = Some(RequestReviewID::parse(rrid).unwrap());
                report.base_mut().document = document.map(|raw| raw.parse().unwrap());
                guard.templates.add(Box::new(report));
            }
        }
        session
    }

    /// A report tool's reply for `rrid`.
    async fn report_tool(session: &McpSession, name: &str, rrid: &str, mut kwargs: Value) -> Value {
        kwargs["template"] = json!(rrid);
        crate::document_tools::dispatch_document_tool(
            session,
            name,
            kwargs.as_object().unwrap(),
            None,
        )
        .await
        .unwrap_or_else(|e| panic!("{name} failed: {e:?}"))
    }

    /// `info` under a deadline, so a row that waits on a lock fails the test.
    async fn info_at_once(session: &Arc<McpSession>) -> Value {
        tokio::time::timeout(std::time::Duration::from_secs(2), info(session))
            .await
            .expect("session_info must not wait")
    }

    /// Kills: every row read off the active report, and the active entry
    /// try-locked past the guard the session itself holds on it.
    #[tokio::test]
    async fn info_reports_each_templates_own_revision() {
        use mtui_types::fixtures::{MAINTENANCE_OBS, PI};

        let session = loaded(&[(RRID_A, Some(MAINTENANCE_OBS)), (RRID_B, Some(PI))]).await;
        assert!(session.session().lock().await.activate(RRID_A).is_active());
        let read_a = report_tool(&session, "report_sections", RRID_A, json!({})).await;
        let read_b = report_tool(&session, "report_sections", RRID_B, json!({})).await;
        assert!(read_a["revision"].is_string(), "{read_a}");
        assert_ne!(read_a["revision"], read_b["revision"]);

        let info = info_at_once(&session).await;
        assert_eq!(
            info["reports"],
            json!([
                { "rrid": RRID_A, "revision": read_a["revision"], "dirty": false, "busy": false, "writer": null },
                { "rrid": RRID_B, "revision": read_b["revision"], "dirty": false, "busy": false, "writer": null },
            ])
        );
        assert_eq!(info["templates"], json!([RRID_A, RRID_B]));
        assert_eq!(info["active"], RRID_A);
    }

    /// Kills: a revision kept from the first read instead of the document's
    /// current one.
    #[tokio::test]
    async fn info_revision_moves_with_a_write() {
        let session = loaded(&[(RRID_A, Some(mtui_types::fixtures::MAINTENANCE_OBS))]).await;
        let before = info_at_once(&session).await["reports"][0].clone();
        assert!(before["revision"].is_string(), "{before}");

        let written = report_tool(
            &session,
            "report_section_write",
            RRID_A,
            json!({ "section": "verdict", "value": "PASSED" }),
        )
        .await;
        assert_ne!(written["revision"], before["revision"]);

        let after = info_at_once(&session).await["reports"][0].clone();
        assert_eq!(after["revision"], written["revision"]);
        assert_eq!(
            (&before["dirty"], &after["dirty"]),
            (&json!(false), &json!(true))
        );
    }

    /// Kills: a row that waits for its entry, a held entry reported as a
    /// template without a document, and a busy row that drops its writer.
    #[tokio::test]
    async fn info_marks_a_held_template_busy_without_waiting() {
        use mtui_types::fixtures::{MAINTENANCE_OBS, PI};

        let session = loaded(&[(RRID_A, Some(MAINTENANCE_OBS)), (RRID_B, Some(PI))]).await;
        tagged_write(&session, RRID_B, "agent-b").await;
        let entry = {
            let mut guard = session.session().lock().await;
            guard.templates.set_active(RRID_A);
            guard.templates.handle(RRID_B).expect("loaded")
        };
        let _held = entry.lock_owned().await;

        let info = info_at_once(&session).await;
        assert_eq!(info["reports"][0]["busy"], false, "{info}");
        assert!(info["reports"][0]["revision"].is_string(), "{info}");
        assert_eq!(
            info["reports"][1],
            json!({ "rrid": RRID_B, "revision": null, "dirty": null, "busy": true, "writer": "agent-b" })
        );
    }

    /// Kills: "no document" and "busy" collapsed into one state.
    #[tokio::test]
    async fn info_tells_a_template_without_a_document_from_a_busy_one() {
        let session = loaded(&[(RRID_A, None)]).await;
        let info = info_at_once(&session).await;
        assert_eq!(
            info["reports"],
            json!([{ "rrid": RRID_A, "revision": null, "dirty": false, "busy": false, "writer": null }])
        );
    }

    /// A report write on `rrid` under the writer tag `writer`.
    async fn tagged_write(session: &McpSession, rrid: &str, writer: &str) {
        let kwargs = json!({ "section": "verdict", "value": "PASSED", "writer": writer });
        report_tool(session, "report_section_write", rrid, kwargs).await;
    }

    /// Kills: every row given one template's writer.
    #[tokio::test]
    async fn info_names_each_templates_writer() {
        use mtui_types::fixtures::{MAINTENANCE_OBS, PI};

        let session = loaded(&[(RRID_A, Some(MAINTENANCE_OBS)), (RRID_B, Some(PI))]).await;
        tagged_write(&session, RRID_B, "agent-b").await;
        let rows = info_at_once(&session).await["reports"].clone();
        assert_eq!(
            (&rows[0]["writer"], &rows[1]["writer"]),
            (&Value::Null, &json!("agent-b")),
            "{rows}"
        );

        tagged_write(&session, RRID_A, "agent-a").await;
        let rows = info_at_once(&session).await["reports"].clone();
        assert_eq!(
            (&rows[0]["writer"], &rows[1]["writer"]),
            (&json!("agent-a"), &json!("agent-b")),
            "{rows}"
        );
    }

    #[tokio::test]
    async fn lifecycle_tools_take_no_arguments() {
        let session = McpSession::new(Config::default());
        let kwargs = json!({ "extra": 1 }).as_object().cloned().unwrap();
        for name in [SESSION_OPEN, "session_close", "session_info"] {
            let err = dispatch_session_tool(
                SessionToolCtx {
                    session: &session,
                    sessions: None,
                },
                name,
                &kwargs,
            )
            .await
            .expect_err("strict");
            assert!(
                err.stderr.contains("unknown argument(s): extra"),
                "{name}: {err:?}"
            );
        }
    }

    /// `call_log` validates its window: unknown arguments, a non-boolean
    /// `summary`, a non-integer `offset`, and a `limit` outside 1..=1000.
    #[tokio::test]
    async fn call_log_validates_its_arguments() {
        let session = McpSession::new(Config::default());
        let ctx = || SessionToolCtx {
            session: &session,
            sessions: None,
        };
        for (kwargs, complaint) in [
            (json!({"bogus": 1}), "unknown argument(s): bogus"),
            (json!({"summary": "yes"}), "summary must be a boolean"),
            (json!({"offset": -1}), "offset must be >= 0 (got -1)"),
            (json!({"limit": 0}), "limit must be 1..=1000"),
            (json!({"limit": 1001}), "limit must be 1..=1000"),
        ] {
            let err = dispatch_session_tool(ctx(), "call_log", kwargs.as_object().unwrap())
                .await
                .expect_err("invalid arguments are refused");
            assert!(err.stderr.contains(complaint), "{kwargs}: {err:?}");
        }
        let out = dispatch_session_tool(ctx(), "call_log", &none())
            .await
            .expect("defaults answer");
        assert_eq!(out["evicted_templates"], 0);
        assert_eq!(out["templates"], json!([]));
    }

    #[tokio::test]
    async fn call_log_summary_refusal_bounds_the_value() {
        let session = McpSession::new(Config::default());
        let ctx = SessionToolCtx {
            session: &session,
            sessions: None,
        };
        let kwargs = json!({ "summary": crate::testkit::hostile_text() });
        let err = dispatch_session_tool(ctx, "call_log", kwargs.as_object().unwrap())
            .await
            .expect_err("a string summary is refused");
        assert!(
            err.stderr.starts_with("summary must be a boolean, got "),
            "{err:?}"
        );
        crate::testkit::assert_cleaned_and_bounded(&err.stderr);
    }

    #[tokio::test(start_paused = true)]
    async fn close_says_so_when_a_running_call_keeps_the_session() {
        let reg = registry(0);
        let session = reg.mint_handle_session().expect("mint");
        let _busy = session.session().lock().await;
        let out = dispatch_session_tool(
            SessionToolCtx {
                session: &session,
                sessions: Some(&reg),
            },
            SESSION_CLOSE,
            &none(),
        )
        .await
        .expect("a reply, not an error");
        assert_eq!(out["closed"], false);
        assert!(
            out["note"].as_str().is_some_and(|n| n.contains("holds it")),
            "{out}"
        );
    }
}
