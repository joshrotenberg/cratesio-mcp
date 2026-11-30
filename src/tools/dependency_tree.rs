//! Recursive dependency tree tool

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tower_mcp::{
    ResultExt, Tool, ToolBuilder,
    extract::{Json, State},
};

use crate::client::types::Dependency;
use crate::client::{CratesIoClient, Error as ClientError};
use crate::state::AppState;
use crate::tools::annotations::read_only_open_world;
use crate::tools::output::{schema, structured};

/// Input for getting a dependency tree
#[derive(Debug, Deserialize, JsonSchema)]
pub struct DependencyTreeInput {
    /// Crate name
    name: String,
    /// Version (default: latest)
    #[serde(default)]
    version: Option<String>,
    /// Maximum depth to recurse (default: 3, max: 5)
    max_depth: Option<u32>,
}

/// A node in the dependency tree used during BFS traversal.
#[derive(Debug, Serialize, JsonSchema)]
struct TreeNode {
    name: String,
    version: String,
    deps: Vec<TreeChild>,
}

/// A child reference in the formatted tree.
#[derive(Debug, Serialize, JsonSchema)]
struct TreeChild {
    name: String,
    req: String,
    optional: bool,
    /// None = not yet expanded (depth exceeded), Some = index into nodes vec
    node_idx: Option<usize>,
    seen: bool,
    circular: bool,
}

/// A crate whose version *and* dependency list are both known.
///
/// Only fully resolved crates go in, so a crate the walk gave up on renders as
/// an unexpanded leaf rather than as a crate with no dependencies.
struct ResolvedCrate {
    version: String,
    /// Shared with [`crate::deps_cache::DepsCache`], so caching costs a refcount
    /// rather than a copy of the list.
    deps: Arc<Vec<Dependency>>,
}

/// Machine-readable dependency graph and traversal statistics.
#[derive(Debug, Serialize, JsonSchema)]
struct DependencyTreeOutput {
    root_node: usize,
    requested_depth: u32,
    nodes: Vec<TreeNode>,
    direct_dependencies: u64,
    unique_crates: u64,
    tree_depth: u32,
    api_calls: u64,
    truncated: bool,
    /// Why the walk stopped early, if it did: `crate_cap`, `time_budget` or
    /// `version_lookup_failed`. `None` when the tree is complete to the
    /// requested depth.
    ///
    /// A plain `Option<String>` rather than a tagged enum: an enum-shaped
    /// output schema took the whole `tools/list` down once already (#164).
    truncated_reason: Option<String>,
}

const MAX_UNIQUE_CRATES: usize = 50;

/// Why a walk stopped before the tree was complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TruncationReason {
    /// Hit [`MAX_UNIQUE_CRATES`].
    CrateCap,
    /// Ran out of [`AppState::tool_budget`] before the walk finished.
    TimeBudget,
    /// A batch version lookup failed, so the level could not be resolved.
    VersionLookupFailed,
}

impl TruncationReason {
    /// Stable token for the structured output.
    fn as_str(self) -> &'static str {
        match self {
            Self::CrateCap => "crate_cap",
            Self::TimeBudget => "time_budget",
            Self::VersionLookupFailed => "version_lookup_failed",
        }
    }

    /// Reader-facing note appended to the formatted tree.
    fn note(self) -> String {
        match self {
            Self::CrateCap => format!(
                "\n> Note: tree truncated at {MAX_UNIQUE_CRATES} unique crates \
                 (graph is larger).\n"
            ),
            Self::TimeBudget => "\n> Note: tree truncated when the time budget for a single \
                 tool call ran out. Crates.io calls are rate limited, so a wide or deep graph \
                 can cost more time than one request is allowed. Resolved crates are cached, \
                 so asking again returns more of the tree; a smaller max_depth returns a \
                 complete one.\n"
                .to_string(),
            Self::VersionLookupFailed => "\n> Note: tree truncated because a crates.io version \
                 lookup failed. The tree above is complete up to that point.\n"
                .to_string(),
        }
    }
}

/// Resolve one crate's latest version, from the cache or a single `get_crate`.
async fn resolve_version(
    state: &AppState,
    name: &str,
    api_calls: &mut u64,
) -> Result<String, ClientError> {
    if let Some(version) = state.deps_cache.get_version(name).await {
        return Ok(version);
    }
    let response = state.client.get_crate(name).await?;
    *api_calls += 1;
    let version = response.crate_data.max_version;
    state.deps_cache.insert_version(name, &version).await;
    Ok(version)
}

/// Resolve the latest version of many crates at once.
///
/// Cache hits cost nothing. Misses go out through
/// [`CratesIoClient::crates_by_ids`], which resolves up to
/// [`CratesIoClient::MAX_IDS_PER_LOOKUP`] names per rate-limited call instead of
/// one call per name. That halving is the point: the rate limiter charges about
/// `--rate-limit-ms` per call regardless of how fast crates.io answers.
///
/// A name absent from the returned map does not exist on crates.io.
async fn resolve_versions(
    state: &AppState,
    names: &[String],
    api_calls: &mut u64,
) -> Result<HashMap<String, String>, ClientError> {
    let mut resolved: HashMap<String, String> = HashMap::with_capacity(names.len());
    let mut misses: Vec<String> = Vec::new();

    for name in names {
        match state.deps_cache.get_version(name).await {
            Some(version) => {
                resolved.insert(name.clone(), version);
            }
            None => misses.push(name.clone()),
        }
    }

    for chunk in misses.chunks(CratesIoClient::MAX_IDS_PER_LOOKUP) {
        let crates = state.client.crates_by_ids(chunk).await?;
        *api_calls += 1;
        for krate in crates {
            state
                .deps_cache
                .insert_version(&krate.name, &krate.max_version)
                .await;
            resolved.insert(krate.name, krate.max_version);
        }
    }

    Ok(resolved)
}

/// Read an exact version's dependency list, from the cache or a single call.
async fn fetch_deps(
    state: &AppState,
    name: &str,
    version: &str,
    api_calls: &mut u64,
) -> Result<Arc<Vec<Dependency>>, ClientError> {
    if let Some(deps) = state.deps_cache.get_deps(name, version).await {
        return Ok(deps);
    }
    let deps = Arc::new(state.client.crate_dependencies(name, version).await?);
    *api_calls += 1;
    state
        .deps_cache
        .insert_deps(name, version, Arc::clone(&deps))
        .await;
    Ok(deps)
}

/// Format the tree output recursively.
fn format_tree(
    nodes: &[TreeNode],
    node_idx: usize,
    prefix: &str,
    is_last: bool,
    is_root: bool,
    output: &mut String,
) {
    let node = &nodes[node_idx];

    if is_root {
        output.push_str(&format!("{} v{}\n", node.name, node.version));
    }

    for (i, child) in node.deps.iter().enumerate() {
        let child_is_last = i == node.deps.len() - 1;
        let connector = "+-- ";
        let child_prefix = if is_root {
            "".to_string()
        } else if is_last {
            format!("{}    ", prefix)
        } else {
            format!("{}|   ", prefix)
        };

        let suffix = if child.circular {
            " (circular)"
        } else if child.seen {
            " (seen)"
        } else {
            ""
        };
        let opt = if child.optional { " (optional)" } else { "" };

        output.push_str(&format!(
            "{}{}{} {}{}{}\n",
            child_prefix, connector, child.name, child.req, opt, suffix
        ));

        // Recurse into children that have been expanded
        if let Some(idx) = child.node_idx
            && !child.seen
            && !child.circular
        {
            format_tree(nodes, idx, &child_prefix, child_is_last, false, output);
        }
    }
}

pub fn build(state: Arc<AppState>) -> Tool {
    ToolBuilder::new("get_dependency_tree")
        .title("Get Dependency Tree")
        .description(
            "Get the full transitive dependency tree for a crate, recursively resolving \
             dependencies to a configurable depth. Shows the complete dependency footprint \
             with version requirements and deduplication markers.",
        )
        .annotations(read_only_open_world())
        .output_schema(schema::<DependencyTreeOutput>())
        .icon("https://crates.io/assets/cargo.png")
        .extractor_handler(
            state,
            |State(state): State<Arc<AppState>>,
             Json(input): Json<DependencyTreeInput>| async move {
                let max_depth = input.max_depth.unwrap_or(3).min(5);

                // Walking the graph costs roughly --rate-limit-ms per call, so
                // an unbounded walk outlives the request timeout and the caller
                // gets nothing. Stop at the budget and return what we have.
                let deadline = Instant::now() + state.tool_budget;
                let mut api_calls: u64 = 0;

                // Resolve root crate version
                let root_version = match input.version.as_deref() {
                    Some(version) => version.to_string(),
                    None => resolve_version(&state, &input.name, &mut api_calls)
                        .await
                        .tool_context("Crates.io API error")?,
                };

                let root_deps = fetch_deps(&state, &input.name, &root_version, &mut api_calls)
                    .await
                    .tool_context("Crates.io API error")?;

                // Cache: crate_name -> ResolvedCrate
                let mut cache: HashMap<String, ResolvedCrate> = HashMap::new();
                cache.insert(
                    input.name.clone(),
                    ResolvedCrate {
                        version: root_version.clone(),
                        deps: root_deps,
                    },
                );

                // Track which crates we've seen to avoid re-processing
                let mut queued: HashSet<String> = HashSet::new();
                queued.insert(input.name.clone());

                // Crates resolved at the current depth; their dependencies are
                // the next level. The walk is level-by-level rather than one
                // crate at a time so a whole level's versions resolve in one
                // batch call instead of one get_crate each.
                let mut frontier: Vec<String> = vec![input.name.clone()];
                let mut truncated_reason: Option<TruncationReason> = None;

                for _ in 0..max_depth {
                    // Collect the next level's not-yet-seen crate names.
                    let mut next: Vec<String> = Vec::new();
                    'gather: for name in &frontier {
                        let Some(resolved) = cache.get(name) else {
                            continue;
                        };
                        for dep in resolved.deps.iter().filter(|d| d.kind == "normal") {
                            if queued.contains(&dep.crate_id) {
                                continue;
                            }
                            if queued.len() >= MAX_UNIQUE_CRATES {
                                truncated_reason = Some(TruncationReason::CrateCap);
                                break 'gather;
                            }
                            queued.insert(dep.crate_id.clone());
                            next.push(dep.crate_id.clone());
                        }
                    }

                    if next.is_empty() {
                        break;
                    }
                    if Instant::now() >= deadline {
                        truncated_reason = Some(TruncationReason::TimeBudget);
                        break;
                    }

                    // One batch call for the whole level's versions.
                    let versions = match resolve_versions(&state, &next, &mut api_calls).await {
                        Ok(versions) => versions,
                        Err(_) => {
                            truncated_reason = Some(TruncationReason::VersionLookupFailed);
                            break;
                        }
                    };

                    let mut resolved_level: Vec<String> = Vec::with_capacity(next.len());
                    for name in &next {
                        if Instant::now() >= deadline {
                            truncated_reason = Some(TruncationReason::TimeBudget);
                            break;
                        }
                        // Absent from the batch result: no such crate. Skip it,
                        // and it renders as a leaf from its parent's dep list.
                        let Some(version) = versions.get(name) else {
                            continue;
                        };
                        // Skip a dep whose own dependencies cannot be read.
                        let Ok(deps) = fetch_deps(&state, name, version, &mut api_calls).await
                        else {
                            continue;
                        };
                        cache.insert(
                            name.clone(),
                            ResolvedCrate {
                                version: version.clone(),
                                deps,
                            },
                        );
                        resolved_level.push(name.clone());
                    }

                    // Resolve the level we already paid for, then stop.
                    if truncated_reason.is_some() {
                        break;
                    }
                    frontier = resolved_level;
                }

                let truncated = truncated_reason.is_some();

                // Build tree structure from cache
                // We build nodes bottom-up via a recursive function
                let mut nodes: Vec<TreeNode> = Vec::new();
                let mut node_map: HashMap<String, usize> = HashMap::new();
                let mut building: HashSet<String> = HashSet::new();

                fn build_node(
                    crate_name: &str,
                    cache: &HashMap<String, ResolvedCrate>,
                    nodes: &mut Vec<TreeNode>,
                    node_map: &mut HashMap<String, usize>,
                    building: &mut HashSet<String>,
                    depth: u32,
                    max_depth: u32,
                ) -> usize {
                    if let Some(&idx) = node_map.get(crate_name) {
                        return idx;
                    }

                    let resolved = match cache.get(crate_name) {
                        Some(r) => r,
                        None => {
                            // Crate not in cache (couldn't resolve)
                            let idx = nodes.len();
                            nodes.push(TreeNode {
                                name: crate_name.to_string(),
                                version: "?".to_string(),
                                deps: Vec::new(),
                            });
                            node_map.insert(crate_name.to_string(), idx);
                            return idx;
                        }
                    };

                    // Mark as being built (circular detection)
                    building.insert(crate_name.to_string());

                    let normal_deps: Vec<Dependency> = resolved
                        .deps
                        .iter()
                        .filter(|d| d.kind == "normal")
                        .cloned()
                        .collect();

                    let mut children = Vec::new();

                    for dep in &normal_deps {
                        if building.contains(&dep.crate_id) {
                            // Circular dependency
                            children.push(TreeChild {
                                name: dep.crate_id.clone(),
                                req: dep.req.clone(),
                                optional: dep.optional,
                                node_idx: None,
                                seen: false,
                                circular: true,
                            });
                        } else if node_map.contains_key(&dep.crate_id) {
                            // Already seen at a different point in the tree
                            children.push(TreeChild {
                                name: dep.crate_id.clone(),
                                req: dep.req.clone(),
                                optional: dep.optional,
                                node_idx: Some(node_map[&dep.crate_id]),
                                seen: true,
                                circular: false,
                            });
                        } else if depth + 1 > max_depth || !cache.contains_key(&dep.crate_id) {
                            // Depth exceeded or not resolved
                            children.push(TreeChild {
                                name: dep.crate_id.clone(),
                                req: dep.req.clone(),
                                optional: dep.optional,
                                node_idx: None,
                                seen: false,
                                circular: false,
                            });
                        } else {
                            // Recurse
                            let child_idx = build_node(
                                &dep.crate_id,
                                cache,
                                nodes,
                                node_map,
                                building,
                                depth + 1,
                                max_depth,
                            );
                            children.push(TreeChild {
                                name: dep.crate_id.clone(),
                                req: dep.req.clone(),
                                optional: dep.optional,
                                node_idx: Some(child_idx),
                                seen: false,
                                circular: false,
                            });
                        }
                    }

                    building.remove(crate_name);

                    let idx = nodes.len();
                    nodes.push(TreeNode {
                        name: crate_name.to_string(),
                        version: resolved.version.clone(),
                        deps: children,
                    });
                    node_map.insert(crate_name.to_string(), idx);
                    idx
                }

                let root_idx = build_node(
                    &input.name,
                    &cache,
                    &mut nodes,
                    &mut node_map,
                    &mut building,
                    0,
                    max_depth,
                );

                // Format tree output
                let mut output =
                    format!("# Dependency Tree: {} v{}\n\n", input.name, root_version);

                format_tree(&nodes, root_idx, "", true, true, &mut output);

                // Count stats
                let direct_deps = cache
                    .get(&input.name)
                    .map(|r| r.deps.iter().filter(|d| d.kind == "normal").count())
                    .unwrap_or(0);
                let unique_crates = cache.len() - 1; // exclude root

                // Calculate max depth reached
                fn calc_depth(
                    nodes: &[TreeNode],
                    idx: usize,
                    seen: &mut HashSet<usize>,
                ) -> u32 {
                    if seen.contains(&idx) {
                        return 0;
                    }
                    seen.insert(idx);
                    let node = &nodes[idx];
                    let mut max = 0;
                    for child in &node.deps {
                        if let Some(child_idx) = child.node_idx
                            && !child.seen
                            && !child.circular
                        {
                            let d = calc_depth(nodes, child_idx, seen);
                            max = max.max(d);
                        }
                    }
                    if node.deps.is_empty() { 0 } else { max + 1 }
                }

                let mut depth_seen = HashSet::new();
                let tree_depth = calc_depth(&nodes, root_idx, &mut depth_seen);

                output.push_str(&format!(
                    "\n## Summary\n\n\
                     - **Direct dependencies**: {}\n\
                     - **Total unique crates in tree**: {}\n\
                     - **Tree depth**: {}\n\
                     - **API calls made**: {}\n",
                    direct_deps, unique_crates, tree_depth, api_calls
                ));

                if let Some(reason) = truncated_reason {
                    output.push_str(&reason.note());
                }

                let result = DependencyTreeOutput {
                    root_node: root_idx,
                    requested_depth: max_depth,
                    nodes,
                    direct_dependencies: direct_deps as u64,
                    unique_crates: unique_crates as u64,
                    tree_depth,
                    api_calls,
                    truncated,
                    truncated_reason: truncated_reason.map(|r| r.as_str().to_string()),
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
    use crate::tools::dependency_tree::MAX_UNIQUE_CRATES;

    /// Mount the batch version lookup (`GET /crates?ids[]=...`) the walk uses
    /// to resolve a whole level in one call.
    ///
    /// Returns the given names at the given versions. A name left out is
    /// treated by the tool as a crate that does not exist on crates.io, which
    /// is exactly what the real endpoint does.
    async fn mount_batch_versions(server: &MockServer, crates: &[(&str, &str)]) {
        let body: Vec<serde_json::Value> = crates
            .iter()
            .map(|(name, version)| {
                serde_json::json!({
                    "name": name,
                    "max_version": version,
                    "description": "Test crate",
                    "downloads": 0,
                    "created_at": "2026-01-01T00:00:00.000000Z",
                    "updated_at": "2026-01-01T00:00:00.000000Z"
                })
            })
            .collect();
        let total = body.len();
        Mock::given(method("GET"))
            .and(path("/crates"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "crates": body,
                "meta": {"total": total}
            })))
            .mount(server)
            .await;
    }

    fn test_state(base_url: &str) -> Arc<AppState> {
        test_state_with_budget(base_url, Duration::from_secs(30))
    }

    /// Same state, with an explicit wall-clock budget for the walk.
    fn test_state_with_budget(base_url: &str, tool_budget: Duration) -> Arc<AppState> {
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
            osv_client: OsvClient::new("test", Duration::from_secs(30)).unwrap(),
            docs_cache: DocsCache::new(10, Duration::from_secs(3600)),
            deps_cache: DepsCache::new(10, Duration::from_secs(900)),
            tool_budget,
        })
    }

    #[tokio::test]
    async fn dependency_tree_basic() {
        let server = MockServer::start().await;

        mount_batch_versions(&server, &[("dep-a", "2.0.0"), ("dep-b", "1.0.0")]).await;

        // Root crate: my-crate v1.0.0 depends on dep-a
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
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/crates/my-crate/1.0.0/dependencies"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "dependencies": [
                    {"crate_id": "dep-a", "req": "^2.0", "kind": "normal", "optional": false, "version_id": 1}
                ]
            })))
            .mount(&server)
            .await;

        // dep-a v2.0.0 depends on dep-b
        Mock::given(method("GET"))
            .and(path("/crates/dep-a"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "crate": {
                    "name": "dep-a",
                    "max_version": "2.0.0",
                    "description": "Dep A",
                    "downloads": 50,
                    "created_at": "2026-01-01T00:00:00.000000Z",
                    "updated_at": "2026-01-01T00:00:00.000000Z"
                },
                "versions": [{"num": "2.0.0", "yanked": false, "created_at": "2026-01-01T00:00:00.000000Z", "downloads": 50}]
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/crates/dep-a/2.0.0/dependencies"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "dependencies": [
                    {"crate_id": "dep-b", "req": "^1.0", "kind": "normal", "optional": false, "version_id": 2}
                ]
            })))
            .mount(&server)
            .await;

        // dep-b v1.0.0 has no deps
        Mock::given(method("GET"))
            .and(path("/crates/dep-b"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "crate": {
                    "name": "dep-b",
                    "max_version": "1.0.0",
                    "description": "Dep B",
                    "downloads": 30,
                    "created_at": "2026-01-01T00:00:00.000000Z",
                    "updated_at": "2026-01-01T00:00:00.000000Z"
                },
                "versions": [{"num": "1.0.0", "yanked": false, "created_at": "2026-01-01T00:00:00.000000Z", "downloads": 30}]
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/crates/dep-b/1.0.0/dependencies"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "dependencies": []
            })))
            .mount(&server)
            .await;

        let state = test_state(&server.uri());
        let tool = super::build(state);
        let result = tool.call(serde_json::json!({"name": "my-crate"})).await;

        let text = result.all_text();
        assert!(text.contains("Dependency Tree: my-crate v1.0.0"));
        assert!(text.contains("dep-a"));
        assert!(text.contains("dep-b"));
        assert!(text.contains("Direct dependencies"));
        assert!(text.contains("Total unique crates in tree"));
    }

    #[tokio::test]
    async fn dependency_tree_with_seen_deps() {
        let server = MockServer::start().await;

        mount_batch_versions(
            &server,
            &[
                ("dep-a", "1.0.0"),
                ("dep-b", "1.0.0"),
                ("dep-shared", "1.0.0"),
            ],
        )
        .await;

        // Root depends on dep-a and dep-b, both depend on dep-shared
        Mock::given(method("GET"))
            .and(path("/crates/root"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "crate": {
                    "name": "root",
                    "max_version": "1.0.0",
                    "description": "Root",
                    "downloads": 100,
                    "created_at": "2026-01-01T00:00:00.000000Z",
                    "updated_at": "2026-01-01T00:00:00.000000Z"
                },
                "versions": [{"num": "1.0.0", "yanked": false, "created_at": "2026-01-01T00:00:00.000000Z", "downloads": 100}]
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/crates/root/1.0.0/dependencies"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "dependencies": [
                    {"crate_id": "dep-a", "req": "^1", "kind": "normal", "optional": false, "version_id": 1},
                    {"crate_id": "dep-b", "req": "^1", "kind": "normal", "optional": false, "version_id": 2}
                ]
            })))
            .mount(&server)
            .await;

        // dep-a depends on dep-shared
        Mock::given(method("GET"))
            .and(path("/crates/dep-a"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "crate": {
                    "name": "dep-a",
                    "max_version": "1.0.0",
                    "description": "Dep A",
                    "downloads": 50,
                    "created_at": "2026-01-01T00:00:00.000000Z",
                    "updated_at": "2026-01-01T00:00:00.000000Z"
                },
                "versions": [{"num": "1.0.0", "yanked": false, "created_at": "2026-01-01T00:00:00.000000Z", "downloads": 50}]
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/crates/dep-a/1.0.0/dependencies"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "dependencies": [
                    {"crate_id": "dep-shared", "req": "^1", "kind": "normal", "optional": false, "version_id": 3}
                ]
            })))
            .mount(&server)
            .await;

        // dep-b depends on dep-shared
        Mock::given(method("GET"))
            .and(path("/crates/dep-b"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "crate": {
                    "name": "dep-b",
                    "max_version": "1.0.0",
                    "description": "Dep B",
                    "downloads": 30,
                    "created_at": "2026-01-01T00:00:00.000000Z",
                    "updated_at": "2026-01-01T00:00:00.000000Z"
                },
                "versions": [{"num": "1.0.0", "yanked": false, "created_at": "2026-01-01T00:00:00.000000Z", "downloads": 30}]
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/crates/dep-b/1.0.0/dependencies"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "dependencies": [
                    {"crate_id": "dep-shared", "req": "^1", "kind": "normal", "optional": false, "version_id": 3}
                ]
            })))
            .mount(&server)
            .await;

        // dep-shared has no deps
        Mock::given(method("GET"))
            .and(path("/crates/dep-shared"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "crate": {
                    "name": "dep-shared",
                    "max_version": "1.0.0",
                    "description": "Shared",
                    "downloads": 200,
                    "created_at": "2026-01-01T00:00:00.000000Z",
                    "updated_at": "2026-01-01T00:00:00.000000Z"
                },
                "versions": [{"num": "1.0.0", "yanked": false, "created_at": "2026-01-01T00:00:00.000000Z", "downloads": 200}]
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/crates/dep-shared/1.0.0/dependencies"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "dependencies": []
            })))
            .mount(&server)
            .await;

        let state = test_state(&server.uri());
        let tool = super::build(state);
        let result = tool.call(serde_json::json!({"name": "root"})).await;

        let text = result.all_text();
        assert!(text.contains("dep-shared"));
        // dep-shared should appear as (seen) in one of the branches
        assert!(text.contains("(seen)"));
    }

    #[tokio::test]
    async fn dependency_tree_max_depth_zero() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/crates/my-crate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "crate": {
                    "name": "my-crate",
                    "max_version": "1.0.0",
                    "description": "Test",
                    "downloads": 100,
                    "created_at": "2026-01-01T00:00:00.000000Z",
                    "updated_at": "2026-01-01T00:00:00.000000Z"
                },
                "versions": [{"num": "1.0.0", "yanked": false, "created_at": "2026-01-01T00:00:00.000000Z", "downloads": 100}]
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/crates/my-crate/1.0.0/dependencies"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "dependencies": [
                    {"crate_id": "dep-a", "req": "^1", "kind": "normal", "optional": false, "version_id": 1}
                ]
            })))
            .mount(&server)
            .await;

        let state = test_state(&server.uri());
        let tool = super::build(state);
        let result = tool
            .call(serde_json::json!({"name": "my-crate", "max_depth": 0}))
            .await;

        let text = result.all_text();
        // Should show root and direct deps but not recurse further
        assert!(text.contains("Dependency Tree: my-crate v1.0.0"));
        assert!(text.contains("dep-a"));
    }

    #[tokio::test]
    async fn dependency_tree_depth_limit() {
        let server = MockServer::start().await;

        mount_batch_versions(
            &server,
            &[("d1", "1.0.0"), ("d2", "1.0.0"), ("d3", "1.0.0")],
        )
        .await;

        // root → d1 → d2; d2 depends on d3 which must NOT be fetched when max_depth=2
        Mock::given(method("GET"))
            .and(path("/crates/root"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "crate": {
                    "name": "root",
                    "max_version": "1.0.0",
                    "description": "Root",
                    "downloads": 100,
                    "created_at": "2026-01-01T00:00:00.000000Z",
                    "updated_at": "2026-01-01T00:00:00.000000Z"
                },
                "versions": [{"num": "1.0.0", "yanked": false, "created_at": "2026-01-01T00:00:00.000000Z", "downloads": 100}]
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/crates/root/1.0.0/dependencies"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "dependencies": [
                    {"crate_id": "d1", "req": "^1", "kind": "normal", "optional": false, "version_id": 1}
                ]
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/crates/d1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "crate": {
                    "name": "d1",
                    "max_version": "1.0.0",
                    "description": "D1",
                    "downloads": 50,
                    "created_at": "2026-01-01T00:00:00.000000Z",
                    "updated_at": "2026-01-01T00:00:00.000000Z"
                },
                "versions": [{"num": "1.0.0", "yanked": false, "created_at": "2026-01-01T00:00:00.000000Z", "downloads": 50}]
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/crates/d1/1.0.0/dependencies"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "dependencies": [
                    {"crate_id": "d2", "req": "^1", "kind": "normal", "optional": false, "version_id": 2}
                ]
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/crates/d2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "crate": {
                    "name": "d2",
                    "max_version": "1.0.0",
                    "description": "D2",
                    "downloads": 30,
                    "created_at": "2026-01-01T00:00:00.000000Z",
                    "updated_at": "2026-01-01T00:00:00.000000Z"
                },
                "versions": [{"num": "1.0.0", "yanked": false, "created_at": "2026-01-01T00:00:00.000000Z", "downloads": 30}]
            })))
            .mount(&server)
            .await;

        // d2 declares d3 as a dep; BFS will store this in cache for d2 but must not
        // then fetch d3 (d2 is popped at depth 2 >= max_depth)
        Mock::given(method("GET"))
            .and(path("/crates/d2/1.0.0/dependencies"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "dependencies": [
                    {"crate_id": "d3", "req": "^1", "kind": "normal", "optional": false, "version_id": 3}
                ]
            })))
            .mount(&server)
            .await;

        // d3 is intentionally NOT mocked -- the BFS must not request it
        let state = test_state(&server.uri());
        let tool = super::build(state);
        let result = tool
            .call(serde_json::json!({"name": "root", "max_depth": 2}))
            .await;

        let text = result.all_text();
        assert!(!result.is_error);
        assert!(text.contains("d1"), "d1 should appear in tree");
        assert!(text.contains("d2"), "d2 should appear in tree");
        // d3 appears as an unexpanded leaf (not in cache) -- its subtree is not walked
        assert!(text.contains("d3"), "d3 should appear as a leaf entry");
    }

    #[tokio::test]
    async fn dependency_tree_not_found_transitive_dep() {
        let server = MockServer::start().await;

        // dep-missing is deliberately absent: the batch endpoint returns only
        // crates that exist, so the walk must treat a missing name as
        // unresolvable rather than erroring the whole request.
        mount_batch_versions(&server, &[("dep-ok", "1.0.0")]).await;

        Mock::given(method("GET"))
            .and(path("/crates/my-crate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "crate": {
                    "name": "my-crate",
                    "max_version": "1.0.0",
                    "description": "Test",
                    "downloads": 100,
                    "created_at": "2026-01-01T00:00:00.000000Z",
                    "updated_at": "2026-01-01T00:00:00.000000Z"
                },
                "versions": [{"num": "1.0.0", "yanked": false, "created_at": "2026-01-01T00:00:00.000000Z", "downloads": 100}]
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/crates/my-crate/1.0.0/dependencies"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "dependencies": [
                    {"crate_id": "dep-ok", "req": "^1", "kind": "normal", "optional": false, "version_id": 1},
                    {"crate_id": "dep-missing", "req": "^2", "kind": "normal", "optional": false, "version_id": 2}
                ]
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/crates/dep-ok"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "crate": {
                    "name": "dep-ok",
                    "max_version": "1.0.0",
                    "description": "OK dep",
                    "downloads": 50,
                    "created_at": "2026-01-01T00:00:00.000000Z",
                    "updated_at": "2026-01-01T00:00:00.000000Z"
                },
                "versions": [{"num": "1.0.0", "yanked": false, "created_at": "2026-01-01T00:00:00.000000Z", "downloads": 50}]
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/crates/dep-ok/1.0.0/dependencies"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "dependencies": []
            })))
            .mount(&server)
            .await;

        // dep-missing returns 404 -- BFS skips it (Err(_) => continue) so it
        // ends up absent from cache and rendered as a leaf by build_node
        Mock::given(method("GET"))
            .and(path("/crates/dep-missing"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        let state = test_state(&server.uri());
        let tool = super::build(state);
        let result = tool.call(serde_json::json!({"name": "my-crate"})).await;

        let text = result.all_text();
        assert!(!result.is_error);
        assert!(
            text.contains("dep-ok"),
            "resolved dep should appear in tree"
        );
        // dep-missing was skipped in BFS but still declared in root's dep list;
        // build_node renders it as a leaf (not-in-cache path)
        assert!(
            text.contains("dep-missing"),
            "not-found transitive dep should appear as a leaf in tree"
        );
    }

    #[test]
    fn input_deserializes_without_version_key() {
        let input: super::DependencyTreeInput =
            serde_json::from_value(serde_json::json!({"name": "serde"})).unwrap();
        assert!(input.version.is_none());
    }

    #[tokio::test]
    async fn dependency_tree_truncated_at_cap() {
        use wiremock::matchers::path_regex;

        let server = MockServer::start().await;

        // Root has 51 direct deps (dep-0 through dep-50), which exceeds MAX_UNIQUE_CRATES=50
        let deps: Vec<serde_json::Value> = (0..=50)
            .map(|i| {
                serde_json::json!({
                    "crate_id": format!("dep-{}", i),
                    "req": "^1.0",
                    "kind": "normal",
                    "optional": false,
                    "version_id": i + 1
                })
            })
            .collect();

        Mock::given(method("GET"))
            .and(path("/crates/root"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "crate": {
                    "name": "root",
                    "max_version": "1.0.0",
                    "description": "Root",
                    "downloads": 100,
                    "created_at": "2026-01-01T00:00:00.000000Z",
                    "updated_at": "2026-01-01T00:00:00.000000Z"
                },
                "versions": [{"num": "1.0.0", "yanked": false, "created_at": "2026-01-01T00:00:00.000000Z", "downloads": 100}]
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/crates/root/1.0.0/dependencies"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "dependencies": deps
            })))
            .mount(&server)
            .await;

        // One batch lookup resolves every dep-N version.
        let dep_versions: Vec<(String, &str)> =
            (0..=50).map(|i| (format!("dep-{i}"), "1.0.0")).collect();
        let dep_versions: Vec<(&str, &str)> = dep_versions
            .iter()
            .map(|(name, version)| (name.as_str(), *version))
            .collect();
        mount_batch_versions(&server, &dep_versions).await;

        // Catch-all for any dep-N dependencies (no sub-deps)
        Mock::given(method("GET"))
            .and(path_regex(r"^/crates/dep-\d+/1\.0\.0/dependencies$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "dependencies": []
            })))
            .mount(&server)
            .await;

        let state = test_state(&server.uri());
        let tool = super::build(state);
        let result = tool.call(serde_json::json!({"name": "root"})).await;

        let text = result.all_text();
        assert!(!result.is_error);
        // Truncation note must appear
        assert!(
            text.contains("Note: tree truncated at 50 unique crates"),
            "expected truncation note in output:\n{}",
            text
        );
        // Calls are bounded by the cap and by batching: root get_crate (1) plus
        // root dependencies (1) plus one batch version lookup for the level
        // plus one dependencies call per capped dep. The old per-crate
        // get_crate would have doubled the tail.
        let requests = server.received_requests().await.unwrap();
        assert!(
            requests.len() <= 2 + 1 + MAX_UNIQUE_CRATES,
            "expected <= {} API calls, got {}",
            2 + 1 + MAX_UNIQUE_CRATES,
            requests.len()
        );

        // The whole level's versions came from one batch call, not one per
        // crate. This is the assertion that would fail if the walk regressed
        // to calling get_crate per dependency.
        let batch_calls = requests
            .iter()
            .filter(|r| r.url.path() == "/crates")
            .count();
        assert_eq!(batch_calls, 1, "expected exactly one batch version lookup");
        // `/crates/dep-0` exactly, not `/crates/dep-0/1.0.0/dependencies`.
        let per_crate_calls = requests
            .iter()
            .filter(|r| {
                let path = r.url.path();
                path.starts_with("/crates/dep-") && path.matches('/').count() == 2
            })
            .count();
        assert_eq!(
            per_crate_calls, 0,
            "no dependency should be resolved with its own get_crate call"
        );
    }
    /// A budget already spent must still return the root and its dependency
    /// list, marked truncated, rather than walking on past the request timeout.
    #[tokio::test]
    async fn dependency_tree_truncates_before_the_first_level_on_a_spent_budget() {
        let server = MockServer::start().await;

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
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/crates/my-crate/1.0.0/dependencies"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "dependencies": [
                    {"crate_id": "dep-a", "req": "^2.0", "kind": "normal", "optional": false, "version_id": 1}
                ]
            })))
            .mount(&server)
            .await;

        mount_batch_versions(&server, &[("dep-a", "2.0.0")]).await;

        let state = test_state_with_budget(&server.uri(), Duration::ZERO);
        let tool = super::build(state);
        let result = tool.call(serde_json::json!({"name": "my-crate"})).await;

        assert!(!result.is_error, "a spent budget must not be an error");

        let text = result.all_text();
        assert!(
            text.contains("Dependency Tree: my-crate v1.0.0"),
            "root must still be rendered:\n{text}"
        );
        assert!(
            text.contains("dep-a"),
            "the root's declared deps must still be listed:\n{text}"
        );
        assert!(
            text.contains("time budget"),
            "expected the time-budget note:\n{text}"
        );

        let structured = result.structured_content.expect("structured output");
        assert_eq!(structured["truncated"], true);
        assert_eq!(structured["truncated_reason"], "time_budget");

        // Nothing beyond the root was fetched.
        let requests = server.received_requests().await.unwrap();
        assert_eq!(
            requests.len(),
            2,
            "expected only the root's two calls, got {:?}",
            requests.iter().map(|r| r.url.path()).collect::<Vec<_>>()
        );
    }

    /// A budget that runs out *during* a level stops the per-crate dependency
    /// calls, not just the level entry.
    #[tokio::test]
    async fn dependency_tree_truncates_mid_level_on_the_time_budget() {
        let server = MockServer::start().await;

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
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/crates/my-crate/1.0.0/dependencies"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "dependencies": [
                    {"crate_id": "dep-a", "req": "^1", "kind": "normal", "optional": false, "version_id": 1}
                ]
            })))
            .mount(&server)
            .await;

        // The batch lookup itself overruns the budget, so the walk must stop
        // before spending a dependencies call on dep-a.
        Mock::given(method("GET"))
            .and(path("/crates"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({
                        "crates": [{
                            "name": "dep-a",
                            "max_version": "1.0.0",
                            "description": "Dep A",
                            "downloads": 0,
                            "created_at": "2026-01-01T00:00:00.000000Z",
                            "updated_at": "2026-01-01T00:00:00.000000Z"
                        }],
                        "meta": {"total": 1}
                    }))
                    .set_delay(Duration::from_millis(300)),
            )
            .mount(&server)
            .await;

        let state = test_state_with_budget(&server.uri(), Duration::from_millis(50));
        let tool = super::build(state);
        let result = tool.call(serde_json::json!({"name": "my-crate"})).await;

        assert!(!result.is_error);
        let structured = result.structured_content.expect("structured output");
        assert_eq!(structured["truncated_reason"], "time_budget");

        let paths: Vec<String> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| r.url.path().to_string())
            .collect();
        assert!(
            !paths
                .iter()
                .any(|p| p == "/crates/dep-a/1.0.0/dependencies"),
            "the overrun must stop the per-crate calls: {paths:?}"
        );
    }

    /// A complete tree reports no truncation reason at all.
    #[tokio::test]
    async fn dependency_tree_reports_no_reason_when_complete() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/crates/solo"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "crate": {
                    "name": "solo",
                    "max_version": "1.0.0",
                    "description": "No deps",
                    "downloads": 1,
                    "created_at": "2026-01-01T00:00:00.000000Z",
                    "updated_at": "2026-01-01T00:00:00.000000Z"
                },
                "versions": [{"num": "1.0.0", "yanked": false, "created_at": "2026-01-01T00:00:00.000000Z", "downloads": 1}]
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/crates/solo/1.0.0/dependencies"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"dependencies": []})),
            )
            .mount(&server)
            .await;

        let state = test_state(&server.uri());
        let tool = super::build(state);
        let result = tool.call(serde_json::json!({"name": "solo"})).await;

        assert!(!result.is_error);
        let structured = result
            .structured_content
            .as_ref()
            .expect("structured output");
        assert_eq!(structured["truncated"], false);
        assert!(
            structured["truncated_reason"].is_null(),
            "a complete tree has no reason: {}",
            structured["truncated_reason"]
        );
        assert!(!result.all_text().contains("Note: tree truncated"));
    }

    /// The second identical call must cost nothing: every version and
    /// dependency list it needs is already cached. This is what turns a
    /// truncated cold walk into a complete warm one.
    #[tokio::test]
    async fn dependency_tree_second_call_makes_no_requests() {
        let server = MockServer::start().await;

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
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/crates/my-crate/1.0.0/dependencies"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "dependencies": [
                    {"crate_id": "dep-a", "req": "^2.0", "kind": "normal", "optional": false, "version_id": 1}
                ]
            })))
            .mount(&server)
            .await;

        mount_batch_versions(&server, &[("dep-a", "2.0.0")]).await;

        Mock::given(method("GET"))
            .and(path("/crates/dep-a/2.0.0/dependencies"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"dependencies": []})),
            )
            .mount(&server)
            .await;

        let state = test_state(&server.uri());
        let tool = super::build(state);

        let first = tool.call(serde_json::json!({"name": "my-crate"})).await;
        assert!(!first.is_error);
        let after_first = server.received_requests().await.unwrap().len();
        assert!(after_first > 0, "the cold call must actually fetch");

        let second = tool.call(serde_json::json!({"name": "my-crate"})).await;
        assert!(!second.is_error);
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            after_first,
            "the warm call must make no crates.io requests"
        );

        // Same tree both times. Only the summary differs, because the warm
        // call honestly reports that it made no API calls.
        let tree_of = |text: &str| {
            text.split("## Summary")
                .next()
                .unwrap_or_default()
                .to_string()
        };
        assert_eq!(tree_of(&first.all_text()), tree_of(&second.all_text()));
        assert_eq!(
            second.structured_content.expect("structured output")["api_calls"],
            0,
            "a fully cached walk reports no API calls"
        );
    }
}
