//! Following a product pull request to its package pull requests, served
//! from the reduced captures in `mtui_types::fixtures::gitea`.

use mtui_datasources::{
    Gitea, GiteaError, HttpClient, MAX_API_BODY, MAX_CANDIDATES, MAX_UNTRIED, PackagePr,
    SubmoduleBump, Unread, VerifyPolicy, submodule_bumps,
};
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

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
    diffs_within(client, bumps, MAX_API_BODY, &CancellationToken::new()).await
}

async fn diffs_within(
    client: &Gitea,
    bumps: &[SubmoduleBump],
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Vec<Result<(PackagePr, String), Unread>>, GiteaError> {
    let body = client.product_body().await?;
    let mut out = Vec::new();
    for bump in bumps {
        out.push(
            client
                .package_diff(bump, &body, limit, cancel)
                .await
                .map_err(|e| *e),
        );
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

/// Two `PR:` lines for one package: the one at the bumped commit is read,
/// though the other comes first.
#[tokio::test]
async fn the_named_pull_request_at_the_bumped_commit_is_read_of_two() {
    let server = MockServer::start().await;
    let mut product = json_fixture("product_pull_11108.json");
    product["body"] = Value::from("PR: pool/curl!27\nPR: pool/curl!28");
    let mut superseded = json_fixture("pool_curl_28.json");
    superseded["number"] = Value::from(27);
    superseded["head"]["sha"] = Value::from("1".repeat(64));
    serve(&server, PRODUCT, ok_json(product), 1).await;
    serve(
        &server,
        "/api/v1/repos/pool/curl/pulls/27",
        ok_json(superseded),
        1,
    )
    .await;
    serve(
        &server,
        "/api/v1/repos/pool/curl/pulls/27.diff",
        ok_text(String::new()),
        0,
    )
    .await;
    serve(&server, CURL, ok_json(json_fixture("pool_curl_28.json")), 1).await;
    serve(
        &server,
        &format!("{CURL}.diff"),
        ok_text("d\n".to_owned()),
        1,
    )
    .await;

    let out = diffs(&product_client(&server, PRODUCT), &curl_bumps())
        .await
        .unwrap();

    match out.as_slice() {
        [Ok((pr, diff))] => {
            assert_eq!(pr.to_string(), "pool/curl!28");
            assert_eq!(diff, "d\n");
        }
        other => panic!("{other:?}"),
    }
}

/// In the captures each package pull request's `merge_base` is the commit
/// the product diff moves the submodule from.
#[test]
fn the_package_pull_request_starts_where_the_product_diff_moves_from() {
    for (product, package) in [
        ("product_pull_11108.diff", "pool_curl_28.json"),
        ("product_pull_7787.diff", "pool_389-ds_8.json"),
    ] {
        let bumps = submodule_bumps(&fixture(product));
        assert_eq!(
            bumps[0].old.as_deref(),
            json_fixture(package)["merge_base"].as_str(),
            "{product}"
        );
    }
}

/// A package pull request at the bumped commit but based elsewhere: its diff
/// would not be the whole move, so it is not read.
#[tokio::test]
async fn a_package_pull_request_based_elsewhere_is_not_read() {
    for base in [Some("2".repeat(64)), None] {
        let mut package = json_fixture("pool_curl_28.json");
        match &base {
            Some(b) => package["merge_base"] = Value::from(b.clone()),
            None => {
                package.as_object_mut().unwrap().remove("merge_base");
            }
        }
        let (_server, client) = curl_update(package, None).await;

        let out = diffs(&client, &curl_bumps()).await.unwrap();

        let old = curl_bumps()[0].old.clone().unwrap();
        let starts = base
            .clone()
            .unwrap_or_else(|| "an unknown commit (no merge_base)".to_owned());
        match out.as_slice() {
            [
                Err(
                    why @ Unread::NotBased {
                        pr,
                        old: o,
                        base: b,
                    },
                ),
            ] => {
                assert_eq!(
                    (pr.to_string(), o, b),
                    ("pool/curl!28".to_owned(), &old, &base)
                );
                assert_eq!(
                    why.to_string(),
                    format!(
                        "pool/curl!28 does not start where the product diff moves from: \
                         the product diff moves from {old}, pool/curl!28 starts at {starts}"
                    )
                );
            }
            other => panic!("{other:?}"),
        }
    }
}

/// Two named pull requests of one package, neither at the bumped commit:
/// both are named.
#[tokio::test]
async fn two_named_pull_requests_neither_bumped_are_both_named() {
    let server = MockServer::start().await;
    let mut product = json_fixture("product_pull_11108.json");
    product["body"] = Value::from("PR: pool/curl!27\nPR: pool/curl!28");
    let mut other = json_fixture("pool_curl_28.json");
    other["head"]["sha"] = Value::from("1".repeat(64));
    serve(&server, PRODUCT, ok_json(product), 1).await;
    serve(
        &server,
        "/api/v1/repos/pool/curl/pulls/27",
        ResponseTemplate::new(404),
        1,
    )
    .await;
    serve(&server, CURL, ok_json(other), 1).await;

    let out = diffs(&product_client(&server, PRODUCT), &curl_bumps())
        .await
        .unwrap();

    match out.as_slice() {
        [
            Err(
                why @ Unread::NoneBumped {
                    misses,
                    untried,
                    more,
                },
            ),
        ] => {
            assert_eq!(untried, &[]);
            assert_eq!(*more, 0);
            assert!(
                matches!(
                    misses.as_slice(),
                    [Unread::NotFound(_), Unread::NotBumped { .. }]
                ),
                "{misses:?}"
            );
            assert!(
                why.to_string().starts_with(
                    "pool/curl!27 was not found; pool/curl!28 is not the change bumped: "
                ),
                "{why}"
            );
        }
        other => panic!("{other:?}"),
    }
}

/// `PR: pool/curl!<n>` for each of `numbers`, one line each.
fn curl_lines(numbers: &[u64]) -> String {
    numbers
        .iter()
        .map(|n| format!("PR: pool/curl!{n}\n"))
        .collect()
}

/// pool/curl PR `n`, at a commit the product diff does not move to.
fn curl_elsewhere(n: u64) -> Value {
    let mut pr = json_fixture("pool_curl_28.json");
    pr["number"] = Value::from(n);
    pr["head"]["sha"] = Value::from("1".repeat(64));
    pr
}

/// A repeated `PR:` line is asked for once, and past the first
/// [`MAX_CANDIDATES`] pull requests of one package none is asked for; each
/// left is named.
#[tokio::test]
async fn a_package_asks_for_at_most_four_distinct_pull_requests() {
    assert_eq!(MAX_CANDIDATES, 4);
    let server = MockServer::start().await;
    let mut product = json_fixture("product_pull_11108.json");
    product["body"] = Value::from(curl_lines(&[1, 1, 2, 1, 3, 4, 5, 6, 5]));
    serve(&server, PRODUCT, ok_json(product), 1).await;
    for n in 1..=6 {
        let asked = u64::from(n <= 4);
        let at = format!("/api/v1/repos/pool/curl/pulls/{n}");
        serve(&server, &at, ok_json(curl_elsewhere(n)), asked).await;
    }

    let out = diffs(&product_client(&server, PRODUCT), &curl_bumps())
        .await
        .unwrap();

    match out.as_slice() {
        [
            Err(
                why @ Unread::NoneBumped {
                    misses,
                    untried,
                    more,
                },
            ),
        ] => {
            assert_eq!(misses.len(), 4, "{misses:?}");
            let untried: Vec<String> = untried.iter().map(ToString::to_string).collect();
            assert_eq!(untried, ["pool/curl!5", "pool/curl!6"]);
            assert_eq!(*more, 0);
            assert!(
                why.to_string()
                    .ends_with("; not asked for, past the first 4: pool/curl!5, pool/curl!6"),
                "{why}"
            );
        }
        other => panic!("{other:?}"),
    }
}

/// A body naming thousands of pull requests: past [`MAX_CANDIDATES`] at
/// most [`MAX_UNTRIED`] are named, the rest counted.
#[tokio::test]
async fn past_the_named_bound_pull_requests_are_counted() {
    assert_eq!(MAX_UNTRIED, 10);
    let server = MockServer::start().await;
    let mut product = json_fixture("product_pull_11108.json");
    let numbers: Vec<u64> = (1..=3000).collect();
    let others: String = numbers
        .iter()
        .map(|n| format!("PR: pool/c!{n}\n"))
        .collect();
    product["body"] = Value::from(others + &curl_lines(&numbers));
    serve(&server, PRODUCT, ok_json(product), 1).await;
    for n in 1..=4 {
        let at = format!("/api/v1/repos/pool/curl/pulls/{n}");
        serve(&server, &at, ok_json(curl_elsewhere(n)), 1).await;
    }

    let out = diffs(&product_client(&server, PRODUCT), &curl_bumps())
        .await
        .unwrap();

    match out.as_slice() {
        [
            Err(
                why @ Unread::NoneBumped {
                    misses,
                    untried,
                    more,
                },
            ),
        ] => {
            assert_eq!(misses.len(), 4, "{misses:?}");
            let untried: Vec<u64> = untried.iter().map(|p| p.number).collect();
            assert_eq!(untried, (5..=14).collect::<Vec<_>>());
            assert_eq!(*more, 3000 - 14);
            assert!(
                why.to_string()
                    .ends_with(", pool/curl!13, pool/curl!14 and 2986 more"),
                "{why}"
            );
        }
        other => panic!("{other:?}"),
    }
}

/// Answers like `response` and cancels `cancel`.
struct Cancels {
    response: ResponseTemplate,
    cancel: CancellationToken,
}

impl Respond for Cancels {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        self.cancel.cancel();
        self.response.clone()
    }
}

/// A cancel while one named pull request is read: the next is not asked for.
#[tokio::test]
async fn a_cancel_stops_before_the_next_named_pull_request() {
    let server = MockServer::start().await;
    let cancel = CancellationToken::new();
    let mut product = json_fixture("product_pull_11108.json");
    product["body"] = Value::from(curl_lines(&[1, 2, 3, 4, 5]));
    serve(&server, PRODUCT, ok_json(product), 1).await;
    Mock::given(method("GET"))
        .and(path("/api/v1/repos/pool/curl/pulls/1"))
        .respond_with(Cancels {
            response: ok_json(curl_elsewhere(1)),
            cancel: cancel.clone(),
        })
        .expect(1)
        .mount(&server)
        .await;
    for n in 2..=5 {
        let at = format!("/api/v1/repos/pool/curl/pulls/{n}");
        serve(&server, &at, ok_json(curl_elsewhere(n)), 0).await;
    }

    let out = diffs_within(
        &product_client(&server, PRODUCT),
        &curl_bumps(),
        MAX_API_BODY,
        &cancel,
    )
    .await
    .unwrap();

    assert!(
        matches!(out.as_slice(), [Err(Unread::Cancelled)]),
        "{out:?}"
    );
}

/// A pull request at the bumped commit but based elsewhere does not hide a
/// later one that is the whole move.
#[tokio::test]
async fn a_pull_request_based_elsewhere_does_not_hide_a_later_one() {
    let server = MockServer::start().await;
    let mut product = json_fixture("product_pull_11108.json");
    product["body"] = Value::from(curl_lines(&[27, 28]));
    let mut based_elsewhere = json_fixture("pool_curl_28.json");
    based_elsewhere["number"] = Value::from(27);
    based_elsewhere["merge_base"] = Value::from("2".repeat(64));
    serve(&server, PRODUCT, ok_json(product), 1).await;
    let pr27 = "/api/v1/repos/pool/curl/pulls/27";
    serve(&server, pr27, ok_json(based_elsewhere), 1).await;
    serve(&server, &format!("{pr27}.diff"), ok_text(String::new()), 0).await;
    serve(&server, CURL, ok_json(json_fixture("pool_curl_28.json")), 1).await;
    let diff = format!("{CURL}.diff");
    serve(&server, &diff, ok_text("d\n".to_owned()), 1).await;

    let out = diffs(&product_client(&server, PRODUCT), &curl_bumps())
        .await
        .unwrap();

    match out.as_slice() {
        [Ok((pr, diff))] => assert_eq!(
            (pr.to_string(), diff.as_str()),
            ("pool/curl!28".to_owned(), "d\n")
        ),
        other => panic!("{other:?}"),
    }
}

/// A diff over the bytes the caller has left is refused, named with that
/// limit; one that fits is read.
#[tokio::test]
async fn a_diff_over_the_limit_is_not_read() {
    for (body, limit, fits) in [
        (b"0123456789".to_vec(), 10, true),
        (b"0123456789a".to_vec(), 10, false),
        // Each invalid byte is read back as a three-byte U+FFFD.
        (vec![0xff; 4], 10, false),
    ] {
        let (_server, client) = curl_update(
            json_fixture("pool_curl_28.json"),
            Some(ResponseTemplate::new(200).set_body_raw(body.clone(), "text/plain")),
        )
        .await;

        let out = diffs_within(&client, &curl_bumps(), limit, &CancellationToken::new())
            .await
            .unwrap();

        match (out.as_slice(), fits) {
            ([Ok((_, diff))], true) => assert_eq!(diff.as_bytes(), body.as_slice()),
            ([Err(why @ Unread::TooLarge { pr, limit: l })], false) => {
                assert_eq!((pr.to_string(), *l), ("pool/curl!28".to_owned(), limit));
                assert_eq!(
                    why.to_string(),
                    "pool/curl!28's diff is larger than the 10 bytes left to read"
                );
            }
            other => panic!("{body:?}: {other:?}"),
        }
    }
}

/// Serves the curl update over raw TCP, the `.diff` as a 5000-byte chunk
/// that never ends, so only a read capped at the limit asked for returns.
fn stalling_curl_server() -> String {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request = String::new();
                reader.read_line(&mut request).unwrap();
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap() > 2 {
                    line.clear();
                }
                let at = request.split(' ').nth(1).unwrap_or_default();
                let json = |body: String| {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                };
                if at == PRODUCT {
                    let _ = stream.write_all(json(fixture("product_pull_11108.json")).as_bytes());
                } else if at == CURL {
                    let _ = stream.write_all(json(fixture("pool_curl_28.json")).as_bytes());
                } else if at == format!("{CURL}.diff") {
                    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\
                                Transfer-Encoding: chunked\r\n\r\n";
                    let chunk = format!("{:x}\r\n{}\r\n", 5000, "d".repeat(5000));
                    let _ = stream.write_all(format!("{head}{chunk}").as_bytes());
                    let _ = stream.flush();
                    // Hold the response open until the client hangs up.
                    let _ = reader.read(&mut [0; 1]);
                }
            });
        }
    });
    format!("http://{addr}")
}

/// The `.diff` read is capped at the bytes left, not at the API cap: a
/// response that streams past them and stalls is refused at once.
#[tokio::test]
async fn a_streamed_diff_over_the_bytes_left_is_refused_without_waiting() {
    let base = stalling_curl_server();
    let http = HttpClient::new(VerifyPolicy::Default(true)).expect("client builds");
    let client = Gitea::with_client(
        http,
        "tok".to_owned(),
        "tester".to_owned(),
        &format!("{base}{PRODUCT}"),
        &base,
        None,
    )
    .expect("gitea client builds");

    let out = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        diffs_within(&client, &curl_bumps(), 1000, &CancellationToken::new()),
    )
    .await
    .expect("the read stops at the limit instead of waiting for the stalled body")
    .unwrap();

    match out.as_slice() {
        [Err(Unread::TooLarge { pr, limit })] => {
            assert_eq!((pr.to_string(), *limit), ("pool/curl!28".to_owned(), 1000));
        }
        other => panic!("{other:?}"),
    }
}
