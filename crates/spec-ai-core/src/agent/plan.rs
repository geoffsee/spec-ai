//! Read-only planning mode.
//!
//! While plan mode is on, only tools on [`PLAN_MODE_TOOLS`] that also report
//! themselves read-only for the given arguments may run. Requiring both means
//! an MCP or plugin tool registered under one of these names is still denied.
//! Plan mode is switched only by the user (`/plan`, `/plan off`); no tool has
//! access to the flag.

use crate::tools::Tool;
use serde_json::Value;

/// Tools that may run while plan mode is active. Shell tools are never on
/// this list: a command line cannot be shown to be read-only.
pub const PLAN_MODE_TOOLS: &[&str] = &[
    "file_read",
    "file_extract",
    "grep",
    "rg",
    "search",
    "calculator",
    "echo",
    "activate_skill",
    "prompt_user",
    "graph",
    "web",
    "web_search",
    "web_scraper",
];

/// Whether `tool_name` may run in plan mode with `args`.
pub fn check(tool_name: &str, tool: Option<&dyn Tool>, args: &Value) -> Result<(), String> {
    let allowed =
        PLAN_MODE_TOOLS.contains(&tool_name) && tool.is_some_and(|tool| tool.is_read_only(args));
    if allowed {
        Ok(())
    } else {
        Err(denial_reason(tool_name))
    }
}

/// Explanation given to the model and the user when plan mode blocks a tool.
pub fn denial_reason(tool_name: &str) -> String {
    format!(
        "plan mode is read-only and '{tool_name}' is not an allowed read-only tool call (allowed: {}). Describe the change in the plan instead; the user can leave plan mode with /plan off.",
        PLAN_MODE_TOOLS.join(", ")
    )
}

/// System prompt section added while plan mode is active.
pub const PLAN_MODE_PROMPT: &str = "PLAN MODE (read-only): The user has enabled plan mode. You may inspect the project only with read-only tools. Do not modify files, run shell commands, start jobs, or call MCP or plugin tools; such calls are denied. Produce a concrete, step-by-step plan: the files and functions involved, the changes to make, risks, and how to verify them. Only the user can leave plan mode, with /plan off.";

/// Message sent to the agent by `/plan <objective>`.
pub fn plan_request(objective: &str) -> String {
    format!(
        "Plan mode is active, so you can only read. Investigate as needed and write an implementation plan for this objective. Do not make any changes.\n\nObjective: {objective}"
    )
}
