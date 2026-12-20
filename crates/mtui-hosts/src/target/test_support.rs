//! Fixtures shared by the unit tests of the `target` modules.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use mtui_config::Config;
use mtui_types::enums::TargetState;

use super::{Clock, Target};
use crate::connection::MockConnection;

/// A fake clock: fixed `now`, a manually-advanceable monotonic counter, and a
/// no-op sleep that advances the monotonic clock by the slept amount, so wait
/// budgets elapse instantly.
#[derive(Clone)]
pub(crate) struct FakeClock {
    now: u64,
    mono: Arc<AtomicU64>, // milliseconds
}

impl FakeClock {
    pub(crate) fn new(now: u64) -> Self {
        Self {
            now,
            mono: Arc::new(AtomicU64::new(0)),
        }
    }
}

#[async_trait::async_trait]
impl Clock for FakeClock {
    fn now_unix(&self) -> u64 {
        self.now
    }
    fn monotonic(&self) -> f64 {
        self.mono.load(Ordering::SeqCst) as f64 / 1000.0
    }
    async fn sleep(&self, secs: f64) {
        self.mono
            .fetch_add((secs * 1000.0) as u64, Ordering::SeqCst);
    }
}

/// The default config with a fixed session user.
pub(crate) fn cfg() -> Config {
    let mut c = Config::default();
    c.session_user = "testuser".into();
    c
}

/// An enabled target over `conn`.
pub(crate) fn enabled_with(conn: MockConnection) -> Target {
    Target::with_connection(
        "test-host.example.com",
        TargetState::Enabled,
        Box::new(conn),
    )
}

thread_local! {
    static SINK: std::cell::RefCell<Option<Vec<(tracing::Level, String)>>> = const { std::cell::RefCell::new(None) };
}

struct CaptureLayer;

struct FieldVisitor(String);

impl tracing::field::Visit for FieldVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        use std::fmt::Write as _;
        let _ = write!(self.0, " {}={value:?}", field.name());
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for CaptureLayer {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        SINK.with(|s| {
            if let Some(buf) = s.borrow_mut().as_mut() {
                let mut v = FieldVisitor(String::new());
                event.record(&mut v);
                buf.push((*event.metadata().level(), v.0));
            }
        });
    }
}

/// The texts of [`capture_leveled_events`], one per line.
pub(crate) async fn capture_events(f: impl std::future::Future<Output = ()>) -> String {
    let events = capture_leveled_events(f).await;
    let texts: Vec<String> = events.into_iter().map(|(_, text)| text).collect();
    texts.join("\n")
}

/// Every event emitted by `f` on this thread, all fields included. The
/// subscriber is global and only the sink is thread-local, so a callsite first
/// reached from another thread cannot be cached as disabled.
pub(crate) async fn capture_leveled_events(
    f: impl std::future::Future<Output = ()>,
) -> Vec<(tracing::Level, String)> {
    use tracing_subscriber::layer::SubscriberExt;
    static ONCE: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    ONCE.get_or_init(|| {
        let _ = tracing::subscriber::set_global_default(
            tracing_subscriber::registry::Registry::default().with(CaptureLayer),
        );
    });
    SINK.with(|s| *s.borrow_mut() = Some(Vec::new()));
    f.await;
    SINK.with(|s| s.borrow_mut().take()).unwrap_or_default()
}
