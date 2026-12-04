# Changelog

All notable changes to this project will be documented in this file.

## [0.7.0] - 2026-12-04

### Security

- **client:** Validate and bound upstream request inputs ([#204](https://github.com/joshrotenberg/cratesio-mcp/pull/204)). Crate names and versions from tool arguments went straight into crates.io and docs.rs URLs, so a caller passing an encoded path as a crate name sent that request upstream, some of it escaping `/crate/` entirely. Names, versions, keywords, categories, teams and users are now validated before any request is made, and the tool call returns an error naming the rule that was broken. Paging, search queries, error bodies and changelog reads are bounded. docs.rs no longer accepts semver requirements such as `^1` or `*`, only `latest` or an exact version, since each distinct requirement was its own cache key and its own download of the whole rustdoc JSON. **Breaking for library consumers:** `Error`, `DocsRsError` and `OsvError` each gained an `InvalidInput` variant, so an exhaustive match on any of them needs a new arm. The MCP tool surface is unchanged.

### Bug Fixes

- **http:** Share the global rate limit and bulkhead across requests ([#214](https://github.com/joshrotenberg/cratesio-mcp/pull/214)). `--inbound-rate-limit-rps` and `--max-concurrent` had never applied on the HTTP transport for any non-zero value: their middleware was rebuilt per request, so every request met a fresh allowance. They now share state and do apply. Because they bind for the first time, their defaults are raised to sit above the per-client limits instead of staying at values that were never enforced: `--inbound-rate-limit-rps` 10 to 100, `--max-concurrent` 10 to 64. An operator who had tuned either flag down should re-check it before upgrading. `--max-concurrent 0` now means unlimited, matching `--inbound-rate-limit-rps`. Both limits have always worked on stdio.

### Features

- **http:** Key the inbound rate limit and concurrency by client ([#212](https://github.com/joshrotenberg/cratesio-mcp/pull/212)). On a shared instance nothing stopped one caller looping requests from crowding out every other client. Requests are now rate- and concurrency-limited per originating client, 10 per second and 8 in flight by default. A request over a limit waits up to `--per-client-max-wait-ms` (500) for budget before being refused with JSON-RPC `-32050`, whose `data.kind` names which limit it hit, so an agent firing several tool calls in parallel is queued rather than failed. The client is keyed on the TCP peer address unless `--client-ip-header` names a header; that flag is empty by default, because a header is only trustworthy when something in front of the server sets it on every request. HTTP transport only: stdio is one local client.
- Pace upstream hosts and batch OSV audit queries ([#210](https://github.com/joshrotenberg/cratesio-mcp/pull/210)). Only crates.io requests were paced before; docs.rs downloads, OSV queries and the raw GitHub requests made while looking for a changelog went out as fast as callers asked. Each upstream host now has its own interval, shared by every session, configurable with `--docs-rs-rate-limit-ms`, `--osv-rate-limit-ms` and `--github-rate-limit-ms`. `audit_dependencies` sends one batched OSV query plus one detail request per distinct advisory, rather than one query per dependency, so a crate with 100 dependencies costs one request instead of 101.

### Performance

- **client:** Remember changelog locations and bound JSON bodies ([#215](https://github.com/joshrotenberg/cratesio-mcp/pull/215)). `get_crate_changelog` tried 8 filenames under 2 prefixes on every call, so a crate with no changelog cost 16 requests to GitHub each time. A probe result is now remembered for an hour: a repeat miss costs no requests, and a repeat hit costs one instead of up to nine. Separately, JSON response bodies are read through the same size-bounded reader as README and changelog bodies, capped at 32 MiB, which is more than fifty times the largest response crates.io actually serves.



## [0.6.1] - 2026-11-30

### Features

- **cli:** Add a --version flag ([#201](https://github.com/joshrotenberg/cratesio-mcp/pull/201))



## [0.6.0] - 2026-11-30

### Bug Fixes

- **http:** Stamp the request id onto cached responses ([#200](https://github.com/joshrotenberg/cratesio-mcp/pull/200)). An HTTP client that called the same tool with the same arguments twice inside the response cache TTL got a reply carrying the earlier request's JSON-RPC id, which a client correlating replies by id cannot match. Only `tools/call` was affected, on both protocol lifecycles. The stdio transport has no response cache and was never affected.

### Features

- **cli:** Replace init with a plugin subcommand group ([#195](https://github.com/joshrotenberg/cratesio-mcp/pull/195)). `cratesio-mcp init` is now `cratesio-mcp plugin install`, alongside `plugin update`, `plugin uninstall` and `plugin status`. `init` keeps working as a hidden deprecated alias, so existing instructions and scripts do not break.



## [0.5.0] - 2026-11-30

### Security

- **deps:** Update openssl 0.10.75 to 0.10.82 and url 2.5.8 to 2.5.9 ([#186](https://github.com/joshrotenberg/cratesio-mcp/pull/186)). Clears nine advisories: RUSTSEC-2026-0463, -0473, -0474, -0475, -0476, -0477, -0478 and -0479 in openssl, and RUSTSEC-2026-0592 in url.

### Bug Fixes

- **tools:** Bound get_dependency_tree by call count and wall clock ([#183](https://github.com/joshrotenberg/cratesio-mcp/pull/183)). A tree that cannot be built inside the request timeout now returns a partial result marked `truncated`, with a `truncated_reason`, instead of timing out.
- **prompts:** Reject missing required arguments instead of using "unknown" ([#189](https://github.com/joshrotenberg/cratesio-mcp/pull/189)). A prompt called without an argument it declares as required now fails with JSON-RPC `-32602` naming the argument. Callers that relied on a substituted placeholder, including the `use_case` default on `compare_crates_analysis`, will see errors where they previously got a result.
- **tools:** Declare openWorldHint on all 29 tools ([#190](https://github.com/joshrotenberg/cratesio-mcp/pull/190)). Raises the minimum tower-mcp to 0.30, from 0.20, which library consumers will see.



## [0.4.4] - 2026-11-03

### Bug Fixes

- Find changelogs in workspace subdirectories ([#176](https://github.com/joshrotenberg/cratesio-mcp/pull/176))



## [0.4.3] - 2026-11-02

### Testing

- Assert every tool declares an object-rooted outputSchema ([#169](https://github.com/joshrotenberg/cratesio-mcp/pull/169))



## [0.4.2] - 2026-11-02

### Bug Fixes

- **deps:** Patch RUSTSEC-2026-0258 and RUSTSEC-2026-0386 ([#166](https://github.com/joshrotenberg/cratesio-mcp/pull/166))
- Make get_crate_changelog outputSchema MCP-compliant ([#164](https://github.com/joshrotenberg/cratesio-mcp/pull/164))

### Features

- Add an init subcommand to register with Claude Code and Codex ([#167](https://github.com/joshrotenberg/cratesio-mcp/pull/167))



## [0.4.1] - 2026-08-05

### Bug Fixes

- Clear Fly Proxy connection saturation and probe the deployment ([#159](https://github.com/joshrotenberg/cratesio-mcp/pull/159))

### Miscellaneous Tasks

- Upgrade tower-mcp 0.17.1 -> 0.20.0 ([#159](https://github.com/joshrotenberg/cratesio-mcp/pull/159))



## [0.4.0] - 2026-08-02

### Features

- Adopt final MCP protocol and structured outputs ([#153](https://github.com/joshrotenberg/cratesio-mcp/pull/153))

### Miscellaneous Tasks

- Harden release housekeeping ([#155](https://github.com/joshrotenberg/cratesio-mcp/pull/155))



## [0.3.1] - 2026-07-24

### Documentation

- Document single-instance requirement in fly.toml ([#147](https://github.com/joshrotenberg/cratesio-mcp/pull/147)) ([#150](https://github.com/joshrotenberg/cratesio-mcp/pull/150))
- Tighten README prose and drop dash-as-punctuation ([#151](https://github.com/joshrotenberg/cratesio-mcp/pull/151))



## [0.3.0] - 2026-06-12

### Bug Fixes

- Reap only stopped/suspended machines, not in-flight ones ([#145](https://github.com/joshrotenberg/cratesio-mcp/pull/145))

### Miscellaneous Tasks

- Finish the client audit follow-ups (closes #138) ([#146](https://github.com/joshrotenberg/cratesio-mcp/pull/146))



## [0.2.1] - 2026-06-11

### Bug Fixes

- Restore auto_start_machines=true to fix Fly outage ([#131](https://github.com/joshrotenberg/cratesio-mcp/pull/131))
- Keep Fly machine always-on (disable auto-stop) to end outage cycle ([#135](https://github.com/joshrotenberg/cratesio-mcp/pull/135))
- Bypass response cache by a process-unique nonce, not request id ([#136](https://github.com/joshrotenberg/cratesio-mcp/pull/136))

### Documentation

- Feature the built-in crates.io client prominently in the README ([#139](https://github.com/joshrotenberg/cratesio-mcp/pull/139))

### Miscellaneous Tasks

- Add Fly health check and harden deploy verify step (closes #133) ([#137](https://github.com/joshrotenberg/cratesio-mcp/pull/137))



## [0.2.0] - 2026-06-11

### Bug Fixes

- Add #[serde(default)] to optional version params on 5 tools ([#99](https://github.com/joshrotenberg/cratesio-mcp/pull/99))
- Bound rustdoc JSON response size from docs.rs ([#103](https://github.com/joshrotenberg/cratesio-mcp/pull/103))
- Bound get_crate_readme response size ([#108](https://github.com/joshrotenberg/cratesio-mcp/pull/108))
- Bound outbound HTTP calls with a per-request timeout (closes #88) ([#112](https://github.com/joshrotenberg/cratesio-mcp/pull/112))
- Cap retry backoff with saturating math (closes #90) ([#115](https://github.com/joshrotenberg/cratesio-mcp/pull/115))
- Cap unique crates in dependency tree to bound API calls (closes #92) ([#121](https://github.com/joshrotenberg/cratesio-mcp/pull/121))
- Apply timeout/rate-limit/bulkhead middleware to stdio transport (closes #91) ([#123](https://github.com/joshrotenberg/cratesio-mcp/pull/123))

### Documentation

- Add readme field to Cargo.toml package metadata ([#100](https://github.com/joshrotenberg/cratesio-mcp/pull/100))
- Add doc comments to CratesQueryBuilder methods and Sort variants ([#102](https://github.com/joshrotenberg/cratesio-mcp/pull/102))
- Add example to format_number doc comment ([#107](https://github.com/joshrotenberg/cratesio-mcp/pull/107))
- Sync README tool/prompt counts with registrations (closes #76) ([#110](https://github.com/joshrotenberg/cratesio-mcp/pull/110))

### Features

- Log client IP of sampled HTTP requests on the HTTP transport ([#94](https://github.com/joshrotenberg/cratesio-mcp/pull/94))
- Add get_crate_changelog tool ([#72](https://github.com/joshrotenberg/cratesio-mcp/pull/72))
- Add .icon() to authors, user, and user_stats tools ([#101](https://github.com/joshrotenberg/cratesio-mcp/pull/101))
- Normalize MCP tool/prompt surface (closes #74, #77, #83) ([#124](https://github.com/joshrotenberg/cratesio-mcp/pull/124))
- Add get_release_timeline tool (closes #55) ([#125](https://github.com/joshrotenberg/cratesio-mcp/pull/125))
- Auto-reinitialize unknown MCP sessions to stop GET / churn ([#130](https://github.com/joshrotenberg/cratesio-mcp/pull/130))

### Miscellaneous Tasks

- Update rustls-webpki to 0.103.13 to fix RUSTSEC advisories ([#96](https://github.com/joshrotenberg/cratesio-mcp/pull/96))
- Gate HTTP request-origin logging behind --log-requests (default off) ([#98](https://github.com/joshrotenberg/cratesio-mcp/pull/98))
- Add roba.toml worker dispatch config ([#109](https://github.com/joshrotenberg/cratesio-mcp/pull/109))
- Untrack accidentally-committed worker artifacts; gitignore .worktrees and .claudes ([#113](https://github.com/joshrotenberg/cratesio-mcp/pull/113))
- Raise worker max_turns 40->80 and budget cap 2->10 (test-bed dial-in) ([#114](https://github.com/joshrotenberg/cratesio-mcp/pull/114))
- Enforce single-instance Fly deployment (closes #93) ([#126](https://github.com/joshrotenberg/cratesio-mcp/pull/126))
- Upgrade tower-mcp 0.9.1 -> 0.12.0 ([#127](https://github.com/joshrotenberg/cratesio-mcp/pull/127))
- Deploy to Fly only on release tag, not every merge to main ([#129](https://github.com/joshrotenberg/cratesio-mcp/pull/129))

### Testing

- Extend docs/format.rs coverage for module listing and item detail ([#104](https://github.com/joshrotenberg/cratesio-mcp/pull/104))
- Cover find_alternatives in integration router + 404 error path (closes #78) ([#111](https://github.com/joshrotenberg/cratesio-mcp/pull/111))
- Cover composite-tool error and edge paths (closes #85) ([#116](https://github.com/joshrotenberg/cratesio-mcp/pull/116))
- Inline tests for the four new prompts (closes #75) ([#117](https://github.com/joshrotenberg/cratesio-mcp/pull/117))
- Cover 3 untested client endpoints (closes #86) ([#118](https://github.com/joshrotenberg/cratesio-mcp/pull/118))
- Error/empty-path tests for 9 simple tools (part 1, refs #82) ([#119](https://github.com/joshrotenberg/cratesio-mcp/pull/119))
- Error/empty-path tests for 9 simple tools (part 2, closes #82) ([#120](https://github.com/joshrotenberg/cratesio-mcp/pull/120))



## [0.1.4] - 2026-03-19

### Features

- Upgrade tower-mcp to 0.9.1 and enable optional_sessions for HTTP transport ([#63](https://github.com/joshrotenberg/cratesio-mcp/pull/63))
- Add evaluate_dependencies prompt (closes #57) ([#66](https://github.com/joshrotenberg/cratesio-mcp/pull/66))
- Add recommend_crates prompt (closes #58) ([#67](https://github.com/joshrotenberg/cratesio-mcp/pull/67))
- Add migration_guide prompt (closes #59) ([#68](https://github.com/joshrotenberg/cratesio-mcp/pull/68))
- Add retry with exponential backoff for outbound API calls (closes #42) ([#70](https://github.com/joshrotenberg/cratesio-mcp/pull/70))
- Add find_alternatives tool (closes #54) ([#71](https://github.com/joshrotenberg/cratesio-mcp/pull/71))



## [0.1.3] - 2026-02-24

### Bug Fixes

- Disable GitHub release creation in release-plz ([#50](https://github.com/joshrotenberg/cratesio-mcp/pull/50))

### Features

- Add compare_crates tool for side-by-side crate comparison ([#49](https://github.com/joshrotenberg/cratesio-mcp/pull/49))
- Add get_dependency_tree tool for recursive transitive deps ([#45](https://github.com/joshrotenberg/cratesio-mcp/pull/45)) ([#52](https://github.com/joshrotenberg/cratesio-mcp/pull/52))
- Add crate_health_check composite tool ([#53](https://github.com/joshrotenberg/cratesio-mcp/pull/53)) ([#56](https://github.com/joshrotenberg/cratesio-mcp/pull/56))



## [0.1.2] - 2026-02-24

### Bug Fixes

- Add profile.dist for cargo-dist builds ([#47](https://github.com/joshrotenberg/cratesio-mcp/pull/47))



## [0.1.1] - 2026-02-24

### Bug Fixes

- Decompress gzip responses from docs.rs rustdoc JSON endpoint ([#22](https://github.com/joshrotenberg/cratesio-mcp/pull/22))
- Downgrade rustdoc-types to 0.56 to match docs.rs format version ([#24](https://github.com/joshrotenberg/cratesio-mcp/pull/24))
- Show version strings instead of IDs in get_downloads ([#40](https://github.com/joshrotenberg/cratesio-mcp/pull/40))

### Documentation

- Add README with implemented and planned features ([#9](https://github.com/joshrotenberg/cratesio-mcp/pull/9))
- Add LICENSE files and clean up README ([#28](https://github.com/joshrotenberg/cratesio-mcp/pull/28))
- Rewrite README for release ([#41](https://github.com/joshrotenberg/cratesio-mcp/pull/41))

### Features

- Custom client library, lib crate extraction, and 7 new tools ([#1](https://github.com/joshrotenberg/cratesio-mcp/pull/1))
- Add docs.rs integration tools (get_crate_docs, get_doc_item, search_docs) ([#11](https://github.com/joshrotenberg/cratesio-mcp/pull/11))
- Add audit_dependencies tool via OSV.dev API ([#14](https://github.com/joshrotenberg/cratesio-mcp/pull/14))
- Add get_crate_features tool for feature flag analysis ([#31](https://github.com/joshrotenberg/cratesio-mcp/pull/31))
- Add readme and docs resource templates ([#32](https://github.com/joshrotenberg/cratesio-mcp/pull/32))
- Add get_user_stats tool for user download statistics ([#34](https://github.com/joshrotenberg/cratesio-mcp/pull/34))
- Add release-plz and cargo-dist for automated releases ([#35](https://github.com/joshrotenberg/cratesio-mcp/pull/35))
- Add Docker image build and publish to ghcr.io ([#37](https://github.com/joshrotenberg/cratesio-mcp/pull/37))
- Add Fly.io deploy workflow with MCP protocol verification ([#38](https://github.com/joshrotenberg/cratesio-mcp/pull/38))

### Miscellaneous Tasks

- Add GitHub Actions CI workflow ([#12](https://github.com/joshrotenberg/cratesio-mcp/pull/12))
- Add .mcp.json for local development ([#13](https://github.com/joshrotenberg/cratesio-mcp/pull/13))

### Testing

- Add 28 wiremock tests for authenticated write operations ([#29](https://github.com/joshrotenberg/cratesio-mcp/pull/29))
- Add 27 MCP integration tests using TestClient + wiremock ([#30](https://github.com/joshrotenberg/cratesio-mcp/pull/30))
- Add retroactive test coverage for state, crate_info resource, and uncovered tools ([#33](https://github.com/joshrotenberg/cratesio-mcp/pull/33))


