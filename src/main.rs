use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::http::HeaderName;
use clap::{Parser, Subcommand, ValueEnum};
use cratesio_mcp::middleware::{ClientKey, ClientThrottleConfig, ClientThrottleLayer};
use cratesio_mcp::{middleware, prompts, resources, state::AppState, tools};
use tower::ServiceBuilder;
use tower::timeout::TimeoutLayer;
use tower_mcp::protocol::{
    CacheScope, CompleteParams, CompleteResult, Completion, CompletionReference, DeprecationInfo,
};
use tower_mcp::{HttpTransport, McpRouter, McpTracingLayer, StdioTransport};
use tower_resilience::bulkhead::BulkheadLayer;
use tower_resilience::ratelimiter::RateLimiterLayer;

mod plugin;

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Transport {
    Stdio,
    Http,
}

/// Subcommands. Absent means "run the server", which is the behavior every
/// existing invocation relies on.
#[derive(Subcommand, Debug)]
enum Command {
    /// Manage this server's registration with Claude Code and Codex
    Plugin(plugin::PluginArgs),

    /// Deprecated alias for `plugin install`.
    ///
    /// Hidden from help but still accepted: the crate is published, so an
    /// `init` line written down before the rename keeps working.
    #[command(hide = true)]
    Init(plugin::InitArgs),
}

/// The version `--version` prints and the one `serverInfo` reports.
///
/// Bound in one place so the two cannot drift. A published image is asked
/// what it is through the flag; a connected client reads `serverInfo`, and
/// the two disagreeing would be worse than having no flag at all.
const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Parser, Debug)]
#[command(name = "cratesio-mcp")]
#[command(version = VERSION)]
#[command(about = "MCP server for querying crates.io", long_about = None)]
struct Args {
    /// Transport to use
    #[arg(short, long, default_value = "stdio")]
    transport: Transport,

    /// Maximum concurrent requests across all clients together. 0 disables
    /// the global concurrency cap.
    ///
    /// A backstop, not the main control: --per-client-max-concurrent is what
    /// keeps one caller from starving the rest. This one exists so total
    /// in-flight work stays bounded whatever the mix of clients, so it is set
    /// well above the per-client cap. Requests wait up to 500 ms for a slot
    /// before being refused.
    #[arg(long, default_value = "64")]
    max_concurrent: usize,

    /// Rate limit interval between crates.io API calls (in milliseconds)
    #[arg(long, default_value = "1000")]
    rate_limit_ms: u64,

    /// Minimum interval between docs.rs requests (in milliseconds), shared by
    /// all sessions. 0 disables pacing.
    #[arg(long, default_value = "500")]
    docs_rs_rate_limit_ms: u64,

    /// Minimum interval between OSV.dev requests (in milliseconds), shared by
    /// all sessions. 0 disables pacing.
    #[arg(long, default_value = "100")]
    osv_rate_limit_ms: u64,

    /// Minimum interval between raw GitHub requests made while looking for a
    /// changelog (in milliseconds), shared by all sessions. 0 disables pacing.
    #[arg(long, default_value = "100")]
    github_rate_limit_ms: u64,

    /// Log level
    #[arg(short, long, default_value = "info")]
    log_level: String,

    /// HTTP host to bind to (use 0.0.0.0 for public access)
    #[arg(long, default_value = "127.0.0.1")]
    host: String,

    /// HTTP port to bind to
    #[arg(short, long, default_value = "3000")]
    port: u16,

    /// Request timeout in seconds (inbound requests, all transports)
    #[arg(long, default_value = "30")]
    request_timeout_secs: u64,

    /// Per-request timeout in seconds for all outbound HTTP calls
    /// (crates.io, docs.rs, OSV.dev). Applies on all transports including stdio.
    #[arg(long, default_value = "30")]
    http_timeout_secs: u64,

    /// Minimal mode - only register tools (no prompts, resources, or completions).
    /// Use this to work around Claude Code MCP tool discovery issues.
    /// See: https://github.com/anthropics/claude-code/issues/2682
    #[arg(long, default_value = "false")]
    minimal: bool,

    /// Enable response caching for tool calls (HTTP transport only)
    #[arg(long, default_value = "true")]
    cache_enabled: bool,

    /// Cache TTL in seconds (how long cached responses are valid)
    #[arg(long, default_value = "300")]
    cache_ttl_secs: u64,

    /// Maximum number of cached responses
    #[arg(long, default_value = "200")]
    cache_max_size: usize,

    /// Maximum number of cached docs.rs rustdoc JSON entries
    #[arg(long, default_value = "10")]
    docs_cache_max_entries: usize,

    /// TTL for cached docs.rs rustdoc JSON entries (in seconds)
    #[arg(long, default_value = "3600")]
    docs_cache_ttl_secs: u64,

    /// Maximum number of cached crate version and dependency-list entries.
    /// Used by graph-walking tools (get_dependency_tree) to avoid repeating
    /// rate-limited crates.io calls across requests.
    #[arg(long, default_value = "1000")]
    deps_cache_max_entries: usize,

    /// TTL for cached crate version and dependency-list entries (in seconds)
    #[arg(long, default_value = "900")]
    deps_cache_ttl_secs: u64,

    /// Fraction of --request-timeout-secs a single multi-call tool may spend
    /// before it returns a partial result. Below 1.0 so the tool answers
    /// instead of being cut off by the request timeout.
    #[arg(long, default_value = "0.7")]
    tool_budget_fraction: f64,

    /// Log the client IP and User-Agent of a sampled subset of HTTP requests
    /// (HTTP transport only). Off by default; enable for diagnosing the source
    /// of unexpected traffic. Logs end-user IP addresses when on.
    #[arg(long, default_value = "false")]
    log_requests: bool,

    /// Inbound requests per second accepted across all clients together.
    /// 0 disables the global rate limit.
    ///
    /// A backstop over the per-client limits, so the default sits well above
    /// what one client is allowed. Until #213 was fixed this had no effect at
    /// all on the HTTP transport; it is deliberately not set near observed
    /// traffic, because an aggregate limit that binds in normal operation
    /// rejects real users rather than abusers.
    #[arg(long, default_value = "100")]
    inbound_rate_limit_rps: u32,

    /// Inbound requests per second accepted from any one client
    /// (HTTP transport only). 0 disables the per-client rate limit.
    ///
    /// Without this, one caller looping requests fills the global budget and
    /// every other client is rejected. See issue #208.
    #[arg(long, default_value = "10")]
    per_client_rate_limit_rps: u32,

    /// Requests any one client may have in flight at once (HTTP transport
    /// only). 0 disables the per-client concurrency cap.
    ///
    /// Matters more than the rate limit: a graph-walking tool can run for
    /// tens of seconds, so a single client holding every slot blocks
    /// everyone else for the duration.
    #[arg(long, default_value = "8")]
    per_client_max_concurrent: u32,

    /// How long a request waits for per-client budget before being refused
    /// (HTTP transport only). 0 refuses the instant a limit is reached.
    ///
    /// Agents routinely fire several tool calls in parallel, so refusing at
    /// once would fail ordinary bursts. This matches the wait the global
    /// bulkhead and rate limiter already use.
    #[arg(long, default_value = "500")]
    per_client_max_wait_ms: u64,

    /// Header naming the originating client, used to key the per-client
    /// limits (HTTP transport only). Defaults to empty, which keys on the
    /// TCP peer address.
    ///
    /// Only set this when something in front of this server overwrites the
    /// header on every request: behind Fly Proxy that is `fly-client-ip`,
    /// behind a reverse proxy you control it may be `x-forwarded-for`. On a
    /// deployment exposed directly, any header a client sends is one the
    /// client chose, so keying on it lets a caller mint unlimited budget.
    /// The peer address cannot be forged, which is why it is the default.
    ///
    /// Also settable as CRATESIO_MCP_CLIENT_IP_HEADER, which is how the
    /// Fly deployment opts in without baking the choice into a Docker image
    /// that is also published for anyone to run.
    #[arg(long, env = "CRATESIO_MCP_CLIENT_IP_HEADER", default_value = "")]
    client_ip_header: String,

    #[command(subcommand)]
    command: Option<Command>,
}

#[tokio::main]
async fn main() -> Result<(), tower_mcp::BoxError> {
    let args = Args::parse();

    // `plugin` only edits client configuration and exits. Handle it before the
    // tracing subscriber and shared state below, none of which it needs.
    if let Some(command) = &args.command {
        let result = match command {
            Command::Plugin(plugin_args) => plugin::run(plugin_args),
            Command::Init(init_args) => plugin::run_init(init_args),
        };
        // Report via Display and exit, rather than returning the error. The
        // default reporting for a `main` error uses Debug, which renders these
        // multi-line messages with escaped newlines.
        match result {
            Ok(code) => std::process::exit(code),
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        }
    }

    // Initialize tracing
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive(format!("cratesio_mcp={}", args.log_level).parse()?)
                .add_directive(format!("tower_mcp={}", args.log_level).parse()?),
        )
        .with_writer(std::io::stderr)
        .init();

    tracing::info!(
        transport = ?args.transport,
        max_concurrent = args.max_concurrent,
        rate_limit_ms = args.rate_limit_ms,
        docs_rs_rate_limit_ms = args.docs_rs_rate_limit_ms,
        osv_rate_limit_ms = args.osv_rate_limit_ms,
        github_rate_limit_ms = args.github_rate_limit_ms,
        "Starting cratesio-mcp server"
    );

    // Create shared state with rate limiting for crates.io API
    let rate_limit = Duration::from_millis(args.rate_limit_ms);
    let http_timeout = Duration::from_secs(args.http_timeout_secs);
    let docs_cache_ttl = Duration::from_secs(args.docs_cache_ttl_secs);
    let deps_cache_ttl = Duration::from_secs(args.deps_cache_ttl_secs);
    let tool_budget = tool_budget(args.request_timeout_secs, args.tool_budget_fraction);
    let state = Arc::new(
        AppState::new(
            rate_limit,
            http_timeout,
            args.docs_cache_max_entries,
            docs_cache_ttl,
            args.deps_cache_max_entries,
            deps_cache_ttl,
            tool_budget,
        )
        .map_err(|e| format!("Failed to create state: {}", e))?
        .with_upstream_intervals(
            Duration::from_millis(args.docs_rs_rate_limit_ms),
            Duration::from_millis(args.osv_rate_limit_ms),
            Duration::from_millis(args.github_rate_limit_ms),
        ),
    );

    // Build all tools
    let search_tool = tools::search::build(state.clone());
    let info_tool = tools::info::build(state.clone());
    let versions_tool = tools::versions::build(state.clone());
    let deps_tool = tools::dependencies::build(state.clone());
    let reverse_deps_tool = tools::reverse_deps::build(state.clone());
    let downloads_tool = tools::downloads::build(state.clone());
    let owners_tool = tools::owners::build(state.clone());
    let summary_tool = tools::summary::build(state.clone());
    let authors_tool = tools::authors::build(state.clone());
    let user_tool = tools::user::build(state.clone());
    let readme_tool = tools::readme::build(state.clone());
    let categories_tool = tools::categories::build(state.clone());
    let keywords_tool = tools::keywords::build(state.clone());
    let version_downloads_tool = tools::version_downloads::build(state.clone());
    let version_detail_tool = tools::version_detail::build(state.clone());
    let category_tool = tools::category::build(state.clone());
    let keyword_detail_tool = tools::keyword_detail::build(state.clone());
    let get_crate_docs_tool = tools::crate_docs::build(state.clone());
    let get_doc_item_tool = tools::doc_item::build(state.clone());
    let search_docs_tool = tools::search_docs::build(state.clone());
    let audit_tool = tools::audit::build(state.clone());
    let features_tool = tools::features::build(state.clone());
    let user_stats_tool = tools::user_stats::build(state.clone());
    let compare_tool = tools::compare::build(state.clone());
    let dependency_tree_tool = tools::dependency_tree::build(state.clone());
    let get_crate_health_tool = tools::health_check::build(state.clone());
    let get_alternatives_tool = tools::alternatives::build(state.clone());
    let changelog_tool = tools::changelog::build(state.clone());
    let release_timeline_tool = tools::release_timeline::build(state.clone());

    // Create base router with tools (always registered)
    let instructions = if args.minimal {
        "MCP server for querying crates.io - the Rust package registry.\n\n\
         Available tools:\n\
         - search_crates: Find crates by name/keywords\n\
         - get_crate_info: Get detailed crate information\n\
         - get_crate_versions: Get version history\n\
         - get_crate_readme: Get README content for a crate\n\
         - get_dependencies: Get dependencies for a version\n\
         - get_reverse_dependencies: Find crates that depend on this crate\n\
         - get_downloads: Get download statistics\n\
         - get_owners: Get crate owners/maintainers\n\
         - get_summary: Get crates.io global statistics\n\
         - get_crate_authors: Get authors for a crate version\n\
         - get_user: Get a user's profile\n\
         - get_categories: Browse crates.io categories\n\
         - get_keywords: Browse crates.io keywords\n\
         - get_version_downloads: Daily download stats for a specific version\n\
         - get_crate_version: Detailed metadata for a specific version\n\
         - get_category: Details about a specific category\n\
         - get_keyword: Details about a specific keyword\n\
         - get_crate_docs: Browse crate documentation structure from docs.rs\n\
         - get_doc_item: Get full documentation for a specific item from docs.rs\n\
         - search_docs: Search for items by name within a crate's docs\n\
         - audit_dependencies: Check deps against OSV.dev vulnerability database\n\
         - get_crate_features: Get feature flags for a crate version\n\
         - get_user_stats: Get download statistics for a crates.io user\n\
         - compare_crates: Compare two or more crates side by side\n\
         - get_dependency_tree: Get full transitive dependency tree for a crate\n\
         - get_crate_health: Comprehensive health report for a crate\n\
         - get_alternatives: Find and compare alternative crates for a given crate\n\
         - get_crate_changelog: Fetch changelog from a crate's GitHub repository\n\
         - get_release_timeline: Registry-metadata version diff (features, MSRV, yanked, cadence)\n\n\
         (Running in minimal mode - resources, prompts, and completions disabled)"
    } else {
        "MCP server for querying crates.io - the Rust package registry.\n\n\
         Available tools:\n\
         - search_crates: Find crates by name/keywords\n\
         - get_crate_info: Get detailed crate information\n\
         - get_crate_versions: Get version history\n\
         - get_crate_readme: Get README content for a crate\n\
         - get_dependencies: Get dependencies for a version\n\
         - get_reverse_dependencies: Find crates that depend on this crate\n\
         - get_downloads: Get download statistics\n\
         - get_owners: Get crate owners/maintainers\n\
         - get_summary: Get crates.io global statistics\n\
         - get_crate_authors: Get authors for a crate version\n\
         - get_user: Get a user's profile\n\
         - get_categories: Browse crates.io categories\n\
         - get_keywords: Browse crates.io keywords\n\
         - get_version_downloads: Daily download stats for a specific version\n\
         - get_crate_version: Detailed metadata for a specific version\n\
         - get_category: Details about a specific category\n\
         - get_keyword: Details about a specific keyword\n\
         - get_crate_docs: Browse crate documentation structure from docs.rs\n\
         - get_doc_item: Get full documentation for a specific item from docs.rs\n\
         - search_docs: Search for items by name within a crate's docs\n\
         - audit_dependencies: Check deps against OSV.dev vulnerability database\n\
         - get_crate_features: Get feature flags for a crate version\n\
         - get_user_stats: Get download statistics for a crates.io user\n\
         - compare_crates: Compare two or more crates side by side\n\
         - get_dependency_tree: Get full transitive dependency tree for a crate\n\
         - get_crate_health: Comprehensive health report for a crate\n\
         - get_alternatives: Find and compare alternative crates for a given crate\n\
         - get_crate_changelog: Fetch changelog from a crate's GitHub repository\n\
         - get_release_timeline: Registry-metadata version diff (features, MSRV, yanked, cadence)\n\n\
         Resources:\n\
         - crates://{name}/info: Get crate info as a resource\n\
         - crates://{name}/readme: Get README content for a crate\n\
         - crates://{name}/docs: Get documentation structure for a crate\n\n\
         Use the prompts for guided analysis:\n\
         - analyze_crate: Comprehensive crate analysis\n\
         - compare_crates_analysis: Compare multiple crates\n\
         - stack_review: Evaluate a set of crates as a cohesive stack\n\
         - evaluate_dependencies: Evaluate project dependencies for health and security\n\
         - recommend_crates: Find and evaluate crates for a use case\n\
         - migration_guide: Generate a migration guide between two crates"
    };

    let mut router = McpRouter::new()
        .server_info("cratesio-mcp", VERSION)
        .instructions(instructions)
        // The tool/resource/prompt definitions are static for the process lifetime.
        // Final-protocol clients can safely reuse their discovery responses.
        .list_ttl(3_600_000)
        .cache_scope(CacheScope::Public)
        .logging_deprecated(DeprecationInfo {
            since: Some("2026-07-28".to_string()),
            message: Some(
                "MCP logging is deprecated; use stderr or OpenTelemetry-compatible tracing."
                    .to_string(),
            ),
            remove_in: None,
            replacement: Some("stderr or OpenTelemetry".to_string()),
        })
        .tool(search_tool)
        .tool(info_tool)
        .tool(versions_tool)
        .tool(deps_tool)
        .tool(reverse_deps_tool)
        .tool(downloads_tool)
        .tool(owners_tool)
        .tool(summary_tool)
        .tool(authors_tool)
        .tool(user_tool)
        .tool(readme_tool)
        .tool(categories_tool)
        .tool(keywords_tool)
        .tool(version_downloads_tool)
        .tool(version_detail_tool)
        .tool(category_tool)
        .tool(keyword_detail_tool)
        .tool(get_crate_docs_tool)
        .tool(get_doc_item_tool)
        .tool(search_docs_tool)
        .tool(audit_tool)
        .tool(features_tool)
        .tool(user_stats_tool)
        .tool(compare_tool)
        .tool(dependency_tree_tool)
        .tool(get_crate_health_tool)
        .tool(get_alternatives_tool)
        .tool(changelog_tool)
        .tool(release_timeline_tool);

    // Add resources, prompts, and completions unless in minimal mode
    // Minimal mode works around Claude Code MCP tool discovery issues
    // See: https://github.com/anthropics/claude-code/issues/2682
    if !args.minimal {
        // Build resources
        let crate_info_template = resources::crate_info::build(state.clone());
        let readme_template = resources::readme::build(state.clone());
        let docs_template = resources::docs::build(state.clone());

        // Build prompts
        let analyze_prompt = prompts::analyze::build();
        let compare_prompt = prompts::compare::build();
        let stack_review_prompt = prompts::stack_review::build();
        let evaluate_dependencies_prompt = prompts::evaluate_dependencies::build();
        let recommend_prompt = prompts::recommend::build();
        let migration_guide_prompt = prompts::migration_guide::build();

        // Popular crates for completion suggestions
        let popular_crates = vec![
            "serde",
            "tokio",
            "anyhow",
            "thiserror",
            "clap",
            "tracing",
            "reqwest",
            "axum",
            "tower",
            "hyper",
            "futures",
            "async-trait",
            "rand",
            "regex",
            "chrono",
            "uuid",
            "log",
            "env_logger",
            "syn",
            "quote",
            "proc-macro2",
            "bytes",
            "http",
            "tonic",
            "prost",
            "sqlx",
            "diesel",
            "actix-web",
            "rocket",
            "warp",
            "tide",
            "poem",
            "salvo",
        ];

        router = router
            .resource_template(crate_info_template)
            .resource_template(readme_template)
            .resource_template(docs_template)
            .prompt(analyze_prompt)
            .prompt(compare_prompt)
            .prompt(stack_review_prompt)
            .prompt(evaluate_dependencies_prompt)
            .prompt(recommend_prompt)
            .prompt(migration_guide_prompt)
            // Completion handler for crate name suggestions
            .completion_handler(move |params: CompleteParams| {
                let popular = popular_crates.clone();
                async move {
                    let prefix = params.argument.value.to_lowercase();

                    // Filter popular crates by prefix
                    let suggestions: Vec<String> = popular
                        .iter()
                        .filter(|name| name.starts_with(&prefix))
                        .take(10)
                        .map(|name| name.to_string())
                        .collect();

                    // Log what we're completing for
                    match &params.reference {
                        CompletionReference::Prompt { name } => {
                            tracing::debug!(%name, %prefix, "Completing prompt argument");
                        }
                        CompletionReference::Resource { uri } => {
                            tracing::debug!(%uri, %prefix, "Completing resource URI");
                        }
                        _ => {
                            tracing::debug!(%prefix, "Completing unknown reference type");
                        }
                    }

                    Ok(CompleteResult {
                        completion: Completion {
                            values: suggestions,
                            total: None,
                            has_more: Some(false),
                        },
                        meta: None,
                    })
                }
            });

        tracing::info!("Full mode: resources, prompts, and completions enabled");
    } else {
        tracing::info!(
            "Minimal mode: only tools registered (workaround for Claude Code MCP issues)"
        );
    }

    let router = router;

    match args.transport {
        Transport::Stdio => {
            tracing::info!("Serving over stdio");
            // build_with_handle, never build: it is the only constructor
            // that stores the limiter in the layer, so every layer() call
            // clones a handle to one shared bucket. build() leaves the layer
            // to construct a bucket inside layer(), and tower-mcp's HTTP
            // transport calls layer() once per request, so each request met a
            // full allowance and the limit never applied (#213).
            let (rate_limiter, _rate_limiter) = RateLimiterLayer::builder()
                .limit_for_period(inbound_limit(args.inbound_rate_limit_rps))
                .refresh_period(Duration::from_secs(1))
                .timeout_duration(Duration::from_millis(500))
                .build_with_handle()
                .map_err(|e| format!("--inbound-rate-limit-rps is unusable: {e}"))?;

            // Shared semaphore, for the reason given above the rate limiter.
            let (bulkhead, _bulkhead) = BulkheadLayer::builder()
                .max_concurrent_calls(concurrency_limit(args.max_concurrent))
                .max_wait_duration(Duration::from_millis(500))
                .build_with_handle()
                .map_err(|e| format!("--max-concurrent is unusable: {e}"))?;

            // No per-client throttle here: stdio is one local client, so
            // there is nobody to be fair to.
            let mut transport = StdioTransport::new(router).layer(
                ServiceBuilder::new()
                    .layer(TimeoutLayer::new(Duration::from_secs(
                        args.request_timeout_secs,
                    )))
                    .layer(rate_limiter)
                    .layer(bulkhead)
                    .into_inner(),
            );
            transport.run().await?;
        }
        Transport::Http => {
            let addr = format!("{}:{}", args.host, args.port);

            // Empty means "key on the peer address alone". Anything else has
            // to be a valid header name; failing at startup is better than
            // silently keying every client onto one bucket.
            let client_ip_header: Option<HeaderName> = if args.client_ip_header.is_empty() {
                None
            } else {
                Some(args.client_ip_header.parse().map_err(|_| {
                    format!(
                        "--client-ip-header is not a valid header name: {}",
                        args.client_ip_header
                    )
                })?)
            };

            tracing::info!(
                %addr,
                cache_enabled = args.cache_enabled,
                cache_ttl_secs = args.cache_ttl_secs,
                cache_max_size = args.cache_max_size,
                inbound_rate_limit_rps = args.inbound_rate_limit_rps,
                per_client_rate_limit_rps = args.per_client_rate_limit_rps,
                per_client_max_concurrent = args.per_client_max_concurrent,
                per_client_max_wait_ms = args.per_client_max_wait_ms,
                client_ip_header = client_ip_header
                    .as_ref()
                    .map_or("<peer address>", HeaderName::as_str),
                "Serving over HTTP"
            );

            // Build tower middleware stack for request protection:
            //
            // 1. TimeoutLayer - Request timeout protection
            // 2. RateLimiterLayer - Limits requests per second (token bucket)
            // 3. BulkheadLayer - Limits concurrent in-flight requests
            // 4. CacheLayer - Response caching for tool calls (optional)
            //
            // These layers compose naturally with tower-mcp's Service implementation.
            // The HTTP transport's CatchError wrapper converts middleware errors
            // to JSON-RPC error responses.
            //
            // tower-resilience layers use composite error types that wrap both
            // the layer's own errors and the inner service error, making them
            // compatible with tower-mcp's Infallible error type.
            //
            // Note: CircuitBreakerLayer could be added for downstream service failures
            // (e.g., crates.io API), but McpRouter returns Infallible so the breaker
            // would need a custom failure classifier to inspect response content.
            // build_with_handle, never build: it is the only constructor
            // that stores the limiter in the layer, so every layer() call
            // clones a handle to one shared bucket. build() leaves the layer
            // to construct a bucket inside layer(), and tower-mcp's HTTP
            // transport calls layer() once per request, so each request met a
            // full allowance and the limit never applied (#213).
            let (rate_limiter, _rate_limiter) = RateLimiterLayer::builder()
                .limit_for_period(inbound_limit(args.inbound_rate_limit_rps))
                .refresh_period(Duration::from_secs(1))
                .timeout_duration(Duration::from_millis(500))
                .build_with_handle()
                .map_err(|e| format!("--inbound-rate-limit-rps is unusable: {e}"))?;

            // Per-client limits, keyed by ClientKey. This sits OUTSIDE the
            // global limiter and bulkhead below: keyed limiting placed
            // inside them would let a heavy client take a global token or a
            // bulkhead slot before being refused per-key, which does not
            // relieve the starvation in #208 at all.
            let client_throttle = ClientThrottleLayer::new(ClientThrottleConfig {
                rate_limit_rps: args.per_client_rate_limit_rps,
                max_concurrent: args.per_client_max_concurrent,
                max_wait: Duration::from_millis(args.per_client_max_wait_ms),
                ..ClientThrottleConfig::default()
            });

            // Shared semaphore, for the reason given above the rate limiter.
            let (bulkhead, _bulkhead) = BulkheadLayer::builder()
                .max_concurrent_calls(concurrency_limit(args.max_concurrent))
                .max_wait_duration(Duration::from_millis(500))
                .build_with_handle()
                .map_err(|e| format!("--max-concurrent is unusable: {e}"))?;

            // Response caching for tool calls, plus the correlation-id repair
            // that a shared response cache needs. One store is shared across
            // every HTTP session, and only tool calls get a key that can hit.
            //
            // The two come as one stack on purpose: a hit replays the stored
            // RouterResponse whole, correlation id included, so a cache applied
            // without the repair answers the caller with another request's id
            // (#199). See src/middleware.rs.
            let cache = middleware::response_cache_stack(
                args.cache_max_size,
                Duration::from_secs(args.cache_ttl_secs),
            );

            let builder = ServiceBuilder::new()
                // Outer layers (applied first on request, last on response)
                .layer(TimeoutLayer::new(Duration::from_secs(
                    args.request_timeout_secs,
                )))
                .layer(client_throttle)
                .layer(rate_limiter)
                .layer(bulkhead);

            // Conditionally add cache layer.
            // Optional sessions (clients that don't carry mcp-session-id, e.g.
            // Codex CLI, Cursor, can still call tools) are the default in
            // tower-mcp 0.10+; use require_sessions() to opt into strict mode.
            // See: https://github.com/joshrotenberg/cratesio-mcp/issues/61
            //
            // auto_reinitialize_sessions: when a client presents an unknown
            // session id (e.g. after a deploy/restart wipes the in-memory store),
            // the server transparently re-initializes it instead of returning
            // -32005, so the client continues without a reconnect storm. This is
            // the standalone mitigation for the GET / churn in #97 (no external
            // SessionStore required for our single-instance deployment).
            //
            // bridge_extension carries ClientKey from the HTTP request's
            // extensions into the per-request MCP extensions. Without it the
            // keyed layer above sees nothing: the MCP-level stack operates on
            // parsed MCP requests and never on HTTP headers, which is the same
            // reason request-origin logging lives outside the MCP service.
            let transport = if args.cache_enabled {
                HttpTransport::new(router)
                    .disable_origin_validation()
                    .auto_reinitialize_sessions(true)
                    .bridge_extension::<ClientKey>()
                    .layer(
                        builder
                            .layer(cache)
                            .layer(McpTracingLayer::new())
                            .into_inner(),
                    )
            } else {
                HttpTransport::new(router)
                    .disable_origin_validation()
                    .auto_reinitialize_sessions(true)
                    .bridge_extension::<ClientKey>()
                    .layer(builder.layer(McpTracingLayer::new()).into_inner())
            };

            // Take over routing (instead of `transport.serve`) so we can
            // optionally add an HTTP-level middleware that logs the real client
            // IP. The MCP-level `.layer()` stack above operates on parsed MCP
            // requests and never sees `/health` or raw HTTP headers, so
            // request-origin logging has to live out here, outside the MCP
            // service. Off by default: it logs end-user IPs, so it is opt-in
            // via --log-requests for diagnosing unexpected traffic.
            let mut app = transport.into_router();
            if args.log_requests {
                tracing::info!(
                    "HTTP request-origin logging enabled (sampled 1 in {HTTP_LOG_SAMPLE_RATE})"
                );
                app = app.layer(axum::middleware::from_fn(log_http_request));
            }

            app = app.layer(axum::middleware::from_fn_with_state(
                client_ip_header,
                attach_client_key,
            ));

            let listener = tokio::net::TcpListener::bind(&addr).await?;
            tracing::info!("MCP HTTP transport listening on {}", addr);
            // into_make_service_with_connect_info so the per-client key can
            // fall back to the TCP peer address when no client-IP header is
            // configured or present.
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await?;
        }
    }

    Ok(())
}

/// Sample rate for HTTP request-origin logging: 1 of every N requests is logged
/// at INFO. The `/health` endpoint is polled continuously by the platform and
/// any uptime monitors, so logging every request would flood the logs; sampling
/// keeps the volume bounded while still surfacing the source IP and User-Agent
/// of any high-frequency caller.
const HTTP_LOG_SAMPLE_RATE: u64 = 50;

/// Axum middleware that tags each request with the [`ClientKey`] the
/// per-client limits are keyed on.
///
/// Runs for every request, including `/health`, because it is cheap and the
/// MCP-level layer simply ignores a key it is not configured to use. The key
/// reaches that layer through `HttpTransport::bridge_extension`.
async fn attach_client_key(
    axum::extract::State(header): axum::extract::State<Option<HeaderName>>,
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    // Read ConnectInfo straight out of the extensions rather than extracting
    // it: it is absent whenever the app is served without connect info, and
    // that is a missing fallback, not a request to reject.
    let peer = req
        .extensions()
        .get::<axum::extract::ConnectInfo<SocketAddr>>()
        .map(|axum::extract::ConnectInfo(addr)| addr.ip());
    let key = middleware::client_key(req.headers(), header.as_ref(), peer);
    req.extensions_mut().insert(key);
    next.run(req).await
}

/// Axum middleware that logs the originating client of a sampled subset of HTTP
/// requests. Behind Fly.io the TCP peer is the Fly proxy, so the real client
/// address arrives in the `Fly-Client-IP` header (falling back to
/// `X-Forwarded-For`). Used to identify high-volume callers (e.g. health-check
/// pollers) that never reach the MCP-level tracing layer.
async fn log_http_request(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    if COUNTER
        .fetch_add(1, Ordering::Relaxed)
        .is_multiple_of(HTTP_LOG_SAMPLE_RATE)
    {
        let headers = req.headers();
        let client_ip = headers
            .get("fly-client-ip")
            .or_else(|| headers.get("x-forwarded-for"))
            .and_then(|v| v.to_str().ok())
            .unwrap_or("unknown");
        let user_agent = headers
            .get(axum::http::header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("unknown");
        tracing::info!(
            client_ip,
            user_agent,
            method = %req.method(),
            path = req.uri().path(),
            sampled_1_in = HTTP_LOG_SAMPLE_RATE,
            "HTTP request (sampled)"
        );
    }

    next.run(req).await
}

/// Allowance standing in for "no global limit".
///
/// Neither tower-resilience layer has an off switch, and a limit of 0 means
/// zero permits: it refuses every request rather than allowing every
/// request. Since 0.13 both builders reject 0 outright, so a server
/// configured that way would now fail to start instead of silently refusing
/// everything, but either way 0 cannot be passed through. A billion is
/// unreachable here, so it is the off switch both flags document.
const UNLIMITED: usize = 1_000_000_000;

/// Translate `--inbound-rate-limit-rps` into a token allowance, where 0
/// means unlimited rather than nothing.
fn inbound_limit(rps: u32) -> usize {
    if rps == 0 { UNLIMITED } else { rps as usize }
}

/// Translate `--max-concurrent` into a permit count, where 0 means unlimited
/// rather than nothing.
fn concurrency_limit(max_concurrent: usize) -> usize {
    if max_concurrent == 0 {
        UNLIMITED
    } else {
        max_concurrent
    }
}

/// Smallest tool budget worth handing out. A fraction small enough to land
/// below this leaves no room for even the first few rate-limited calls, so
/// clamp instead of handing a tool a budget it is guaranteed to blow.
const MIN_TOOL_BUDGET: Duration = Duration::from_secs(5);

/// Wall-clock budget a single multi-call tool may spend, as a fraction of the
/// inbound request timeout.
///
/// The gap matters: a graph-walking tool pays roughly `--rate-limit-ms` per
/// outbound call and has to serialize, format and write its answer after the
/// last one. Spending the whole request timeout on the walk means the response
/// is still being built when the timeout fires, so the caller gets nothing.
///
/// A non-finite or non-positive fraction falls back to the full timeout,
/// clamped as below; the result never exceeds the timeout and never drops
/// below [`MIN_TOOL_BUDGET`].
fn tool_budget(request_timeout_secs: u64, fraction: f64) -> Duration {
    let timeout = Duration::from_secs(request_timeout_secs);
    let fraction = if fraction.is_finite() && fraction > 0.0 {
        fraction.min(1.0)
    } else {
        1.0
    };
    let budget = timeout.mul_f64(fraction);
    budget.clamp(MIN_TOOL_BUDGET.min(timeout), timeout)
}

#[cfg(test)]
mod cli_tests {
    use super::*;
    use clap::CommandFactory;

    /// Both flags document 0 as "disables", and a limit of 0 would refuse
    /// every request instead, which is the opposite.
    #[test]
    fn a_zero_limit_means_unlimited_not_nothing() {
        assert_eq!(inbound_limit(0), UNLIMITED);
        assert_eq!(inbound_limit(10), 10);
        assert_eq!(concurrency_limit(0), UNLIMITED);
        assert_eq!(concurrency_limit(64), 64);
        assert!(
            inbound_limit(0) > inbound_limit(1_000_000),
            "0 must be the largest allowance, not the smallest"
        );
        assert!(
            concurrency_limit(0) > concurrency_limit(1_000_000),
            "0 must be the largest allowance, not the smallest"
        );
    }

    /// The two global limits are a backstop over the per-client ones, so
    /// each must sit above its per-client counterpart. Equal defaults would
    /// mean one well-behaved client could exhaust the whole server.
    #[test]
    fn the_global_limits_sit_above_the_per_client_ones() {
        let args = Args::parse_from(["cratesio-mcp"]);
        assert!(
            args.inbound_rate_limit_rps > args.per_client_rate_limit_rps,
            "global {} vs per-client {}",
            args.inbound_rate_limit_rps,
            args.per_client_rate_limit_rps
        );
        assert!(
            args.max_concurrent > args.per_client_max_concurrent as usize,
            "global {} vs per-client {}",
            args.max_concurrent,
            args.per_client_max_concurrent
        );
    }

    #[test]
    fn tool_budget_leaves_room_under_the_request_timeout() {
        // The documented defaults: 30 s request timeout, 0.7 fraction.
        assert_eq!(tool_budget(30, 0.7), Duration::from_secs(21));
    }

    #[test]
    fn tool_budget_never_exceeds_the_request_timeout() {
        assert_eq!(tool_budget(30, 1.0), Duration::from_secs(30));
        assert_eq!(tool_budget(30, 4.0), Duration::from_secs(30));
    }

    #[test]
    fn tool_budget_falls_back_on_a_nonsense_fraction() {
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert_eq!(
                tool_budget(30, bad),
                Duration::from_secs(30),
                "fraction {bad} should fall back to the full timeout"
            );
        }
    }

    #[test]
    fn tool_budget_clamps_up_to_the_floor() {
        // 0.01 of 30 s is 300 ms, far too little to make any call.
        assert_eq!(tool_budget(30, 0.01), MIN_TOOL_BUDGET);
    }

    #[test]
    fn tool_budget_never_exceeds_a_timeout_below_the_floor() {
        // A request timeout under the floor wins: handing out more than the
        // timeout would guarantee the cutoff we are trying to avoid.
        assert_eq!(tool_budget(2, 0.7), Duration::from_secs(2));
        assert_eq!(tool_budget(2, 1.0), Duration::from_secs(2));
    }

    #[test]
    fn deps_cache_and_budget_flags_parse() {
        let args = Args::parse_from([
            "cratesio-mcp",
            "--deps-cache-max-entries",
            "250",
            "--deps-cache-ttl-secs",
            "60",
            "--tool-budget-fraction",
            "0.5",
        ]);
        assert_eq!(args.deps_cache_max_entries, 250);
        assert_eq!(args.deps_cache_ttl_secs, 60);
        assert_eq!(args.tool_budget_fraction, 0.5);
    }

    #[test]
    fn deps_cache_and_budget_defaults_are_documented_values() {
        let args = Args::parse_from(["cratesio-mcp"]);
        assert_eq!(args.deps_cache_max_entries, 1000);
        assert_eq!(args.deps_cache_ttl_secs, 900);
        assert_eq!(args.tool_budget_fraction, 0.7);
    }

    /// clap's own consistency checks: duplicate flags, bad defaults, a
    /// subcommand that collides with a top-level argument.
    #[test]
    fn arg_definitions_are_internally_consistent() {
        Args::command().debug_assert();
    }

    /// Adding a subcommand must not disturb the documented bare invocation.
    #[test]
    fn bare_invocation_still_runs_the_server() {
        let args = Args::parse_from(["cratesio-mcp"]);
        assert!(args.command.is_none(), "no subcommand means run the server");
        assert!(matches!(args.transport, Transport::Stdio));
        assert_eq!(args.port, 3000);
        assert_eq!(args.host, "127.0.0.1");
    }

    #[test]
    fn documented_server_flags_still_parse() {
        let args = Args::parse_from([
            "cratesio-mcp",
            "--transport",
            "http",
            "--host",
            "0.0.0.0",
            "--port",
            "8080",
            "--log-requests",
        ]);
        assert!(args.command.is_none());
        assert!(matches!(args.transport, Transport::Http));
        assert_eq!(args.host, "0.0.0.0");
        assert_eq!(args.port, 8080);
        assert!(args.log_requests);
    }

    fn plugin_args(argv: &[&str]) -> plugin::PluginArgs {
        let args = Args::parse_from(argv);
        match args.command {
            Some(Command::Plugin(plugin)) => plugin,
            other => panic!("expected the plugin subcommand, got {other:?}"),
        }
    }

    /// The four verbs, in the names `mcp-repl plugin` uses.
    #[test]
    fn every_plugin_verb_parses() {
        for (verb, expected) in [
            ("install", plugin::Action::Install),
            ("update", plugin::Action::Update),
            ("uninstall", plugin::Action::Uninstall),
            ("status", plugin::Action::Status),
        ] {
            let plugin = plugin_args(&["cratesio-mcp", "plugin", verb]);
            assert_eq!(plugin.action, expected, "`plugin {verb}` must parse");
        }
    }

    #[test]
    fn plugin_defaults_to_stdio_under_the_documented_name() {
        let plugin = plugin_args(&["cratesio-mcp", "plugin", "install"]);
        // No default: a mutation makes the caller name a client, which is
        // checked where the selection is resolved rather than by clap.
        assert_eq!(plugin.provider, None);
        assert_eq!(plugin.mode, plugin::Mode::Stdio);
        assert_eq!(plugin.name, "cratesio-mcp");
        assert_eq!(plugin.scope, plugin::Scope::User);
        assert!(!plugin.dry_run);
        assert!(!plugin.print);
        assert!(!plugin.json);
    }

    /// The group's flags are global, so they are accepted after the verb.
    #[test]
    fn plugin_flags_are_accepted_after_the_verb() {
        let plugin = plugin_args(&[
            "cratesio-mcp",
            "plugin",
            "install",
            "--provider",
            "codex",
            "--mode",
            "hosted",
            "--name",
            "crates",
            "--scope",
            "project",
            "--dry-run",
            "--json",
        ]);
        assert_eq!(plugin.action, plugin::Action::Install);
        assert_eq!(plugin.provider, Some(plugin::Selection::Codex));
        assert_eq!(plugin.mode, plugin::Mode::Hosted);
        assert_eq!(plugin.name, "crates");
        assert_eq!(plugin.scope, plugin::Scope::Project);
        assert!(plugin.dry_run);
        assert!(plugin.json);
    }

    /// And before it, since that is where a reader of `--help` sees them.
    #[test]
    fn plugin_flags_are_accepted_before_the_verb() {
        let plugin = plugin_args(&[
            "cratesio-mcp",
            "plugin",
            "--provider",
            "both",
            "--json",
            "status",
        ]);
        assert_eq!(plugin.action, plugin::Action::Status);
        assert_eq!(plugin.provider, Some(plugin::Selection::Both));
        assert!(plugin.json);
    }

    #[test]
    fn plugin_rejects_an_unknown_provider() {
        assert!(
            Args::try_parse_from(["cratesio-mcp", "plugin", "install", "--provider", "cursor"])
                .is_err(),
            "an unsupported client must be rejected rather than silently ignored"
        );
    }

    /// `all` was `init`'s word for it. The new flag takes `both`, so the old
    /// value has to fail loudly rather than be read as something else.
    #[test]
    fn plugin_rejects_inits_all_value() {
        assert!(
            Args::try_parse_from(["cratesio-mcp", "plugin", "install", "--provider", "all"])
                .is_err(),
            "`all` is `init`'s name for `both` and must not parse"
        );
    }

    #[test]
    fn plugin_rejects_an_unknown_verb() {
        assert!(
            Args::try_parse_from(["cratesio-mcp", "plugin", "reinstall"]).is_err(),
            "an unsupported verb must be rejected"
        );
    }

    /// The group is useless without a verb, so it must not parse to one.
    #[test]
    fn plugin_requires_a_verb() {
        assert!(
            Args::try_parse_from(["cratesio-mcp", "plugin"]).is_err(),
            "`plugin` alone must ask for a verb rather than pick one"
        );
    }

    #[test]
    fn init_still_parses_with_its_original_flags() {
        let args = Args::parse_from(["cratesio-mcp", "init"]);
        let Some(Command::Init(init)) = &args.command else {
            panic!("expected the deprecated init alias");
        };
        assert_eq!(init.client, plugin::ClientArg::All);
        assert_eq!(init.mode, plugin::Mode::Stdio);
        assert_eq!(init.name, "cratesio-mcp");
        assert_eq!(init.scope, plugin::Scope::User);
        assert!(!init.dry_run);
        assert!(!init.print);
    }

    #[test]
    fn init_accepts_each_client_mode_and_scope() {
        let args = Args::parse_from([
            "cratesio-mcp",
            "init",
            "--client",
            "codex",
            "--mode",
            "hosted",
            "--name",
            "crates",
            "--scope",
            "project",
            "--dry-run",
        ]);
        let Some(Command::Init(init)) = &args.command else {
            panic!("expected the deprecated init alias");
        };
        assert_eq!(init.client, plugin::ClientArg::Codex);
        assert_eq!(init.mode, plugin::Mode::Hosted);
        assert_eq!(init.name, "crates");
        assert_eq!(init.scope, plugin::Scope::Project);
        assert!(init.dry_run);
    }

    #[test]
    fn init_rejects_an_unknown_client() {
        assert!(
            Args::try_parse_from(["cratesio-mcp", "init", "--client", "cursor"]).is_err(),
            "an unsupported client must be rejected rather than silently ignored"
        );
    }

    /// The alias is hidden, so `--help` points only at the surface that is
    /// meant to be used.
    #[test]
    fn init_is_hidden_from_help_and_plugin_is_not() {
        let listed: Vec<_> = Args::command()
            .get_subcommands()
            .filter(|sub| !sub.is_hide_set())
            .map(|sub| sub.get_name().to_string())
            .collect();
        assert_eq!(listed, vec!["plugin"]);
    }

    /// `docker run <image> --version` exited with "unexpected argument" until
    /// this flag existed, so the only way to ask a published image which
    /// version it was, was to start the server and read `serverInfo`.
    #[test]
    fn a_version_flag_prints_the_version_and_exits() {
        for flag in ["--version", "-V"] {
            let err = Args::try_parse_from(["cratesio-mcp", flag])
                .expect_err("a version flag prints and exits rather than parsing into Args");
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::DisplayVersion,
                "{flag} should be treated as a version request"
            );
            assert!(
                err.to_string().contains(VERSION),
                "{flag} printed {err:?}, which does not name {VERSION}"
            );
        }
    }

    /// Guards the binding, not clap. If someone re-inlines `env!` at either
    /// site, the flag and `serverInfo` can drift apart silently.
    #[test]
    fn the_flag_reports_the_same_version_serverinfo_does() {
        assert!(
            Args::command().render_version().contains(VERSION),
            "the rendered version does not contain {VERSION}"
        );
    }

    /// A bare invocation must still mean "run the server", which is what every
    /// existing deployment relies on.
    #[test]
    fn adding_the_flag_did_not_make_a_subcommand_required() {
        let args = Args::try_parse_from(["cratesio-mcp"]).expect("a bare invocation must parse");
        assert!(args.command.is_none());
    }
}
