//! Fixtures shared by the crate's unit tests.

use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use clap::ArgMatches;
use mtui_config::Config;
use mtui_core::{Command, CommandResult, Registry, Scope, Session, register_all};
use tokio::sync::oneshot;

use crate::otel::QueuedAudit;

/// A default config for the user the tests' `whoami` banners expect.
pub(crate) fn test_config() -> Config {
    let mut config = Config::default();
    config.session_user = "testuser".to_owned();
    config
}

/// The real command set plus `probe`.
pub(crate) fn registry_with(probe: impl Command + 'static) -> Arc<Registry> {
    let mut registry = register_all();
    registry.register(Arc::new(probe));
    Arc::new(registry)
}

/// Carried by every test panic's message, so a test can check it never reaches
/// a reply, a job record or an audit record.
pub(crate) const PANIC_MARKER: &str = "panic-payload-marker";

/// Where a [`Probe`] panics, if it does.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Panics {
    Never,
    /// In its body, inside the engine dispatch.
    InBody,
    /// While the server plans its locks, before any dispatch.
    BeforeDispatch,
}

/// A test command that parks without observing cancellation, so only a forced
/// abort ends it.
pub(crate) struct Probe {
    name: &'static str,
    scope: Scope,
    hold: Option<Duration>,
    started: StdMutex<Option<oneshot::Sender<()>>>,
    panics: Panics,
}

impl Probe {
    /// Never finishes.
    pub(crate) fn forever(name: &'static str) -> Self {
        Self {
            name,
            scope: Scope::Fanout,
            hold: None,
            started: StdMutex::new(None),
            panics: Panics::Never,
        }
    }

    /// Panics in its body with a message carrying [`PANIC_MARKER`].
    pub(crate) fn panicking(name: &'static str) -> Self {
        Self {
            panics: Panics::InBody,
            ..Self::forever(name)
        }
    }

    /// Panics before the dispatch, so the engine's containment never sees it.
    pub(crate) fn panicking_before_dispatch(name: &'static str) -> Self {
        Self {
            panics: Panics::BeforeDispatch,
            ..Self::forever(name)
        }
    }

    /// Blocked mid host-op: announces on `started`, then sleeps far past any
    /// grace period without checking the cancel token.
    pub(crate) fn stubborn(name: &'static str, started: oneshot::Sender<()>) -> Self {
        Self {
            name,
            scope: Scope::Fanout,
            hold: Some(Duration::from_secs(600)),
            started: StdMutex::new(Some(started)),
            panics: Panics::Never,
        }
    }

    /// Sleeps for `hold`, then succeeds.
    pub(crate) fn timed(name: &'static str, hold: Duration) -> Self {
        Self {
            hold: Some(hold),
            ..Self::forever(name)
        }
    }

    /// Session-level rather than fan-out, so the worker dispatches on a fork
    /// and does not hold the canonical session mutex.
    pub(crate) fn session_level(mut self) -> Self {
        self.scope = Scope::Single;
        self
    }
}

#[async_trait::async_trait]
impl Command for Probe {
    fn name(&self) -> &'static str {
        self.name
    }

    fn scope(&self) -> Scope {
        self.scope
    }

    fn reads_resolved_report(&self) -> bool {
        !matches!(self.scope, Scope::Single)
    }

    fn requires_canonical_session(&self, _argv: &[String]) -> bool {
        assert!(
            self.panics != Panics::BeforeDispatch,
            "{PANIC_MARKER} before dispatch"
        );
        false
    }

    async fn call(&self, _session: &mut Session, _args: &ArgMatches) -> CommandResult {
        assert!(self.panics != Panics::InBody, "{PANIC_MARKER} in the body");
        if let Some(tx) = self.started.lock().expect("probe channel poisoned").take() {
            let _ = tx.send(());
        }
        match self.hold {
            Some(hold) => tokio::time::sleep(hold).await,
            None => std::future::pending::<()>().await,
        }
        Ok(())
    }
}

/// A queued audit record for a successful `run` call with sequence number `seq`.
pub(crate) fn queued_audit(seq: u64) -> QueuedAudit {
    QueuedAudit {
        seq,
        jsonl: "{}".to_owned(),
        tool: "run".to_owned(),
        outcome: "ok".to_owned(),
        event: "call".to_owned(),
        transport: "stdio".to_owned(),
        session_id: 1,
        response_bytes: None,
        trace: None,
        time_nanos: 0,
        extra_attrs: Vec::new(),
    }
}

/// A client value carrying an escape sequence, a newline and far more text
/// than any refusal should quote back.
pub(crate) fn hostile_text() -> String {
    format!("a\u{1b}[31mb\nFORGED {}", "y".repeat(5000))
}

/// `refusal` quotes [`hostile_text`] on one line, without the escape, and cut.
pub(crate) fn assert_cleaned_and_bounded(refusal: &str) {
    assert!(!refusal.contains('\u{1b}'), "escape kept: {refusal:?}");
    assert!(!refusal.contains('\n'), "newline kept: {refusal:?}");
    assert!(
        refusal.contains(mtui_types::sanitize::TRUNCATION_MARK),
        "not cut: {} bytes",
        refusal.len()
    );
    assert!(refusal.len() < 1000, "unbounded: {} bytes", refusal.len());
}
