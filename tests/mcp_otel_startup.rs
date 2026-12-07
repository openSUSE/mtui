//! `mtui-mcp` must answer `initialize` while the OTLP collector hangs: the
//! startup probe runs in the background instead of gating the transport.
//!
//! Gated behind the `mcp` feature: the `mtui-mcp` binary only exists then.

#![cfg(feature = "mcp")]

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

const INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"otel-startup-test","version":"0"}}}"#;

#[test]
fn initialize_answers_while_the_collector_hangs() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind collector stand-in");
    let port = listener.local_addr().expect("local addr").port();
    // Accept and hold every connection open without replying.
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming().flatten() {
            held.push(stream);
        }
    });

    let home = std::env::temp_dir().join(format!("mtui-otel-startup-{}", std::process::id()));
    std::fs::create_dir_all(&home).expect("scratch home");

    let mut child = Command::new(env!("CARGO_BIN_EXE_mtui-mcp"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env(
            "OTEL_EXPORTER_OTLP_ENDPOINT",
            format!("http://127.0.0.1:{port}"),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn mtui-mcp");

    let mut stdin = child.stdin.take().expect("child stdin");
    let stdout = child.stdout.take().expect("child stdout");
    writeln!(stdin, "{INITIALIZE}").expect("write initialize");
    stdin.flush().expect("flush initialize");

    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = BufReader::new(stdout).read_line(&mut line);
        let _ = tx.send(line);
    });
    let reply = rx.recv_timeout(Duration::from_secs(5));

    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&home);

    let line = reply.expect("initialize must be answered within 5 s of a hanging collector");
    assert!(
        line.contains(r#""id":1"#) && line.contains("serverInfo"),
        "unexpected initialize reply: {line:?}"
    );
}
