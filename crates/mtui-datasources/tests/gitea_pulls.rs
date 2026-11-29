//! The open pull request listing, served from the reduced captures in
//! `fixtures/gitea` (see its `PROVENANCE.md`).

use std::path::Path;

use mtui_datasources::gitea::{OpenPull, PULLS_PER_PAGE, open_pulls_page};
use mtui_datasources::{GiteaError, HttpClient, VerifyPolicy};
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const PULLS: &str = "/api/v1/repos/products/SLFO/pulls";

fn fixture(name: &str) -> String {
    std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/gitea")
            .join(name),
    )
    .expect("fixture is readable")
}

fn http() -> HttpClient {
    HttpClient::new(VerifyPolicy::Default(true)).expect("client builds")
}

/// The captured `Link` header for `page` of `last` pages, on `base`.
fn link(base: &str, page: u32, last: u32) -> String {
    let at = |p: u32| format!("<{base}{PULLS}?limit=50&page={p}&sort=oldest&state=open>");
    if page < last {
        format!("{}; rel=\"next\",{}; rel=\"last\"", at(page + 1), at(last))
    } else {
        format!("{}; rel=\"first\",{}; rel=\"prev\"", at(1), at(last - 1))
    }
}

async fn mount_page(server: &MockServer, page: u32, body: String, headers: &[(&str, String)]) {
    let mut response = ResponseTemplate::new(200).set_body_string(body);
    for (k, v) in headers {
        response = response.insert_header(*k, v.as_str());
    }
    Mock::given(method("GET"))
        .and(path(PULLS))
        .and(query_param("state", "open"))
        .and(query_param("sort", "oldest"))
        .and(query_param("limit", PULLS_PER_PAGE.to_string()))
        .and(query_param("page", page.to_string()))
        .and(header("Authorization", "token tok"))
        .respond_with(response)
        .mount(server)
        .await;
}

#[tokio::test]
async fn the_first_page_names_a_next_page_and_the_total() {
    let server = MockServer::start().await;
    let base = server.uri();
    mount_page(
        &server,
        1,
        fixture("open_pulls_page1.json"),
        &[
            ("Link", link(&base, 1, 4)),
            ("X-Total-Count", "151".to_owned()),
        ],
    )
    .await;
    let page = open_pulls_page(http(), "tok", &base, "products/SLFO", 1)
        .await
        .unwrap();
    assert_eq!(page.next, Some(true));
    assert_eq!(page.total, Some(151));
    assert!(page.unreadable.is_empty(), "{:?}", page.unreadable);
    assert_eq!(
        page.pulls[0],
        OpenPull {
            number: 412,
            draft: Some(false),
            requested: vec![
                "qam-openqa-review".to_owned(),
                "qam-sle-review".to_owned(),
                "reviewer-a".to_owned()
            ],
        }
    );
    assert_eq!(page.pulls[1].draft, Some(true));
    assert_eq!(page.pulls.len(), 3);
}

#[tokio::test]
async fn the_last_page_and_the_one_past_it_name_no_next_page() {
    let server = MockServer::start().await;
    let base = server.uri();
    let headers = [
        ("Link", link(&base, 4, 4)),
        ("X-Total-Count", "151".to_owned()),
    ];
    mount_page(&server, 4, fixture("open_pulls_last.json"), &headers).await;
    mount_page(&server, 5, fixture("open_pulls_past_end.json"), &headers).await;
    let last = open_pulls_page(http(), "tok", &base, "products/SLFO", 4)
        .await
        .unwrap();
    assert_eq!(last.next, Some(false));
    assert_eq!(last.pulls.len(), 1);
    let past = open_pulls_page(http(), "tok", &base, "products/SLFO", 5)
        .await
        .unwrap();
    assert_eq!(past.next, Some(false));
    assert!(past.pulls.is_empty());
}

/// Without a `Link` header it is unknown whether more pages follow; an entry
/// without a number or without `requested_reviewers` is named, not guessed.
#[tokio::test]
async fn missing_headers_and_fields_are_unknown_not_defaults() {
    let server = MockServer::start().await;
    let body = r#"[{"state": "open", "draft": false, "requested_reviewers": []},
                   {"number": 5, "state": "open", "draft": false},
                   {"number": 6, "state": "open", "requested_reviewers": [{"login": "qam-sle-review"}]},
                   {"number": 8, "state": "closed", "draft": false, "requested_reviewers": []},
                   {"number": 9, "state": "open", "draft": false, "requested_reviewers": [{"id": 1}]}]"#;
    mount_page(&server, 1, body.to_owned(), &[]).await;
    let page = open_pulls_page(http(), "tok", &server.uri(), "products/SLFO", 1)
        .await
        .unwrap();
    assert_eq!(page.next, None);
    assert_eq!(page.total, None);
    assert_eq!(
        page.unreadable,
        [
            "entry 0 has no number",
            "pull request 5 names no requested_reviewers",
            "pull request 9 requests a reviewer without a login"
        ]
    );
    assert_eq!(page.pulls.len(), 1);
    assert_eq!(page.pulls[0].number, 6);
    assert_eq!(page.pulls[0].draft, None);
}

#[tokio::test]
async fn a_failed_page_and_a_non_list_are_errors() {
    let server = MockServer::start().await;
    mount_page(&server, 1, "{}".to_owned(), &[]).await;
    Mock::given(method("GET"))
        .and(path(PULLS))
        .and(query_param("page", "2"))
        .respond_with(ResponseTemplate::new(502))
        .mount(&server)
        .await;
    for page in [1, 2] {
        let err = open_pulls_page(http(), "tok", &server.uri(), "products/SLFO", page)
            .await
            .unwrap_err();
        assert!(matches!(err, GiteaError::FailedCall(_)), "{page}: {err:?}");
    }
}

/// The token never leaves for an origin that is not usable: a configured URL
/// with userinfo is refused before the server it names sees anything, and an
/// empty token sends nothing to a trusted one.
#[tokio::test]
async fn the_token_goes_only_to_a_usable_origin() {
    let server = MockServer::start().await;
    let with_userinfo = server.uri().replacen("http://", "http://bot:pw@", 1);
    let err = open_pulls_page(http(), "tok", &with_userinfo, "products/SLFO", 1)
        .await
        .unwrap_err();
    assert!(matches!(err, GiteaError::UntrustedOrigin(_)), "{err:?}");
    assert!(server.received_requests().await.unwrap().is_empty());
    let err = open_pulls_page(http(), "", &server.uri(), "products/SLFO", 1)
        .await
        .unwrap_err();
    assert!(matches!(err, GiteaError::MissingToken), "{err:?}");
    assert!(server.received_requests().await.unwrap().is_empty());
}
