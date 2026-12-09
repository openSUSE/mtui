//! `mtui-mcp` on stdio exits on `SIGTERM` with status 143, both while it still
//! waits for the client's `initialize` and after a completed shutdown with the
//! client's stdin still open.
//!
//! Gated behind the `mcp` feature: the `mtui-mcp` binary only exists then.

#![cfg(all(feature = "mcp", unix))]

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"signal-test","version":"0"}}}"#;
const INITIALIZED: &str = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
const TOOLS_LIST: &str = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#;

/// `mtui-mcp` on stdio in a scratch home, with stdin and stdout piped, and a
/// receiver that fires once its signal handlers are installed.
fn spawn(tag: &str) -> (Child, PathBuf, mpsc::Receiver<()>) {
    let home = std::env::temp_dir().join(format!("mtui-mcp-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&home).expect("scratch home");

    let mut child = Command::new(env!("CARGO_BIN_EXE_mtui-mcp"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("RUST_LOG", "mtui_mcp=info")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn mtui-mcp");

    // Logged once the handlers are installed, so a SIGTERM after it cannot hit
    // the default action.
    let stderr = child.stderr.take().expect("child stderr");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if line.contains("serving on stdio") {
                let _ = tx.send(());
            }
        }
    });
    (child, home, rx)
}

/// Sends `SIGTERM` and waits up to `bound` for the exit.
fn sigterm(child: &mut Child, bound: Duration) -> Option<ExitStatus> {
    Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .expect("run kill");
    let began = Instant::now();
    while began.elapsed() < bound {
        if let Some(status) = child.try_wait().expect("try_wait") {
            return Some(status);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    None
}

fn reap(mut child: Child, home: &PathBuf) {
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(home);
}

#[test]
fn sigterm_before_initialize_exits_143() {
    let (mut child, home, ready) = spawn("signal");
    // Held open, and no `initialize` sent.
    let _stdin = child.stdin.take().expect("child stdin");

    let status = ready
        .recv_timeout(Duration::from_secs(10))
        .ok()
        .and_then(|()| sigterm(&mut child, Duration::from_secs(3)));
    reap(child, &home);

    let status = status.expect("mtui-mcp must start serving, then exit within 3 s of SIGTERM");
    assert_eq!(status.code(), Some(143), "{status:?}");
}

#[test]
fn sigterm_after_initialize_with_stdin_open_exits_143() {
    let (mut child, home, ready) = spawn("signal-init");
    let mut stdin = child.stdin.take().expect("child stdin");
    let stdout = child.stdout.take().expect("child stdout");
    let (tx, replies) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
    });

    // A `tools/list` reply comes from the running service, so the handshake is
    // done and the pre-initialize exit can no longer answer the signal.
    let served = ready.recv_timeout(Duration::from_secs(10)).is_ok() && {
        for message in [INITIALIZE, INITIALIZED, TOOLS_LIST] {
            writeln!(stdin, "{message}").expect("write to mtui-mcp");
        }
        stdin.flush().expect("flush stdin");
        let deadline = Instant::now() + Duration::from_secs(10);
        std::iter::from_fn(|| {
            replies
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .ok()
        })
        .any(|line| line.contains(r#""id":2"#))
    };
    // stdin stays open across the shutdown: only the signal ends it.
    let status = served.then(|| sigterm(&mut child, Duration::from_secs(10)));
    drop(stdin);
    reap(child, &home);

    let status = status
        .expect("mtui-mcp must answer tools/list after initialize")
        .expect("mtui-mcp must exit within 10 s of SIGTERM with stdin still open");
    assert_eq!(status.code(), Some(143), "{status:?}");
}
