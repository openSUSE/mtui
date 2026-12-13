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

use crate::provider::SessionRegistry;
use crate::session::{JobState, McpCommandError, McpSession, SessionKind};
use crate::tool_args::{refuse, reject_unknown_for, schema};
use crate::tools::ToolDescriptor;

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
                          sweeps it), loaded `templates`, the `active` one, `jobs_running` \
                          and `locks`: every call holding or waiting on the session's registry \
                          gate, a template lock or the session itself (`tool`, `rrid`, `job`, \
                          `gate`, `state`, `started_ms`, `elapsed_s`), and `faults`: every \
                          template a non-read-only tool panicked on (`rrid`, `tool`, \
                          `location`), which refuses all but read-only tools, `unlock` and \
                          `unload` until it is unloaded or loaded again. Waits for none of them."
                .to_owned(),
            input_schema: schema(vec![], &[]),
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
    let (templates, active) = match session.session().try_lock() {
        Ok(guard) => (
            json!(guard.templates.rrids()),
            json!(guard.templates.active_rrid()),
        ),
        Err(_) => (Value::Null, Value::Null),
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
        "jobs_running": jobs_running,
        "locks": session.lock_view(),
        "faults": session.fault_view(),
    })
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
                "templates",
                "transport",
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
        assert_eq!(info["active"], Value::Null);
        assert_eq!(info["jobs_running"], 0);
        assert_eq!(info["locks"], json!([]));
        assert_eq!(info["faults"], json!([]));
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
        assert_eq!(info["active"], Value::Null);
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
