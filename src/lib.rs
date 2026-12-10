//! symslice-mcp binary crate: CLI subcommands + stdio MCP server entry point.
//! Business logic and JSON-RPC framing live in `symslice-engine`.

pub mod cli;
/// Synthetic repos and checked-in fixture paths for integration tests.
pub mod test_support;
