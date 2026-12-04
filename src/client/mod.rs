//! Custom crates.io API client
//!
//! Async client for the crates.io REST API, built on reqwest with built-in
//! rate limiting. Supports both anonymous and authenticated access.

pub mod docsrs;
pub mod error;
pub mod osv;
pub mod query;
pub mod throttle;
pub mod types;
pub mod validate;
pub(crate) mod wire;

mod categories;
pub mod changelog;
mod crates;
mod keywords;
mod metadata;
mod owners;
mod publish;
mod teams;
mod tokens;
mod trusted;
mod users;
mod versions;

#[cfg(test)]
mod tests;

use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;

pub use error::Error;
pub use query::{CratesQuery, CratesQueryBuilder, Sort};
pub use throttle::Throttle;
pub use types::*;
pub use validate::InvalidInput;

/// Maximum size in bytes for a text resource read (e.g. README), to bound
/// memory use from an oversized or malicious response.
const MAX_TEXT_RESPONSE_BYTES: u64 = 5 * 1024 * 1024;

/// Maximum size in bytes for a JSON response body.
///
/// crates.io is a trusted upstream and its large responses are legitimate,
/// so this bounds memory rather than filtering anything. The limit is set
/// from the largest real responses, measured 2026-12-03: `syn`'s version
/// list is 590 KB, `windows-sys` 519 KB, `tokio` 453 KB, `serde` 437 KB,
/// and `serde`'s reverse dependencies at `per_page=100` are 198 KB. 32 MiB
/// is more than fifty times the largest of those, so no genuine response
/// comes near it.
const MAX_JSON_RESPONSE_BYTES: u64 = 32 * 1024 * 1024;

/// Largest real crates.io JSON response measured, 2026-12-03: `syn`'s
/// version list.
const LARGEST_OBSERVED_JSON_BYTES: u64 = 590 * 1024;

/// The cap must stay far above real traffic rather than near it. A change
/// that tightens it toward what crates.io actually serves stops the build
/// instead of starting to reject genuine responses in production.
const _: () = assert!(MAX_JSON_RESPONSE_BYTES > LARGEST_OBSERVED_JSON_BYTES * 50);

/// Largest page size crates.io serves. A larger `per_page` is clamped to it
/// rather than sent, since crates.io rejects it.
pub const MAX_PER_PAGE: u64 = 100;

/// Append `page` and `per_page` query parameters, with `page` at least 1 and
/// `per_page` clamped to `1..=MAX_PER_PAGE`, so an out-of-range value is not
/// sent upstream only to be rejected there.
pub(crate) fn push_paging(
    params: &mut Vec<(String, String)>,
    page: Option<u64>,
    per_page: Option<u64>,
) {
    if let Some(page) = page {
        params.push(("page".into(), page.max(1).to_string()));
    }
    if let Some(per_page) = per_page {
        params.push((
            "per_page".into(),
            per_page.clamp(1, MAX_PER_PAGE).to_string(),
        ));
    }
}

/// Maximum size in bytes of an upstream error body kept for an error message.
/// An error page can be arbitrarily large, and its text ends up in the tool
/// result the caller sees.
pub(crate) const MAX_ERROR_BODY_BYTES: usize = 4 * 1024;

/// Read at most `limit` bytes of a response body.
///
/// Returns the bytes read and whether the body had more, without buffering
/// the rest of it.
pub(crate) async fn read_prefix(
    mut resp: reqwest::Response,
    limit: usize,
) -> Result<(Vec<u8>, bool), reqwest::Error> {
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        let room = limit - buf.len();
        if chunk.len() > room {
            buf.extend_from_slice(&chunk[..room]);
            return Ok((buf, true));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok((buf, false))
}

/// Read a whole response body, refusing one larger than `limit`.
///
/// Checks the declared length first, then caps the actual read, because
/// `Content-Length` may be absent or understated.
pub(crate) async fn read_bounded(
    mut resp: reqwest::Response,
    path: &str,
    limit: u64,
) -> Result<Vec<u8>, Error> {
    let too_large = |size| Error::ResponseTooLarge {
        path: path.to_string(),
        size,
        limit,
    };

    if let Some(len) = resp.content_length()
        && len > limit
    {
        return Err(too_large(len));
    }

    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        let total = buf.len() as u64 + chunk.len() as u64;
        if total > limit {
            return Err(too_large(total));
        }
        buf.extend_from_slice(&chunk);
    }

    Ok(buf)
}

/// The text of an upstream error body, capped at [`MAX_ERROR_BODY_BYTES`].
pub(crate) async fn error_body_text(resp: reqwest::Response) -> String {
    match read_prefix(resp, MAX_ERROR_BODY_BYTES).await {
        Ok((bytes, truncated)) => {
            let mut text = String::from_utf8_lossy(&bytes).into_owned();
            if truncated {
                text.push_str("… (truncated)");
            }
            text
        }
        Err(_) => String::new(),
    }
}

// ── Auth ────────────────────────────────────────────────────────────────────

/// Authentication credentials for the crates.io API.
struct Auth {
    token: String,
}

impl std::fmt::Debug for Auth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Auth")
            .field("token", &"[REDACTED]")
            .finish()
    }
}

// ── Client ──────────────────────────────────────────────────────────────────

/// Async client for the crates.io REST API.
///
/// Includes built-in rate limiting to respect the crates.io crawling policy.
/// Supports optional authentication via API token for write operations.
/// Retries transient failures (429, 5xx) with exponential backoff.
pub struct CratesIoClient {
    http: reqwest::Client,
    base_url: String,
    /// Base URL for fetching raw GitHub content (default: `https://raw.githubusercontent.com`).
    pub(crate) github_raw_base_url: String,
    throttle: Throttle,
    /// Paces raw GitHub requests made by `fetch_changelog`.
    pub(crate) github_throttle: Throttle,
    /// Where each crate's changelog was last found, or that it had none, so
    /// a repeat lookup does not re-probe every candidate filename (#207).
    pub(crate) changelog_probes: changelog::ChangelogProbes,
    /// How long a [`changelog_probes`](Self::changelog_probes) entry is kept.
    pub(crate) changelog_probe_ttl: Duration,
    auth: Option<Auth>,
    max_retries: u32,
    initial_backoff: Duration,
}

impl CratesIoClient {
    /// Create a new client with the given user agent, rate limit, and outbound timeout.
    pub fn new(user_agent: &str, rate_limit: Duration, timeout: Duration) -> Result<Self, Error> {
        Self::with_base_url(user_agent, rate_limit, timeout, "https://crates.io/api/v1")
    }

    /// Create a new client with a custom base URL (for testing).
    pub fn with_base_url(
        user_agent: &str,
        rate_limit: Duration,
        timeout: Duration,
        base_url: &str,
    ) -> Result<Self, Error> {
        let http = reqwest::Client::builder()
            .user_agent(user_agent)
            .timeout(timeout)
            .build()?;
        Ok(Self {
            http,
            base_url: base_url.trim_end_matches('/').to_string(),
            github_raw_base_url: "https://raw.githubusercontent.com".to_string(),
            throttle: Throttle::new(rate_limit),
            github_throttle: Throttle::new(throttle::DEFAULT_GITHUB_RAW_INTERVAL),
            changelog_probes: changelog::ChangelogProbes::default(),
            changelog_probe_ttl: changelog::DEFAULT_PROBE_TTL,
            auth: None,
            max_retries: 3,
            initial_backoff: Duration::from_millis(500),
        })
    }

    /// Set the maximum number of retries for transient failures.
    ///
    /// Returns `self` for builder-style chaining.
    pub fn with_max_retries(mut self, max_retries: u32) -> Self {
        self.max_retries = max_retries;
        self
    }

    /// Set the initial backoff duration for exponential retry backoff.
    ///
    /// Returns `self` for builder-style chaining.
    pub fn with_initial_backoff(mut self, backoff: Duration) -> Self {
        self.initial_backoff = backoff;
        self
    }

    /// Override the base URL used for raw GitHub content (for testing).
    pub fn with_github_raw_url(mut self, url: &str) -> Self {
        self.github_raw_base_url = url.trim_end_matches('/').to_string();
        self
    }

    /// Set how long a resolved changelog location is remembered (default
    /// [`DEFAULT_PROBE_TTL`](changelog::DEFAULT_PROBE_TTL)). Zero remembers
    /// nothing.
    ///
    /// Returns `self` for builder-style chaining.
    pub fn with_changelog_probe_ttl(mut self, ttl: Duration) -> Self {
        self.changelog_probe_ttl = ttl;
        self
    }

    /// Set the minimum interval between raw GitHub requests made while
    /// looking for a changelog (default
    /// [`DEFAULT_GITHUB_RAW_INTERVAL`](throttle::DEFAULT_GITHUB_RAW_INTERVAL)).
    ///
    /// Returns `self` for builder-style chaining.
    pub fn with_github_min_interval(mut self, interval: Duration) -> Self {
        self.github_throttle = Throttle::new(interval);
        self
    }

    /// Enable authentication with an API token.
    ///
    /// Returns `self` for builder-style chaining.
    pub fn with_auth(mut self, token: impl Into<String>) -> Self {
        self.auth = Some(Auth {
            token: token.into(),
        });
        self
    }

    /// Returns the auth token or `Error::AuthRequired`.
    pub(crate) fn require_auth(&self) -> Result<&str, Error> {
        self.auth
            .as_ref()
            .map(|a| a.token.as_str())
            .ok_or(Error::AuthRequired)
    }

    // ── Unauthenticated HTTP helpers ────────────────────────────────────

    /// Enforce rate limiting between requests.
    pub(crate) async fn throttle(&self) {
        self.throttle.wait().await;
    }

    /// Compute the capped exponential backoff for a given attempt number.
    ///
    /// Uses saturating arithmetic to avoid overflow for large attempt values, and
    /// clamps the result to 30 seconds so a misconfigured max_retries cannot
    /// produce multi-hour sleeps.
    fn backoff_for(&self, attempt: u32) -> Duration {
        let raw_multiplier = 2u32.saturating_pow(attempt);
        self.initial_backoff
            .saturating_mul(raw_multiplier)
            .min(Duration::from_secs(30))
    }

    /// Execute an HTTP request with exponential backoff retry on 429 and 5xx responses.
    ///
    /// `make_request` is called once per attempt. Retries are only performed for
    /// transient failures (429 Too Many Requests, 5xx Server Error). Client errors
    /// (4xx other than 429) are returned immediately without retrying.
    async fn send_with_retry<F, Fut>(
        &self,
        path: &str,
        make_request: F,
    ) -> Result<reqwest::Response, Error>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = Result<reqwest::Response, reqwest::Error>>,
    {
        let mut attempt = 0u32;
        loop {
            self.throttle().await;
            let resp = make_request().await?;
            let status = resp.status();

            let retryable =
                status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error();

            if retryable && attempt < self.max_retries {
                let backoff = self.backoff_for(attempt);
                tracing::warn!(
                    attempt = attempt + 1,
                    max_retries = self.max_retries,
                    status = status.as_u16(),
                    path,
                    backoff_ms = backoff.as_millis(),
                    "retrying crates.io request"
                );
                tokio::time::sleep(backoff).await;
                attempt += 1;
                continue;
            }

            return Self::check_status(resp, path).await;
        }
    }

    /// Send a GET request and check the response status.
    pub(crate) async fn send(&self, path: &str) -> Result<reqwest::Response, Error> {
        let url = format!("{}{}", self.base_url, path);
        self.send_with_retry(path, || self.http.get(&url).send())
            .await
    }

    /// Send a GET request with query parameters and check the response status.
    pub(crate) async fn send_query(
        &self,
        path: &str,
        query: &[(String, String)],
    ) -> Result<reqwest::Response, Error> {
        let url = format!("{}{}", self.base_url, path);
        self.send_with_retry(path, || self.http.get(&url).query(query).send())
            .await
    }

    /// Map non-success HTTP status codes to typed errors.
    pub(crate) async fn check_status(
        resp: reqwest::Response,
        path: &str,
    ) -> Result<reqwest::Response, Error> {
        let status = resp.status();
        if status.is_success() {
            Ok(resp)
        } else if status == reqwest::StatusCode::NOT_FOUND {
            Err(Error::NotFound(path.to_string()))
        } else if status == reqwest::StatusCode::UNAUTHORIZED {
            Err(Error::Unauthorized)
        } else if status == reqwest::StatusCode::FORBIDDEN {
            Err(Error::PermissionDenied)
        } else if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            Err(Error::RateLimited)
        } else {
            let text = error_body_text(resp).await;
            Err(Error::Api {
                status: status.as_u16(),
                message: text,
            })
        }
    }

    /// GET a JSON resource.
    pub(crate) async fn get_json<T: DeserializeOwned>(&self, path: &str) -> Result<T, Error> {
        let resp = self.send(path).await?;
        Self::json_body(resp, path).await
    }

    /// GET a JSON resource with query parameters.
    pub(crate) async fn get_json_query<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(String, String)],
    ) -> Result<T, Error> {
        let resp = self.send_query(path, query).await?;
        Self::json_body(resp, path).await
    }

    /// GET a text resource (e.g. readme), bounded to [`MAX_TEXT_RESPONSE_BYTES`]
    /// so an oversized or malicious response cannot exhaust memory.
    pub(crate) async fn get_text(&self, path: &str) -> Result<String, Error> {
        let body = read_bounded(self.send(path).await?, path, MAX_TEXT_RESPONSE_BYTES).await?;
        Ok(String::from_utf8_lossy(&body).into_owned())
    }

    /// Deserialize a JSON response body, bounded to
    /// [`MAX_JSON_RESPONSE_BYTES`].
    ///
    /// Every JSON read in this module goes through here rather than
    /// `resp.json()`, which buffers whatever the upstream sends. README and
    /// changelog reads have been bounded since #204; this closes the JSON
    /// endpoints, which are the ones that carry megabytes in normal use.
    pub(crate) async fn json_body<T: DeserializeOwned>(
        resp: reqwest::Response,
        path: &str,
    ) -> Result<T, Error> {
        let body = read_bounded(resp, path, MAX_JSON_RESPONSE_BYTES).await?;
        Ok(serde_json::from_slice(&body)?)
    }

    // ── Authenticated HTTP helpers ──────────────────────────────────────

    /// Send an authenticated GET request.
    pub(crate) async fn send_auth(&self, path: &str) -> Result<reqwest::Response, Error> {
        let token = self.require_auth()?.to_string();
        let url = format!("{}{}", self.base_url, path);
        self.send_with_retry(path, || {
            self.http.get(&url).header("Authorization", &token).send()
        })
        .await
    }

    /// Send an authenticated GET request with query parameters.
    pub(crate) async fn send_query_auth(
        &self,
        path: &str,
        query: &[(String, String)],
    ) -> Result<reqwest::Response, Error> {
        let token = self.require_auth()?;
        self.throttle().await;
        let url = format!("{}{}", self.base_url, path);
        let resp = self
            .http
            .get(&url)
            .header("Authorization", token)
            .query(query)
            .send()
            .await?;
        Self::check_status(resp, path).await
    }

    /// GET a JSON resource with authentication.
    pub(crate) async fn get_json_auth<T: DeserializeOwned>(&self, path: &str) -> Result<T, Error> {
        let resp = self.send_auth(path).await?;
        Self::json_body(resp, path).await
    }

    /// GET a JSON resource with query params and authentication.
    pub(crate) async fn get_json_query_auth<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(String, String)],
    ) -> Result<T, Error> {
        let resp = self.send_query_auth(path, query).await?;
        Self::json_body(resp, path).await
    }

    /// PUT a JSON body and return a deserialized response. Requires auth.
    pub(crate) async fn put_json<T: DeserializeOwned, B: Serialize>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T, Error> {
        let token = self.require_auth()?;
        self.throttle().await;
        let url = format!("{}{}", self.base_url, path);
        let resp = self
            .http
            .put(&url)
            .header("Authorization", token)
            .json(body)
            .send()
            .await?;
        let resp = Self::check_status(resp, path).await?;
        Self::json_body(resp, path).await
    }

    /// PUT a JSON body, expecting no meaningful response body. Requires auth.
    pub(crate) async fn put_json_ok<B: Serialize>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<(), Error> {
        let token = self.require_auth()?;
        self.throttle().await;
        let url = format!("{}{}", self.base_url, path);
        let resp = self
            .http
            .put(&url)
            .header("Authorization", token)
            .json(body)
            .send()
            .await?;
        Self::check_status(resp, path).await?;
        Ok(())
    }

    /// PUT with no body, returning a deserialized JSON response. Requires auth.
    pub(crate) async fn put_empty<T: DeserializeOwned>(&self, path: &str) -> Result<T, Error> {
        let token = self.require_auth()?;
        self.throttle().await;
        let url = format!("{}{}", self.base_url, path);
        let resp = self
            .http
            .put(&url)
            .header("Authorization", token)
            .send()
            .await?;
        let resp = Self::check_status(resp, path).await?;
        Self::json_body(resp, path).await
    }

    /// PUT with no body, returning deserialized JSON. No auth.
    pub(crate) async fn put_empty_json<T: DeserializeOwned>(&self, path: &str) -> Result<T, Error> {
        self.throttle().await;
        let url = format!("{}{}", self.base_url, path);
        let resp = self.http.put(&url).send().await?;
        let resp = Self::check_status(resp, path).await?;
        Self::json_body(resp, path).await
    }

    /// DELETE and return a deserialized JSON response. Requires auth.
    pub(crate) async fn delete_json<T: DeserializeOwned>(&self, path: &str) -> Result<T, Error> {
        let token = self.require_auth()?;
        self.throttle().await;
        let url = format!("{}{}", self.base_url, path);
        let resp = self
            .http
            .delete(&url)
            .header("Authorization", token)
            .send()
            .await?;
        let resp = Self::check_status(resp, path).await?;
        Self::json_body(resp, path).await
    }

    /// DELETE with a JSON body and return deserialized response. Requires auth.
    pub(crate) async fn delete_json_with_body<T: DeserializeOwned, B: Serialize>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T, Error> {
        let token = self.require_auth()?;
        self.throttle().await;
        let url = format!("{}{}", self.base_url, path);
        let resp = self
            .http
            .delete(&url)
            .header("Authorization", token)
            .json(body)
            .send()
            .await?;
        let resp = Self::check_status(resp, path).await?;
        Self::json_body(resp, path).await
    }

    /// DELETE expecting no response body (just check status). Requires auth.
    pub(crate) async fn delete_ok(&self, path: &str) -> Result<(), Error> {
        let token = self.require_auth()?;
        self.throttle().await;
        let url = format!("{}{}", self.base_url, path);
        let resp = self
            .http
            .delete(&url)
            .header("Authorization", token)
            .send()
            .await?;
        Self::check_status(resp, path).await?;
        Ok(())
    }

    /// DELETE that succeeds on 2xx, authenticated with an explicitly-supplied
    /// token rather than the client's stored API token -- used for the
    /// trusted-publishing token revoke, which is authed by the temporary token
    /// itself.
    pub(crate) async fn delete_ok_with_token(&self, path: &str, token: &str) -> Result<(), Error> {
        self.throttle().await;
        let url = format!("{}{}", self.base_url, path);
        let resp = self
            .http
            .delete(&url)
            .header("Authorization", token)
            .send()
            .await?;
        Self::check_status(resp, path).await?;
        Ok(())
    }

    /// PATCH a JSON body and return deserialized response. Requires auth.
    pub(crate) async fn patch_json<T: DeserializeOwned, B: Serialize>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T, Error> {
        let token = self.require_auth()?;
        self.throttle().await;
        let url = format!("{}{}", self.base_url, path);
        let resp = self
            .http
            .patch(&url)
            .header("Authorization", token)
            .json(body)
            .send()
            .await?;
        let resp = Self::check_status(resp, path).await?;
        Self::json_body(resp, path).await
    }

    /// POST a JSON body and return deserialized response. Requires auth.
    pub(crate) async fn post_json<T: DeserializeOwned, B: Serialize>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T, Error> {
        let token = self.require_auth()?;
        self.throttle().await;
        let url = format!("{}{}", self.base_url, path);
        let resp = self
            .http
            .post(&url)
            .header("Authorization", token)
            .json(body)
            .send()
            .await?;
        let resp = Self::check_status(resp, path).await?;
        Self::json_body(resp, path).await
    }

    /// POST a JSON body without authentication and return deserialized response.
    pub(crate) async fn post_json_unauth<T: DeserializeOwned, B: Serialize>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T, Error> {
        self.throttle().await;
        let url = format!("{}{}", self.base_url, path);
        let resp = self.http.post(&url).json(body).send().await?;
        let resp = Self::check_status(resp, path).await?;
        Self::json_body(resp, path).await
    }

    /// PUT raw bytes with a custom content type and return deserialized JSON. Requires auth.
    pub(crate) async fn put_bytes_json<T: DeserializeOwned>(
        &self,
        path: &str,
        body: Vec<u8>,
        content_type: &str,
    ) -> Result<T, Error> {
        let token = self.require_auth()?;
        self.throttle().await;
        let url = format!("{}{}", self.base_url, path);
        let resp = self
            .http
            .put(&url)
            .header("Authorization", token)
            .header("Content-Type", content_type)
            .body(body)
            .send()
            .await?;
        let resp = Self::check_status(resp, path).await?;
        Self::json_body(resp, path).await
    }
}
