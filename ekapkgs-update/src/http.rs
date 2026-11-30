//! The shared HTTP client for API requests (GitHub, GitLab, SourceHut, PyPI,
//! directory listings, OSV.dev, Repology).
//!
//! `reqwest::Client::new()` has no timeout, so one stalled connection would
//! hang an update, a checker task or the GitHub App's token mint (which runs
//! under a lock every GitHub request waits on) forever.

use std::sync::OnceLock;
use std::time::Duration;

use reqwest::Client;

/// Time allowed to establish a connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Time allowed for a whole request, including reading the body.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(90);

/// The shared client (cheap to clone; clones share the connection pool).
pub fn client() -> Client {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            Client::builder()
                .connect_timeout(CONNECT_TIMEOUT)
                .timeout(REQUEST_TIMEOUT)
                .build()
                .unwrap_or_else(|e| {
                    tracing::warn!("Failed to build the HTTP client with timeouts: {}", e);
                    Client::new()
                })
        })
        .clone()
}
