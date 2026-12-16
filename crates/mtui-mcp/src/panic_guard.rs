//! Containing a panic to the tool call that raised it.
//!
//! One panicking call must not end the process and every session it serves, so
//! a tool call runs under [`contain`], which turns an unwinding panic into
//! [`Panicked`]. The reply carries only where it panicked, never the payload:
//! a panic message can quote client text.

use std::cell::RefCell;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::Once;

use futures::FutureExt;

#[cfg(all(panic = "abort", not(test)))]
compile_error!(
    "mtui-mcp contains a panicking tool call by unwinding it; build it with \
     `panic = \"unwind\"`"
);

thread_local! {
    /// Where the latest panic on this thread was raised, set by the hook.
    static LOCATION: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// A tool call that panicked, by where it panicked.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Panicked {
    /// `file:line:col` of the panic, when the hook saw it.
    pub(crate) location: Option<String>,
}

/// Records each panic's location for [`contain`], then runs the previous hook.
///
/// Idempotent; the payload still reaches the previous hook, so it lands in the
/// server's own log.
pub(crate) fn install_hook() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let location = info.location().map(ToString::to_string);
            LOCATION.with(|slot| *slot.borrow_mut() = location);
            previous(info);
        }));
    });
}

/// Runs `fut`, turning a panic in any of its polls into [`Panicked`].
///
/// # Errors
///
/// [`Panicked`] when `fut` panicked; the future is dropped by then.
pub(crate) async fn contain<F: Future>(fut: F) -> Result<F::Output, Panicked> {
    install_hook();
    // The hook runs on the panicking thread, the one this poll runs on.
    LOCATION.with(|slot| slot.borrow_mut().take());
    AssertUnwindSafe(fut)
        .catch_unwind()
        .await
        .map_err(|_payload| Panicked {
            location: LOCATION.with(|slot| slot.borrow_mut().take()),
        })
}

/// The reply to a call that panicked: no payload, only where, and what the
/// post-panic release did.
pub(crate) fn panicked_text(tool: &str, panicked: &Panicked, unlock: Option<&str>) -> String {
    let at = panicked
        .location
        .as_deref()
        .map(|location| format!(" at {location}"))
        .unwrap_or_default();
    let clause = unlock
        .map(|clause| format!(" ({clause})"))
        .unwrap_or_default();
    format!(
        "internal error: `{tool}` panicked{at}; the call did not complete{clause}. \
         Check the hosts with `list_locks` before retrying"
    )
}

/// Awaits a blocking task, re-raising its panic here so the call's own
/// [`contain`] handles it; a `JoinError` prints the payload.
///
/// The hook records the location on the blocking thread, so it is carried
/// over to this one before the panic resumes, where [`contain`] reads it.
///
/// # Errors
///
/// The [`JoinError`](tokio::task::JoinError) of a task that was cancelled.
pub(crate) async fn join_blocking<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, tokio::task::JoinError> {
    let joined = tokio::task::spawn_blocking(move || {
        std::panic::catch_unwind(AssertUnwindSafe(f))
            .map_err(|payload| (payload, LOCATION.with(|slot| slot.borrow_mut().take())))
    })
    .await?;
    joined.or_else(|(payload, location)| {
        LOCATION.with(|slot| *slot.borrow_mut() = location);
        std::panic::resume_unwind(payload)
    })
}

/// Re-raises a panic [`contain`] caught, so the next `contain` out catches it
/// at the same location.
pub(crate) fn resume(panicked: Panicked) -> ! {
    LOCATION.with(|slot| *slot.borrow_mut() = panicked.location);
    std::panic::resume_unwind(Box::new(()))
}

/// The test-only `Caller` job that makes a blocking task panic: the tests'
/// way into a closure no input can make panic.
#[cfg(test)]
pub(crate) const TRIP_JOB: &str = "panic-tripwire";

/// Whether the current call asked its blocking tasks to panic.
#[cfg(test)]
pub(crate) fn trip_armed() -> bool {
    crate::lock_board::Caller::current().job.as_deref() == Some(TRIP_JOB)
}

#[cfg(not(test))]
pub(crate) const fn trip_armed() -> bool {
    false
}

/// Panics, inside a blocking task, when [`trip_armed`] said so.
#[cfg(test)]
pub(crate) fn trip(armed: bool) {
    assert!(
        !armed,
        "{} in a blocking task",
        crate::testkit::PANIC_MARKER
    );
}

#[cfg(not(test))]
pub(crate) fn trip(_armed: bool) {}

#[cfg(test)]
thread_local! {
    /// The background task [`trip_task`] makes panic on this thread.
    static TRIPPED_TASK: std::cell::Cell<Option<&'static str>> =
        const { std::cell::Cell::new(None) };
}

/// Makes the background task `name` panic at its next [`trip_task`] on this
/// thread: the tests' way into a task no input can make panic.
#[cfg(test)]
pub(crate) fn arm_task_trip(name: &'static str) {
    TRIPPED_TASK.with(|slot| slot.set(Some(name)));
}

/// Panics when [`arm_task_trip`] armed the task `name` on this thread.
#[cfg(test)]
pub(crate) fn trip_task(name: &'static str) {
    assert!(
        TRIPPED_TASK.with(std::cell::Cell::get) != Some(name),
        "{} in the {name}",
        crate::testkit::PANIC_MARKER
    );
}

#[cfg(not(test))]
pub(crate) const fn trip_task(_name: &'static str) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn contain_returns_the_output_or_the_panic_location() {
        install_hook();
        assert_eq!(contain(async { 7 }).await, Ok(7));

        let panicked = contain(async {
            tokio::task::yield_now().await;
            panic!("secret-marker");
        })
        .await
        .expect_err("the second poll panics");
        let location = panicked.location.expect("the hook saw it");
        assert!(location.starts_with(file!()), "{location}");
        assert!(!location.contains("secret-marker"));
    }

    #[test]
    fn panicked_text_names_the_tool_and_location_and_the_release() {
        let panicked = Panicked {
            location: Some("src/x.rs:1:2".to_owned()),
        };
        assert_eq!(
            panicked_text("run", &panicked, Some("unlocked: h1")),
            "internal error: `run` panicked at src/x.rs:1:2; the call did not complete \
             (unlocked: h1). Check the hosts with `list_locks` before retrying"
        );
        assert_eq!(
            panicked_text("run", &Panicked::default(), None),
            "internal error: `run` panicked; the call did not complete. Check the hosts \
             with `list_locks` before retrying"
        );
    }
}
