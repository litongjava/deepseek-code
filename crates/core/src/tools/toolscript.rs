//! Model-visible ToolScript: one bounded JavaScript source that orchestrates
//! real tool calls through the executor's normal preparation and completion
//! path. Execution is owned by a durable job worker; this module only owns the
//! catalogue entry and the name checks.

pub const NAME: &str = "ToolScript";

pub fn is_toolscript(name: &str) -> bool {
    name == NAME
}

pub(super) fn definition() -> super::ToolDefinition {
    super::ToolDefinition {
        summary: Some("Run a bounded JavaScript / lightweight Node-style program (with optional tool calls)".into()),
        name: NAME.into(),
        description: "Run a bounded in-process JavaScript program (ES2020+, top-level `await`, `return`, `args`) \
that can perform pure JS / data-processing tasks or orchestrate real tools with `await tools.call(name, args)`.\n\n\
- Works on all platforms (desktop, Android, iOS) without an external Node.js binary.\n\
- Built-in globals & `require(...)` modules: `console` (captured into `logs`), `Buffer`, `TextEncoder`/`TextDecoder`, \
`atob`/`btoa`, `URL`/`URLSearchParams`, `setTimeout`/`clearTimeout`, `path` (`node:path`), `crypto` (`node:crypto`: \
`randomUUID`, `randomBytes`, `createHash` for sha256/sha512/md5), and read-only workspace-sandboxed `fs` / `fs/promises` \
(`existsSync`, `readFileSync`, `readdirSync`, `statSync`).\n\
- Does NOT support `npm` or external `node_modules`. For file writes/edits, call an available file editing tool with `await tools.call(name, args)`; \
for shell commands, use `Bash`.\n\
- Each `tools.call` runs with the same permissions, hooks, and history records as a direct tool call, and supports \
sequential, conditional, or `Promise.all` fan-out (mutations still run one at a time).\n\
- On desktop, set `run_in_background: true` to return a durable task id immediately (use TaskGet / TaskStop). \
The script cannot call ToolScript, Agent, Workflow, or a managed background Bash."
            .into(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "source": {
                    "type": "string",
                    "description": "JavaScript source. Top-level await and `return` are supported; `args` is the JSON value passed alongside."
                },
                "args": {
                    "type": "object",
                    "description": "JSON value exposed to the script as `args`."
                },
                "run_in_background": {
                    "type": "boolean",
                    "default": false,
                    "description": "Return a durable task id after admission instead of waiting for the script."
                }
            },
            "required": ["source"],
            "additionalProperties": false
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_definition_is_discoverable_and_requires_a_source() {
        let definition = definition();
        assert_eq!(definition.name, NAME);
        assert_eq!(definition.input_schema["required"], serde_json::json!(["source"]));
        assert_eq!(
            definition.input_schema["properties"]["run_in_background"]["default"],
            serde_json::json!(false)
        );
        assert!(is_toolscript("ToolScript"));
        assert!(!is_toolscript("toolscript"));
    }
}
