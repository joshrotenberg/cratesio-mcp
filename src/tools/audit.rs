//! Dependency security audit tool via OSV.dev

use std::sync::Arc;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tower_mcp::{
    ResultExt, Tool, ToolBuilder,
    extract::{Json, State},
};

use crate::client::osv::OsvVulnerability;
use crate::state::AppState;
use crate::tools::annotations::read_only_open_world;
use crate::tools::output::{schema, structured};

/// Input for auditing dependencies
#[derive(Debug, Deserialize, JsonSchema)]
pub struct AuditInput {
    /// Crate name to audit
    name: String,
    /// Version to audit (default: latest)
    #[serde(default)]
    version: Option<String>,
    /// Include dev dependencies in audit
    #[serde(default)]
    include_dev: bool,
}

/// A vulnerability finding associated with a dependency.
#[derive(Debug, Serialize, JsonSchema)]
struct Finding {
    dep_name: String,
    vuln: OsvVulnerability,
}

/// Security findings for a crate and the dependencies that were checked.
#[derive(Debug, Serialize, JsonSchema)]
struct AuditOutput {
    name: String,
    version: String,
    dependencies_checked: u64,
    findings: Vec<Finding>,
}

fn format_findings(
    crate_name: &str,
    version: &str,
    findings: &[Finding],
    deps_checked: usize,
) -> String {
    let mut output = format!("# Security Audit: {} v{}\n\n", crate_name, version);

    if findings.is_empty() {
        output.push_str("No known vulnerabilities found.\n\n");
    } else {
        output.push_str("## Vulnerabilities Found\n\n");
        for f in findings {
            output.push_str(&format!("### {} -- {}\n\n", f.dep_name, f.vuln.id));

            if let Some(summary) = &f.vuln.summary {
                output.push_str(&format!("- **Summary**: {}\n", summary));
            }

            // Show CVSS severity if available
            if let Some(severity) = &f.vuln.severity
                && let Some(s) = severity.first()
            {
                output.push_str(&format!(
                    "- **Severity**: {} ({})\n",
                    s.severity_type, s.score
                ));
            }

            // Show fixed version if available
            if let Some(affected) = &f.vuln.affected {
                for a in affected {
                    if let Some(ranges) = &a.ranges {
                        for range in ranges {
                            for event in &range.events {
                                if let Some(fixed) = &event.fixed {
                                    output.push_str(&format!("- **Fixed in**: {}\n", fixed));
                                }
                            }
                        }
                    }
                }
            }

            // Show first advisory reference
            if let Some(refs) = &f.vuln.references {
                if let Some(r) = refs.iter().find(|r| r.ref_type == "ADVISORY") {
                    output.push_str(&format!("- **Advisory**: {}\n", r.url));
                } else if let Some(r) = refs.first() {
                    output.push_str(&format!("- **Reference**: {}\n", r.url));
                }
            }

            output.push('\n');
        }
    }

    // Summary
    let affected_deps: Vec<&str> = {
        let mut names: Vec<&str> = findings.iter().map(|f| f.dep_name.as_str()).collect();
        names.sort();
        names.dedup();
        names
    };

    output.push_str("## Summary\n\n");
    output.push_str(&format!("- **Dependencies checked**: {}\n", deps_checked));
    output.push_str(&format!(
        "- **Vulnerabilities found**: {}\n",
        findings.len()
    ));
    output.push_str(&format!(
        "- **Affected dependencies**: {}\n",
        affected_deps.len()
    ));

    output
}

pub fn build(state: Arc<AppState>) -> Tool {
    ToolBuilder::new("audit_dependencies")
        .title("Audit Dependencies")
        .description(
            "Check a crate's dependencies against the OSV.dev vulnerability database \
             (RustSec + GHSA + NVD). Returns known vulnerabilities for each dependency.",
        )
        .annotations(read_only_open_world())
        .output_schema(schema::<AuditOutput>())
        .icon("https://crates.io/assets/cargo.png")
        .extractor_handler(
            state,
            |State(state): State<Arc<AppState>>, Json(input): Json<AuditInput>| async move {
                // Resolve crate version
                let crate_response = state
                    .client
                    .get_crate(&input.name)
                    .await
                    .tool_context("Crates.io API error")?;

                let version = input
                    .version
                    .as_deref()
                    .unwrap_or(&crate_response.crate_data.max_version);

                // Fetch dependencies
                let deps = state
                    .client
                    .crate_dependencies(&input.name, version)
                    .await
                    .tool_context("Crates.io API error")?;

                // Filter out dev deps unless requested
                let deps_to_check: Vec<_> = deps
                    .iter()
                    .filter(|d| input.include_dev || d.kind != "dev")
                    .collect();

                let deps_checked = deps_to_check.len();

                // The crate itself first, then each dependency, in one batch.
                let names: Vec<&str> = std::iter::once(input.name.as_str())
                    .chain(deps_to_check.iter().map(|d| d.crate_id.as_str()))
                    .collect();
                let results = state
                    .osv_client
                    .query_packages_any(&names)
                    .await
                    .tool_context("OSV.dev API error")?;

                let findings: Vec<Finding> = names
                    .iter()
                    .zip(results)
                    .flat_map(|(name, vulns)| {
                        vulns.into_iter().map(move |vuln| Finding {
                            dep_name: (*name).to_string(),
                            vuln,
                        })
                    })
                    .collect();

                let output = format_findings(&input.name, version, &findings, deps_checked);
                let result = AuditOutput {
                    name: input.name,
                    version: version.to_string(),
                    dependencies_checked: deps_checked as u64,
                    findings,
                };
                structured(output, &result)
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

    fn test_state(crates_url: &str, osv_url: &str) -> Arc<AppState> {
        Arc::new(AppState {
            client: CratesIoClient::with_base_url(
                "test",
                Duration::from_millis(0),
                Duration::from_secs(30),
                crates_url,
            )
            .unwrap(),
            docsrs_client: DocsRsClient::with_base_url("test", Duration::from_secs(30), crates_url)
                .unwrap(),
            osv_client: OsvClient::with_base_url("test", Duration::from_secs(30), osv_url).unwrap(),
            docs_cache: DocsCache::new(10, Duration::from_secs(3600)),
            deps_cache: DepsCache::new(10, Duration::from_secs(900)),
            tool_budget: Duration::from_secs(30),
        })
    }

    /// Answers a `querybatch` with one empty result per query, so it fits
    /// any number of dependencies.
    struct NoVulns;

    impl wiremock::Respond for NoVulns {
        fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            let n = body["queries"].as_array().unwrap().len();
            let results: Vec<_> = (0..n).map(|_| serde_json::json!({})).collect();
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "results": results }))
        }
    }

    #[tokio::test]
    async fn audit_vulnerability_found() {
        let crates_server = MockServer::start().await;
        let osv_server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/crates/vuln-crate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "crate": {
                    "name": "vuln-crate",
                    "max_version": "0.1.0",
                    "description": "Vulnerable crate",
                    "downloads": 100,
                    "created_at": "2026-01-01T00:00:00.000000Z",
                    "updated_at": "2026-01-01T00:00:00.000000Z"
                },
                "versions": [{"num": "0.1.0", "yanked": false, "created_at": "2026-01-01T00:00:00.000000Z", "downloads": 100}]
            })))
            .mount(&crates_server)
            .await;

        Mock::given(method("GET"))
            .and(path("/crates/vuln-crate/0.1.0/dependencies"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "dependencies": []
            })))
            .mount(&crates_server)
            .await;

        Mock::given(method("POST"))
            .and(path("/querybatch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [
                    {"vulns": [{"id": "RUSTSEC-2024-0001", "modified": "2026-01-01T00:00:00Z"}]}
                ]
            })))
            .expect(1)
            .mount(&osv_server)
            .await;

        Mock::given(method("GET"))
            .and(path("/vulns/RUSTSEC-2024-0001"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "RUSTSEC-2024-0001",
                "summary": "Use-after-free in vuln-crate",
                "references": [{"type": "ADVISORY", "url": "https://rustsec.org/advisories/RUSTSEC-2024-0001.html"}]
            })))
            .expect(1)
            .mount(&osv_server)
            .await;

        let state = test_state(&crates_server.uri(), &osv_server.uri());
        let tool = super::build(state);
        let result = tool.call(serde_json::json!({"name": "vuln-crate"})).await;

        let text = result.all_text();
        assert!(!result.is_error);
        assert!(
            text.contains("RUSTSEC-2024-0001"),
            "advisory ID should appear in output, got: {text}"
        );
        assert!(text.contains("Vulnerabilities Found"));
    }

    #[tokio::test]
    async fn audit_include_dev_deps() {
        let crates_server = MockServer::start().await;
        let osv_server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/crates/my-crate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "crate": {
                    "name": "my-crate",
                    "max_version": "1.0.0",
                    "description": "Test crate",
                    "downloads": 100,
                    "created_at": "2026-01-01T00:00:00.000000Z",
                    "updated_at": "2026-01-01T00:00:00.000000Z"
                },
                "versions": [{"num": "1.0.0", "yanked": false, "created_at": "2026-01-01T00:00:00.000000Z", "downloads": 100}]
            })))
            .mount(&crates_server)
            .await;

        Mock::given(method("GET"))
            .and(path("/crates/my-crate/1.0.0/dependencies"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "dependencies": [
                    {"crate_id": "normal-dep", "req": "^1", "kind": "normal", "optional": false, "version_id": 1},
                    {"crate_id": "dev-dep", "req": "^1", "kind": "dev", "optional": false, "version_id": 2}
                ]
            })))
            .mount(&crates_server)
            .await;

        Mock::given(method("POST"))
            .and(path("/querybatch"))
            .respond_with(NoVulns)
            .mount(&osv_server)
            .await;

        let state = test_state(&crates_server.uri(), &osv_server.uri());

        // Default (include_dev=false): only normal dep counted
        let tool = super::build(Arc::clone(&state));
        let result = tool
            .call(serde_json::json!({"name": "my-crate", "include_dev": false}))
            .await;
        assert!(
            result.all_text().contains("Dependencies checked**: 1"),
            "without include_dev only normal dep should be counted"
        );

        // include_dev=true: normal + dev dep both counted
        let tool2 = super::build(state);
        let result2 = tool2
            .call(serde_json::json!({"name": "my-crate", "include_dev": true}))
            .await;
        assert!(
            result2.all_text().contains("Dependencies checked**: 2"),
            "with include_dev both deps should be counted"
        );
    }

    #[tokio::test]
    async fn audit_explicit_version_override() {
        let crates_server = MockServer::start().await;
        let osv_server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/crates/my-crate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "crate": {
                    "name": "my-crate",
                    "max_version": "2.0.0",
                    "description": "Test crate",
                    "downloads": 100,
                    "created_at": "2026-01-01T00:00:00.000000Z",
                    "updated_at": "2026-01-01T00:00:00.000000Z"
                },
                "versions": [
                    {"num": "2.0.0", "yanked": false, "created_at": "2026-06-01T00:00:00.000000Z", "downloads": 50},
                    {"num": "1.0.0", "yanked": false, "created_at": "2026-01-01T00:00:00.000000Z", "downloads": 50}
                ]
            })))
            .mount(&crates_server)
            .await;

        // Only the 1.0.0 endpoint is mocked -- if the tool incorrectly used 2.0.0 it would 404
        Mock::given(method("GET"))
            .and(path("/crates/my-crate/1.0.0/dependencies"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "dependencies": []
            })))
            .mount(&crates_server)
            .await;

        Mock::given(method("POST"))
            .and(path("/querybatch"))
            .respond_with(NoVulns)
            .mount(&osv_server)
            .await;

        let state = test_state(&crates_server.uri(), &osv_server.uri());
        let tool = super::build(state);
        let result = tool
            .call(serde_json::json!({"name": "my-crate", "version": "1.0.0"}))
            .await;

        let text = result.all_text();
        assert!(!result.is_error);
        assert!(
            text.contains("my-crate v1.0.0"),
            "audit header should use the overridden version 1.0.0, got: {text}"
        );
    }

    #[tokio::test]
    async fn audit_osv_error_surfaced() {
        let crates_server = MockServer::start().await;
        let osv_server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/crates/my-crate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "crate": {
                    "name": "my-crate",
                    "max_version": "1.0.0",
                    "description": "Test crate",
                    "downloads": 100,
                    "created_at": "2026-01-01T00:00:00.000000Z",
                    "updated_at": "2026-01-01T00:00:00.000000Z"
                },
                "versions": [{"num": "1.0.0", "yanked": false, "created_at": "2026-01-01T00:00:00.000000Z", "downloads": 100}]
            })))
            .mount(&crates_server)
            .await;

        Mock::given(method("GET"))
            .and(path("/crates/my-crate/1.0.0/dependencies"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "dependencies": []
            })))
            .mount(&crates_server)
            .await;

        // OSV returns a server error -- should surface as a tool error
        Mock::given(method("POST"))
            .and(path("/querybatch"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&osv_server)
            .await;

        let state = test_state(&crates_server.uri(), &osv_server.uri());
        let tool = super::build(state);
        let result = tool.call(serde_json::json!({"name": "my-crate"})).await;

        assert!(
            result.is_error,
            "OSV API error should surface as a tool error"
        );
    }

    #[tokio::test]
    async fn audit_batches_queries_and_fetches_each_advisory_once() {
        let crates_server = MockServer::start().await;
        let osv_server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/crates/my-crate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "crate": {
                    "name": "my-crate",
                    "max_version": "1.0.0",
                    "description": "Test crate",
                    "downloads": 100,
                    "created_at": "2026-01-01T00:00:00.000000Z",
                    "updated_at": "2026-01-01T00:00:00.000000Z"
                },
                "versions": [{"num": "1.0.0", "yanked": false, "created_at": "2026-01-01T00:00:00.000000Z", "downloads": 100}]
            })))
            .mount(&crates_server)
            .await;

        let deps: Vec<_> = (0..50)
            .map(|i| {
                serde_json::json!({
                    "crate_id": format!("dep-{i}"), "req": "^1", "kind": "normal",
                    "optional": false, "version_id": i
                })
            })
            .collect();
        Mock::given(method("GET"))
            .and(path("/crates/my-crate/1.0.0/dependencies"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "dependencies": deps })),
            )
            .mount(&crates_server)
            .await;

        // dep-3 and dep-7 share one advisory; everything else is clean.
        let results: Vec<_> = (0..51)
            .map(|i| match i {
                4 | 8 => serde_json::json!({"vulns": [{"id": "GHSA-shared"}]}),
                _ => serde_json::json!({}),
            })
            .collect();
        Mock::given(method("POST"))
            .and(path("/querybatch"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "results": results })),
            )
            .expect(1)
            .mount(&osv_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/vulns/GHSA-shared"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "GHSA-shared",
                "summary": "Shared advisory"
            })))
            .expect(1)
            .mount(&osv_server)
            .await;

        let state = test_state(&crates_server.uri(), &osv_server.uri());
        let result = super::build(state)
            .call(serde_json::json!({"name": "my-crate"}))
            .await;

        let text = result.all_text();
        assert!(!result.is_error, "{text}");
        assert!(text.contains("### dep-3 -- GHSA-shared"), "{text}");
        assert!(text.contains("### dep-7 -- GHSA-shared"), "{text}");
        assert!(text.contains("Dependencies checked**: 50"), "{text}");
        assert!(text.contains("Vulnerabilities found**: 2"), "{text}");
        // One batch plus one detail fetch, instead of 51 queries.
        assert_eq!(osv_server.received_requests().await.unwrap().len(), 2);
    }

    #[test]
    fn input_deserializes_without_version_key() {
        let input: super::AuditInput =
            serde_json::from_value(serde_json::json!({"name": "serde"})).unwrap();
        assert!(input.version.is_none());
    }
}
