//! The HTTP client ROVAPI uses to fetch upstream data.

use std::time::Duration;

use reqwest::{Client, ClientBuilder};

/// Identifies ROVAPI to upstream servers, with a link so their operators can
/// find out who is calling and why.
pub const USER_AGENT: &str = concat!(
    "rovapi/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/darkwater/rovapi)"
);

/// A client builder with ROVAPI's user agent and a connect timeout, for
/// callers that need different read or total timeouts than [`http_client`].
pub fn http_client_builder() -> ClientBuilder {
    Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .user_agent(USER_AGENT)
}

/// A client for large downloads over possibly slow links.
///
/// There is no total timeout: a slow transfer is fine as long as bytes keep
/// arriving, so only a stall of a minute aborts it. Callers bound the
/// overall transfer by size.
pub fn http_client() -> reqwest::Result<Client> {
    http_client_builder()
        .read_timeout(Duration::from_secs(60))
        .build()
}
