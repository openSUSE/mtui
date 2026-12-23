//! The production MCP server handler.
//!
//! A hand-written [`ServerHandler`] whose
//! [`list_tools`](ServerHandler::list_tools) and
//! [`call_tool`](ServerHandler::call_tool) surfaces are synthesised at *runtime*
//! from the command [`Registry`] rather than declared per tool. The `Surface`
//! is built once per process, precomputing:
//!
//! * the `rmcp::model::Tool` list (command tools from [`build_tools`](crate::tools::build_tools) + the four
//!   job tools from [`job_tool_descriptors`]), each carrying a `readOnlyHint`;
//! * the tool-name → [`ToolRoute`] map from `tool_routes`, so a call dispatches
//!   through the *same* engine entry the REPL uses.
//!
//! Deny-listed commands never enter the surface — [`build_tools`](crate::tools::build_tools) filters them —
//! so a `call_tool` for e.g. `shell`/`edit` resolves to no route and returns
//! `method_not_found`.
//!
//! Scope: a handler serves calls against an [`McpSession`] it resolves **per
//! call**. Under stdio one server instance is bound to the process's one session.
//! Under http the [`SessionRegistry`] mints a
//! cheap unbound server per rmcp request; a legacy `initialize` binds it to a
//! fresh connection session, and a stateless request addresses a session by the
//! handle `session_open` returned. The report-document and transfer tools are
//! hand-written; the job tools drive the session's background-job table.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::io;
use std::sync::{Arc, OnceLock};

use std::future::Future;
use std::pin::Pin;

use mtui_core::Registry;
use rmcp::handler::server::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    InitializeRequestParams, InitializeResult, ListToolsResult, PaginatedRequestParams,
    ProgressNotificationParam, ProgressToken, ProtocolVersion, ServerCapabilities, ServerConfig,
    Tool, ToolAnnotations,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData as McpError, Peer, RoleServer};
use serde_json::{Map, Value};
use tokio_util::sync::CancellationToken;

use crate::lock_board::Caller;
use crate::provider::{SessionGuard, SessionRegistry};
use crate::session::{
    AbortUnlock, CallScope, McpSession, ProgressSink, ScopeSlot, ToolOutcome, forced_abort_note,
};
use crate::session_tools::{
    SESSION_ARG, SESSION_CLOSE, SESSION_META_KEY, SESSION_OPEN, SessionToolCtx,
};
use crate::tools::{
    ToolDescriptor, ToolRoute, dispatch_job_tool, dispatch_tool, job_call_waits,
    job_tool_descriptors, synthesise,
};

/// The tool surface every session of one process shares, built once.
///
/// Stateless http calls the service factory per POST, so nothing here may be
/// rebuilt per server.
pub(crate) struct Surface {
    /// The full tool list.
    pub(crate) tools: Vec<Tool>,
    /// tool-name → command route, for dispatching command tools.
    pub(crate) routes: BTreeMap<String, ToolRoute>,
    /// The set of job-control tool names (`job_list`/…), for dispatch routing.
    pub(crate) job_tools: HashSet<String>,
    /// The set of hand-written report-document tool names (`report_sections`/…).
    pub(crate) document_tools: HashSet<String>,
    /// The set of hand-written in-band transfer tool names (`get`/`put`).
    pub(crate) transfer_tools: HashSet<String>,
    /// The set of session-lifecycle tool names (`session_open`/…).
    pub(crate) session_tools: HashSet<String>,
    /// Names advertised with `readOnlyHint: true`, taken from the same
    /// descriptors that build [`tools`](Self::tools) so the classification and
    /// the hint cannot drift. A tool outside this set writes an `intent`
    /// record before it runs.
    pub(crate) read_only_tools: HashSet<String>,
}

impl Surface {
    /// Synthesises the full tool surface and the route map
    /// [`call_tool`](ServerHandler::call_tool) uses, narrowed to the profile.
    pub(crate) fn build(
        registry: &Registry,
        profile: &str,
        allow: &[String],
        deny: &[String],
    ) -> Arc<Self> {
        let (command_descriptors, mut routes) = synthesise(registry);
        let job_descriptors = job_tool_descriptors();
        let document_descriptors = crate::document_tools::document_tool_descriptors();
        let transfer_descriptors = crate::transfer_tools::transfer_tool_descriptors();
        let session_descriptors = crate::session_tools::session_tool_descriptors();
        let family_names = |descriptors: &[ToolDescriptor]| -> Vec<String> {
            descriptors.iter().map(|d| d.name.clone()).collect()
        };
        let job_names = family_names(&job_descriptors);
        let document_names = family_names(&document_descriptors);
        let transfer_names = family_names(&transfer_descriptors);
        let session_names = family_names(&session_descriptors);

        // Command tools + the four job tools + the report-document tools
        // + the in-band get/put transfer tools (their command forms are on
        // MCP_DENYLIST, which makes the same-name reuse here collision-free)
        // + the session-lifecycle tools.
        let mut descriptors: Vec<ToolDescriptor> = command_descriptors
            .into_iter()
            .chain(job_descriptors)
            .chain(document_descriptors)
            .chain(transfer_descriptors)
            .chain(session_descriptors)
            .collect();

        // Token-budget passes: slim every tool's JSON schema of redundant
        // boilerplate, then narrow the surface to the configured profile. `full`
        // with no allow/deny override is a no-op.
        for descriptor in &mut descriptors {
            descriptor.input_schema = crate::slim::slim_input_schema(&descriptor.input_schema);
        }
        let kept = crate::profiles::apply_profile(&mut descriptors, profile, allow, deny);
        let kept: HashSet<String> = kept.into_iter().collect();

        // Keep the dispatch views in lockstep with the (possibly filtered) tool
        // list so a profiled-out tool cannot still be called.
        routes.retain(|name, _| kept.contains(name));
        let kept_of = |names: Vec<String>| -> HashSet<String> {
            names.into_iter().filter(|n| kept.contains(n)).collect()
        };
        let job_tools = kept_of(job_names);
        let document_tools = kept_of(document_names);
        let transfer_tools = kept_of(transfer_names);
        let session_tools = kept_of(session_names);

        // From the post-profile descriptors, so membership is exactly what the
        // surface advertises — the pin `read_only_tools_match_advertised_hints`
        // holds the two together.
        let read_only_tools: HashSet<String> = descriptors
            .iter()
            .filter(|d| d.read_only)
            .map(|d| d.name.clone())
            .collect();

        // Served-only: the handlers never see `session`, so the descriptors
        // (and the strict argument checks built on them) stay without it.
        for descriptor in descriptors.iter_mut().filter(|d| d.name != SESSION_OPEN) {
            inject_session_property(&mut descriptor.input_schema);
        }
        let tools: Vec<Tool> = descriptors.iter().map(descriptor_to_tool).collect();

        Arc::new(Self {
            tools,
            routes,
            job_tools,
            document_tools,
            transfer_tools,
            session_tools,
            read_only_tools,
        })
    }
}

/// Adds the optional `session` handle argument to `schema`'s properties.
fn inject_session_property(schema: &mut Map<String, Value>) {
    let properties = schema
        .entry("properties")
        .or_insert_with(|| Value::Object(Map::new()));
    if let Value::Object(properties) = properties {
        properties.insert(
            SESSION_ARG.to_owned(),
            serde_json::json!({
                "type": "string",
                "description": "Handle from session_open."
            }),
        );
    }
}

/// A legacy HTTP connection's own session and the registry slot it holds.
struct Connection {
    session: Arc<McpSession>,
    /// Dropping it (when rmcp drops the server on session close, or the sweeper
    /// evicts the session) frees a `session_cap` slot.
    _guard: SessionGuard,
}

/// Which session a call runs against.
#[derive(Clone)]
enum SessionBinding {
    /// stdio and unit tests: the one session of the server.
    Fixed(Arc<McpSession>),
    /// http: the connection session minted by a legacy `initialize`, absent for
    /// a stateless request, which addresses a handle session instead. Behind an
    /// `Arc` so `McpServer` stays `Clone`.
    Registry {
        sessions: SessionRegistry,
        connection: Arc<OnceLock<Connection>>,
    },
}

/// The runtime-synthesised MCP server.
///
/// Holds the command [`Registry`], the shared `Surface` and the
/// `SessionBinding` that decides which [`McpSession`] a call dispatches
/// against. `McpSession` guards the underlying `Session` behind a mutex —
/// [`mtui_core::dispatch_argv`] needs `&mut Session` while `ServerHandler`'s
/// methods take `&self` — and owns the capture sink for a command's display
/// output.
#[derive(Clone)]
pub struct McpServer {
    registry: Arc<Registry>,
    surface: Arc<Surface>,
    binding: SessionBinding,
}

impl McpServer {
    /// Builds the server from a registry and the one session it serves.
    ///
    /// Synthesises the full tool surface once, plus the route map
    /// [`call_tool`](ServerHandler::call_tool) uses.
    #[must_use]
    pub fn new(registry: Arc<Registry>, session: Arc<McpSession>) -> Self {
        let surface = Surface::build(
            &registry,
            session.profile(),
            session.tools_allow(),
            session.tools_deny(),
        );
        Self {
            registry,
            surface,
            binding: SessionBinding::Fixed(session),
        }
    }

    /// A server bound to no session: the http service factory's product, cheap
    /// enough to build per request.
    pub(crate) fn unbound(
        registry: Arc<Registry>,
        surface: Arc<Surface>,
        sessions: SessionRegistry,
    ) -> Self {
        Self {
            registry,
            surface,
            binding: SessionBinding::Registry {
                sessions,
                connection: Arc::new(OnceLock::new()),
            },
        }
    }

    /// Binds an unbound server to a fresh connection session, as a legacy
    /// `initialize` does. A no-op when already bound.
    ///
    /// # Errors
    ///
    /// The registry's refusal when it already holds `session_cap` sessions.
    pub(crate) fn bind_connection(&self) -> io::Result<()> {
        let SessionBinding::Registry {
            sessions,
            connection,
        } = &self.binding
        else {
            return Ok(());
        };
        if connection.get().is_none() {
            let (session, guard) = sessions.mint_connection()?;
            let _ = connection.set(Connection {
                session,
                _guard: guard,
            });
        }
        Ok(())
    }

    /// The tools as served on the wire (with the injected `session` argument).
    #[doc(hidden)]
    #[must_use]
    pub fn served_tool_list(&self) -> Vec<Tool> {
        self.surface.tools.clone()
    }

    #[cfg(test)]
    pub(crate) fn test_session(&self) -> Arc<McpSession> {
        Arc::clone(self.implicit_session().expect("a bound server"))
    }

    /// The session every call of a stdio server, or of a bound http connection,
    /// runs against.
    fn implicit_session(&self) -> Option<&Arc<McpSession>> {
        match &self.binding {
            SessionBinding::Fixed(session) => Some(session),
            SessionBinding::Registry { connection, .. } => connection.get().map(|c| &c.session),
        }
    }

    /// Whether the server's shutdown has begun: the session's own flag on
    /// stdio, the registry's on http.
    fn shutting_down(&self) -> bool {
        match &self.binding {
            SessionBinding::Fixed(session) => session.is_shutting_down(),
            SessionBinding::Registry { sessions, .. } => sessions.is_shutting_down(),
        }
    }

    /// The registry tracking handle sessions; `None` on stdio.
    fn sessions(&self) -> Option<&SessionRegistry> {
        match &self.binding {
            SessionBinding::Fixed(_) => None,
            SessionBinding::Registry { sessions, .. } => Some(sessions),
        }
    }

    /// Resolves the session a call runs against, or the refusal to report.
    fn resolve_session(&self, name: &str, presented: Option<&str>) -> Result<Resolved, String> {
        let unknown = || {
            crate::instance_ids::unknown_handle(
                presented.unwrap_or_default(),
                mtui_core::Instance::current(),
            )
        };
        let existing = |session: &Arc<McpSession>| Resolved {
            session: Arc::clone(session),
            minted: false,
        };
        match (&self.binding, presented) {
            (SessionBinding::Fixed(session), None) => Ok(existing(session)),
            (SessionBinding::Fixed(session), Some(handle)) if session.handle_matches(handle) => {
                Ok(existing(session))
            }
            (SessionBinding::Fixed(_), Some(_)) => Err(unknown()),
            (SessionBinding::Registry { sessions, .. }, Some(handle)) => sessions
                .resolve(handle)
                .map(|session| Resolved {
                    session,
                    minted: false,
                })
                .ok_or_else(unknown),
            (
                SessionBinding::Registry {
                    sessions,
                    connection,
                },
                None,
            ) => {
                if let Some(connection) = connection.get() {
                    return Ok(existing(&connection.session));
                }
                if name == SESSION_OPEN {
                    return sessions
                        .mint_handle_session()
                        .map(|session| Resolved {
                            session,
                            minted: true,
                        })
                        .map_err(|err| err.to_string());
                }
                Err(format!(
                    "no session: call `session_open` and pass the handle as `session` \
                     (or in `_meta` under `{SESSION_META_KEY}`)"
                ))
            }
        }
    }
}

/// The session a call runs against.
struct Resolved {
    session: Arc<McpSession>,
    /// `session_open` minted it for this call.
    minted: bool,
}

/// Convert a transport-free [`ToolDescriptor`] into an `rmcp::model::Tool`,
/// carrying the conservative `readOnlyHint`.
fn descriptor_to_tool(descriptor: &ToolDescriptor) -> Tool {
    Tool::new(
        descriptor.name.clone(),
        descriptor.description.clone(),
        Arc::new(descriptor.input_schema.clone()),
    )
    .with_annotations(ToolAnnotations::new().read_only(descriptor.read_only))
}

fn outcome_of<T, E>(result: &Result<T, E>) -> crate::audit::AuditOutcome {
    use crate::audit::AuditOutcome;
    if result.is_ok() {
        AuditOutcome::Ok
    } else {
        AuditOutcome::Error
    }
}

/// Whether `result` is a refusal the client retries on: the call never ran
/// because the session or template was held. Captured next to the outcome,
/// before `render` consumes the typed error.
fn refused_of<T>(result: &Result<T, crate::session::McpCommandError>) -> bool {
    matches!(result, Err(err) if err.is_busy_refusal())
}

/// The `session` handle a call presents: the tool argument, which wins, else
/// the `_meta` key. Removed from `kwargs` so nothing downstream — dispatch,
/// strict argument checks, the audit record — ever sees it. `null` means none;
/// anything but a non-empty string is refused rather than matched against
/// nothing, which would also hide a valid `_meta` handle behind a bad argument.
fn take_presented_handle(
    kwargs: &mut Map<String, Value>,
    meta: &Map<String, Value>,
) -> Result<Option<String>, String> {
    let from_arg = kwargs.remove(SESSION_ARG);
    for (value, origin) in [
        (from_arg.as_ref(), "argument"),
        (meta.get(SESSION_META_KEY), "_meta key"),
    ] {
        match value {
            None | Some(Value::Null) => {}
            Some(Value::String(handle)) if !handle.is_empty() => return Ok(Some(handle.clone())),
            Some(_) => {
                return Err(format!(
                    "the `session` {origin} must be the non-empty string `session_open` returned"
                ));
            }
        }
    }
    Ok(None)
}

/// An `isError` tool result: the call was understood and refused.
fn refusal(message: String) -> CallToolResponse {
    CallToolResult::error(vec![ContentBlock::text(message)]).into()
}

/// The rmcp-backed [`ProgressSink`]: sends `notifications/progress` back to the
/// client for the in-flight tool call.
///
/// Built in [`call_tool`](ServerHandler::call_tool) from the request's cloned
/// [`Peer`] plus the client-supplied `progressToken`, so it exists only when the
/// client actually requested progress. It swallows transport failures: a flaky
/// client must never mask the command's result.
struct PeerProgressSink {
    peer: Peer<RoleServer>,
    token: ProgressToken,
}

impl ProgressSink for PeerProgressSink {
    fn report<'a>(
        &'a self,
        progress: f64,
        message: &'a str,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let param = ProgressNotificationParam::new(self.token.clone(), progress)
                .with_message(message.to_owned());
            if let Err(err) = self.peer.notify_progress(param).await {
                tracing::debug!("progress notification failed: {err}");
            }
        })
    }
}

/// The protocol revisions `initialize` and `server/discover` negotiate down to,
/// on every transport: everything this rmcp build knows up to 2026-07-28.
///
/// A 2026-07-28 request has no protocol session, so it addresses its
/// [`McpSession`] with an explicit handle (`session_open`); a legacy one keeps
/// the implicit per-connection session.
fn supported_versions() -> &'static [ProtocolVersion] {
    ProtocolVersion::known_up_to(&ProtocolVersion::V_2026_07_28)
}

impl ServerHandler for McpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("mtui-mcp", env!("CARGO_PKG_VERSION")))
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(supported_versions())
    }

    /// The legacy handshake: negotiates, then binds an http connection to its
    /// own session. A registry at its cap refuses here, so the client learns it
    /// before its first tool call.
    async fn initialize(
        &self,
        request: InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<InitializeResult, McpError> {
        let info = self.negotiate_initialize(&request)?;
        self.bind_connection()
            .map_err(|err| McpError::internal_error(err.to_string(), None))?;
        context.peer.set_peer_info(request);
        Ok(info)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        if let Some(session) = self.implicit_session() {
            session.touch();
        }
        Ok(ListToolsResult::with_all_items(self.surface.tools.clone()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let name = request.name.into_owned();
        let kwargs = request.arguments.unwrap_or_default();
        // W3C trace correlation (SEP-414): strict lowercase 55-byte
        // traceparent plus the bounded vendor tracestate, both read from the
        // canonical `context.meta` (the extensions-level `_meta` the service
        // loop moves in; the typed params `meta` stays empty on receive, so
        // `request.meta` would miss them). Absent (or invalid) otherwise.
        let traceparent = context.meta.get_traceparent();
        let tracestate = context.meta.get_tracestate();

        // Heartbeats keep a slow foreground call from timing the client out.
        // Only built when the client supplied a `progressToken`; job-control
        // tools get one only while parked on `wait_seconds`.
        let sink: Option<PeerProgressSink> =
            context
                .meta
                .get_progress_token()
                .map(|token| PeerProgressSink {
                    peer: context.peer.clone(),
                    token,
                });
        let sink = sink.as_ref().map(|s| s as &dyn ProgressSink);

        // rmcp runs each handler on a detached task: a panic escaping here
        // would leave the client waiting for a reply that never comes.
        crate::panic_guard::contain(Box::pin(self.call_resolved(
            &name,
            kwargs,
            &context.meta,
            sink,
            &context.ct,
            traceparent,
            tracestate,
        )))
        .await
        .unwrap_or_else(|panicked| {
            Ok(refusal(crate::panic_guard::panicked_text(
                &name, &panicked, None,
            )))
        })
    }
}

impl McpServer {
    /// Everything [`call_tool`](ServerHandler::call_tool) does once the request
    /// is unpacked: take the presented handle out of the arguments, resolve the
    /// session it addresses (or refuse), then dispatch audited.
    ///
    /// Tests drive this directly, since a real `RequestContext` needs a peer.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn call_resolved(
        &self,
        name: &str,
        mut kwargs: Map<String, Value>,
        meta: &Map<String, Value>,
        sink: Option<&dyn ProgressSink>,
        client_ct: &CancellationToken,
        traceparent: Option<&str>,
        tracestate: Option<&str>,
    ) -> Result<CallToolResponse, McpError> {
        if self.shutting_down() {
            return Ok(refusal(
                "server shutting down; the call was not started".to_owned(),
            ));
        }
        let presented = match take_presented_handle(&mut kwargs, meta) {
            Ok(presented) => presented,
            Err(message) => return Ok(refusal(message)),
        };
        let Resolved { session, minted } = match self.resolve_session(name, presented.as_deref()) {
            Ok(resolved) => resolved,
            Err(message) => return Ok(refusal(message)),
        };
        let handed_out = |result: &Result<CallToolResponse, McpError>| matches!(result, Ok(CallToolResponse::Complete(r)) if r.is_error != Some(true));
        session.touch();
        // A shutdown cancels the call as the client's own cancel would, and
        // still answers it.
        let call_ct = client_ct.child_token();
        let dispatch = Caller::tool(name).scope(self.dispatch_audited(
            &session,
            name,
            &kwargs,
            sink,
            &call_ct,
            traceparent,
            tracestate,
        ));
        tokio::pin!(dispatch);
        let result = tokio::select! {
            biased;
            result = &mut dispatch => result,
            () = session.shutdown_token().cancelled() => {
                call_ct.cancel();
                dispatch.await
            }
        };
        if let Some(sessions) = self.sessions() {
            if minted && !handed_out(&result) {
                // A session no client was given the handle of.
                sessions.close_handle(&session).await;
            } else if session.is_closed() && name != SESSION_CLOSE {
                // Closed while this call ran: it may have connected hosts since.
                sessions.close_late(&session);
            }
        }
        result
    }

    /// The audited dispatch behind [`call_tool`](ServerHandler::call_tool):
    /// the single chokepoint every tool call funnels through.
    ///
    /// With `[mcp] audit_log` set and/or the `OTEL_*` endpoint on, a tool the
    /// surface does not advertise `readOnlyHint` writes an `intent` record —
    /// fsynced — *before* it runs, and every call writes an outcome record
    /// (`call`, or `dispatch` for a backgrounded one) afterwards, failures and
    /// unknown tools included. The outcome record carries `intent: <seq>` when
    /// one was written.
    ///
    /// The refusal matrix, in one place:
    ///
    /// * intent write to the file fails → **refuse**; nothing ran, and no
    ///   record exists to say otherwise.
    /// * outcome write to the file fails → warn, append
    ///   [`audit_lost_notice`] to the reply, and return the executed result.
    ///   Discarding it would tell the client a refusal that did not happen.
    /// * either record's export fails → warn only. OTLP is secondary, so
    ///   OTLP-only mode never refuses anything.
    ///
    /// OTLP-only (endpoint set, `audit_log` unset) still builds the JSONL line
    /// in memory and uses it as the OTLP body. With neither sink this is
    /// dispatch verbatim.
    ///
    /// Every call except `call_log` is also kept in the session's in-memory
    /// call log.
    ///
    /// Tests drive this directly, since a real `RequestContext` needs a peer.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn dispatch_audited(
        &self,
        session: &Arc<McpSession>,
        name: &str,
        kwargs: &Map<String, Value>,
        sink: Option<&dyn ProgressSink>,
        client_ct: &CancellationToken,
        traceparent: Option<&str>,
        tracestate: Option<&str>,
    ) -> Result<CallToolResponse, McpError> {
        use crate::audit::{
            AuditEvent, AuditOutcome, record_header, refuse_error, sanitize_args, with_trace,
        };

        let start = std::time::Instant::now();
        let started_ms = crate::audit::now_millis();
        // Strict lowercase 55-byte traceparent when the client supplied one;
        // invalid values are ignored (no value is ever logged).
        let trace = traceparent.and_then(crate::otel::parse_traceparent);
        if traceparent.is_some() && trace.is_none() {
            tracing::debug!("ignoring invalid traceparent");
        }
        // Echoed as the record's `trace` only when it parsed.
        let traced = trace.is_some().then_some(traceparent).flatten();
        // Bounded vendor state: echoed as the record's `tracestate` only
        // when it validates (1..=512 bytes, `key=value` members, at most
        // 32); malformed or oversized values are dropped, never stored.
        // Like `trace` it is an untrusted correlation key only: no dispatch
        // or output effect.
        let traced_state = tracestate.and_then(crate::otel::parse_tracestate);
        if tracestate.is_some() && traced_state.is_none() {
            tracing::debug!("ignoring invalid tracestate");
        }
        let auditing = session.auditing();
        // The intent and outcome records carry the identical `args`, and
        // building them is not free — a `put` body is hashed — so sanitise once
        // per call rather than once per record.
        let args = auditing.then(|| sanitize_args(name, kwargs));

        // The intent record: a durable "this is about to run", fsynced before
        // it does. Every tool the surface does not advertise `readOnlyHint`
        // gets one, an unknown name included — an unclassified name is not
        // known to be harmless, and one rule beats a second allow-list to keep
        // in step. Read-only tools stay outcome-only, so a poll loop still
        // costs one record per call.
        //
        // A failed intent write is the only refusal left in this function, and
        // the one case where refusing is honest: nothing ran, and no record
        // claims otherwise.
        let mut intent_seq: Option<u64> = None;
        if auditing && !self.surface.read_only_tools.contains(name) {
            let seq = crate::audit::next_seq();
            let mut record = record_header(session, started_ms, seq, AuditEvent::Intent, name);
            record["args"] = serde_json::json!(args.clone());
            with_trace(&mut record, traced, traced_state);
            if let Some(audit) = session.audit_log()
                && let Err(err) = audit.append_async(record.clone()).await
            {
                return Err(refuse_error(&err));
            }
            session.export_best_effort(&record, name, kwargs, trace);
            intent_seq = Some(seq);
        }

        // Every arm below resolves to one audited outcome; the outcome record
        // is written once at the tail.
        let mut event = AuditEvent::Call;
        let mut scope = CallScope::None;
        let mut job_ids: Vec<String> = Vec::new();
        let mut upload: Option<Value> = None;
        // A document or transfer tool fills this once it resolved its template
        // (or chose its session) under its locks; outside the containment so a
        // panic after that keeps the scope in the outcome record. Always filled,
        // not only when auditing: the in-memory call log keys every call by it.
        let tool_scope = Some(ScopeSlot::new());

        // Contained so a panic outside the engine dispatch still gets its
        // outcome record and a reply.
        // Boxed: the branch futures are large enough to overflow a test
        // thread's stack once wrapped inline.
        let contained = crate::panic_guard::contain(Box::pin(async {
            let outcome: AuditOutcome;
            let mut refused = false;
            let result: Result<CallToolResponse, McpError>;
            // A job-control tool: poll/control the session's background-job table.
            if self.surface.job_tools.contains(name) {
                // A `wait_seconds` park holds no lock, so a plain drop on cancel
                // strands nothing; with a `progressToken` it also gets heartbeats.
                // A plain poll, `job_list` and `job_cancel` stay fast and unwrapped —
                // cancelling `job_cancel` makes no sense.
                if !job_call_waits(name, kwargs) {
                    let dispatched = dispatch_job_tool(session, name, kwargs, None).await;
                    outcome = outcome_of(&dispatched);
                    // Never a refusal of this call: a failed job's stderr is
                    // rendered verbatim and may itself start with `session busy`
                    // or `template busy` (the job's own verdict, not this poll's).
                    refused = false;
                    result = Ok(render(dispatched).into());
                } else {
                    match cancellable(dispatch_job_tool(session, name, kwargs, sink), client_ct)
                        .await
                    {
                        None => {
                            outcome = AuditOutcome::Error;
                            result = Err(cancelled_error(None));
                        }
                        Some(dispatched) => {
                            outcome = outcome_of(&dispatched);
                            refused = false;
                            result = Ok(render(dispatched).into());
                        }
                    }
                }
            }
            // A hand-written report-document or in-band transfer (get/put)
            // tool. The document tools touch no engine or host, so a plain drop
            // on cancel strands nothing: report_statistics_sync writes each
            // template and adopts the result on a spawned task, which a drop
            // does not split. A transfer holds only per-call locks.
            else if self.surface.document_tools.contains(name)
                || self.surface.transfer_tools.contains(name)
            {
                let is_document = self.surface.document_tools.contains(name);
                let dispatched = cancellable(
                    async {
                        if is_document {
                            crate::document_tools::dispatch_document_tool_scoped(
                                session,
                                name,
                                kwargs,
                                sink,
                                tool_scope.as_ref(),
                                Some(client_ct),
                            )
                            .await
                        } else {
                            crate::transfer_tools::dispatch_transfer_tool_scoped(
                                session,
                                name,
                                kwargs,
                                sink,
                                tool_scope.as_ref(),
                            )
                            .await
                        }
                    },
                    client_ct,
                )
                .await;
                match dispatched {
                    None => {
                        outcome = AuditOutcome::Error;
                        result = Err(cancelled_error(None));
                    }
                    Some(dispatched) => {
                        outcome = outcome_of(&dispatched);
                        refused = refused_of(&dispatched);
                        if auditing && !is_document && name == "put" {
                            upload = dispatched
                                .as_ref()
                                .ok()
                                .and_then(|v| v.get("source"))
                                .cloned();
                        }
                        result = Ok(render(dispatched.map(|v| v.to_string())).into());
                    }
                }
            }
            // A session-lifecycle tool: acts on the resolved session itself, never
            // on the engine or a host.
            else if self.surface.session_tools.contains(name) {
                let ctx = SessionToolCtx {
                    session,
                    sessions: self.sessions(),
                };
                let dispatched =
                    crate::session_tools::dispatch_session_tool(ctx, name, kwargs).await;
                outcome = outcome_of(&dispatched);
                refused = refused_of(&dispatched);
                result = Ok(render(dispatched.map(|v| v.to_string())).into());
            }
            // Dispatch through the shared engine. The one branch that can hold
            // `/var/lock/mtui.lock` on a real host, so a plain `cancellable` drop
            // would strand it: `dispatch_tool` gets the client's own token and runs
            // the two-stage cancel/abort/unlock sequence `job_cancel` uses.
            else if let Some(route) = self.surface.routes.get(name) {
                let dispatched = dispatch_tool(
                    &self.registry,
                    session,
                    route,
                    kwargs,
                    sink,
                    Some(client_ct),
                )
                .await;
                scope = dispatched.scope;
                match dispatched.outcome {
                    ToolOutcome::Completed(inner) => {
                        outcome = outcome_of(&inner);
                        refused = refused_of(&inner);
                        if !dispatched.jobs.is_empty() {
                            event = AuditEvent::Dispatch;
                            job_ids = dispatched.jobs;
                        }
                        result = Ok(render(inner).into());
                    }
                    ToolOutcome::Aborted(unlock) => {
                        outcome = AuditOutcome::Error;
                        result = Err(cancelled_error(Some(&unlock)));
                    }
                    ToolOutcome::Panicked(err) => {
                        outcome = AuditOutcome::Panic;
                        result = Ok(render(Err(err)).into());
                    }
                }
            }
            // Unknown / deny-listed name: no route was synthesised for it.
            else {
                outcome = AuditOutcome::UnknownTool;
                result = Err(McpError::method_not_found::<
                    rmcp::model::CallToolRequestMethod,
                >());
            }
            (outcome, refused, result)
        }))
        .await;
        if let Some(resolved) = tool_scope.and_then(ScopeSlot::into_inner) {
            scope = resolved;
        }
        let (outcome, refused, mut result) = contained.unwrap_or_else(|panicked| {
            (
                AuditOutcome::Panic,
                false,
                Ok(refusal(crate::panic_guard::panicked_text(
                    name, &panicked, None,
                ))),
            )
        });

        // `call_log` is not recorded, so polling it does not pollute the data.
        if name != "call_log" {
            let tool = if matches!(&outcome, crate::audit::AuditOutcome::UnknownTool) {
                "<unknown>".to_owned()
            } else {
                crate::audit::cap_len(name, crate::call_log::MAX_TOOL_NAME_LEN)
            };
            session.record_call_for(
                &scope,
                kwargs,
                refused,
                crate::call_log::CallEntry {
                    tool,
                    started_ms,
                    duration_ms: start.elapsed().as_millis() as u64,
                    queued_ms: Caller::current()
                        .queued
                        .load(std::sync::atomic::Ordering::Relaxed),
                    result_bytes: response_bytes_of(&result),
                    refused,
                    outcome: outcome.as_str(),
                    job_id: None,
                    terminal: false,
                },
                &job_ids,
            );
        }

        if auditing {
            // Minted here, after the intent record, so `intent < outcome` holds
            // per call and the file's order tracks `seq`.
            let seq = crate::audit::next_seq();
            let hosts = session.audit_hosts(&scope).await;
            let response_bytes = response_bytes_of(&result);
            let mut record = record_header(session, started_ms, seq, event, name);
            record["args"] = serde_json::json!(args);
            record["outcome"] = serde_json::json!(outcome.as_str());
            record["duration_ms"] = serde_json::json!(start.elapsed().as_millis() as u64);
            record["rrids"] = crate::audit::recorded_rrids(scope.rrids());
            record["hosts"] = serde_json::json!(hosts);
            if let Some(intent) = intent_seq {
                record["intent"] = serde_json::json!(intent);
            }
            if event == AuditEvent::Dispatch {
                let capped: Vec<String> =
                    job_ids.iter().map(|id| crate::audit::cap_str(id)).collect();
                record["job_ids"] = serde_json::json!(capped);
            }
            with_trace(&mut record, traced, traced_state);
            if let Some(bytes) = response_bytes {
                record["response_bytes"] = serde_json::json!(bytes);
            }
            if let Some(upload) = upload {
                record["upload"] = crate::audit::sanitize_value(upload);
            }
            // File first, seq order, off the worker via `spawn_blocking`. The
            // work is already done, so losing this record can no longer un-run
            // anything: warn, tell the client in band, and return what really
            // happened. A `warn!` alone would leave the client believing a
            // record exists that does not.
            let mut lost: Option<String> = None;
            if let Some(audit) = session.audit_log()
                && let Err(err) = audit.append_async(record.clone()).await
            {
                tracing::warn!(
                    seq,
                    tool = %mtui_types::sanitize::one_line(
                        &mtui_types::sanitize_text(name),
                        Some(crate::audit::MAX_AUDIT_STRING_LEN),
                    ),
                    error = %err,
                    "audit log: outcome record lost"
                );
                lost = Some(err.to_string());
            }
            // OTLP second, same seq and verbatim line.
            session.export_best_effort(&record, name, kwargs, trace);
            if let Some(reason) = lost {
                result = with_audit_notice(result, &reason);
            }
        }
        result
    }
}

/// The in-band notice appended to a reply whose outcome record could not be
/// written.
///
/// A `tracing::warn!` never reaches an MCP client, and an executed result must
/// never be thrown away to report a logging failure, so the client is told in
/// the reply itself. `reason` is an `io::Error`'s `Display`, which std builds
/// without the path.
fn audit_lost_notice(reason: &str) -> String {
    format!("[audit: outcome record lost ({reason})]")
}

/// Append [`audit_lost_notice`] to a result without changing its shape.
///
/// Always the **last** content block, so `content[0]` stays the verbatim
/// payload a `--json` tool's caller parses; `is_error` is untouched, and the
/// record's `response_bytes` is taken before this runs, so it sizes the payload
/// rather than the notice.
fn with_audit_notice(
    result: Result<CallToolResponse, McpError>,
    reason: &str,
) -> Result<CallToolResponse, McpError> {
    let notice = audit_lost_notice(reason);
    match result {
        Ok(CallToolResponse::Complete(mut completed)) => {
            completed.content.push(ContentBlock::text(notice));
            Ok(CallToolResponse::Complete(completed))
        }
        Ok(other) => Ok(other),
        Err(mut err) => {
            err.message = format!("{} {notice}", err.message).into();
            Err(err)
        }
    }
}

/// Sized response length for the `mtui.response_bytes` attribute: the summed
/// text-block bytes of a completed tool result, else nothing.
fn response_bytes_of(result: &Result<CallToolResponse, McpError>) -> Option<usize> {
    let Ok(CallToolResponse::Complete(completed)) = result else {
        return None;
    };
    let mut bytes = 0usize;
    let mut sized = false;
    for block in &completed.content {
        if let Some(text) = block.as_text() {
            bytes = bytes.saturating_add(text.text.len());
            sized = true;
        }
    }
    sized.then_some(bytes)
}

/// Races `fut` against the client's `notifications/cancelled` signal,
/// `biased` so a future that is already resolved is never starved by the
/// cancellation branch. Returns `None` when `ct` fires first.
///
/// An explicit client cancel fires it, and on stateless HTTP so does a dropped
/// response stream (`docs/src/mcp.md`).
/// The job-control branch is wrapped only for a `job_status`/`job_result` call
/// parked on `wait_seconds`.
///
/// For the document and transfer branches only: neither dispatches through the
/// engine, so dropping `fut` strands no `/var/lock/mtui.lock`. The
/// synthesised-command branch can hold it and routes through
/// [`McpSession::run_command_client_cancellable`](crate::session::McpSession::run_command_client_cancellable),
/// which cancels cooperatively, then force-aborts and releases the lock.
async fn cancellable<T>(fut: impl Future<Output = T>, ct: &CancellationToken) -> Option<T> {
    tokio::select! {
        biased;
        result = fut => Some(result),
        () = ct.cancelled() => None,
    }
}

/// The error returned in place of a cancelled call's result.
///
/// rmcp discards the response once the cancel notification arrives; an explicit
/// error beats a fabricated success.
///
/// `unlock` is `Some` only for a force-aborted synthesised command tool
/// ([`ToolOutcome::Aborted`]); its [`forced_abort_note`] is appended so the
/// client learns a host operation lock may have been left behind. The
/// document/transfer branches always pass `None`.
fn cancelled_error(unlock: Option<&AbortUnlock>) -> McpError {
    tracing::info!("MCP tool call cancelled by client notification");
    let message = match unlock {
        Some(unlock) => format!(
            "request cancelled by client ({})",
            forced_abort_note(unlock)
        ),
        None => "request cancelled by client".to_owned(),
    };
    McpError::internal_error(message, None)
}

/// Render a dispatch result into a [`CallToolResult`].
///
/// Success returns the captured (output-capped) stdout; failure returns an
/// error result whose text is the captured stdout followed by the error
/// summary, preserving any output produced before the failure.
fn render(result: Result<String, crate::session::McpCommandError>) -> CallToolResult {
    match result {
        Ok(text) => CallToolResult::success(vec![ContentBlock::text(text)]),
        Err(err) => CallToolResult::error(vec![ContentBlock::text(format!("{}{err}", err.stdout))]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::SessionRegistry;
    use crate::testkit::{PANIC_MARKER, Probe, registry_with, test_config};
    use mtui_config::Config;
    use mtui_core::register_all;
    use mtui_hosts::{HostsGroup, MockConnection, Target};
    use mtui_testreport::{ObsReport, TestReport};
    use mtui_types::RequestReviewID;
    use mtui_types::enums::TargetState;
    use serde_json::{Value, json};

    fn server_with(config: Config) -> McpServer {
        let registry = Arc::new(register_all());
        let session = McpSession::new(config);
        McpServer::new(registry, session)
    }

    fn tool_names(server: &McpServer) -> Vec<String> {
        server
            .surface
            .tools
            .iter()
            .map(|t| t.name.to_string())
            .collect()
    }

    #[test]
    fn deny_drift_is_warned_once_per_server() {
        let (_, logs) = crate::test_log::capture_logs_blocking(|| {
            McpServer::new(
                Arc::new(mtui_core::Registry::new()),
                McpSession::new(Config::default()),
            )
        });
        let hits = logs
            .lines()
            .filter(|l| l.starts_with("deny-list entries missing"))
            .count();
        assert_eq!(hits, 1, "one drift warning per server: {logs:?}");
    }

    #[test]
    fn full_profile_keeps_the_whole_surface() {
        // Full profile, no overrides: every tool present, routes in lockstep.
        let server = server_with(Config::default());
        let names = tool_names(&server);
        assert!(names.iter().any(|n| n == "run"));
        assert!(names.iter().any(|n| n == "set_log_level"));
        assert!(names.iter().any(|n| n == "job_list"));
        assert!(names.iter().any(|n| n == "report_sections"));
        assert!(!names.iter().any(|n| n == "shell"));
        assert!(server.surface.routes.contains_key("run"));
        assert!(!server.surface.routes.contains_key("shell"));
        assert!(server.surface.job_tools.contains("job_list"));
        assert!(server.surface.document_tools.contains("report_sections"));
    }

    #[test]
    fn core_profile_filters_tools_and_dispatch_views() {
        let mut config = Config::default();
        config.mcp_profile = "core".to_owned();
        let server = server_with(config);
        let names = tool_names(&server);

        // A non-core command is gone from the list *and* its route.
        assert!(names.iter().any(|n| n == "run"), "core tool kept");
        assert!(
            !names.iter().any(|n| n == "set_log_level"),
            "non-core tool removed from list"
        );
        assert!(server.surface.routes.contains_key("run"), "core route kept");
        assert!(
            !server.surface.routes.contains_key("set_log_level"),
            "non-core route pruned"
        );
        // Job and document tools are always core.
        assert!(server.surface.job_tools.contains("job_list"));
        assert!(
            server
                .surface
                .document_tools
                .contains("report_section_write")
        );
    }

    #[test]
    fn allow_and_deny_overrides_apply_at_construction() {
        let mut config = Config::default();
        config.mcp_profile = "core".to_owned();
        config.mcp_tools_allow = vec!["whoami".to_owned()]; // not in core
        config.mcp_tools_deny = vec!["run".to_owned()]; // in core
        let server = server_with(config);
        let names = tool_names(&server);

        assert!(names.iter().any(|n| n == "whoami"), "allow adds back");
        assert!(!names.iter().any(|n| n == "run"), "deny wins");
        assert!(
            !server.surface.routes.contains_key("run"),
            "denied route pruned"
        );
    }

    #[test]
    fn tools_allow_cannot_restore_shell() {
        let mut config = Config::default();
        config.mcp_profile = "core".to_owned();
        config.mcp_tools_allow = vec!["shell".to_owned()];
        let server = server_with(config);

        assert!(!tool_names(&server).iter().any(|n| n == "shell"));
        assert!(!server.surface.routes.contains_key("shell"));
    }

    /// #410: `config_set` is permanently denied — absent from the listing and
    /// from dispatch. `config_show` (the verification half) stays.
    #[test]
    fn config_set_is_absent_from_surface_and_dispatch() {
        let server = server_with(Config::default());
        let names = tool_names(&server);
        assert!(names.iter().any(|n| n == "config_show"));
        assert!(!names.iter().any(|n| n == "config_set"));
        assert!(server.surface.routes.contains_key("config_show"));
        assert!(!server.surface.routes.contains_key("config_set"));
    }

    /// #410: `tools_allow` cannot restore a never-synthesised tool — the
    /// allow-set only re-adds names the synthesis produced, so `config_set`
    /// stays absent from the wire list and refused at dispatch. This is the
    /// one dispatch-level pin for the refusal (as `method_not_found`,
    /// `-32601`, since no route was synthesised).
    #[tokio::test]
    async fn tools_allow_cannot_restore_config_set() {
        let mut config = Config::default();
        config.mcp_tools_allow = vec!["config_set".to_owned()];
        let server = server_with(config);

        assert!(!tool_names(&server).iter().any(|n| n == "config_set"));
        assert!(!server.surface.routes.contains_key("config_set"));

        let err = server
            .dispatch_audited(
                &server.test_session(),
                "config_set",
                &serde_json::json!({"attribute": "session_user", "value": "x"})
                    .as_object()
                    .cloned()
                    .expect("object"),
                None,
                &CancellationToken::new(),
                None,
                None,
            )
            .await
            .expect_err("denied tool is rejected");
        assert!(
            err.to_string().contains("-32601"),
            "method-not-found keeps its code: {err}"
        );
    }

    #[test]
    fn http_factory_server_denies_shell() {
        let registry = SessionRegistry::new(Arc::new(register_all()), Config::default());
        let server = registry.try_make_server().expect("http server");

        assert!(!tool_names(&server).iter().any(|n| n == "shell"));
        assert!(!server.surface.routes.contains_key("shell"));
    }

    #[test]
    fn every_transport_advertises_the_same_protocol_versions() {
        use rmcp::model::ProtocolVersion as V;
        let expected = [
            V::V_2024_11_05,
            V::V_2025_03_26,
            V::V_2025_06_18,
            V::V_2025_11_25,
            V::V_2026_07_28,
        ];
        let stdio = server_with(Config::default());
        let registry = SessionRegistry::new(Arc::new(register_all()), Config::default());
        let http = registry.front();
        assert_eq!(stdio.supported_protocol_versions().as_ref(), expected);
        assert_eq!(http.supported_protocol_versions().as_ref(), expected);
    }

    #[test]
    fn read_only_tools_match_advertised_hints() {
        // The intent record is written for every tool this set does not hold,
        // so the classification must be exactly the advertised `readOnlyHint`
        // — a drift either way silently changes what is recorded.
        // Anti-vacuity probes are per profile, since `core` serves neither
        // `whoami` nor `put`.
        for (profile, read_only, mutating) in [
            (
                "full",
                [
                    "list_hosts",
                    "job_status",
                    "whoami",
                    "get",
                    "report_issue_read",
                ],
                [
                    "run",
                    "job_cancel",
                    "put",
                    "unload",
                    "report_issue_write",
                    "report_new_issue_write",
                    "report_new_issue_delete",
                ],
            ),
            (
                "core",
                [
                    "list_hosts",
                    "job_status",
                    "show_log",
                    "report_section_read",
                    "report_sections",
                ],
                [
                    "run",
                    "job_cancel",
                    "update",
                    "report_issue_write",
                    "report_section_write",
                    "report_new_issue_write",
                    "report_new_issue_delete",
                ],
            ),
        ] {
            let mut config = Config::default();
            config.mcp_profile = profile.to_owned();
            let server = server_with(config);
            for tool in server.surface.tools.iter() {
                let hinted = tool
                    .annotations
                    .as_ref()
                    .and_then(|a| a.read_only_hint)
                    .unwrap_or(false);
                let name = tool.name.to_string();
                assert_eq!(
                    hinted,
                    server.surface.read_only_tools.contains(&name),
                    "{profile}/{name}: classification must follow the advertised hint"
                );
            }
            for name in read_only {
                assert!(
                    server.surface.read_only_tools.contains(name),
                    "{profile}: {name} is read-only"
                );
            }
            for name in mutating {
                assert!(
                    !server.surface.read_only_tools.contains(name),
                    "{profile}: {name} mutates"
                );
            }
        }
    }

    #[test]
    fn with_audit_notice_appends_to_an_error_message() {
        // Not an internal error, so "rebuild it as an internal error" cannot
        // pass: the notice annotates the failure the tool reported, and
        // relabelling a client's own bad request would be a second lie on top
        // of the lost record.
        let original = McpError::invalid_params("boom", None);
        let code = original.code;
        let notified = with_audit_notice(Err(original), "Is a directory (os error 21)")
            .expect_err("an error stays an error");
        assert_eq!(
            notified.message.as_ref(),
            "boom [audit: outcome record lost (Is a directory (os error 21))]"
        );
        assert_eq!(notified.code, code, "the error keeps its own code");
    }

    /// A `null` type anywhere: `{"type":"null"}` or `"null"` in a type array.
    fn has_null_arm(schema: &serde_json::Value) -> bool {
        use serde_json::Value;
        match schema {
            Value::Object(map) => {
                let null_type = match map.get("type") {
                    Some(Value::String(t)) => t == "null",
                    Some(Value::Array(types)) => types.iter().any(|t| t == "null"),
                    _ => false,
                };
                null_type || map.values().any(has_null_arm)
            }
            Value::Array(items) => items.iter().any(has_null_arm),
            _ => false,
        }
    }

    #[test]
    fn schemas_are_slimmed_on_the_wire() {
        // The slimming pass ran over the live surface.
        let server = server_with(Config::default());
        for tool in server.surface.tools.iter() {
            let blob = serde_json::to_string(&*tool.input_schema).unwrap();
            // A title keyword has a string value; a property named `title` an object.
            assert!(
                !blob.contains("\"title\":\""),
                "{} kept a title keyword",
                tool.name
            );
            assert!(
                !has_null_arm(&serde_json::Value::Object((*tool.input_schema).clone())),
                "{} kept a null arm",
                tool.name
            );
        }
    }

    /// The **forced** case of `notifications/cancelled` on a synthesised command
    /// tool: a body blocked mid host-op never observes the cooperative signal, so
    /// `run_command_client_cancellable` gives it `CANCEL_GRACE`, then force-aborts
    /// it, releasing the `CommandLock` rather than stranding it. Drives
    /// `McpSession` directly, since a real `RequestContext<RoleServer>` needs a
    /// live `Peer`; the `call_tool` wiring around it is covered by inspection.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn cancelling_a_dispatch_drops_the_future_and_releases_its_command_lock() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        use crate::session::DEFAULT_PROGRESS_INTERVAL;

        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();

        let session = McpSession::new(test_config());
        let registry = registry_with(Probe::stubborn("cancellable_probe", started_tx));

        let ct = CancellationToken::new();
        let call = tokio::spawn({
            let session = Arc::clone(&session);
            let registry = Arc::clone(&registry);
            let ct = ct.clone();
            async move {
                session
                    .run_command_client_cancellable(
                        &registry,
                        "cancellable_probe",
                        &[],
                        None,
                        DEFAULT_PROGRESS_INTERVAL,
                        &ct,
                        None,
                    )
                    .await
            }
        });

        started_rx.await.expect("probe body started");
        ct.cancel();

        let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), call)
            .await
            .expect("the forced sequence must return promptly, not hang on the parked body")
            .expect("spawned task did not panic");
        let ToolOutcome::Aborted(unlock) = outcome else {
            panic!("a body that never checks the seam must be force-aborted");
        };
        let err = cancelled_error(Some(&unlock));
        assert!(err.message.contains("forced abort"), "got: {}", err.message);

        // Dropping the parked probe's future releases the exclusive-path lock it
        // held, so a follow-up dispatch completes instead of queuing forever.
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            session.run_command(&registry, "whoami", &[]),
        )
        .await
        .expect("follow-up dispatch must not hang on a stranded lock")
        .expect("whoami succeeds");
        assert!(out.contains("testuser"), "got: {out}");
    }

    /// `notifications/cancelled` interrupts a parked `job_status` wait: the wait
    /// holds no lock, so the plain `cancellable` drop is the whole recovery.
    #[tokio::test]
    async fn client_cancel_interrupts_a_job_status_wait() {
        let session = McpSession::new(Config::default());
        let registry = registry_with(Probe::forever("endless_probe"));
        let job_id = session
            .start_job(registry, "endless_probe", Vec::new())
            .expect("start_job succeeds");

        let ct = CancellationToken::new();
        let kwargs = serde_json::json!({ "job_id": job_id, "wait_seconds": 60 })
            .as_object()
            .cloned()
            .expect("object");
        let call = tokio::spawn({
            let session = Arc::clone(&session);
            let ct = ct.clone();
            async move {
                cancellable(
                    dispatch_job_tool(&session, "job_status", &kwargs, None),
                    &ct,
                )
                .await
            }
        });
        // The spawned call is the only runnable task, so this parks it on the wait.
        tokio::task::yield_now().await;
        ct.cancel();

        let outcome = tokio::time::timeout(std::time::Duration::from_secs(2), call)
            .await
            .expect("a cancelled wait must return promptly, not run out its budget")
            .expect("spawned task did not panic");
        assert!(outcome.is_none(), "the cancel wins: {outcome:?}");
    }

    // ---------------------------------------------------------- audit log (#411)

    const AUDIT_RRID: &str = "SUSE:Maintenance:1:1";
    const AUDIT_HOST: &str = "audit-host";

    /// A server with `[mcp] audit_log` pointed at a temp file, plus the
    /// session and paths the assertions read back.
    fn audited_server() -> (
        McpServer,
        Arc<McpSession>,
        tempfile::TempDir,
        std::path::PathBuf,
    ) {
        audited_server_with(|_| {})
    }

    /// [`audited_server`] with `tweak` applied to the config first.
    fn audited_server_with(
        tweak: impl FnOnce(&mut Config),
    ) -> (
        McpServer,
        Arc<McpSession>,
        tempfile::TempDir,
        std::path::PathBuf,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("audit.jsonl");
        let mut config = test_config();
        config.mcp_audit_log = Some(path.clone());
        tweak(&mut config);
        let registry = Arc::new(register_all());
        let session = McpSession::new(config);
        let server = McpServer::new(registry, session.clone());
        (server, session, dir, path)
    }

    /// Load one template with one mock host and make it active.
    async fn seed_audit_host(session: &McpSession, mock: MockConnection) {
        let target = Target::with_connection(AUDIT_HOST, TargetState::Enabled, Box::new(mock));
        let mut guard = session.session().lock().await;
        let mut report = ObsReport::new(guard.config.clone());
        report.base_mut().rrid = Some(RequestReviewID::parse(AUDIT_RRID).expect("rrid"));
        report.base_mut().targets = HostsGroup::new(vec![target], false);
        guard.templates.add(Box::new(report));
        guard.templates.set_active(AUDIT_RRID);
    }

    /// Load one template with one mock host and a parsed fixture document,
    /// and make it active.
    async fn seed_audit_host_with_document(session: &McpSession) {
        let target = Target::with_connection(
            AUDIT_HOST,
            TargetState::Enabled,
            Box::new(MockConnection::new(AUDIT_HOST)),
        );
        let mut guard = session.session().lock().await;
        let mut report = ObsReport::new(guard.config.clone());
        report.base_mut().rrid = Some(RequestReviewID::parse(AUDIT_RRID).expect("rrid"));
        report.base_mut().document = Some(
            mtui_types::fixtures::MAINTENANCE_OBS
                .parse()
                .expect("fixture document parses"),
        );
        report.base_mut().targets = HostsGroup::new(vec![target], false);
        guard.templates.add(Box::new(report));
        guard.templates.set_active(AUDIT_RRID);
    }

    /// Drive the audited seam the way `call_tool` does (fresh token, no sink).
    async fn audited_call(
        server: &McpServer,
        tool: &str,
        kwargs: Value,
    ) -> Result<CallToolResponse, McpError> {
        server
            .dispatch_audited(
                &server.test_session(),
                tool,
                kwargs.as_object().expect("kwargs object"),
                None,
                &CancellationToken::new(),
                None,
                None,
            )
            .await
    }

    /// Loads `SUSE:Maintenance:2:2` beside whatever the session holds.
    async fn add_second_template(session: &McpSession) {
        let mut guard = session.session().lock().await;
        let mut report = ObsReport::new(guard.config.clone());
        report.base_mut().rrid =
            Some(RequestReviewID::parse("SUSE:Maintenance:2:2").expect("rrid"));
        guard.templates.add(Box::new(report));
    }

    /// Read back every audit record.
    fn audit_records(path: &std::path::Path) -> Vec<Value> {
        let text = std::fs::read_to_string(path).expect("sink readable");
        text.lines()
            .map(|line| serde_json::from_str(line).expect("one object per line"))
            .collect()
    }

    /// Unwrap the completed result: the audited seam never answers the
    /// input-required/task variants.
    fn complete_result(response: &CallToolResponse) -> &CallToolResult {
        match response {
            CallToolResponse::Complete(result) => result,
            _ => panic!("audited seam answers Complete, got: {response:?}"),
        }
    }

    /// The text payload of a completed tool response.
    fn response_text(response: &CallToolResponse) -> String {
        complete_result(response)
            .content
            .iter()
            .filter_map(|block| block.as_text().map(|t| t.text.to_string()))
            .collect::<Vec<_>>()
            .join("")
    }

    /// Poll the sink until `n` records land: a background job's terminal
    /// record is written by a spawned worker after the dispatch answered.
    async fn await_records(path: &std::path::Path, n: usize) -> Vec<Value> {
        for _ in 0..2000 {
            let records = audit_records(path);
            if records.len() >= n {
                return records;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("sink never reached {n} records");
    }

    /// The one record carrying `event`.
    ///
    /// Position is not a contract between a `dispatch` record and its job's
    /// `terminal` one: the worker's append races the dispatch's own, and a job
    /// that settles at once can win. A reader joins by `event` and `job_id`,
    /// so these tests do too.
    fn only_event<'a>(records: &'a [Value], event: &str) -> &'a Value {
        let mut hits = records.iter().filter(|r| r["event"] == json!(event));
        let hit = hits
            .next()
            .unwrap_or_else(|| panic!("no {event:?} record: {records:?}"));
        assert!(
            hits.next().is_none(),
            "exactly one {event:?} record: {records:?}"
        );
        hit
    }

    /// The one captured warning starting with `prefix`, in full.
    ///
    /// Selected by prefix rather than by position so an unrelated event cannot
    /// shift the pin, and required to be unique so a duplicated warning (the
    /// double-accounting shape) cannot pass.
    fn warn_line(logs: &str, prefix: &str) -> String {
        let mut hits = logs.lines().filter(|l| l.starts_with(prefix));
        let line = hits
            .next()
            .unwrap_or_else(|| panic!("no {prefix:?} warning was captured, got: {logs:?}"));
        assert!(
            hits.next().is_none(),
            "exactly one {prefix:?} warning: {logs:?}"
        );
        line.to_owned()
    }

    /// The crate's one capture: `#[tokio::test]` is single-threaded, so the
    /// dispatch's own events land on this thread.
    use crate::test_log::capture_logs;

    #[tokio::test]
    async fn audit_foreground_call_records_scope_and_outcome() {
        let (server, session, _dir, path) = audited_server();
        seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;

        let response = audited_call(&server, "list_hosts", json!({}))
            .await
            .expect("list_hosts succeeds");
        let text = response_text(&response);
        assert!(text.contains(AUDIT_HOST), "the call really ran: {text}");

        let records = audit_records(&path);
        assert_eq!(records.len(), 1, "one call, one record");
        let record = &records[0];
        assert_eq!(record["v"], json!(1));
        assert_eq!(record["event"], json!("call"));
        assert_eq!(record["tool"], json!("list_hosts"));
        assert_eq!(record["outcome"], json!("ok"));
        assert_eq!(record["session"], json!(session.id()));
        assert_eq!(record["rrids"], json!([AUDIT_RRID]));
        assert_eq!(record["hosts"], json!([AUDIT_HOST]));
        assert!(record["ts"].as_u64().unwrap_or(0) > 0);
        assert!(record["duration_ms"].as_u64().is_some());
    }

    #[tokio::test]
    async fn audit_principal_is_reserved_null_on_every_record() {
        let (server, session, _dir, path) = audited_server();
        seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;

        audited_call(&server, "list_hosts", json!({}))
            .await
            .expect("list_hosts succeeds");
        audited_call(
            &server,
            "run",
            json!({"command": ["true"], "background": true}),
        )
        .await
        .expect("background start answers");
        // `unload` is mutating (no `readOnlyHint`) and not deny-listed, so it
        // takes the intent path without depending on `config_set`.
        audited_call(&server, "unload", json!({"rrid": AUDIT_RRID}))
            .await
            .expect("unload succeeds");

        // Read-only call (1) + backgrounded run (intent + dispatch +
        // terminal) + mutating call (intent + outcome).
        let records = await_records(&path, 6).await;
        assert_eq!(records.len(), 6, "all three shapes recorded: {records:?}");
        for record in &records {
            assert_eq!(
                record.get("principal"),
                Some(&Value::Null),
                "reserved principal stays null: {record:?}"
            );
        }
        let mut events: Vec<&str> = records.iter().filter_map(|r| r["event"].as_str()).collect();
        events.sort_unstable();
        assert_eq!(
            events,
            vec!["call", "call", "dispatch", "intent", "intent", "terminal"],
            "every shape covered, none missing: {records:?}"
        );
    }

    #[tokio::test]
    async fn audit_principal_ignores_client_supplied_identity() {
        let (server, _session, _dir, path) = audited_server();
        // A caller-typed identity smuggled as tool arguments must never reach
        // the reserved field. The wire `_meta`/client-name channel is pinned
        // by the stdio round-trip test instead.
        audited_call(
            &server,
            "run",
            json!({
                "command": ["true"],
                "principal": "root",
                "_meta": {"principal": "root"},
            }),
        )
        .await
        .expect("rejected args still answer with a payload, not a protocol error");

        let records = audit_records(&path);
        assert_eq!(records.len(), 2, "intent + outcome: {records:?}");
        for record in &records {
            assert_eq!(
                record.get("principal"),
                Some(&Value::Null),
                "client input never populates principal: {record:?}"
            );
        }
        assert_eq!(records[1]["args"]["principal"], json!("root"));
        assert_eq!(records[1]["args"]["_meta"]["principal"], json!("root"));
    }

    #[tokio::test]
    async fn audit_failing_call_records_error() {
        let (server, _session, _dir, path) = audited_server();
        // Unknown RRID: the engine fails the call, but MCP still answers
        // Ok with an error payload — the failure lives in the record.
        audited_call(&server, "unload", json!({"rrid": "SUSE:Maintenance:9:9"}))
            .await
            .expect("failing calls answer with an error payload, not a protocol error");

        let records = audit_records(&path);
        assert_eq!(records.len(), 2, "a failing call still writes intent first");
        assert_eq!(records[0]["event"], json!("intent"));
        assert_eq!(records[1]["tool"], json!("unload"));
        assert_eq!(records[1]["outcome"], json!("error"));
        assert_eq!(records[1]["intent"], records[0]["seq"]);
    }

    #[tokio::test]
    async fn audit_unknown_tool_records_and_rejects() {
        let (server, _session, _dir, path) = audited_server();
        let err = audited_call(&server, "shell", json!({}))
            .await
            .expect_err("deny-listed tool is rejected");
        assert!(
            err.to_string().contains("-32601"),
            "method-not-found keeps its code: {err}"
        );

        // An unknown name is not known to be read-only, so it takes the same
        // intent path every unclassified tool does.
        let records = audit_records(&path);
        assert_eq!(records.len(), 2, "a refused call produces both records");
        assert_eq!(records[0]["event"], json!("intent"));
        assert_eq!(records[0]["tool"], json!("shell"));
        assert_eq!(records[1]["tool"], json!("shell"));
        assert_eq!(records[1]["outcome"], json!("unknown-tool"));
        assert_eq!(records[1]["intent"], records[0]["seq"]);
        assert_eq!(records[1]["rrids"], json!(Value::Array(vec![])));
        assert_eq!(records[1]["hosts"], json!(Value::Array(vec![])));
    }

    /// #410 denied `config_set` on this surface, so the secret-redaction seam
    /// is now pinned two ways: the pure `sanitize_args` shape in `audit.rs`,
    /// and here — a denied `config_set` call carrying a secret is refused as
    /// an unknown tool, and the secret never reaches the sink in any record.
    #[tokio::test]
    async fn audit_denied_config_set_records_unknown_tool_and_leaves_no_trace() {
        let (server, _session, _dir, path) = audited_server();
        let secret = "audit-secret-token-6f5e4d3c";
        let err = audited_call(
            &server,
            "config_set",
            json!({"attribute": "gitea_token", "value": secret}),
        )
        .await
        .expect_err("denied tool is rejected");
        assert!(
            err.to_string().contains("-32601"),
            "method-not-found keeps its code: {err}"
        );

        let raw = std::fs::read_to_string(&path).expect("sink readable");
        assert!(
            !raw.contains(secret),
            "secret value must be unrepresentable in the record"
        );
        let records = audit_records(&path);
        assert_eq!(records.len(), 2, "a refused call produces both records");
        assert_eq!(records[0]["event"], json!("intent"));
        assert_eq!(records[0]["tool"], json!("config_set"));
        assert_eq!(records[1]["tool"], json!("config_set"));
        assert_eq!(records[1]["outcome"], json!("unknown-tool"));
        assert_eq!(records[1]["intent"], records[0]["seq"]);
    }

    #[tokio::test]
    async fn audit_background_run_writes_joinable_dispatch_and_terminal_records() {
        let (server, session, _dir, path) = audited_server();
        seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;

        audited_call(
            &server,
            "run",
            json!({"command": ["true"], "background": true}),
        )
        .await
        .expect("background start answers");
        let jobs = session.job_list();
        assert_eq!(jobs.len(), 1, "one background job started");
        let job_id = jobs[0].id.clone();

        let records = await_records(&path, 3).await;
        assert_eq!(
            records.len(),
            3,
            "intent + dispatch + terminal, nothing else"
        );
        let intent = only_event(&records, "intent");
        assert_eq!(intent["tool"], json!("run"));
        let dispatch = only_event(&records, "dispatch");
        assert_eq!(dispatch["tool"], json!("run"));
        assert!(
            intent["seq"].as_u64() < dispatch["seq"].as_u64(),
            "the intent is minted first: {records:?}"
        );
        assert_eq!(dispatch["outcome"], json!("ok"));
        assert_eq!(dispatch["job_ids"], json!([job_id]));
        assert_eq!(dispatch["rrids"], json!([AUDIT_RRID]));
        assert_eq!(dispatch["hosts"], json!([AUDIT_HOST]));
        assert_eq!(dispatch["intent"], intent["seq"]);
        let terminal = only_event(&records, "terminal");
        assert_eq!(terminal["tool"], json!("run"));
        assert_eq!(terminal["job_id"], json!(job_id));
        assert_eq!(terminal["job_state"], json!("done"));
        assert_eq!(terminal["outcome"], json!("ok"));
        assert_eq!(terminal["session"], dispatch["session"]);
        assert_eq!(terminal["rrids"], json!([AUDIT_RRID]));
        assert!(
            terminal.get("args").is_none(),
            "terminal carries no args: {terminal}"
        );
        assert!(
            terminal.get("intent").is_none(),
            "a terminal record joins by job_id, not by intent: {terminal}"
        );
    }

    /// The review-hold override is on the record. Mutation caught: the audit's
    /// argument sanitiser dropping the key.
    #[tokio::test]
    async fn audit_records_the_review_hold_override() {
        let (server, session, _dir, path) = audited_server();
        seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;

        let _ = audited_call(
            &server,
            "install",
            json!({"allow_unassigned": true, "package": ["pkg-a"]}),
        )
        .await;

        let records = audit_records(&path);
        let intent = only_event(&records, "intent");
        let outcome = only_event(&records, "call");
        assert_eq!(intent["args"]["allow_unassigned"], json!(true), "{intent}");
        assert_eq!(
            outcome["args"]["allow_unassigned"],
            json!(true),
            "{outcome}"
        );
    }

    #[tokio::test]
    async fn audit_background_failure_writes_a_failed_terminal_record() {
        let (server, session, _dir, path) = audited_server();
        seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;

        // `update` against a bare seeded report cannot proceed: the job fails,
        // and the terminal record must still join to its dispatch.
        audited_call(&server, "update", json!({"background": true}))
            .await
            .expect("background start answers");
        let jobs = session.job_list();
        assert_eq!(jobs.len(), 1, "one background job started");
        let job_id = jobs[0].id.clone();

        let records = await_records(&path, 3).await;
        assert_eq!(
            records.len(),
            3,
            "intent + dispatch + terminal, nothing else"
        );
        let intent = only_event(&records, "intent");
        let dispatch = only_event(&records, "dispatch");
        assert_eq!(dispatch["intent"], intent["seq"]);
        assert_eq!(dispatch["job_ids"], json!([job_id]));
        let terminal = only_event(&records, "terminal");
        assert_eq!(terminal["job_id"], json!(job_id));
        assert_eq!(terminal["job_state"], json!("failed"));
        assert_eq!(terminal["outcome"], json!("error"));
    }

    #[tokio::test]
    async fn audit_cancelled_job_writes_a_cancelled_terminal_record() {
        let (server, session, _dir, path) = audited_server();
        let mock =
            MockConnection::new(AUDIT_HOST).with_run_delay(std::time::Duration::from_secs(3));
        let probe = mock.clone();
        seed_audit_host(&session, mock).await;

        audited_call(
            &server,
            "run",
            json!({"command": ["true"], "background": true}),
        )
        .await
        .expect("background start answers");
        let jobs = session.job_list();
        assert_eq!(jobs.len(), 1, "one background job started");
        let job_id = jobs[0].id.clone();

        // Gate the cancel on the worker reaching the delayed command: the
        // claim then provably lands mid-flight, never on an already-done job.
        let mut saw_command = false;
        for _ in 0..2000 {
            if !probe.commands().is_empty() {
                saw_command = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(saw_command, "worker reached the host command");

        audited_call(&server, "job_cancel", json!({"job_id": job_id}))
            .await
            .expect("cancel answers");
        // Five records: the run's intent and dispatch, the cancel's intent, the
        // run's terminal — written by the cancel path, which owns it once
        // claimed, so it precedes the cancel call's own record in the file —
        // and the job_cancel outcome. `ts` still orders them causally.
        let records = await_records(&path, 5).await;
        assert_eq!(records.len(), 5, "no duplicate terminal record");
        assert_eq!(records[0]["event"], json!("intent"));
        assert_eq!(records[0]["tool"], json!("run"));
        assert_eq!(records[1]["event"], json!("dispatch"));
        assert_eq!(records[1]["intent"], records[0]["seq"]);
        assert_eq!(records[2]["event"], json!("intent"));
        assert_eq!(records[2]["tool"], json!("job_cancel"));
        assert_eq!(records[4]["tool"], json!("job_cancel"));
        assert_eq!(records[4]["outcome"], json!("ok"));
        assert_eq!(records[4]["intent"], records[2]["seq"]);
        let terminal = &records[3];
        assert_eq!(terminal["event"], json!("terminal"));
        assert_eq!(terminal["job_id"], json!(job_id));
        assert_eq!(terminal["job_state"], json!("cancelled"));
        assert_eq!(terminal["outcome"], json!("error"));
        assert!(terminal["ts"].as_u64() >= records[0]["ts"].as_u64());
    }

    #[tokio::test]
    async fn audit_unwritable_sink_refuses_before_dispatch() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = test_config();
        // A directory as the sink path: every open fails, so the intent write
        // refuses the call before anything runs.
        config.mcp_audit_log = Some(dir.path().to_path_buf());
        let registry = Arc::new(register_all());
        let session = McpSession::new(config);
        let server = McpServer::new(registry, session.clone());

        // The refusal is the intent write failing, so it only applies to a
        // tool that is not advertised read-only.
        assert!(
            !server.surface.read_only_tools.contains("run"),
            "run mutates"
        );
        let err = audited_call(
            &server,
            "run",
            json!({"command": ["true"], "background": true}),
        )
        .await
        .expect_err("unwritable sink refuses the call");
        assert!(
            err.to_string().contains("audit log unavailable"),
            "refusal names the sink: {err}"
        );
        assert!(
            session.job_list().is_empty(),
            "refused before dispatch: no job was started"
        );
        assert_eq!(
            std::fs::read_dir(dir.path()).expect("sink dir").count(),
            0,
            "a refused call leaves no record: there is nowhere to put one"
        );
    }

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn audit_read_only_call_runs_with_an_unwritable_sink() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        // A read-only tool writes no intent record, so an unwritable sink can
        // only cost its outcome record — never the call.
        async fn whoami(audit: Option<std::path::PathBuf>) -> (CallToolResult, String) {
            let mut config = test_config();
            config.mcp_audit_log = audit;
            let registry = Arc::new(register_all());
            let session = McpSession::new(config);
            let server = McpServer::new(registry, session);
            assert!(server.surface.read_only_tools.contains("whoami"));
            let (response, logs) = capture_logs(audited_call(&server, "whoami", json!({}))).await;
            let response = response.expect("a read-only call is never refused for the sink");
            (complete_result(&response).clone(), logs)
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let (plain, _) = whoami(None).await;
        let (logged, logs) = whoami(Some(dir.path().to_path_buf())).await;

        assert_eq!(logged.content.len(), 2, "payload plus the notice");
        assert_eq!(
            logged.content[0], plain.content[0],
            "the payload block stays byte-identical to the unaudited reply"
        );
        let notice = logged.content[1]
            .as_text()
            .expect("the notice is a text block")
            .text
            .to_string();
        assert!(
            notice.starts_with("[audit: outcome record lost ("),
            "got: {notice}"
        );
        assert!(notice.ends_with(")]"), "got: {notice}");
        assert!(
            !notice.contains(dir.path().to_str().expect("utf-8 tempdir")),
            "the notice carries no path: {notice}"
        );
        assert!(
            !logs.contains(dir.path().to_str().expect("utf-8 tempdir")),
            "neither does the warning: {logs}"
        );
    }

    /// Breaks the sink from inside the dispatch: moves the live sink aside and
    /// plants a directory in its place, so the outcome append fails on the real
    /// I/O path between the intent record and the outcome one — with no test
    /// hook in production code.
    struct SinkBreaker {
        name: &'static str,
        path: std::path::PathBuf,
        moved: std::path::PathBuf,
    }

    #[async_trait::async_trait]
    impl mtui_core::Command for SinkBreaker {
        fn name(&self) -> &'static str {
            self.name
        }
        fn scope(&self) -> mtui_core::Scope {
            mtui_core::Scope::Fanout
        }
        async fn call(
            &self,
            _session: &mut mtui_core::Session,
            _args: &clap::ArgMatches,
        ) -> mtui_core::CommandResult {
            std::fs::rename(&self.path, &self.moved).expect("move the sink aside");
            std::fs::create_dir(&self.path).expect("plant a directory in its place");
            Ok(())
        }
    }

    #[tokio::test]
    async fn audit_outcome_write_failure_returns_the_result_with_a_notice() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("audit.jsonl");
        let moved = dir.path().join("audit.moved.jsonl");
        let mut config = test_config();
        config.mcp_audit_log = Some(path.clone());
        let mut registry = register_all();
        registry.register(Arc::new(SinkBreaker {
            name: "sink_breaker",
            path: path.clone(),
            moved: moved.clone(),
        }));
        let session = McpSession::new(config);
        let server = McpServer::new(Arc::new(registry), session);

        let (response, logs) = capture_logs(audited_call(&server, "sink_breaker", json!({}))).await;
        let response = response.expect("an executed call is never reported as refused");
        let content = &complete_result(&response).content;
        assert_eq!(content.len(), 2, "payload plus the notice");
        let notice = content[1]
            .as_text()
            .expect("the notice is a text block")
            .text
            .to_string();
        assert!(
            notice.starts_with("[audit: outcome record lost ("),
            "got: {notice}"
        );
        assert!(notice.ends_with(")]"), "got: {notice}");
        let dir_path = dir.path().to_str().expect("utf-8 tempdir");
        assert!(
            !notice.contains(dir_path),
            "the notice carries no path: {notice}"
        );

        let intent = audit_records(&moved);
        assert_eq!(intent.len(), 1, "the intent record landed before dispatch");
        assert_eq!(intent[0]["event"], json!("intent"));
        assert_eq!(intent[0]["tool"], json!("sink_breaker"));
        assert!(path.is_dir(), "the breaker really broke the sink");

        // Pinned whole around the two varying tokens: the process-global `seq`
        // and the platform's own errno text.
        let line = warn_line(&logs, "audit log: outcome record lost");
        let (head, _reason) = line
            .split_once(" error=")
            .unwrap_or_else(|| panic!("warn line shape: {line:?}"));
        let seq = head
            .strip_prefix("audit log: outcome record lost seq=")
            .and_then(|rest| rest.strip_suffix(" tool=sink_breaker"))
            .unwrap_or_else(|| panic!("warn line shape: {line:?}"));
        assert!(seq.parse::<u64>().is_ok(), "seq is the join key: {seq:?}");
        assert!(
            !line.contains(dir_path),
            "the warning carries no path: {line}"
        );
    }

    /// The warning's `tool` is one clean, masked and bounded line.
    #[tokio::test]
    async fn audit_lost_warning_cleans_the_tool_name() {
        let cap = crate::audit::MAX_AUDIT_STRING_LEN;
        let hostile = "a\nb\u{1b}[2Jc\u{202e}d https://alice:s3cret\u{1b}[m@h.example/ ";
        let shown = "a bcd https://***@h.example/ ";
        let long: &'static str = format!("{hostile}{}", "x".repeat(cap)).leak();
        let long_shown = format!("{shown}{}…[truncated]", "x".repeat(cap - shown.len()));
        for (name, want) in [(hostile, shown.to_owned()), (long, long_shown)] {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join("audit.jsonl");
            let mut config = test_config();
            config.mcp_audit_log = Some(path.clone());
            let mut registry = register_all();
            registry.register(Arc::new(SinkBreaker {
                name,
                path,
                moved: dir.path().join("audit.moved.jsonl"),
            }));
            let server = McpServer::new(Arc::new(registry), McpSession::new(config));

            let (_, logs) = capture_logs(audited_call(&server, name, json!({}))).await;

            let (_, tool) = logs
                .split_once("audit log: outcome record lost seq=")
                .and_then(|(_, rest)| rest.split_once(" tool="))
                .unwrap_or_else(|| panic!("no warning: {logs:?}"));
            let (tool, _) = tool.split_once(" error=").expect("an error field");
            assert_eq!(tool, want);
        }
    }

    #[tokio::test]
    async fn audit_intent_and_outcome_pair_by_seq() {
        let (server, session, _dir, path) = audited_server();
        seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;
        // A mutating call that really runs: `unload` of the seeded template.
        audited_call(&server, "unload", json!({"rrid": AUDIT_RRID}))
            .await
            .expect("unload answers");

        let records = audit_records(&path);
        assert_eq!(
            records.len(),
            2,
            "a mutating call writes intent then outcome"
        );
        let (intent, call) = (&records[0], &records[1]);
        assert_eq!(intent["event"], json!("intent"));
        assert_eq!(call["event"], json!("call"));
        assert_eq!(call["intent"], intent["seq"], "the pair joins by seq");
        assert!(
            intent["seq"].as_u64() < call["seq"].as_u64(),
            "intent precedes its outcome: {intent} / {call}"
        );
        assert_eq!(intent["ts"], call["ts"], "both stamp the call's arrival");
        assert_eq!(intent["tool"], json!("unload"));
        assert_eq!(intent["session"], call["session"]);
        assert_eq!(intent["args"]["rrid"], json!(AUDIT_RRID));
        assert_eq!(call["args"]["rrid"], json!(AUDIT_RRID));
        for absent in ["outcome", "duration_ms", "response_bytes", "rrids", "hosts"] {
            assert!(
                intent.get(absent).is_none(),
                "an intent record carries no {absent}: {intent}"
            );
        }

        // A read-only tool writes the outcome record alone, with no `intent`.
        audited_call(&server, "list_hosts", json!({}))
            .await
            .expect("list_hosts succeeds");
        let records = audit_records(&path);
        assert_eq!(records.len(), 3, "one more record, not two");
        assert_eq!(records[2]["event"], json!("call"));
        assert_eq!(records[2]["tool"], json!("list_hosts"));
        assert!(
            records[2].get("intent").is_none(),
            "a read-only call has no intent record to point at: {}",
            records[2]
        );
    }

    /// Register a never-finishing command and start it as a background job, so
    /// a `job_status` wait has something to park on.
    fn start_endless_job(session: &Arc<McpSession>) -> String {
        // Session-level, so the worker dispatches on a fork and does not hold
        // the canonical session mutex for the life of the job — which the
        // outcome record's `audit_hosts` needs to take.
        let registry = registry_with(Probe::forever("endless_audit_probe").session_level());
        session
            .start_job(registry, "endless_audit_probe", Vec::new())
            .expect("start_job succeeds")
    }

    #[tokio::test]
    async fn audit_plain_job_poll_writes_one_outcome_record() {
        // The job branch answers a plain poll without the cancellable wrapper.
        // It must still fall through to the record rather than returning early,
        // or a poll loop would be the one dispatch path with no audit trail.
        let (server, session, _dir, path) = audited_server();
        assert!(
            server.surface.read_only_tools.contains("job_status"),
            "job_status is advertised read-only, which is what makes one record right"
        );
        let job_id = start_endless_job(&session);

        audited_call(&server, "job_status", json!({ "job_id": job_id }))
            .await
            .expect("a plain poll answers");

        let records = audit_records(&path);
        assert_eq!(records.len(), 1, "one record per poll: {records:?}");
        assert_eq!(records[0]["event"], json!("call"));
        assert_eq!(records[0]["tool"], json!("job_status"));
        assert_eq!(records[0]["outcome"], json!("ok"));
        assert!(
            records[0].get("intent").is_none(),
            "a read-only tool writes no intent record: {}",
            records[0]
        );
    }

    #[tokio::test]
    async fn audit_cancelled_job_wait_still_writes_its_outcome_record() {
        // A client-cancelled park is the one arm that answers with an error it
        // did not get from the tool. It is still a call that happened, so it is
        // still recorded — and still without an intent, since `job_status` is
        // read-only however long it parked.
        let (server, session, _dir, path) = audited_server();
        let job_id = start_endless_job(&session);
        let ct = CancellationToken::new();
        let kwargs = json!({ "job_id": job_id, "wait_seconds": 60 });

        let dispatch = server.dispatch_audited(
            &session,
            "job_status",
            kwargs.as_object().expect("kwargs object"),
            None,
            &ct,
            None,
            None,
        );
        let cancel = async {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            ct.cancel();
        };
        let (result, ()) = tokio::join!(dispatch, cancel);
        result.expect_err("the cancel wins the park");

        let records = audit_records(&path);
        assert_eq!(
            records.len(),
            1,
            "one record for the cancelled wait: {records:?}"
        );
        assert_eq!(records[0]["event"], json!("call"));
        assert_eq!(records[0]["tool"], json!("job_status"));
        assert_eq!(records[0]["outcome"], json!("error"));
        assert!(
            records[0].get("intent").is_none(),
            "still read-only: {}",
            records[0]
        );
    }
    /// Every arm of the dispatch lands in the session's call log, without audit
    /// configured: a template-scoped document call under its template, a
    /// session-level call and an unknown tool unscoped. Kills a recording
    /// gated on `auditing`, and a scope slot filled only then (the document
    /// call names no `template`, so it would land unscoped).
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn every_call_lands_in_the_call_log() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let session = McpSession::new(test_config());
        seed_audit_host_with_document(&session).await;
        let server = McpServer::new(Arc::new(register_all()), session.clone());

        audited_call(&server, "whoami", json!({}))
            .await
            .expect("whoami answers");
        audited_call(&server, "report_sections", json!({}))
            .await
            .expect("the document tool resolves the one loaded template");
        audited_call(&server, "no_such_tool", json!({}))
            .await
            .expect_err("an unknown tool is refused");

        let doc = session.call_log_view(Some(AUDIT_RRID), false, 0, 100);
        let calls = doc["templates"][0]["calls"].as_array().expect("calls");
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(calls[0]["tool"], "report_sections");
        assert_eq!(calls[0]["outcome"], "ok");
        assert_eq!(calls[0]["refused"], false);
        assert!(
            calls[0]["result_bytes"].as_u64().unwrap_or(0) > 0,
            "{calls:?}"
        );

        let unscoped = session.call_log_view(Some(""), false, 0, 100);
        let calls = unscoped["templates"][0]["calls"].as_array().expect("calls");
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert_eq!(calls[0]["tool"], "whoami");
        assert_eq!(calls[1]["tool"], "<unknown>");
        assert_eq!(calls[1]["outcome"], "unknown-tool");
        assert!(calls[1]["result_bytes"].is_null(), "{calls:?}");
    }

    /// A `session busy` refusal is logged as refused: the entry lands under
    /// the `template` kwarg even though the refused call resolved no scope.
    /// Kills a `refused` captured after `render`, and a busy call dropped
    /// because its scope is empty.
    #[tokio::test(start_paused = true)]
    async fn a_busy_refusal_is_logged_as_refused() {
        let session = McpSession::new(test_config());
        seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;
        let registry = registry_with(Probe::forever("park_probe").session_level());
        let ids = session
            .start_jobs(Arc::clone(&registry), "park_probe", Vec::new())
            .await
            .expect("start_jobs succeeds");
        for _ in 0..400 {
            let holding = session.lock_view().as_array().is_some_and(|rows| {
                rows.iter()
                    .any(|r| r["job"] == ids[0].as_str() && r["state"] == "holding")
            });
            if holding {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let server = McpServer::new(registry, session.clone());

        let response = server
            .dispatch_audited(
                &session,
                "regenerate",
                &json!({"template": AUDIT_RRID})
                    .as_object()
                    .cloned()
                    .expect("object"),
                None,
                &CancellationToken::new(),
                None,
                None,
            )
            .await
            .expect("a refusal is a result, not a transport error");
        assert!(
            response_text(&response).contains("session busy: background jobs hold the session"),
            "{}",
            response_text(&response)
        );

        let ring = session.call_log_view(Some(AUDIT_RRID), false, 0, 100);
        let calls = ring["templates"][0]["calls"].as_array().expect("calls");
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(calls[0]["tool"], "regenerate");
        assert_eq!(calls[0]["refused"], true);
        assert_eq!(calls[0]["outcome"], "error");
        session.job_cancel(&ids[0]).await.expect("cancel answers");
    }

    /// The `queued_ms` of `tool`'s calls under `template`, oldest first.
    fn queued_of(session: &McpSession, template: &str, tool: &str) -> Vec<Value> {
        session.call_log_view(Some(template), false, 0, 100)["templates"][0]["calls"]
            .as_array()
            .expect("calls")
            .iter()
            .filter(|c| c["tool"] == tool)
            .map(|c| c["queued_ms"].clone())
            .collect()
    }

    /// Yields until a lock request waits on a template lock.
    async fn until_waiting_template(session: &McpSession) {
        while !session
            .lock_view()
            .as_array()
            .is_some_and(|rows| rows.iter().any(|r| r["state"] == "waiting_template"))
        {
            tokio::task::yield_now().await;
        }
    }

    /// Kills: a hard-coded `queued_ms`, a counter not shared by the clones of
    /// the call's `Caller`, and a wait measured on the wall clock.
    #[tokio::test(start_paused = true)]
    async fn a_call_queued_behind_a_held_template_records_its_wait() {
        let session = McpSession::new(test_config());
        seed_audit_host_with_document(&session).await;
        let server = McpServer::new(Arc::new(register_all()), session.clone());
        let held = session.scoped_lock(Some(AUDIT_RRID)).await;

        let call = Caller::tool("report_sections").scope(audited_call(
            &server,
            "report_sections",
            json!({}),
        ));
        let lander = async {
            until_waiting_template(&session).await;
            tokio::time::advance(std::time::Duration::from_millis(1500)).await;
            drop(held);
        };
        let (response, ()) = tokio::join!(call, lander);
        response.expect("answered");

        assert_eq!(
            queued_of(&session, AUDIT_RRID, "report_sections"),
            [json!(1500)]
        );
        let summary = session.call_log_view(Some(AUDIT_RRID), true, 0, 100);
        assert_eq!(
            summary["templates"][0]["by_tool"]["report_sections"]["queued_ms"],
            1500
        );
    }

    /// Kills: a wait measured to the end of the call rather than to the hold.
    #[tokio::test(start_paused = true)]
    async fn an_uncontended_slow_call_records_no_wait() {
        let session = McpSession::new(test_config());
        let registry = registry_with(
            Probe::timed("slow_probe", std::time::Duration::from_secs(5)).session_level(),
        );
        let server = McpServer::new(registry, session.clone());

        Caller::tool("slow_probe")
            .scope(audited_call(&server, "slow_probe", json!({})))
            .await
            .expect("answered");

        assert_eq!(queued_of(&session, "", "slow_probe"), [json!(0)]);
    }

    /// A call refused after waiting out the exclusive budget records that
    /// wait. Kills: a request dropped before `Holding` never counted.
    #[tokio::test(start_paused = true)]
    async fn a_refusal_records_its_wait() {
        let session = McpSession::new(test_config());
        seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;
        let server = McpServer::new(Arc::new(register_all()), session.clone());
        let _held = session.scoped_lock(Some(AUDIT_RRID)).await;

        let response = Caller::tool("regenerate")
            .scope(audited_call(
                &server,
                "regenerate",
                json!({"template": AUDIT_RRID}),
            ))
            .await
            .expect("a refusal is a result");
        assert!(
            response_text(&response).contains("session busy: no exclusive hold"),
            "{}",
            response_text(&response)
        );

        let calls = session.call_log_view(Some(AUDIT_RRID), false, 0, 100);
        let call = &calls["templates"][0]["calls"][0];
        assert_eq!(call["refused"], true, "{call}");
        assert_eq!(
            call["queued_ms"],
            crate::lock_board::GATE_EXCLUSIVE_WAIT.as_millis() as u64,
            "{call}"
        );
    }

    /// A job's terminal entry carries its worker's wait, under `jobs` too.
    /// Kills: the job reading a counter other than its worker's.
    #[tokio::test(start_paused = true)]
    async fn a_queued_job_records_its_wait_on_its_terminal_entry() {
        let session = McpSession::new(test_config());
        seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;
        let registry = registry_with(Probe::timed(
            "slow_probe",
            std::time::Duration::from_secs(1),
        ));
        let held = session.scoped_lock(Some(AUDIT_RRID)).await;
        let ids = session
            .start_jobs(registry, "slow_probe", Vec::new())
            .await
            .expect("start_jobs succeeds");
        until_waiting_template(&session).await;
        tokio::time::advance(std::time::Duration::from_millis(2000)).await;
        drop(held);
        session
            .job_status_wait(&ids[0], std::time::Duration::from_secs(60))
            .await
            .expect("known job");
        let terminal = loop {
            let calls = session.call_log_view(Some(AUDIT_RRID), false, 0, 100);
            if let Some(t) = calls["templates"][0]["calls"]
                .as_array()
                .and_then(|c| c.iter().find(|c| c["terminal"] == true).cloned())
            {
                break t;
            }
            tokio::task::yield_now().await;
        };
        assert_eq!(terminal["queued_ms"], 2000, "{terminal}");
        let summary = session.call_log_view(Some(AUDIT_RRID), true, 0, 100);
        assert_eq!(
            summary["templates"][0]["by_tool"]["slow_probe"]["jobs"]["queued_ms"],
            2000
        );
    }

    /// A job cancelled while still queued behind a held template records the
    /// wait it was in, up to the forced abort that ends it. Kills: a `0` or a
    /// pre-stop read in `stop_job`.
    #[tokio::test(start_paused = true)]
    async fn a_job_cancelled_while_queued_records_its_wait() {
        let session = McpSession::new(test_config());
        seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;
        let registry = registry_with(Probe::timed(
            "slow_probe",
            std::time::Duration::from_secs(1),
        ));
        let held = session.scoped_lock(Some(AUDIT_RRID)).await;
        let ids = session
            .start_jobs(registry, "slow_probe", Vec::new())
            .await
            .expect("start_jobs succeeds");
        until_waiting_template(&session).await;
        tokio::time::advance(std::time::Duration::from_millis(2000)).await;
        session.job_cancel(&ids[0]).await.expect("cancel answers");
        drop(held);

        // It never ran, so its terminal entry is filed under no template.
        let waited = 2000 + crate::session::CANCEL_GRACE.as_millis() as u64;
        let calls = session.call_log_view(Some(""), false, 0, 100);
        let terminal = &calls["templates"][0]["calls"][0];
        assert_eq!(terminal["terminal"], true, "{terminal}");
        assert_eq!(terminal["outcome"], "error", "{terminal}");
        assert_eq!(terminal["queued_ms"], waited, "{terminal}");
        let summary = session.call_log_view(Some(""), true, 0, 100);
        assert_eq!(
            summary["templates"][0]["by_tool"]["slow_probe"]["jobs"]["queued_ms"],
            waited
        );
    }

    /// A cancel that waits for its job's template lock before the release
    /// records that wait. Kills: a cancel task without the call's `Caller`.
    #[tokio::test(start_paused = true)]
    async fn a_job_cancel_queued_behind_a_held_template_records_its_wait() {
        let session = McpSession::new(test_config());
        seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;
        let registry = registry_with(Probe::timed(
            "slow_probe",
            std::time::Duration::from_secs(1),
        ));
        let server = McpServer::new(Arc::clone(&registry), session.clone());
        let held = session.scoped_lock(Some(AUDIT_RRID)).await;
        let ids = session
            .start_jobs(registry, "slow_probe", Vec::new())
            .await
            .expect("start_jobs succeeds");
        until_waiting_template(&session).await;

        let call = Caller::tool("job_cancel").scope(audited_call(
            &server,
            "job_cancel",
            json!({"job_id": ids[0]}),
        ));
        let lander = async {
            let waiting = |rows: &Value| {
                rows.as_array().is_some_and(|rows| {
                    rows.iter()
                        .any(|r| r["tool"] == "job_cancel" && r["state"] == "waiting_template")
                })
            };
            for _ in 0..5000 {
                if waiting(&session.lock_view()) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
            tokio::time::advance(std::time::Duration::from_millis(1500)).await;
            drop(held);
        };
        let (response, ()) = tokio::join!(call, lander);
        response.expect("answered");

        let waited = queued_of(&session, "", "job_cancel");
        assert_eq!(waited.len(), 1, "{waited:?}");
        // The lander polls each millisecond, so it may see the wait 1 ms late.
        let waited = waited[0].as_u64().expect("a number");
        assert!((1500..=1502).contains(&waited), "{waited}");
    }

    /// A panic in a cancel is answered and recorded as any call's. Kills: a
    /// panic lost with the task the cancel runs on.
    #[tokio::test]
    async fn a_job_cancel_that_panics_is_reported_as_a_panic() {
        let (server, session, _dir, path) = audited_server();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let registry = registry_with(Probe::stubborn("stubborn_probe", started_tx));
        let job_id = session
            .start_job(registry, "stubborn_probe", Vec::new())
            .expect("job starts");
        started_rx.await.expect("probe parks its worker");
        crate::panic_guard::arm_task_trip(crate::session::STOP_TASK);

        let response = audited_call(&server, "job_cancel", json!({"job_id": job_id}))
            .await
            .expect("a panicked call is answered");

        assert_eq!(complete_result(&response).is_error, Some(true));
        let text = response_text(&response);
        assert!(
            text.starts_with("internal error: `job_cancel` panicked at crates/mtui-mcp/src/")
                && text.contains("Check the hosts with `list_locks`"),
            "{text}"
        );
        assert!(!text.contains(PANIC_MARKER), "{text}");
        let records = audit_records(&path);
        assert_eq!(only_event(&records, "call")["outcome"], json!("panic"));
    }

    /// A background job whose template scope does not resolve is refused
    /// before any job is minted; an explicit `all_templates` fan-out is not.
    /// Kills a refusal after minting, one that skips the ambiguous case, and
    /// one that also refuses `all_templates`.
    #[tokio::test]
    async fn a_background_job_whose_scope_does_not_resolve_is_refused() {
        let session = McpSession::new(test_config());
        seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;
        let server = McpServer::new(Arc::new(register_all()), session.clone());

        let response = audited_call(
            &server,
            "run",
            json!({"background": true, "command": ["true"], "template": "SUSE:Maintenance:2:2"}),
        )
        .await
        .expect("a refusal is a result");
        let text = response_text(&response);
        assert!(
            text.contains(
                "not started: template SUSE:Maintenance:2:2 is not loaded; load it, or pass \
                 template=<a loaded RRID>"
            ),
            "{text}"
        );
        assert!(session.job_list().is_empty(), "no job minted");

        {
            let mut guard = session.session().lock().await;
            let mut report = ObsReport::new(guard.config.clone());
            report.base_mut().rrid =
                Some(RequestReviewID::parse("SUSE:Maintenance:2:2").expect("rrid"));
            guard.templates.add(Box::new(report));
        }
        let response = audited_call(
            &server,
            "run",
            json!({"background": true, "command": ["true"]}),
        )
        .await
        .expect("a refusal is a result");
        let text = response_text(&response);
        assert!(
            text.contains(
                "not started: several templates are loaded and `run` acts on one template; \
                 pass template=<RRID>, or all_templates=true for every one"
            ),
            "{text}"
        );
        assert!(session.job_list().is_empty(), "no job minted");

        audited_call(
            &server,
            "run",
            json!({"background": true, "command": ["true"], "all_templates": true}),
        )
        .await
        .expect("background start answers");
        assert_eq!(session.job_list().len(), 2, "one job per template");
    }

    /// A command that fans out on its own starts one job per loaded template
    /// in the background. Kills the ambiguity refusal applied to every command.
    #[tokio::test]
    async fn a_background_fanout_command_is_not_refused_while_several_are_loaded() {
        let session = McpSession::new(test_config());
        seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;
        {
            let mut guard = session.session().lock().await;
            let mut report = ObsReport::new(guard.config.clone());
            report.base_mut().rrid =
                Some(RequestReviewID::parse("SUSE:Maintenance:2:2").expect("rrid"));
            guard.templates.add(Box::new(report));
        }
        let server = McpServer::new(Arc::new(register_all()), session.clone());

        let response = audited_call(&server, "check_hosts", json!({"background": true}))
            .await
            .expect("background start answers");
        let text = response_text(&response);
        assert!(!text.contains("not started"), "{text}");
        assert_eq!(session.job_list().len(), 2, "one job per template: {text}");
    }

    /// Kills exempting a canonical-session command from the refusal, and refusing a named `rrid`.
    #[tokio::test]
    async fn a_background_regenerate_whose_scope_does_not_resolve_is_refused() {
        let session = McpSession::new(test_config());
        seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;
        let server = McpServer::new(Arc::new(register_all()), session.clone());

        let response = audited_call(
            &server,
            "regenerate",
            json!({"background": true, "template": "SUSE:Maintenance:2:2"}),
        )
        .await
        .expect("a refusal is a result");
        assert_eq!(
            response_text(&response),
            "command failed (exit_code=1): not started: template SUSE:Maintenance:2:2 is not \
             loaded; load it, or pass template=<a loaded RRID>"
        );
        assert!(session.job_list().is_empty(), "no job minted");

        add_second_template(&session).await;
        let response = audited_call(&server, "regenerate", json!({"background": true}))
            .await
            .expect("a refusal is a result");
        assert_eq!(
            response_text(&response),
            "command failed (exit_code=1): not started: several templates are loaded and \
             `regenerate` acts on one template; pass template=<RRID>"
        );
        assert!(session.job_list().is_empty(), "no job minted");

        audited_call(
            &server,
            "regenerate",
            json!({"background": true, "rrid": "not-an-rrid"}),
        )
        .await
        .expect("background start answers");
        let jobs = session.job_list();
        assert_eq!(jobs.len(), 1, "a named rrid starts a job");
        let err = session
            .job_result_wait(&jobs[0].id, std::time::Duration::from_secs(10))
            .await
            .expect_err("the job fails on its rrid");
        assert!(err.stderr.contains("invalid RRID"), "{err:?}");
    }

    /// Kills offering `all_templates` to a pinned call, and minting a job that fails on the pin.
    #[tokio::test]
    async fn a_background_call_pinned_to_one_template_is_refused_before_any_job() {
        let session = McpSession::new(test_config());
        seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;
        add_second_template(&session).await;
        let server = McpServer::new(Arc::new(register_all()), session.clone());

        for all in [None, Some(false)] {
            let mut kwargs = json!({"background": true, "json": true});
            if let Some(all) = all {
                kwargs["all_templates"] = json!(all);
            }
            let response = audited_call(&server, "check_hosts", kwargs)
                .await
                .expect("a refusal is a result");
            assert_eq!(
                response_text(&response),
                "command failed (exit_code=1): not started: several templates are loaded and \
                 `check_hosts` acts on one template; pass template=<RRID>",
                "{all:?}"
            );
        }
        let response = audited_call(
            &server,
            "check_hosts",
            json!({"background": true, "json": true, "all_templates": true}),
        )
        .await
        .expect("a refusal is a result");
        assert_eq!(
            response_text(&response),
            "command failed (exit_code=1): not started: json reports one template; drop \
             all_templates and pick one with template=<RRID>"
        );
        assert!(session.job_list().is_empty(), "no job minted");

        audited_call(
            &server,
            "check_hosts",
            json!({"background": true, "all_templates": true}),
        )
        .await
        .expect("background start answers");
        assert_eq!(session.job_list().len(), 2, "one job per template");
    }

    /// Kills minting a job that fails on its revision pin, and refusing a call that names its template.
    #[tokio::test]
    async fn a_background_request_review_with_a_revision_starts_only_for_a_named_template() {
        let session = McpSession::new(test_config());
        seed_audit_host_with_document(&session).await;
        add_second_template(&session).await;
        let server = McpServer::new(Arc::new(register_all()), session.clone());

        for (all, expected) in [
            (
                Some(true),
                "command failed (exit_code=1): not started: if_revision names one template's \
                 document; drop all_templates and pick one with template=<RRID>",
            ),
            (
                Some(false),
                "command failed (exit_code=1): not started: several templates are loaded and \
                 `request_review` acts on one template; pass template=<RRID>",
            ),
            (
                None,
                "command failed (exit_code=1): not started: several templates are loaded and \
                 `request_review` acts on one template; pass template=<RRID>",
            ),
        ] {
            let mut kwargs = json!({"background": true, "if_revision": "r000000000000"});
            if let Some(all) = all {
                kwargs["all_templates"] = json!(all);
            }
            let response = audited_call(&server, "request_review", kwargs)
                .await
                .expect("a refusal is a result");
            assert_eq!(response_text(&response), expected, "{all:?}");
        }
        assert!(session.job_list().is_empty(), "no job minted");

        audited_call(
            &server,
            "request_review",
            json!({"background": true, "if_revision": "r000000000000", "template": AUDIT_RRID}),
        )
        .await
        .expect("background start answers");
        let jobs = session.job_list();
        assert_eq!(jobs.len(), 1, "the revision is checked by the job");
        let err = session
            .job_result_wait(&jobs[0].id, std::time::Duration::from_secs(10))
            .await
            .expect_err("the job fails on its revision");
        assert!(
            err.stderr
                .contains("the report changed since you read it (revision r000000000000,"),
            "{err:?}"
        );
    }

    /// A `session busy` refusal times a holding job from when it took the
    /// gate. Kills timing it from when its request was filed.
    #[tokio::test(start_paused = true)]
    async fn a_busy_refusal_names_how_long_the_job_has_held_the_session() {
        let session = McpSession::new(test_config());
        seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;
        let registry = registry_with(Probe::forever("park_probe").session_level());
        let held = session.exclusive_lock().await.expect("the gate is free");
        let ids = session
            .start_jobs(Arc::clone(&registry), "park_probe", Vec::new())
            .await
            .expect("start_jobs succeeds");
        let state_is = |state: &str| {
            session.lock_view().as_array().is_some_and(|rows| {
                rows.iter()
                    .any(|r| r["job"] == ids[0].as_str() && r["state"] == state)
            })
        };
        while !state_is("waiting_gate") {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(std::time::Duration::from_secs(300)).await;
        drop(held);
        while !state_is("holding") {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(std::time::Duration::from_secs(697)).await;
        let server = McpServer::new(registry, session.clone());

        let response = audited_call(&server, "regenerate", json!({"template": AUDIT_RRID}))
            .await
            .expect("a refusal is a result");
        let text = response_text(&response);
        assert!(
            text.contains(&format!(
                "session busy: background jobs hold the session: park_probe (job {}, holding 697s)",
                ids[0]
            )),
            "{text}"
        );
        session.job_cancel(&ids[0]).await.expect("cancel answers");
    }

    /// A background dispatch on one template is not a fan-out: `mint_jobs`
    /// mints one id, so the stamped path runs with one key. Kills a
    /// hard-coded `fanout` on that path.
    #[tokio::test]
    async fn single_template_background_dispatch_is_not_a_fanout() {
        let session = McpSession::new(test_config());
        seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;
        let server = McpServer::new(Arc::new(register_all()), session.clone());

        audited_call(
            &server,
            "run",
            json!({"background": true, "command": ["true"]}),
        )
        .await
        .expect("background start answers");

        let ring = session.call_log_view(Some(AUDIT_RRID), false, 0, 100);
        let calls = ring["templates"][0]["calls"].as_array().expect("calls");
        let dispatch = calls
            .iter()
            .find(|c| c.get("terminal").is_none())
            .expect("dispatch entry");
        assert!(dispatch["job_id"].is_string(), "{dispatch}");
        assert!(dispatch.get("fanout").is_none(), "{dispatch}");
        let summary = session.call_log_view(Some(AUDIT_RRID), true, 0, 100);
        assert_eq!(summary["templates"][0]["by_tool"]["run"]["fanout"], 0);
    }

    /// A fan-out background dispatch stamps each ring with its own job id:
    /// `mint_jobs` mints one job per template in RRID order, and the tail
    /// zips ids to keys. Kills stamping `job_ids.first()` on every ring.
    #[tokio::test]
    async fn fanout_background_dispatch_stamps_each_ring_its_own_job() {
        let session = McpSession::new(test_config());
        seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;
        {
            let target = Target::with_connection(
                "audit-host-2",
                TargetState::Enabled,
                Box::new(MockConnection::new("audit-host-2")),
            );
            let mut guard = session.session().lock().await;
            let mut report = ObsReport::new(guard.config.clone());
            report.base_mut().rrid =
                Some(RequestReviewID::parse("SUSE:Maintenance:2:2").expect("rrid"));
            report.base_mut().targets = HostsGroup::new(vec![target], false);
            guard.templates.add(Box::new(report));
        }
        let server = McpServer::new(Arc::new(register_all()), session.clone());

        audited_call(
            &server,
            "run",
            json!({"background": true, "command": ["true"], "all_templates": true}),
        )
        .await
        .expect("fan-out background start answers");

        for (rrid, token, n) in [
            (AUDIT_RRID, "SUSE_Maintenance_1_1", 1),
            ("SUSE:Maintenance:2:2", "SUSE_Maintenance_2_2", 2),
        ] {
            let ring = session.call_log_view(Some(rrid), false, 0, 100);
            let calls = ring["templates"][0]["calls"].as_array().expect("calls");
            let dispatch = calls
                .iter()
                .find(|c| c.get("terminal").is_none())
                .expect("dispatch entry");
            let id = dispatch["job_id"].as_str().expect("job id");
            assert!(
                id.contains(&format!("run-{token}-{n}.")),
                "{rrid}: dispatch entry carries its own job, got {id}"
            );
            assert_eq!(
                dispatch["fanout"], true,
                "{rrid}: the per-job copy marks the fan-out"
            );
        }
        let summary = session.call_log_view(Some(AUDIT_RRID), true, 0, 100);
        assert_eq!(summary["templates"][0]["by_tool"]["run"]["fanout"], 1);
    }

    /// A job poll rendering a failed job's stderr verbatim is not a refusal
    /// of the poll — even when that stderr starts with `template busy` (the
    /// job's own verdict). Kills `refused` captured from the job arm.
    #[tokio::test]
    async fn job_poll_of_a_busy_failed_job_is_not_a_refusal() {
        use clap::ArgMatches;
        use mtui_core::{Command, CommandResult, Scope};

        struct BusyFail;
        #[async_trait::async_trait]
        impl Command for BusyFail {
            fn name(&self) -> &'static str {
                "busy_fail_probe"
            }
            fn scope(&self) -> Scope {
                Scope::Single
            }
            fn reads_resolved_report(&self) -> bool {
                false
            }
            async fn call(
                &self,
                _session: &mut mtui_core::Session,
                _args: &ArgMatches,
            ) -> CommandResult {
                Err(mtui_core::CommandError::TemplateBusy(
                    "SUSE:Maintenance:9:9".to_owned(),
                ))
            }
        }

        let session = McpSession::new(test_config());
        let registry = registry_with(BusyFail);
        let job_id = session
            .start_job(registry, "busy_fail_probe", Vec::new())
            .expect("job starts");
        let server = McpServer::new(Arc::new(register_all()), session.clone());

        for _ in 0..2000 {
            let response = audited_call(&server, "job_result", json!({"job_id": job_id}))
                .await
                .expect("poll answers");
            let text = response_text(&response);
            if !text.contains("still running") {
                assert!(
                    text.contains("template busy: SUSE:Maintenance:9:9"),
                    "{text}"
                );
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let ring = session.call_log_view(Some(""), false, 0, 100);
        let polls: Vec<&serde_json::Value> = ring["templates"][0]["calls"]
            .as_array()
            .expect("calls")
            .iter()
            .filter(|c| c["tool"] == "job_result")
            .collect();
        assert!(!polls.is_empty(), "polls are logged");
        assert!(
            polls.iter().all(|c| c["refused"] == false),
            "no poll of a failed job is a refusal: {polls:?}"
        );
    }

    /// A background worker refused before it ran records its terminal entry
    /// as refused: a parked session-level job holds the gate shared, so the
    /// exclusive `regenerate` worker is refused `session busy` at once. Kills
    /// the hard-coded `refused: false` terminal entry.
    #[tokio::test(start_paused = true)]
    async fn busy_worker_terminal_entry_is_refused() {
        let session = McpSession::new(test_config());
        seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;
        let registry = registry_with(Probe::forever("park_probe").session_level());
        let ids = session
            .start_jobs(Arc::clone(&registry), "park_probe", Vec::new())
            .await
            .expect("start_jobs succeeds");
        for _ in 0..400 {
            let holding = session.lock_view().as_array().is_some_and(|rows| {
                rows.iter()
                    .any(|r| r["job"] == ids[0].as_str() && r["state"] == "holding")
            });
            if holding {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let server = McpServer::new(registry, session.clone());

        audited_call(
            &server,
            "regenerate",
            json!({"background": true, "template": AUDIT_RRID}),
        )
        .await
        .expect("background start answers");
        let jobs = session.job_list();
        assert_eq!(jobs.len(), 2, "parked plus refused");
        let refused_id = jobs
            .iter()
            .find(|j| j.id != ids[0])
            .expect("the refused job")
            .id
            .clone();

        for _ in 0..2000 {
            let view = session.call_log_view(Some(""), false, 0, 100);
            let found = view["templates"][0]["calls"]
                .as_array()
                .expect("calls")
                .iter()
                .any(|c| c["job_id"] == refused_id && c["terminal"] == true);
            if found {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let view = session.call_log_view(Some(""), false, 0, 100);
        let terminal = view["templates"][0]["calls"]
            .as_array()
            .expect("calls")
            .iter()
            .find(|c| c["job_id"] == refused_id && c["terminal"] == true)
            .expect("terminal entry");
        assert_eq!(terminal["tool"], "regenerate");
        assert_eq!(terminal["refused"], true);
        assert_eq!(terminal["outcome"], "error");
        session.job_cancel(&ids[0]).await.expect("cancel answers");
    }

    /// A refused `regenerate` that names no template must not panic the argv
    /// target reader: `auto` is not one of its clap args (debug builds panic
    /// on the id mismatch; release builds reach the `kernel` bool flag and
    /// panic on the type). Kills `get_one` on a foreign id.
    #[tokio::test(start_paused = true)]
    async fn refused_regenerate_without_argv_target_does_not_panic() {
        async fn refused_regenerate(
            session: &Arc<McpSession>,
            server: &McpServer,
            kwargs: serde_json::Value,
        ) -> String {
            let response = server
                .dispatch_audited(
                    session,
                    "regenerate",
                    kwargs.as_object().expect("kwargs object"),
                    None,
                    &CancellationToken::new(),
                    None,
                    None,
                )
                .await
                .expect("a refusal is a result, not a transport error");
            let text = response_text(&response);
            assert!(
                text.contains("session busy: background jobs hold the session"),
                "{text}"
            );
            text
        }

        let session = McpSession::new(test_config());
        seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;
        let registry = registry_with(Probe::forever("park_probe").session_level());
        let ids = session
            .start_jobs(Arc::clone(&registry), "park_probe", Vec::new())
            .await
            .expect("start_jobs succeeds");
        for _ in 0..400 {
            let holding = session.lock_view().as_array().is_some_and(|rows| {
                rows.iter()
                    .any(|r| r["job"] == ids[0].as_str() && r["state"] == "holding")
            });
            if holding {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let server = McpServer::new(registry, session.clone());

        // No argv target at all, and a bool flag: neither may panic the
        // target reader, and neither opens a ring.
        refused_regenerate(&session, &server, json!({})).await;
        refused_regenerate(&session, &server, json!({"kernel": true})).await;
        let unscoped = session.call_log_view(Some(""), false, 0, 100);
        let calls = unscoped["templates"][0]["calls"].as_array().expect("calls");
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert!(
            calls
                .iter()
                .all(|c| c["tool"] == "regenerate" && c["refused"] == true)
        );
        let all = session.call_log_view(None, true, 0, 100);
        assert_eq!(all["templates"].as_array().expect("rings").len(), 1);
        session.job_cancel(&ids[0]).await.expect("cancel answers");
    }

    /// A refused whole-session command keys by its own argv target: `unload`
    /// names its RRID positionally, not via `template`, so with the gate held
    /// its entry still lands under the template. Kills scope-only keying for
    /// a lock failure (no kwarg to fall back on).
    #[tokio::test(start_paused = true)]
    async fn refused_unload_keys_by_its_rrid_argv() {
        let session = McpSession::new(test_config());
        seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;
        let registry = registry_with(Probe::forever("park_probe").session_level());
        let ids = session
            .start_jobs(Arc::clone(&registry), "park_probe", Vec::new())
            .await
            .expect("start_jobs succeeds");
        for _ in 0..400 {
            let holding = session.lock_view().as_array().is_some_and(|rows| {
                rows.iter()
                    .any(|r| r["job"] == ids[0].as_str() && r["state"] == "holding")
            });
            if holding {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let server = McpServer::new(registry, session.clone());

        let response = audited_call(&server, "unload", json!({"rrid": AUDIT_RRID}))
            .await
            .expect("a refusal is a result, not a transport error");
        assert!(
            response_text(&response).contains("session busy: background jobs hold the session"),
            "{}",
            response_text(&response)
        );
        let ring = session.call_log_view(Some(AUDIT_RRID), false, 0, 100);
        let calls = ring["templates"][0]["calls"].as_array().expect("calls");
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(calls[0]["tool"], "unload");
        assert_eq!(calls[0]["refused"], true);
        session.job_cancel(&ids[0]).await.expect("cancel answers");
    }

    /// `checkers --rrid` names an update it never loads: 70 junk spellings
    /// must open no rings, so the real template ring survives and nothing is
    /// evicted. Kills scope keys filed without validation.
    #[tokio::test]
    async fn checkers_junk_rrids_open_no_rings() {
        let session = McpSession::new(test_config());
        seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;
        let server = McpServer::new(Arc::new(register_all()), session.clone());

        audited_call(&server, "list_hosts", json!({}))
            .await
            .expect("list_hosts seeds the ring");
        for n in 0..70 {
            // Each refuses fast and locally (invalid `--rrid`); the point is
            // where its call is filed, not the refusal text.
            let _ = audited_call(&server, "checkers", json!({"rrid": format!("junk{n}")})).await;
        }
        let ring = session.call_log_view(Some(AUDIT_RRID), false, 0, 100);
        assert_eq!(
            ring["templates"][0]["calls"]
                .as_array()
                .expect("calls")
                .len(),
            1
        );
        let all = session.call_log_view(None, true, 0, 1000);
        let rings = all["templates"].as_array().expect("rings");
        assert_eq!(all["evicted_templates"], 0, "nothing evicted: {rings:?}");
        assert_eq!(rings.len(), 2, "the template ring plus unscoped: {rings:?}");
        assert!(rings.iter().any(|r| r["template"] == AUDIT_RRID));
        assert!(rings.iter().any(|r| r["template"].is_null()));
    }

    /// Refused calls naming fake-but-well-formed RRIDs open no rings: 64 of
    /// them while a parked job holds the gate, and nothing is evicted.
    /// Kills argv targets filed without the existing-ring-or-loaded rule.
    #[tokio::test(start_paused = true)]
    async fn refused_fake_rrids_open_no_rings() {
        let session = McpSession::new(test_config());
        seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;
        let registry = registry_with(Probe::forever("park_probe").session_level());
        let ids = session
            .start_jobs(Arc::clone(&registry), "park_probe", Vec::new())
            .await
            .expect("start_jobs succeeds");
        for _ in 0..400 {
            let holding = session.lock_view().as_array().is_some_and(|rows| {
                rows.iter()
                    .any(|r| r["job"] == ids[0].as_str() && r["state"] == "holding")
            });
            if holding {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let server = McpServer::new(registry, session.clone());

        for n in 1..=64 {
            let rrid = format!("SUSE:Maintenance:9:{n}");
            audited_call(&server, "unload", json!({"rrid": rrid}))
                .await
                .expect("a refusal is a result, not a transport error");
        }
        let all = session.call_log_view(None, true, 0, 1000);
        let rings = all["templates"].as_array().expect("rings");
        assert_eq!(all["evicted_templates"], 0, "nothing evicted: {rings:?}");
        assert_eq!(rings.len(), 1, "only the unscoped ring: {rings:?}");
        assert!(rings[0]["template"].is_null());
        let unscoped = session.call_log_view(Some(""), false, 0, 1000);
        assert_eq!(
            unscoped["templates"][0]["calls"]
                .as_array()
                .expect("calls")
                .len(),
            64,
            "every fake refusal lands unscoped"
        );
        session.job_cancel(&ids[0]).await.expect("cancel answers");
    }

    /// A refused call must not open rings when the loaded set cannot be read:
    /// an exclusive job holds the session mutex, so `try_lock` fails, and 70
    /// refused argv targets all land unscoped while the real ring survives.
    /// Kills keeping every key when the loaded set is `None`.
    #[tokio::test]
    async fn contended_refused_calls_open_no_rings() {
        let session = McpSession::new(test_config());
        seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;
        let server = McpServer::new(Arc::new(register_all()), session.clone());
        audited_call(&server, "list_hosts", json!({}))
            .await
            .expect("list_hosts seeds the ring");

        let (_job_id, entered, release) = start_parked_exclusive_job(&session);
        tokio::time::timeout(std::time::Duration::from_secs(5), entered)
            .await
            .expect("the probe must reach its body")
            .expect("the probe must signal entry");
        assert!(
            session.session().try_lock().is_err(),
            "the exclusive job holds the session mutex"
        );

        for n in 1..=70 {
            audited_call(
                &server,
                "regenerate",
                json!({"rrid": format!("SUSE:Maintenance:7:{n}")}),
            )
            .await
            .expect("a refusal is a result, not a transport error");
        }
        let ring = session.call_log_view(Some(AUDIT_RRID), false, 0, 100);
        assert_eq!(
            ring["templates"][0]["calls"]
                .as_array()
                .expect("calls")
                .len(),
            1,
            "the real ring survives"
        );
        let all = session.call_log_view(None, true, 0, 2000);
        let rings = all["templates"].as_array().expect("rings");
        assert_eq!(all["evicted_templates"], 0, "nothing evicted: {rings:?}");
        assert_eq!(rings.len(), 2, "the template ring plus unscoped: {rings:?}");
        let _ = release.send(());
    }

    /// A successful unload of a template the session never called files
    /// unscoped: at record time the template is no longer loaded and never
    /// had a ring. Kills keeping resolved keys without a ring or a template.
    #[tokio::test]
    async fn unload_of_an_uncalled_template_is_filed_unscoped() {
        let session = McpSession::new(test_config());
        seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;
        let server = McpServer::new(Arc::new(register_all()), session.clone());

        audited_call(&server, "unload", json!({"rrid": AUDIT_RRID}))
            .await
            .expect("unload of an untouched template succeeds");
        let ring = session.call_log_view(Some(AUDIT_RRID), false, 0, 100);
        assert!(
            ring["templates"][0]["calls"]
                .as_array()
                .expect("calls")
                .is_empty(),
            "no ring opens for the unloaded template: {ring:?}"
        );
        let unscoped = session.call_log_view(Some(""), false, 0, 100);
        let calls = unscoped["templates"][0]["calls"].as_array().expect("calls");
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(calls[0]["tool"], "unload");
        assert_eq!(calls[0]["outcome"], "ok");
        assert_eq!(calls[0]["refused"], false);
    }

    /// The cancel path anchors the terminal entry's wall start before the
    /// post-abort release: with the session mutex held the preamble burns the
    /// whole unlock budget, and the entry must still start at the job's start,
    /// not after the unlock. Kills the anchor taken after the release.
    #[tokio::test]
    async fn cancelled_job_terminal_start_predates_the_unlock() {
        let session = McpSession::new(test_config());
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let registry = registry_with(Probe::stubborn("stubborn_probe", started_tx).session_level());
        let job_id = session
            .start_job(registry, "stubborn_probe", Vec::new())
            .expect("job starts");
        started_rx.await.expect("probe parks its worker");
        let t0 = crate::audit::now_millis();
        let _held = session.session().lock().await;
        session
            .job_cancel_with_budget(&job_id, std::time::Duration::from_secs(4))
            .await
            .expect("cancel answers");
        drop(_held);

        let view = session.call_log_view(Some(""), false, 0, 100);
        let terminal = view["templates"][0]["calls"]
            .as_array()
            .expect("calls")
            .iter()
            .find(|c| c["job_id"] == job_id && c["terminal"] == true)
            .expect("terminal entry");
        assert_eq!(terminal["outcome"], "error");
        assert_eq!(terminal["refused"], false);
        let latest = crate::call_log::utc_millis(t0 + 2000);
        assert!(
            terminal["started"].as_str().expect("wall start") <= latest.as_str(),
            "the start anchors before the 4 s unlock burn, not after: {terminal}"
        );
    }

    /// A finished background job appends a terminal entry sharing the dispatch
    /// entry's job id, with the whole job's duration. Kills a terminal entry
    /// written only when auditing.
    #[tokio::test]
    async fn a_finished_job_appends_a_terminal_entry() {
        let session = McpSession::new(test_config());
        seed_audit_host(
            &session,
            MockConnection::new(AUDIT_HOST).with_run_delay(std::time::Duration::from_millis(300)),
        )
        .await;
        let server = McpServer::new(Arc::new(register_all()), session.clone());

        audited_call(
            &server,
            "run",
            json!({"background": true, "command": ["true"], "template": AUDIT_RRID}),
        )
        .await
        .expect("background start answers");
        let jobs = session.job_list();
        assert_eq!(jobs.len(), 1, "one job minted");
        let job_id = jobs[0].id.clone();

        let dispatch = session.call_log_view(Some(AUDIT_RRID), false, 0, 100);
        let first = dispatch["templates"][0]["calls"].as_array().expect("calls");
        assert_eq!(first.len(), 1, "{first:?}");
        assert_eq!(first[0]["tool"], "run");
        assert_eq!(first[0]["job_id"], job_id);

        for _ in 0..2000 {
            let view = session.call_log_view(Some(AUDIT_RRID), false, 0, 100);
            if view["templates"][0]["calls"]
                .as_array()
                .expect("calls")
                .len()
                >= 2
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let view = session.call_log_view(Some(AUDIT_RRID), false, 0, 100);
        let calls = view["templates"][0]["calls"].as_array().expect("calls");
        assert_eq!(calls.len(), 2, "dispatch plus terminal: {calls:?}");
        let dispatch_entry = calls
            .iter()
            .find(|c| c.get("terminal").is_none())
            .expect("dispatch entry");
        let terminal_entry = calls
            .iter()
            .find(|c| c["terminal"] == true)
            .expect("terminal entry");
        assert_eq!(dispatch_entry["tool"], "run");
        assert_eq!(dispatch_entry["job_id"], job_id);
        assert_eq!(terminal_entry["tool"], "run");
        assert_eq!(terminal_entry["job_id"], job_id);
        assert!(
            terminal_entry["duration_ms"].as_u64().unwrap() >= 300,
            "the terminal entry covers the whole mocked run: {calls:?}"
        );
        // The summary counts the finish under `jobs`, not `calls`.
        let summary = session.call_log_view(Some(AUDIT_RRID), true, 0, 100);
        let run = &summary["templates"][0]["by_tool"]["run"];
        assert_eq!(run["calls"], 1, "{run}");
        assert_eq!(run["jobs"]["calls"], 1, "{run}");
        assert!(
            run["jobs"]["duration_ms"].as_u64().unwrap() >= run["duration_ms"].as_u64().unwrap(),
            "{run}"
        );
    }

    /// `call_log` never records itself, so polling it does not pollute the data.
    #[tokio::test]
    async fn call_log_does_not_record_itself() {
        let session = McpSession::new(test_config());
        let server = McpServer::new(Arc::new(register_all()), session.clone());
        for _ in 0..2 {
            audited_call(&server, "call_log", json!({}))
                .await
                .expect("call_log answers");
        }
        let all = session.call_log_view(None, true, 0, 100);
        let rings = all["templates"].as_array().expect("rings");
        assert!(rings.is_empty(), "self-polls leave no rings: {rings:?}");
    }

    /// `call_log` waits on nothing: it answers while an exclusive call holds
    /// the session. Kills the tool gated like an engine command.
    #[tokio::test]
    async fn call_log_answers_while_the_session_is_held() {
        let session = McpSession::new(test_config());
        let server = McpServer::new(Arc::new(register_all()), session.clone());
        let _held = session.session().lock().await;
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            audited_call(&server, "call_log", json!({})),
        )
        .await
        .expect("must not block behind an exclusive dispatch")
        .expect("call_log answers");
        assert!(
            response_text(&out).contains("evicted_templates"),
            "{}",
            response_text(&out)
        );
    }

    /// Register a command forced onto the **exclusive** dispatch path
    /// (`requires_canonical_session`, exactly as `load_template` does) that
    /// parks in its body, and start it as a background job. The worker then
    /// holds the canonical session mutex for the job's whole life — the hold
    /// an audit record must never wait on (#613).
    ///
    /// Returns the job id, the entry signal, and the release handle.
    fn start_parked_exclusive_job(
        session: &Arc<McpSession>,
    ) -> (
        String,
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        use clap::ArgMatches;
        use mtui_core::{Command, CommandResult, Scope};

        struct ExclusivePark {
            entered: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
            release: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
        }
        #[async_trait::async_trait]
        impl Command for ExclusivePark {
            fn name(&self) -> &'static str {
                "exclusive_park_probe"
            }
            fn scope(&self) -> Scope {
                Scope::Single
            }
            fn reads_resolved_report(&self) -> bool {
                false
            }
            fn requires_canonical_session(&self, _argv: &[String]) -> bool {
                true
            }
            async fn call(
                &self,
                _session: &mut mtui_core::Session,
                _args: &ArgMatches,
            ) -> CommandResult {
                if let Some(tx) = self.entered.lock().expect("probe poisoned").take() {
                    let _ = tx.send(());
                }
                let release = self
                    .release
                    .lock()
                    .expect("probe poisoned")
                    .take()
                    .expect("single dispatch");
                let _ = release.await;
                Ok(())
            }
        }

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let mut registry = register_all();
        registry.register(Arc::new(ExclusivePark {
            entered: std::sync::Mutex::new(Some(entered_tx)),
            release: std::sync::Mutex::new(Some(release_rx)),
        }));
        let job_id = session
            .start_job(Arc::new(registry), "exclusive_park_probe", Vec::new())
            .expect("start_job succeeds");
        (job_id, entered_rx, release_tx)
    }

    #[tokio::test]
    async fn audit_outcome_record_never_waits_on_a_parked_exclusive_job() {
        // #613's contention class: the exclusive dispatch holds the canonical
        // session mutex for the whole command, so a record that takes it makes
        // every audited call — a poll of that very job included — wait for the
        // job to finish.
        let (server, session, _dir, path) = audited_server();
        let (job_id, entered, release) = start_parked_exclusive_job(&session);
        tokio::time::timeout(std::time::Duration::from_secs(5), entered)
            .await
            .expect("the probe must reach its body")
            .expect("the probe must signal entry");

        // The exclusive arm's signature, and what makes this test non-vacuous:
        // a shared/scoped dispatch would leave the mutex free and the record
        // would never have waited.
        assert!(
            session.session().try_lock().is_err(),
            "the probe must dispatch on the exclusive path, holding the session"
        );

        let response = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            audited_call(&server, "job_status", json!({ "job_id": job_id })),
        )
        .await
        .expect("a poll of a running exclusive job must not wait on the job")
        .expect("job_status answers");
        assert!(
            response_text(&response).contains("running"),
            "the poll sees the job still running: {}",
            response_text(&response)
        );

        let records = audit_records(&path);
        assert_eq!(records.len(), 1, "one record per poll: {records:?}");
        assert_eq!(records[0]["tool"], json!("job_status"));
        assert_eq!(records[0]["outcome"], json!("ok"));
        assert_eq!(
            records[0]["hosts"],
            json!([]),
            "no scope resolves for a job tool, so no host names: {}",
            records[0]
        );

        let _ = release.send(());
        let records = await_records(&path, 2).await;
        let terminal = only_event(&records, "terminal");
        assert_eq!(terminal["job_id"], json!(job_id));
        assert_eq!(terminal["job_state"], json!("done"));
    }

    #[tokio::test]
    async fn audit_hosts_degrade_rather_than_wait() {
        // The non-empty-`rrids` arm, which no tool call can reach while the
        // exclusive gate is held: a *second* background job's terminal record
        // resolves its own host names after releasing the gate, by which time
        // another exclusive job may hold the session mutex.
        let (_server, session, _dir, _path) = audited_server();
        seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;
        let (_job_id, entered, release) = start_parked_exclusive_job(&session);
        tokio::time::timeout(std::time::Duration::from_secs(5), entered)
            .await
            .expect("the probe must reach its body")
            .expect("the probe must signal entry");
        assert!(
            session.session().try_lock().is_err(),
            "the probe must hold the session"
        );

        let scope = CallScope::Templates(vec![AUDIT_RRID.to_owned()]);
        let held = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            session.audit_hosts(&scope),
        )
        .await
        .expect("host names must not wait on a running job");
        assert_eq!(held, Vec::<String>::new(), "host names are best-effort");

        // The fixture can express the difference: released, the same call
        // answers with the real host.
        let _ = release.send(());
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if session.session().try_lock().is_ok() {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the job releases the session");
        assert_eq!(
            session.audit_hosts(&scope).await,
            vec![AUDIT_HOST.to_owned()]
        );
    }

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn audit_unset_sink_is_byte_identical() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        async fn call(
            tool: &str,
            kwargs: Value,
            audit: Option<std::path::PathBuf>,
        ) -> CallToolResult {
            let mut config = test_config();
            config.mcp_audit_log = audit;
            let registry = Arc::new(register_all());
            let session = McpSession::new(config);
            let server = McpServer::new(registry, session);
            let response = audited_call(&server, tool, kwargs)
                .await
                .expect("the call answers");
            complete_result(&response).clone()
        }

        let dir = tempfile::tempdir().expect("tempdir");
        for (tool, kwargs) in [
            ("whoami", json!({})),
            // A mutating tool takes the intent path too, which must stay just
            // as invisible on the wire (an error payload either way).
            ("unload", json!({"rrid": "SUSE:Maintenance:9:9"})),
        ] {
            let plain = call(tool, kwargs.clone(), None).await;
            let logged = call(
                tool,
                kwargs,
                Some(dir.path().join(format!("{tool}-audit.jsonl"))),
            )
            .await;
            assert_eq!(
                plain, logged,
                "enabling the sink must not change the wire response for {tool}"
            );
        }
    }

    // ------------------------------------------------- OTLP export (#411 ext)

    /// Mock OTLP collector capturing every POST body.
    async fn otlp_mock() -> (wiremock::MockServer, Arc<std::sync::Mutex<Vec<u8>>>) {
        let server = wiremock::MockServer::start().await;
        let bodies = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        let seen = Arc::clone(&bodies);
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/v1/logs"))
            .respond_with(move |req: &wiremock::Request| {
                seen.lock()
                    .expect("body slot")
                    .extend_from_slice(req.body.as_slice());
                wiremock::ResponseTemplate::new(200)
            })
            .mount(&server)
            .await;
        (server, bodies)
    }

    fn otlp_exporter(endpoint: &str) -> Arc<crate::otel::OtelExporter> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .expect("test client");
        crate::otel::OtelExporter::with_client(
            crate::otel::OtelConfig::for_tests(endpoint, "mtui"),
            client,
        )
    }

    /// Dispatch through the audited seam with an explicit traceparent and
    /// tracestate, the way `call_tool` passes them from `context.meta`.
    async fn audited_call_traced(
        server: &McpServer,
        tool: &str,
        kwargs: Value,
        traceparent: Option<&str>,
        tracestate: Option<&str>,
    ) -> Result<CallToolResponse, McpError> {
        server
            .dispatch_audited(
                &server.test_session(),
                tool,
                kwargs.as_object().expect("kwargs object"),
                None,
                &CancellationToken::new(),
                traceparent,
                tracestate,
            )
            .await
    }

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn otlp_only_builds_jsonl_body_without_a_file() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let (mock, bodies) = otlp_mock().await;
        let endpoint = format!("{}/v1/logs", mock.uri());
        let exporter = otlp_exporter(&endpoint);
        let config = test_config();
        // No `audit_log`: OTLP-only mode still builds the JSONL line.
        let registry = Arc::new(register_all());
        let session = McpSession::new_with_otel(config, "stdio", Some(exporter.clone()));
        let server = McpServer::new(registry, session);

        audited_call(&server, "whoami", json!({}))
            .await
            .expect("whoami succeeds");
        tokio::time::sleep(std::time::Duration::from_millis(900)).await;
        let body = bodies.lock().expect("body").clone();
        assert!(!body.is_empty(), "OTLP-only must still export");
        assert!(
            body.windows(b"whoami".len()).any(|w| w == b"whoami"),
            "protobuf carries the verbatim JSONL tool"
        );
        exporter.shutdown().await;
    }

    #[tokio::test]
    async fn a_background_jobs_terminal_record_is_exported_to_otlp() {
        let (mock, bodies) = otlp_mock().await;
        let endpoint = format!("{}/v1/logs", mock.uri());
        let exporter = otlp_exporter(&endpoint);
        let config = test_config();
        let session = McpSession::new_with_otel(config, "stdio", Some(exporter.clone()));
        let server = McpServer::new(Arc::new(register_all()), session.clone());
        seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;

        audited_call(
            &server,
            "run",
            json!({"command": ["true"], "background": true}),
        )
        .await
        .expect("background start answers");

        let needle = br#""event":"terminal""#;
        let mut exported = false;
        for _ in 0..50 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let body = bodies.lock().expect("body").clone();
            if body.windows(needle.len()).any(|w| w == needle) {
                exported = true;
                break;
            }
        }
        assert!(exported, "the terminal record reaches the collector");
        exporter.shutdown().await;
    }

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn both_sinks_share_one_seq_file_first() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let (mock, bodies) = otlp_mock().await;
        let endpoint = format!("{}/v1/logs", mock.uri());
        let exporter = otlp_exporter(&endpoint);
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("audit.jsonl");
        let mut config = test_config();
        config.mcp_audit_log = Some(path.clone());
        let registry = Arc::new(register_all());
        let session = McpSession::new_with_otel(config, "stdio", Some(exporter.clone()));
        let server = McpServer::new(registry, session);

        audited_call(&server, "whoami", json!({}))
            .await
            .expect("whoami succeeds");
        let records = audit_records(&path);
        assert_eq!(records.len(), 1);
        let seq = records[0]["seq"].as_u64().expect("seq in file");
        assert_eq!(records[0]["transport"], json!("stdio"));
        tokio::time::sleep(std::time::Duration::from_millis(900)).await;
        let body = bodies.lock().expect("body").clone();
        let marker = format!("\"seq\":{seq}");
        assert!(
            body.windows(marker.len()).any(|w| w == marker.as_bytes()),
            "OTLP body carries the same seq {seq} as the file"
        );
        exporter.shutdown().await;
    }

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn unhealthy_otlp_never_gates_dispatch() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let failing = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(wiremock::ResponseTemplate::new(500))
            .mount(&failing)
            .await;
        let exporter = otlp_exporter(&format!("{}/v1/logs", failing.uri()));
        // Latch unhealthy with one failed batch.
        exporter
            .enqueue_audit(crate::otel::QueuedAudit {
                seq: crate::audit::next_seq(),
                jsonl: "{}".to_owned(),
                tool: "run".to_owned(),
                outcome: "ok".to_owned(),
                event: "call".to_owned(),
                transport: "stdio".to_owned(),
                session_id: 1,
                response_bytes: None,
                trace: None,
                time_nanos: crate::util::epoch_nanos(),
                extra_attrs: Vec::new(),
            })
            .expect("enqueue while healthy");
        tokio::time::sleep(std::time::Duration::from_millis(900)).await;
        assert!(!exporter.is_healthy(), "failed batch latches");

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("audit.jsonl");
        let mut config = test_config();
        config.mcp_audit_log = Some(path.clone());
        let registry = Arc::new(register_all());
        let session = McpSession::new_with_otel(config, "stdio", Some(exporter.clone()));
        let server = McpServer::new(registry, session.clone());

        let lost_before = exporter.audit_lost();
        let (response, logs) = capture_logs(audited_call(&server, "whoami", json!({}))).await;
        let response = response.expect("a collector outage never gates a tool call");
        let text = response_text(&response);
        assert!(text.contains("testuser"), "the call really ran: {text}");

        let records = audit_records(&path);
        assert_eq!(records.len(), 1, "the file sink still holds the record");
        let seq = records[0]["seq"].as_u64().expect("seq in file");
        assert_eq!(
            exporter.audit_lost(),
            lost_before + 1,
            "the refused enqueue is gap-accounted exactly once"
        );
        assert_eq!(
            warn_line(&logs, "audit otlp:"),
            format!("audit otlp: record not exported seq={seq} reason=\"otlp unhealthy\"")
        );
        assert!(!logs.contains("127.0.0.1"), "no endpoint leaks: {logs}");
        exporter.shutdown().await;
    }

    #[tokio::test]
    async fn unhealthy_otlp_never_gates_the_intent_record_either() {
        // A mutating tool exports twice, and the intent export is the one that
        // runs *before* dispatch — the one place an export failure could still
        // be turned back into a refusal. It must not be: two refused enqueues,
        // two warnings, two accounted seqs, and the call still runs.
        let failing = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(wiremock::ResponseTemplate::new(500))
            .mount(&failing)
            .await;
        let exporter = otlp_exporter(&format!("{}/v1/logs", failing.uri()));
        exporter
            .enqueue_audit(crate::otel::QueuedAudit {
                seq: crate::audit::next_seq(),
                jsonl: "{}".to_owned(),
                tool: "run".to_owned(),
                outcome: "ok".to_owned(),
                event: "call".to_owned(),
                transport: "stdio".to_owned(),
                session_id: 1,
                response_bytes: None,
                trace: None,
                time_nanos: crate::util::epoch_nanos(),
                extra_attrs: Vec::new(),
            })
            .expect("enqueue while healthy");
        tokio::time::sleep(std::time::Duration::from_millis(900)).await;
        assert!(!exporter.is_healthy(), "failed batch latches");

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("audit.jsonl");
        let mut config = test_config();
        config.mcp_audit_log = Some(path.clone());
        let registry = Arc::new(register_all());
        let session = McpSession::new_with_otel(config, "stdio", Some(exporter.clone()));
        let server = McpServer::new(registry, session);
        assert!(
            !server.surface.read_only_tools.contains("unload"),
            "unload mutates, so it writes an intent record"
        );

        let lost_before = exporter.audit_lost();
        let (response, logs) = capture_logs(audited_call(
            &server,
            "unload",
            json!({"rrid": "SUSE:Maintenance:9:9"}),
        ))
        .await;
        response.expect("a collector outage never gates a mutating call either");

        let records = audit_records(&path);
        assert_eq!(records.len(), 2, "intent + outcome: {records:?}");
        assert_eq!(records[0]["event"], json!("intent"));
        assert_eq!(records[1]["event"], json!("call"));
        assert_eq!(
            exporter.audit_lost(),
            lost_before + 2,
            "both refused enqueues are gap-accounted, once each"
        );
        let warns: Vec<&str> = logs
            .lines()
            .filter(|line| line.starts_with("audit otlp:"))
            .collect();
        assert_eq!(
            warns,
            vec![
                format!(
                    "audit otlp: record not exported seq={} reason=\"otlp unhealthy\"",
                    records[0]["seq"]
                ),
                format!(
                    "audit otlp: record not exported seq={} reason=\"otlp unhealthy\"",
                    records[1]["seq"]
                ),
            ],
            "one warning per record, in seq order: {logs:?}"
        );
        assert!(!logs.contains("127.0.0.1"), "no endpoint leaks: {logs}");
        exporter.shutdown().await;
    }

    #[tokio::test]
    async fn otlp_put_body_fingerprinted() {
        // OTLP-only (no file): the exported protobuf body carries the
        // fingerprinted file payload, never the bytes — a credentials file
        // uploaded via `put` never reaches the collector verbatim. (The
        // bare-credential `config_set` shape this used to drive is denied on
        // this surface (#410); its redaction stays pinned in `audit.rs`.)
        let (mock, bodies) = otlp_mock().await;
        let endpoint = format!("{}/v1/logs", mock.uri());
        let exporter = otlp_exporter(&endpoint);
        let config = test_config();
        let registry = Arc::new(register_all());
        let session = McpSession::new_with_otel(config, "stdio", Some(exporter.clone()));
        let server = McpServer::new(registry, session);

        let secret = "otlp-secret-token-9f8e7d6c5b4a";
        audited_call(
            &server,
            "put",
            json!({"filename": "id_rsa", "content": secret}),
        )
        .await
        .expect("a refused upload still answers with an error payload");
        tokio::time::sleep(std::time::Duration::from_millis(900)).await;
        let body = bodies.lock().expect("body").clone();
        assert!(!body.is_empty(), "OTLP-only must still export");
        assert!(
            !body.windows(secret.len()).any(|w| w == secret.as_bytes()),
            "secret value absent from exported protobuf"
        );
        assert!(
            body.windows(b"sha256".len()).any(|w| w == b"sha256"),
            "fingerprint present in exported protobuf"
        );
        exporter.shutdown().await;
    }

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn otlp_queue_full_never_discards_the_result() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        // Mirror of the unhealthy case: a filled queue warns through the same
        // closed-vocabulary path and still answers with the executed result.
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .expect("test client");
        // No flush loop: nothing ever drains the queue this test fills, and
        // nothing ever POSTs, so the rejection is deterministically `Full`
        // rather than depending on whether the runtime parked between the fill
        // and the call.
        let exporter = crate::otel::OtelExporter::with_client_no_flush(
            crate::otel::OtelConfig::for_tests("http://127.0.0.1:9/v1/logs", "mtui"),
            client,
        );
        // OTLP-only on purpose: with no file sink the record's only path is the
        // exporter, so the refused enqueue is the one accounted loss.
        let config = test_config();
        let registry = Arc::new(register_all());
        let session = McpSession::new_with_otel(config, "stdio", Some(exporter.clone()));
        let server = McpServer::new(registry, session);
        for seq in 0..crate::otel::OTEL_QUEUE_CAP {
            exporter
                .enqueue_audit(crate::otel::QueuedAudit {
                    seq: seq as u64,
                    jsonl: "{}".to_owned(),
                    tool: "run".to_owned(),
                    outcome: "ok".to_owned(),
                    event: "call".to_owned(),
                    transport: "stdio".to_owned(),
                    session_id: 1,
                    response_bytes: None,
                    trace: None,
                    time_nanos: crate::util::epoch_nanos(),
                    extra_attrs: Vec::new(),
                })
                .expect("queue accepts to capacity");
        }
        assert!(
            exporter.is_healthy(),
            "nothing posted, so the latch is untouched and the refusal is `Full`"
        );

        let lost_before = exporter.audit_lost();
        let (response, logs) = capture_logs(audited_call(&server, "whoami", json!({}))).await;
        let response = response.expect("a full export queue never discards the result");
        let text = response_text(&response);
        assert!(text.contains("testuser"), "the call really ran: {text}");
        assert!(
            !text.contains("[audit:"),
            "export loss is not reported in band: {text}"
        );

        assert_eq!(
            exporter.audit_lost(),
            lost_before + 1,
            "the refused enqueue is gap-accounted exactly once"
        );
        // The line is pinned whole around the one varying token: `seq` is a
        // process-global counter and this mode writes no file to read it from.
        let line = warn_line(&logs, "audit otlp:");
        let (head, reason) = line
            .rsplit_once(" reason=")
            .unwrap_or_else(|| panic!("warn line shape: {line:?}"));
        assert_eq!(reason, "\"otlp queue full\"");
        let seq = head
            .strip_prefix("audit otlp: record not exported seq=")
            .unwrap_or_else(|| panic!("warn line shape: {line:?}"));
        assert!(seq.parse::<u64>().is_ok(), "seq is the join key: {seq:?}");
        assert!(!logs.contains("127.0.0.1"), "no endpoint leaks: {logs}");
        exporter.shutdown().await;
    }

    /// Both records of a call, in the file and at the collector with the
    /// attributes beside them: the tool name, the arguments, an id that does
    /// not parse and the vendor trace state keep no userinfo.
    #[tokio::test]
    async fn no_audit_record_of_a_call_holds_userinfo() {
        let (mock, bodies) = otlp_mock().await;
        let exporter = otlp_exporter(&format!("{}/v1/logs", mock.uri()));
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("audit.jsonl");
        let mut config = test_config();
        config.mcp_audit_log = Some(path.clone());
        let session = McpSession::new_with_otel(config, "stdio", Some(exporter.clone()));
        let server = McpServer::new(Arc::new(register_all()), session);

        let marked = "https://<words redacted: 1>@host.example/p";
        let long = "p".repeat(2000);
        for (hidden, masked) in [
            ("\u{1b}]x/\u{7}", marked),
            ("\u{1b}[/m", marked),
            ("\u{200b}", "https://***@host.example/p"),
            (long.as_str(), "https://***@host.example/p"),
        ] {
            let url = format!("https://alice:s3cret{hidden}@host.example/p");
            audited_call(&server, "run", json!({"command": ["curl", url], &url: 1}))
                .await
                .expect("a refused call still answers");
            audited_call(&server, &url, json!({"template": url}))
                .await
                .expect_err("no such tool");
            let _ = audited_call_traced(
                &server,
                "checkers",
                json!({"rrid": url}),
                None,
                Some("a=https://alice:s3cret@host.example/p"),
            )
            .await;

            let records = audit_records(&path);
            let recorded: Vec<Value> = records[records.len() - 5..]
                .iter()
                .map(|r| {
                    json!([
                        r["event"],
                        r["tool"],
                        r["args"],
                        r["rrids"],
                        r["tracestate"]
                    ])
                })
                .collect();
            // A name this long is listed instead.
            let run = if url.len() > crate::audit::MAX_AUDIT_STRING_LEN {
                json!({"command": ["curl", masked], "_overlong_keys": [masked]})
            } else {
                json!({"command": ["curl", masked], masked: 1})
            };
            let unknown = json!({"template": masked});
            assert_eq!(
                recorded,
                [
                    json!(["intent", "run", run, null, null]),
                    json!(["call", "run", run, [], null]),
                    json!(["intent", masked, unknown, null, null]),
                    json!(["call", masked, unknown, [], null]),
                    json!([
                        "call",
                        "checkers",
                        {"rrid": masked},
                        [masked],
                        "a=https://***@host.example/p"
                    ]),
                ],
                "{hidden:?}"
            );
        }
        exporter.shutdown().await;
        let body = bodies.lock().expect("body").clone();
        let count = |text: &[u8]| body.windows(text.len()).filter(|w| *w == text).count();
        assert_eq!(count(br#""event":"intent""#), 8, "every record is exported");
        assert_eq!(count(br#""event":"call""#), 12, "every record is exported");
        assert_eq!(count(b"s3cret"), 0);
    }

    #[tokio::test]
    async fn audit_put_payload_is_fingerprinted_not_stored() {
        let (server, session, _dir, path) = audited_server();
        seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;
        let secret = "PUT-SECRET-SSH-KEY-MATERIAL-7f3a";
        audited_call(
            &server,
            "put",
            json!({"filename": "id_rsa", "content": secret}),
        )
        .await
        .expect("put dispatches (record pins args either way)");
        let raw = std::fs::read_to_string(&path).expect("sink readable");
        assert!(!raw.contains(secret), "payload never verbatim: {raw}");
        let records = audit_records(&path);
        assert_eq!(records.len(), 2, "put mutates: intent then outcome");
        for record in &records {
            assert_eq!(record["args"]["content"]["bytes"], json!(secret.len()));
            assert_eq!(
                record["args"]["content"]["sha256"]
                    .as_str()
                    .expect("hex")
                    .len(),
                64
            );
            assert_eq!(record["args"]["filename"], json!("id_rsa"));
        }
    }

    #[tokio::test]
    async fn audit_put_source_records_the_upload_fingerprint_not_the_body() {
        let files = tempfile::tempdir().expect("tempdir");
        let body = "SOURCE-BODY-MARKER-91c4\n";
        let file = files.path().join("baseline.sh");
        std::fs::write(&file, body).expect("write source");
        let allowed = files.path().to_path_buf();
        let (server, session, _dir, path) = audited_server_with(|c| c.mcp_put_dirs = vec![allowed]);
        seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;
        let requested = file.to_str().expect("utf-8 path");

        audited_call(&server, "put", json!({ "source": requested }))
            .await
            .expect("put dispatches");

        let raw = std::fs::read_to_string(&path).expect("sink readable");
        assert!(
            !raw.contains("SOURCE-BODY-MARKER"),
            "the file body never reaches the sink: {raw}"
        );
        let records = audit_records(&path);
        assert_eq!(records.len(), 2, "put mutates: intent then outcome");
        assert_eq!(records[0]["args"]["source"], json!(requested));
        assert!(records[0].get("upload").is_none(), "intent has no result");
        let upload = &records[1]["upload"];
        assert_eq!(
            upload["path"],
            json!(
                file.canonicalize()
                    .expect("canonical")
                    .display()
                    .to_string()
            )
        );
        assert_eq!(upload["bytes"], json!(body.len()));
        assert_eq!(
            upload["sha256"],
            json!(crate::audit::sha256_hex(body.as_bytes()))
        );
    }

    // ------------------------------------------------ nothing loaded

    /// Attach `host` with nothing loaded, where `add_host` puts it: the
    /// canonical session's null sentinel.
    async fn seed_unloaded_host(session: &McpSession, host: &str) {
        let mut guard = session.session().lock().await;
        assert!(guard.templates.is_empty(), "nothing may be loaded");
        guard.targets_mut().add(Target::with_connection(
            host,
            TargetState::Enabled,
            Box::new(MockConnection::new(host)),
        ));
    }

    /// A load landing between a nothing-loaded call and its record installs
    /// an active guard; the record still names the hosts the call acted on.
    #[tokio::test]
    async fn audit_hosts_of_a_nothing_loaded_scope_read_the_sentinel_after_a_load() {
        let (_server, session, _dir, _path) = audited_server();
        seed_unloaded_host(&session, "attached-host").await;
        seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;
        assert!(
            session
                .session()
                .lock()
                .await
                .activate(AUDIT_RRID)
                .is_active(),
            "the loaded template takes the active guard"
        );

        assert_eq!(
            session.audit_hosts(&CallScope::NothingLoaded).await,
            vec!["attached-host".to_owned()]
        );
    }

    #[tokio::test]
    async fn audit_nothing_loaded_call_names_the_attached_hosts() {
        let (server, session, _dir, path) = audited_server();
        seed_unloaded_host(&session, AUDIT_HOST).await;

        let response = audited_call(&server, "list_hosts", json!({}))
            .await
            .expect("list_hosts answers");
        let text = response_text(&response);
        assert!(
            text.contains(AUDIT_HOST),
            "the call reached the host: {text}"
        );

        let records = audit_records(&path);
        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(records[0]["rrids"], json!([]));
        assert_eq!(records[0]["hosts"], json!([AUDIT_HOST]));
    }

    /// With hosts attached and nothing loaded, a call with no scope still
    /// names none. `whoami` and `list_templates` address no template (the
    /// resolver's `addresses_template` gate); `job_list` is a job tool and
    /// `shell` an unknown one, which never reach the resolver.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn audit_scopeless_calls_name_no_host_with_hosts_attached() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let (server, session, _dir, path) = audited_server();
        seed_unloaded_host(&session, AUDIT_HOST).await;

        for tool in ["whoami", "list_templates", "job_list", "shell"] {
            let _ = audited_call(&server, tool, json!({})).await;
        }

        let records = audit_records(&path);
        let outcomes: Vec<&Value> = records
            .iter()
            .filter(|r| r["event"] != json!("intent"))
            .collect();
        assert_eq!(outcomes.len(), 4, "{records:?}");
        for record in outcomes {
            assert_eq!(record["hosts"], json!([]), "{record}");
        }
    }

    #[tokio::test]
    async fn audit_unloaded_template_names_no_host() {
        let (server, session, _dir, path) = audited_server();
        seed_unloaded_host(&session, AUDIT_HOST).await;

        let _ = audited_call(
            &server,
            "list_hosts",
            json!({"template": "SUSE:Maintenance:9:9"}),
        )
        .await;

        let records = audit_records(&path);
        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(records[0]["hosts"], json!([]), "{}", records[0]);
    }

    /// A document tool refuses with nothing loaded, so its record names none of
    /// the attached hosts.
    #[tokio::test]
    async fn audit_nothing_loaded_document_tool_names_no_host() {
        let (server, session, _dir, path) = audited_server();
        seed_unloaded_host(&session, AUDIT_HOST).await;

        let _ = audited_call(&server, "report_sections", json!({})).await;

        let records = audit_records(&path);
        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(records[0]["outcome"], json!("error"), "{}", records[0]);
        assert_eq!(records[0]["hosts"], json!([]), "{}", records[0]);
    }

    /// Hosts attached before a load stay on the sentinel; a call on the loaded
    /// template names only that template's hosts.
    #[tokio::test]
    async fn audit_loaded_template_names_only_its_hosts() {
        let (server, session, _dir, path) = audited_server();
        seed_unloaded_host(&session, "attached-host").await;
        seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;

        audited_call(&server, "list_hosts", json!({}))
            .await
            .expect("list_hosts answers");

        let records = audit_records(&path);
        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(records[0]["rrids"], json!([AUDIT_RRID]));
        assert_eq!(records[0]["hosts"], json!([AUDIT_HOST]));
    }

    /// A fleet pass's `put source=` records its fingerprint
    /// against the attached hosts.
    #[tokio::test]
    async fn audit_nothing_loaded_put_source_names_the_attached_hosts() {
        let files = tempfile::tempdir().expect("tempdir");
        let body = "echo baseline\n";
        let file = files.path().join("host_baseline_check.sh");
        std::fs::write(&file, body).expect("write source");
        let allowed = files.path().to_path_buf();
        let (server, session, _dir, path) = audited_server_with(|c| c.mcp_put_dirs = vec![allowed]);
        seed_unloaded_host(&session, AUDIT_HOST).await;

        audited_call(
            &server,
            "put",
            json!({ "source": file.to_str().expect("utf-8 path") }),
        )
        .await
        .expect("put dispatches");

        let records = audit_records(&path);
        assert_eq!(records.len(), 2, "put mutates: intent then outcome");
        let outcome = &records[1];
        assert_eq!(outcome["outcome"], json!("ok"), "{outcome}");
        assert_eq!(
            outcome["upload"]["sha256"],
            json!(crate::audit::sha256_hex(body.as_bytes()))
        );
        assert_eq!(outcome["rrids"], json!([]));
        assert_eq!(outcome["hosts"], json!([AUDIT_HOST]));
    }

    #[tokio::test]
    async fn audit_nothing_loaded_background_job_terminal_names_the_attached_hosts() {
        let (server, session, _dir, path) = audited_server();
        seed_unloaded_host(&session, AUDIT_HOST).await;

        audited_call(
            &server,
            "run",
            json!({"command": ["true"], "background": true}),
        )
        .await
        .expect("background start answers");

        let records = await_records(&path, 3).await;
        let terminal = only_event(&records, "terminal");
        assert_eq!(terminal["job_state"], json!("done"), "{terminal}");
        assert_eq!(terminal["rrids"], json!([]));
        assert_eq!(terminal["hosts"], json!([AUDIT_HOST]));
    }

    /// In-flight work on a template that is not loaded: a shared hold on the
    /// registry gate, so a writer queues behind it.
    const BUSY_RRID: &str = "SUSE:Maintenance:7:7";

    /// Load `rrid` with one mock host named `host`, leaving the active
    /// template alone.
    fn add_template(session: &mut mtui_core::Session, rrid: &str, host: &str) {
        let target = Target::with_connection(
            host,
            TargetState::Enabled,
            Box::new(MockConnection::new(host)),
        );
        let mut report = ObsReport::new(session.config.clone());
        report.base_mut().rrid = Some(RequestReviewID::parse(rrid).expect("rrid"));
        report.base_mut().targets = HostsGroup::new(vec![target], false);
        session.templates.add(Box::new(report));
    }

    /// A nothing-loaded call that queued for the gate before a load landed
    /// runs on the loaded template, so its record names that template and its
    /// hosts.
    #[tokio::test]
    async fn audit_call_queued_behind_a_load_names_the_loaded_template() {
        let (server, session, _dir, path) = audited_server();
        seed_unloaded_host(&session, "attached-host").await;
        let busy = session.scoped_lock(Some(BUSY_RRID)).await;

        let call = audited_call(&server, "list_hosts", json!({}));
        let land = async {
            session.await_exclusive_waiter().await;
            seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;
            drop(busy);
        };
        let (response, ()) = tokio::join!(call, land);

        let text = response_text(&response.expect("list_hosts answers"));
        assert!(
            text.contains(AUDIT_HOST) && !text.contains("attached-host"),
            "the call ran on the loaded template: {text}"
        );
        let records = audit_records(&path);
        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(records[0]["rrids"], json!([AUDIT_RRID]), "{}", records[0]);
        assert_eq!(records[0]["hosts"], json!([AUDIT_HOST]), "{}", records[0]);
    }

    /// The worker's terminal record of a nothing-loaded job that queued for
    /// the gate before a load landed names the template the job ran on.
    #[tokio::test]
    async fn audit_job_queued_behind_a_load_names_the_loaded_template() {
        let (server, session, _dir, path) = audited_server();
        seed_unloaded_host(&session, "attached-host").await;
        let busy = session.scoped_lock(Some(BUSY_RRID)).await;

        audited_call(
            &server,
            "run",
            json!({"command": ["true"], "background": true}),
        )
        .await
        .expect("background start answers");
        session.await_exclusive_waiter().await;
        seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;
        drop(busy);

        let records = await_records(&path, 3).await;
        let terminal = only_event(&records, "terminal");
        assert_eq!(terminal["rrids"], json!([AUDIT_RRID]), "{terminal}");
        assert_eq!(terminal["hosts"], json!([AUDIT_HOST]), "{terminal}");
    }

    /// A command acting on the resolved template that signals once its body
    /// runs, then parks until its job is cancelled.
    struct SeamParkProbe {
        entered: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    }

    #[async_trait::async_trait]
    impl mtui_core::Command for SeamParkProbe {
        fn name(&self) -> &'static str {
            "seam_park_probe"
        }
        async fn call(
            &self,
            session: &mut mtui_core::Session,
            _args: &clap::ArgMatches,
        ) -> mtui_core::CommandResult {
            if let Some(tx) = self.entered.lock().expect("probe poisoned").take() {
                let _ = tx.send(());
            }
            session.cancel_token().cancelled().await;
            Err(mtui_core::CommandError::Cancelled(String::new()))
        }
    }

    /// The cancel path's terminal record of a nothing-loaded job that queued
    /// for the gate before a load landed names the template the job ran on.
    #[tokio::test]
    async fn audit_cancelled_job_queued_behind_a_load_names_the_loaded_template() {
        let (_server, session, _dir, path) = audited_server();
        seed_unloaded_host(&session, "attached-host").await;
        let (entered_tx, entered) = tokio::sync::oneshot::channel();
        let mut registry = register_all();
        registry.register(Arc::new(SeamParkProbe {
            entered: std::sync::Mutex::new(Some(entered_tx)),
        }));
        let busy = session.scoped_lock(Some(BUSY_RRID)).await;

        let job_id = session
            .start_jobs(Arc::new(registry), "seam_park_probe", Vec::new())
            .await
            .expect("start_jobs succeeds")
            .remove(0);
        session.await_exclusive_waiter().await;
        seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;
        drop(busy);
        tokio::time::timeout(std::time::Duration::from_secs(5), entered)
            .await
            .expect("the probe must reach its body")
            .expect("the probe must signal entry");

        session.job_cancel(&job_id).await.expect("cancel answers");

        let records = audit_records(&path);
        let terminal = only_event(&records, "terminal");
        assert_eq!(terminal["job_state"], json!("cancelled"), "{terminal}");
        assert_eq!(terminal["rrids"], json!([AUDIT_RRID]), "{terminal}");
        assert_eq!(terminal["hosts"], json!([AUDIT_HOST]), "{terminal}");
    }

    /// A job cancelled while still queued for its lock ran under no scope, so
    /// its terminal record names none, whatever it was minted with.
    #[tokio::test]
    async fn audit_job_cancelled_while_queued_names_no_scope() {
        let (_server, session, _dir, path) = audited_server();
        seed_unloaded_host(&session, "attached-host").await;
        let (entered_tx, _entered) = tokio::sync::oneshot::channel();
        let mut registry = register_all();
        registry.register(Arc::new(SeamParkProbe {
            entered: std::sync::Mutex::new(Some(entered_tx)),
        }));
        let busy = session.scoped_lock(Some(BUSY_RRID)).await;

        let job_id = session
            .start_jobs(Arc::new(registry), "seam_park_probe", Vec::new())
            .await
            .expect("start_jobs succeeds")
            .remove(0);
        session.await_exclusive_waiter().await;
        session.job_cancel(&job_id).await.expect("cancel answers");
        drop(busy);

        let records = audit_records(&path);
        let terminal = only_event(&records, "terminal");
        assert_eq!(terminal["job_state"], json!("cancelled"), "{terminal}");
        assert_eq!(terminal["rrids"], json!([]), "{terminal}");
        assert_eq!(terminal["hosts"], json!([]), "{terminal}");
    }

    /// A background call's record names the scope its job was minted with,
    /// even when a load lands while the call resolves. Minted on one template
    /// the job is pinned to it; minted with two loaded it refuses as
    /// ambiguous; either way its terminal record names the same scope.
    #[tokio::test]
    async fn audit_background_call_names_the_scope_its_job_was_minted_with() {
        let (server, session, _dir, path) = audited_server();
        seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;
        let mut held = Some(session.session().lock().await);

        let call = audited_call(
            &server,
            "run",
            json!({"command": ["true"], "background": true}),
        );
        let land = async {
            // The mutex is fair: a release hands it straight to a queued
            // waiter, so a failed re-take means the call holds it now and
            // resolves once before the re-lock below lands a second template.
            let mut queued = false;
            for _ in 0..400 {
                drop(held.take());
                match session.session().try_lock() {
                    Ok(guard) => held = Some(guard),
                    Err(_) => {
                        queued = true;
                        break;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            assert!(queued, "the call never queued on the session mutex");
            let mut guard = session.session().lock().await;
            add_template(&mut guard, "SUSE:Maintenance:2:2", "second-host");
        };
        let (response, ()) = tokio::join!(call, land);
        response.expect("background start answers");

        let records = await_records(&path, 3).await;
        let dispatch = only_event(&records, "dispatch");
        let terminal = only_event(&records, "terminal");
        assert_eq!(
            dispatch["rrids"], terminal["rrids"],
            "{dispatch} / {terminal}"
        );
    }

    /// A load landing between a nothing-loaded transfer's two holds: the
    /// transfer forks onto the loaded template, and its record names it.
    #[tokio::test]
    async fn audit_transfer_loaded_between_the_holds_names_the_loaded_template() {
        let (server, session, _dir, path) = audited_server();
        seed_unloaded_host(&session, "attached-host").await;
        // In-flight work the transfer's exclusive hold queues behind.
        let busy = session.scoped_lock(Some(BUSY_RRID)).await;

        let call = audited_call(&server, "put", json!({"filename": "f", "content": "x"}));
        let land = async {
            // Queued: the transfer has left its first hold for the exclusive one.
            session.await_exclusive_waiter().await;
            seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;
            drop(busy);
        };
        let (response, ()) = tokio::join!(call, land);

        let text = response_text(&response.expect("put dispatches"));
        assert!(
            text.contains(AUDIT_HOST) && !text.contains("attached-host"),
            "the upload went to the loaded template: {text}"
        );
        let records = audit_records(&path);
        assert_eq!(records.len(), 2, "put mutates: intent then outcome");
        let outcome = &records[1];
        assert_eq!(outcome["rrids"], json!([AUDIT_RRID]), "{outcome}");
        assert_eq!(outcome["hosts"], json!([AUDIT_HOST]), "{outcome}");
    }

    /// With two templates loaded and none named, a transfer and a document
    /// tool refuse as ambiguous, so their records name no template.
    #[tokio::test]
    async fn audit_ambiguous_template_tools_name_no_template() {
        let (server, session, _dir, path) = audited_server();
        seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;
        add_template(
            &mut *session.session().lock().await,
            "SUSE:Maintenance:2:2",
            "second-host",
        );

        let _ = audited_call(&server, "put", json!({"filename": "f", "content": "x"})).await;
        let _ = audited_call(&server, "report_sections", json!({})).await;

        let records = audit_records(&path);
        let outcomes: Vec<&Value> = records
            .iter()
            .filter(|r| r["event"] != json!("intent"))
            .collect();
        assert_eq!(outcomes.len(), 2, "{records:?}");
        for record in outcomes {
            assert_eq!(record["outcome"], json!("error"), "{record}");
            assert_eq!(record["rrids"], json!([]), "{record}");
            assert_eq!(record["hosts"], json!([]), "{record}");
        }
    }

    /// A transfer and a document tool naming a template that is not loaded are
    /// refused, so their records name no template.
    #[tokio::test]
    async fn audit_unloaded_named_template_tools_name_no_template() {
        let (server, session, _dir, path) = audited_server();
        seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;
        let unloaded = json!("SUSE:Maintenance:9:9");

        let put = json!({"filename": "f", "content": "x", "template": unloaded});
        let _ = audited_call(&server, "put", put).await;
        let _ = audited_call(&server, "report_sections", json!({"template": unloaded})).await;

        let records = audit_records(&path);
        let outcomes: Vec<&Value> = records
            .iter()
            .filter(|r| r["event"] != json!("intent"))
            .collect();
        assert_eq!(outcomes.len(), 2, "{records:?}");
        for record in outcomes {
            assert_eq!(record["outcome"], json!("error"), "{record}");
            assert_eq!(record["rrids"], json!([]), "{record}");
            assert_eq!(record["hosts"], json!([]), "{record}");
        }
    }

    /// A document tool queued behind a load acts on the loaded template, so
    /// its record names that template.
    #[tokio::test]
    async fn audit_document_tool_queued_behind_a_load_names_the_loaded_template() {
        let (server, session, _dir, path) = audited_server();
        let load = session.exclusive_lock().await.expect("exclusive hold");

        // Read-only, so no intent write: its first poll runs up to the gate.
        let call = audited_call(&server, "report_sections", json!({}));
        let land = async {
            seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;
            drop(load);
        };
        let (_, ()) = tokio::join!(call, land);

        let records = audit_records(&path);
        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(records[0]["rrids"], json!([AUDIT_RRID]), "{}", records[0]);
        assert_eq!(records[0]["hosts"], json!([AUDIT_HOST]), "{}", records[0]);
    }

    /// A transfer cancelled before it takes its holds ran on no session, so its
    /// record names no host.
    #[tokio::test]
    async fn audit_transfer_cancelled_before_its_holds_names_no_host() {
        let (server, session, _dir, path) = audited_server();
        seed_unloaded_host(&session, AUDIT_HOST).await;
        // A load in flight, which the transfer's first hold waits on.
        let _load = session.exclusive_lock().await.expect("exclusive hold");
        let ct = CancellationToken::new();
        ct.cancel();

        server
            .dispatch_audited(
                &server.test_session(),
                "put",
                json!({"filename": "f", "content": "x"})
                    .as_object()
                    .expect("kwargs object"),
                None,
                &ct,
                None,
                None,
            )
            .await
            .expect_err("the cancel wins");

        let records = audit_records(&path);
        assert_eq!(records.len(), 2, "put mutates: intent then outcome");
        assert_eq!(records[1]["outcome"], json!("error"), "{}", records[1]);
        assert_eq!(records[1]["rrids"], json!([]), "{}", records[1]);
        assert_eq!(records[1]["hosts"], json!([]), "{}", records[1]);
    }

    /// A background start refused at the job cap mints no job, so its record
    /// names no template.
    #[tokio::test]
    async fn audit_refused_background_start_names_no_template() {
        let (server, session, _dir, path) = audited_server_with(|c| c.mcp_max_active_jobs = 1);
        seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;
        let _running = start_endless_job(&session);

        let response = audited_call(
            &server,
            "run",
            json!({"command": ["true"], "background": true}),
        )
        .await
        .expect("a refused start still answers");
        let text = response_text(&response);
        assert!(text.contains("too many active jobs"), "{text}");

        let records = audit_records(&path);
        let outcome = only_event(&records, "call");
        assert_eq!(outcome["outcome"], json!("error"), "{outcome}");
        assert_eq!(outcome["rrids"], json!([]), "{outcome}");
        assert_eq!(outcome["hosts"], json!([]), "{outcome}");
    }

    #[tokio::test]
    async fn audit_report_write_value_is_fingerprinted_not_stored() {
        let (server, _session, _dir, path) = audited_server();
        let secret = "REPORT-FREE-TEXT-7f3a";
        let _ = audited_call(
            &server,
            "report_section_write",
            json!({"section": "comment", "value": secret}),
        )
        .await;
        let raw = std::fs::read_to_string(&path).expect("sink readable");
        assert!(!raw.contains(secret), "value never verbatim: {raw}");
        let records = audit_records(&path);
        assert_eq!(records.len(), 2, "a write tool records intent then outcome");
        for record in &records {
            assert_eq!(record["args"]["value"]["bytes"], json!(secret.len()));
            assert_eq!(record["args"]["section"], json!("comment"));
        }
    }

    #[tokio::test]
    async fn unaudited_dispatch_records_scope() {
        // An unaudited template-scoped call records its scope for the call
        // log, audited or not.
        use crate::tools::tool_routes;
        let registry = Arc::new(register_all());
        let routes = tool_routes(&registry);
        let scoped = routes.get("list_hosts").expect("list_hosts route").clone();

        let plain = McpSession::new(Config::default());
        assert!(!plain.auditing(), "no sink means auditing off");
        seed_audit_host(&plain, MockConnection::new(AUDIT_HOST)).await;
        let dispatched = dispatch_tool(
            &registry,
            &plain,
            &scoped,
            json!({}).as_object().expect("kwargs object"),
            None,
            None,
        )
        .await;
        assert_eq!(
            dispatched.scope,
            CallScope::Templates(vec![AUDIT_RRID.to_owned()]),
            "the call log keys by the resolved scope without an audit sink"
        );

        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = test_config();
        config.mcp_audit_log = Some(dir.path().join("audit.jsonl"));
        let audited = McpSession::new(config);
        assert!(audited.auditing(), "sink on means auditing on");
        seed_audit_host(&audited, MockConnection::new(AUDIT_HOST)).await;
        let dispatched = dispatch_tool(
            &registry,
            &audited,
            &scoped,
            json!({}).as_object().expect("kwargs object"),
            None,
            None,
        )
        .await;
        assert_eq!(
            dispatched.scope,
            CallScope::Templates(vec![AUDIT_RRID.to_owned()])
        );
    }

    /// A route call without `template=`, no audit sink, one template loaded:
    /// the entry lands under that template by resolved scope, not by kwarg.
    /// Kills the route-arm scope resolved only when auditing.
    #[tokio::test]
    async fn scoped_route_call_keys_by_scope_without_audit_or_kwarg() {
        let session = McpSession::new(test_config());
        assert!(!session.auditing(), "no sink means auditing off");
        seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;
        let server = McpServer::new(Arc::new(register_all()), session.clone());

        audited_call(&server, "list_hosts", json!({}))
            .await
            .expect("list_hosts answers");
        let ring = session.call_log_view(Some(AUDIT_RRID), false, 0, 100);
        let calls = ring["templates"][0]["calls"].as_array().expect("calls");
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(calls[0]["tool"], "list_hosts");
    }

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn traceparent_flows_to_record_and_otlp() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let (mock, bodies) = otlp_mock().await;
        let endpoint = format!("{}/v1/logs", mock.uri());
        let exporter = otlp_exporter(&endpoint);
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("audit.jsonl");
        let mut config = test_config();
        config.mcp_audit_log = Some(path.clone());
        let registry = Arc::new(register_all());
        let session = McpSession::new_with_otel(config, "stdio", Some(exporter.clone()));
        let server = McpServer::new(registry, session);
        let traceparent = "00-0af7651916cd43dd8448eb211c80319c-00f067aa0ca902b7-01";

        audited_call_traced(&server, "whoami", json!({}), Some(traceparent), None)
            .await
            .expect("traced call succeeds");
        let records = audit_records(&path);
        assert_eq!(records[0]["trace"], json!(traceparent));
        tokio::time::sleep(std::time::Duration::from_millis(900)).await;
        let body = bodies.lock().expect("body").clone();
        // Raw trace bytes ride the OTLP record alongside the JSONL body.
        let trace_bytes = [0x0a, 0xf7, 0x65, 0x19, 0x16, 0xcd, 0x43, 0xdd];
        assert!(
            body.windows(trace_bytes.len()).any(|w| w == trace_bytes),
            "trace_id bytes present in OTLP"
        );
        exporter.shutdown().await;
    }

    #[tokio::test]
    async fn trace_pair_flows_to_intent_and_outcome_identically() {
        // A mutating tool writes both records; the pair must carry the
        // identical trace context. `unload` mutates (and is not denied),
        // so it writes intent then outcome even for an unloaded RRID.
        let (server, _session, _dir, path) = audited_server();
        assert!(
            !server.surface.read_only_tools.contains("unload"),
            "unload mutates, so it writes intent then outcome"
        );
        let traceparent = "00-0af7651916cd43dd8448eb211c80319c-00f067aa0ca902b7-01";
        let tracestate = "rojo=00f067aa0ca902b7,congo=t61rcWkgMzE";

        audited_call_traced(
            &server,
            "unload",
            json!({"rrid": "SUSE:Maintenance:9:9"}),
            Some(traceparent),
            Some(tracestate),
        )
        .await
        .expect("traced call answers");
        let records = audit_records(&path);
        assert_eq!(records.len(), 2, "intent then outcome: {records:?}");
        assert_eq!(records[0]["event"], json!("intent"));
        for record in &records {
            assert_eq!(record["trace"], json!(traceparent));
            assert_eq!(record["tracestate"], json!(tracestate));
        }
    }

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn malformed_trace_context_is_dropped_not_stored() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        // Every malformed or oversized variant leaves the keys absent while
        // the call still succeeds — never an error, never a refusal.
        let valid = "00-0af7651916cd43dd8448eb211c80319c-00f067aa0ca902b7-01";
        let long = format!("a={}", "x".repeat(600));
        let over: Vec<String> = (0..33).map(|i| format!("k{i:02}=v")).collect();
        let cases: Vec<(Option<String>, Option<String>)> = vec![
            (
                Some("01-0af7651916cd43dd8448eb211c80319c-00f067aa0ca902b7-01".to_owned()),
                None,
            ),
            (Some(valid.to_uppercase()), None),
            (
                Some("00-00000000000000000000000000000000-00f067aa0ca902b7-01".to_owned()),
                None,
            ),
            (
                Some("00-0af7651916cd43dd8448eb211c80319c-0000000000000000-01".to_owned()),
                None,
            ),
            (None, Some(long)),
            (None, Some("UPPER=1".to_owned())),
            (None, Some("a=,b=2".to_owned())),
            (None, Some("a.b=1".to_owned())),
            (None, Some("9key=1".to_owned())),
            (None, Some("a@b@c=1".to_owned())),
            (None, Some(over.join(","))),
        ];
        for (traceparent, tracestate) in &cases {
            let (server, _session, _dir, path) = audited_server();
            audited_call_traced(
                &server,
                "whoami",
                json!({}),
                traceparent.as_deref(),
                tracestate.as_deref(),
            )
            .await
            .expect("a dropped context never fails the call");
            let records = audit_records(&path);
            assert_eq!(records.len(), 1, "one outcome record");
            assert!(
                records[0].get("trace").is_none(),
                "no unvalidated trace: {}",
                records[0]
            );
            assert!(
                records[0].get("tracestate").is_none(),
                "no unvalidated tracestate: {}",
                records[0]
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn mixed_validity_trace_context_records_only_the_valid_half() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        // Validity is per field: a good traceparent survives a bad tracestate
        // and vice versa, with the surviving half verbatim.
        let valid_tp = "00-0af7651916cd43dd8448eb211c80319c-00f067aa0ca902b7-01";
        let valid_ts = "rojo=00f067aa0ca902b7";
        for (traceparent, tracestate, want_trace, want_state) in [
            (Some(valid_tp), Some("UPPER=1"), true, false),
            (
                Some("01-0af7651916cd43dd8448eb211c80319c-00f067aa0ca902b7-01"),
                Some(valid_ts),
                false,
                true,
            ),
        ] {
            let (server, _session, _dir, path) = audited_server();
            audited_call_traced(&server, "whoami", json!({}), traceparent, tracestate)
                .await
                .expect("a half-dropped context never fails the call");
            let records = audit_records(&path);
            assert_eq!(records.len(), 1, "one outcome record");
            assert_eq!(
                records[0].get("trace").is_some(),
                want_trace,
                "trace presence: {}",
                records[0]
            );
            assert_eq!(
                records[0].get("tracestate").is_some(),
                want_state,
                "tracestate presence: {}",
                records[0]
            );
            if want_trace {
                assert_eq!(records[0]["trace"], json!(traceparent));
            }
            if want_state {
                assert_eq!(records[0]["tracestate"], json!(tracestate));
            }
        }
    }

    #[tokio::test]
    async fn malformed_trace_context_leaves_no_intent_record_trace() {
        // A mutating tool writes both records; a dropped context must stay
        // out of the intent one too, not just the outcome.
        let (server, _session, _dir, path) = audited_server();
        assert!(
            !server.surface.read_only_tools.contains("unload"),
            "unload mutates, so it writes intent then outcome"
        );
        audited_call_traced(
            &server,
            "unload",
            json!({"rrid": "SUSE:Maintenance:9:9"}),
            Some("01-0af7651916cd43dd8448eb211c80319c-00f067aa0ca902b7-01"),
            Some("UPPER=1"),
        )
        .await
        .expect("a dropped context never fails the call");

        let records = audit_records(&path);
        assert_eq!(records.len(), 2, "intent then outcome: {records:?}");
        assert_eq!(records[0]["event"], json!("intent"));
        for record in &records {
            assert!(
                record.get("trace").is_none(),
                "no unvalidated trace: {record}"
            );
            assert!(
                record.get("tracestate").is_none(),
                "no unvalidated tracestate: {record}"
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn traced_and_untraced_replies_are_byte_identical() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        // Presence of trace context must not change a response byte: the
        // same shape pin as `audit_unset_sink_is_byte_identical`.
        async fn reply(traceparent: Option<&str>, tracestate: Option<&str>) -> CallToolResult {
            let (server, _session, _dir, _path) = audited_server();
            let response =
                audited_call_traced(&server, "whoami", json!({}), traceparent, tracestate)
                    .await
                    .expect("whoami succeeds");
            complete_result(&response).clone()
        }

        let plain = reply(None, None).await;
        let traced = reply(
            Some("00-0af7651916cd43dd8448eb211c80319c-00f067aa0ca902b7-01"),
            Some("rojo=00f067aa0ca902b7"),
        )
        .await;
        assert_eq!(
            plain, traced,
            "trace context must not change a response byte"
        );
    }

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn response_bytes_sized_for_ok_absent_for_unknown() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("audit.jsonl");
        let mut config = test_config();
        config.mcp_audit_log = Some(path.clone());
        let registry = Arc::new(register_all());
        let session = McpSession::new(config);
        let server = McpServer::new(registry, session);

        audited_call(&server, "whoami", json!({}))
            .await
            .expect("whoami succeeds");
        let records = audit_records(&path);
        assert!(
            records[0]["response_bytes"].as_u64().unwrap_or(0) > 0,
            "ok response is sized"
        );

        audited_call(&server, "shell", json!({}))
            .await
            .expect_err("unknown tool rejected");
        let records = audit_records(&path);
        assert_eq!(records.len(), 3, "whoami's record, then shell's pair");
        assert!(
            records[1].get("response_bytes").is_none(),
            "an intent record is unsized: nothing has answered yet"
        );
        assert!(
            records[2].get("response_bytes").is_none(),
            "protocol errors are unsized"
        );
    }

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn transport_labels_follow_the_session() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        async fn transport_of(transport: &'static str) -> Value {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join("audit.jsonl");
            let mut config = test_config();
            config.mcp_audit_log = Some(path.clone());
            let registry = Arc::new(register_all());
            let session = McpSession::new_with_transport(config, transport);
            let server = McpServer::new(registry, session);
            audited_call(&server, "whoami", json!({}))
                .await
                .expect("whoami succeeds");
            audit_records(&path).pop().expect("one record")
        }

        assert_eq!(transport_of("stdio").await["transport"], json!("stdio"));
        assert_eq!(transport_of("http").await["transport"], json!("http"));
    }

    /// A down/slow disk must not stall the dispatch worker: every blocking
    /// audit syscall rides `spawn_blocking`.
    ///
    /// The `AUDIT_TEST_DELAY_MS` hook sleeps inside the blocking `open_sink`,
    /// so inline dispatch would park the only worker thread while offloaded
    /// dispatch leaves it free for a concurrent ticker. Single-threaded
    /// runtime on purpose: on a multi-thread pool a parked worker is masked
    /// by its siblings and the test could not fail. The sink filename carries
    /// the `slow-sink` fragment the hook gates on, so concurrent tests on
    /// other temp paths never observe the delay.
    #[tokio::test(flavor = "current_thread")]
    #[serial_test::serial(audit_delay)]
    async fn audit_slow_sink_never_stalls_the_worker() {
        use std::sync::atomic::Ordering;
        use std::time::{Duration, Instant};

        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                crate::audit::AUDIT_TEST_DELAY_MS.store(0, Ordering::Relaxed);
            }
        }
        let _reset = Reset;
        crate::audit::AUDIT_TEST_DELAY_MS.store(300, Ordering::Relaxed);

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("slow-sink-audit.jsonl");
        let mut config = test_config();
        config.mcp_audit_log = Some(path.clone());
        let registry = Arc::new(register_all());
        let session = McpSession::new(config);
        let server = McpServer::new(registry, session);

        let ticks = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let ticker = tokio::spawn({
            let ticks = Arc::clone(&ticks);
            async move {
                for _ in 0..100 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    ticks.fetch_add(1, Ordering::Relaxed);
                }
            }
        });

        let start = Instant::now();
        // A mutating tool, so the two blocking opens under test are the intent
        // append and the outcome append.
        audited_call(&server, "unload", json!({"rrid": "SUSE:Maintenance:9:9"}))
            .await
            .expect("slow sink still answers");
        let ticks_during = ticks.load(Ordering::Relaxed);
        ticker.await.expect("ticker joins");
        let elapsed = start.elapsed();

        // Anti-vacuity: the hook really slept, once per append.
        assert!(
            elapsed >= Duration::from_millis(600),
            "hook must fire twice, took only {elapsed:?}"
        );
        assert!(
            ticks_during >= 10,
            "worker stalled on slow sink: only {ticks_during} ticks during {elapsed:?}"
        );
        assert_eq!(audit_records(&path).len(), 2, "both records still landed");
    }

    // ------------------------------------------------------ session handles

    /// An http front over a registry auditing to a temp file.
    fn audited_front() -> (
        SessionRegistry,
        McpServer,
        tempfile::TempDir,
        std::path::PathBuf,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("audit.jsonl");
        let mut config = test_config();
        config.mcp_audit_log = Some(path.clone());
        let reg = SessionRegistry::new(Arc::new(register_all()), config);
        let server = reg.front();
        (reg, server, dir, path)
    }

    /// Drive [`McpServer::call_resolved`] the way `call_tool` does.
    async fn resolved_call(
        server: &McpServer,
        tool: &str,
        kwargs: Value,
        meta: Value,
    ) -> Result<CallToolResponse, McpError> {
        server
            .call_resolved(
                tool,
                kwargs.as_object().cloned().expect("kwargs object"),
                meta.as_object().expect("meta object"),
                None,
                &CancellationToken::new(),
                None,
                None,
            )
            .await
    }

    fn opened_handle(response: &CallToolResponse) -> String {
        assert_ne!(
            complete_result(response).is_error,
            Some(true),
            "{response:?}"
        );
        let payload: Value = serde_json::from_str(&response_text(response)).expect("JSON");
        payload["session"].as_str().expect("session").to_owned()
    }

    #[tokio::test]
    async fn a_stateless_call_without_a_handle_is_refused_and_leaves_no_trace() {
        let (reg, server, _dir, path) = audited_front();

        let response = resolved_call(&server, "whoami", json!({}), json!({}))
            .await
            .expect("a refusal is a tool result, not a protocol error");

        assert_eq!(complete_result(&response).is_error, Some(true));
        assert!(
            response_text(&response).contains("session_open"),
            "names the way out: {}",
            response_text(&response)
        );
        assert_eq!(reg.live_count(), 0, "no session minted");
        assert!(
            !path.exists() || audit_records(&path).is_empty(),
            "nothing ran, so nothing is attributed"
        );
    }

    #[tokio::test]
    async fn the_handle_never_reaches_the_audit_log() {
        let (reg, server, _dir, path) = audited_front();

        let opened = resolved_call(&server, "session_open", json!({}), json!({}))
            .await
            .expect("session_open");
        let handle = opened_handle(&opened);
        assert_eq!(reg.live_count(), 1, "stateless open mints a handle session");

        // A mutating call carrying the handle both ways, so an intent record
        // exists to leak it.
        let closed = resolved_call(
            &server,
            "session_close",
            json!({}),
            json!({ SESSION_META_KEY: handle }),
        )
        .await
        .expect("meta-carried close");
        assert_ne!(complete_result(&closed).is_error, Some(true), "{closed:?}");
        let opened = resolved_call(&server, "session_open", json!({}), json!({}))
            .await
            .expect("second open");
        let handle = opened_handle(&opened);
        let closed = resolved_call(
            &server,
            "session_close",
            json!({ "session": handle }),
            json!({}),
        )
        .await
        .expect("arg-carried close");
        assert_ne!(complete_result(&closed).is_error, Some(true), "{closed:?}");

        let records = audit_records(&path);
        assert!(
            records.len() >= 6,
            "intent + outcome per mutating call: {records:?}"
        );
        for record in &records {
            assert!(
                record["args"].get("session").is_none(),
                "the handle argument is stripped before the record: {record}"
            );
        }
        let file = std::fs::read_to_string(&path).expect("sink readable");
        assert!(
            !file.contains(&handle) && !file.contains("mtui_s_"),
            "no handle value appears anywhere in the log: {file}"
        );
    }

    #[tokio::test]
    async fn a_refused_open_is_not_audited_and_a_failed_intent_releases_the_mint() {
        // Cap full: a refusal before any session resolves.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("audit.jsonl");
        let mut config = test_config();
        config.mcp_audit_log = Some(path.clone());
        config.mcp_session_cap = 0;
        let reg = SessionRegistry::new(Arc::new(register_all()), config);
        let response = resolved_call(&reg.front(), "session_open", json!({}), json!({}))
            .await
            .expect("refusal");
        assert_eq!(complete_result(&response).is_error, Some(true));
        assert!(response_text(&response).contains("session registry full"));
        assert!(!path.exists() || audit_records(&path).is_empty());

        // An unwritable sink refuses the intent record, so nothing ran: the
        // session minted for it must not linger holding a slot.
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = test_config();
        config.mcp_audit_log = Some(dir.path().to_path_buf());
        let reg = SessionRegistry::new(Arc::new(register_all()), config);
        let result = resolved_call(&reg.front(), "session_open", json!({}), json!({})).await;
        assert!(result.is_err(), "intent write failure refuses the call");
        assert_eq!(reg.live_count(), 0, "the unannounced session was released");
    }

    #[tokio::test]
    async fn an_unknown_handle_is_refused_on_every_binding() {
        let reg = SessionRegistry::new(Arc::new(register_all()), test_config());
        let fixed = server_with(test_config());
        let connection = reg.try_make_server().expect("connection");
        for server in [reg.front(), fixed, connection] {
            let response = resolved_call(
                &server,
                "whoami",
                json!({ "session": "mtui_s_not-minted-here" }),
                json!({}),
            )
            .await
            .expect("refusal");
            assert_eq!(complete_result(&response).is_error, Some(true));
            assert!(response_text(&response).contains("unknown or expired session"));
        }
        // A handle minted elsewhere is as unknown as a made-up one.
        let other = SessionRegistry::new(Arc::new(register_all()), test_config());
        let foreign = other.mint_handle_session().expect("mint");
        let response = resolved_call(
            &reg.front(),
            "whoami",
            json!({ "session": foreign.handle().expose() }),
            json!({}),
        )
        .await
        .expect("refusal");
        assert_eq!(complete_result(&response).is_error, Some(true));
    }

    /// Kills: the foreign arm of `unknown_handle` (the refusal then reads as a
    /// merely expired handle and names neither instance).
    #[tokio::test]
    async fn a_previous_instance_handle_is_named_as_such_on_every_binding() {
        let reg = SessionRegistry::new(Arc::new(register_all()), test_config());
        let current = mtui_core::Instance::current();
        let mut previous = mtui_core::Instance::mint();
        while previous.id() == current.id() {
            previous = mtui_core::Instance::mint();
        }
        let handle = crate::instance_ids::handle(&previous, "c2VjcmV0");
        let expected = format!(
            "session handle belonged to another mtui-mcp instance {} (this is {}, started {}), \
             so its templates, hosts and jobs are not reachable here; for any job it ran, its \
             outcome is unknown here, so check the hosts (list_locks, list_history); call \
             `session_open` for a new one and pass its handle as `session`",
            previous.id(),
            current.id(),
            current.started_utc()
        );
        let connection = reg.try_make_server().expect("connection");
        for server in [reg.front(), server_with(test_config()), connection] {
            let response =
                resolved_call(&server, "whoami", json!({ "session": handle }), json!({}))
                    .await
                    .expect("refusal");
            assert_eq!(complete_result(&response).is_error, Some(true));
            assert_eq!(response_text(&response), expected);
        }
    }

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn an_implicit_session_runs_calls_with_or_without_its_handle() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let reg = SessionRegistry::new(Arc::new(register_all()), test_config());
        for server in [
            server_with(test_config()),
            reg.try_make_server().expect("conn"),
        ] {
            let own = server.test_session();
            let bare = resolved_call(&server, "whoami", json!({}), json!({}))
                .await
                .expect("whoami");
            assert_ne!(complete_result(&bare).is_error, Some(true), "{bare:?}");
            let named = resolved_call(
                &server,
                "whoami",
                json!({ "session": own.handle().expose() }),
                json!({}),
            )
            .await
            .expect("whoami");
            assert_ne!(complete_result(&named).is_error, Some(true), "{named:?}");
        }
    }

    #[test]
    fn the_tool_argument_wins_over_meta_and_is_removed() {
        let meta = json!({ SESSION_META_KEY: "from-meta" });
        let meta = meta.as_object().expect("object");

        let mut kwargs = json!({ "session": "from-arg", "x": 1 })
            .as_object()
            .cloned()
            .expect("object");
        assert_eq!(
            take_presented_handle(&mut kwargs, meta),
            Ok(Some("from-arg".to_owned()))
        );
        assert!(
            !kwargs.contains_key("session"),
            "stripped for everything downstream"
        );
        assert!(kwargs.contains_key("x"), "other arguments untouched");

        assert_eq!(
            take_presented_handle(&mut Map::new(), meta),
            Ok(Some("from-meta".to_owned()))
        );
        assert_eq!(
            take_presented_handle(&mut Map::new(), &Map::new()),
            Ok(None)
        );
    }

    #[test]
    fn null_means_absent_and_anything_but_a_string_is_refused() {
        let meta = json!({ SESSION_META_KEY: "from-meta" });
        let meta = meta.as_object().expect("object");
        let take = |kwargs: Value, meta: &Map<String, Value>| {
            take_presented_handle(&mut kwargs.as_object().cloned().expect("object"), meta)
        };

        // `null` is how a client says "unused optional parameter".
        assert_eq!(take(json!({ "session": null }), &Map::new()), Ok(None));
        assert_eq!(
            take(json!({ "session": null }), meta),
            Ok(Some("from-meta".to_owned())),
            "a null argument does not hide the _meta handle"
        );
        let null_meta = json!({ SESSION_META_KEY: null });
        assert_eq!(
            take(json!({}), null_meta.as_object().expect("object")),
            Ok(None)
        );

        for bad in [json!(""), json!(7), json!(true), json!({}), json!([])] {
            let refused = take(json!({ "session": bad }), meta).expect_err("refused");
            assert!(refused.contains("non-empty string"), "{bad}: {refused}");
        }
        let bad_meta = json!({ SESSION_META_KEY: 7 });
        assert!(take(json!({}), bad_meta.as_object().expect("object")).is_err());
    }

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_null_or_malformed_session_argument_on_an_implicit_session() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let reg = SessionRegistry::new(Arc::new(register_all()), test_config());
        for server in [
            server_with(test_config()),
            reg.try_make_server().expect("connection"),
        ] {
            let null = resolved_call(&server, "whoami", json!({ "session": null }), json!({}))
                .await
                .expect("whoami");
            assert_ne!(complete_result(&null).is_error, Some(true), "{null:?}");

            let empty = resolved_call(&server, "whoami", json!({ "session": "" }), json!({}))
                .await
                .expect("refusal");
            assert_eq!(complete_result(&empty).is_error, Some(true));
            assert!(response_text(&empty).contains("non-empty string"));
        }
    }

    #[tokio::test]
    async fn a_refused_open_releases_the_session_it_minted() {
        let reg = SessionRegistry::new(Arc::new(register_all()), test_config());
        let server = reg.front();
        for _ in 0..3 {
            let refused = resolved_call(&server, "session_open", json!({ "x": 1 }), json!({}))
                .await
                .expect("a tool error, not a protocol error");
            assert_eq!(
                complete_result(&refused).is_error,
                Some(true),
                "{refused:?}"
            );
            assert_eq!(reg.live_count(), 0, "the unannounced session was released");
        }
        let ok = resolved_call(&server, "session_open", json!({}), json!({}))
            .await
            .expect("open");
        assert_eq!(reg.live_count(), 1);
        opened_handle(&ok);
    }

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn every_call_resolving_to_a_session_keeps_it_alive() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let reg = SessionRegistry::new(Arc::new(register_all()), test_config());
        for server in [
            server_with(test_config()),
            reg.try_make_server().expect("connection"),
        ] {
            let session = server.test_session();
            session.set_last_touch_millis(0);
            resolved_call(&server, "whoami", json!({}), json!({}))
                .await
                .expect("whoami");
            assert!(
                session.last_touch_millis() > 0,
                "touched by a handle-less call"
            );
        }
    }

    #[test]
    fn servers_share_one_surface() {
        let reg = SessionRegistry::new(Arc::new(register_all()), test_config());
        assert!(Arc::ptr_eq(&reg.front().surface, &reg.front().surface));
    }

    /// A session closed while a call runs on it stops being addressable, and closes
    /// again when that call ends: the call may have connected hosts after the
    /// close ran, and nothing else would release them.
    #[tokio::test(start_paused = true)]
    async fn a_session_closed_under_a_running_call_is_closed_again_when_it_ends() {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let registry = registry_with(Probe::stubborn("busy_probe", started_tx));
        let reg = SessionRegistry::new(registry, test_config());
        let server = reg.front();
        let session = reg.mint_handle_session().expect("mint");
        let handle = session.handle().expose().to_owned();

        let ct = CancellationToken::new();
        let call = tokio::spawn({
            let server = server.clone();
            let handle = handle.clone();
            let ct = ct.clone();
            async move {
                resolved_call_with_ct(&server, "busy_probe", json!({ "session": handle }), &ct)
                    .await
            }
        });
        started_rx.await.expect("the call is running");

        // The running call holds the session, so the close gives up.
        assert!(
            !reg.close_handle(&session).await,
            "busy session is not closed"
        );
        assert!(session.is_closed());
        let refused = resolved_call(&server, "whoami", json!({ "session": handle }), json!({}))
            .await
            .expect("refusal");
        assert_eq!(complete_result(&refused).is_error, Some(true));

        // The call connects a host after the close ran, then ends.
        let probe = seed_late_host(&session).await;
        ct.cancel();
        let _ = call.await.expect("call task");
        for _ in 0..50 {
            if probe.is_closed() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            probe.is_closed(),
            "the host connected after the close was released"
        );
    }

    async fn resolved_call_with_ct(
        server: &McpServer,
        tool: &str,
        kwargs: Value,
        ct: &CancellationToken,
    ) -> Result<CallToolResponse, McpError> {
        server
            .call_resolved(
                tool,
                kwargs.as_object().cloned().expect("kwargs object"),
                &Map::new(),
                None,
                ct,
                None,
                None,
            )
            .await
    }

    /// Attach a mock host to `session` the way a call still running on it would.
    async fn seed_late_host(session: &McpSession) -> MockConnection {
        let probe = MockConnection::new("late-host");
        let target =
            Target::with_connection("late-host", TargetState::Enabled, Box::new(probe.clone()));
        session.session().lock().await.targets_mut().add(target);
        probe
    }

    #[test]
    fn every_served_tool_but_session_open_takes_a_session_argument() {
        let server = server_with(Config::default());
        let mut seen = 0;
        for tool in server.surface.tools.iter() {
            let property = tool
                .input_schema
                .get("properties")
                .and_then(|p| p.get("session"));
            if tool.name == SESSION_OPEN {
                assert!(
                    property.is_none(),
                    "session_open mints the handle: {tool:?}"
                );
            } else {
                assert_eq!(
                    property,
                    Some(&json!({"type": "string", "description": "Handle from session_open."})),
                    "{} takes the handle",
                    tool.name
                );
                seen += 1;
            }
        }
        assert!(seen > 50, "the whole surface was checked: {seen}");
    }

    // ---------------------------------------------------------- server shutdown

    const SHUTDOWN_BUDGET: std::time::Duration = std::time::Duration::from_secs(8);

    /// Waits until `mock` took the operation lock.
    async fn await_op_lock(mock: &MockConnection) {
        for _ in 0..2000 {
            if mock.file_contents(mtui_hosts::TARGET_LOCK_PATH).is_some() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("{mock:?} never took the operation lock");
    }

    #[tokio::test(start_paused = true)]
    async fn a_call_arriving_after_shutdown_is_refused_not_started() {
        let refused = |response: &CallToolResponse| {
            assert_eq!(complete_result(response).is_error, Some(true));
            assert_eq!(
                response_text(response),
                "server shutting down; the call was not started"
            );
        };

        let (server, session, _dir, path) = audited_server();
        session.shutdown(SHUTDOWN_BUDGET).await;
        let response = resolved_call(&server, "list_hosts", json!({}), json!({}))
            .await
            .expect("a refusal, not a protocol error");
        refused(&response);
        assert!(
            !path.exists() || audit_records(&path).is_empty(),
            "nothing ran, so nothing is audited"
        );

        let reg = SessionRegistry::new(Arc::new(register_all()), test_config());
        let server = reg.front();
        assert!(reg.shutdown_all(SHUTDOWN_BUDGET).await);
        let response = resolved_call(&server, SESSION_OPEN, json!({}), json!({}))
            .await
            .expect("a refusal, not a protocol error");
        refused(&response);
        assert_eq!(reg.live_count(), 0, "no session was minted");
    }

    #[tokio::test(start_paused = true)]
    async fn an_exclusive_call_holding_the_session_is_evicted_and_every_template_released() {
        let session = McpSession::new(test_config());
        let server = McpServer::new(Arc::new(register_all()), Arc::clone(&session));
        let mut mocks = Vec::new();
        for (rrid, host) in [
            ("SUSE:Maintenance:1:1", "host-a"),
            ("SUSE:Maintenance:2:1", "host-b"),
        ] {
            // A slow disconnect keeps the teardown busy well past the grace.
            let mock = MockConnection::new(host)
                .with_run_delay(std::time::Duration::from_secs(600))
                .with_close_delay(std::time::Duration::from_secs(3));
            let target =
                Target::with_connection(host, TargetState::Enabled, Box::new(mock.clone()));
            let mut guard = session.session().lock().await;
            let mut report = ObsReport::new(guard.config.clone());
            report.base_mut().rrid = Some(RequestReviewID::parse(rrid).expect("rrid"));
            report.base_mut().targets = HostsGroup::new(vec![target], false);
            guard.templates.add(Box::new(report));
            guard.templates.set_active(rrid);
            mocks.push(mock);
        }
        let call = tokio::spawn({
            let server = server.clone();
            async move {
                let result = resolved_call(
                    &server,
                    "run",
                    json!({"command": ["true"], "all_templates": true}),
                    json!({}),
                )
                .await;
                (result, tokio::time::Instant::now())
            }
        });
        await_op_lock(&mocks[0]).await;
        assert!(
            session.session().try_lock().is_err(),
            "fixture: the call holds the session exclusively"
        );

        let began = tokio::time::Instant::now();
        let report = session.shutdown(SHUTDOWN_BUDGET).await;

        assert!(began.elapsed() < SHUTDOWN_BUDGET, "{:?}", began.elapsed());
        assert!(report.complete(), "{:?}", report.lines());
        for mock in &mocks {
            assert!(mock.is_closed(), "{mock:?} disconnected");
            assert!(mock.file_contents(mtui_hosts::TARGET_LOCK_PATH).is_none());
        }
        let (result, answered) = call.await.expect("joins");
        let err = result.expect_err("the interrupted call answers as cancelled");
        assert!(
            answered.duration_since(began) < std::time::Duration::from_secs(2),
            "the reply waits for no release after the grace: {:?}",
            answered.duration_since(began)
        );
        assert!(err.message.starts_with("request cancelled"), "{err:?}");
        assert!(
            !err.message.contains("unlocked"),
            "the teardown released the locks, not a post-abort pass: {err:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_smallest_budget_still_evicts_an_exclusive_call_and_releases_its_template() {
        let session = McpSession::new(test_config());
        let server = McpServer::new(Arc::new(register_all()), Arc::clone(&session));
        let mut mocks = Vec::new();
        for (rrid, host) in [
            ("SUSE:Maintenance:1:1", "host-a"),
            ("SUSE:Maintenance:2:1", "host-b"),
        ] {
            let mock =
                MockConnection::new(host).with_run_delay(std::time::Duration::from_secs(600));
            let target =
                Target::with_connection(host, TargetState::Enabled, Box::new(mock.clone()));
            let mut guard = session.session().lock().await;
            let mut report = ObsReport::new(guard.config.clone());
            report.base_mut().rrid = Some(RequestReviewID::parse(rrid).expect("rrid"));
            report.base_mut().targets = HostsGroup::new(vec![target], false);
            guard.templates.add(Box::new(report));
            guard.templates.set_active(rrid);
            mocks.push(mock);
        }
        let call = tokio::spawn({
            let server = server.clone();
            async move {
                resolved_call(
                    &server,
                    "run",
                    json!({"command": ["true"], "all_templates": true}),
                    json!({}),
                )
                .await
            }
        });
        await_op_lock(&mocks[0]).await;
        assert!(
            session.session().try_lock().is_err(),
            "fixture: the call holds the session exclusively"
        );

        let report = session.shutdown(std::time::Duration::from_secs(1)).await;

        assert!(report.complete(), "{:?}", report.lines());
        for mock in &mocks {
            assert!(mock.is_closed(), "{mock:?} disconnected");
            assert!(mock.file_contents(mtui_hosts::TARGET_LOCK_PATH).is_none());
        }
        call.await
            .expect("joins")
            .expect_err("the interrupted call answers as cancelled");
    }

    /// A wedged audit disk does not hold the release: the host is free long
    /// before the interrupted job's terminal record could be written.
    #[tokio::test]
    #[serial_test::serial(audit_delay)]
    async fn a_slow_audit_sink_does_not_delay_the_release() {
        use std::sync::atomic::Ordering;
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                crate::audit::AUDIT_TEST_DELAY_MS.store(0, Ordering::Relaxed);
            }
        }
        let (server, session, _dir, path) = audited_server_with(|config| {
            let path = config.mcp_audit_log.take().expect("audited");
            config.mcp_audit_log = Some(path.with_file_name("slow-sink-audit.jsonl"));
        });
        let path = path.with_file_name("slow-sink-audit.jsonl");
        let mock =
            MockConnection::new(AUDIT_HOST).with_run_delay(std::time::Duration::from_secs(600));
        seed_audit_host(&session, mock.clone()).await;
        audited_call(
            &server,
            "run",
            json!({"command": ["true"], "background": true}),
        )
        .await
        .expect("background start answers");
        await_op_lock(&mock).await;
        await_records(&path, 2).await;
        let _reset = Reset;
        crate::audit::AUDIT_TEST_DELAY_MS.store(8000, Ordering::Relaxed);

        // Wide enough for a loaded runner: the release takes the 1 s grace,
        // while a release behind the audit write takes the whole budget.
        let budget = std::time::Duration::from_secs(4);
        let began = std::time::Instant::now();
        let closed = tokio::spawn({
            let mock = mock.clone();
            async move {
                while !mock.is_closed() {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                began.elapsed()
            }
        });
        let report = session.shutdown(budget).await;

        assert!(report.complete(), "{:?}", report.lines());
        let closed = closed.await.expect("joins");
        assert!(
            closed < std::time::Duration::from_secs(3),
            "released after the grace, not after the audit write: {closed:?}"
        );
        assert!(
            began.elapsed() < budget + std::time::Duration::from_secs(3),
            "the audit write is bounded by the budget: {:?}",
            began.elapsed()
        );
        assert!(
            report
                .lines()
                .iter()
                .any(|l| l.contains("audit records of interrupted jobs unwritten")),
            "{:?}",
            report.lines()
        );
    }

    #[tokio::test]
    async fn an_interrupted_job_gets_a_terminal_record_with_outcome_interrupted() {
        let (server, session, _dir, path) = audited_server();
        let mock =
            MockConnection::new(AUDIT_HOST).with_run_delay(std::time::Duration::from_secs(600));
        seed_audit_host(&session, mock.clone()).await;
        audited_call(
            &server,
            "run",
            json!({"command": ["true"], "background": true}),
        )
        .await
        .expect("background start answers");
        await_op_lock(&mock).await;

        session.shutdown(std::time::Duration::from_secs(4)).await;

        let records = await_records(&path, 3).await;
        let terminal = only_event(&records, "terminal");
        assert_eq!(terminal["job_state"], json!("cancelled"));
        assert_eq!(terminal["outcome"], json!("interrupted"));
        assert_eq!(terminal["rrids"], json!([AUDIT_RRID]));
        assert_eq!(terminal["hosts"], json!([AUDIT_HOST]));
    }

    /// An audited server over the real commands plus `probe`.
    fn audited_server_over(probe: Probe) -> (McpServer, tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("audit.jsonl");
        let mut config = test_config();
        config.mcp_audit_log = Some(path.clone());
        let server = McpServer::new(registry_with(probe), McpSession::new(config));
        (server, dir, path)
    }

    /// The reply and outcome record of a call to the panicking `panic_probe`.
    async fn panicked_call(probe: Probe) {
        let (server, _dir, path) = audited_server_over(probe);
        let response = audited_call(&server, "panic_probe", json!({}))
            .await
            .expect("a panicked call is answered");

        assert_eq!(complete_result(&response).is_error, Some(true));
        let text = response_text(&response);
        assert!(
            text.contains(
                "internal error: `panic_probe` panicked at crates/mtui-mcp/src/testkit.rs:"
            ),
            "{text}"
        );
        assert!(!text.contains(PANIC_MARKER), "{text}");
        let records = audit_records(&path);
        let intent = only_event(&records, "intent");
        let call = only_event(&records, "call");
        assert_eq!(call["outcome"], json!("panic"));
        assert_eq!(call["intent"], intent["seq"]);
        assert!(!call.to_string().contains(PANIC_MARKER), "{call}");
    }

    #[tokio::test]
    async fn a_panicking_command_tool_is_audited_as_panic_with_its_intent() {
        panicked_call(Probe::panicking("panic_probe").session_level()).await;
    }

    #[tokio::test]
    async fn a_panic_outside_the_dispatch_still_writes_the_outcome_record() {
        panicked_call(Probe::panicking_before_dispatch("panic_probe").session_level()).await;
    }

    /// An `ObsReport` whose next `base()` borrow panics once armed: a
    /// document tool that has recorded its scope and then dies reading.
    struct PanickingReport {
        inner: ObsReport,
        armed: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait::async_trait]
    impl TestReport for PanickingReport {
        fn base(&self) -> &mtui_testreport::TestReportBase {
            assert!(
                !self.armed.swap(false, std::sync::atomic::Ordering::SeqCst),
                "{PANIC_MARKER} reading the report"
            );
            self.inner.base()
        }
        fn base_mut(&mut self) -> &mut mtui_testreport::TestReportBase {
            self.inner.base_mut()
        }
        fn update_repos_parser(
            &self,
        ) -> std::collections::HashMap<mtui_types::SystemProduct, String> {
            self.inner.update_repos_parser()
        }
    }

    #[tokio::test]
    async fn a_document_tool_that_panics_keeps_its_scope_in_the_outcome_record() {
        let (server, session, _dir, path) = audited_server();
        let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        {
            let mut guard = session.session().lock().await;
            let mut inner = ObsReport::new(guard.config.clone());
            inner.base_mut().rrid = Some(RequestReviewID::parse(AUDIT_RRID).expect("rrid"));
            guard.templates.add(Box::new(PanickingReport {
                inner,
                armed: Arc::clone(&armed),
            }));
            guard.templates.set_active(AUDIT_RRID);
        }
        armed.store(true, std::sync::atomic::Ordering::SeqCst);

        let response = audited_call(&server, "report_sections", json!({}))
            .await
            .expect("a panicked call is answered");

        assert!(
            !armed.load(std::sync::atomic::Ordering::SeqCst),
            "fixture: the report was read"
        );
        let text = response_text(&response);
        assert!(text.contains("`report_sections` panicked"), "{text}");
        let call = only_event(&audit_records(&path), "call").clone();
        assert_eq!(call["outcome"], json!("panic"), "{call}");
        assert_eq!(call["rrids"], json!([AUDIT_RRID]), "{call}");
    }

    /// A session whose active report has a document and keeps its working
    /// directory in `dir`, so the file tools list it and a write saves there.
    async fn seed_document(session: &McpSession, dir: &std::path::Path) {
        let mut guard = session.session().lock().await;
        let mut report = ObsReport::new(guard.config.clone());
        report.base_mut().rrid = Some(RequestReviewID::parse(AUDIT_RRID).expect("rrid"));
        report.base_mut().document = Some(
            mtui_types::fixtures::MAINTENANCE_OBS
                .parse()
                .expect("fixture document"),
        );
        report.base_mut().path = Some(dir.join("log"));
        report.base_mut().document_etag = Some("\"e1\"".to_owned());
        guard.templates.add(Box::new(report));
        guard.templates.set_active(AUDIT_RRID);
    }

    /// `tool`'s reply and outcome record when its blocking task panics.
    async fn tripped(server: &McpServer, path: &std::path::Path, tool: &str, kwargs: Value) {
        let tripwire = crate::lock_board::Caller {
            tool: tool.to_owned(),
            job: Some(crate::panic_guard::TRIP_JOB.to_owned()),
            ..Default::default()
        };
        let response = tripwire
            .scope(audited_call(server, tool, kwargs))
            .await
            .expect("a panicked call is answered");

        let text = response_text(&response);
        // Where the blocking task panicked, carried over from its thread.
        assert!(
            text.contains(&format!(
                "`{tool}` panicked at crates/mtui-mcp/src/panic_guard.rs:"
            )),
            "{text}"
        );
        assert!(!text.contains(PANIC_MARKER), "{text}");
        let call = only_event(&audit_records(path), "call").clone();
        assert_eq!(call["outcome"], json!("panic"), "{call}");
        assert!(!call.to_string().contains(PANIC_MARKER), "{call}");
    }

    #[tokio::test]
    async fn a_panicking_file_task_is_a_panic_not_a_refusal() {
        let (server, session, dir, path) = audited_server();
        seed_document(&session, dir.path()).await;
        tripped(&server, &path, "report_files", json!({})).await;
    }

    #[tokio::test]
    async fn a_panicking_save_is_a_panic_not_an_unsaved_note() {
        let (server, session, dir, path) = audited_server();
        seed_document(&session, dir.path()).await;
        tripped(
            &server,
            &path,
            "report_section_write",
            json!({"section": "verdict", "value": "PASSED"}),
        )
        .await;
    }

    /// The reply of `tool` with `kwargs`, which must be the quarantine refusal
    /// `panicked` left on the audited template.
    async fn quarantined(server: &McpServer, tool: &str, kwargs: Value, panicked: &str) {
        let response = audited_call(server, tool, kwargs).await.expect("answered");
        assert_eq!(complete_result(&response).is_error, Some(true));
        let text = response_text(&response);
        assert!(
            text.contains(&format!(
                "template {AUDIT_RRID} is quarantined: `{panicked}` panicked on it at \
                 crates/mtui-mcp/src/panic_guard.rs:"
            )),
            "{text}"
        );
    }

    #[tokio::test]
    async fn a_panicked_document_write_quarantines_its_template_for_writes() {
        let (server, session, dir, path) = audited_server();
        seed_document(&session, dir.path()).await;
        let write = json!({"section": "verdict", "value": "PASSED"});
        tripped(&server, &path, "report_section_write", write.clone()).await;

        quarantined(
            &server,
            "report_section_write",
            write,
            "report_section_write",
        )
        .await;
        quarantined(
            &server,
            "put",
            json!({"filename": "a.sh", "content": "x"}),
            "report_section_write",
        )
        .await;
        let read = audited_call(
            &server,
            "report_section_read",
            json!({"section": "verdict"}),
        )
        .await
        .expect("answered");
        assert_ne!(
            complete_result(&read).is_error,
            Some(true),
            "{}",
            response_text(&read)
        );
    }

    #[tokio::test]
    async fn a_document_write_queued_behind_a_panicking_one_is_refused() {
        let (server, session, dir, _path) = audited_server();
        seed_document(&session, dir.path()).await;
        let held = session.scoped_lock(Some(AUDIT_RRID)).await;
        let tripwire = crate::lock_board::Caller {
            tool: "report_section_write".to_owned(),
            job: Some(crate::panic_guard::TRIP_JOB.to_owned()),
            ..Default::default()
        };
        let panicking = tripwire.scope(audited_call(
            &server,
            "report_section_write",
            json!({"section": "verdict", "value": "PASSED"}),
        ));
        let session = &session;
        let queued = |n: usize| async move {
            for _ in 0..400 {
                let waiting = session.lock_view().as_array().map_or(0, |rows| {
                    rows.iter()
                        .filter(|r| r["state"] == "waiting_template")
                        .count()
                });
                if waiting == n {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            panic!("the writes never queued: {}", session.lock_view());
        };
        // Both queue on the template's scoped lock, the panicking write first.
        let successor = async {
            queued(1).await;
            audited_call(
                &server,
                "report_section_write",
                json!({"section": "verdict", "value": "FAILED"}),
            )
            .await
        };
        let release = async {
            queued(2).await;
            drop(held);
        };
        let (panicked, refused, ()) = tokio::join!(panicking, successor, release);

        let panicked = response_text(&panicked.expect("answered"));
        assert!(
            panicked.contains("`report_section_write` panicked"),
            "{panicked}"
        );
        let refused = refused.expect("answered");
        assert_eq!(complete_result(&refused).is_error, Some(true));
        let text = response_text(&refused);
        assert!(
            text.contains(&format!("template {AUDIT_RRID} is quarantined")),
            "{text}"
        );
        let read = audited_call(
            &server,
            "report_section_read",
            json!({"section": "verdict"}),
        )
        .await
        .expect("answered");
        let verdict = response_text(&read);
        assert!(
            verdict.contains("PASSED") && !verdict.contains("FAILED"),
            "{verdict}"
        );
    }

    #[tokio::test]
    async fn a_panicked_put_quarantines_its_template() {
        let (server, session, _dir, path) = audited_server();
        let mock = MockConnection::new(AUDIT_HOST);
        seed_audit_host(&session, mock.clone()).await;
        let upload = json!({"filename": "a.sh", "content": "x"});
        tripped(&server, &path, "put", upload.clone()).await;

        quarantined(&server, "put", upload, "put").await;
        assert!(mock.sftp_ops().is_empty(), "{:?}", mock.sftp_ops());
    }

    #[tokio::test]
    async fn a_panicking_put_source_read_is_a_panic_not_a_refusal() {
        let files = tempfile::tempdir().expect("tempdir");
        let file = files.path().join("baseline.sh");
        std::fs::write(&file, "body\n").expect("write source");
        let allowed = files.path().to_path_buf();
        let (server, session, _dir, path) = audited_server_with(|c| c.mcp_put_dirs = vec![allowed]);
        seed_audit_host(&session, MockConnection::new(AUDIT_HOST)).await;
        tripped(
            &server,
            &path,
            "put",
            json!({ "source": file.to_str().expect("utf-8 path") }),
        )
        .await;
    }
}
