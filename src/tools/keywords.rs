//! Get keywords tool

use std::sync::Arc;

use schemars::JsonSchema;
use serde::Deserialize;
use tower_mcp::{
    ResultExt, Tool, ToolBuilder,
    extract::{Json, State},
};

use crate::client::KeywordsPage;
use crate::state::AppState;
use crate::tools::annotations::read_only_open_world;
use crate::tools::output::{schema, structured};

/// Input for listing keywords
#[derive(Debug, Deserialize, JsonSchema)]
pub struct KeywordsInput {
    /// Page number (default: 1)
    #[serde(default = "default_page")]
    page: u64,
    /// Results per page (default: 20, max: 100)
    #[serde(default = "default_per_page")]
    per_page: u64,
}

fn default_page() -> u64 {
    1
}

fn default_per_page() -> u64 {
    20
}

pub fn build(state: Arc<AppState>) -> Tool {
    ToolBuilder::new("get_keywords")
        .title("Get Keywords")
        .description(
            "List crates.io keywords with the number of crates using each. \
             Useful for discovering crates by tag (e.g., async, cli, parser, serialization).",
        )
        .annotations(read_only_open_world())
        .output_schema(schema::<KeywordsPage>())
        .icon("https://crates.io/assets/cargo.png")
        .extractor_handler(
            state,
            |State(state): State<Arc<AppState>>, Json(input): Json<KeywordsInput>| async move {
                // The client clamps the same way; doing it here keeps the
                // page number in the output true to what was fetched.
                let page = input.page.max(1);
                let response = state
                    .client
                    .keywords(Some(page), Some(input.per_page))
                    .await
                    .tool_context("Crates.io API error")?;

                let mut output = format!(
                    "# Crates.io Keywords (page {}, {} total)\n\n",
                    page, response.meta.total
                );

                for kw in &response.keywords {
                    output.push_str(&format!(
                        "- **{}** ({} crates)\n",
                        kw.keyword, kw.crates_cnt
                    ));
                }

                structured(output, &response)
            },
        )
        .build()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use crate::client::CratesIoClient;
    use crate::client::docsrs::DocsRsClient;
    use crate::client::osv::OsvClient;
    use crate::deps_cache::DepsCache;
    use crate::docs::cache::DocsCache;
    use crate::state::AppState;

    fn test_state(base_url: &str) -> Arc<AppState> {
        Arc::new(AppState {
            client: CratesIoClient::with_base_url(
                "test",
                Duration::from_millis(0),
                Duration::from_secs(30),
                base_url,
            )
            .unwrap(),
            docsrs_client: DocsRsClient::with_base_url("test", Duration::from_secs(30), base_url)
                .unwrap(),
            osv_client: OsvClient::with_base_url(
                "test",
                Duration::from_secs(30),
                "http://localhost:1",
            )
            .unwrap(),
            docs_cache: DocsCache::new(10, Duration::from_secs(3600)),
            deps_cache: DepsCache::new(10, Duration::from_secs(900)),
            tool_budget: Duration::from_secs(30),
        })
    }

    // No 404 case: /keywords is a listing endpoint with no single-resource lookup.

    #[tokio::test]
    async fn keywords_api_error() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/keywords"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let state = test_state(&server.uri());
        let tool = super::build(state);
        let result = tool.call(serde_json::json!({})).await;

        assert!(result.is_error);
    }

    #[tokio::test]
    async fn keywords_empty() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/keywords"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "keywords": [],
                "meta": { "total": 0 }
            })))
            .mount(&server)
            .await;

        let state = test_state(&server.uri());
        let tool = super::build(state);
        let result = tool.call(serde_json::json!({})).await;

        assert!(!result.is_error);
        assert!(result.all_text().contains("0 total"));
    }
}
