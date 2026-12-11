use super::*;
use crate::performance::{preview_with_ranges, save_tool_output_note, MODEL_TOOL_OUTPUT_BYTES};

const MAX_SEARCHES: usize = 20;

pub(super) fn schema(single: Value) -> Value {
    let mut properties = single["properties"].clone();
    properties["searches"] = json!({
        "type":"array", "minItems":1, "maxItems":MAX_SEARCHES,
        "description":"Independent searches, shown in request order. Put all search options inside the entries.",
        "items":single
    });
    let alternatives = single.get("oneOf").map_or_else(
        || json!({"required":single["required"]}),
        |choices| json!({"oneOf":choices}),
    );
    json!({"type":"object", "properties":properties, "additionalProperties":false,
           "if":{"required":["searches"]}, "then":{"maxProperties":1}, "else":alternatives})
}

type Search = fn(Value, &str) -> Result<Value>;

fn checked_search(
    input: Value,
    cwd: &str,
    search: Search,
    validator: &jsonschema::Validator,
) -> Result<Value> {
    validator
        .validate(&input)
        .map_err(|error| anyhow!("Invalid search: {error}"))?;
    search(input, cwd)
}

pub(crate) fn execute(
    name: &str,
    input: Value,
    cwd: &str,
    data_root: Option<&Path>,
) -> Result<Value> {
    let (search, single): (Search, _) = match name {
        "Grep" => (grep_one, "pattern"),
        "Glob" => (glob_one, "pattern or patterns"),
        _ => anyhow::bail!("Unknown search tool: {name}"),
    };
    let Some(entries) = input.get("searches") else {
        return search(input, cwd);
    };
    anyhow::ensure!(input.as_object().is_some_and(|o| o.len() == 1),
        "Use top-level {single} for one search, or searches with all options inside its entries, not both");
    let entries = entries
        .as_array()
        .ok_or_else(|| anyhow!("searches must be an array"))?;
    anyhow::ensure!(
        (1..=MAX_SEARCHES).contains(&entries.len()),
        "searches requires 1 to {MAX_SEARCHES} entries"
    );

    static VALIDATORS: std::sync::LazyLock<
        std::collections::HashMap<String, jsonschema::Validator>,
    > = std::sync::LazyLock::new(|| {
        definitions()
            .into_iter()
            .map(|def| {
                (
                    def.name,
                    jsonschema::validator_for(&def.input_schema["properties"]["searches"]["items"])
                        .expect("valid search schema"),
                )
            })
            .collect()
    });
    let validator = &VALIDATORS[name];
    // Overlap at most two directory walks to bound concurrent I/O. Keep
    // task-local permissions, and don't move account-scoped work to a thread
    // outside that account's runtime.
    let mut groups = Vec::with_capacity(entries.len());
    for pair in entries.chunks(2) {
        if pair.len() == 2 && crate::runtime::account_scope().is_none() {
            let entry = pair[1].clone();
            let dir = cwd.to_owned();
            let work = crate::tools::path_scope::carry(move || {
                checked_search(entry, &dir, search, validator)
            });
            std::thread::scope(|scope| {
                let next = scope.spawn(work);
                groups.push(checked_search(pair[0].clone(), cwd, search, validator));
                groups.push(
                    next.join()
                        .unwrap_or_else(|_| Err(anyhow!("Search worker stopped"))),
                );
            });
        } else {
            groups.extend(
                pair.iter()
                    .map(|entry| checked_search(entry.clone(), cwd, search, validator)),
            );
        }
    }
    let mut sections = Vec::new();
    let mut paths = Vec::new();
    let mut truncated = false;
    for (i, (input, result)) in entries.iter().zip(groups).enumerate() {
        let key = if input.get("patterns").is_some() {
            "patterns"
        } else {
            "pattern"
        };
        let path = input["path"].as_str().unwrap_or(".");
        let header = format!("[{}] {key}={} path={}", i + 1, input[key], json!(path));
        let mut files = Value::Null;
        let body = match result {
            Ok(mut value) => {
                truncated |= value["truncated"] == true;
                files = value["files"].take();
                value["content"].as_str().unwrap_or_default().to_owned()
            }
            Err(error) => format!("Error: {error}"),
        };
        paths.push(files);
        sections.push(format!("{header}\n{body}"));
    }
    let mut content = sections.join("\n\n");
    if content.len() > MODEL_TOOL_OUTPUT_BYTES {
        let save = || -> Result<String> {
            let fallback;
            let root = match data_root {
                Some(root) => root,
                None => {
                    fallback = crate::runtime::resolve_default_data_dir()?;
                    &fallback
                }
            };
            Ok(save_tool_output_note(root, &content)?)
        };
        let note = save().unwrap_or_else(|_| {
            "\nCould not save full search results; rerun the cut groups with narrower options."
                .into()
        });
        let mut room =
            MODEL_TOOL_OUTPUT_BYTES.saturating_sub(note.len() + 2 * (sections.len() - 1));
        // Satisfy short groups first; split the rest fairly without changing
        // display order. A very large first search cannot bury later errors.
        let mut order: Vec<_> = (0..sections.len()).collect();
        order.sort_by_key(|&i| sections[i].len());
        for (n, i) in order.into_iter().enumerate() {
            let share = room / (sections.len() - n);
            if sections[i].len() > share {
                let marker = format!("\n[Group {} cut by total output budget]", i + 1);
                sections[i] = preview_with_ranges(&sections[i], share.saturating_sub(marker.len()))
                    .0
                    + &marker;
                paths[i] = Value::Null; // Do not attach file hints from omitted lines.
            }
            room -= sections[i].len();
        }
        content = sections.join("\n\n") + &note;
        truncated = true;
    }
    let files: Vec<_> = paths
        .into_iter()
        .filter_map(|v| match v {
            Value::Array(files) => Some(files),
            _ => None,
        })
        .flatten()
        .collect();
    Ok(json!({"content":content, "files":files, "truncated":truncated}))
}
