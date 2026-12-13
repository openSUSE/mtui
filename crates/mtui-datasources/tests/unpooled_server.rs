//! Shared WireMock helpers for integration tests.

use wiremock::MockServer;

/// Start a WireMock server that is not taken from the shared server pool.
pub async fn unpooled_server() -> MockServer {
    // Pooled servers can reuse ports while timed-out or cancelled requests are
    // still in flight, letting those requests reach another test's server.
    MockServer::builder().start().await
}
