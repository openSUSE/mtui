//! Per-client session isolation for the http transport.
//!
//! Under `--transport http` one process serves many clients, and each must see
//! **only its own** loaded template + SSH `targets`; sharing one session would
//! let one client's `load_template` clobber another's. rmcp's streamable-HTTP
//! transport enforces that for a legacy connection by keeping one server per
//! `Mcp-Session-Id`, and a stateless 2026-07-28 request addresses its session by
//! an explicit handle, so the offline property to prove is: **sessions are
//! independent and state does not bleed.**
//!
//! The stateless and legacy paths are pinned over the real
//! [`StreamableHttpService`](rmcp::transport::StreamableHttpService), not over
//! `negotiate_initialize`: that helper is pure (no session touch), so it pins
//! rmcp rather than mtui.

#![cfg(feature = "mcp")]

use std::sync::Arc;

use mtui_config::Config;
use mtui_core::register_all;
use mtui_mcp::SessionRegistry;
use mtui_testreport::{ObsReport, TestReport};
use mtui_types::RequestReviewID;

fn registry(user: &str) -> SessionRegistry {
    let mut config = Config::default();
    config.session_user = user.to_owned();
    SessionRegistry::new(Arc::new(register_all()), config)
}

/// Two sessions minted from the same registry are **distinct instances** — the
/// baseline of per-client isolation (no shared `Arc<McpSession>`).
#[tokio::test]
async fn factory_mints_distinct_sessions() {
    let reg = registry("alice");

    let a = reg.make_session();
    let b = reg.make_session();

    assert!(
        !Arc::ptr_eq(&a, &b),
        "each MCP session must get its own McpSession instance"
    );
}

/// Each call captures only its own output: a run on one session never shows up in
/// another session's result.
#[tokio::test]
#[serial_test::serial(osc_config_env)]
async fn sessions_capture_output_independently() {
    let _oscrc = mtui_core::test_support::NoOscrc::set();
    let reg = registry("carol");
    let cmds = register_all();

    let a = reg.make_session();
    let b = reg.make_session();

    let out_a = a
        .run_command(&cmds, "whoami", &[])
        .await
        .expect("whoami on a");
    assert!(
        out_a.contains("User: carol"),
        "a produced output: {out_a:?}"
    );

    let out_b = b
        .run_command(&cmds, "whoami", &[])
        .await
        .expect("whoami on b");
    assert_eq!(out_b, out_a, "b's result must not carry a's earlier output");
}

/// Sessions minted from different registries carry their **own** config clone:
/// each `whoami` reflects that registry's `session_user`, proving `make_session`
/// isolates per-session config rather than sharing one instance.
#[tokio::test]
#[serial_test::serial(osc_config_env)]
async fn each_registry_isolates_its_config() {
    let _oscrc = mtui_core::test_support::NoOscrc::set();
    let cmds = register_all();

    let dave = registry("dave").make_session();
    let erin = registry("erin").make_session();

    let out_dave = dave
        .run_command(&cmds, "whoami", &[])
        .await
        .expect("whoami on dave");
    let out_erin = erin
        .run_command(&cmds, "whoami", &[])
        .await
        .expect("whoami on erin");

    assert!(out_dave.contains("User: dave"), "got: {out_dave:?}");
    assert!(out_erin.contains("User: erin"), "got: {out_erin:?}");
}

const ISOLATION_RRID: &str = "SUSE:Maintenance:1:1";

/// Two http sessions keep the session model: a template loaded in one is
/// invisible in the other.
///
/// Distinct from `factory_mints_distinct_sessions` (instance identity) and
/// `sessions_capture_output_independently` (capture sink): only this test loads
/// a template and checks the sibling stays empty. No `negotiate_initialize`
/// call: that helper is pure and never touches the session, so negotiating
/// first proves nothing about isolation.
#[tokio::test]
async fn sessions_keep_template_isolation() {
    let reg = registry("alice");
    let _a_server = reg.try_make_server().expect("first http server");
    let _b_server = reg.try_make_server().expect("second http server");
    // Keep the servers alive: dropping one frees its registry slot and its
    // session, so the live set below must be read while both are held.
    let sessions = reg.live_sessions();
    assert_eq!(sessions.len(), 2, "two clients, two sessions");

    let mut guard = sessions[0].session().lock().await;
    let mut report = ObsReport::new(guard.config.clone());
    report.base_mut().rrid = Some(RequestReviewID::parse(ISOLATION_RRID).expect("rrid"));
    guard.templates.add(Box::new(report));
    guard.templates.set_active(ISOLATION_RRID);
    assert!(
        guard.templates.contains(ISOLATION_RRID),
        "fixture must arm the assertion — the template is loaded in one session"
    );
    drop(guard);

    let other = sessions[1].session().lock().await;
    assert!(
        !other.templates.contains(ISOLATION_RRID),
        "the other session must not see the loaded template"
    );
    assert!(
        other.templates.is_empty(),
        "the other session must stay empty"
    );
}

/// Jobs resolve across calls within one session but never across sessions:
/// `job_status` on the owning session sees the job, the sibling session
/// reports it unknown, and `job_cancel` on the sibling refuses while the
/// owner's cancel succeeds.
///
/// Distinct from the `mcp_jobs` suite (single-session lifecycle: start, poll,
/// cancel, caps): only this test starts a job in one factory-minted session
/// and probes it from the sibling. No `negotiate_initialize` call, for the
/// same reason as above.
#[tokio::test]
#[serial_test::serial(osc_config_env)]
async fn sessions_keep_job_isolation() {
    let _oscrc = mtui_core::test_support::NoOscrc::set();
    use std::time::Duration;

    use mtui_mcp::{JobState, McpSession};

    async fn await_terminal(session: &McpSession, job_id: &str) -> JobState {
        for _ in 0..500 {
            let state = session
                .job_status_wait(job_id, Duration::ZERO)
                .await
                .expect("job exists")
                .state;
            if state != JobState::Running {
                return state;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("job {job_id} did not reach a terminal state");
    }

    let reg = registry("alice");
    let _a_server = reg.try_make_server().expect("first http server");
    let _b_server = reg.try_make_server().expect("second http server");
    let sessions = reg.live_sessions();
    assert_eq!(sessions.len(), 2, "two clients, two sessions");
    let (a, b) = (Arc::clone(&sessions[0]), Arc::clone(&sessions[1]));

    let cmds = Arc::new(register_all());
    let job_id = a
        .start_job(Arc::clone(&cmds), "whoami", Vec::new())
        .expect("start_job succeeds");
    assert_eq!(await_terminal(&a, &job_id).await, JobState::Done);
    // Same session, later call: the job resolves.
    assert!(
        a.job_status_wait(&job_id, Duration::ZERO).await.is_ok(),
        "job_status must resolve across calls in the same session"
    );
    // Sibling session: unknown.
    let err = b
        .job_status_wait(&job_id, Duration::ZERO)
        .await
        .expect_err("sibling must not see the job");
    assert!(err.stderr.contains("no such job"), "got: {err:?}");
    let err = b
        .job_cancel(&job_id)
        .await
        .expect_err("sibling must not cancel the job");
    assert!(err.stderr.contains("no such job"), "got: {err:?}");
    // Owning session: `job_cancel` resolves too (truthful no-op on a done job).
    let msg = a
        .job_cancel(&job_id)
        .await
        .expect("owner's cancel resolves");
    assert!(msg.contains("already done"), "got: {msg:?}");
}

/// A `StreamableHttpService` as `serve_http` mounts it, on a loopback socket.
struct Wire {
    client: reqwest::Client,
    url: String,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Wire {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Wire {
    async fn spawn(reg: &SessionRegistry) -> Self {
        use std::time::Duration;

        // The production knobs `http_app` takes; `registry()` only overrides
        // `session_user`, so the mcp defaults match the registry's own.
        let defaults = Config::default();
        let keep_alive = (defaults.mcp_session_idle_timeout != 0)
            .then(|| Duration::from_secs(defaults.mcp_session_idle_timeout));
        let app = mtui_mcp::http_app(reg.clone(), keep_alive, defaults.mcp_max_request_bytes);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("loopback bind");
        let addr = listener.local_addr().expect("local addr");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            client: reqwest::Client::new(),
            url: format!("http://{addr}/"),
            server,
        }
    }

    /// POST a JSON-RPC request and decode the reply, which is plain JSON or an
    /// SSE stream whose first `data:` line is the JSON-RPC message.
    async fn post(
        &self,
        headers: &[(&str, &str)],
        body: serde_json::Value,
    ) -> (
        reqwest::StatusCode,
        reqwest::header::HeaderMap,
        serde_json::Value,
    ) {
        let mut request = self
            .client
            .post(&self.url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = request.body(body.to_string()).send().await.expect("POST");
        let status = response.status();
        let response_headers = response.headers().clone();
        let text = response.text().await.expect("body");
        let json = serde_json::from_str(&text).unwrap_or_else(|_| {
            text.lines()
                .filter_map(|line| line.strip_prefix("data:"))
                .filter_map(|data| serde_json::from_str(data.trim()).ok())
                .find(|v: &serde_json::Value| v.get("result").is_some() || v.get("error").is_some())
                .unwrap_or(serde_json::Value::Null)
        });
        (status, response_headers, json)
    }

    /// A stateless `tools/call` at `version`, optionally carrying `session` as
    /// a tool argument and/or in `_meta`.
    async fn stateless_call(
        &self,
        version: &str,
        tool: &str,
        mut arguments: serde_json::Value,
        arg_session: Option<&str>,
        meta_session: Option<&str>,
    ) -> serde_json::Value {
        if let Some(handle) = arg_session {
            arguments["session"] = serde_json::json!(handle);
        }
        let mut meta = serde_json::json!({
            "io.modelcontextprotocol/protocolVersion": version,
            "io.modelcontextprotocol/clientCapabilities": {},
        });
        if let Some(handle) = meta_session {
            meta["org.opensuse.mtui/session"] = serde_json::json!(handle);
        }
        let (status, _, body) = self
            .post(
                &[
                    ("MCP-Protocol-Version", version),
                    ("Mcp-Method", "tools/call"),
                    ("Mcp-Name", tool),
                ],
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": { "name": tool, "arguments": arguments, "_meta": meta },
                }),
            )
            .await;
        assert!(status.is_success(), "HTTP {status}: {body}");
        body
    }

    /// The legacy handshake; returns the `Mcp-Session-Id`.
    async fn initialize(&self) -> Result<String, serde_json::Value> {
        let (_, headers, body) = self
            .post(
                &[],
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 10,
                    "method": "initialize",
                    "params": {
                        "protocolVersion": "2025-11-25",
                        "capabilities": {},
                        "clientInfo": {"name": "http-isolation", "version": "0"},
                    },
                }),
            )
            .await;
        if body.get("error").is_some() {
            return Err(body);
        }
        let id = headers
            .get("mcp-session-id")
            .expect("legacy initialize mints a session id")
            .to_str()
            .expect("ascii")
            .to_owned();
        let (status, ..) = self
            .client
            .post(&self.url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .header("Mcp-Session-Id", &id)
            .header("MCP-Protocol-Version", "2025-11-25")
            .body(
                serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
                    .to_string(),
            )
            .send()
            .await
            .map(|r| (r.status(),))
            .expect("initialized");
        assert!(status.is_success(), "initialized: HTTP {status}");
        Ok(id)
    }

    /// A legacy `tools/call` on the connection `session_id`.
    async fn legacy_call(
        &self,
        session_id: &str,
        tool: &str,
        arguments: serde_json::Value,
    ) -> serde_json::Value {
        let (status, _, body) = self
            .post(
                &[
                    ("Mcp-Session-Id", session_id),
                    ("MCP-Protocol-Version", "2025-11-25"),
                ],
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools/call",
                    "params": { "name": tool, "arguments": arguments },
                }),
            )
            .await;
        assert!(status.is_success(), "HTTP {status}: {body}");
        body
    }
}

fn is_error(body: &serde_json::Value) -> bool {
    body["result"]["isError"] == true
}

fn text(body: &serde_json::Value) -> String {
    body["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

/// The handle `session_open` returned.
fn handle_of(body: &serde_json::Value) -> String {
    assert!(!is_error(body), "session_open failed: {body}");
    let payload: serde_json::Value = serde_json::from_str(&text(body)).expect("JSON payload");
    payload["session"].as_str().expect("session").to_owned()
}

const STATELESS: &str = "2026-07-28";
const LEGACY_ERA: &str = "2025-11-25";

/// A stateless call carrying no handle is refused and mints no session — at
/// 2026-07-28, and equally at 2025-11-25: rmcp routes any request carrying
/// complete `_meta` to the stateless path whatever version it names, so the
/// old behaviour ran such a call on a throwaway session.
#[tokio::test]
async fn stateless_call_without_a_handle_is_refused_and_mints_nothing() {
    let reg = registry("alice");
    let wire = Wire::spawn(&reg).await;

    for version in [STATELESS, LEGACY_ERA] {
        for round in 1..=2 {
            let body = wire
                .stateless_call(version, "whoami", serde_json::json!({}), None, None)
                .await;
            assert!(is_error(&body), "{version} round {round}: refused: {body}");
            assert!(
                text(&body).contains("session_open"),
                "{version} round {round}: names the way out: {}",
                text(&body)
            );
            assert_eq!(
                reg.live_count(),
                0,
                "{version} round {round}: a refusal mints nothing"
            );
        }
    }
}

/// `session_open` mints one handle session that later POSTs address, and state
/// lives in it: a job started in one request is found by the next, and is
/// unknown under another handle.
#[tokio::test]
#[serial_test::serial(osc_config_env)]
async fn a_handle_addresses_the_same_state_across_stateless_requests() {
    let _oscrc = mtui_core::test_support::NoOscrc::set();
    let reg = registry("alice");
    let wire = Wire::spawn(&reg).await;

    let a = handle_of(
        &wire
            .stateless_call(STATELESS, "session_open", serde_json::json!({}), None, None)
            .await,
    );
    let b = handle_of(
        &wire
            .stateless_call(STATELESS, "session_open", serde_json::json!({}), None, None)
            .await,
    );
    assert_ne!(a, b, "each open mints a new session");
    assert_eq!(reg.live_count(), 2);

    let job = reg
        .resolve(&a)
        .expect("a resolves")
        .start_job(Arc::new(register_all()), "whoami", Vec::new())
        .expect("job starts");

    let found = wire
        .stateless_call(
            STATELESS,
            "job_status",
            serde_json::json!({ "job_id": job }),
            Some(&a),
            None,
        )
        .await;
    assert!(!is_error(&found), "second POST finds the job: {found}");
    assert!(text(&found).contains(&job), "got: {}", text(&found));

    let other = wire
        .stateless_call(
            STATELESS,
            "job_status",
            serde_json::json!({ "job_id": job }),
            Some(&b),
            None,
        )
        .await;
    assert!(is_error(&other), "another handle never sees it: {other}");
    assert!(
        text(&other).contains("no such job"),
        "got: {}",
        text(&other)
    );

    let unknown = wire
        .stateless_call(
            STATELESS,
            "job_list",
            serde_json::json!({}),
            Some("mtui_s_not-a-handle"),
            None,
        )
        .await;
    assert!(
        is_error(&unknown),
        "an unknown handle is refused: {unknown}"
    );
    assert!(
        text(&unknown).contains("unknown or expired"),
        "got: {}",
        text(&unknown)
    );
}

/// The `_meta` key carries a handle too, and the tool argument wins when both
/// are present and differ.
#[tokio::test]
#[serial_test::serial(osc_config_env)]
async fn meta_carries_a_handle_and_the_tool_argument_wins() {
    let _oscrc = mtui_core::test_support::NoOscrc::set();
    let reg = registry("alice");
    let wire = Wire::spawn(&reg).await;

    let a = handle_of(
        &wire
            .stateless_call(STATELESS, "session_open", serde_json::json!({}), None, None)
            .await,
    );
    let b = handle_of(
        &wire
            .stateless_call(STATELESS, "session_open", serde_json::json!({}), None, None)
            .await,
    );
    let job = reg
        .resolve(&a)
        .expect("a resolves")
        .start_job(Arc::new(register_all()), "whoami", Vec::new())
        .expect("job starts");

    let via_meta = wire
        .stateless_call(STATELESS, "job_list", serde_json::json!({}), None, Some(&a))
        .await;
    assert!(
        text(&via_meta).contains(&job),
        "_meta alone: {}",
        text(&via_meta)
    );

    let arg_wins = wire
        .stateless_call(
            STATELESS,
            "job_list",
            serde_json::json!({}),
            Some(&a),
            Some(&b),
        )
        .await;
    assert!(
        text(&arg_wins).contains(&job),
        "arg a over meta b: {}",
        text(&arg_wins)
    );

    let arg_wins_again = wire
        .stateless_call(
            STATELESS,
            "job_list",
            serde_json::json!({}),
            Some(&b),
            Some(&a),
        )
        .await;
    assert!(
        !is_error(&arg_wins_again),
        "arg b over meta a resolves: {arg_wins_again}"
    );
    assert!(
        !text(&arg_wins_again).contains(&job),
        "arg b over meta a: {}",
        text(&arg_wins_again)
    );
}

/// A handle session ends with `session_close`, after which its handle is
/// unknown and its slot is free.
#[tokio::test]
async fn session_close_ends_a_handle_session() {
    let reg = registry("alice");
    let wire = Wire::spawn(&reg).await;

    let handle = handle_of(
        &wire
            .stateless_call(STATELESS, "session_open", serde_json::json!({}), None, None)
            .await,
    );
    let closed = wire
        .stateless_call(
            STATELESS,
            "session_close",
            serde_json::json!({}),
            Some(&handle),
            None,
        )
        .await;
    assert!(!is_error(&closed), "close succeeds: {closed}");
    assert_eq!(reg.live_count(), 0, "the slot is free");

    let after = wire
        .stateless_call(
            STATELESS,
            "session_info",
            serde_json::json!({}),
            Some(&handle),
            None,
        )
        .await;
    assert!(is_error(&after), "a closed handle is unknown: {after}");
}

/// The legacy handshake keeps its implicit per-connection session: `session`
/// may be omitted, `session_open` returns the connection's own handle (twice
/// the same), and `session_close` refuses. A stateless request may address the
/// connection's session by that handle.
#[tokio::test]
#[serial_test::serial(osc_config_env)]
async fn legacy_connection_keeps_its_implicit_session() {
    let _oscrc = mtui_core::test_support::NoOscrc::set();
    let reg = registry("alice");
    let wire = Wire::spawn(&reg).await;
    assert_eq!(reg.live_count(), 0, "no session before any request");

    let connection = wire.initialize().await.expect("legacy initialize");
    assert_eq!(reg.live_count(), 1, "one session after initialize");

    let whoami = wire
        .legacy_call(&connection, "whoami", serde_json::json!({}))
        .await;
    assert!(!is_error(&whoami), "no handle needed: {whoami}");
    assert!(
        text(&whoami).contains("User: alice"),
        "got: {}",
        text(&whoami)
    );

    let first = handle_of(
        &wire
            .legacy_call(&connection, "session_open", serde_json::json!({}))
            .await,
    );
    let second = handle_of(
        &wire
            .legacy_call(&connection, "session_open", serde_json::json!({}))
            .await,
    );
    assert_eq!(first, second, "open is idempotent on a connection");
    assert_eq!(reg.live_count(), 1, "and mints nothing");

    let close = wire
        .legacy_call(&connection, "session_close", serde_json::json!({}))
        .await;
    assert!(
        is_error(&close),
        "a connection's own session cannot be closed: {close}"
    );
    assert_eq!(reg.live_count(), 1);

    let info = wire
        .stateless_call(
            STATELESS,
            "session_info",
            serde_json::json!({}),
            Some(&first),
            None,
        )
        .await;
    assert!(
        !is_error(&info),
        "a stateless request addresses it by handle: {info}"
    );
    let info: serde_json::Value = serde_json::from_str(&text(&info)).expect("JSON payload");
    assert_eq!(info["kind"], "connection");
}

/// Past `session_cap`, `session_open` is refused with a tool error and
/// `initialize` with a JSON-RPC error; neither leaves a session behind.
#[tokio::test]
async fn cap_refuses_both_kinds_of_session() {
    let mut config = Config::default();
    config.mcp_session_cap = 1;
    let reg = SessionRegistry::new(Arc::new(register_all()), config);
    let wire = Wire::spawn(&reg).await;

    let handle = handle_of(
        &wire
            .stateless_call(STATELESS, "session_open", serde_json::json!({}), None, None)
            .await,
    );
    assert_eq!(reg.live_count(), 1);

    let full = wire
        .stateless_call(STATELESS, "session_open", serde_json::json!({}), None, None)
        .await;
    assert!(is_error(&full), "open past the cap: {full}");
    assert!(
        text(&full).contains("session registry full"),
        "got: {}",
        text(&full)
    );

    let refused = wire
        .initialize()
        .await
        .expect_err("initialize past the cap");
    assert!(
        refused["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("session registry full")),
        "got: {refused}"
    );
    assert_eq!(reg.live_count(), 1, "neither mint left a session behind");

    wire.stateless_call(
        STATELESS,
        "session_close",
        serde_json::json!({}),
        Some(&handle),
        None,
    )
    .await;
    assert_eq!(reg.live_count(), 0);
    wire.initialize()
        .await
        .expect("a free slot admits a connection");
    assert_eq!(reg.live_count(), 1);
}

/// The disabled body-limit path composes: `max_request_bytes == 0` builds the
/// same production app with axum's limit disabled (and rmcp's own cap lifted),
/// pinning the `None` arm `http_app` carries for that knob.
#[test]
fn http_app_builds_with_disabled_body_limit() {
    use std::time::Duration;

    let defaults = Config::default();
    let keep_alive = (defaults.mcp_session_idle_timeout != 0)
        .then(|| Duration::from_secs(defaults.mcp_session_idle_timeout));
    let _app = mtui_mcp::http_app(registry("alice"), keep_alive, 0);
}
