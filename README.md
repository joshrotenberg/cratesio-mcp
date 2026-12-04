# cratesio-mcp

[![Crates.io](https://img.shields.io/crates/v/cratesio-mcp.svg)](https://crates.io/crates/cratesio-mcp)
[![Documentation](https://docs.rs/cratesio-mcp/badge.svg)](https://docs.rs/cratesio-mcp)
[![CI](https://github.com/joshrotenberg/cratesio-mcp/actions/workflows/ci.yml/badge.svg)](https://github.com/joshrotenberg/cratesio-mcp/actions/workflows/ci.yml)
[![License](https://img.shields.io/crates/l/cratesio-mcp.svg)](https://github.com/joshrotenberg/cratesio-mcp#license)
[![MSRV](https://img.shields.io/crates/msrv/cratesio-mcp.svg)](https://github.com/joshrotenberg/cratesio-mcp)

[MCP](https://modelcontextprotocol.io) server for querying [crates.io](https://crates.io), the Rust package registry. Built with [tower-mcp](https://github.com/joshrotenberg/tower-mcp).

Gives your AI agent crate search, documentation, dependency analysis, download stats, and security auditing to make informed decisions about Rust dependencies.

Under the hood it is also a standalone, dependency-light **crates.io API client library** that the MCP tools are built on and that you can use directly: ~46 endpoints with full read and write coverage, no `crates_io_api` dependency. See [Built-in crates.io client](#built-in-cratesio-client).

## Quick start

### Hosted (no install)

A public instance is running at **https://cratesio-mcp.fly.dev/**. If you have the binary, point a client at it with:

```bash
cratesio-mcp plugin install --provider both --mode hosted
```

Otherwise add it to your client config by hand:

```json
{
  "mcpServers": {
    "cratesio-mcp": {
      "type": "http",
      "url": "https://cratesio-mcp.fly.dev/"
    }
  }
}
```

### Install from crates.io

```bash
cargo install cratesio-mcp
```

### Build from source

```bash
git clone https://github.com/joshrotenberg/cratesio-mcp
cd cratesio-mcp
cargo install --path .
```

### Docker

```bash
docker run -p 3000:3000 ghcr.io/joshrotenberg/cratesio-mcp:latest
```

## MCP client configuration

### Using `plugin`

`cratesio-mcp plugin` manages this server's registration by calling each client's own CLI:

```bash
cratesio-mcp plugin install --provider both
```

Over stdio a client needs the absolute path of the binary, and that path differs between `cargo install`, Homebrew and a source build. `install` registers the path of the running binary, so it is correct for the way you actually installed it.

| Subcommand | What it does |
|---|---|
| `install` | Register this server with a client |
| `update` | Re-register, picking up this executable's current path |
| `uninstall` | Remove the registration |
| `status` | Report whether each client has it registered |

```bash
# Claude Code only, in the current project rather than your user config
cratesio-mcp plugin install --provider claude --scope project

# Point at the hosted deployment instead of a local binary
cratesio-mcp plugin install --provider both --mode hosted

# Register under a different name
cratesio-mcp plugin install --provider both --name crates

# See the exact commands without running them
cratesio-mcp plugin install --provider both --dry-run

# Where does it stand?
cratesio-mcp plugin status

# Moved the binary? Re-point the registration at where it is now
cratesio-mcp plugin update --provider both

# Take it back out
cratesio-mcp plugin uninstall --provider both
```

| Flag | Values | Default | Notes |
|---|---|---|---|
| `--provider` | `claude`, `codex`, `both` | none | required by `install`, `update` and `uninstall`; `status` and `--print` default to `both`. `both` configures every client whose CLI is on `PATH` and reports the rest |
| `--mode` | `stdio`, `hosted` | `stdio` | `hosted` uses `--url` instead of a local binary |
| `--name` | any | `cratesio-mcp` | name the server is registered under |
| `--url` | any | the hosted instance | only used by `--mode hosted` |
| `--scope` | `local`, `user`, `project` | `user` | Claude Code only; Codex has no equivalent |
| `--dry-run` | | off | print the commands, run nothing |
| `--json` | | off | emit one JSON report instead of a line per client |
| `--print` | | off | print config snippets, call no CLI |

`plugin` writes nothing itself. It shells out to `claude mcp add` / `codex mcp add` and their `remove` and `get` counterparts, so each client stays responsible for its own config file and scope rules.

A mutation needs `--provider` spelled out. Changing both clients' configuration is more than should be inferred from silence, and it is how [mcp-repl](https://github.com/joshrotenberg/mcp-repl), which this surface mirrors, behaves. `install` on a name a client already has reports `unchanged` rather than failing; `update` is the verb that replaces an existing registration.

`plugin status` asks the clients, because the client's own config is the only record of a registration. For a stdio registration, `claude mcp get` health-checks the server it finds, which briefly starts it.

#### Deprecated: `init`

`cratesio-mcp init` was the earlier name for `plugin install`. It still works, with its original `--client` flag (whose `all` value is now `--provider both`), and prints a deprecation warning. It is hidden from `--help`; use `plugin install`.

### Configuring by hand

`cratesio-mcp plugin install --print` emits the snippet for each client without touching anything:

```bash
cratesio-mcp plugin install --print
cratesio-mcp plugin install --print --mode hosted
```

`cratesio-mcp plugin uninstall --print` is the other direction: it names the entry to delete.

This is the only route for **Claude Desktop**, which has no CLI. Paste the snippet into `claude_desktop_config.json`.

Claude Code (`~/.claude.json`, or `.mcp.json` in a project) and Claude Desktop share one shape:

```json
{
  "mcpServers": {
    "cratesio-mcp": {
      "type": "stdio",
      "command": "/absolute/path/to/cratesio-mcp",
      "args": ["--transport", "stdio"]
    }
  }
}
```

Over HTTP, local or remote:

```json
{
  "mcpServers": {
    "cratesio-mcp": {
      "type": "http",
      "url": "http://localhost:3000/"
    }
  }
}
```

Codex uses a TOML table in `~/.codex/config.toml`:

```toml
[mcp_servers.cratesio-mcp]
command = "/absolute/path/to/cratesio-mcp"
args = ["--transport", "stdio"]
```

## What's included

### Tools (29)

| Tool | Description |
|------|-------------|
| `search_crates` | Search for crates by name or keywords |
| `get_crate_info` | Detailed crate metadata (description, links, stats) |
| `get_crate_versions` | Version history with release dates and download counts |
| `get_crate_version` | Detailed metadata for a specific version |
| `get_crate_readme` | README content for a crate version |
| `get_crate_features` | Feature flags and their sub-feature activations |
| `get_crate_docs` | Browse documentation structure from docs.rs |
| `get_doc_item` | Full docs for a specific item (fn, struct, trait) |
| `search_docs` | Search for items by name within a crate's docs |
| `get_dependencies` | Dependencies for a specific version |
| `get_reverse_dependencies` | Crates that depend on a given crate |
| `audit_dependencies` | Check deps against OSV.dev vulnerability database |
| `get_downloads` | Download statistics and trends |
| `get_version_downloads` | Daily download stats for a specific version |
| `get_crate_authors` | Authors listed in Cargo.toml |
| `get_owners` | Crate owners and maintainers |
| `get_user` | User profile by GitHub username |
| `get_user_stats` | Total download stats for a user's crates |
| `get_summary` | crates.io global statistics |
| `get_categories` | Browse crates.io categories |
| `get_category` | Details for a specific category |
| `get_keywords` | Browse crates.io keywords |
| `get_keyword` | Details for a specific keyword |
| `compare_crates` | Compare two or more crates side by side (downloads, versions, dependencies, freshness) |
| `get_dependency_tree` | Full transitive dependency tree with configurable depth and deduplication markers. Returns a partial tree marked `truncated` when the graph is larger than the crate cap or wider than one call's time budget allows |
| `get_crate_health` | Comprehensive health report (maturity, adoption, maintenance, security, dependency weight) |
| `get_alternatives` | Find and compare alternative crates based on keywords, downloads, and recent activity |
| `get_crate_changelog` | Changelog content from a crate's GitHub repository, optionally filtered to a version |
| `get_release_timeline` | Version-over-version registry-metadata diff: feature changes, MSRV bumps, yanked status, release cadence |

Every successful tool call returns both the existing human-readable Markdown in
`content` and typed JSON in `structuredContent`. Each tool advertises the
matching JSON Schema 2020-12 contract through `outputSchema` during discovery.

### Resources (3)

| Resource | Description |
|----------|-------------|
| `crates://{name}/info` | Crate metadata |
| `crates://{name}/readme` | Crate README content |
| `crates://{name}/docs` | Documentation structure |

### Prompts (6)

| Prompt | Description |
|--------|-------------|
| `analyze_crate` | Guided comprehensive crate analysis |
| `compare_crates_analysis` | Compare multiple crates side by side |
| `stack_review` | Evaluate a set of crates as a cohesive stack for compatibility and health |
| `evaluate_dependencies` | Evaluate a project's dependencies for health, security, and maintenance |
| `recommend_crates` | Find and evaluate crates for a given use case |
| `migration_guide` | Generate a migration guide for switching between two crates |

## Transports

- **stdio** (default): for Claude Desktop, Claude Code, and other MCP clients
- **Streamable HTTP**: sessionless MCP 2026-07-28 transport,
  while retaining compatibility with session-based MCP 2025-11-25 clients

```bash
# stdio (default)
cratesio-mcp

# HTTP
cratesio-mcp --transport http --port 3000
```

The HTTP transport includes a [tower](https://github.com/tower-rs/tower) middleware stack: timeout, rate limiting, bulkhead concurrency control, optional response caching, and structured tracing.

### Sharing one instance between clients

On a shared instance, nothing stops one caller looping requests from crowding
out every other client. Per-client limits, keyed by the originating client,
keep one caller's traffic to itself. A refused request gets JSON-RPC error
`-32050`, with `data.kind` naming which limit it hit (`rate_limit` or
`max_concurrent`).

| Flag | Default | Meaning |
| --- | --- | --- |
| `--per-client-rate-limit-rps` | `10` | Requests per second from any one client. `0` disables. |
| `--per-client-max-concurrent` | `8` | Requests one client may have in flight. `0` disables. |
| `--per-client-max-wait-ms` | `500` | How long a request waits for budget before being refused. `0` refuses at once. |
| `--client-ip-header` | *(empty)* | Header naming the client. Empty keys on the TCP peer address. |
| `--inbound-rate-limit-rps` | `100` | Requests per second across all clients together. `0` disables. |
| `--max-concurrent` | `64` | Requests in flight across all clients together. `0` disables. |

The two across-all-clients limits are a backstop, not the main control. They
sit well above the per-client limits on purpose: an aggregate limit set near
observed traffic rejects real users rather than abusers, and it is the
per-client limits that keep one caller from crowding out the rest. A request
refused by either gets JSON-RPC error `-32603`.

Before [#213](https://github.com/joshrotenberg/cratesio-mcp/issues/213) these
two had no effect at all on the HTTP transport, because their middleware was
rebuilt per request and each request met a fresh allowance. They have always
worked on stdio.

`--client-ip-header` is empty by default on purpose. A header is only
trustworthy when something in front of this server sets it on every request; on
a directly exposed deployment any header a client sends is one the client
chose, so keying on it would let a caller mint unlimited budget. The TCP peer
address cannot be forged, which is why it is the default. Set the flag (or
`CRATESIO_MCP_CLIENT_IP_HEADER`) once you have such a proxy, for example
`fly-client-ip` behind Fly.io or `x-forwarded-for` behind a reverse proxy you
control.

Forwarded-for headers are commonly *appended* to rather than overwritten
(nginx's `$proxy_add_x_forwarded_for`, an AWS ALB in its default mode), so the
value arrives as `<what the client sent>, <what the proxy observed>`. Only the
rightmost entry, and the last header line, is used: everything to its left is
the client's to choose.

A request over a limit waits up to `--per-client-max-wait-ms` for budget
before being refused, so an agent firing several tool calls in parallel is
queued rather than failed, while a sustained excess still gets `-32050`.

IPv6 clients are keyed on their /64 prefix, not the full address: a single
client is normally delegated a whole /64, so keying on the full address would
let it rotate through its own allocation for a fresh budget each request.

Per-client limits apply to the HTTP transport only. stdio is one local client.

The 2026-07-28 path supports `server/discover`, stateless requests, standardized
MCP routing headers, and cache hints. Tool discovery marks every crates.io tool
as read-only, non-destructive, and idempotent; resource reads advertise cache
lifetimes appropriate to their data source.

## Built-in crates.io client

`cratesio-mcp` is built on its own typed async crates.io API client, with **no `crates_io_api` dependency**. You can use it directly as a library:

- **~46 endpoints** across crates, versions, owners, categories, keywords, users, teams, API tokens, publishing, and trusted publishing.
- **Full read and write coverage:** search and metadata, plus authenticated operations (publish, yank/unyank, add/remove owners, manage API tokens, configure trusted publishing) via `.with_auth(token)`.
- **Resilient by default:** built-in rate limiting (respects the crates.io crawling policy) and retry with exponential backoff on transient failures (429 / 5xx).
- **Documented and tested:** every public method has doc comments, with a wiremock test suite covering the endpoints (including the authenticated write paths).

```rust
use std::time::Duration;
use cratesio_mcp::client::{CratesIoClient, CratesQuery, Sort};

let client = CratesIoClient::new("my-app", Duration::from_secs(1))?;

// Search for crates
let query = CratesQuery::builder()
    .search("tower")
    .sort(Sort::Downloads)
    .build();
let results = client.crates(query).await?;

// Get crate details
let info = client.get_crate("tower-mcp").await?;
```

The OSV.dev vulnerability client (`audit_dependencies`) and the docs.rs rustdoc-JSON client (`get_crate_docs` / `get_doc_item` / `search_docs`) ship alongside it.

## License

MIT OR Apache-2.0
