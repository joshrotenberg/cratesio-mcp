//! Get crate info tool

use std::sync::Arc;

use schemars::JsonSchema;
use serde::Deserialize;
use tower_mcp::{
    ResultExt, Tool, ToolBuilder,
    extract::{Json, State},
};

use crate::client::CrateResponse;
use crate::state::{AppState, format_number};
use crate::tools::annotations::read_only_open_world;
use crate::tools::output::{schema, structured};

/// Input for getting crate info
#[derive(Debug, Deserialize, JsonSchema)]
pub struct InfoInput {
    /// Crate name
    name: String,
}

pub fn build(state: Arc<AppState>) -> Tool {
    ToolBuilder::new("get_crate_info")
        .title("Get Crate Info")
        .description(
            "Get detailed information about a specific crate including description, \
             links, download stats, keywords, and categories.",
        )
        .annotations(read_only_open_world())
        .output_schema(schema::<CrateResponse>())
        .icon("https://crates.io/assets/cargo.png")
        .extractor_handler(
            state,
            |State(state): State<Arc<AppState>>, Json(input): Json<InfoInput>| async move {
                let response = state
                    .client
                    .get_crate(&input.name)
                    .await
                    .tool_context("Crates.io API error")?;

                let c = &response.crate_data;

                let mut output = format!("# {}\n\n", c.name);

                if let Some(desc) = &c.description {
                    output.push_str(&format!("{}\n\n", desc.trim()));
                }

                output.push_str("## Versions\n\n");
                output.push_str(&format!("- Latest: **{}**\n", c.max_version));
                if let Some(stable) = &c.max_stable_version
                    && stable != &c.max_version
                {
                    output.push_str(&format!("- Latest Stable: **{}**\n", stable));
                }

                output.push_str("\n## Stats\n\n");
                output.push_str(&format!(
                    "- Total Downloads: {}\n",
                    format_number(c.downloads)
                ));
                if let Some(recent) = c.recent_downloads {
                    output.push_str(&format!("- Recent Downloads: {}\n", format_number(recent)));
                }
                output.push_str(&format!("- Created: {}\n", c.created_at.date_naive()));
                output.push_str(&format!("- Updated: {}\n", c.updated_at.date_naive()));

                output.push_str("\n## Links\n\n");
                if let Some(repo) = &c.repository {
                    output.push_str(&format!("- Repository: {}\n", repo));
                }
                if let Some(docs) = &c.documentation {
                    output.push_str(&format!("- Documentation: {}\n", docs));
                }
                if let Some(home) = &c.homepage {
                    output.push_str(&format!("- Homepage: {}\n", home));
                }

                if let Some(keywords) = &c.keywords
                    && !keywords.is_empty()
                {
                    output.push_str(&format!("\n## Keywords\n\n{}\n", keywords.join(", ")));
                }

                if let Some(categories) = &c.categories
                    && !categories.is_empty()
                {
                    output.push_str(&format!("\n## Categories\n\n{}\n", categories.join(", ")));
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

    #[tokio::test]
    async fn info_not_found() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/crates/nonexistent"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        let state = test_state(&server.uri());
        let tool = super::build(state);
        let result = tool.call(serde_json::json!({"name": "nonexistent"})).await;

        assert!(result.is_error);
    }

    #[tokio::test]
    async fn info_api_error() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/crates/my-crate"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let state = test_state(&server.uri());
        let tool = super::build(state);
        let result = tool.call(serde_json::json!({"name": "my-crate"})).await;

        assert!(result.is_error);
    }
}
