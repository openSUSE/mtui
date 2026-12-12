//! The `mtui-mcp` boot sequence: parse args → resolve config → serve.
//!
//! Parses [`McpArgs`], initialises a stderr `tracing` subscriber (stdout is the
//! JSON-RPC transport under stdio), resolves the [`mtui_config::Config`] the way
//! the REPL does, and serves the runtime-synthesised tool surface:
//!
//! * **stdio** (default) — one process == one client: a single [`McpSession`]
//!   serves the [`McpServer`] over `(stdin, stdout)`
//!   until the client disconnects.
//! * **http** — one process serves many clients: a [`SessionRegistry`] backs the
//!   [`McpServer`] rmcp's streamable-HTTP transport asks for per request. A
//!   legacy `initialize` (which rmcp keys by `Mcp-Session-Id`) binds the server
//!   to a fresh isolated session; a stateless request addresses one by handle.
//!   Mounted on an `axum` router bound to `--host`/`--port`.

use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use mtui_core::{
    ColorMode, LogLevel, TRANSPORT_LOG_CARVE_OUT, level_directive, register_all,
    resolve_log_directives,
};
use rmcp::ServiceExt;
use rmcp::transport::streamable_http_server::session::local::{LocalSessionManager, SessionConfig};
use rmcp::transport::{StreamableHttpServerConfig, StreamableHttpService};
use tokio_util::sync::CancellationToken;
use tracing_subscriber::registry::Registry;
use tracing_subscriber::reload;
use tracing_subscriber::{EnvFilter, Layer};

use crate::args::{McpArgs, Transport};
use crate::provider::{LogLevelControl, SessionRegistry, install_log_level};
use crate::server::McpServer;
use crate::session::McpSession;

/// Run the `mtui-mcp` server: the binary's entire body.
///
/// # Errors
///
/// Returns an error if serving fails for a reason other than a clean client
/// disconnect / Ctrl-C (treated as a clean exit), or — under `--transport http` —
/// if the listener cannot bind `--host`/`--port`.
pub async fn run() -> anyhow::Result<()> {
    crate::panic_guard::install_hook();
    let args = McpArgs::parse();
    let _ = mtui_core::Instance::current();

    let color = ColorMode::from(args.color);
    let log_level = init_tracing(args.debug, color);
    tracing::debug!(debug = args.debug, "mtui-mcp starting");

    match args.transport {
        Transport::Stdio => serve_stdio(&args, log_level).await,
        Transport::Http => serve_http(&args, log_level).await,
    }
}

/// Serve the tool surface over stdio (one process == one client).
///
/// stdout is the JSON-RPC transport — logging goes to stderr only.
async fn serve_stdio(args: &McpArgs, log_level: Option<LogLevelControl>) -> anyhow::Result<()> {
    let config = args.resolve_config();
    mtui_hosts::lease::init(mtui_core::Instance::current().id(), &config);
    probe_audit_sink(&config).await?;
    let otel = init_otel_exporter(&config).await;
    let budget = Duration::from_secs(config.mcp_shutdown_timeout);
    let mut signals = Signals::install().forward();
    let (server, session) = build_stdio_server(config, log_level);

    tracing::info!("mtui-mcp: serving on stdio");

    // `serve` returns only once the client initializes; until then a signal
    // finds nothing to tear down.
    let running = tokio::select! {
        r = server.serve((tokio::io::stdin(), tokio::io::stdout())) => r?,
        Some(name) = signals.recv() => {
            tracing::info!("mtui-mcp: received {name} before the client initialized; exiting");
            flush_otel(otel, tokio::time::Instant::now()).await;
            std::process::exit(signal_exit_code(name));
        }
    };

    // Block until stdin EOF or a signal, then tear down: without this the
    // loaded template's remote pool claims leak until a manual `unlock -f -p`
    // (or the pool stale-reap). The service loop runs on in its own task after
    // a signal, so the calls the shutdown interrupts still get their replies.
    let mut waiting = tokio::spawn(running.waiting());
    let first = tokio::select! {
        r = &mut waiting => {
            r??;
            None
        }
        Some(name) = signals.recv() => {
            tracing::info!("mtui-mcp: received {name}");
            Some(name)
        }
    };
    tracing::info!(
        "mtui-mcp: shutting down; stopping jobs, releasing pool claims and disconnecting hosts"
    );
    let deadline = tokio::time::Instant::now() + budget;
    if let Err(force) = run_shutdown(session.shutdown(budget), first, &mut signals).await {
        std::process::exit(force.code);
    }
    flush_otel(otel, deadline).await;
    // Returning would drop the runtime, which waits on the blocking stdin read
    // of a client that keeps stdin open.
    std::process::exit(first.map_or(0, signal_exit_code));
}

/// Prove the configured `[mcp] audit_log` can be opened, before serving.
///
/// A sink that cannot take a record refuses every call, so a broken path is a
/// start-up error rather than a first-tool-call surprise. Runs before
/// [`init_otel_exporter`] so a local misconfiguration is reported before the
/// exporter starts probing the collector; the error goes to stderr only.
async fn probe_audit_sink(config: &mtui_config::Config) -> anyhow::Result<()> {
    let Some(path) = config.mcp_audit_log.as_ref() else {
        return Ok(());
    };
    crate::audit::AuditLog::new(path.clone(), config.mcp_audit_log_max_bytes)
        .check_writable_async()
        .await
        .map_err(|err| {
            anyhow::anyhow!(
                "audit log {}: {err}; refusing to serve unaudited",
                path.display()
            )
        })
}

/// Build the global OTLP exporter from env plus the resolved TLS posture,
/// install it for sessions to clone, and start the collector probe in the background.
///
/// The CA bundle read rides `spawn_blocking` inside the async constructor; the probe is
/// async `reqwest` and never delays serving.
async fn init_otel_exporter(
    config: &mtui_config::Config,
) -> Option<Arc<crate::otel::OtelExporter>> {
    let otel_config = crate::otel::OtelConfig::from_env()?;
    let exporter = crate::otel::OtelExporter::new(otel_config, &config.ssl_verify).await?;
    crate::otel::OtelExporter::install_global(Arc::clone(&exporter));
    exporter.spawn_probe();
    Some(exporter)
}

/// A repeat of the signal that started the shutdown sooner than this after it
/// is taken for the same keypress or delivery, not a second request.
const REPEAT_DEBOUNCE: Duration = Duration::from_millis(500);

/// The least the OTLP flush gets after the shutdown, even past its budget.
const OTEL_FLUSH_FLOOR: Duration = Duration::from_secs(1);

/// The termination signals the server shuts down on: `SIGINT`, `SIGTERM` and
/// `SIGHUP` (Ctrl-C alone off unix). SIGKILL cannot be caught; the stale-reap
/// (`[lock] stale_age` / `pool_stale_age`) covers that.
struct Signals {
    #[cfg(unix)]
    int: Option<tokio::signal::unix::Signal>,
    #[cfg(unix)]
    term: Option<tokio::signal::unix::Signal>,
    #[cfg(unix)]
    hup: Option<tokio::signal::unix::Signal>,
}

impl Signals {
    /// Installs the handlers, before serving, so no signal arriving later
    /// takes its default (fatal) action.
    fn install() -> Self {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            // Each on its own: one that cannot be installed must not cost the others.
            let install = |kind: SignalKind, name: &str| {
                signal(kind)
                    .inspect_err(
                        |e| tracing::warn!(error = %e, "cannot install the {name} handler"),
                    )
                    .ok()
            };
            Self {
                int: install(SignalKind::interrupt(), "SIGINT"),
                term: install(SignalKind::terminate(), "SIGTERM"),
                hup: install(SignalKind::hangup(), "SIGHUP"),
            }
        }
        #[cfg(not(unix))]
        {
            Self {}
        }
    }

    /// The name of the next signal received.
    async fn recv(&mut self) -> &'static str {
        #[cfg(unix)]
        {
            async fn one(signal: Option<&mut tokio::signal::unix::Signal>) {
                match signal {
                    Some(signal) => {
                        signal.recv().await;
                    }
                    None => std::future::pending().await,
                }
            }
            tokio::select! {
                () = one(self.int.as_mut()) => "SIGINT",
                () = one(self.term.as_mut()) => "SIGTERM",
                () = one(self.hup.as_mut()) => "SIGHUP",
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
            "SIGINT"
        }
    }

    /// Every signal from now on, as a channel the serve loop and the shutdown
    /// both read.
    fn forward(mut self) -> tokio::sync::mpsc::UnboundedReceiver<&'static str> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        // Fatal: without it no signal would ever reach the shutdown.
        tokio::spawn(crate::panic_guard::fatal("signal forwarder", async move {
            loop {
                let name = self.recv().await;
                if tx.send(name).is_err() {
                    return;
                }
            }
        }));
        rx
    }
}

/// The exit status a forced exit on `name` reports: 128 plus its number.
fn signal_exit_code(name: &str) -> i32 {
    128 + match name {
        "SIGHUP" => 1,
        "SIGINT" => 2,
        _ => 15,
    }
}

/// A shutdown cut short by a repeated signal: the process exits with `code`.
#[derive(Debug, PartialEq, Eq)]
struct ForceExit {
    code: i32,
}

/// Drives `teardown` to completion while reading `signals`.
///
/// Only a repeat of `first`, the signal that started the shutdown, at least
/// [`REPEAT_DEBOUNCE`] after the shutdown began cuts it short: another kind
/// (clients commonly close stdin and then send `SIGTERM`), or any signal after
/// a shutdown stdin EOF started, is logged and the teardown continues.
async fn run_shutdown<T>(
    teardown: impl Future<Output = T>,
    first: Option<&'static str>,
    signals: &mut tokio::sync::mpsc::UnboundedReceiver<&'static str>,
) -> Result<T, ForceExit> {
    let began = tokio::time::Instant::now();
    let mut teardown = std::pin::pin!(teardown);
    loop {
        tokio::select! {
            biased;
            out = &mut teardown => return Ok(out),
            Some(name) = signals.recv() => {
                if Some(name) == first && began.elapsed() >= REPEAT_DEBOUNCE {
                    tracing::warn!(
                        "second {name} during shutdown; exiting now, operation locks and \
                         pool claims may be left on hosts"
                    );
                    return Err(ForceExit {
                        code: signal_exit_code(name),
                    });
                }
                tracing::info!("{name} during shutdown; still stopping jobs and releasing hosts");
            }
        }
    }
}

/// Flushes the OTLP exporter for what remains of the shutdown's `deadline`,
/// and at least [`OTEL_FLUSH_FLOOR`].
async fn flush_otel(otel: Option<Arc<crate::otel::OtelExporter>>, deadline: tokio::time::Instant) {
    if let Some(otel) = otel {
        let left = deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .max(OTEL_FLUSH_FLOOR);
        let _ = tokio::time::timeout(left, otel.shutdown()).await;
    }
}

/// Serve the tool surface over streamable HTTP (one process, many clients).
///
/// rmcp's [`StreamableHttpService`] calls the [`SessionRegistry`] factory once
/// per `Mcp-Session-Id`, so each client gets a **fully isolated**
/// [`McpServer`]. rmcp defaults `allowed_hosts` to loopback (DNS-rebinding
/// guard).
///
/// # Errors
///
/// Returns an error if the TCP listener cannot bind `--host:--port`, or if the
/// server loop fails for a reason other than Ctrl-C.
async fn serve_http(args: &McpArgs, log_level: Option<LogLevelControl>) -> anyhow::Result<()> {
    let config = args.resolve_config();
    mtui_hosts::lease::init(mtui_core::Instance::current().id(), &config);
    probe_audit_sink(&config).await?;
    // Sessions minted below clone the global exporter.
    let otel = init_otel_exporter(&config).await;
    let keep_alive = session_keep_alive(config.mcp_session_idle_timeout);
    // Captured before `config` moves into the registry (usize is Copy).
    let max_request_bytes = config.mcp_max_request_bytes;
    tracing::info!(
        cap = config.mcp_session_cap,
        idle_timeout_s = config.mcp_session_idle_timeout,
        keep_alive =
            keep_alive.map_or_else(|| "disabled".to_owned(), |d| format!("{}s", d.as_secs())),
        "mtui-mcp: http transport — per-session isolation \
         (session cap + idle-TTL enforced; rmcp keep-alive pinned)"
    );

    let budget = Duration::from_secs(config.mcp_shutdown_timeout);
    let mut signals = Signals::install().forward();
    let sessions = http_sessions(config, log_level);

    // No-op when session_idle_timeout == 0.
    let sweeper_cancel = CancellationToken::new();
    let sweeper = sessions.spawn_sweeper(sweeper_cancel.clone());

    let app = http_app(sessions.clone(), keep_alive, max_request_bytes);
    let addr = format!("{}:{}", args.host, args.port);
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    tracing::info!(%addr, "mtui-mcp: serving on http");

    // Kept serving through the teardown, so interrupted calls get their
    // replies and new ones their refusal; stopped once it is done.
    let stop = CancellationToken::new();
    let mut server = tokio::spawn(
        axum::serve(listener, app)
            .with_graceful_shutdown(stop.clone().cancelled_owned())
            .into_future(),
    );
    let first = tokio::select! {
        r = &mut server => {
            r??;
            None
        }
        Some(name) = signals.recv() => {
            tracing::info!("mtui-mcp: received {name}");
            Some(name)
        }
    };

    sweeper_cancel.cancel();
    if let Some(handle) = sweeper {
        let _ = handle.await;
    }
    // Cancelling the sweeper does not release live sessions (its cancel branch is
    // a bare return, and the registry holds only `Weak` handles whose `Drop`
    // cannot run the async pool-claim release), so tear them down explicitly.
    tracing::info!(
        "mtui-mcp: shutting down; stopping jobs, releasing pool claims and disconnecting hosts"
    );
    let deadline = tokio::time::Instant::now() + budget;
    if let Err(force) = run_shutdown(sessions.shutdown_all(budget), first, &mut signals).await {
        std::process::exit(force.code);
    }
    stop.cancel();
    if tokio::time::timeout(Duration::from_millis(500), &mut server)
        .await
        .is_err()
    {
        server.abort();
    }
    flush_otel(otel, deadline).await;
    Ok(())
}

/// The [`SessionRegistry`] `serve_http` mints its sessions from,
/// each wired to the process log level when there is a control to wire.
#[doc(hidden)]
pub fn http_sessions(
    config: mtui_config::Config,
    log_level: Option<LogLevelControl>,
) -> SessionRegistry {
    let sessions = SessionRegistry::new(Arc::new(register_all()), config);
    match log_level {
        Some(control) => sessions.with_log_level(control),
        None => sessions,
    }
}

/// The production streamable-HTTP app: rmcp's [`StreamableHttpService`] mounted
/// as an `axum` fallback behind the request-body limit layer.
///
/// Shared by `serve_http` and the `http_isolation` integration
/// test, so the posture that test pins cannot drift from what production mounts:
/// flipping `legacy_session_mode` here stops the legacy handshake minting a
/// session, and a stateless call without a handle must stay refused — either
/// reddens that test.
#[doc(hidden)]
pub fn http_app(
    sessions: SessionRegistry,
    keep_alive: Option<Duration>,
    max_request_bytes: usize,
) -> axum::Router {
    // Pin rmcp's session keep-alive (default 300s) to our idle-TTL: its default
    // is far shorter than the sweeper's horizon and would tear a quiet http
    // session down mid-conversation. The default 15s SSE ping cadence is kept.
    let factory_sessions = sessions.clone();
    // `LocalSessionManager` / `SessionConfig` are `#[non_exhaustive]`, so build
    // from their defaults and set only the field we override.
    let mut session_config = SessionConfig::default();
    session_config.keep_alive = keep_alive;
    let mut session_manager = LocalSessionManager::default();
    session_manager.session_config = session_config;
    // `legacy_session_mode` is already rmcp's default; set explicitly so a future
    // default flip cannot silently drop the implicit per-connection session that
    // legacy clients depend on. Stateless 2026-07-28 requests bypass it and
    // address a session by handle instead. `max_request_body_bytes` governs
    // rmcp's own pre-session body buffering, below the `body_layer` below.
    let service = StreamableHttpService::new(
        move || Ok(factory_sessions.front()),
        Arc::new(session_manager),
        StreamableHttpServerConfig::default()
            .with_legacy_session_mode(true)
            .with_max_request_body_bytes(rmcp_body_limit(max_request_bytes)),
    );

    // Cap the inbound body before rmcp buffers it: an unauthenticated
    // pre-session request must not be bufferable until memory exhaustion.
    let body_limit = resolve_body_limit(max_request_bytes);
    tracing::info!(
        request_body_limit =
            body_limit.map_or_else(|| "disabled".to_owned(), |n| format!("{n} bytes")),
        "mtui-mcp: http request-body limit"
    );
    let body_layer = match body_limit {
        Some(n) => axum::extract::DefaultBodyLimit::max(n),
        None => axum::extract::DefaultBodyLimit::disable(),
    };
    axum::Router::new()
        .fallback_service(service)
        .layer(body_layer)
}

/// The rmcp session keep-alive to pin from `idle_timeout_s`.
///
/// `0` disables it (matching how the same value disables our own idle sweeper);
/// any positive value becomes that many seconds, overriding rmcp's 300s default
/// — shorter than the sweeper horizon, so it would drop a quiet http session.
fn session_keep_alive(idle_timeout_s: u64) -> Option<Duration> {
    (idle_timeout_s != 0).then(|| Duration::from_secs(idle_timeout_s))
}

/// The http request-body limit to apply, from `config.mcp_max_request_bytes`.
///
/// `0` means "no mtui-imposed limit" (`None` → the caller disables axum's
/// `DefaultBodyLimit` entirely, dropping even its implicit 2 MB floor); any
/// positive value is a hard ceiling enforced before rmcp buffers the body.
fn resolve_body_limit(max_request_bytes: usize) -> Option<usize> {
    (max_request_bytes != 0).then_some(max_request_bytes)
}

/// The [`StreamableHttpServerConfig::max_request_body_bytes`] cap, from the same
/// `config.mcp_max_request_bytes` value `resolve_body_limit` maps for axum's
/// layer. `0` (mtui's "disabled") becomes `usize::MAX`, not `None` — rmcp's field
/// is a plain `usize` — so the knob also lifts rmcp's own 4 MB default.
fn rmcp_body_limit(max_request_bytes: usize) -> usize {
    if max_request_bytes == 0 {
        usize::MAX
    } else {
        max_request_bytes
    }
}

/// Install a minimal stderr `tracing` subscriber and return the control that
/// `set_log_level` changes its level through, or `None` when the subscriber
/// could not be installed.
///
/// Writes to **stderr** because stdout carries the MCP JSON-RPC stream;
/// `-d/--debug` and `RUST_LOG` select the startup level, ANSI follows the
/// resolved [`ColorMode`]. No spinner-aware writer, unlike the REPL's.
///
/// The stderr level is the **server's**: one filter per process, so under
/// `--transport http` a `set_log_level` from any client changes it for every
/// session. A reload replaces the whole filter, discarding per-target `RUST_LOG`
/// directives; OTLP tracing diagnostics keep the startup filter.
fn init_tracing(debug: bool, color: ColorMode) -> Option<LogLevelControl> {
    let (filter, notice) = startup_filter(debug);
    let fmt = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .with_ansi(color.resolve());
    // The diagnostics layer no-ops when OTLP is off and drops (with a
    // counter, never refusing) when full; exporter/HTTP-stack targets are
    // excluded inside the layer to break the feedback loop.
    let (diag_filter, _) = startup_filter(debug);
    let control = install_log_subscriber(filter, fmt, diag_filter, crate::otel::OtelDiagLayer);
    if let Some(notice) = notice {
        // Straight to stderr, not `tracing::warn!`: the opt-in that triggers
        // this (typically `RUST_LOG=hyper_util=debug`) enables no `mtui_*`
        // target, so a WARN event would be swallowed by the very filter it
        // warns about.
        eprintln!("{notice}");
    }
    control
}

/// Install the global subscriber: `log` behind a reloadable `log_filter`,
/// `diag` behind the fixed `diag_filter`. Returns the [`LogLevelControl`] that
/// swaps `log_filter` for [`runtime_directives`] at a new level, or `None` when
/// a global subscriber is already installed and a control would reload nothing.
///
/// The filters are per layer, so a client's `set_log_level` reaches only the
/// stderr log: it can neither silence the operator's OTLP diagnostics nor
/// flood their best-effort queue.
#[doc(hidden)]
pub fn install_log_subscriber<L, D>(
    log_filter: EnvFilter,
    log: L,
    diag_filter: EnvFilter,
    diag: D,
) -> Option<LogLevelControl>
where
    L: Layer<Registry> + Send + Sync + 'static,
    D: Layer<Registry> + Send + Sync + 'static,
{
    use tracing_subscriber::layer::SubscriberExt as _;
    use tracing_subscriber::util::SubscriberInitExt as _;
    let (log_filter, handle) = reload::Layer::new(log_filter);
    let layers = vec![
        log.with_filter(log_filter).boxed(),
        diag.with_filter(diag_filter).boxed(),
    ];
    tracing_subscriber::registry()
        .with(layers)
        .try_init()
        .ok()?;
    Some(Arc::new(move |level| {
        // Fails only once the subscriber is dropped, and a global one never is.
        let _ = handle.reload(EnvFilter::new(runtime_directives(level)));
    }))
}

/// The filter a runtime `set_log_level` installs: [`level_directive`], plus
/// [`default_directives`]' `rmcp::service=warn` where the base level would
/// otherwise let that noise through.
fn runtime_directives(level: LogLevel) -> String {
    match level {
        LogLevel::Debug | LogLevel::Info => {
            format!("{},rmcp::service=warn", level_directive(level))
        }
        LogLevel::Error | LogLevel::Warning => level_directive(level),
    }
}

/// The startup `EnvFilter` and the optional one-line stderr notice, resolved
/// from `$RUST_LOG` and this process's own [`default_directives`].
///
/// The seam `init_tracing` resolves through, so the `RUST_LOG` composition is
/// testable without a global subscriber. [`resolve_log_directives`] is the same
/// `mtui-core` helper the REPL uses, so the transport carve-out cannot hold on
/// one entrypoint and not the other.
fn startup_filter(debug: bool) -> (EnvFilter, Option<&'static str>) {
    let defaults = default_directives(debug);
    let resolved = resolve_log_directives(&defaults);
    match EnvFilter::try_new(&resolved.directives) {
        Ok(filter) => (filter, resolved.notice()),
        // A malformed `RUST_LOG` falls back to the defaults, which cap the
        // transport — so the opt-in notice falls away with it.
        Err(_) => (EnvFilter::new(&defaults), None),
    }
}

/// The default `EnvFilter` directive string when `RUST_LOG` is unset.
///
/// Beyond the base level (`debug` under `-d/--debug`, else `info`), pins
/// `rmcp::service=warn`: streamable-http clients abort each request controller
/// just *after* a successful `tools/call`, which rmcp logs as a no-op
/// `CancelledNotification` at INFO.
///
/// Under `-d/--debug` it also appends [`TRANSPORT_LOG_CARVE_OUT`], holding
/// `hyper_util`/`hyper`/`reqwest` at `INFO`: hyper-util's pool key carries an
/// authority a hostile redirect can load with userinfo. The `info` arm's base
/// level already caps them.
///
/// An explicit `RUST_LOG` replaces *these* directives but not the transport cap:
/// [`startup_filter`] layers it back on through [`resolve_log_directives`]
/// unless the operator named a transport target.
fn default_directives(debug: bool) -> String {
    if debug {
        format!("debug,rmcp::service=warn,{TRANSPORT_LOG_CARVE_OUT}")
    } else {
        "info,rmcp::service=warn".to_string()
    }
}

/// Build the runtime-synthesised stdio server from resolved args.
///
/// Mints the single headless [`McpSession`] from an
/// already-resolved [`Config`](mtui_config::Config) and wires it into an
/// [`McpServer`]. Factored out of [`run`] so the wiring is testable without the
/// blocking serve loop. Returns the session handle too, so the serve loop can
/// run [`McpSession::close`] on shutdown.
///
/// The config is passed in rather than resolved here: [`serve_stdio`] already
/// needs it for the probes above, and `Config::load` logs every malformed key
/// it skips — resolving twice reports each of them twice.
fn build_stdio_server(
    config: mtui_config::Config,
    log_level: Option<LogLevelControl>,
) -> (McpServer, Arc<McpSession>) {
    let registry = Arc::new(register_all());
    let session = McpSession::new(config);
    if let Some(control) = &log_level {
        install_log_level(&session, control);
    }
    (McpServer::new(registry, Arc::clone(&session)), session)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use rmcp::handler::server::ServerHandler;

    fn args(argv: &[&str]) -> McpArgs {
        let mut full = vec!["mtui-mcp"];
        full.extend_from_slice(argv);
        McpArgs::try_parse_from(full).expect("args parse")
    }

    #[tokio::test]
    async fn audit_sink_probe_passes_without_a_sink() {
        use mtui_config::Config;
        probe_audit_sink(&Config::default())
            .await
            .expect("no sink configured is nothing to probe");
    }

    #[tokio::test]
    async fn audit_sink_probe_refuses_to_serve_on_a_broken_path() {
        use mtui_config::Config;
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = Config::default();
        // A directory as the sink: every open fails, so the probe is the only
        // thing between this config and an operator learning of it from a
        // client, mid-task, on the first tool call.
        config.mcp_audit_log = Some(dir.path().to_path_buf());

        let err = probe_audit_sink(&config)
            .await
            .expect_err("an unusable sink must refuse to serve");
        // Split around the OS error text, which differs by platform.
        let msg = err.to_string();
        let head = format!("audit log {}: ", dir.path().display());
        assert!(msg.starts_with(&head), "the error names the path: {msg}");
        assert!(
            msg.ends_with("; refusing to serve unaudited"),
            "the error says what it did: {msg}"
        );
    }

    #[tokio::test]
    async fn audit_sink_probe_creates_a_writable_sink() {
        use mtui_config::Config;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("audit.jsonl");
        let mut config = Config::default();
        config.mcp_audit_log = Some(path.clone());

        probe_audit_sink(&config)
            .await
            .expect("a writable sink probes clean");
        assert!(
            path.exists(),
            "the probe creates the sink, so serving starts with it proven"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(
                mode, 0o600,
                "the probe creates it as restrictively as a record would"
            );
        }
    }

    /// Raises `raised` once `shutdown` is parked, and requires it to resolve.
    /// The caller's own handler for `raised` replaces the default (fatal)
    /// action first, so a broken `shutdown` fails instead of killing the binary.
    #[cfg(unix)]
    async fn resolves_on(
        shutdown: impl Future<Output = ()> + Send + 'static,
        raised: nix::sys::signal::Signal,
    ) {
        let mut shutdown = tokio::spawn(shutdown);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut shutdown)
                .await
                .is_err(),
            "shutdown must wait for a signal"
        );
        nix::sys::signal::raise(raised).expect("raise");
        tokio::time::timeout(Duration::from_secs(5), shutdown)
            .await
            .unwrap_or_else(|_| panic!("shutdown must resolve on {raised}"))
            .expect("task joins");
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(signal)]
    async fn signals_resolve_on_sighup() {
        let mut signals = Signals::install();
        resolves_on(
            async move { assert_eq!(signals.recv().await, "SIGHUP") },
            nix::sys::signal::Signal::SIGHUP,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(signal)]
    async fn signals_resolve_on_sigterm() {
        let mut signals = Signals::install();
        resolves_on(
            async move { assert_eq!(signals.recv().await, "SIGTERM") },
            nix::sys::signal::Signal::SIGTERM,
        )
        .await;
    }

    /// A handler that could not be installed must not cost the other ones.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(signal)]
    async fn signals_wait_on_whichever_handler_installed() {
        use nix::sys::signal::Signal;
        use tokio::signal::unix::{SignalKind, signal};
        let _hup = signal(SignalKind::hangup()).expect("install SIGHUP handler");
        let _term = signal(SignalKind::terminate()).expect("install SIGTERM handler");
        let mut hup = Signals {
            int: None,
            term: None,
            hup: signal(SignalKind::hangup()).ok(),
        };
        resolves_on(
            async move { assert_eq!(hup.recv().await, "SIGHUP") },
            Signal::SIGHUP,
        )
        .await;
        let mut term = Signals {
            int: None,
            term: signal(SignalKind::terminate()).ok(),
            hup: None,
        };
        resolves_on(
            async move { assert_eq!(term.recv().await, "SIGTERM") },
            Signal::SIGTERM,
        )
        .await;
    }

    #[tokio::test]
    async fn build_stdio_server_wires_the_synthesised_surface() {
        // The tools capability is only advertised once the handler is wired.
        let (server, _session) =
            build_stdio_server(args(&[]).resolve_config(), Some(Arc::new(|_| {})));
        assert!(
            server.get_info().capabilities.tools.is_some(),
            "server should advertise the tools capability"
        );
    }

    #[tokio::test]
    async fn build_stdio_server_installs_the_log_level_control() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorder = Arc::clone(&seen);
        let (_server, session) = build_stdio_server(
            args(&[]).resolve_config(),
            Some(Arc::new(move |level| recorder.lock().unwrap().push(level))),
        );

        session
            .run_command(&register_all(), "set_log_level", &["warning".to_owned()])
            .await
            .expect("set_log_level reaches the control");
        assert_eq!(*seen.lock().unwrap(), vec![LogLevel::Warning]);
    }

    #[tokio::test]
    async fn build_stdio_server_without_a_control_refuses_set_log_level() {
        let (_server, session) = build_stdio_server(args(&[]).resolve_config(), None);

        let err = session
            .run_command(&register_all(), "set_log_level", &["warning".to_owned()])
            .await
            .expect_err("no subscriber to reload, so nothing may claim a change");
        assert!(
            err.to_string().contains("no runtime log-level control"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn build_stdio_server_returns_a_closeable_session() {
        // `close()` with no loaded template is a harmless no-op.
        let (_server, session) =
            build_stdio_server(args(&[]).resolve_config(), Some(Arc::new(|_| {})));
        session.close().await;
    }

    #[tokio::test]
    async fn stdio_shutdown_close_disconnects_loaded_hosts() {
        // The shutdown teardown must disconnect a loaded template's hosts (and,
        // in the real path, release its pool claims) — otherwise stdio shutdown
        // leaks the connection.
        use mtui_config::Config;
        use mtui_hosts::{HostsGroup, MockConnection, Target};
        use mtui_testreport::{ObsReport, TestReport};
        use mtui_types::RequestReviewID;
        use mtui_types::enums::TargetState;

        let conn = MockConnection::new("h1");
        let handle = conn.clone();
        let target = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        let session = McpSession::new(Config::default());
        {
            let mut guard = session.session().lock().await;
            let mut report = ObsReport::new(guard.config.clone());
            report.base_mut().rrid = Some(RequestReviewID::parse("SUSE:Maintenance:1:1").unwrap());
            report.base_mut().targets = HostsGroup::new(vec![target], false);
            guard.templates.add(Box::new(report));
            guard.templates.set_active("SUSE:Maintenance:1:1");
        }

        assert!(!handle.is_closed(), "target starts connected");
        session.close().await;
        assert!(
            handle.is_closed(),
            "shutdown teardown must disconnect the loaded template's hosts"
        );
    }

    #[test]
    fn default_directives_pin_rmcp_service_warn_and_transport_carve_out() {
        // Literal strings on purpose: rebuilding them from
        // `TRANSPORT_LOG_CARVE_OUT` would let an emptied constant green both
        // sides at once.
        assert_eq!(default_directives(false), "info,rmcp::service=warn");
        assert_eq!(
            default_directives(true),
            "debug,rmcp::service=warn,hyper_util=info,hyper=info,reqwest=info"
        );
    }

    #[test]
    fn runtime_directives_keep_rmcp_quiet_and_cap_the_transport() {
        assert_eq!(runtime_directives(LogLevel::Error), "error");
        assert_eq!(runtime_directives(LogLevel::Warning), "warn");
        assert_eq!(
            runtime_directives(LogLevel::Info),
            "info,rmcp::service=warn"
        );
        assert_eq!(
            runtime_directives(LogLevel::Debug),
            "debug,hyper_util=info,hyper=info,reqwest=info,rmcp::service=warn"
        );
        let out = probe(
            EnvFilter::try_new(runtime_directives(LogLevel::Debug))
                .expect("runtime directives must parse"),
        );
        assert!(!out.contains("s3cret"), "got: {out:?}");
        assert!(out.contains("mtui debug reaches the log"), "got: {out:?}");
    }

    /// The assembled `-d` directive string must both **parse** and **filter**:
    /// `EnvFilter::new` drops a malformed directive silently, so a string pin
    /// alone cannot tell a working carve-out from an inert one. Built with
    /// `try_new`, which errors instead of swallowing (#439).
    #[test]
    fn debug_default_filter_suppresses_transport_debug() {
        let filter =
            EnvFilter::try_new(default_directives(true)).expect("default directives must parse");
        let out = probe(filter);

        assert!(
            !out.contains("s3cret"),
            "transport DEBUG must stay filtered, got: {out:?}"
        );
        assert!(
            out.contains("mtui debug reaches the log"),
            "mtui targets must still reach DEBUG, got: {out:?}"
        );
        assert!(
            out.contains("transport info reaches the log"),
            "transport INFO must survive the carve-out, got: {out:?}"
        );
    }

    /// `RUST_LOG=debug` replaces `mtui-mcp`'s defaults but not the transport cap
    /// (#439). `-d` is not set, so this is purely the `RUST_LOG` path.
    #[test]
    #[serial_test::serial(env)]
    fn rust_log_debug_still_holds_the_transport_at_info() {
        let (filter, notice) = with_rust_log(Some("debug"), || startup_filter(false));
        let out = probe(filter);

        assert!(
            !out.contains("s3cret"),
            "RUST_LOG=debug must not enable the transport's DEBUG, got: {out:?}"
        );
        // Anti-vacuity: assertion 1 also passes with `RUST_LOG` ignored
        // altogether, i.e. the filter stuck at `info`.
        assert!(
            out.contains("mtui debug reaches the log"),
            "RUST_LOG=debug must still raise mtui's own targets, got: {out:?}"
        );
        assert!(
            out.contains("transport info reaches the log"),
            "transport INFO must survive the carve-out, got: {out:?}"
        );
        assert_eq!(notice, None);
    }

    /// The informed opt-in stays open here too, announced on **stderr** —
    /// `mtui-mcp`'s log channel, since stdout is the JSON-RPC stream.
    #[test]
    #[serial_test::serial(env)]
    fn rust_log_transport_opt_in_is_honoured_and_announced() {
        let (filter, notice) = with_rust_log(Some("reqwest=debug,hyper_util=debug"), || {
            startup_filter(false)
        });
        let out = probe(filter);

        assert!(
            out.contains("s3cret"),
            "an explicit hyper_util=debug must not be capped, got: {out:?}"
        );
        assert_eq!(notice, Some(mtui_core::TRANSPORT_DEBUG_NOTICE));
    }

    /// An unrelated per-target directive must not read as a transport opt-in.
    #[test]
    #[serial_test::serial(env)]
    fn rust_log_unrelated_target_keeps_the_transport_capped() {
        let (filter, notice) =
            with_rust_log(Some("mtui_mcp=trace,debug"), || startup_filter(false));
        let out = probe(filter);

        assert!(
            !out.contains("s3cret"),
            "an unrelated target directive must not stand the carve-out down, got: {out:?}"
        );
        assert!(
            out.contains("mtui trace reaches the log"),
            "the operator's own directive must still be honoured, got: {out:?}"
        );
        assert_eq!(notice, None);
    }

    /// An unparseable `RUST_LOG` falls back to [`default_directives`], keeping
    /// both the cap and `rmcp::service=warn`, and the discarded opt-in is not
    /// announced.
    #[test]
    #[serial_test::serial(env)]
    fn malformed_rust_log_falls_back_to_the_capped_defaults() {
        let (filter, notice) = with_rust_log(Some("hyper_util=debug,!!!"), || startup_filter(true));
        let out = probe(filter);

        assert!(
            !out.contains("s3cret"),
            "the fallback defaults cap the transport, got: {out:?}"
        );
        assert!(
            out.contains("mtui debug reaches the log"),
            "the fallback is the `-d` default, which is DEBUG, got: {out:?}"
        );
        assert_eq!(notice, None, "a discarded opt-in must not be announced");
    }

    /// Run `body` with `$RUST_LOG` set (or removed), restoring it afterwards.
    /// Callers must hold `#[serial(env)]`: this crate's unit tests share one
    /// process, so the variable is a process-global.
    // `set_var`/`remove_var` are `unsafe` in edition 2024; the `#[serial(env)]`
    // guard on every caller makes the mutation exclusive.
    #[allow(unsafe_code)]
    fn with_rust_log<T>(value: Option<&str>, body: impl FnOnce() -> T) -> T {
        let previous = std::env::var("RUST_LOG").ok();
        // SAFETY: serialised via `#[serial(env)]`, so no other test observes or
        // mutates the environment concurrently.
        unsafe {
            match value {
                Some(value) => std::env::set_var("RUST_LOG", value),
                None => std::env::remove_var("RUST_LOG"),
            }
        }
        let out = body();
        // SAFETY: still inside the `#[serial(env)]` critical section.
        unsafe {
            match previous {
                Some(previous) => std::env::set_var("RUST_LOG", previous),
                None => std::env::remove_var("RUST_LOG"),
            }
        }
        out
    }

    /// Emit the four probe events under `filter` on a **scoped** subscriber and
    /// return everything that reached the writer. The transport line is the leak
    /// shape from hyper-util 0.1.20 (`pool.rs:401`) verbatim; `s3cret` is a token
    /// no other line carries, so the "must not appear" assertion cannot be
    /// satisfied by the wrong record.
    fn probe(filter: EnvFilter) -> String {
        use std::io;
        use std::sync::{Arc, Mutex};

        use tracing::subscriber::with_default;
        use tracing_subscriber::fmt::MakeWriter;
        use tracing_subscriber::layer::SubscriberExt;

        #[derive(Clone)]
        struct BufMaker(Arc<Mutex<Vec<u8>>>);
        struct BufWriter(Arc<Mutex<Vec<u8>>>);

        impl io::Write for BufWriter {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        impl<'a> MakeWriter<'a> for BufMaker {
            type Writer = BufWriter;
            fn make_writer(&'a self) -> Self::Writer {
                BufWriter(Arc::clone(&self.0))
            }
        }

        let buf = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::registry().with(filter).with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(BufMaker(Arc::clone(&buf))),
        );

        with_default(subscriber, || {
            tracing::debug!(
                target: "hyper_util::client::legacy::pool",
                "pooling idle connection for (\"http\", alice:s3cret@example.test:9)"
            );
            tracing::debug!(target: "mtui_mcp::probe", "mtui debug reaches the log");
            tracing::trace!(target: "mtui_mcp::probe", "mtui trace reaches the log");
            tracing::info!(
                target: "hyper_util::client::legacy::pool",
                "transport info reaches the log"
            );
        });

        String::from_utf8(buf.lock().unwrap().clone()).unwrap()
    }

    #[test]
    fn body_limit_maps_max_request_bytes() {
        assert_eq!(resolve_body_limit(10_000_000), Some(10_000_000));
        assert_eq!(resolve_body_limit(1), Some(1));
        assert_eq!(resolve_body_limit(0), None);
    }

    #[test]
    fn rmcp_body_limit_maps_max_request_bytes() {
        // 0 (mtui's "disabled") becomes `usize::MAX`: rmcp's field has no
        // "unlimited" sentinel.
        assert_eq!(rmcp_body_limit(10_000_000), 10_000_000);
        assert_eq!(rmcp_body_limit(1), 1);
        assert_eq!(rmcp_body_limit(0), usize::MAX);
    }

    #[test]
    fn built_config_carries_the_configured_body_cap_not_rmcps_default() {
        // Mirrors `session_manager_pins_keep_alive_from_config` below.
        let config = StreamableHttpServerConfig::default()
            .with_legacy_session_mode(true)
            .with_max_request_body_bytes(rmcp_body_limit(10_000_000));
        assert_eq!(config.max_request_body_bytes, 10_000_000);
        assert_ne!(
            config.max_request_body_bytes,
            StreamableHttpServerConfig::default().max_request_body_bytes,
            "must not inherit rmcp's 4 MB default",
        );
        assert!(config.legacy_session_mode);
    }

    #[test]
    fn keep_alive_maps_idle_timeout() {
        assert_eq!(
            session_keep_alive(14_400),
            Some(Duration::from_secs(14_400))
        );
        assert_eq!(session_keep_alive(1), Some(Duration::from_secs(1)));
        assert_eq!(session_keep_alive(0), None);
    }

    #[test]
    fn session_manager_pins_keep_alive_from_config() {
        // Overriding rmcp's 300s default is what stops idle sessions dropping.
        let keep_alive = session_keep_alive(14_400);
        let mut session_config = SessionConfig::default();
        session_config.keep_alive = keep_alive;
        let mut manager = LocalSessionManager::default();
        manager.session_config = session_config;
        assert_eq!(
            manager.session_config.keep_alive,
            Some(Duration::from_secs(14_400)),
        );
        assert_ne!(
            manager.session_config.keep_alive,
            Some(SessionConfig::DEFAULT_KEEP_ALIVE),
            "must not inherit rmcp's 300s default",
        );
    }

    /// A channel carrying `sends`, each `(after, name)` sent that long after
    /// the start, in order.
    fn signals_at(
        sends: &'static [(u64, &'static str)],
    ) -> tokio::sync::mpsc::UnboundedReceiver<&'static str> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            for (after_ms, name) in sends {
                tokio::time::sleep_until(
                    tokio::time::Instant::now() + Duration::from_millis(*after_ms),
                )
                .await;
                tx.send(*name).expect("receiver alive");
            }
            std::future::pending::<()>().await;
        });
        rx
    }

    /// A teardown finishing after 2 s.
    async fn teardown() -> u8 {
        tokio::time::sleep(Duration::from_secs(2)).await;
        7
    }

    #[tokio::test(start_paused = true)]
    async fn a_repeat_of_the_same_signal_forces_exit() {
        for (name, code) in [("SIGTERM", 143), ("SIGINT", 130), ("SIGHUP", 129)] {
            let sends: &'static [(u64, &'static str)] = match name {
                "SIGTERM" => &[(600, "SIGTERM")],
                "SIGINT" => &[(600, "SIGINT")],
                _ => &[(600, "SIGHUP")],
            };
            let mut signals = signals_at(sends);
            let out = run_shutdown(teardown(), Some(name), &mut signals).await;
            assert_eq!(out, Err(ForceExit { code }), "{name}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_different_second_signal_does_not_force_exit() {
        let mut signals = signals_at(&[(600, "SIGINT"), (700, "SIGHUP")]);
        assert_eq!(
            run_shutdown(teardown(), Some("SIGTERM"), &mut signals).await,
            Ok(7)
        );
        // A shutdown stdin EOF started: no signal cuts it short.
        let mut signals = signals_at(&[(600, "SIGTERM"), (700, "SIGTERM")]);
        assert_eq!(run_shutdown(teardown(), None, &mut signals).await, Ok(7));
    }

    #[tokio::test(start_paused = true)]
    async fn a_repeat_inside_the_debounce_is_ignored() {
        let mut signals = signals_at(&[(100, "SIGINT"), (300, "SIGINT")]);
        assert_eq!(
            run_shutdown(teardown(), Some("SIGINT"), &mut signals).await,
            Ok(7)
        );
    }

    #[test]
    fn the_default_shutdown_budget_fits_a_ten_second_stop() {
        let budget = Duration::from_secs(mtui_config::Config::default().mcp_shutdown_timeout);
        // podman and docker send SIGKILL 10 s after SIGTERM.
        assert!(
            budget + OTEL_FLUSH_FLOOR < Duration::from_secs(10),
            "{budget:?} + {OTEL_FLUSH_FLOOR:?}"
        );
    }
}
