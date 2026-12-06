//! Following a product pull request to its package pull requests, served
//! from the reduced captures in `mtui_types::fixtures::gitea`.

use mtui_datasources::{
    Gitea, GiteaError, HttpClient, PackagePr, SubmoduleBump, Unread, VerifyPolicy, submodule_bumps,
};
use serde_json::Value;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const PRODUCT: &str = "/api/v1/repos/products/SLFO/pulls/11108";
const CURL: &str = "/api/v1/repos/pool/curl/pulls/28";

fn fixture(name: &str) -> String {
    use mtui_types::fixtures::gitea as f;
    match name {
        "product_pull_11108.json" => f::PRODUCT_PULL_11108,
        "product_pull_11108.diff" => f::PRODUCT_PULL_11108_DIFF,
        "product_pull_7787.json" => f::PRODUCT_PULL_7787,
        "product_pull_7787.diff" => f::PRODUCT_PULL_7787_DIFF,
        "pool_curl_28.json" => f::POOL_CURL_28,
        "pool_curl_28.diff" => f::POOL_CURL_28_DIFF,
        "pool_389-ds_8.json" => f::POOL_389_DS_8,
        "product_pull_11120.json" => f::PRODUCT_PULL_11120,
        "product_pull_11120.diff" => f::PRODUCT_PULL_11120_DIFF,
        "pool_nvidia-open-driver-G06-signed_15.json" => f::POOL_NVIDIA_15,
        other => panic!("no fixture {other}"),
    }
    .to_owned()
}

fn json_fixture(name: &str) -> Value {
    serde_json::from_str(&fixture(name)).expect("fixture is JSON")
}

fn product_client(server: &MockServer, product: &str) -> Gitea {
    let http = HttpClient::new(VerifyPolicy::Default(true)).expect("client builds");
    Gitea::with_client(
        http,
        "tok".to_owned(),
        "tester".to_owned(),
        &format!("{}{product}", server.uri()),
        &server.uri(),
        None,
    )
    .expect("gitea client builds")
}

async fn serve(server: &MockServer, at: &str, response: ResponseTemplate, times: u64) {
    Mock::given(method("GET"))
        .and(path(at))
        .and(header("Authorization", "token tok"))
        .respond_with(response)
        .expect(times)
        .mount(server)
        .await;
}

fn ok_json(body: Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(body)
}

fn ok_text(body: String) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_string(body)
}

/// The curl update: the product pull request's body names `pool/curl!28`,
/// whose head is the commit the product diff moves `curl` to.
async fn curl_update(package: Value, diff: Option<ResponseTemplate>) -> (MockServer, Gitea) {
    let server = MockServer::start().await;
    serve(
        &server,
        PRODUCT,
        ok_json(json_fixture("product_pull_11108.json")),
        1,
    )
    .await;
    serve(&server, CURL, ok_json(package), 1).await;
    match diff {
        Some(r) => serve(&server, &format!("{CURL}.diff"), r, 1).await,
        None => serve(&server, &format!("{CURL}.diff"), ok_text(String::new()), 0).await,
    }
    let client = product_client(&server, PRODUCT);
    (server, client)
}

/// What became of each bump, read the way `show_diff` reads them.
async fn diffs(
    client: &Gitea,
    bumps: &[SubmoduleBump],
) -> Result<Vec<Result<(PackagePr, String), Unread>>, GiteaError> {
    let named = client.named_package_prs().await?;
    let mut out = Vec::new();
    for bump in bumps {
        out.push(client.package_diff(bump, &named).await.map_err(|e| *e));
    }
    Ok(out)
}

fn curl_bumps() -> Vec<SubmoduleBump> {
    submodule_bumps(&fixture("product_pull_11108.diff"))
}

#[test]
fn the_product_diff_bumps_its_package_to_the_package_pull_request_head() {
    let bumps = curl_bumps();
    let package = json_fixture("pool_curl_28.json");
    assert_eq!(bumps.len(), 1, "{bumps:?}");
    assert_eq!(bumps[0].path, "curl");
    assert_eq!(
        Some(bumps[0].commit.as_str()),
        package["head"]["sha"].as_str()
    );
}

#[tokio::test]
async fn an_open_package_pull_request_at_the_bumped_commit_is_read() {
    let diff = fixture("pool_curl_28.diff");
    let (_server, client) = curl_update(
        json_fixture("pool_curl_28.json"),
        Some(ok_text(diff.clone())),
    )
    .await;

    let out = diffs(&client, &curl_bumps()).await.unwrap();

    match out.as_slice() {
        [Ok((pr, read))] => {
            assert_eq!(pr.to_string(), "pool/curl!28");
            assert_eq!(read, &diff);
        }
        other => panic!("{other:?}"),
    }
}

/// A merged package pull request is bumped to its merge commit. The capture's
/// head is that same commit, so the head is moved off it here: only the merge
/// commit can match.
#[tokio::test]
async fn a_merged_package_pull_request_matches_on_its_merge_commit() {
    let server = MockServer::start().await;
    let product = "/api/v1/repos/products/SLFO/pulls/7787";
    let package = "/api/v1/repos/pool/389-ds/pulls/8";
    let mut pr = json_fixture("pool_389-ds_8.json");
    pr["head"]["sha"] = Value::from("0".repeat(64));
    serve(
        &server,
        product,
        ok_json(json_fixture("product_pull_7787.json")),
        1,
    )
    .await;
    serve(&server, package, ok_json(pr), 1).await;
    serve(
        &server,
        &format!("{package}.diff"),
        ok_text("d\n".to_owned()),
        1,
    )
    .await;

    let bumps = submodule_bumps(&fixture("product_pull_7787.diff"));
    let out = diffs(&product_client(&server, product), &bumps)
        .await
        .unwrap();

    match out.as_slice() {
        [Ok((pr, diff))] => {
            assert_eq!(pr.to_string(), "pool/389-ds!8");
            assert_eq!(diff, "d\n");
        }
        other => panic!("{other:?}"),
    }
}

/// A package pull request at another commit is not the change under review,
/// and its diff is not read.
#[tokio::test]
async fn a_package_pull_request_at_another_commit_is_not_read() {
    let mut package = json_fixture("pool_curl_28.json");
    let elsewhere = "1".repeat(64);
    package["head"]["sha"] = Value::from(elsewhere.clone());
    let (_server, client) = curl_update(package, None).await;

    let out = diffs(&client, &curl_bumps()).await.unwrap();

    match out.as_slice() {
        [
            Err(Unread::NotBumped {
                pr,
                bumped,
                head,
                merge,
            }),
        ] => {
            assert_eq!(pr.to_string(), "pool/curl!28");
            assert_eq!(bumped, &curl_bumps()[0].commit);
            assert_eq!(head, &elsewhere);
            assert_eq!(merge, &None);
        }
        other => panic!("{other:?}"),
    }
}

/// The 404 body is the one Gitea sent for a missing pull request.
#[tokio::test]
async fn a_missing_package_pull_request_is_named_not_found() {
    let missing = ResponseTemplate::new(404).set_body_json(serde_json::json!({
        "message": "not found",
        "url": "https://src.suse.de/api/swagger"
    }));
    let server = MockServer::start().await;
    serve(
        &server,
        PRODUCT,
        ok_json(json_fixture("product_pull_11108.json")),
        1,
    )
    .await;
    serve(&server, CURL, missing, 1).await;

    let out = diffs(&product_client(&server, PRODUCT), &curl_bumps())
        .await
        .unwrap();

    match out.as_slice() {
        [Err(reason)] => {
            assert!(matches!(reason, Unread::NotFound(pr) if pr.to_string() == "pool/curl!28"));
            assert_eq!(reason.to_string(), "pool/curl!28 was not found");
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_failed_diff_read_is_named_with_its_status() {
    let (_server, client) = curl_update(
        json_fixture("pool_curl_28.json"),
        Some(ResponseTemplate::new(500)),
    )
    .await;

    let out = diffs(&client, &curl_bumps()).await.unwrap();

    match out.as_slice() {
        [Err(Unread::Failed { pr, source })] => {
            assert_eq!(pr.to_string(), "pool/curl!28");
            assert!(
                matches!(source, GiteaError::FailedCall(m) if m.ends_with("/pool/curl/pulls/28.diff returned status 500")),
                "{source:?}"
            );
        }
        other => panic!("{other:?}"),
    }
}

/// A body without a `PR:` line for the package: nothing of the package is
/// asked for.
#[tokio::test]
async fn a_package_the_body_does_not_name_is_not_looked_up() {
    let server = MockServer::start().await;
    let mut product = json_fixture("product_pull_11108.json");
    product["body"] = Value::from("PR: pool/wget!3");
    serve(&server, PRODUCT, ok_json(product), 1).await;
    serve(&server, CURL, ok_text(String::new()), 0).await;
    serve(
        &server,
        "/api/v1/repos/pool/wget/pulls/3",
        ok_text(String::new()),
        0,
    )
    .await;

    let out = diffs(&product_client(&server, PRODUCT), &curl_bumps())
        .await
        .unwrap();

    match out.as_slice() {
        [Err(Unread::NoReference)] => {}
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn an_unreadable_product_pull_request_is_an_error() {
    let server = MockServer::start().await;
    serve(&server, PRODUCT, ResponseTemplate::new(503), 1).await;

    let err = diffs(&product_client(&server, PRODUCT), &curl_bumps())
        .await
        .unwrap_err();

    assert!(matches!(err, GiteaError::FailedCall(_)), "{err:?}");
}

/// A product pull request that adds a package: the new submodule is a bump
/// like any other, and the `.gitmodules` entry naming it is not one.
#[tokio::test]
async fn an_added_package_is_followed_like_a_bump() {
    let product = "/api/v1/repos/products/SLFO/pulls/11120";
    let package = "/api/v1/repos/pool/nvidia-open-driver-G06-signed/pulls/15";
    let bumps = submodule_bumps(&fixture("product_pull_11120.diff"));
    let pr = json_fixture("pool_nvidia-open-driver-G06-signed_15.json");
    assert_eq!(
        bumps
            .iter()
            .map(|b| (b.path.as_str(), Some(b.commit.as_str())))
            .collect::<Vec<_>>(),
        [("nvidia-open-driver-G06-signed", pr["head"]["sha"].as_str())]
    );
    let server = MockServer::start().await;
    serve(
        &server,
        product,
        ok_json(json_fixture("product_pull_11120.json")),
        1,
    )
    .await;
    serve(&server, package, ok_json(pr), 1).await;
    serve(
        &server,
        &format!("{package}.diff"),
        ok_text("d\n".to_owned()),
        1,
    )
    .await;

    let out = diffs(&product_client(&server, product), &bumps)
        .await
        .unwrap();

    match out.as_slice() {
        [Ok((pr, diff))] => {
            assert_eq!(pr.to_string(), "pool/nvidia-open-driver-G06-signed!15");
            assert_eq!(diff, "d\n");
        }
        other => panic!("{other:?}"),
    }
}

/// A package pull request outside `pool/` is named, never fetched.
#[tokio::test]
async fn a_package_pull_request_outside_pool_is_not_followed() {
    let server = MockServer::start().await;
    let mut product = json_fixture("product_pull_11108.json");
    product["body"] = Value::from("PR: someone/curl!28");
    serve(&server, PRODUCT, ok_json(product), 1).await;
    serve(
        &server,
        "/api/v1/repos/someone/curl/pulls/28",
        ok_json(json_fixture("pool_curl_28.json")),
        0,
    )
    .await;

    let out = diffs(&product_client(&server, PRODUCT), &curl_bumps())
        .await
        .unwrap();

    match out.as_slice() {
        [Err(why @ Unread::NotPool(pr))] => {
            assert_eq!(pr.to_string(), "someone/curl!28");
            assert_eq!(
                why.to_string(),
                "the product pull request names someone/curl!28, outside pool/, which is not followed"
            );
        }
        other => panic!("{other:?}"),
    }
}
