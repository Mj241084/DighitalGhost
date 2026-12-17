//! Sticky run-level taint (§19.2, §25.6).
//!
//! Sub-agent reports are handled in phase 3 through `RunRuntime::taint_from_report`.

/// Taint source produced by this tool, if any.
#[must_use]
pub fn source_for_tool(name: &str) -> Option<&'static str> {
    match name {
        "web_search" | "fetch_page" | "find_images" => Some("web"),
        n if n.starts_with("mcp__") => Some("mcp"),
        _ => None,
    }
}
