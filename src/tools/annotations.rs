//! Shared tool annotations.

use tower_mcp::protocol::ToolAnnotations;

/// Annotations for a tool that only reads, and reads from somewhere else.
///
/// Every tool in this crate calls an external service (crates.io, docs.rs,
/// OSV.dev or GitHub), so every one of them is open-world. The results depend on
/// a registry that changes without us, which is exactly what the hint is for.
///
/// `ToolBuilder::read_only_safe` sets the other three hints and has no
/// open-world equivalent, and `ToolBuilder::annotations` replaces the whole set
/// rather than merging into it, so chaining the two would silently drop whichever
/// came first. All four are therefore declared together here (#182).
///
/// Declaring `open_world_hint` rather than leaning on the spec default matters
/// because a default is not a statement: a client that reasons about tool safety
/// cannot tell an undeclared hint from a deliberate one. hexpm-mcp closed the
/// same gap in joshrotenberg/hexpm-mcp#104.
///
/// This needs tower-mcp 0.30 or later. Before it, the hints were `bool` and a
/// hint equal to the spec default was skipped on serialization, so a declared
/// `open_world_hint: true` was dropped on the way out
/// (joshrotenberg/tower-mcp#1720, fixed by #1721).
pub fn read_only_open_world() -> ToolAnnotations {
    ToolAnnotations {
        read_only_hint: Some(true),
        destructive_hint: Some(false),
        idempotent_hint: Some(true),
        open_world_hint: Some(true),
        ..Default::default()
    }
}
