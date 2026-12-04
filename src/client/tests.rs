use std::time::Duration;

use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::types::{
    CrateSettings, NewGitHubConfig, NewGitLabConfig, PublishMetadata, VersionSettings,
};
use super::{CratesIoClient, Error};

// ── backoff_for ──────────────────────────────────────────────────────────────

#[test]
fn backoff_for_small_attempts_are_uncapped() {
    let client = CratesIoClient::with_base_url(
        "test-agent",
        Duration::from_millis(0),
        Duration::from_secs(30),
        "http://localhost",
    )
    .unwrap()
    .with_initial_backoff(Duration::from_millis(500));

    assert_eq!(client.backoff_for(0), Duration::from_millis(500)); // 500ms * 2^0 = 500ms
    assert_eq!(client.backoff_for(1), Duration::from_millis(1000)); // 500ms * 2^1 = 1s
    assert_eq!(client.backoff_for(2), Duration::from_millis(2000)); // 500ms * 2^2 = 2s
}

#[test]
fn backoff_for_large_attempt_is_capped_at_30s() {
    let client = CratesIoClient::with_base_url(
        "test-agent",
        Duration::from_millis(0),
        Duration::from_secs(30),
        "http://localhost",
    )
    .unwrap()
    .with_initial_backoff(Duration::from_millis(500));

    // attempt=40 would overflow u32 with plain pow; must not panic and must cap at 30s
    assert_eq!(client.backoff_for(40), Duration::from_secs(30));
    // attempt=32 would also overflow; also capped
    assert_eq!(client.backoff_for(32), Duration::from_secs(30));
    // attempt=19: 500ms * 2^19 = ~73 hours without cap; capped at 30s
    assert_eq!(client.backoff_for(19), Duration::from_secs(30));
}

/// Create a client pointed at the mock server with no rate limiting and retries disabled.
fn test_client(base_url: &str) -> CratesIoClient {
    CratesIoClient::with_base_url(
        "test-agent",
        Duration::from_millis(0),
        Duration::from_secs(30),
        base_url,
    )
    .unwrap()
    .with_max_retries(0)
}

/// Create a client with retries enabled and zero backoff (for fast tests).
fn test_retry_client(base_url: &str) -> CratesIoClient {
    CratesIoClient::with_base_url(
        "test-agent",
        Duration::from_millis(0),
        Duration::from_secs(30),
        base_url,
    )
    .unwrap()
    .with_max_retries(3)
    .with_initial_backoff(Duration::from_millis(0))
}

// ── get_crate ───────────────────────────────────────────────────────────────

/// Mock JSON derived from live `GET /api/v1/crates/tower-mcp` (2026-02-22).
/// Trimmed to the fields our `CrateResponse` / `Crate` / `Version` types
/// actually deserialize.
const GET_CRATE_JSON: &str = r#"{
    "crate": {
        "name": "tower-mcp",
        "updated_at": "2026-02-11T13:21:51.089324Z",
        "keywords": ["ai", "json-rpc", "llm", "mcp", "tower"],
        "categories": ["asynchronous", "network-programming"],
        "created_at": "2026-01-28T16:29:05.281129Z",
        "downloads": 1721,
        "recent_downloads": 1721,
        "max_version": "0.6.0",
        "max_stable_version": "0.6.0",
        "description": "Tower-native Model Context Protocol (MCP) implementation",
        "homepage": "https://github.com/joshrotenberg/tower-mcp",
        "documentation": "https://docs.rs/tower-mcp",
        "repository": "https://github.com/joshrotenberg/tower-mcp"
    },
    "versions": [
        {
            "num": "0.6.0",
            "yanked": false,
            "created_at": "2026-02-11T13:21:51.089324Z",
            "downloads": 119,
            "license": "MIT OR Apache-2.0",
            "rust_version": "1.90",
            "features": {
                "default": ["stdio"],
                "stdio": [],
                "http": ["dep:hyper", "dep:axum"]
            }
        },
        {
            "num": "0.5.0",
            "yanked": false,
            "created_at": "2026-02-06T01:00:00.000000Z",
            "downloads": 502,
            "license": "MIT OR Apache-2.0",
            "rust_version": "1.85",
            "features": {
                "default": [],
                "serde": ["dep:serde"]
            }
        }
    ]
}"#;

#[tokio::test]
async fn get_crate_parses_response() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/crates/tower-mcp"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(GET_CRATE_JSON, "application/json"))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri());
    let resp = client.get_crate("tower-mcp").await.unwrap();

    assert_eq!(resp.crate_data.name, "tower-mcp");
    assert_eq!(resp.crate_data.max_version, "0.6.0");
    assert_eq!(resp.crate_data.downloads, 1721);
    assert_eq!(
        resp.crate_data.description.as_deref(),
        Some("Tower-native Model Context Protocol (MCP) implementation")
    );
    assert_eq!(
        resp.crate_data.repository.as_deref(),
        Some("https://github.com/joshrotenberg/tower-mcp")
    );
    assert_eq!(resp.versions.len(), 2);
    assert_eq!(resp.versions[0].num, "0.6.0");
    assert!(!resp.versions[0].yanked);
    assert_eq!(resp.versions[0].downloads, 119);
    assert_eq!(resp.versions[0].features.len(), 3);
    assert_eq!(
        resp.versions[0].features["default"],
        vec!["stdio".to_string()]
    );
    assert_eq!(
        resp.versions[0].features["http"],
        vec!["dep:hyper".to_string(), "dep:axum".to_string()]
    );
    assert!(resp.versions[0].features["stdio"].is_empty());
    assert_eq!(resp.versions[1].num, "0.5.0");
    assert_eq!(resp.versions[1].features.len(), 2);
}

#[tokio::test]
async fn get_crate_not_found() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/crates/nonexistent-crate-xyz"))
        .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
            "errors": [{"detail": "Not Found"}]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri());
    let err = client.get_crate("nonexistent-crate-xyz").await.unwrap_err();

    assert!(
        matches!(err, super::Error::NotFound(ref p) if p.contains("nonexistent-crate-xyz")),
        "expected NotFound, got: {err:?}"
    );
}

// ── crate_owners ────────────────────────────────────────────────────────────

/// Mock JSON derived from live `GET /api/v1/crates/tower-mcp/owners` (2026-02-22).
const OWNERS_JSON: &str = r#"{
    "users": [
        {
            "id": 87681,
            "login": "joshrotenberg",
            "kind": "user",
            "url": "https://github.com/joshrotenberg",
            "name": "Josh Rotenberg",
            "avatar": "https://avatars.githubusercontent.com/u/3231?v=4"
        }
    ]
}"#;

#[tokio::test]
async fn crate_owners_parses_response() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/crates/tower-mcp/owners"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(OWNERS_JSON, "application/json"))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri());
    let owners = client.crate_owners("tower-mcp").await.unwrap();

    assert_eq!(owners.len(), 1);
    assert_eq!(owners[0].login, "joshrotenberg");
    assert_eq!(owners[0].name.as_deref(), Some("Josh Rotenberg"));
    assert_eq!(owners[0].kind.as_deref(), Some("user"));
    assert_eq!(owners[0].url, "https://github.com/joshrotenberg");
}

// ── crate_user_owners ───────────────────────────────────────────────────────

#[tokio::test]
async fn crate_user_owners_parses_response() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/crates/tower-mcp/owner_user"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(OWNERS_JSON, "application/json"))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri());
    let owners = client.crate_user_owners("tower-mcp").await.unwrap();

    assert_eq!(owners.len(), 1);
    assert_eq!(owners[0].login, "joshrotenberg");
    assert_eq!(owners[0].name.as_deref(), Some("Josh Rotenberg"));
    assert_eq!(owners[0].kind.as_deref(), Some("user"));
}

// ── crate_team_owners ───────────────────────────────────────────────────────

#[tokio::test]
async fn crate_team_owners_parses_response() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/crates/tower-mcp/owner_team"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(OWNERS_JSON, "application/json"))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri());
    let owners = client.crate_team_owners("tower-mcp").await.unwrap();

    assert_eq!(owners.len(), 1);
    assert_eq!(owners[0].login, "joshrotenberg");
}

// ── summary ────────────────────────────────────────────────────────────────

const SUMMARY_JSON: &str = r#"{
    "num_crates": 180000,
    "num_downloads": 50000000000,
    "new_crates": [
        {
            "name": "new-crate",
            "max_version": "0.1.0",
            "description": "A brand new crate",
            "downloads": 5,
            "created_at": "2026-02-22T00:00:00.000000Z",
            "updated_at": "2026-02-22T00:00:00.000000Z"
        }
    ],
    "most_downloaded": [
        {
            "name": "serde",
            "max_version": "1.0.219",
            "description": "A serialization framework",
            "downloads": 400000000,
            "created_at": "2015-01-01T00:00:00.000000Z",
            "updated_at": "2026-01-15T00:00:00.000000Z"
        }
    ],
    "just_updated": [],
    "popular_keywords": [
        { "keyword": "serde", "crates_cnt": 5000 }
    ],
    "popular_categories": [
        { "category": "No standard library", "crates_cnt": 8000 }
    ]
}"#;

#[tokio::test]
async fn summary_parses_response() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/summary"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(SUMMARY_JSON, "application/json"))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri());
    let summary = client.summary().await.unwrap();

    assert_eq!(summary.num_crates, 180000);
    assert_eq!(summary.num_downloads, 50000000000);
    assert_eq!(summary.new_crates.len(), 1);
    assert_eq!(summary.new_crates[0].name, "new-crate");
    assert_eq!(summary.most_downloaded.len(), 1);
    assert_eq!(summary.most_downloaded[0].name, "serde");
    assert_eq!(summary.popular_keywords.len(), 1);
    assert_eq!(summary.popular_keywords[0].keyword, "serde");
    assert_eq!(summary.popular_categories.len(), 1);
}

// ── crates (search) ────────────────────────────────────────────────────────

const SEARCH_JSON: &str = r#"{
    "crates": [
        {
            "name": "tower-mcp",
            "max_version": "0.6.0",
            "description": "Tower-native MCP implementation",
            "downloads": 1721,
            "recent_downloads": 1721,
            "created_at": "2026-01-28T16:29:05.281129Z",
            "updated_at": "2026-02-11T13:21:51.089324Z",
            "repository": "https://github.com/joshrotenberg/tower-mcp"
        },
        {
            "name": "rmcp",
            "max_version": "0.1.0",
            "description": "Rust MCP SDK",
            "downloads": 500,
            "created_at": "2026-01-01T00:00:00.000000Z",
            "updated_at": "2026-02-01T00:00:00.000000Z"
        }
    ],
    "meta": { "total": 2 }
}"#;

#[tokio::test]
async fn crates_search_parses_response() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/crates"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(SEARCH_JSON, "application/json"))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri());
    let query = super::CratesQuery::builder().search("mcp").build();
    let page = client.crates(query).await.unwrap();

    assert_eq!(page.meta.total, 2);
    assert_eq!(page.crates.len(), 2);
    assert_eq!(page.crates[0].name, "tower-mcp");
    assert_eq!(page.crates[0].max_version, "0.6.0");
    assert_eq!(page.crates[0].downloads, 1721);
    assert_eq!(page.crates[1].name, "rmcp");
}

// ── crates_by_ids ──────────────────────────────────────────────────────────

const IDS_JSON: &str = r#"{
    "crates": [
        {
            "name": "serde",
            "max_version": "1.0.229",
            "description": "A serialization framework",
            "downloads": 100,
            "created_at": "2026-01-01T00:00:00.000000Z",
            "updated_at": "2026-02-01T00:00:00.000000Z"
        },
        {
            "name": "tokio",
            "max_version": "1.54.1",
            "description": "An async runtime",
            "downloads": 200,
            "created_at": "2026-01-01T00:00:00.000000Z",
            "updated_at": "2026-02-01T00:00:00.000000Z"
        }
    ],
    "meta": { "total": 2 }
}"#;

#[tokio::test]
async fn crates_by_ids_sends_one_request_per_name_set() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/crates"))
        .and(query_param("ids[]", "serde"))
        .and(query_param("per_page", "3"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(IDS_JSON, "application/json"))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri());
    let names = vec![
        "serde".to_string(),
        "tokio".to_string(),
        "does-not-exist".to_string(),
    ];
    let crates = client.crates_by_ids(&names).await.unwrap();

    // Three names, one request. This is the whole point of the method.
    assert_eq!(server.received_requests().await.unwrap().len(), 1);

    // A name with no crate is simply absent rather than an error.
    assert_eq!(crates.len(), 2);
    assert_eq!(crates[0].name, "serde");
    assert_eq!(crates[0].max_version, "1.0.229");
    assert_eq!(crates[1].name, "tokio");
    assert_eq!(crates[1].max_version, "1.54.1");
}

#[tokio::test]
async fn crates_by_ids_sends_every_name_and_an_explicit_per_page() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/crates"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(IDS_JSON, "application/json"))
        .mount(&server)
        .await;

    let client = test_client(&server.uri());
    let names = vec!["serde".to_string(), "tokio".to_string()];
    client.crates_by_ids(&names).await.unwrap();

    let requests = server.received_requests().await.unwrap();
    let pairs: Vec<(String, String)> = requests[0]
        .url
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();

    assert!(
        pairs.contains(&("ids[]".to_string(), "serde".to_string())),
        "serde should be sent as an ids[] value: {pairs:?}"
    );
    assert!(
        pairs.contains(&("ids[]".to_string(), "tokio".to_string())),
        "tokio should be sent as an ids[] value: {pairs:?}"
    );
    // Without per_page the index returns 10 results and pages the rest away,
    // which would silently drop names from a larger lookup.
    assert!(
        pairs.contains(&("per_page".to_string(), "2".to_string())),
        "per_page must be sent explicitly: {pairs:?}"
    );
}

#[tokio::test]
async fn crates_by_ids_makes_no_request_for_an_empty_name_list() {
    let server = MockServer::start().await;
    let client = test_client(&server.uri());

    let crates = client.crates_by_ids(&[]).await.unwrap();

    assert!(crates.is_empty());
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
}

#[tokio::test]
async fn crates_by_ids_leaves_out_names_that_cannot_exist() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/crates"))
        .and(query_param("per_page", "1"))
        .and(query_param("ids[]", "serde"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string(r#"{"crates":[],"meta":{"total":0}}"#),
        )
        .expect(1)
        .mount(&server)
        .await;
    let client = test_client(&server.uri());

    let names = vec!["../etc/passwd".to_string(), "serde".to_string()];
    client.crates_by_ids(&names).await.unwrap();

    let only_invalid = vec!["~/.ssh/id_rsa".to_string()];
    assert!(
        client
            .crates_by_ids(&only_invalid)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

// ── crate_downloads ────────────────────────────────────────────────────────

const DOWNLOADS_JSON: &str = r#"{
    "version_downloads": [
        { "version": 100, "downloads": 50, "date": "2026-02-20" },
        { "version": 100, "downloads": 42, "date": "2026-02-21" },
        { "version": 101, "downloads": 10, "date": "2026-02-21" }
    ],
    "versions": [
        { "id": 100, "num": "0.6.0", "yanked": false, "created_at": "2026-02-11T00:00:00Z", "downloads": 92 },
        { "id": 101, "num": "0.5.0", "yanked": false, "created_at": "2026-01-15T00:00:00Z", "downloads": 10 }
    ]
}"#;

#[tokio::test]
async fn crate_downloads_parses_response() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/crates/tower-mcp/downloads"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(DOWNLOADS_JSON, "application/json"))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri());
    let downloads = client.crate_downloads("tower-mcp").await.unwrap();

    assert_eq!(downloads.version_downloads.len(), 3);
    assert_eq!(downloads.version_downloads[0].version, 100);
    assert_eq!(downloads.version_downloads[0].downloads, 50);
    assert_eq!(
        downloads.version_downloads[0].date.as_deref(),
        Some("2026-02-20")
    );
    assert_eq!(downloads.version_downloads[2].version, 101);

    assert_eq!(downloads.versions.len(), 2);
    assert_eq!(downloads.versions[0].id, 100);
    assert_eq!(downloads.versions[0].num, "0.6.0");
    assert_eq!(downloads.versions[1].id, 101);
    assert_eq!(downloads.versions[1].num, "0.5.0");
}

// ── crate_versions ─────────────────────────────────────────────────────────

const VERSIONS_PAGE_JSON: &str = r#"{
    "versions": [
        {
            "num": "0.6.0",
            "yanked": false,
            "created_at": "2026-02-11T13:21:51.089324Z",
            "downloads": 119,
            "license": "MIT OR Apache-2.0",
            "rust_version": "1.90",
            "features": {
                "default": ["stdio"],
                "stdio": [],
                "http": ["dep:hyper", "dep:axum"]
            }
        },
        {
            "num": "0.5.0",
            "yanked": false,
            "created_at": "2026-02-06T01:00:00.000000Z",
            "downloads": 502,
            "license": "MIT OR Apache-2.0"
        }
    ],
    "meta": { "total": 6 }
}"#;

#[tokio::test]
async fn crate_versions_parses_response() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/crates/tower-mcp/versions"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(VERSIONS_PAGE_JSON, "application/json"),
        )
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri());
    let page = client
        .crate_versions("tower-mcp", None, None)
        .await
        .unwrap();

    assert_eq!(page.meta.total, 6);
    assert_eq!(page.versions.len(), 2);
    assert_eq!(page.versions[0].num, "0.6.0");
    assert_eq!(page.versions[0].downloads, 119);
    assert_eq!(page.versions[0].rust_version.as_deref(), Some("1.90"));
    assert_eq!(page.versions[0].features.len(), 3);
    assert_eq!(
        page.versions[0].features["default"],
        vec!["stdio".to_string()]
    );
    assert_eq!(page.versions[1].num, "0.5.0");
    assert!(page.versions[1].rust_version.is_none());
    // v0.5.0 has no "features" key in JSON -- serde(default) gives empty map.
    assert!(page.versions[1].features.is_empty());
}

// ── crate_version ──────────────────────────────────────────────────────────

const VERSION_JSON: &str = r#"{
    "version": {
        "num": "0.6.0",
        "yanked": false,
        "created_at": "2026-02-11T13:21:51.089324Z",
        "downloads": 119,
        "license": "MIT OR Apache-2.0",
        "rust_version": "1.90",
        "features": {
            "default": ["stdio"],
            "stdio": [],
            "http": ["dep:hyper", "dep:axum"]
        }
    }
}"#;

#[tokio::test]
async fn crate_version_parses_response() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/crates/tower-mcp/0.6.0"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(VERSION_JSON, "application/json"))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri());
    let version = client.crate_version("tower-mcp", "0.6.0").await.unwrap();

    assert_eq!(version.num, "0.6.0");
    assert!(!version.yanked);
    assert_eq!(version.downloads, 119);
    assert_eq!(version.license.as_deref(), Some("MIT OR Apache-2.0"));
    assert_eq!(version.rust_version.as_deref(), Some("1.90"));
    assert_eq!(version.features.len(), 3);
    assert_eq!(version.features["default"], vec!["stdio".to_string()]);
    assert!(version.features["stdio"].is_empty());
    assert_eq!(
        version.features["http"],
        vec!["dep:hyper".to_string(), "dep:axum".to_string()]
    );
}

// ── crate_features ────────────────────────────────────────────────────────

#[tokio::test]
async fn crate_features_returns_feature_map() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/crates/tower-mcp/0.6.0"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(VERSION_JSON, "application/json"))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri());
    let features = client.crate_features("tower-mcp", "0.6.0").await.unwrap();

    assert_eq!(features.len(), 3);
    assert_eq!(features["default"], vec!["stdio".to_string()]);
    assert!(features["stdio"].is_empty());
    assert_eq!(
        features["http"],
        vec!["dep:hyper".to_string(), "dep:axum".to_string()]
    );
}

// ── crate_dependencies ─────────────────────────────────────────────────────

const DEPENDENCIES_JSON: &str = r#"{
    "dependencies": [
        {
            "crate_id": "tokio",
            "req": "^1",
            "kind": "normal",
            "optional": false,
            "version_id": 100
        },
        {
            "crate_id": "serde",
            "req": "^1",
            "kind": "normal",
            "optional": true,
            "version_id": 100
        },
        {
            "crate_id": "wiremock",
            "req": "^0.6",
            "kind": "dev",
            "optional": false,
            "version_id": 100
        }
    ]
}"#;

#[tokio::test]
async fn crate_dependencies_parses_response() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/crates/tower-mcp/0.6.0/dependencies"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(DEPENDENCIES_JSON, "application/json"),
        )
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri());
    let deps = client
        .crate_dependencies("tower-mcp", "0.6.0")
        .await
        .unwrap();

    assert_eq!(deps.len(), 3);
    assert_eq!(deps[0].crate_id, "tokio");
    assert_eq!(deps[0].req, "^1");
    assert_eq!(deps[0].kind, "normal");
    assert!(!deps[0].optional);
    assert!(deps[1].optional);
    assert_eq!(deps[2].crate_id, "wiremock");
    assert_eq!(deps[2].kind, "dev");
}

// ── crate_authors ──────────────────────────────────────────────────────────

const AUTHORS_JSON: &str = r#"{
    "meta": {
        "names": ["Josh Rotenberg <josh@example.com>"]
    }
}"#;

#[tokio::test]
async fn crate_authors_parses_response() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/crates/tower-mcp/0.6.0/authors"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(AUTHORS_JSON, "application/json"))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri());
    let authors = client.crate_authors("tower-mcp", "0.6.0").await.unwrap();

    assert_eq!(authors.names.len(), 1);
    assert_eq!(authors.names[0], "Josh Rotenberg <josh@example.com>");
}

// ── crate_readme ───────────────────────────────────────────────────────────

#[tokio::test]
async fn crate_readme_returns_text() {
    let server = MockServer::start().await;
    let readme_text = "# tower-mcp\n\nA Tower-native MCP implementation.";

    Mock::given(method("GET"))
        .and(path("/crates/tower-mcp/0.6.0/readme"))
        .respond_with(ResponseTemplate::new(200).set_body_string(readme_text))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri());
    let readme = client.crate_readme("tower-mcp", "0.6.0").await.unwrap();

    assert_eq!(readme, readme_text);
}

#[tokio::test]
async fn crate_readme_rejects_oversized_response() {
    let server = MockServer::start().await;
    // Body larger than the 5 MiB get_text cap.
    let big = "a".repeat(6 * 1024 * 1024);

    Mock::given(method("GET"))
        .and(path("/crates/huge/1.0.0/readme"))
        .respond_with(ResponseTemplate::new(200).set_body_string(big))
        .mount(&server)
        .await;

    let client = test_client(&server.uri());
    let err = client.crate_readme("huge", "1.0.0").await.unwrap_err();

    assert!(matches!(err, super::Error::ResponseTooLarge { .. }));
}

// ── crate_reverse_dependencies ─────────────────────────────────────────────

const REVERSE_DEPS_JSON: &str = r#"{
    "dependencies": [
        {
            "crate_id": "tower-mcp",
            "req": "^0.6",
            "kind": "normal",
            "optional": false,
            "version_id": 200
        },
        {
            "crate_id": "tower-mcp",
            "req": "^0.5",
            "kind": "normal",
            "optional": false,
            "version_id": 201
        }
    ],
    "versions": [
        { "id": 200, "crate": "cratesio-mcp", "num": "0.1.0" },
        { "id": 201, "crate": "my-other-app", "num": "0.3.0" }
    ],
    "meta": { "total": 2 }
}"#;

#[tokio::test]
async fn crate_reverse_dependencies_parses_response() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/crates/tower-mcp/reverse_dependencies"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(REVERSE_DEPS_JSON, "application/json"),
        )
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri());
    let rev = client
        .crate_reverse_dependencies("tower-mcp")
        .await
        .unwrap();

    assert_eq!(rev.meta.total, 2);
    assert_eq!(rev.dependencies.len(), 2);
    assert_eq!(rev.dependencies[0].crate_version.crate_name, "cratesio-mcp");
    assert_eq!(rev.dependencies[0].crate_version.num, "0.1.0");
    assert_eq!(rev.dependencies[0].dependency.req, "^0.6");
    assert_eq!(rev.dependencies[1].crate_version.crate_name, "my-other-app");
    assert_eq!(rev.dependencies[1].crate_version.num, "0.3.0");
}

// ── version_downloads ──────────────────────────────────────────────────────

const VERSION_DOWNLOADS_JSON: &str = r#"{
    "version_downloads": [
        { "version": 100, "downloads": 30, "date": "2026-02-20" },
        { "version": 100, "downloads": 25, "date": "2026-02-21" }
    ]
}"#;

#[tokio::test]
async fn version_downloads_parses_response() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/crates/tower-mcp/0.6.0/downloads"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(VERSION_DOWNLOADS_JSON, "application/json"),
        )
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri());
    let downloads = client
        .version_downloads("tower-mcp", "0.6.0")
        .await
        .unwrap();

    assert_eq!(downloads.version_downloads.len(), 2);
    assert_eq!(downloads.version_downloads[0].downloads, 30);
    assert_eq!(downloads.version_downloads[1].downloads, 25);
}

// ── user ───────────────────────────────────────────────────────────────────

#[tokio::test]
async fn user_parses_response() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/users/joshrotenberg"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "user": {
                "id": 12345,
                "login": "joshrotenberg",
                "name": "Josh Rotenberg",
                "url": "https://github.com/joshrotenberg",
                "avatar": "https://avatars.githubusercontent.com/u/3231?v=4",
                "kind": "user"
            }
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri());
    let user = client.user("joshrotenberg").await.unwrap();

    assert_eq!(user.id, 12345);
    assert_eq!(user.login, "joshrotenberg");
    assert_eq!(user.name.as_deref(), Some("Josh Rotenberg"));
    assert_eq!(user.kind.as_deref(), Some("user"));
}

// ── user_stats ─────────────────────────────────────────────────────────────

#[tokio::test]
async fn user_stats_parses_response() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/users/12345/stats"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "total_downloads": 999999
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri());
    let stats = client.user_stats(12345).await.unwrap();

    assert_eq!(stats.total_downloads, 999999);
}

// ── team ───────────────────────────────────────────────────────────────────

#[tokio::test]
async fn team_parses_response() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/teams/github:rust-lang:libs"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "team": {
                "login": "github:rust-lang:libs",
                "name": "Rust Libraries Team",
                "avatar": null,
                "url": "https://github.com/rust-lang"
            }
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri());
    let team = client.team("github:rust-lang:libs").await.unwrap();

    assert_eq!(team.login, "github:rust-lang:libs");
    assert_eq!(team.name.as_deref(), Some("Rust Libraries Team"));
}

// ── categories ─────────────────────────────────────────────────────────────

const CATEGORIES_JSON: &str = r#"{
    "categories": [
        {
            "category": "Asynchronous",
            "crates_cnt": 3000,
            "slug": "asynchronous",
            "description": "Crates for async programming"
        },
        {
            "category": "Web programming",
            "crates_cnt": 2500,
            "slug": "web-programming",
            "description": "Web frameworks and tools"
        }
    ],
    "meta": { "total": 75 }
}"#;

#[tokio::test]
async fn categories_parses_response() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/categories"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(CATEGORIES_JSON, "application/json"))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri());
    let page = client.categories(None, None).await.unwrap();

    assert_eq!(page.meta.total, 75);
    assert_eq!(page.categories.len(), 2);
    assert_eq!(page.categories[0].category, "Asynchronous");
    assert_eq!(page.categories[0].crates_cnt, 3000);
    assert_eq!(page.categories[0].slug.as_deref(), Some("asynchronous"));
    assert_eq!(page.categories[1].category, "Web programming");
}

// ── category ───────────────────────────────────────────────────────────────

#[tokio::test]
async fn category_parses_response() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/categories/asynchronous"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "category": {
                "category": "Asynchronous",
                "crates_cnt": 3000,
                "slug": "asynchronous",
                "description": "Crates for async programming"
            }
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri());
    let cat = client.category("asynchronous").await.unwrap();

    assert_eq!(cat.category, "Asynchronous");
    assert_eq!(cat.crates_cnt, 3000);
    assert_eq!(
        cat.description.as_deref(),
        Some("Crates for async programming")
    );
}

// ── keywords ───────────────────────────────────────────────────────────────

const KEYWORDS_JSON: &str = r#"{
    "keywords": [
        { "keyword": "serde", "crates_cnt": 5000 },
        { "keyword": "async", "crates_cnt": 3000 }
    ],
    "meta": { "total": 10000 }
}"#;

#[tokio::test]
async fn keywords_parses_response() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/keywords"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(KEYWORDS_JSON, "application/json"))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri());
    let page = client.keywords(None, None).await.unwrap();

    assert_eq!(page.meta.total, 10000);
    assert_eq!(page.keywords.len(), 2);
    assert_eq!(page.keywords[0].keyword, "serde");
    assert_eq!(page.keywords[0].crates_cnt, 5000);
    assert_eq!(page.keywords[1].keyword, "async");
}

// ── keyword ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn keyword_parses_response() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/keywords/serde"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "keyword": {
                "keyword": "serde",
                "crates_cnt": 5000
            }
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri());
    let kw = client.keyword("serde").await.unwrap();

    assert_eq!(kw.keyword, "serde");
    assert_eq!(kw.crates_cnt, 5000);
}

// ── category_slugs ─────────────────────────────────────────────────────────

#[tokio::test]
async fn category_slugs_parses_response() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/category_slugs"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "category_slugs": [
                { "id": "asynchronous", "slug": "asynchronous", "description": "Async crates" },
                { "id": "web-programming", "slug": "web-programming", "description": "Web crates" }
            ]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri());
    let slugs = client.category_slugs().await.unwrap();

    assert_eq!(slugs.len(), 2);
    assert_eq!(slugs[0].id, "asynchronous");
    assert_eq!(slugs[0].slug, "asynchronous");
    assert_eq!(slugs[0].description.as_deref(), Some("Async crates"));
    assert_eq!(slugs[1].slug, "web-programming");
}

// ── site_metadata ──────────────────────────────────────────────────────────

#[tokio::test]
async fn site_metadata_parses_response() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/site_metadata"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "deployed_sha": "abc123def456",
            "commit": "abc123def456"
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri());
    let meta = client.site_metadata().await.unwrap();

    assert_eq!(meta.deployed_sha.as_deref(), Some("abc123def456"));
    assert_eq!(meta.commit.as_deref(), Some("abc123def456"));
}

// ── error mapping ───────────────────────────────────────────────────────────

#[tokio::test]
async fn unauthorized_maps_to_error() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/me"))
        .respond_with(ResponseTemplate::new(401))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri()).with_auth("bad-token");
    let err = client.me().await.unwrap_err();

    assert!(
        matches!(err, super::Error::Unauthorized),
        "expected Unauthorized, got: {err:?}"
    );
}

#[tokio::test]
async fn auth_required_without_token() {
    let server = MockServer::start().await;
    // No mock needed -- the client should fail before making a request.

    let client = test_client(&server.uri()); // no .with_auth()
    let err = client.me().await.unwrap_err();

    assert!(
        matches!(err, super::Error::AuthRequired),
        "expected AuthRequired, got: {err:?}"
    );
}

#[tokio::test]
async fn rate_limited_maps_to_error() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/summary"))
        .respond_with(ResponseTemplate::new(429))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri());
    let err = client.summary().await.unwrap_err();

    assert!(
        matches!(err, super::Error::RateLimited),
        "expected RateLimited, got: {err:?}"
    );
}

#[tokio::test]
async fn forbidden_maps_to_error() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/crates/private-crate"))
        .respond_with(ResponseTemplate::new(403))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri());
    let err = client.get_crate("private-crate").await.unwrap_err();

    assert!(
        matches!(err, super::Error::PermissionDenied),
        "expected PermissionDenied, got: {err:?}"
    );
}

#[tokio::test]
async fn server_error_maps_to_api_error() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/summary"))
        .respond_with(ResponseTemplate::new(500).set_body_string("Internal Server Error"))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri());
    let err = client.summary().await.unwrap_err();

    assert!(
        matches!(err, super::Error::Api { status: 500, .. }),
        "expected Api {{ status: 500 }}, got: {err:?}"
    );
}

// ── auth header ─────────────────────────────────────────────────────────────

#[tokio::test]
async fn auth_header_sent_on_authenticated_request() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/me"))
        .and(header("Authorization", "my-secret-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "user": {
                "id": 99999,
                "login": "testuser",
                "name": "Test User",
                "url": "https://github.com/testuser",
                "avatar": null,
                "kind": "user"
            }
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri()).with_auth("my-secret-token");
    let user = client.me().await.unwrap();

    assert_eq!(user.login, "testuser");
}

// ── update_crate ────────────────────────────────────────────────────────────

#[tokio::test]
async fn update_crate_sends_patch() {
    let server = MockServer::start().await;

    Mock::given(method("PATCH"))
        .and(path("/crates/my-crate"))
        .and(header("Authorization", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(GET_CRATE_JSON, "application/json"))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri()).with_auth("test-token");
    let settings = CrateSettings {
        description: Some("Updated description".into()),
        documentation: None,
        homepage: None,
        repository: None,
    };
    let resp = client.update_crate("my-crate", settings).await.unwrap();

    assert_eq!(resp.crate_data.name, "tower-mcp");
}

// ── delete_crate ────────────────────────────────────────────────────────────

#[tokio::test]
async fn delete_crate_sends_delete() {
    let server = MockServer::start().await;

    Mock::given(method("DELETE"))
        .and(path("/crates/my-crate"))
        .and(header("Authorization", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri()).with_auth("test-token");
    client.delete_crate("my-crate").await.unwrap();
}

// ── follow_crate ────────────────────────────────────────────────────────────

#[tokio::test]
async fn follow_crate_sends_put() {
    let server = MockServer::start().await;

    Mock::given(method("PUT"))
        .and(path("/crates/my-crate/follow"))
        .and(header("Authorization", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri()).with_auth("test-token");
    let resp = client.follow_crate("my-crate").await.unwrap();

    assert!(resp.ok);
}

// ── unfollow_crate ──────────────────────────────────────────────────────────

#[tokio::test]
async fn unfollow_crate_sends_delete() {
    let server = MockServer::start().await;

    Mock::given(method("DELETE"))
        .and(path("/crates/my-crate/follow"))
        .and(header("Authorization", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri()).with_auth("test-token");
    let resp = client.unfollow_crate("my-crate").await.unwrap();

    assert!(resp.ok);
}

// ── is_following ────────────────────────────────────────────────────────────

#[tokio::test]
async fn is_following_returns_bool() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/crates/my-crate/following"))
        .and(header("Authorization", "test-token"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"following": true})),
        )
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri()).with_auth("test-token");
    let following = client.is_following("my-crate").await.unwrap();

    assert!(following);
}

// ── yank_version ────────────────────────────────────────────────────────────

#[tokio::test]
async fn yank_version_sends_delete() {
    let server = MockServer::start().await;

    Mock::given(method("DELETE"))
        .and(path("/crates/my-crate/1.0.0/yank"))
        .and(header("Authorization", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri()).with_auth("test-token");
    let resp = client.yank_version("my-crate", "1.0.0").await.unwrap();

    assert!(resp.ok);
}

// ── unyank_version ──────────────────────────────────────────────────────────

#[tokio::test]
async fn unyank_version_sends_put() {
    let server = MockServer::start().await;

    Mock::given(method("PUT"))
        .and(path("/crates/my-crate/1.0.0/unyank"))
        .and(header("Authorization", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri()).with_auth("test-token");
    let resp = client.unyank_version("my-crate", "1.0.0").await.unwrap();

    assert!(resp.ok);
}

// ── update_version ──────────────────────────────────────────────────────────

#[tokio::test]
async fn update_version_sends_patch() {
    let server = MockServer::start().await;

    Mock::given(method("PATCH"))
        .and(path("/crates/my-crate/1.0.0"))
        .and(header("Authorization", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(VERSION_JSON, "application/json"))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri()).with_auth("test-token");
    let settings = VersionSettings { yanked: Some(true) };
    let version = client
        .update_version("my-crate", "1.0.0", settings)
        .await
        .unwrap();

    assert_eq!(version.num, "0.6.0");
}

// ── add_owners ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn add_owners_sends_put() {
    let server = MockServer::start().await;

    Mock::given(method("PUT"))
        .and(path("/crates/my-crate/owners"))
        .and(header("Authorization", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri()).with_auth("test-token");
    let resp = client
        .add_owners("my-crate", vec!["user1".into()])
        .await
        .unwrap();

    assert!(resp.ok);
}

// ── remove_owners ───────────────────────────────────────────────────────────

#[tokio::test]
async fn remove_owners_sends_delete() {
    let server = MockServer::start().await;

    Mock::given(method("DELETE"))
        .and(path("/crates/my-crate/owners"))
        .and(header("Authorization", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri()).with_auth("test-token");
    let resp = client
        .remove_owners("my-crate", vec!["user1".into()])
        .await
        .unwrap();

    assert!(resp.ok);
}

// ── crate_owner_invitations ─────────────────────────────────────────────────

#[tokio::test]
async fn crate_owner_invitations_returns_list() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/crates/my-crate/owner_invitations"))
        .and(header("Authorization", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "crate_owner_invitations": [{
                "invited_by_username": "owner",
                "crate_name": "my-crate",
                "crate_id": 42,
                "created_at": "2026-02-20T00:00:00.000000Z"
            }]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri()).with_auth("test-token");
    let invitations = client.crate_owner_invitations("my-crate").await.unwrap();

    assert_eq!(invitations.len(), 1);
    assert_eq!(invitations[0].invited_by_username, "owner");
    assert_eq!(invitations[0].crate_name, "my-crate");
    assert_eq!(invitations[0].crate_id, 42);
}

// ── my_owner_invitations ────────────────────────────────────────────────────

#[tokio::test]
async fn my_owner_invitations_returns_list() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/me/crate_owner_invitations"))
        .and(header("Authorization", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "crate_owner_invitations": [{
                "invited_by_username": "someone",
                "crate_name": "cool-crate",
                "crate_id": 99,
                "created_at": "2026-02-21T00:00:00.000000Z"
            }]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri()).with_auth("test-token");
    let invitations = client.my_owner_invitations().await.unwrap();

    assert_eq!(invitations.len(), 1);
    assert_eq!(invitations[0].crate_name, "cool-crate");
    assert_eq!(invitations[0].crate_id, 99);
}

// ── handle_owner_invitation ─────────────────────────────────────────────────

#[tokio::test]
async fn handle_owner_invitation_sends_put() {
    let server = MockServer::start().await;

    Mock::given(method("PUT"))
        .and(path("/me/crate_owner_invitations/42"))
        .and(header("Authorization", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri()).with_auth("test-token");
    let resp = client.handle_owner_invitation(42, true).await.unwrap();

    assert!(resp.ok);
}

// ── accept_invitation_by_token ──────────────────────────────────────────────

#[tokio::test]
async fn accept_invitation_by_token_sends_put() {
    let server = MockServer::start().await;

    Mock::given(method("PUT"))
        .and(path("/me/crate_owner_invitations/accept/abc123"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "crate_owner_invitation": {
                "accepted": true,
                "crate_id": 42
            }
        })))
        .expect(1)
        .mount(&server)
        .await;

    // No auth required for token-based acceptance.
    let client = test_client(&server.uri());
    let crate_id = client.accept_invitation_by_token("abc123").await.unwrap();

    assert_eq!(crate_id, 42);
}

// ── update_user ─────────────────────────────────────────────────────────────

#[tokio::test]
async fn update_user_sends_put() {
    let server = MockServer::start().await;

    Mock::given(method("PUT"))
        .and(path("/users/12345"))
        .and(header("Authorization", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri()).with_auth("test-token");
    client
        .update_user(12345, Some("test@example.com".into()))
        .await
        .unwrap();
}

// ── my_updates ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn my_updates_returns_versions() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/me/updates"))
        .and(header("Authorization", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "versions": [{
                "num": "1.0.0",
                "yanked": false,
                "created_at": "2026-02-20T00:00:00.000000Z",
                "downloads": 100
            }],
            "meta": { "more": false }
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri()).with_auth("test-token");
    let (versions, more) = client.my_updates(None, None).await.unwrap();

    assert_eq!(versions.len(), 1);
    assert_eq!(versions[0].num, "1.0.0");
    assert!(!more);
}

// ── list_tokens ─────────────────────────────────────────────────────────────

#[tokio::test]
async fn list_tokens_returns_list() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/me/tokens"))
        .and(header("Authorization", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "api_tokens": [{
                "id": 1,
                "name": "ci-token",
                "created_at": "2026-01-01T00:00:00.000000Z"
            }]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri()).with_auth("test-token");
    let tokens = client.list_tokens().await.unwrap();

    assert_eq!(tokens.len(), 1);
    assert_eq!(tokens[0].id, 1);
    assert_eq!(tokens[0].name, "ci-token");
}

// ── create_token ────────────────────────────────────────────────────────────

#[tokio::test]
async fn create_token_sends_put() {
    let server = MockServer::start().await;

    Mock::given(method("PUT"))
        .and(path("/me/tokens"))
        .and(header("Authorization", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "api_token": {
                "id": 2,
                "name": "new-token",
                "created_at": "2026-02-22T00:00:00.000000Z"
            }
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri()).with_auth("test-token");
    let token = client.create_token("new-token", None, None).await.unwrap();

    assert_eq!(token.id, 2);
    assert_eq!(token.name, "new-token");
}

// ── get_token ───────────────────────────────────────────────────────────────

#[tokio::test]
async fn get_token_returns_token() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/me/tokens/1"))
        .and(header("Authorization", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "api_token": {
                "id": 1,
                "name": "ci-token",
                "created_at": "2026-01-01T00:00:00.000000Z"
            }
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri()).with_auth("test-token");
    let token = client.get_token(1).await.unwrap();

    assert_eq!(token.id, 1);
    assert_eq!(token.name, "ci-token");
}

// ── revoke_token ────────────────────────────────────────────────────────────

#[tokio::test]
async fn revoke_token_sends_delete() {
    let server = MockServer::start().await;

    Mock::given(method("DELETE"))
        .and(path("/me/tokens/1"))
        .and(header("Authorization", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri()).with_auth("test-token");
    client.revoke_token(1).await.unwrap();
}

// ── revoke_current_token ────────────────────────────────────────────────────

#[tokio::test]
async fn revoke_current_token_sends_delete() {
    let server = MockServer::start().await;

    Mock::given(method("DELETE"))
        .and(path("/tokens/current"))
        .and(header("Authorization", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri()).with_auth("test-token");
    client.revoke_current_token().await.unwrap();
}

// ── list_github_configs ─────────────────────────────────────────────────────

#[tokio::test]
async fn list_github_configs_returns_list() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/trusted_publishing/github_configs"))
        .and(header("Authorization", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "github_configs": [{
                "id": 1,
                "crate_name": "my-crate",
                "repository_owner": "myorg",
                "repository_name": "my-crate",
                "workflow_filename": "release.yml",
                "environment": null,
                "created_at": "2026-02-01T00:00:00.000000Z"
            }]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri()).with_auth("test-token");
    let configs = client.list_github_configs().await.unwrap();

    assert_eq!(configs.len(), 1);
    assert_eq!(configs[0].id, 1);
    assert_eq!(configs[0].crate_name, "my-crate");
    assert_eq!(configs[0].repository_owner, "myorg");
    assert_eq!(configs[0].workflow_filename.as_deref(), Some("release.yml"));
}

// ── create_github_config ────────────────────────────────────────────────────

#[tokio::test]
async fn create_github_config_sends_post() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/trusted_publishing/github_configs"))
        .and(header("Authorization", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "github_config": {
                "id": 2,
                "crate_name": "my-crate",
                "repository_owner": "myorg",
                "repository_name": "my-crate",
                "workflow_filename": "publish.yml",
                "environment": null,
                "created_at": "2026-02-22T00:00:00.000000Z"
            }
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri()).with_auth("test-token");
    let config = NewGitHubConfig {
        crate_name: "my-crate".into(),
        repository_owner: "myorg".into(),
        repository_name: "my-crate".into(),
        workflow_filename: Some("publish.yml".into()),
        environment: None,
    };
    let result = client.create_github_config(config).await.unwrap();

    assert_eq!(result.id, 2);
    assert_eq!(result.crate_name, "my-crate");
}

// ── delete_github_config ────────────────────────────────────────────────────

#[tokio::test]
async fn delete_github_config_sends_delete() {
    let server = MockServer::start().await;

    Mock::given(method("DELETE"))
        .and(path("/trusted_publishing/github_configs/1"))
        .and(header("Authorization", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri()).with_auth("test-token");
    client.delete_github_config(1).await.unwrap();
}

// ── list_gitlab_configs ─────────────────────────────────────────────────────

#[tokio::test]
async fn list_gitlab_configs_returns_list() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/trusted_publishing/gitlab_configs"))
        .and(header("Authorization", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "gitlab_configs": [{
                "id": 1,
                "crate_name": "my-crate",
                "project_path": "myorg/my-crate",
                "environment": null,
                "created_at": "2026-02-01T00:00:00.000000Z"
            }]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri()).with_auth("test-token");
    let configs = client.list_gitlab_configs().await.unwrap();

    assert_eq!(configs.len(), 1);
    assert_eq!(configs[0].id, 1);
    assert_eq!(configs[0].crate_name, "my-crate");
    assert_eq!(configs[0].project_path, "myorg/my-crate");
}

// ── create_gitlab_config ────────────────────────────────────────────────────

#[tokio::test]
async fn create_gitlab_config_sends_post() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/trusted_publishing/gitlab_configs"))
        .and(header("Authorization", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "gitlab_config": {
                "id": 2,
                "crate_name": "my-crate",
                "project_path": "myorg/my-crate",
                "environment": null,
                "created_at": "2026-02-22T00:00:00.000000Z"
            }
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri()).with_auth("test-token");
    let config = NewGitLabConfig {
        crate_name: "my-crate".into(),
        project_path: "myorg/my-crate".into(),
        environment: None,
    };
    let result = client.create_gitlab_config(config).await.unwrap();

    assert_eq!(result.id, 2);
    assert_eq!(result.crate_name, "my-crate");
}

// ── delete_gitlab_config ────────────────────────────────────────────────────

#[tokio::test]
async fn delete_gitlab_config_sends_delete() {
    let server = MockServer::start().await;

    Mock::given(method("DELETE"))
        .and(path("/trusted_publishing/gitlab_configs/1"))
        .and(header("Authorization", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri()).with_auth("test-token");
    client.delete_gitlab_config(1).await.unwrap();
}

// ── exchange_oidc_token ─────────────────────────────────────────────────────

#[tokio::test]
async fn exchange_oidc_token_sends_post() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/trusted_publishing/tokens"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "token": "cio-publish-token-abc"
        })))
        .expect(1)
        .mount(&server)
        .await;

    // No auth required -- the OIDC JWT is in the request body.
    let client = test_client(&server.uri());
    let token = client.exchange_oidc_token("my-jwt").await.unwrap();

    assert_eq!(token, "cio-publish-token-abc");
}

// ── revoke_trusted_token ────────────────────────────────────────────────────

#[tokio::test]
async fn revoke_trusted_token_sends_delete() {
    let server = MockServer::start().await;

    // Authed by the temporary token itself, NOT the client's stored API token.
    Mock::given(method("DELETE"))
        .and(path("/trusted_publishing/tokens"))
        .and(header("Authorization", "temp-trustpub-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri()).with_auth("regular-api-token");
    client
        .revoke_trusted_token("temp-trustpub-token")
        .await
        .unwrap();
}

// ── retry ────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn retry_succeeds_after_transient_500() {
    let server = MockServer::start().await;

    // Success response (lowest priority — matched after the 500 is consumed).
    Mock::given(method("GET"))
        .and(path("/summary"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(SUMMARY_JSON, "application/json"))
        .mount(&server)
        .await;

    // 500 on first attempt only (highest priority — matched first).
    Mock::given(method("GET"))
        .and(path("/summary"))
        .respond_with(ResponseTemplate::new(500).set_body_string("Internal Server Error"))
        .up_to_n_times(1)
        .mount(&server)
        .await;

    let client = test_retry_client(&server.uri());
    let summary = client.summary().await.unwrap();

    assert_eq!(summary.num_crates, 180000);
}

#[tokio::test]
async fn retry_succeeds_after_429() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/summary"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(SUMMARY_JSON, "application/json"))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/summary"))
        .respond_with(ResponseTemplate::new(429))
        .up_to_n_times(1)
        .mount(&server)
        .await;

    let client = test_retry_client(&server.uri());
    let summary = client.summary().await.unwrap();

    assert_eq!(summary.num_crates, 180000);
}

#[tokio::test]
async fn gives_up_after_max_retries() {
    let server = MockServer::start().await;

    // Always returns 500 — client should exhaust retries and surface the error.
    Mock::given(method("GET"))
        .and(path("/summary"))
        .respond_with(ResponseTemplate::new(500).set_body_string("Internal Server Error"))
        .mount(&server)
        .await;

    let client = test_retry_client(&server.uri());
    let err = client.summary().await.unwrap_err();

    assert!(
        matches!(err, super::Error::Api { status: 500, .. }),
        "expected Api {{ status: 500 }}, got: {err:?}"
    );
}

#[tokio::test]
async fn no_retry_on_404() {
    let server = MockServer::start().await;

    // 404 should not be retried — mock expects exactly one call.
    Mock::given(method("GET"))
        .and(path("/crates/nonexistent"))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_retry_client(&server.uri());
    let err = client.get_crate("nonexistent").await.unwrap_err();

    assert!(
        matches!(err, super::Error::NotFound(_)),
        "expected NotFound, got: {err:?}"
    );
}

// ── publish ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn publish_sends_binary_body() {
    let server = MockServer::start().await;

    Mock::given(method("PUT"))
        .and(path("/crates/new"))
        .and(header("Authorization", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "warnings": {
                "invalid_categories": [],
                "invalid_badges": [],
                "other": []
            }
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = test_client(&server.uri()).with_auth("test-token");
    let metadata = PublishMetadata {
        name: "my-crate".into(),
        version: "0.1.0".into(),
        deps: vec![],
        description: Some("A test crate".into()),
        license: Some("MIT".into()),
        license_file: None,
        repository: None,
        homepage: None,
        documentation: None,
        keywords: vec![],
        categories: vec![],
        readme: None,
        readme_file: None,
        rust_version: None,
    };
    let tarball = b"fake-tarball-data";
    let warnings = client.publish(&metadata, tarball).await.unwrap();

    assert!(warnings.invalid_categories.is_empty());
    assert!(warnings.invalid_badges.is_empty());
    assert!(warnings.other.is_empty());
}

// ── input validation (#203) ────────────────────────────────────────────────

/// Crate-name arguments docs.rs saw in its logs, in #203.
const PROBE_NAMES: &[&str] = &[
    "../../../etc/passwd",
    "..%2f..%2f..%2fetc%2fpasswd",
    "%2e%2e%2f%2e%2e%2f%2e%2e%2fetc%2fpasswd",
    "....//....//etc/passwd",
    "~/.ssh/id_rsa",
    "BEGIN RSA PRIVATE KEY",
    "async (page) => { return 'cap_probe_ok'; }",
    "/proc/self/environ",
    "",
];

fn assert_invalid_input<T: std::fmt::Debug>(result: Result<T, Error>, arg: &str) {
    match result {
        Err(Error::InvalidInput(_)) => {}
        other => panic!("{arg:?}: expected InvalidInput, got {other:?}"),
    }
}

#[tokio::test]
async fn invalid_crate_names_make_no_request() {
    let server = MockServer::start().await;
    let client = test_client(&server.uri());

    for name in PROBE_NAMES {
        assert_invalid_input(client.get_crate(name).await, name);
        assert_invalid_input(client.crate_downloads(name).await, name);
        assert_invalid_input(client.crate_reverse_dependencies(name).await, name);
        assert_invalid_input(client.crate_versions(name, None, None).await, name);
        assert_invalid_input(client.crate_owners(name).await, name);
        assert_invalid_input(client.crate_version(name, "1.0.0").await, name);
        assert_invalid_input(client.crate_readme(name, "1.0.0").await, name);
        assert_invalid_input(client.crate_dependencies(name, "1.0.0").await, name);
        assert_invalid_input(client.fetch_changelog(name).await.map(|_| ()), name);
    }

    assert_eq!(server.received_requests().await.unwrap().len(), 0);
}

#[tokio::test]
async fn invalid_versions_make_no_request() {
    let server = MockServer::start().await;
    let client = test_client(&server.uri());

    for version in ["latest", "../../../etc/passwd", "1.0.0/../../me", "", "^1"] {
        assert_invalid_input(client.crate_version("serde", version).await, version);
        assert_invalid_input(client.crate_readme("serde", version).await, version);
        assert_invalid_input(client.version_downloads("serde", version).await, version);
        assert_invalid_input(client.crate_authors("serde", version).await, version);
    }

    assert_eq!(server.received_requests().await.unwrap().len(), 0);
}

#[tokio::test]
async fn invalid_input_error_names_the_rule() {
    let server = MockServer::start().await;
    let client = test_client(&server.uri());

    let err = client.get_crate("../etc/passwd").await.unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("invalid crate name"), "{msg}");
    assert!(msg.contains("must start with an ASCII letter"), "{msg}");
}

#[tokio::test]
async fn free_form_segments_are_percent_encoded() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/keywords/..%2F..%2Fme"))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&server)
        .await;
    let client = test_client(&server.uri());

    // Encoded, the value stays inside /keywords/ and cannot reach /me.
    let err = client.keyword("../../me").await.unwrap_err();
    assert!(matches!(err, Error::NotFound(_)), "{err:?}");

    // A bare dot segment is rejected outright, since URL parsers resolve it
    // even when percent-encoded.
    assert_invalid_input(client.keyword("..").await, "..");
    assert_invalid_input(client.category(".").await, ".");
    assert_invalid_input(client.user("").await, "");

    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn version_build_metadata_reaches_the_server() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/crates/serde/1.0.0+build.1/readme"))
        .respond_with(ResponseTemplate::new(200).set_body_string("readme"))
        .expect(1)
        .mount(&server)
        .await;
    let client = test_client(&server.uri());

    assert_eq!(
        client.crate_readme("serde", "1.0.0+build.1").await.unwrap(),
        "readme"
    );
}

#[tokio::test]
async fn api_error_body_is_capped() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/crates/serde"))
        .respond_with(ResponseTemplate::new(400).set_body_string("x".repeat(1024 * 1024)))
        .mount(&server)
        .await;
    let client = test_client(&server.uri());

    match client.get_crate("serde").await.unwrap_err() {
        Error::Api { status, message } => {
            assert_eq!(status, 400);
            assert!(
                message.len() <= super::MAX_ERROR_BODY_BYTES + 32,
                "{}",
                message.len()
            );
            assert!(message.ends_with("(truncated)"));
        }
        other => panic!("expected Api, got {other:?}"),
    }
}

#[tokio::test]
async fn short_api_error_body_is_kept_whole() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/crates/serde"))
        .respond_with(ResponseTemplate::new(400).set_body_string("bad request"))
        .mount(&server)
        .await;
    let client = test_client(&server.uri());

    match client.get_crate("serde").await.unwrap_err() {
        Error::Api { message, .. } => assert_eq!(message, "bad request"),
        other => panic!("expected Api, got {other:?}"),
    }
}

#[tokio::test]
async fn out_of_range_paging_is_clamped_before_sending() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/keywords"))
        .and(query_param("page", "1"))
        .and(query_param("per_page", "100"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string(r#"{"keywords":[],"meta":{"total":0}}"#),
        )
        .expect(1)
        .mount(&server)
        .await;
    let client = test_client(&server.uri());

    client.keywords(Some(0), Some(1_000_000)).await.unwrap();
}

#[tokio::test]
async fn overlong_search_query_makes_no_request() {
    let server = MockServer::start().await;
    let client = test_client(&server.uri());

    let query = super::CratesQuery::builder()
        .search(&"a".repeat(10_000))
        .build();
    assert_invalid_input(client.crates(query).await, "long query");
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
}

// ── JSON response size bound (#209) ────────────────────────────────────────

/// The JSON endpoints were the only unbounded reads left: `get_text` has
/// been capped since #204 and docs.rs bodies have their own limit, but a
/// JSON body went straight into `resp.json()`.
#[tokio::test]
async fn get_crate_rejects_an_oversized_json_response() {
    let server = MockServer::start().await;
    // One byte over the 32 MiB JSON cap. wiremock sends a Content-Length, so
    // this is refused before any of the body is read.
    let big = "a".repeat(32 * 1024 * 1024 + 1);

    Mock::given(method("GET"))
        .and(path("/crates/huge"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(big, "application/json"))
        .mount(&server)
        .await;

    let client = test_client(&server.uri());
    let err = client.get_crate("huge").await.unwrap_err();

    match err {
        Error::ResponseTooLarge { path, size, limit } => {
            assert_eq!(path, "/crates/huge");
            assert_eq!(limit, 32 * 1024 * 1024);
            assert!(size > limit, "size {size} should exceed limit {limit}");
        }
        other => panic!("expected ResponseTooLarge, got {other:?}"),
    }
}

/// The limit is set from measurement, not taste. If a future change tightens
/// it toward real traffic, this fails and says why.
#[test]
fn the_json_limit_clears_the_largest_real_response() {
    // Largest crates.io JSON response measured 2026-12-03: syn's version
    // list, 590 KB. See MAX_JSON_RESPONSE_BYTES.
    const LARGEST_OBSERVED: u64 = 590 * 1024;
    assert!(
        super::MAX_JSON_RESPONSE_BYTES > LARGEST_OBSERVED * 50,
        "the JSON cap must stay far above real traffic, not near it"
    );
}

/// A body exactly at the limit is served, not refused. The two bounds run
/// off the same comparison, so this pins the boundary for both.
#[tokio::test]
async fn a_body_exactly_at_the_limit_is_accepted() {
    let server = MockServer::start().await;
    let body = "a".repeat(1024);

    Mock::given(method("GET"))
        .and(path("/exact"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body.clone(), "text/plain"))
        .mount(&server)
        .await;

    let resp = reqwest::get(format!("{}/exact", server.uri()))
        .await
        .unwrap();
    let read = super::read_bounded(resp, "/exact", 1024).await.unwrap();

    assert_eq!(read.len(), 1024);
}

/// One byte over is refused, with the declared size reported.
#[tokio::test]
async fn a_body_one_byte_over_the_limit_is_refused() {
    let server = MockServer::start().await;
    let body = "a".repeat(1025);

    Mock::given(method("GET"))
        .and(path("/over"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/plain"))
        .mount(&server)
        .await;

    let resp = reqwest::get(format!("{}/over", server.uri()))
        .await
        .unwrap();
    let err = super::read_bounded(resp, "/over", 1024).await.unwrap_err();

    match err {
        Error::ResponseTooLarge { size, limit, .. } => {
            assert_eq!(limit, 1024);
            assert_eq!(size, 1025);
        }
        other => panic!("expected ResponseTooLarge, got {other:?}"),
    }
}
