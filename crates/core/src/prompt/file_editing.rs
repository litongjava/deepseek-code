use crate::tools::ToolDefinition;
use std::sync::LazyLock;

const PLACEHOLDER: &str = "{file_editing}";
const PREVIEW: &str = "use the file editing tools supplied with the request";
const PATCH: &str = "use ApplyPatch (Add File) to create and ApplyPatch (Update File) to update";
const PAIR: &str = "use Write to create and Read, then Edit to update";
const CREATE: &str = "use Write to create a file or, after reading it, replace its whole contents";
const UPDATE: &str = "use Read, then Edit to update an existing file";
const NONE: &str = "report the needed change if no file editing tool is available";
const VARIANTS: [&str; 6] = [PREVIEW, PATCH, PAIR, CREATE, UPDATE, NONE];

pub(crate) fn longest_instruction() -> &'static str {
    VARIANTS.into_iter().max_by_key(|s| s.len()).unwrap()
}

pub(crate) fn instruction(tools: &[ToolDefinition]) -> &'static str {
    let has = |name| tools.iter().any(|tool| tool.name == name);
    match (has("ApplyPatch"), has("Write"), has("Edit")) {
        (true, _, _) => PATCH,
        (_, true, true) => PAIR,
        (_, true, false) => CREATE,
        (_, false, true) => UPDATE,
        _ => NONE,
    }
}

static PARTS: LazyLock<(&str, &str)> = LazyLock::new(|| {
    include_str!("code.md")
        .trim()
        .split_once(PLACEHOLDER)
        .expect("built-in file editing slot")
});

pub(super) fn preview() -> String {
    format!("{}{PREVIEW}{}", PARTS.0, PARTS.1)
}

/// Byte position in the host-owned code section, before any custom instructions.
/// Requests replace the neutral preview on a copy, never in the stored prompt.
#[derive(Clone, Copy)]
pub(crate) struct Slot(usize);

impl Slot {
    pub(super) fn after_identity(identity: &str) -> Self {
        Self(identity.len() + "\n\n".len() + PARTS.0.len())
    }

    pub(crate) fn render(self, prompt: &mut String, tools: &[ToolDefinition]) {
        let range = self.0..self.0 + PREVIEW.len();
        if prompt.get(range.clone()) == Some(PREVIEW) {
            prompt.replace_range(range, instruction(tools));
        }
    }
}

/// Cache only an exact built-in section, whether from a preview or a real request.
pub(super) fn strip_code(text: &str) -> Option<&str> {
    let rest = text.strip_prefix(PARTS.0)?;
    VARIANTS
        .iter()
        .find_map(|s| rest.strip_prefix(s)?.strip_prefix(PARTS.1))
}
