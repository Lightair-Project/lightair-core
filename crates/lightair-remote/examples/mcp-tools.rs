//! Prints the MCP tool table as JSON (PiAir's `bun run sync-tools` reads it).

fn main() {
    println!("{}", serde_json::to_string_pretty(&lightair_remote::mcp::tool_table()).unwrap_or_default());
}
