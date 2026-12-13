//! Shared tracing-capture helper for the integration suite and, through a
//! `#[path]` include in `lib.rs`, the unit tests.
//!
//! One copy per test binary, because the subscriber it installs is **global**
//! and `set_global_default` succeeds only once per process.
//!
//! ## Why global rather than `tracing::subscriber::set_default`
//!
//! `tracing` caches callsite *interest* process-wide. A callsite first reached
//! from a thread with no subscriber installed is cached as `Interest::never()`
//! and then stays silent for every later capture, no matter which subscriber is
//! active — and a thread-local default does not invalidate that cache. With
//! libtest running tests in parallel, whether a given callsite was "poisoned"
//! before a capturing test reached it is a race, so a log assertion fails (or,
//! worse, passes vacuously) depending on test order.
//!
//! A subscriber that is always installed keeps interest pinned to `always`.
//! Scoping moves to a thread-local sink: events on a thread with no active
//! capture are dropped, so concurrent tests cannot see each other's lines.

use std::cell::RefCell;
use std::fmt::Write as _;
use std::sync::OnceLock;

use tracing::field::{Field, Visit};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
use tracing_subscriber::registry::Registry;

thread_local! {
    /// The active capture buffer for this thread, if any.
    static SINK: RefCell<Option<Vec<(tracing::Level, String)>>> = const { RefCell::new(None) };
}

struct CaptureLayer;

struct FieldVisitor(String);

impl Visit for FieldVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.0, "{value:?}");
        } else {
            let _ = write!(self.0, " {}={value:?}", field.name());
        }
    }
}

impl<S: tracing::Subscriber> Layer<S> for CaptureLayer {
    fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
        SINK.with(|s| {
            if let Some(buf) = s.borrow_mut().as_mut() {
                let mut v = FieldVisitor(String::new());
                event.record(&mut v);
                buf.push((*event.metadata().level(), v.0));
            }
        });
    }
}

/// Install the forwarding subscriber once for this test binary.
fn install() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        // A pre-existing global default (another harness, a future test)
        // is not an error here: the capture simply yields nothing, which the
        // callers' anti-vacuity panics report loudly.
        let _ = tracing::subscriber::set_global_default(Registry::default().with(CaptureLayer));
    });
}

fn start() {
    install();
    SINK.with(|s| *s.borrow_mut() = Some(Vec::new()));
}

fn finish(with_level: bool) -> String {
    SINK.with(|s| s.borrow_mut().take())
        .unwrap_or_default()
        .into_iter()
        .map(|(level, line)| {
            if with_level {
                format!("{level} {line}")
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Capture the message and every other field (as ` name=value`) of each
/// tracing event emitted by `f` on this thread, newline-joined.
pub async fn capture_logs<F, Fut>(f: F) -> String
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    start();
    f().await;
    finish(false)
}

/// [`capture_logs`] with each line prefixed by its level (`WARN ...`), kept
/// separate so line-start assertions elsewhere stay meaningful.
#[allow(
    dead_code,
    reason = "used by the integration suite, not the unit tests"
)]
pub async fn capture_leveled_logs<F, Fut>(f: F) -> String
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    start();
    f().await;
    finish(true)
}

/// [`capture_logs`] for synchronous code.
#[allow(
    dead_code,
    reason = "used by the integration suite, not the unit tests"
)]
pub fn capture_logs_sync(f: impl FnOnce()) -> String {
    start();
    f();
    finish(false)
}
