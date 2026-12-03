//! OSV.dev API client for vulnerability lookups.
//!
//! Queries the [OSV.dev](https://osv.dev/) API to check Rust crates for known
//! security vulnerabilities aggregated from RustSec, GHSA, and NVD.

use std::time::Duration;

#[cfg(feature = "mcp")]
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

// ── Error ──────────────────────────────────────────────────────────────────

/// Errors returned by the OSV.dev API client.
#[derive(Debug, thiserror::Error)]
pub enum OsvError {
    /// HTTP transport error.
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),

    /// Non-200 response from the API.
    #[error("OSV API error ({status}): {message}")]
    Api { status: u16, message: String },

    /// The crate name or version was rejected before any request was made.
    #[error(transparent)]
    InvalidInput(#[from] super::validate::InvalidInput),
}

// ── Response types ─────────────────────────────────────────────────────────

/// Top-level response from `POST /v1/query`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "mcp", derive(JsonSchema))]
pub struct OsvQueryResponse {
    pub vulns: Option<Vec<OsvVulnerability>>,
}

/// A single vulnerability record.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "mcp", derive(JsonSchema))]
pub struct OsvVulnerability {
    /// Advisory ID (e.g. "RUSTSEC-2021-0078", "GHSA-...").
    pub id: String,
    pub summary: Option<String>,
    pub details: Option<String>,
    pub severity: Option<Vec<OsvSeverity>>,
    pub affected: Option<Vec<OsvAffected>>,
    pub references: Option<Vec<OsvReference>>,
}

/// CVSS severity information.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "mcp", derive(JsonSchema))]
pub struct OsvSeverity {
    /// Severity scheme (e.g. "CVSS_V3", "CVSS_V4").
    #[serde(rename = "type")]
    pub severity_type: String,
    /// CVSS vector string.
    pub score: String,
}

/// Affected package and version range info.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "mcp", derive(JsonSchema))]
pub struct OsvAffected {
    pub package: Option<OsvPackage>,
    pub ranges: Option<Vec<OsvRange>>,
}

/// Package identifier within an ecosystem.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "mcp", derive(JsonSchema))]
pub struct OsvPackage {
    pub name: String,
    pub ecosystem: String,
}

/// A version range that is affected.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "mcp", derive(JsonSchema))]
pub struct OsvRange {
    #[serde(rename = "type")]
    pub range_type: String,
    pub events: Vec<OsvEvent>,
}

/// A version event (introduced/fixed boundary).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "mcp", derive(JsonSchema))]
pub struct OsvEvent {
    pub introduced: Option<String>,
    pub fixed: Option<String>,
}

/// A reference link (advisory URL, etc).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "mcp", derive(JsonSchema))]
pub struct OsvReference {
    #[serde(rename = "type")]
    pub ref_type: String,
    pub url: String,
}

// ── Request body ───────────────────────────────────────────────────────────

#[derive(Serialize)]
struct OsvQueryRequest<'a> {
    package: OsvPackageQuery<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    page_token: Option<String>,
}

#[derive(Serialize)]
struct OsvBatchRequest<'a> {
    queries: Vec<OsvQueryRequest<'a>>,
}

// ── Batch response (ids only) ──────────────────────────────────────────────

#[derive(Deserialize)]
struct OsvBatchResponse {
    #[serde(default)]
    results: Vec<OsvBatchResult>,
}

#[derive(Deserialize)]
struct OsvBatchResult {
    #[serde(default)]
    vulns: Vec<OsvVulnId>,
    next_page_token: Option<String>,
}

#[derive(Deserialize)]
struct OsvVulnId {
    id: String,
}

/// Most queries OSV accepts in one `POST /v1/querybatch`.
const MAX_BATCH_QUERIES: usize = 1000;

/// Most follow-up rounds for queries whose results span several pages.
///
/// OSV pages a query's results at 1000 vulnerabilities, so one round is
/// already far beyond any crate on record; this only bounds a server that
/// keeps returning tokens.
const MAX_PAGE_ROUNDS: usize = 10;

#[derive(Serialize)]
struct OsvPackageQuery<'a> {
    name: &'a str,
    ecosystem: &'a str,
}

// ── Client ─────────────────────────────────────────────────────────────────

/// Async client for the OSV.dev vulnerability API.
pub struct OsvClient {
    http: reqwest::Client,
    base_url: String,
    throttle: super::Throttle,
}

impl OsvClient {
    /// Create a new client with the given user agent and outbound timeout.
    pub fn new(user_agent: &str, timeout: Duration) -> Result<Self, OsvError> {
        Self::with_base_url(user_agent, timeout, "https://api.osv.dev/v1")
    }

    /// Create a new client with a custom base URL (for testing).
    pub fn with_base_url(
        user_agent: &str,
        timeout: Duration,
        base_url: &str,
    ) -> Result<Self, OsvError> {
        let http = reqwest::Client::builder()
            .user_agent(user_agent)
            .timeout(timeout)
            .build()?;
        Ok(Self {
            http,
            base_url: base_url.trim_end_matches('/').to_string(),
            throttle: super::Throttle::new(super::throttle::DEFAULT_OSV_INTERVAL),
        })
    }

    /// Set the minimum interval between OSV.dev requests (default
    /// [`DEFAULT_OSV_INTERVAL`](super::throttle::DEFAULT_OSV_INTERVAL)).
    ///
    /// The interval is shared by every caller of this client. Zero disables
    /// pacing.
    pub fn with_min_interval(mut self, interval: Duration) -> Self {
        self.throttle = super::Throttle::new(interval);
        self
    }

    /// Query OSV for vulnerabilities affecting a specific package version.
    pub async fn query_package(
        &self,
        name: &str,
        version: &str,
    ) -> Result<OsvQueryResponse, OsvError> {
        let name = super::validate::validate_crate_name(name)?;
        super::validate::validate_version(version)?;
        let body = OsvQueryRequest {
            package: OsvPackageQuery {
                name,
                ecosystem: "crates.io",
            },
            version: Some(version),
            page_token: None,
        };
        self.post_query(&body).await
    }

    /// Query OSV for all known vulnerabilities for a package (any version).
    pub async fn query_package_any(&self, name: &str) -> Result<OsvQueryResponse, OsvError> {
        let name = super::validate::validate_crate_name(name)?;
        let body = OsvQueryRequest {
            package: OsvPackageQuery {
                name,
                ecosystem: "crates.io",
            },
            version: None,
            page_token: None,
        };
        self.post_query(&body).await
    }

    /// Query OSV for all known vulnerabilities of several packages (any
    /// version) at once.
    ///
    /// Returns one list per name, in the order given. Uses
    /// `POST /v1/querybatch`, which reports only advisory ids, then fetches
    /// each distinct id once with `GET /v1/vulns/{id}`. Auditing a crate with
    /// N dependencies therefore costs one request per 1000 names plus one per
    /// distinct advisory found, instead of N requests.
    ///
    /// Every name is validated first; an invalid one returns
    /// [`OsvError::InvalidInput`] without making any request.
    pub async fn query_packages_any(
        &self,
        names: &[&str],
    ) -> Result<Vec<Vec<OsvVulnerability>>, OsvError> {
        for name in names {
            super::validate::validate_crate_name(name)?;
        }

        let mut ids_per_name: Vec<Vec<String>> = vec![Vec::new(); names.len()];
        for (chunk_index, chunk) in names.chunks(MAX_BATCH_QUERIES).enumerate() {
            let offset = chunk_index * MAX_BATCH_QUERIES;
            // (index into `names`, page token) for queries still to be sent.
            let mut pending: Vec<(usize, Option<String>)> =
                (0..chunk.len()).map(|i| (offset + i, None)).collect();
            let mut rounds = 0;
            while !pending.is_empty() && rounds < MAX_PAGE_ROUNDS {
                rounds += 1;
                let request = OsvBatchRequest {
                    queries: pending
                        .iter()
                        .map(|(i, token)| OsvQueryRequest {
                            package: OsvPackageQuery {
                                name: names[*i],
                                ecosystem: "crates.io",
                            },
                            version: None,
                            page_token: token.clone(),
                        })
                        .collect(),
                };
                let response: OsvBatchResponse = self.post_json("querybatch", &request).await?;
                if response.results.len() != pending.len() {
                    return Err(OsvError::Api {
                        status: 200,
                        message: format!(
                            "querybatch returned {} results for {} queries",
                            response.results.len(),
                            pending.len()
                        ),
                    });
                }
                let mut next = Vec::new();
                for ((i, _), result) in pending.iter().zip(response.results) {
                    ids_per_name[*i].extend(result.vulns.into_iter().map(|v| v.id));
                    if let Some(token) = result.next_page_token.filter(|t| !t.is_empty()) {
                        next.push((*i, Some(token)));
                    }
                }
                pending = next;
            }
        }

        // Fetch each distinct advisory once, in first-seen order.
        let mut details: std::collections::HashMap<String, OsvVulnerability> =
            std::collections::HashMap::new();
        for id in ids_per_name.iter().flatten() {
            if !details.contains_key(id) {
                let vuln = self.get_vuln(id).await?;
                details.insert(id.clone(), vuln);
            }
        }

        Ok(ids_per_name
            .into_iter()
            .map(|ids| {
                let mut seen = std::collections::HashSet::new();
                ids.into_iter()
                    .filter(|id| seen.insert(id.clone()))
                    .filter_map(|id| details.get(&id).cloned())
                    .collect()
            })
            .collect())
    }

    /// Fetch one advisory by id with `GET /v1/vulns/{id}`.
    pub async fn get_vuln(&self, id: &str) -> Result<OsvVulnerability, OsvError> {
        let segment = super::validate::path_segment("advisory id", id)?;
        let url = format!("{}/vulns/{}", self.base_url, segment);
        self.throttle.wait().await;
        let resp = self.http.get(&url).send().await?;
        Self::read_json(resp).await
    }

    async fn post_query(&self, body: &OsvQueryRequest<'_>) -> Result<OsvQueryResponse, OsvError> {
        self.post_json("query", body).await
    }

    async fn post_json<B: Serialize, T: serde::de::DeserializeOwned>(
        &self,
        endpoint: &str,
        body: &B,
    ) -> Result<T, OsvError> {
        let url = format!("{}/{}", self.base_url, endpoint);
        self.throttle.wait().await;
        let resp = self.http.post(&url).json(body).send().await?;
        Self::read_json(resp).await
    }

    async fn read_json<T: serde::de::DeserializeOwned>(
        resp: reqwest::Response,
    ) -> Result<T, OsvError> {
        let status = resp.status();
        if !status.is_success() {
            let message = super::error_body_text(resp).await;
            return Err(OsvError::Api {
                status: status.as_u16(),
                message,
            });
        }
        Ok(resp.json().await?)
    }
}

// ── Tests ──────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn test_client(base_url: &str) -> OsvClient {
        OsvClient::with_base_url("test-agent", Duration::from_secs(30), base_url).unwrap()
    }

    #[tokio::test]
    async fn query_returns_vulnerabilities() {
        let server = MockServer::start().await;

        let response_json = serde_json::json!({
            "vulns": [{
                "id": "RUSTSEC-2024-0001",
                "summary": "Test vulnerability",
                "details": "A test vulnerability for unit testing.",
                "severity": [{
                    "type": "CVSS_V3",
                    "score": "CVSS:3.1/AV:N/AC:L/PR:N/UI:N/S:U/C:H/I:N/A:N"
                }],
                "affected": [{
                    "package": {
                        "name": "some-crate",
                        "ecosystem": "crates.io"
                    },
                    "ranges": [{
                        "type": "SEMVER",
                        "events": [
                            { "introduced": "0" },
                            { "fixed": "1.2.3" }
                        ]
                    }]
                }],
                "references": [{
                    "type": "ADVISORY",
                    "url": "https://rustsec.org/advisories/RUSTSEC-2024-0001.html"
                }]
            }]
        });

        Mock::given(method("POST"))
            .and(path("/query"))
            .and(body_json(serde_json::json!({
                "package": { "name": "some-crate", "ecosystem": "crates.io" },
                "version": "1.0.0"
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(&response_json))
            .expect(1)
            .mount(&server)
            .await;

        let client = test_client(&server.uri());
        let resp = client.query_package("some-crate", "1.0.0").await.unwrap();

        let vulns = resp.vulns.unwrap();
        assert_eq!(vulns.len(), 1);
        assert_eq!(vulns[0].id, "RUSTSEC-2024-0001");
        assert_eq!(vulns[0].summary.as_deref(), Some("Test vulnerability"));

        let severity = vulns[0].severity.as_ref().unwrap();
        assert_eq!(severity[0].severity_type, "CVSS_V3");

        let affected = vulns[0].affected.as_ref().unwrap();
        let ranges = affected[0].ranges.as_ref().unwrap();
        let events = &ranges[0].events;
        assert_eq!(events[0].introduced.as_deref(), Some("0"));
        assert_eq!(events[1].fixed.as_deref(), Some("1.2.3"));
    }

    #[tokio::test]
    async fn query_returns_no_vulnerabilities() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/query"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let client = test_client(&server.uri());
        let resp = client.query_package("safe-crate", "1.0.0").await.unwrap();

        assert!(resp.vulns.is_none());
    }

    #[tokio::test]
    async fn query_handles_api_error() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/query"))
            .respond_with(ResponseTemplate::new(400).set_body_string("bad request"))
            .expect(1)
            .mount(&server)
            .await;

        let client = test_client(&server.uri());
        let err = client
            .query_package("bad-crate", "1.0.0")
            .await
            .unwrap_err();

        match err {
            OsvError::Api { status, message } => {
                assert_eq!(status, 400);
                assert_eq!(message, "bad request");
            }
            other => panic!("expected Api error, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn query_any_omits_version() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/query"))
            .and(body_json(serde_json::json!({
                "package": { "name": "some-crate", "ecosystem": "crates.io" }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "vulns": []
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = test_client(&server.uri());
        let resp = client.query_package_any("some-crate").await.unwrap();

        assert!(resp.vulns.unwrap().is_empty());
    }

    #[tokio::test]
    async fn api_error_body_is_capped() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/query"))
            .respond_with(ResponseTemplate::new(400).set_body_string("x".repeat(1024 * 1024)))
            .mount(&server)
            .await;
        let client = test_client(&server.uri());

        match client.query_package_any("serde").await.unwrap_err() {
            OsvError::Api { message, .. } => {
                assert!(message.len() <= crate::client::MAX_ERROR_BODY_BYTES + 32);
                assert!(message.ends_with("(truncated)"));
            }
            other => panic!("expected Api, got {other}"),
        }
    }

    #[tokio::test]
    async fn invalid_names_and_versions_make_no_request() {
        let server = MockServer::start().await;
        let client = test_client(&server.uri());

        for name in [
            "../etc/passwd",
            "~/.ssh/id_rsa",
            "",
            "BEGIN RSA PRIVATE KEY",
        ] {
            assert!(matches!(
                client.query_package_any(name).await,
                Err(OsvError::InvalidInput(_))
            ));
            assert!(matches!(
                client.query_package(name, "1.0.0").await,
                Err(OsvError::InvalidInput(_))
            ));
        }
        assert!(matches!(
            client.query_package("serde", "../../x").await,
            Err(OsvError::InvalidInput(_))
        ));
        assert_eq!(server.received_requests().await.unwrap().len(), 0);
    }

    #[tokio::test]
    async fn batch_query_maps_results_back_to_names() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/querybatch"))
            .and(body_json(serde_json::json!({
                "queries": [
                    {"package": {"name": "a", "ecosystem": "crates.io"}},
                    {"package": {"name": "b", "ecosystem": "crates.io"}},
                    {"package": {"name": "c", "ecosystem": "crates.io"}}
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [
                    {"vulns": [{"id": "RUSTSEC-1"}, {"id": "RUSTSEC-2"}]},
                    {},
                    {"vulns": [{"id": "RUSTSEC-2"}]}
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;
        for id in ["RUSTSEC-1", "RUSTSEC-2"] {
            Mock::given(method("GET"))
                .and(path(format!("/vulns/{id}")))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({ "id": id })),
                )
                .expect(1)
                .mount(&server)
                .await;
        }

        let client = test_client(&server.uri()).with_min_interval(Duration::ZERO);
        let results = client.query_packages_any(&["a", "b", "c"]).await.unwrap();

        let ids: Vec<Vec<&str>> = results
            .iter()
            .map(|v| v.iter().map(|x| x.id.as_str()).collect())
            .collect();
        assert_eq!(
            ids,
            vec![vec!["RUSTSEC-1", "RUSTSEC-2"], vec![], vec!["RUSTSEC-2"]]
        );
    }

    #[tokio::test]
    async fn batch_query_follows_page_tokens() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/querybatch"))
            .and(body_json(serde_json::json!({
                "queries": [
                    {"package": {"name": "a", "ecosystem": "crates.io"}},
                    {"package": {"name": "b", "ecosystem": "crates.io"}}
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [
                    {"vulns": [{"id": "X-1"}], "next_page_token": "tok"},
                    {}
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/querybatch"))
            .and(body_json(serde_json::json!({
                "queries": [
                    {"package": {"name": "a", "ecosystem": "crates.io"}, "page_token": "tok"}
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [{"vulns": [{"id": "X-2"}]}]
            })))
            .expect(1)
            .mount(&server)
            .await;
        for id in ["X-1", "X-2"] {
            Mock::given(method("GET"))
                .and(path(format!("/vulns/{id}")))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({ "id": id })),
                )
                .mount(&server)
                .await;
        }

        let client = test_client(&server.uri()).with_min_interval(Duration::ZERO);
        let results = client.query_packages_any(&["a", "b"]).await.unwrap();
        assert_eq!(results[0].len(), 2);
        assert!(results[1].is_empty());
    }

    #[tokio::test]
    async fn batch_query_rejects_a_short_result_list() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/querybatch"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "results": [{}] })),
            )
            .mount(&server)
            .await;

        let client = test_client(&server.uri()).with_min_interval(Duration::ZERO);
        assert!(matches!(
            client.query_packages_any(&["a", "b"]).await,
            Err(OsvError::Api { .. })
        ));
    }

    #[tokio::test]
    async fn batch_query_validates_every_name_first() {
        let server = MockServer::start().await;
        let client = test_client(&server.uri());
        assert!(matches!(
            client.query_packages_any(&["serde", "../x"]).await,
            Err(OsvError::InvalidInput(_))
        ));
        assert_eq!(server.received_requests().await.unwrap().len(), 0);
    }

    #[tokio::test]
    async fn advisory_ids_are_encoded_into_the_path() {
        let server = MockServer::start().await;
        let client = test_client(&server.uri());
        assert!(matches!(
            client.get_vuln("..").await,
            Err(OsvError::InvalidInput(_))
        ));
        assert_eq!(server.received_requests().await.unwrap().len(), 0);
    }

    #[tokio::test]
    async fn requests_are_paced_by_the_min_interval() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/query"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;
        let interval = Duration::from_millis(60);
        let client = test_client(&server.uri()).with_min_interval(interval);

        let start = std::time::Instant::now();
        for _ in 0..3 {
            client.query_package_any("serde").await.unwrap();
        }
        assert!(start.elapsed() >= interval * 2);
    }
}
