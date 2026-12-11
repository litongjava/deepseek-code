use super::{Area, Card, Overview};
use crate::project_records::{field, mapping};
use serde_yaml::Mapping;
use std::path::{Component, Path};

pub(super) fn document(text: &str) -> Result<(Mapping, &str), String> {
    let rest = text.strip_prefix("---\n").ok_or("missing frontmatter")?;
    let (yaml, body) = rest
        .split_once("\n---\n")
        .or_else(|| rest.strip_suffix("\n---").map(|y| (y, "")))
        .ok_or("unterminated frontmatter")?;
    Ok((mapping(yaml)?, body))
}

fn csv(s: &str) -> Vec<String> {
    s.split(',').map(|v| v.trim().to_owned()).collect()
}

fn list(map: &Mapping, key: &str) -> Result<Vec<String>, String> {
    let values = csv(field(map, key, super::MAX_CARD_BYTES, None)?);
    if values.iter().any(String::is_empty) {
        return Err(format!("empty {key} item"));
    }
    Ok(values)
}

pub(super) fn relative(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with(['/', ':'])
        && !path.contains(['\\', '\0'])
        && !path.as_bytes().get(1).is_some_and(|b| *b == b':')
        && Path::new(path)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
}

fn patterns(map: &Mapping, key: &str) -> Result<(Vec<String>, Vec<glob::Pattern>), String> {
    let mut paths = list(map, key)?;
    for p in &mut paths {
        if !relative(p) {
            return Err(format!("invalid relative path in {key}"));
        }
        if p.ends_with('/') {
            p.push_str("**");
        }
    }
    let compiled = paths
        .iter()
        .map(|p| glob::Pattern::new(p).map_err(|_| format!("invalid glob in {key}")))
        .collect::<Result<_, _>>()?;
    Ok((paths, compiled))
}

fn base(map: &Mapping) -> Result<Option<String>, String> {
    match map.get("verified_at") {
        None | Some(serde_yaml::Value::Null) => Ok(None),
        Some(serde_yaml::Value::Number(n)) => Ok(Some(n.to_string())),
        _ => Ok(Some(field(map, "verified_at", 128, None)?.to_owned())),
    }
}

pub(super) fn card(relative_path: String, map: Mapping) -> Result<Card, String> {
    let name = field(&map, "name", 80, None)?.to_owned();
    let description = field(&map, "description", 240, Some(512))?.to_owned();
    if [&name, &description]
        .iter()
        .any(|s| crate::memory::ContextManager::contains_credentials(s))
    {
        return Err("credential-like content".into());
    }
    let (paths, patterns) = patterns(&map, "paths")?;
    let symbols = if map.contains_key("symbols") {
        list(&map, "symbols")?
    } else {
        Vec::new()
    };
    Ok(Card {
        name,
        description,
        relative_path,
        paths,
        patterns,
        symbols,
        verified_at: base(&map)?,
        stale: vec![],
    })
}

fn area(line: usize, text: &str) -> Option<Area> {
    let text = text.trim_end();
    let text = text
        .strip_suffix(']')
        .and_then(|s| s.rsplit_once("[stale"))
        .filter(|(_, note)| !note.contains(']'))
        .map_or(text, |(item, _)| item);
    let (left, target) = text.strip_prefix("- ")?.rsplit_once('→')?;
    let (name, paths) = left.split_once(':')?;
    let paths = csv(paths);
    if name.trim().is_empty() || paths.iter().any(|p| !relative(p)) {
        return None;
    }
    let card = match target.trim() {
        "(no card)" => None,
        file if crate::memory::files::valid_filename(file) => Some(file.to_owned()),
        _ => return None,
    };
    Some(Area {
        line,
        name: name.trim().into(),
        paths,
        card,
        stale: vec![],
    })
}

pub(super) fn overview(
    relative_path: String,
    size: usize,
    map: Mapping,
    body: &str,
) -> Result<Overview, String> {
    if field(&map, "name", 80, None)? != "overview" {
        return Err("expected name: overview".into());
    }
    if body
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\t' | '\n'))
    {
        return Err("invalid control character in overview".into());
    }
    let (watch, _) = patterns(&map, "watch")?;
    let mut areas = Vec::new();
    let mut fence: Option<(char, usize)> = None;
    for (i, line) in body.lines().enumerate() {
        let text = line.trim();
        if let Some(ch @ ('`' | '~')) = text.chars().next() {
            let n = text.chars().take_while(|c| *c == ch).count();
            if n >= 3 {
                if fence.is_none() {
                    fence = Some((ch, n));
                } else if fence.is_some_and(|(c, k)| c == ch && n >= k && n == text.len()) {
                    fence = None;
                }
                continue;
            }
        }
        if fence.is_none() {
            areas.extend(area(i, line));
        }
    }
    Ok(Overview {
        relative_path,
        size,
        body: body.into(),
        verified_at: base(&map)?,
        watch,
        areas,
        stale: vec![],
    })
}
