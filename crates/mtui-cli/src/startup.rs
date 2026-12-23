//! Startup seeding: the pre-REPL work the `mtui` binary does before entering the
//! interactive loop.
//!
//! First an `-a`/`-k` update via [`Session::load_update`] (an explicitly requested
//! one resolving to a null report exits `1` rather than dropping into an empty
//! session), then the `--sut` hosts through the shared engine's `add_host`,
//! best-effort. [`seed_session`] returns [`ControlFlow`] so `main` maps a fatal
//! outcome to a process exit and this module never calls [`std::process::exit`].

use std::ops::ControlFlow;

use mtui_core::{Args, ExitStatus, LoadStopped, Registry, Session, dispatch_line};
use mtui_testreport::UpdateKind;
use mtui_types::Workflow;

/// Seeds `session` from the top-level `args` before the REPL starts.
///
/// `args.update()` (`-a`/`-k`) loads via [`Session::load_update`], autoconnecting
/// iff no `--sut` override was given; an empty RRID back means a null report for
/// an explicitly requested update, so it breaks with [`ExitStatus::Failure`]
/// rather than entering an empty REPL; a cancelled load breaks with
/// [`ExitStatus::Interrupted`]. Each `--sut` entry then dispatches
/// `add_host <fragment>`, logging any failure and continuing.
///
/// Returns [`ControlFlow::Continue`] when the session is ready for the REPL, or
/// [`ControlFlow::Break`] with the [`ExitStatus`] to exit with instead.
pub async fn seed_session(
    registry: &Registry,
    session: &mut Session,
    args: &Args,
) -> ControlFlow<ExitStatus> {
    if let Some(update) = args.update() {
        let autoconnect = args.sut.is_empty();
        let kind = match update.workflow {
            Workflow::Kernel => UpdateKind::Kernel,
            // `Args::update()` only ever yields `Auto` or `Kernel`; treat anything
            // else as the automatic default.
            _ => UpdateKind::Auto,
        };
        // `false`: this call always has a REPL prompter, which handles a stale hash.
        let rrid = match session
            .load_update(&update.id, autoconnect, kind, false)
            .await
        {
            Ok(rrid) => rrid,
            // Seeding runs before SIGINT is armed, so only a caller's own token
            // can fire here.
            Err(stopped @ (LoadStopped::Cancelled(_) | LoadStopped::Connecting(_))) => {
                tracing::warn!(update = %update.id, "loading the requested update was cancelled: {stopped}");
                return ControlFlow::Break(ExitStatus::Interrupted);
            }
            Err(stopped @ (LoadStopped::Busy(_) | LoadStopped::Closed(_))) => {
                tracing::error!(update = %update.id, "requested update could not be loaded: {stopped}");
                return ControlFlow::Break(ExitStatus::Failure);
            }
        };
        if rrid.is_empty() {
            // The load path already logged "does not exist".
            tracing::error!(update = %update.id, "requested update could not be loaded");
            return ControlFlow::Break(ExitStatus::Failure);
        }
        if let Some(line) = mtui_core::commands::saved_edits_notice(session, &rrid) {
            session.display.println(&line);
        }
        mtui_core::commands::support::note_minimal_report(session);
    }

    for sut in &args.sut {
        let line = format!("add_host {}", sut.print_args());
        if let Err(err) = dispatch_line(registry, session, &line).await {
            // One malformed `--sut` must not block the REPL.
            tracing::error!(%err, sut = ?sut.hosts(), "failed to add SUT host(s)");
        }
    }

    ControlFlow::Continue(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::{Arc, Mutex};

    use mtui_config::Config;
    use mtui_core::args::ColorArg;
    use mtui_core::{ColorMode, CommandPromptDisplay, register_all};

    /// Default top-level args with everything unset.
    fn args() -> Args {
        Args {
            template_dir: None,
            sut: Vec::new(),
            connection_timeout: None,
            reboot_timeout: None,
            reboot_retries: None,
            debug: false,
            config: None,
            color: ColorArg::Never,
            gitea_token: None,
            ssl_verify: None,
            auto_review_id: None,
            kernel_review_id: None,
        }
    }

    /// A `Write` sink backed by a shared buffer so a test can read the output.
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for SharedBuf {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A session whose load fails instantly **offline**: the teregen address is
    /// a closed local port, `template_dir` does not exist, and refhosts resolve
    /// from a local file.
    fn session_with_buffer() -> (Session, Arc<Mutex<Vec<u8>>>) {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let display = CommandPromptDisplay::with_sink(
            Box::new(SharedBuf(Arc::clone(&buf))),
            ColorMode::Never,
        );
        let mut config = Config::default();
        config.teregen_api_v2 = "http://127.0.0.1:1".to_owned();
        config.refhosts_resolvers = "path".to_owned();
        config.template_dir =
            std::env::temp_dir().join("mtui-p67-empty-template-dir-that-does-not-exist");
        (Session::with_display(config, true, display), buf)
    }

    /// A startup load that finds uncommitted edits an earlier run saved says
    /// so, as `load_template` does.
    #[tokio::test]
    async fn a_saved_copy_found_at_startup_is_announced() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        const RRID: &str = "SUSE:Maintenance:46455:423390";
        let fixture = mtui_types::fixtures::MAINTENANCE_OBS;
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(format!("/reports/{RRID}")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(fixture)
                    .insert_header("etag", "\"fx\""),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/schema"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(mtui_types::report_document::SCHEMA_JSON),
            )
            .mount(&server)
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let mut edited: serde_json::Value = serde_json::from_str(fixture).unwrap();
        edited["verdict"] = "PASSED".into();
        let copy = tmp
            .path()
            .join(RRID)
            .join(mtui_testreport::uncommitted::FILE_NAME);
        std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
        std::fs::write(
            &copy,
            serde_json::to_vec(&serde_json::json!({
                "format": 2, "saved_at": "2026-12-09T10:00:00Z", "etag": "\"fx\"",
                "writer": {"pid": 7, "host": "h", "started": "2026-12-09T09:00:00Z"},
                "document": edited,
            }))
            .unwrap(),
        )
        .unwrap();
        let registry = register_all();
        let (mut session, buf) = session_with_buffer();
        session.config.teregen_api_v2 = server.uri();
        session.config.template_dir = tmp.path().to_path_buf();
        let mut a = args();
        a.kernel_review_id = Some(RRID.parse().unwrap());

        let flow = seed_session(&registry, &mut session, &a).await;

        assert_eq!(flow, ControlFlow::Continue(()));
        let out = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        assert!(
            out.contains("uncommitted edits from 2026-12-09T10:00:00Z by pid 7 on h")
                && out.contains("found (1 section: verdict)"),
            "{out}"
        );
    }

    /// A startup load of a minimal report says what it is, as `load_template`
    /// does.
    #[tokio::test]
    async fn a_minimal_report_loaded_at_startup_is_noted() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        const RRID: &str = "SUSE:SLFO:1.2:7819";
        let server = MockServer::start().await;
        let doc =
            mtui_types::fixtures::slfo_minimal().replace("https://src.suse.de", &server.uri());
        let commit =
            serde_json::from_str::<serde_json::Value>(&doc).unwrap()["update"]["origin"]["commit"]
                .clone();
        Mock::given(method("GET"))
            .and(path(format!("/reports/{RRID}")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(doc)
                    .insert_header("etag", "\"fx\""),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/schema"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(mtui_types::report_document::SCHEMA_JSON),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/products/SLFO/pulls/7819"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"head": {"sha": commit}})),
            )
            .mount(&server)
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let registry = register_all();
        let (mut session, buf) = session_with_buffer();
        session.config.teregen_api_v2 = server.uri();
        session.config.gitea_url = server.uri();
        session.config.gitea_token = "tok".to_owned();
        session.config.template_dir = tmp.path().to_path_buf();
        let mut a = args();
        a.auto_review_id = Some(RRID.parse().unwrap());

        let flow = seed_session(&registry, &mut session, &a).await;

        assert_eq!(flow, ControlFlow::Continue(()));
        assert_eq!(
            String::from_utf8(buf.lock().unwrap().clone()).unwrap(),
            format!(
                "note: {RRID} is a minimal report: no product composes this update, so there \
                 is nothing to install; TeReGen searched \
                 https://download.suse.de/ibs/SUSE:/SLFO:/1.2:/PullRequest:/7819:/SLES/product/repo \
                 and replaces this report with the full one if a product composes the update, \
                 unless an upload changed it\n"
            )
        );
    }

    /// With no `-a/-k` and no `--sut`, seeding is a no-op that continues to the
    /// REPL.
    #[tokio::test]
    async fn no_update_no_sut_continues() {
        let registry = register_all();
        let (mut session, _buf) = session_with_buffer();
        let flow = seed_session(&registry, &mut session, &args()).await;
        assert_eq!(flow, ControlFlow::Continue(()));
    }

    /// An unloadable explicit update yields a null report and exit 1, not an
    /// empty REPL.
    #[tokio::test]
    async fn explicit_update_that_fails_to_load_exits_one() {
        let registry = register_all();
        let (mut session, _buf) = session_with_buffer();
        let mut a = args();
        a.auto_review_id = Some("SUSE:Maintenance:99999:99999".parse().unwrap());
        let flow = seed_session(&registry, &mut session, &a).await;
        assert_eq!(flow, ControlFlow::Break(ExitStatus::Failure));
    }

    /// A load cancelled while it waits for TeReGen exits as interrupted, not
    /// as a failed load.
    #[tokio::test]
    async fn explicit_update_cancelled_while_loading_exits_interrupted() {
        let registry = register_all();
        let (mut session, _buf) = session_with_buffer();
        let generating = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        session.config.teregen_api_v2 = format!("http://{}", generating.local_addr().unwrap());
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            for mut conn in generating.incoming().flatten() {
                let _ = conn.read(&mut [0u8; 4096]);
                let _ = conn.write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                );
            }
        });
        session.cancel_token().cancel();
        let mut a = args();
        a.auto_review_id = Some("SUSE:Maintenance:99999:99999".parse().unwrap());

        let flow = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            seed_session(&registry, &mut session, &a),
        )
        .await
        .expect("a cancelled load must not wait out the busy poll");

        assert_eq!(flow, ControlFlow::Break(ExitStatus::Interrupted));
    }

    /// A `--sut` host that cannot connect is logged and skipped; seeding still
    /// continues to the REPL.
    #[tokio::test]
    async fn sut_host_failure_is_skipped_and_continues() {
        let registry = register_all();
        let (mut session, _buf) = session_with_buffer();
        let mut a = args();
        a.sut = vec!["unreachable.invalid".parse().unwrap()];
        let flow = seed_session(&registry, &mut session, &a).await;
        assert_eq!(flow, ControlFlow::Continue(()));
        assert!(
            !session
                .targets()
                .names()
                .contains(&"unreachable.invalid".to_owned())
        );
    }
}
