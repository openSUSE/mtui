//! Covers the `SlReport` surface: `id`, `parser`, `update_repos_parser` (both
//! dispatch branches), `check_hash` (the Gitea match/mismatch compare via
//! wiremock), and `set_repo`.

use mtui_config::options::Config;
use mtui_hosts::HostsGroup;
use mtui_testreport::{HashCheck, SlReport, TestReport};
use mtui_types::{RequestReviewID, UpdateSource};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn config() -> Config {
    Config::default()
}

fn http() -> mtui_datasources::HttpClient {
    mtui_datasources::HttpClient::new(mtui_datasources::VerifyPolicy::Default(true)).unwrap()
}

fn rrid(s: &str) -> RequestReviewID {
    RequestReviewID::parse(s).expect("valid rrid")
}

/// Build an RRID then override its `maintenance_id` directly.
fn rrid_with_maint(maint: &str) -> RequestReviewID {
    let mut r = rrid("SUSE:SLFO:99:7");
    r.maintenance_id = maint.to_string();
    r
}

#[test]
fn id_returns_rrid_string() {
    let mut r = SlReport::new(config());
    r.base_mut().rrid = Some(rrid("SUSE:SLFO:1.1:7"));
    assert_eq!(r.id(), "SUSE:SLFO:1.1:7");
}

#[test]
fn id_empty_when_no_rrid() {
    let r = SlReport::new(config());
    assert_eq!(r.id(), "");
}

#[test]
fn update_repos_parser_uses_reporepoparse_when_repositories_set() {
    let mut r = SlReport::new(config());
    r.base_mut().rrid = Some(rrid("SUSE:SLFO:1.1:7"));
    r.base_mut()
        .repositories
        .insert("https://example.com/SLES-15-x86_64/".to_string());
    r.base_mut().products = vec!["SLES 15 (x86_64)".to_string()];
    let out = r.update_repos_parser();
    // reporepoparse matched the repo by name-version-arch.
    assert_eq!(
        out.values().next().unwrap(),
        "https://example.com/SLES-15-x86_64/"
    );
}

/// Precedence: a git-served `1.1` carrying `repositories` still takes
/// `reporepoparse`, not `gitrepoparse` — the short-circuit outranks the source.
/// Pins the short-circuit staying *first*: it must fail (fall to
/// `gitrepoparse`) against a version that moved the `update_source` branch
/// above the `repositories` check.
#[test]
fn update_repos_parser_repositories_outrank_git_source() {
    let mut r = SlReport::new(config());
    r.base_mut().rrid = Some(rrid("SUSE:SLFO:1.1:7"));
    r.base_mut().update_source = UpdateSource::Git;
    r.base_mut()
        .repositories
        .insert("https://example.com/SLES-15-x86_64/".to_string());
    r.base_mut().products = vec!["SLES 15 (x86_64)".to_string()];
    let out = r.update_repos_parser();
    assert_eq!(
        out.values().next().unwrap(),
        "https://example.com/SLES-15-x86_64/"
    );
}

/// Git-served at `1.1`: `gitrepoparse`.
#[test]
fn update_repos_parser_uses_gitrepoparse_when_git_at_1_1() {
    let mut r = SlReport::new(config());
    r.base_mut().rrid = Some(rrid("SUSE:SLFO:1.1:7"));
    r.base_mut().update_source = UpdateSource::Git;
    r.base_mut().repository = "https://example.com".to_string();
    r.base_mut().products = vec!["SLES 15 (x86_64)".to_string()];
    let out = r.update_repos_parser();
    assert_eq!(out.values().next().unwrap(), "https://example.com/standard");
}

/// Git-served at `1.2`.
#[test]
fn update_repos_parser_uses_gitrepoparse_when_git_at_1_2() {
    let mut r = SlReport::new(config());
    r.base_mut().rrid = Some(rrid_with_maint("2.0"));
    r.base_mut().update_source = UpdateSource::Git;
    r.base_mut().repository = "https://example.com".to_string();
    r.base_mut().products = vec!["SLES 15 (x86_64)".to_string()];
    let out = r.update_repos_parser();
    assert_eq!(out.values().next().unwrap(), "https://example.com/standard");
}

const SHA_A: &str = "0123456789abcdef0123456789abcdef01234567";
const SHA_B: &str = "89abcdef0123456789abcdef0123456789abcdef";

/// Mount a GET on the PR endpoint returning `{ "head": { "sha": <sha> } }`,
/// which `Gitea::get_hash` reads.
async fn mount_pr_head_sha(server: &MockServer, sha: &str) {
    Mock::given(method("GET"))
        .and(path("/api/v1/repos/owner/repo/pulls/1"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "head": { "sha": sha } })),
        )
        .mount(server)
        .await;
}

fn config_with_gitea(server: &MockServer) -> Config {
    let mut cfg = Config::default();
    // `Gitea::new` rejects an empty token; a non-empty one lets the client build.
    cfg.gitea_token = "tok".to_string();
    // Trust the (loopback) mock origin so the token guard allows the request.
    cfg.gitea_url = server.uri();
    cfg
}

#[tokio::test]
async fn check_hash_gitea_compare_match() {
    let server = MockServer::start().await;
    mount_pr_head_sha(&server, SHA_A).await;

    let mut r = SlReport::new(config_with_gitea(&server));
    r.base_mut().rrid = Some(rrid_with_maint("2.0"));
    r.base_mut().update_source = UpdateSource::Git;
    r.base_mut().giteacohash = Some(SHA_A.to_string());
    r.base_mut().giteaprapi = Some(format!("{}/api/v1/repos/owner/repo/pulls/1", server.uri()));

    assert_eq!(r.check_hash(&http()).await, HashCheck::Ok);
}

#[tokio::test]
async fn check_hash_gitea_compare_mismatch() {
    let server = MockServer::start().await;
    mount_pr_head_sha(&server, SHA_B).await;

    let mut r = SlReport::new(config_with_gitea(&server));
    r.base_mut().rrid = Some(rrid_with_maint("2.0"));
    r.base_mut().update_source = UpdateSource::Git;
    r.base_mut().giteacohash = Some(SHA_A.to_string());
    r.base_mut().giteaprapi = Some(format!("{}/api/v1/repos/owner/repo/pulls/1", server.uri()));

    assert_eq!(
        r.check_hash(&http()).await,
        HashCheck::Mismatch {
            expected: SHA_A.to_string(),
            actual: SHA_B.to_string(),
        }
    );
}

/// A malformed PR head is its own failed check, not a mismatch, and does not
/// quote it. Mutations caught: `get_hash` passing the raw head; reporting it
/// as a generic `Failed`.
#[tokio::test]
async fn check_hash_fails_on_a_malformed_head() {
    let server = MockServer::start().await;
    mount_pr_head_sha(&server, "xyz\u{1b}[2J").await;

    let mut r = SlReport::new(config_with_gitea(&server));
    r.base_mut().rrid = Some(rrid_with_maint("2.0"));
    r.base_mut().update_source = UpdateSource::Git;
    r.base_mut().giteacohash = Some(SHA_A.to_string());
    r.base_mut().giteaprapi = Some(format!("{}/api/v1/repos/owner/repo/pulls/1", server.uri()));

    let check = r.check_hash(&http()).await;
    assert!(
        matches!(&check, HashCheck::BadHead(m)
            if m.ends_with("- malformed head.sha") && !m.contains("xyz")),
        "{check:?}"
    );
}

/// The check rides the caller's client, not one rebuilt from a config whose own
/// TLS posture cannot build.
#[tokio::test]
async fn check_hash_uses_the_given_client() {
    let server = MockServer::start().await;
    mount_pr_head_sha(&server, SHA_A).await;

    let mut cfg = config_with_gitea(&server);
    cfg.ssl_verify = mtui_config::SslVerify::CaBundle("/nonexistent/mtui-ca.pem".into());
    assert!(mtui_datasources::HttpClient::from_config(&cfg).is_err());
    let mut r = SlReport::new(cfg);
    r.base_mut().rrid = Some(rrid_with_maint("2.0"));
    r.base_mut().update_source = UpdateSource::Git;
    r.base_mut().giteacohash = Some(SHA_A.to_string());
    r.base_mut().giteaprapi = Some(format!("{}/api/v1/repos/owner/repo/pulls/1", server.uri()));

    assert_eq!(r.check_hash(&http()).await, HashCheck::Ok);
}

/// An empty token is refused before any request, as its own verdict.
#[tokio::test]
async fn check_hash_without_a_token_is_missing_token() {
    let server = MockServer::start().await;
    let mut cfg = config_with_gitea(&server);
    cfg.gitea_token = String::new();
    let mut r = SlReport::new(cfg);
    r.base_mut().giteaprapi = Some(format!("{}/api/v1/repos/owner/repo/pulls/1", server.uri()));

    assert_eq!(r.check_hash(&http()).await, HashCheck::MissingToken);
    assert!(server.received_requests().await.unwrap().is_empty());
}

/// The `#398` gate restored: a git-served update at the classic `1.1`
/// maintenance id runs the real Gitea comparison and catches a mismatch.
/// Must be observed red against the unfixed code, which bypassed Gitea for
/// every `1.1` maintenance id regardless of source.
#[tokio::test]
async fn check_hash_git_at_1_1_runs_gitea_compare_and_catches_mismatch() {
    let server = MockServer::start().await;
    mount_pr_head_sha(&server, SHA_B).await;

    let mut r = SlReport::new(config_with_gitea(&server));
    r.base_mut().rrid = Some(rrid("SUSE:SLFO:1.1:7"));
    r.base_mut().update_source = UpdateSource::Git;
    r.base_mut().giteacohash = Some(SHA_A.to_string());
    r.base_mut().giteaprapi = Some(format!("{}/api/v1/repos/owner/repo/pulls/1", server.uri()));

    assert_eq!(
        r.check_hash(&http()).await,
        HashCheck::Mismatch {
            expected: SHA_A.to_string(),
            actual: SHA_B.to_string(),
        }
    );
}

// --- perform_install / perform_uninstall (OperationGroup seam) --------------

use std::collections::BTreeSet;

use mtui_hosts::{MockConnection, Target};
use mtui_types::enums::TargetState;
use mtui_types::hostlog::CommandLog;
use mtui_types::system::{System, SystemProduct};

/// An enabled SLES 15.5 host in a group built exactly the way production builds
/// it — `HostsGroup::new` and nothing else.
///
/// Deliberately no test-only `PlanProvider`: an earlier stub returned the same
/// doer for every role, which hid that production injected no provider at all
/// (so `install` ran nothing) and made `perform_uninstall` look correct while
/// asserting an *install* command.
fn production_sles_group() -> (HostsGroup, MockConnection) {
    production_sles_group_on(
        MockConnection::new("h1").with_default(CommandLog::new("", "done", "", 0, 1)),
    )
}

fn production_sles_group_on(conn: MockConnection) -> (HostsGroup, MockConnection) {
    let handle = conn.clone();
    let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
    t.set_system(
        System::new(
            SystemProduct::new("SLES", "15.5", "x86_64"),
            BTreeSet::new(),
            false,
        ),
        false,
    );
    (HostsGroup::new(vec![t], false), handle)
}

#[tokio::test]
async fn perform_install_runs_a_command_on_a_production_built_group() {
    let r = SlReport::new(config());
    let (mut group, handle) = production_sles_group();

    let res = r
        .perform_install(&mut group, &["pkg-a".to_owned()], true, &mut Vec::new())
        .await;

    assert_eq!(
        handle.commands(),
        vec!["LC_ALL=C zypper -n in -y -l pkg-a".to_owned()],
        "install must reach the host when the group is built the production way"
    );
    assert!(res.is_ok(), "a clean install returns Ok: {res:?}");
}

#[tokio::test]
async fn perform_install_drives_installer_doer() {
    let r = SlReport::new(config());
    let (mut group, handle) = production_sles_group();

    let res = r
        .perform_install(
            &mut group,
            &["pkg-a".to_owned(), "pkg-b".to_owned()],
            true,
            &mut Vec::new(),
        )
        .await;
    assert!(res.is_ok(), "a clean install returns Ok: {res:?}");

    assert_eq!(
        handle.commands(),
        vec!["LC_ALL=C zypper -n in -y -l pkg-a pkg-b".to_owned()]
    );
}

#[tokio::test]
async fn perform_uninstall_drives_uninstaller_doer() {
    let r = SlReport::new(config());
    let (mut group, handle) = production_sles_group();

    let res = r
        .perform_uninstall(&mut group, &["pkg".to_owned()], true, &mut Vec::new())
        .await;
    assert!(res.is_ok(), "a clean uninstall returns Ok: {res:?}");

    // The *uninstaller* table, not the installer: `rm`, not `in`.
    assert_eq!(
        handle.commands(),
        vec!["LC_ALL=C zypper -n rm pkg".to_owned()]
    );
}

/// A `zypper -x` dry run whose summary removes `names`.
fn dry_run_removing(names: &[&str]) -> CommandLog {
    let solvables: String = names
        .iter()
        .map(|n| format!("<solvable type=\"package\" name=\"{n}\"/>\n"))
        .collect();
    let xml = format!(
        "<?xml version='1.0'?>\n<stream>\n<install-summary>\n<to-remove>\n{solvables}\
         </to-remove>\n</install-summary>\n</stream>\n"
    );
    CommandLog::new("", xml, "", 0, 1)
}

#[tokio::test]
async fn perform_uninstall_resolves_a_dry_run_before_removing() {
    let r = SlReport::new(config());
    let (mut group, handle) = production_sles_group_on(
        MockConnection::new("h1")
            .with_default(CommandLog::new("", "done", "", 0, 1))
            .with_response(
                "LC_ALL=C zypper -x -n rm --dry-run pkg",
                dry_run_removing(&["pkg", "pkg-devel"]),
            ),
    );
    let mut diagnostics = Vec::new();

    let res = r
        .perform_uninstall(&mut group, &["pkg".to_owned()], false, &mut diagnostics)
        .await;

    assert!(res.is_ok(), "{res:?}");
    assert_eq!(
        handle.commands(),
        vec![
            "LC_ALL=C zypper -x -n rm --dry-run pkg".to_owned(),
            "LC_ALL=C zypper -n rm pkg".to_owned()
        ]
    );
    assert_eq!(
        diagnostics
            .iter()
            .map(|d| d.text.as_str())
            .collect::<Vec<_>>(),
        vec!["h1: the transaction also removes pkg-devel"]
    );
}

// --- set_repo (SetRepo impl -> RepoManager::run_zypper) ---------------------

use mtui_hosts::{RepoOp, SetRepo};

/// Builds an enabled single target over a mock connection whose product matches
/// `sles`, returning the target plus a handle to inspect issued commands.
fn sles_target() -> (Target, MockConnection) {
    let conn = MockConnection::new("h1");
    let handle = conn.clone();
    let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
    t.set_system(
        System::new(
            SystemProduct::new("SLES", "15.5", "x86_64"),
            BTreeSet::new(),
            false,
        ),
        false,
    );
    (t, handle)
}

/// An SL report whose `update_repos` maps the host's product to one URL.
fn sl_with_repo() -> SlReport {
    let mut r = SlReport::new(config());
    r.base_mut().rrid = Some(rrid("SUSE:SLFO:1:2"));
    r.base_mut().update_repos.insert(
        SystemProduct::new("SLES", "15.5", "x86_64"),
        "https://example/repo".to_owned(),
    );
    r
}

#[tokio::test]
async fn set_repo_add_uses_sl_ar_flags() {
    let r = sl_with_repo();
    let (mut t, handle) = sles_target();

    r.set_repo(&mut t, RepoOp::Add).await;

    let cmds = handle.commands();
    assert!(
        cmds.iter().any(|c| c.starts_with("zypper -n ar -cfGkn ")
            && c.contains("issue-SLES:15.5:p=1:2")
            && c.contains("https://example/repo")),
        "expected SL `zypper -n ar -cfGkn ... issue-...` add, got {cmds:?}"
    );
    assert_eq!(cmds.last().map(String::as_str), Some("zypper -n ref"));
}

#[tokio::test]
async fn set_repo_remove_uses_rr() {
    let r = sl_with_repo();
    let (mut t, handle) = sles_target();

    r.set_repo(&mut t, RepoOp::Remove).await;

    let cmds = handle.commands();
    assert!(
        cmds.iter()
            .any(|c| c == "zypper -n rr https://example/repo"),
        "expected `zypper -n rr <url>`, got {cmds:?}"
    );
}

#[tokio::test]
async fn set_repo_no_rrid_is_a_noop() {
    // No RRID loaded -> nothing to (un)register; must not touch the host.
    let mut r = SlReport::new(config());
    r.base_mut().update_repos.insert(
        SystemProduct::new("SLES", "15.5", "x86_64"),
        "https://example/repo".to_owned(),
    );
    let (mut t, handle) = sles_target();

    r.set_repo(&mut t, RepoOp::Add).await;

    assert!(
        handle.commands().is_empty(),
        "no-RRID set_repo must issue no commands"
    );
}
