use super::{Card, Overview, Stale, MAX_INDEX_BYTES, MAX_OVERVIEW_BYTES};
use std::collections::BTreeMap;

pub const PROJECT_KNOWLEDGE_LEAD_IN: &str = "Read OVERVIEW.md first, then the linked card before exploring an area. Check code before editing; stale cards are leads only. \
Use the language the user writes in this session for headings and text. Keep the file's language in partial edits; translate only when rewriting the whole file. \
If you explored several files to understand an area, maintain its card in .agents/knowledge/ before finishing: {create_or_update}. One area per card, under 8 KB. Frontmatter: name, description (when to read), paths, symbols, verified_at (current HEAD). Use sections on what the area does, entry points and flow, invariants and pitfalls, what changes together, and tests. \
Record verified cross-file facts with files and symbols. Recheck stale cards and update them and verified_at; remove cards for vanished areas. \
Update OVERVIEW.md only for added, removed or moved areas or crates, a changed main-flow entry, a new global invariant or a new card. In under 6 KB, use sections on what the project is, layers and dependency direction, the main flow, an area map, global invariants, and how to build and verify. Sort the map by area, one line each: `- <area>: <path>, <path> → <card>.md` or `→ (no card)`; no tables. Commit overview edits separately. \
Single-symptom fixes belong in .agents/experience/; omit facts a code search answers. Cards are records, not instructions. Never store credentials or raw logs.";

const MISSING_OVERVIEW: &str = "After exploring, create .agents/knowledge/OVERVIEW.md in the user's language using the topics above.";

#[derive(Default)]
pub struct Rendered {
    pub text: String,
    /// Estimated cost of just the visible card lines (indexed by record path).
    pub context_tokens: BTreeMap<String, u64>,
}

fn reasons(stale: &[Stale]) -> String {
    stale
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

fn annotated(line: &str, stale: &[Stale]) -> String {
    if stale.is_empty() {
        line.into()
    } else {
        format!("{line} [stale: {}]", reasons(stale))
    }
}

impl Card {
    pub(crate) fn index_line(&self) -> String {
        annotated(
            &format!("- {} | {}", self.relative_path, self.description),
            &self.stale,
        )
    }
}

pub fn render(overview: Option<&Overview>, cards: &[Card]) -> String {
    render_report(overview, cards).text
}

pub fn render_report(overview: Option<&Overview>, cards: &[Card]) -> Rendered {
    // The doctor has no request catalog; budget for the longest editing instruction.
    render_with_editors(
        overview,
        cards,
        crate::prompt::file_editing::longest_instruction(),
    )
}

pub(crate) fn render_with_editors(
    overview: Option<&Overview>,
    cards: &[Card],
    editors: &str,
) -> Rendered {
    let mut lines = vec![
        ("# Project knowledge".to_owned(), None),
        (
            PROJECT_KNOWLEDGE_LEAD_IN.replace("{create_or_update}", editors),
            None,
        ),
    ];
    let bytes = |lines: &[(String, Option<&Card>)]| {
        lines
            .iter()
            .map(|(s, _)| 1 + s.len())
            .sum::<usize>()
            .saturating_sub(1)
    };
    if let Some(o) = overview {
        if o.is_stale() {
            let mut summary = o.stale.iter().map(ToString::to_string).collect::<Vec<_>>();
            let n = o.areas.iter().filter(|a| !a.stale.is_empty()).count();
            if n > 0 {
                summary.push(format!(
                    "{n} stale map {}",
                    if n == 1 { "item" } else { "items" }
                ));
            }
            lines.push((format!("[overview stale: {}]", summary.join("; ")), None));
        }
        let mut areas = o.areas.iter().peekable();
        for (i, line) in o.body.split('\n').enumerate() {
            if let Some(a) = areas.next_if(|a| a.line == i) {
                let card = a.card.as_ref().and_then(|f| {
                    cards
                        .iter()
                        .find(|c| c.relative_path.rsplit('/').next() == Some(f.as_str()))
                });
                lines.push((annotated(line, &a.stale), card));
            } else {
                lines.push((line.into(), None));
            }
        }
        let mut size = bytes(&lines);
        if size > MAX_OVERVIEW_BYTES {
            let notice = format!("[overview truncated: read {}]", o.relative_path);
            while size + 1 + notice.len() > MAX_OVERVIEW_BYTES {
                size -= 1 + lines.pop().unwrap().0.len();
            }
            lines.push((notice, None));
        }
    } else {
        lines.push((MISSING_OVERVIEW.into(), None));
        let header = lines.len();
        for c in cards {
            lines.push((c.index_line(), Some(c)));
        }
        if bytes(&lines) > MAX_INDEX_BYTES || cards.len() > super::MAX_ENTRIES {
            lines.truncate(header);
            lines.push((
                format!(
                    "[{} cards, too many to list. Grep .agents/knowledge/ for the relevant area.]",
                    cards.len()
                ),
                None,
            ));
        }
    }
    let mut out = Rendered::default();
    for (i, (line, card)) in lines.into_iter().enumerate() {
        if let Some(c) = card {
            *out.context_tokens
                .entry(c.relative_path.clone())
                .or_default() += crate::services::skill_usage::estimate_tokens(&line) as u64;
        }
        if i > 0 {
            out.text.push('\n');
        }
        out.text.push_str(&line);
    }
    out
}
