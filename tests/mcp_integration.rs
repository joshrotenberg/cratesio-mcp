#![cfg(feature = "mcp")]
//! MCP integration tests using tower-mcp's TestClient + wiremock.
//!
//! These tests exercise the full JSON-RPC pipeline: client request -> router ->
//! tool/resource/prompt handler -> wiremock mock -> formatted response.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::{body::Body, http::HeaderName, http::Request};
use cratesio_mcp::middleware::{
    ClientKey, ClientThrottleConfig, ClientThrottleLayer, FLY_CLIENT_IP_HEADER, GlobalLimitStack,
    client_key, global_limits, global_limits_unshared, response_cache, response_cache_stack,
};
use cratesio_mcp::{prompts, resources, state::AppState, tools};
use serde_json::json;
use tower::ServiceBuilder;
use tower::ServiceExt;
use tower_mcp::{
    HttpTransport, McpRouter, TestClient,
    protocol::{CacheScope, DeprecationInfo},
};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

// ── Helpers ────────────────────────────────────────────────────────────────

fn test_state(server: &MockServer) -> Arc<AppState> {
    Arc::new(AppState::with_base_url(&server.uri()).expect("failed to create test state"))
}

fn test_router(state: Arc<AppState>) -> McpRouter {
    McpRouter::new()
        .server_info("cratesio-mcp", "0.1.0")
        .list_ttl(3_600_000)
        .cache_scope(CacheScope::Public)
        .logging_deprecated(DeprecationInfo {
            since: Some("2026-07-28".to_string()),
            message: Some("Use stderr or OpenTelemetry-compatible tracing.".to_string()),
            remove_in: None,
            replacement: Some("stderr or OpenTelemetry".to_string()),
        })
        .tool(tools::search::build(state.clone()))
        .tool(tools::info::build(state.clone()))
        .tool(tools::versions::build(state.clone()))
        .tool(tools::dependencies::build(state.clone()))
        .tool(tools::reverse_deps::build(state.clone()))
        .tool(tools::downloads::build(state.clone()))
        .tool(tools::owners::build(state.clone()))
        .tool(tools::summary::build(state.clone()))
        .tool(tools::authors::build(state.clone()))
        .tool(tools::user::build(state.clone()))
        .tool(tools::readme::build(state.clone()))
        .tool(tools::categories::build(state.clone()))
        .tool(tools::keywords::build(state.clone()))
        .tool(tools::version_downloads::build(state.clone()))
        .tool(tools::version_detail::build(state.clone()))
        .tool(tools::category::build(state.clone()))
        .tool(tools::keyword_detail::build(state.clone()))
        .tool(tools::features::build(state.clone()))
        .tool(tools::user_stats::build(state.clone()))
        .tool(tools::compare::build(state.clone()))
        .tool(tools::dependency_tree::build(state.clone()))
        .tool(tools::health_check::build(state.clone()))
        .tool(tools::changelog::build(state.clone()))
        .tool(tools::alternatives::build(state.clone()))
        .tool(tools::release_timeline::build(state.clone()))
        .tool(tools::crate_docs::build(state.clone()))
        .tool(tools::doc_item::build(state.clone()))
        .tool(tools::search_docs::build(state.clone()))
        .tool(tools::audit::build(state.clone()))
        .resource_template(resources::crate_info::build(state.clone()))
        .resource_template(resources::readme::build(state.clone()))
        .resource_template(resources::docs::build(state.clone()))
        .prompt(prompts::analyze::build())
        .prompt(prompts::compare::build())
}

async fn initialized_client(server: &MockServer) -> TestClient {
    let state = test_state(server);
    let router = test_router(state);
    let mut client = TestClient::from_router(router);
    client.initialize().await;
    client
}

// ── Mock JSON constants ────────────────────────────────────────────────────

const GET_CRATE_JSON: &str = r#"{
    "crate": {
        "name": "tower-mcp",
        "updated_at": "2026-02-11T13:21:51.089324Z",
        "keywords": ["ai", "mcp"],
        "categories": ["asynchronous"],
        "created_at": "2026-01-28T16:29:05.281129Z",
        "downloads": 1721,
        "recent_downloads": 1721,
        "max_version": "0.6.0",
        "max_stable_version": "0.6.0",
        "description": "Tower-native MCP implementation",
        "homepage": null,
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
            "rust_version": "1.90"
        },
        {
            "num": "0.5.0",
            "yanked": false,
            "created_at": "2026-02-06T01:00:00.000000Z",
            "downloads": 502,
            "license": "MIT OR Apache-2.0"
        }
    ]
}"#;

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
        }
    ],
    "meta": { "total": 1 }
}"#;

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

const DOWNLOADS_JSON: &str = r#"{
    "version_downloads": [
        { "version": 100, "downloads": 50, "date": "2026-02-20" },
        { "version": 100, "downloads": 42, "date": "2026-02-21" }
    ]
}"#;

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
            "crate_id": "wiremock",
            "req": "^0.6",
            "kind": "dev",
            "optional": false,
            "version_id": 100
        }
    ]
}"#;

const REVERSE_DEPS_JSON: &str = r#"{
    "dependencies": [
        {
            "crate_id": "tower-mcp",
            "req": "^0.6",
            "kind": "normal",
            "optional": false,
            "version_id": 200
        }
    ],
    "versions": [
        { "id": 200, "crate": "cratesio-mcp", "num": "0.1.0" }
    ],
    "meta": { "total": 1 }
}"#;

const AUTHORS_JSON: &str = r#"{
    "meta": {
        "names": ["Josh Rotenberg <josh@example.com>"]
    }
}"#;

const VERSION_DOWNLOADS_JSON: &str = r#"{
    "version_downloads": [
        { "version": 100, "downloads": 30, "date": "2026-02-20" },
        { "version": 100, "downloads": 25, "date": "2026-02-21" }
    ]
}"#;

const VERSION_JSON: &str = r#"{
    "version": {
        "num": "0.6.0",
        "yanked": false,
        "created_at": "2026-02-11T13:21:51.089324Z",
        "downloads": 119,
        "license": "MIT OR Apache-2.0",
        "rust_version": "1.90"
    }
}"#;

const CATEGORIES_JSON: &str = r#"{
    "categories": [
        {
            "category": "Asynchronous",
            "crates_cnt": 3000,
            "slug": "asynchronous",
            "description": "Crates for async programming"
        }
    ],
    "meta": { "total": 75 }
}"#;

const KEYWORDS_JSON: &str = r#"{
    "keywords": [
        { "keyword": "serde", "crates_cnt": 5000 },
        { "keyword": "async", "crates_cnt": 3000 }
    ],
    "meta": { "total": 10000 }
}"#;

// ── Helper to mount common mocks ──────────────────────────────────────────

/// Mount the GET /crates/tower-mcp mock (used by many tools).
async fn mount_get_crate(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/crates/tower-mcp"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(GET_CRATE_JSON, "application/json"))
        .mount(server)
        .await;
}

// ── Discovery tests ────────────────────────────────────────────────────────

#[tokio::test]
async fn list_tools_returns_all_29_with_safe_annotations() {
    let server = MockServer::start().await;
    let mut client = initialized_client(&server).await;

    let tools = client.list_tools().await;

    assert_eq!(tools.len(), 29);
    let names: Vec<&str> = tools
        .iter()
        .filter_map(|t| t.get("name").and_then(|n| n.as_str()))
        .collect();
    assert!(names.contains(&"search_crates"));
    assert!(names.contains(&"get_crate_info"));
    assert!(names.contains(&"get_crate_versions"));
    assert!(names.contains(&"get_dependencies"));
    assert!(names.contains(&"get_reverse_dependencies"));
    assert!(names.contains(&"get_downloads"));
    assert!(names.contains(&"get_owners"));
    assert!(names.contains(&"get_summary"));
    assert!(names.contains(&"get_crate_authors"));
    assert!(names.contains(&"get_user"));
    assert!(names.contains(&"get_crate_readme"));
    assert!(names.contains(&"get_categories"));
    assert!(names.contains(&"get_keywords"));
    assert!(names.contains(&"get_version_downloads"));
    assert!(names.contains(&"get_crate_version"));
    assert!(names.contains(&"get_category"));
    assert!(names.contains(&"get_keyword"));
    assert!(names.contains(&"get_crate_features"));
    assert!(names.contains(&"get_user_stats"));
    assert!(names.contains(&"compare_crates"));
    assert!(names.contains(&"get_dependency_tree"));
    assert!(names.contains(&"get_crate_health"));
    assert!(names.contains(&"get_crate_changelog"));
    assert!(names.contains(&"get_alternatives"));
    assert!(names.contains(&"get_release_timeline"));
    assert!(names.contains(&"get_crate_docs"));
    assert!(names.contains(&"get_doc_item"));
    assert!(names.contains(&"search_docs"));
    assert!(names.contains(&"audit_dependencies"));

    for tool in tools {
        let output_schema = tool
            .get("outputSchema")
            .unwrap_or_else(|| panic!("{} is missing outputSchema", tool["name"]));
        jsonschema::validator_for(output_schema).unwrap_or_else(|error| {
            panic!("{} has an invalid outputSchema: {error}", tool["name"])
        });

        let annotations = tool
            .get("annotations")
            .unwrap_or_else(|| panic!("{} is missing annotations", tool["name"]));
        assert_eq!(annotations["readOnlyHint"], true, "{}", tool["name"]);
        assert_eq!(annotations["destructiveHint"], false, "{}", tool["name"]);
        assert_eq!(annotations["idempotentHint"], true, "{}", tool["name"]);
    }
}

#[tokio::test]
async fn list_results_include_public_cache_hints() {
    let server = MockServer::start().await;
    let mut client = initialized_client(&server).await;

    let result = client.send_request("tools/list", None).await;

    assert_eq!(result["ttlMs"], 3_600_000);
    assert_eq!(result["cacheScope"], "public");
}

#[tokio::test]
async fn final_protocol_discovery_is_enabled_without_a_session() {
    let server = MockServer::start().await;
    let router = test_router(test_state(&server));
    let (app, handle) = HttpTransport::new(router)
        .disable_origin_validation()
        .into_router_with_handle();

    let request = Request::builder()
        .method("POST")
        .uri("/")
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .header("MCP-Protocol-Version", "2026-07-28")
        .header("Mcp-Method", "server/discover")
        .body(Body::from(
            r#"{"jsonrpc":"2.0","id":1,"method":"server/discover","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientInfo":{"name":"cratesio-mcp-test","version":"1.0.0"},"io.modelcontextprotocol/clientCapabilities":{}}}}"#,
        ))
        .unwrap();

    let response = app.clone().oneshot(request).await.unwrap();
    assert!(response.status().is_success());
    assert_eq!(response.headers()["mcp-protocol-version"], "2026-07-28");
    assert!(response.headers().get("mcp-session-id").is_none());

    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let versions = response["result"]["supportedVersions"]
        .as_array()
        .expect("supportedVersions should be an array");
    assert!(versions.iter().any(|version| version == "2026-07-28"));
    assert_eq!(response["result"]["resultType"], "complete");
    assert_eq!(
        response["result"]["capabilities"]["logging"]["deprecated"]["since"],
        "2026-07-28"
    );

    let request = Request::builder()
        .method("POST")
        .uri("/")
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .header("MCP-Protocol-Version", "2026-07-28")
        .header("Mcp-Method", "tools/list")
        .body(Body::from(
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientInfo":{"name":"cratesio-mcp-test","version":"1.0.0"},"io.modelcontextprotocol/clientCapabilities":{}}}}"#,
        ))
        .unwrap();

    let response = app.oneshot(request).await.unwrap();
    assert!(response.status().is_success());
    assert!(response.headers().get("mcp-session-id").is_none());
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(response["result"]["resultType"], "complete");
    assert_eq!(response["result"]["ttlMs"], 3_600_000);
    assert_eq!(response["result"]["cacheScope"], "public");
    assert_eq!(response["result"]["tools"].as_array().unwrap().len(), 29);

    assert_eq!(handle.session_count().await, 0);
}

#[tokio::test]
async fn list_resources_is_empty_without_static_resources() {
    let server = MockServer::start().await;
    let mut client = initialized_client(&server).await;

    let resources = client.list_resources().await;

    assert!(resources.is_empty());
}

#[tokio::test]
async fn list_resource_templates_returns_crate_info() {
    let server = MockServer::start().await;
    let mut client = initialized_client(&server).await;

    let result = client.send_request("resources/templates/list", None).await;
    let templates = result
        .get("resourceTemplates")
        .and_then(|v| v.as_array())
        .expect("expected resourceTemplates array");

    assert_eq!(templates.len(), 3);
    let uris: Vec<&str> = templates
        .iter()
        .filter_map(|t| t.get("uriTemplate").and_then(|u| u.as_str()))
        .collect();
    assert!(uris.contains(&"crates://{name}/info"));
    assert!(uris.contains(&"crates://{name}/readme"));
    assert!(uris.contains(&"crates://{name}/docs"));
}

#[tokio::test]
async fn list_prompts_returns_both() {
    let server = MockServer::start().await;
    let mut client = initialized_client(&server).await;

    let prompts = client.list_prompts().await;

    assert_eq!(prompts.len(), 2);
    let names: Vec<&str> = prompts
        .iter()
        .filter_map(|p| p.get("name").and_then(|n| n.as_str()))
        .collect();
    assert!(names.contains(&"analyze_crate"));
    assert!(names.contains(&"compare_crates_analysis"));
}

// ── Tool tests ─────────────────────────────────────────────────────────────

#[tokio::test]
async fn tool_search_crates() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/crates"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(SEARCH_JSON, "application/json"))
        .expect(1)
        .mount(&server)
        .await;

    let mut client = initialized_client(&server).await;
    let tools = client.list_tools().await;
    let search_schema = tools
        .iter()
        .find(|tool| tool["name"] == "search_crates")
        .and_then(|tool| tool.get("outputSchema"))
        .expect("search_crates outputSchema");
    let result = client
        .call_tool("search_crates", json!({"query": "mcp"}))
        .await;

    assert!(!result.is_error);
    assert!(result.structured_content.is_some());
    let structured = result
        .structured_content
        .as_ref()
        .expect("search_crates structuredContent");
    let validator = jsonschema::validator_for(search_schema).expect("valid search output schema");
    assert!(
        validator.is_valid(structured),
        "structuredContent did not match outputSchema: {structured}"
    );
    assert_eq!(structured["meta"]["total"], 1);
    assert_eq!(structured["crates"][0]["name"], "tower-mcp");
    let text = result.all_text();
    assert!(text.contains("tower-mcp"));
    assert!(text.contains("Found 1 crates"));
}

#[tokio::test]
async fn tool_get_crate_info() {
    let server = MockServer::start().await;
    mount_get_crate(&server).await;

    let mut client = initialized_client(&server).await;
    let result = client
        .call_tool("get_crate_info", json!({"name": "tower-mcp"}))
        .await;

    assert!(!result.is_error);
    assert!(result.structured_content.is_some());
    let text = result.all_text();
    assert!(text.contains("# tower-mcp"));
    assert!(text.contains("Tower-native MCP implementation"));
    assert!(text.contains("0.6.0"));
}

#[tokio::test]
async fn tool_get_crate_versions() {
    let server = MockServer::start().await;
    mount_get_crate(&server).await;

    let mut client = initialized_client(&server).await;
    let result = client
        .call_tool("get_crate_versions", json!({"name": "tower-mcp"}))
        .await;

    assert!(!result.is_error);
    assert!(result.structured_content.is_some());
    let text = result.all_text();
    assert!(text.contains("Version History"));
    assert!(text.contains("v0.6.0"));
    assert!(text.contains("v0.5.0"));
}

#[tokio::test]
async fn tool_get_dependencies() {
    let server = MockServer::start().await;
    mount_get_crate(&server).await;

    Mock::given(method("GET"))
        .and(path("/crates/tower-mcp/0.6.0/dependencies"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(DEPENDENCIES_JSON, "application/json"),
        )
        .expect(1)
        .mount(&server)
        .await;

    let mut client = initialized_client(&server).await;
    let result = client
        .call_tool("get_dependencies", json!({"name": "tower-mcp"}))
        .await;

    assert!(!result.is_error);
    assert!(result.structured_content.is_some());
    let text = result.all_text();
    assert!(text.contains("Dependencies"));
    assert!(text.contains("tokio"));
}

#[tokio::test]
async fn tool_get_reverse_dependencies() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/crates/tower-mcp/reverse_dependencies"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(REVERSE_DEPS_JSON, "application/json"),
        )
        .expect(1)
        .mount(&server)
        .await;

    let mut client = initialized_client(&server).await;
    let result = client
        .call_tool("get_reverse_dependencies", json!({"name": "tower-mcp"}))
        .await;

    assert!(!result.is_error);
    assert!(result.structured_content.is_some());
    let text = result.all_text();
    assert!(text.contains("Reverse Dependencies"));
    assert!(text.contains("cratesio-mcp"));
}

#[tokio::test]
async fn tool_get_downloads() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/crates/tower-mcp/downloads"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(DOWNLOADS_JSON, "application/json"))
        .expect(1)
        .mount(&server)
        .await;

    let mut client = initialized_client(&server).await;
    let result = client
        .call_tool("get_downloads", json!({"name": "tower-mcp"}))
        .await;

    assert!(!result.is_error);
    assert!(result.structured_content.is_some());
    let text = result.all_text();
    assert!(text.contains("Download Statistics"));
}

#[tokio::test]
async fn tool_get_owners() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/crates/tower-mcp/owners"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(OWNERS_JSON, "application/json"))
        .expect(1)
        .mount(&server)
        .await;

    let mut client = initialized_client(&server).await;
    let result = client
        .call_tool("get_owners", json!({"name": "tower-mcp"}))
        .await;

    assert!(!result.is_error);
    assert!(result.structured_content.is_some());
    let text = result.all_text();
    assert!(text.contains("Owners"));
    assert!(text.contains("joshrotenberg"));
}

#[tokio::test]
async fn tool_get_summary() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/summary"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(SUMMARY_JSON, "application/json"))
        .expect(1)
        .mount(&server)
        .await;

    let mut client = initialized_client(&server).await;
    let result = client.call_tool("get_summary", json!({})).await;

    assert!(!result.is_error);
    assert!(result.structured_content.is_some());
    let text = result.all_text();
    assert!(text.contains("Crates.io Summary"));
    assert!(text.contains("new-crate"));
    assert!(text.contains("serde"));
}

#[tokio::test]
async fn tool_get_crate_authors() {
    let server = MockServer::start().await;
    mount_get_crate(&server).await;

    Mock::given(method("GET"))
        .and(path("/crates/tower-mcp/0.6.0/authors"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(AUTHORS_JSON, "application/json"))
        .expect(1)
        .mount(&server)
        .await;

    let mut client = initialized_client(&server).await;
    let result = client
        .call_tool("get_crate_authors", json!({"name": "tower-mcp"}))
        .await;

    assert!(!result.is_error);
    assert!(result.structured_content.is_some());
    let text = result.all_text();
    assert!(text.contains("Authors"));
    assert!(text.contains("Josh Rotenberg"));
}

#[tokio::test]
async fn tool_get_user() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/users/joshrotenberg"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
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

    let mut client = initialized_client(&server).await;
    let result = client
        .call_tool("get_user", json!({"username": "joshrotenberg"}))
        .await;

    assert!(!result.is_error);
    assert!(result.structured_content.is_some());
    let text = result.all_text();
    assert!(text.contains("joshrotenberg"));
    assert!(text.contains("Josh Rotenberg"));
}

#[tokio::test]
async fn tool_get_user_stats() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/users/joshrotenberg"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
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

    Mock::given(method("GET"))
        .and(path("/users/12345/stats"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "total_downloads": 50000
        })))
        .expect(1)
        .mount(&server)
        .await;

    let mut client = initialized_client(&server).await;
    let result = client
        .call_tool("get_user_stats", json!({"username": "joshrotenberg"}))
        .await;

    assert!(!result.is_error);
    assert!(result.structured_content.is_some());
    let text = result.all_text();
    assert!(text.contains("joshrotenberg"));
    assert!(text.contains("50.0K"));
}

#[tokio::test]
async fn tool_get_crate_readme() {
    let server = MockServer::start().await;
    mount_get_crate(&server).await;

    Mock::given(method("GET"))
        .and(path("/crates/tower-mcp/0.6.0/readme"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string("# tower-mcp\n\nAn MCP implementation."),
        )
        .expect(1)
        .mount(&server)
        .await;

    let mut client = initialized_client(&server).await;
    let result = client
        .call_tool("get_crate_readme", json!({"name": "tower-mcp"}))
        .await;

    assert!(!result.is_error);
    assert!(result.structured_content.is_some());
    let text = result.all_text();
    assert!(text.contains("README"));
    assert!(text.contains("An MCP implementation"));
}

#[tokio::test]
async fn tool_get_categories() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/categories"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(CATEGORIES_JSON, "application/json"))
        .expect(1)
        .mount(&server)
        .await;

    let mut client = initialized_client(&server).await;
    let result = client.call_tool("get_categories", json!({})).await;

    assert!(!result.is_error);
    assert!(result.structured_content.is_some());
    let text = result.all_text();
    assert!(text.contains("Categories"));
    assert!(text.contains("Asynchronous"));
}

#[tokio::test]
async fn tool_get_keywords() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/keywords"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(KEYWORDS_JSON, "application/json"))
        .expect(1)
        .mount(&server)
        .await;

    let mut client = initialized_client(&server).await;
    let result = client.call_tool("get_keywords", json!({})).await;

    assert!(!result.is_error);
    assert!(result.structured_content.is_some());
    let text = result.all_text();
    assert!(text.contains("Keywords"));
    assert!(text.contains("serde"));
    assert!(text.contains("async"));
}

#[tokio::test]
async fn tool_get_version_downloads() {
    let server = MockServer::start().await;
    mount_get_crate(&server).await;

    Mock::given(method("GET"))
        .and(path("/crates/tower-mcp/0.6.0/downloads"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(VERSION_DOWNLOADS_JSON, "application/json"),
        )
        .expect(1)
        .mount(&server)
        .await;

    let mut client = initialized_client(&server).await;
    let result = client
        .call_tool("get_version_downloads", json!({"name": "tower-mcp"}))
        .await;

    assert!(!result.is_error);
    assert!(result.structured_content.is_some());
    let text = result.all_text();
    assert!(text.contains("Download Statistics"));
    assert!(text.contains("v0.6.0"));
}

#[tokio::test]
async fn tool_get_crate_version() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/crates/tower-mcp/0.6.0"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(VERSION_JSON, "application/json"))
        .expect(1)
        .mount(&server)
        .await;

    let mut client = initialized_client(&server).await;
    let result = client
        .call_tool(
            "get_crate_version",
            json!({"name": "tower-mcp", "version": "0.6.0"}),
        )
        .await;

    assert!(!result.is_error);
    assert!(result.structured_content.is_some());
    let text = result.all_text();
    assert!(text.contains("v0.6.0"));
    assert!(text.contains("MIT OR Apache-2.0"));
}

#[tokio::test]
async fn tool_get_category() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/categories/asynchronous"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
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

    let mut client = initialized_client(&server).await;
    let result = client
        .call_tool("get_category", json!({"slug": "asynchronous"}))
        .await;

    assert!(!result.is_error);
    assert!(result.structured_content.is_some());
    let text = result.all_text();
    assert!(text.contains("Asynchronous"));
    assert!(text.contains("3000"));
}

#[tokio::test]
async fn tool_get_keyword() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/keywords/serde"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "keyword": {
                "keyword": "serde",
                "crates_cnt": 5000
            }
        })))
        .expect(1)
        .mount(&server)
        .await;

    let mut client = initialized_client(&server).await;
    let result = client
        .call_tool("get_keyword", json!({"id": "serde"}))
        .await;

    assert!(!result.is_error);
    assert!(result.structured_content.is_some());
    let text = result.all_text();
    assert!(text.contains("serde"));
    assert!(text.contains("5000"));
}

// ── Compare tool test ──────────────────────────────────────────────────────

const GET_CRATE_SERDE_JSON: &str = r#"{
    "crate": {
        "name": "serde",
        "updated_at": "2026-01-15T00:00:00.000000Z",
        "keywords": ["serialization"],
        "categories": ["encoding"],
        "created_at": "2015-01-01T00:00:00.000000Z",
        "downloads": 400000000,
        "recent_downloads": 20000000,
        "max_version": "1.0.219",
        "max_stable_version": "1.0.219",
        "description": "A serialization framework",
        "homepage": null,
        "documentation": "https://docs.rs/serde",
        "repository": "https://github.com/serde-rs/serde"
    },
    "versions": [
        {
            "num": "1.0.219",
            "yanked": false,
            "created_at": "2026-01-15T00:00:00.000000Z",
            "downloads": 5000000,
            "license": "MIT OR Apache-2.0",
            "rust_version": "1.31"
        }
    ]
}"#;

#[tokio::test]
async fn tool_compare_crates() {
    let server = MockServer::start().await;

    // Mount tower-mcp mocks
    mount_get_crate(&server).await;

    Mock::given(method("GET"))
        .and(path("/crates/tower-mcp/reverse_dependencies"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(REVERSE_DEPS_JSON, "application/json"),
        )
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/crates/tower-mcp/0.6.0/dependencies"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(DEPENDENCIES_JSON, "application/json"),
        )
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/crates/tower-mcp/0.6.0"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(VERSION_JSON, "application/json"))
        .mount(&server)
        .await;

    // Mount serde mocks
    Mock::given(method("GET"))
        .and(path("/crates/serde"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(GET_CRATE_SERDE_JSON, "application/json"),
        )
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/crates/serde/reverse_dependencies"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "dependencies": [],
            "versions": [],
            "meta": { "total": 50000 }
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/crates/serde/1.0.219/dependencies"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "dependencies": [
                {
                    "crate_id": "serde_derive",
                    "req": "=1.0.219",
                    "kind": "normal",
                    "optional": true,
                    "version_id": 300
                }
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/crates/serde/1.0.219"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "version": {
                "num": "1.0.219",
                "yanked": false,
                "created_at": "2026-01-15T00:00:00.000000Z",
                "downloads": 5000000,
                "license": "MIT OR Apache-2.0",
                "rust_version": "1.31"
            }
        })))
        .mount(&server)
        .await;

    let mut client = initialized_client(&server).await;
    let result = client
        .call_tool("compare_crates", json!({"crates": ["tower-mcp", "serde"]}))
        .await;

    assert!(!result.is_error);
    assert!(result.structured_content.is_some());
    let text = result.all_text();
    assert!(text.contains("tower-mcp"));
    assert!(text.contains("serde"));
    assert!(text.contains("Crate Comparison"));
    assert!(text.contains("Total Downloads"));
    assert!(text.contains("Latest Version"));
    assert!(text.contains("0.6.0"));
    assert!(text.contains("1.0.219"));
    assert!(text.contains("Reverse Deps"));
    assert!(text.contains("License"));
    assert!(text.contains("MSRV"));
}

#[tokio::test]
async fn tool_compare_crates_too_few() {
    let server = MockServer::start().await;
    let mut client = initialized_client(&server).await;
    let result = client
        .call_tool("compare_crates", json!({"crates": ["serde"]}))
        .await;

    assert!(!result.is_error);
    assert!(result.structured_content.is_some());
    let text = result.all_text();
    assert!(text.contains("at least 2"));
}

// ── Features tool test ─────────────────────────────────────────────────────

const VERSION_WITH_FEATURES_JSON: &str = r#"{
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
async fn tool_get_crate_features() {
    let server = MockServer::start().await;
    mount_get_crate(&server).await;

    Mock::given(method("GET"))
        .and(path("/crates/tower-mcp/0.6.0"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(VERSION_WITH_FEATURES_JSON, "application/json"),
        )
        .mount(&server)
        .await;

    let mut client = initialized_client(&server).await;
    let result = client
        .call_tool("get_crate_features", json!({"name": "tower-mcp"}))
        .await;

    let text = result.first_text().expect("expected text");
    assert!(text.contains("Feature Flags"));
    assert!(text.contains("`stdio`"));
    assert!(text.contains("`http`"));
    assert!(text.contains("`dep:hyper`"));
    assert!(text.contains("Default Features"));
    assert!(text.contains("Total: 3 feature flags"));
}

#[tokio::test]
async fn tool_get_crate_features_with_version() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/crates/tower-mcp/0.6.0"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(VERSION_WITH_FEATURES_JSON, "application/json"),
        )
        .mount(&server)
        .await;

    let mut client = initialized_client(&server).await;
    let result = client
        .call_tool(
            "get_crate_features",
            json!({"name": "tower-mcp", "version": "0.6.0"}),
        )
        .await;

    let text = result.first_text().expect("expected text");
    assert!(text.contains("tower-mcp v0.6.0"));
    assert!(text.contains("Feature Flags"));
}

// ── Docs.rs / OSV tool tests ──────────────────────────────────────────────
//
// These tools need separate mock servers for docs.rs and/or OSV.dev,
// so they use AppState::with_all_base_urls instead of with_base_url.

fn full_test_state(
    crates_server: &MockServer,
    docsrs_server: &MockServer,
    osv_server: &MockServer,
) -> Arc<AppState> {
    Arc::new(
        AppState::with_all_base_urls(
            &crates_server.uri(),
            &docsrs_server.uri(),
            &osv_server.uri(),
        )
        .expect("failed to create test state"),
    )
}

fn full_test_router(state: Arc<AppState>) -> McpRouter {
    McpRouter::new()
        .server_info("cratesio-mcp", "0.1.0")
        .tool(tools::crate_docs::build(state.clone()))
        .tool(tools::doc_item::build(state.clone()))
        .tool(tools::search_docs::build(state.clone()))
        .tool(tools::audit::build(state.clone()))
        .tool(tools::health_check::build(state.clone()))
}

async fn full_initialized_client(
    crates_server: &MockServer,
    docsrs_server: &MockServer,
    osv_server: &MockServer,
) -> TestClient {
    let state = full_test_state(crates_server, docsrs_server, osv_server);
    let router = full_test_router(state);
    let mut client = TestClient::from_router(router);
    client.initialize().await;
    client
}

/// Minimal valid rustdoc JSON for testing.
fn synthetic_crate_json() -> Vec<u8> {
    let json = serde_json::json!({
        "root": 0,
        "crate_version": "1.0.0",
        "includes_private": false,
        "index": {},
        "paths": {},
        "external_crates": {},
        "target": {
            "triple": "x86_64-unknown-linux-gnu",
            "target_features": []
        },
        "format_version": rustdoc_types::FORMAT_VERSION
    });
    serde_json::to_vec(&json).unwrap()
}

#[tokio::test]
async fn tool_get_crate_docs() {
    let crates_server = MockServer::start().await;
    let docsrs_server = MockServer::start().await;
    let osv_server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/crate/serde/latest/json.gz"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_bytes(synthetic_crate_json())
                .insert_header("content-type", "application/json"),
        )
        .mount(&docsrs_server)
        .await;

    let mut client = full_initialized_client(&crates_server, &docsrs_server, &osv_server).await;
    let result = client
        .call_tool("get_crate_docs", json!({"name": "serde"}))
        .await;

    let text = result.first_text().expect("expected text");
    // Synthetic crate has empty index, so output should reflect that
    assert!(!text.is_empty());
}

#[tokio::test]
async fn tool_get_crate_docs_not_found() {
    let crates_server = MockServer::start().await;
    let docsrs_server = MockServer::start().await;
    let osv_server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/crate/nonexistent/latest/json.gz"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&docsrs_server)
        .await;

    let mut client = full_initialized_client(&crates_server, &docsrs_server, &osv_server).await;
    let result = client
        .call_tool("get_crate_docs", json!({"name": "nonexistent"}))
        .await;

    assert!(result.is_error);
}

async fn assert_rejected(client: &mut TestClient, tool: &str, args: serde_json::Value) {
    let result = client.call_tool(tool, args.clone()).await;
    assert!(result.is_error, "{tool} {args} was not an error");
    let text = result.all_text();
    assert!(text.contains("invalid"), "{tool} {args}: {text}");
}

/// #203: probe arguments are rejected before any upstream request.
#[tokio::test]
async fn tools_reject_invalid_names_and_versions_without_a_request() {
    let crates_server = MockServer::start().await;
    let docsrs_server = MockServer::start().await;
    let osv_server = MockServer::start().await;
    let mut docs_client =
        full_initialized_client(&crates_server, &docsrs_server, &osv_server).await;
    let mut crates_client = initialized_client(&crates_server).await;

    let docs_calls = [
        (
            "get_crate_docs",
            json!({"name": "..%2f..%2f..%2fetc%2fpasswd"}),
        ),
        (
            "get_crate_docs",
            json!({"name": "serde", "version": "../../etc/passwd"}),
        ),
        (
            "search_docs",
            json!({"name": "~/.ssh/id_rsa", "query": "x"}),
        ),
        (
            "get_doc_item",
            json!({"name": "/etc/passwd", "item_path": "x"}),
        ),
    ];
    for (tool, args) in docs_calls {
        assert_rejected(&mut docs_client, tool, args).await;
    }

    let crates_calls = [
        ("get_crate_info", json!({"name": "BEGIN RSA PRIVATE KEY"})),
        (
            "get_crate_readme",
            json!({"name": "serde", "version": "../../../etc/passwd"}),
        ),
        (
            "get_crate_version",
            json!({"name": "serde", "version": "../../me"}),
        ),
    ];
    for (tool, args) in crates_calls {
        assert_rejected(&mut crates_client, tool, args).await;
    }

    assert_eq!(crates_server.received_requests().await.unwrap().len(), 0);
    assert_eq!(docsrs_server.received_requests().await.unwrap().len(), 0);
}

#[tokio::test]
async fn tool_search_docs() {
    let crates_server = MockServer::start().await;
    let docsrs_server = MockServer::start().await;
    let osv_server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/crate/serde/latest/json.gz"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_bytes(synthetic_crate_json())
                .insert_header("content-type", "application/json"),
        )
        .mount(&docsrs_server)
        .await;

    let mut client = full_initialized_client(&crates_server, &docsrs_server, &osv_server).await;
    let result = client
        .call_tool(
            "search_docs",
            json!({"name": "serde", "query": "Serialize"}),
        )
        .await;

    let text = result.first_text().expect("expected text");
    // Empty index means no matches, but should not error
    assert!(text.contains("No items matching"));
}

#[tokio::test]
async fn tool_get_doc_item_not_found() {
    let crates_server = MockServer::start().await;
    let docsrs_server = MockServer::start().await;
    let osv_server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/crate/serde/latest/json.gz"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_bytes(synthetic_crate_json())
                .insert_header("content-type", "application/json"),
        )
        .mount(&docsrs_server)
        .await;

    let mut client = full_initialized_client(&crates_server, &docsrs_server, &osv_server).await;
    let result = client
        .call_tool(
            "get_doc_item",
            json!({"name": "serde", "item_path": "Serialize"}),
        )
        .await;

    // Item not in synthetic index, so should be an error
    assert!(result.is_error);
}

#[tokio::test]
async fn tool_audit_dependencies_clean() {
    let crates_server = MockServer::start().await;
    let docsrs_server = MockServer::start().await;
    let osv_server = MockServer::start().await;

    // Mount crate info mock
    Mock::given(method("GET"))
        .and(path("/crates/tower-mcp"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(GET_CRATE_JSON, "application/json"))
        .mount(&crates_server)
        .await;

    // Mount dependencies mock
    Mock::given(method("GET"))
        .and(path("/crates/tower-mcp/0.6.0/dependencies"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(DEPENDENCIES_JSON, "application/json"),
        )
        .mount(&crates_server)
        .await;

    // Mount OSV batch mock: one empty result per query, for any number of
    // dependencies.
    struct NoVulns;
    impl wiremock::Respond for NoVulns {
        fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            let n = body["queries"].as_array().unwrap().len();
            let results: Vec<_> = (0..n).map(|_| json!({})).collect();
            ResponseTemplate::new(200).set_body_json(json!({ "results": results }))
        }
    }
    Mock::given(method("POST"))
        .and(path("/querybatch"))
        .respond_with(NoVulns)
        .expect(1)
        .mount(&osv_server)
        .await;

    let mut client = full_initialized_client(&crates_server, &docsrs_server, &osv_server).await;
    let result = client
        .call_tool("audit_dependencies", json!({"name": "tower-mcp"}))
        .await;

    let text = result.first_text().expect("expected text");
    assert!(text.contains("Security Audit: tower-mcp v0.6.0"));
    assert!(text.contains("No known vulnerabilities found"));
    assert!(text.contains("**Dependencies checked**"));
    assert!(text.contains("**Vulnerabilities found**: 0"));
}

// ── Resource tests ─────────────────────────────────────────────────────────

#[tokio::test]
async fn resource_template_crate_info() {
    let server = MockServer::start().await;
    mount_get_crate(&server).await;

    let mut client = initialized_client(&server).await;
    let result = client.read_resource("crates://tower-mcp/info").await;

    let text = result.first_text().expect("expected text content");
    assert!(text.contains("# tower-mcp"));
    assert!(text.contains("0.6.0"));
    assert_eq!(result.ttl_ms, Some(300_000));
    assert_eq!(result.cache_scope, Some(CacheScope::Public));
}

// ── Prompt tests ───────────────────────────────────────────────────────────

#[tokio::test]
async fn prompt_analyze_crate() {
    let server = MockServer::start().await;
    let mut client = initialized_client(&server).await;

    let mut args = HashMap::new();
    args.insert("name".to_string(), "serde".to_string());
    let result = client.get_prompt("analyze_crate", args).await;

    let text = result.first_message_text().expect("expected message text");
    assert!(text.contains("serde"));
    assert!(text.contains("Quality"));
    assert!(text.contains("Maintenance"));
}

#[tokio::test]
async fn prompt_analyze_crate_with_use_case() {
    let server = MockServer::start().await;
    let mut client = initialized_client(&server).await;

    let mut args = HashMap::new();
    args.insert("name".to_string(), "serde".to_string());
    args.insert("use_case".to_string(), "JSON serialization".to_string());
    let result = client.get_prompt("analyze_crate", args).await;

    let text = result.first_message_text().expect("expected message text");
    assert!(text.contains("serde"));
    assert!(text.contains("JSON serialization"));
}

#[tokio::test]
async fn prompt_compare_crates_analysis() {
    let server = MockServer::start().await;
    let mut client = initialized_client(&server).await;

    let mut args = HashMap::new();
    args.insert("crates".to_string(), "serde, bincode".to_string());
    args.insert("use_case".to_string(), "binary serialization".to_string());
    let result = client.get_prompt("compare_crates_analysis", args).await;

    let text = result.first_message_text().expect("expected message text");
    assert!(text.contains("serde"));
    assert!(text.contains("bincode"));
    assert!(text.contains("binary serialization"));
}

// ── Dependency tree tool test ──────────────────────────────────────────

#[tokio::test]
async fn tool_get_dependency_tree() {
    let server = MockServer::start().await;

    // Root crate: tower-mcp v0.6.0 depends on tokio
    mount_get_crate(&server).await;

    Mock::given(method("GET"))
        .and(path("/crates/tower-mcp/0.6.0/dependencies"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(DEPENDENCIES_JSON, "application/json"),
        )
        .mount(&server)
        .await;

    // tokio v1.44.0 has no normal deps (simplified)
    Mock::given(method("GET"))
        .and(path("/crates/tokio"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "crate": {
                "name": "tokio",
                "max_version": "1.44.0",
                "description": "Async runtime",
                "downloads": 200000000,
                "created_at": "2016-01-01T00:00:00.000000Z",
                "updated_at": "2026-02-01T00:00:00.000000Z"
            },
            "versions": [{"num": "1.44.0", "yanked": false, "created_at": "2026-02-01T00:00:00.000000Z", "downloads": 5000000}]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/crates/tokio/1.44.0/dependencies"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "dependencies": []
        })))
        .mount(&server)
        .await;

    let mut client = initialized_client(&server).await;
    let result = client
        .call_tool("get_dependency_tree", json!({"name": "tower-mcp"}))
        .await;

    assert!(!result.is_error);
    assert!(result.structured_content.is_some());
    let text = result.all_text();
    assert!(text.contains("Dependency Tree: tower-mcp v0.6.0"));
    assert!(text.contains("tokio"));
    assert!(text.contains("Direct dependencies"));
    assert!(text.contains("Total unique crates in tree"));
    assert!(text.contains("API calls made"));
}

// ── Health check tool test ─────────────────────────────────────────────

#[tokio::test]
async fn tool_get_crate_health() {
    let crates_server = MockServer::start().await;
    let docsrs_server = MockServer::start().await;
    let osv_server = MockServer::start().await;

    // Mount crate info
    Mock::given(method("GET"))
        .and(path("/crates/tower-mcp"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(GET_CRATE_JSON, "application/json"))
        .mount(&crates_server)
        .await;

    // Version detail
    Mock::given(method("GET"))
        .and(path("/crates/tower-mcp/0.6.0"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(VERSION_JSON, "application/json"))
        .mount(&crates_server)
        .await;

    // Dependencies
    Mock::given(method("GET"))
        .and(path("/crates/tower-mcp/0.6.0/dependencies"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(DEPENDENCIES_JSON, "application/json"),
        )
        .mount(&crates_server)
        .await;

    // Reverse dependencies
    Mock::given(method("GET"))
        .and(path("/crates/tower-mcp/reverse_dependencies"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(REVERSE_DEPS_JSON, "application/json"),
        )
        .mount(&crates_server)
        .await;

    // OSV: no vulnerabilities
    Mock::given(method("POST"))
        .and(path("/query"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"vulns": []})))
        .mount(&osv_server)
        .await;

    let mut client = full_initialized_client(&crates_server, &docsrs_server, &osv_server).await;
    let result = client
        .call_tool("get_crate_health", json!({"name": "tower-mcp"}))
        .await;

    assert!(!result.is_error);
    assert!(result.structured_content.is_some());
    let text = result.all_text();
    assert!(text.contains("Health Check: tower-mcp v0.6.0"));
    assert!(text.contains("Maturity"));
    assert!(text.contains("Adoption"));
    assert!(text.contains("Maintenance"));
    assert!(text.contains("Security"));
    assert!(text.contains("Compatibility"));
    assert!(text.contains("Dependency Weight"));
    assert!(text.contains("MIT OR Apache-2.0"));
    assert!(text.contains("None")); // no vulnerabilities
}

// ── Find alternatives tool test ────────────────────────────────────────────

const GET_CRATE_AXUM_JSON: &str = r#"{
    "crate": {
        "name": "axum-mcp",
        "updated_at": "2026-01-01T00:00:00.000000Z",
        "keywords": ["ai", "mcp"],
        "categories": ["asynchronous"],
        "created_at": "2026-01-01T00:00:00.000000Z",
        "downloads": 500,
        "recent_downloads": 500,
        "max_version": "0.1.0",
        "max_stable_version": "0.1.0",
        "description": "An MCP implementation using axum",
        "homepage": null,
        "documentation": null,
        "repository": null
    },
    "versions": [
        {
            "num": "0.1.0",
            "yanked": false,
            "created_at": "2026-01-01T00:00:00.000000Z",
            "downloads": 500,
            "license": "MIT"
        }
    ]
}"#;

#[tokio::test]
async fn tool_get_alternatives() {
    let server = MockServer::start().await;

    // Target crate (tower-mcp has keywords ["ai", "mcp"])
    mount_get_crate(&server).await;

    // Search for alternatives by keyword "ai mcp"
    Mock::given(method("GET"))
        .and(path("/crates"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "crates": [
                {
                    "name": "tower-mcp",
                    "max_version": "0.6.0",
                    "description": "Tower-native MCP implementation",
                    "downloads": 1721,
                    "recent_downloads": 1721,
                    "created_at": "2026-01-28T16:29:05.281129Z",
                    "updated_at": "2026-02-11T13:21:51.089324Z"
                },
                {
                    "name": "axum-mcp",
                    "max_version": "0.1.0",
                    "description": "An MCP implementation using axum",
                    "downloads": 500,
                    "recent_downloads": 500,
                    "created_at": "2026-01-01T00:00:00.000000Z",
                    "updated_at": "2026-01-01T00:00:00.000000Z"
                }
            ],
            "meta": { "total": 2 }
        })))
        .mount(&server)
        .await;

    // Alternative crate detail
    Mock::given(method("GET"))
        .and(path("/crates/axum-mcp"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(GET_CRATE_AXUM_JSON, "application/json"),
        )
        .mount(&server)
        .await;

    let mut client = initialized_client(&server).await;
    let result = client
        .call_tool("get_alternatives", serde_json::json!({"name": "tower-mcp"}))
        .await;

    assert!(!result.is_error);
    assert!(result.structured_content.is_some());
    let text = result.all_text();
    assert!(text.contains("Alternatives to `tower-mcp`"));
    assert!(text.contains("axum-mcp"));
    assert!(text.contains("*(target)*"));
}

// ── Response cache correlation (#199) ──────────────────────────────────────

/// Builds the HTTP app the way `main.rs` does, optionally without the repair.
///
/// The `with_repair` arm calls `response_cache_stack`, the same function the
/// binary calls, so this cannot drift from what ships. The other arm applies
/// the bare cache to pin the defect itself.
fn cached_app(router: McpRouter, with_repair: bool) -> axum::Router {
    let ttl = std::time::Duration::from_secs(60);
    let transport = HttpTransport::new(router)
        .disable_origin_validation()
        .auto_reinitialize_sessions(true);
    if with_repair {
        transport
            .layer(
                ServiceBuilder::new()
                    .layer(response_cache_stack(64, ttl))
                    .into_inner(),
            )
            .into_router()
    } else {
        transport
            .layer(
                ServiceBuilder::new()
                    .layer(response_cache(64, ttl))
                    .into_inner(),
            )
            .into_router()
    }
}

async fn call_search(app: &axum::Router, id: serde_json::Value) -> serde_json::Value {
    let body = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {"name": "search_crates", "arguments": {"query": "mcp"}},
    });
    let request = Request::builder()
        .method("POST")
        .uri("/")
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();

    let response = app.clone().oneshot(request).await.unwrap();
    assert!(
        response.status().is_success(),
        "status {}",
        response.status()
    );
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

/// The upstream is mounted `expect(1)`: a second call reaching crates.io
/// would fail the mock, so these tests also prove the cache really hit.
async fn mount_search_once(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/crates"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(SEARCH_JSON, "application/json"))
        .expect(1)
        .mount(server)
        .await;
}

#[tokio::test]
async fn cached_tool_calls_answer_the_id_that_asked() {
    let server = MockServer::start().await;
    mount_search_once(&server).await;
    let app = cached_app(test_router(test_state(&server)), true);

    let first = call_search(&app, json!(1)).await;
    let second = call_search(&app, json!(99)).await;
    let third = call_search(&app, json!("abc")).await;

    assert_eq!(first["id"], json!(1));
    assert_eq!(second["id"], json!(99), "a cache hit must not replay id 1");
    assert_eq!(third["id"], json!("abc"), "string ids too");

    // Same answer to all three, which is the point of the cache.
    assert_eq!(first["result"], second["result"]);
    assert_eq!(second["result"], third["result"]);
}

/// Pins the defect, so the repair cannot be removed quietly.
///
/// If tower-resilience ever stops storing the correlation id, this test fails
/// and `RestoreRequestIdLayer` can go. Without it, a green suite would say
/// nothing about whether the repair is still needed.
#[tokio::test]
async fn without_the_repair_a_cache_hit_replays_the_first_id() {
    let server = MockServer::start().await;
    mount_search_once(&server).await;
    let app = cached_app(test_router(test_state(&server)), false);

    let first = call_search(&app, json!(1)).await;
    let second = call_search(&app, json!(99)).await;

    assert_eq!(first["id"], json!(1));
    assert_eq!(second["id"], json!(1), "this is the bug reported in #199");
}

// ── Per-client throttling (#208) ───────────────────────────────────────────
//
// The unit tests in src/middleware.rs cover the limiter itself. These cover
// the part they cannot: that the ClientKey derived from an HTTP header
// actually reaches the MCP-level layer. The MCP stack sees parsed MCP
// requests and never HTTP headers, so the key only gets there through
// HttpTransport::bridge_extension. Drop that one call and the layer silently
// throttles nothing at all, with every unit test still green.

/// Stands in for the axum middleware in main.rs that tags each request.
async fn attach_test_client_key(
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let key = client_key(
        req.headers(),
        Some(&HeaderName::from_static(FLY_CLIENT_IP_HEADER)),
        None,
    );
    req.extensions_mut().insert(key);
    next.run(req).await
}

/// The production wiring: keyed throttle on the MCP stack, key bridged in.
fn throttled_app(server: &MockServer, rate_limit_rps: u32) -> axum::Router {
    let router = test_router(test_state(server));
    let (app, _handle) = HttpTransport::new(router)
        .disable_origin_validation()
        .bridge_extension::<ClientKey>()
        .layer(
            ServiceBuilder::new()
                .layer(ClientThrottleLayer::new(ClientThrottleConfig {
                    rate_limit_rps,
                    max_concurrent: 0,
                    // No queueing here. These tests are about the key
                    // reaching the limiter at all, so a refusal should be
                    // immediate and unambiguous; the wait that production
                    // uses is covered by the unit tests in src/middleware.rs.
                    max_wait: Duration::ZERO,
                    ..ClientThrottleConfig::default()
                }))
                .into_inner(),
        )
        .into_router_with_handle();

    app.layer(axum::middleware::from_fn(attach_test_client_key))
}

async fn list_tools_as(app: &axum::Router, client_ip: &str, id: u32) -> serde_json::Value {
    let request = Request::builder()
        .method("POST")
        .uri("/")
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .header("Fly-Client-IP", client_ip)
        .body(Body::from(format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/list"}}"#
        )))
        .unwrap();

    let response = app.clone().oneshot(request).await.unwrap();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&body).unwrap()
}

/// #208 itself: one caller looping requests must not get everyone else
/// rejected.
#[tokio::test]
async fn a_client_at_its_limit_does_not_get_another_client_rejected() {
    let server = MockServer::start().await;
    let app = throttled_app(&server, 2);
    let noisy = "198.51.100.1";

    for id in 1..=2 {
        let response = list_tools_as(&app, noisy, id).await;
        assert!(
            response.get("result").is_some(),
            "request {id} is within the per-client limit, got {response}"
        );
    }

    let refused = list_tools_as(&app, noisy, 3).await;
    assert_eq!(
        refused["error"]["data"]["kind"], "rate_limit",
        "the third request in one second is over the limit, got {refused}"
    );

    let other = list_tools_as(&app, "203.0.113.7", 4).await;
    assert!(
        other.get("result").is_some(),
        "a second client must be served while the first is throttled, got {other}"
    );
}

/// An IPv6 client normally controls a whole /64, so keying on the full
/// address would make the limit free to evade with no forgery at all.
#[tokio::test]
async fn rotating_within_one_ipv6_prefix_does_not_buy_more_budget() {
    let server = MockServer::start().await;
    let app = throttled_app(&server, 2);

    for id in 1..=2 {
        let response = list_tools_as(&app, &format!("2001:db8:aa:bb::{id}"), id).await;
        assert!(response.get("result").is_some(), "got {response}");
    }

    let refused = list_tools_as(&app, "2001:db8:aa:bb::3", 3).await;
    assert_eq!(
        refused["error"]["data"]["kind"], "rate_limit",
        "a new address in the same /64 is the same client, got {refused}"
    );

    let other_prefix = list_tools_as(&app, "2001:db8:aa:cc::1", 4).await;
    assert!(
        other_prefix.get("result").is_some(),
        "a genuinely different /64 is a different client, got {other_prefix}"
    );
}

/// A short-circuited refusal still has to answer the id that asked. Replying
/// under another caller's id is the defect #199 was about.
#[tokio::test]
async fn a_refused_request_answers_the_id_that_asked() {
    let server = MockServer::start().await;
    let app = throttled_app(&server, 1);
    let client = "198.51.100.1";

    assert!(
        list_tools_as(&app, client, 7).await.get("result").is_some(),
        "the first request is within the limit"
    );

    let refused = list_tools_as(&app, client, 4242).await;
    assert_eq!(refused["id"], 4242);
    assert_eq!(refused["error"]["code"], -32050);
}

// ── Global limits across all clients (#213) ────────────────────────────────
//
// No unit test can see this one. The defect was that tower-mcp's HTTP
// transport stores a layer factory and runs it per request, so a layer that
// built its state inside `layer()` handed every request a fresh, full
// allowance. The rebuild only happens when a real HTTP request arrives, so
// the bug is invisible to anything that drives the service directly.
//
// Nor can a limit of 0 see it: a freshly built limiter with zero permits
// refuses exactly as a shared one would. These tests use a limit of 1, which
// is the smallest value that can tell the two apart.

/// Production wiring, minus the per-client throttle so only the global
/// limits can refuse anything.
fn globally_limited_app(server: &MockServer, limits: GlobalLimitStack) -> axum::Router {
    HttpTransport::new(test_router(test_state(server)))
        .disable_origin_validation()
        .layer(ServiceBuilder::new().layer(limits).into_inner())
        .into_router()
}

/// Like `call_search`, but does not assert a successful status: a refused
/// request is exactly what some of these tests are looking for.
async fn try_call_search(app: &axum::Router) -> serde_json::Value {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": "search_crates", "arguments": {"query": "mcp"}},
    });
    let request = Request::builder()
        .method("POST")
        .uri("/")
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();

    let response = app.clone().oneshot(request).await.unwrap();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

/// #213 itself. Four requests from four clients against a limit of one per
/// second: the limit is across all clients together, so most must be refused.
#[tokio::test]
async fn the_global_rate_limit_applies_across_requests() {
    let server = MockServer::start().await;
    let app = globally_limited_app(&server, global_limits(1, 64).unwrap());

    let mut served = 0;
    let mut refused = 0;
    for id in 1..=4 {
        let response = list_tools_as(&app, &format!("198.51.100.{id}"), id).await;
        if response.get("result").is_some() {
            served += 1;
        } else {
            refused += 1;
        }
    }

    assert!(
        refused > 0,
        "a limit of 1 rps served all {served} requests, which is #213"
    );
    assert!(served > 0, "the first request must get through");
}

/// Pins the defect, so the shared construction cannot be undone quietly.
///
/// `global_limits_unshared` builds the two layers the way the code did
/// before this fix. If a future tower-resilience makes `build()` share state
/// too, this test fails and `global_limits_unshared` can go.
#[tokio::test]
async fn without_shared_state_the_global_rate_limit_never_applies() {
    let server = MockServer::start().await;
    let app = globally_limited_app(&server, global_limits_unshared(1, 64).unwrap());

    for id in 1..=4 {
        let response = list_tools_as(&app, &format!("198.51.100.{id}"), id).await;
        assert!(
            response.get("result").is_some(),
            "request {id} should meet a fresh allowance, which is the bug in #213: {response}"
        );
    }
}

/// The concurrency half. One permit, two overlapping calls against an
/// upstream slow enough that the first still holds its permit when the
/// second runs out of patience.
#[tokio::test]
async fn overlapping_calls_trip_the_global_concurrency_cap() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/crates"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(SEARCH_JSON, "application/json")
                .set_delay(Duration::from_secs(3)),
        )
        .mount(&server)
        .await;

    // Rate limit far out of the way, so only the one permit can refuse.
    let app = globally_limited_app(&server, global_limits(1_000_000, 1).unwrap());

    let (first, second) = tokio::join!(try_call_search(&app), try_call_search(&app));

    let outcomes = [&first, &second];
    let refused = outcomes.iter().filter(|r| r.get("error").is_some()).count();
    assert_eq!(
        refused, 1,
        "exactly one of two overlapping calls should be refused by a cap of 1, got {first} and {second}"
    );
}

/// Same shape, unshared: each request gets its own semaphore, so a cap of
/// one never refuses anything.
#[tokio::test]
async fn without_shared_state_the_concurrency_cap_never_applies() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/crates"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(SEARCH_JSON, "application/json")
                .set_delay(Duration::from_secs(3)),
        )
        .mount(&server)
        .await;

    let app = globally_limited_app(&server, global_limits_unshared(1_000_000, 1).unwrap());

    let (first, second) = tokio::join!(try_call_search(&app), try_call_search(&app));

    for response in [&first, &second] {
        assert!(
            response.get("result").is_some(),
            "a per-request semaphore refuses nothing, which is the bug in #213: {response}"
        );
    }
}
