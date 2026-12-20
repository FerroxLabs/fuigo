use crate::types::definition::ToolDefinition;

pub const BATCH_TOOLS: &str = "batch_tools";

/// How long a batch's end waits on each terminal: the local terminal's reap of a killed command, and the client
/// terminal's create, kill and release together.
pub const END_BOUND: std::time::Duration = std::time::Duration::from_secs(5);

tokio::task_local! {
    pub static FOREGROUND_ONLY: ();
}

/// The example's `list_dir` argument is the default toolset's; the Codex toolset spells it `dir_path`.
pub fn definition_for(tools: &[ToolDefinition]) -> ToolDefinition {
    let mut definition = definition();
    let codex = tools.iter().any(|tool| {
        tool.function.name == "list_dir"
            && tool.function.parameters["properties"]["dir_path"].is_object()
    });
    if codex {
        let text = definition.function.description.take().unwrap_or_default();
        definition.function.description = Some(text.replace("target_directory", "dir_path"));
    }
    definition
}

pub fn definition() -> ToolDefinition {
    ToolDefinition::function(
        BATCH_TOOLS,
        Some(
            "Run a turn-local Rhai script to combine tool calls and return only the answer you need. \
             Call tool(name, args_map) using the normal tool name and argument schema. The result is a map \
             with ok, output (the tool's text), and error. Check ok before using output. \
             Call tools([[name, args_map], ...]) for an array of results in input order. Calls run concurrently \
             only if all are read-only; otherwise they run in order. log(message) writes a diagnostic. \
             Strings reject regex escapes like \\. or \\(: write regexes and backslash paths as raw strings, #\"...\"#. \
             Example: let r = tool(\"list_dir\", #{ target_directory: \".\" }); if r.ok { r.output } else { r.error } \
             The report includes the script's final JSON value, the ordered call statuses and the reason it ended. \
             Normal per-tool permissions and hooks apply. A permission rejection or turn stop ends the batch. \
             You can make up to 50 calls in 10 minutes, excluding time waiting for approval. Use file tools, \
             search, code lookup, foreground shell, web search and fetch, and MCP tools and tool discovery.",
        ),
        serde_json::json!({
            "type": "object",
            "required": ["script"],
            "additionalProperties": false,
            "properties": {
                "script": {"type": "string", "description": "Rhai script. Its final value is returned as JSON."}
            }
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_example_uses_the_sessions_own_list_dir_argument() {
        let schema =
            schemars::schema_for!(crate::implementations::codex::list_dir::tool::CodexListDirInput);
        let codex = ToolDefinition::function(
            "list_dir",
            None::<&str>,
            serde_json::to_value(schema).unwrap(),
        );
        let example =
            |tools: &[ToolDefinition]| definition_for(tools).function.description.unwrap();
        assert!(example(&[codex]).contains("#{ dir_path:"));
        assert!(example(&[]).contains("#{ target_directory:"));
    }
}
