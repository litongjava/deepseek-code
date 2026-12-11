//! The settings dialog shared by /status, /config and /cost, as in the
//! reference CLI: Status, Config and Usage tabs switched with ←/→.
use crate::session::Session;
use crate::terminal::input::editor::Screen;
use crate::terminal::input::TerminalInput;
use crate::terminal::picker::{details_from_top_with, Key, Picked, TablePicker, TableRow};
use anyhow::{Context, Result};
use deepseek_code_core::{config::{assistant_name, ui_language}, runtime::RuntimePaths};

/// Restore the conversation screen on every exit, including errors.
struct SettingsScreen;

impl SettingsScreen {
    fn enter() -> std::io::Result<Self> {
        // Drop the finished turn's input box before the alternate screen takes
        // over; releasing it afterwards would jump the cursor on the new screen.
        crate::terminal::release_handoff();
        crossterm::execute!(crate::terminal_output::stderr(), crossterm::terminal::EnterAlternateScreen,
            crossterm::terminal::Clear(crossterm::terminal::ClearType::All),
            crossterm::cursor::MoveTo(0, 0))?;
        Ok(Self)
    }
}

impl Drop for SettingsScreen {
    fn drop(&mut self) {
        let _ = crossterm::execute!(crate::terminal_output::stderr(), crossterm::terminal::LeaveAlternateScreen);
    }
}

const TABS: [&str; 4] = ["Status", "Config", "Usage", "Stats"];

/// `Settings   Status   [Config]   Usage`.
fn tab_bar(current: usize) -> String {
    let tabs: Vec<String> = TABS
        .iter()
        .enumerate()
        .map(|(index, tab)| if index == current { format!("[{tab}]") } else { format!(" {tab} ") })
        .collect();
    format!("Settings  {}", tabs.join("  "))
}

pub async fn run(start: &str, paths: &RuntimePaths, session: &mut Session, input: &mut TerminalInput) -> Result<()> {
    let _screen = SettingsScreen::enter()?;
    let mut frame = Screen::top_anchored();
    let mut tab = TABS.iter().position(|tab| tab.eq_ignore_ascii_case(start)).unwrap_or(0);
    let mut selected = 0;
    let mut range = 0;
    let mut notice: Option<String> = None;
    loop {
        let step = match tab {
            3 => {
                notice = None;
                let rows = crate::stats_view::rows(&crate::stats_view::load(session)?, range, chrono::Local::now().date_naive());
                match details_from_top_with(&tab_bar(tab), &rows, "r to change range \u{b7} \u{2190}/\u{2192} to switch tabs \u{b7} Esc to close", &['r'], &mut frame)? {
                    Some('r') => {
                        range = (range + 1) % crate::stats_view::RANGES.len();
                        continue;
                    }
                    Some('<') => -1,
                    Some('>') => 1,
                    _ => return Ok(()),
                }
            }
            1 => match config(paths, session, input, selected, notice.as_deref(), &mut frame).await? {
                ConfigOutcome::Switch(step) => {
                    notice = None;
                    step
                }
                ConfigOutcome::Stay(index, next_notice) => {
                    selected = index;
                    notice = next_notice;
                    continue;
                }
                ConfigOutcome::Close => return Ok(()),
            },
            _ => {
                notice = None;
                let rows = if tab == 0 { status_rows(session).await? } else { usage_rows(session, paths)? };
                match details_from_top_with(&tab_bar(tab), &rows, "\u{2190}/\u{2192} to switch tabs \u{b7} Esc to close", &[], &mut frame)? {
                    Some('<') => -1,
                    Some('>') => 1,
                    _ => return Ok(()),
                }
            }
        };
        tab = (tab as isize + step).rem_euclid(TABS.len() as isize) as usize;
    }
}

async fn status_rows(session: &Session) -> Result<Vec<String>> {
    Ok(crate::status_commands::text(session, "")
        .await?
        .lines()
        .skip(1)
        .map(str::to_owned)
        .collect())
}

/// The reference CLI's Usage tab: cost, time, code changes and tokens.
fn usage_rows(session: &Session, paths: &RuntimePaths) -> Result<Vec<String>> {
    let usage = crate::display_commands::usage(session)?;
    let billing = deepseek_code_core::services::usage::session_cost(&session.store.db, &session.id, &paths.read_config()?)?;
    let count = |key: &str| usage[key].as_i64().unwrap_or(0);
    let seconds = |ms: i64| {
        let seconds = ms / 1000;
        if seconds < 60 { format!("{seconds}s") } else { format!("{}m {}s", seconds / 60, seconds % 60) }
    };
    let (added, removed) = session.selected_session()?.read(|r| r.changed_lines())?;
    let wall = crate::terminal::STARTED.get().map_or(0, |started| started.elapsed().as_millis() as i64);
    let cost = match billing["total_usd"].as_f64() {
        Some(total) if billing["unpriced_requests"].as_i64().unwrap_or(0) == 0 => format!("${total:.4}"),
        Some(total) => format!("${total:.4} (some requests unpriced)"),
        None => "unknown".into(),
    };
    Ok(vec![
        "Session".into(),
        format!("Total cost:            {cost}"),
        format!("Total duration (API):  {}", seconds(count("duration_ms"))),
        format!("Total duration (wall): {}", seconds(wall)),
        format!("Total code changes:    {added} lines added, {removed} lines removed"),
        format!(
            "Usage:                 {} uncached input, {} output, {} cache read, {} cache write",
            count("input_uncached"),
            count("output"),
            count("cache_read"),
            count("cache_write")
        ),
    ])
}

enum ConfigOutcome {
    Switch(isize),
    Stay(usize, Option<String>),
    Close,
}

/// Description shown in the third column of the `/config` table.
fn setting_description(key: &str) -> &'static str {
    match key {
        "knowledge" => "Repository overview and area cards in .agents/knowledge/",
        "language" => "auto follows system locale \u{b7} en English \u{b7} zh 中文",
        "color-scheme" => {
            "default uses theme colors \u{b7} e-ink uses the terminal foreground for pale text"
        }
        "tool-display" => {
            "default shows result previews \u{b7} compact shows clickable tool headers"
        }
        "idle-compaction" => "compact a long conversation before its prompt cache expires",
        "shell" => "tool and terminal shell (git-bash, brush, pwsh, wsl)",
        "fetch-playwright" => "on retries failed WebFetch with local headless Chrome via Playwright",
        "sandbox" => "what commands may change: read-only, workspace-write, danger-full-access",
        _ => "",
    }
}

/// The message a Config action leaves on the panel. A failure keeps its text
/// visible after the screen is redrawn instead of being cleared at once.
fn outcome_notice(label: &str, result: &Result<()>) -> Option<String> {
    result
        .as_ref()
        .err()
        .map(|error| format!("{label}: {error:#}"))
}

/// Saves the sandbox mode in the user settings. It applies from the next
/// tool call, unless `--sandbox` or the project's `.agents` settings choose
/// another mode, which the error then names.
fn set_sandbox_mode(paths: &RuntimePaths, session: &Session, value: &str) -> Result<()> {
    use deepseek_code_core::tools::sandbox;
    let mode = sandbox::Mode::parse(value).context("unknown sandbox mode")?;
    deepseek_code_core::services::permission_updates::set_user_sandbox_mode(&paths.data_dir, mode)?;
    let (effective, source) = sandbox::resolve_mode(&sandbox::settings(&paths.data_dir, &session.workspace));
    anyhow::ensure!(
        effective == mode,
        "saved {mode} in your settings, but {} keeps {effective}",
        if source == sandbox::ModeSource::Launch { "--sandbox" } else { "this project's .agents settings" }
    );
    Ok(())
}

/// The Config tab: each setting with its value; Enter changes it.
async fn config(paths: &RuntimePaths, session: &mut Session, input: &mut TerminalInput, selected: usize, notice: Option<&str>, frame: &mut Screen) -> Result<ConfigOutcome> {
    let display = crate::display_commands::load(session)?;
    let presentation = crate::terminal::presentation::Presentation::load(paths)?;
    let effort = crate::session_commands::session_effort(session)?.unwrap_or_else(|| "default".into());
    let autocompact = crate::session_commands::autocompact_label(session)?;
    let compact_reminder = crate::session_commands::compact_reminder_label(session)?;
    let compact_min = crate::session_commands::compact_min_label(session)?;
    let context = crate::services::context(paths)?;
    let memory = deepseek_code_core::services::memory_files::config(&context)?;
    let on_off = |on| if on { "on" } else { "off" }.to_owned();
    let team_label = if memory.team_enabled && deepseek_code_core::services::teams::team_for_session(&paths.data_dir, &session.id)?.is_none() {
        "Team memory (no bound team)"
    } else {
        "Team memory"
    };
    let experience = deepseek_code_core::experience::enabled(&context);
    let knowledge = deepseek_code_core::project_knowledge::enabled(&context);
    let saved = paths.read_config()?;
    let language = ui_language::display_value(saved.language.as_deref());
    let members =
        deepseek_code_core::super_agent::SuperAgentConfig::load(&crate::services::context(paths)?)?
            .agents;
    let model = |id: Option<String>| id.unwrap_or_else(|| "inherit".into());
    let settings: Vec<(&str, &str, String)> = vec![
        ("model", "Model", session.binding_state().model.clone()),
        ("provider", "Provider", session.binding_state().provider_id.clone()),
        ("language", "Language", language),
        (assistant_name::KEY, "Assistant name", assistant_name::load(&paths.data_dir)?),
        ("permissions", "Permission mode", session.permission_mode().to_owned()),
        (
            "sandbox",
            "Sandbox",
            deepseek_code_core::tools::sandbox::resolve_mode(
                &deepseek_code_core::tools::sandbox::settings(&paths.data_dir, &session.workspace),
            )
            .0
            .to_string(),
        ),
        ("effort", "Effort", effort),
        ("autocompact", "Auto-compact", autocompact),
        (
            "idle-compaction",
            "Idle compaction",
            on_off(crate::idle_compaction::enabled(paths)),
        ),
        ("compact-reminder", "Compact reminder", compact_reminder),
        ("compact-min", "Compact minimum", compact_min),
        ("memory.global", "Global memory", on_off(memory.global_enabled)),
        ("memory.project", "Project memory", on_off(memory.project_enabled)),
        ("memory.team", team_label, on_off(memory.team_enabled)),
        ("memory.session", "Session memory", on_off(memory.session_enabled)),
        ("memory.profile", "Profile memory", on_off(memory.profile_enabled)),
        ("experience", "Experience", if experience { "on" } else { "off" }.into()),
        ("knowledge", "Project knowledge", on_off(knowledge)),
        ("theme", "Theme", display.theme.clone()),
        (
            "color-scheme",
            "Color scheme",
            presentation.color_scheme().into(),
        ),
        (
            "tool-display",
            "Tool display",
            presentation.tool_display().into(),
        ),
        // As in the reference CLI; /vim toggles the same setting.
        ("editor", "Editor mode", if crate::terminal::vim::enabled(&paths.data_dir) { "vim" } else { "normal" }.into()),
        ("color", "Prompt color", display.color.clone()),
        ("focus", "Focus mode", display.focus.to_string()),
        ("output-style", "Output style", display.output_style.clone()),
        ("tui", "Terminal renderer", display.tui.clone()),
        ("search", "Web search", crate::interactive_config::search_status(&saved.deepseek_search)),
        ("fetch-proxy", "Web fetch proxy", crate::interactive_config::fetch_proxy_status(&saved.web_fetch)),
        (
            "fetch-playwright",
            "Web fetch Playwright",
            on_off(
                deepseek_code_core::config::web_fetch::load_settings(&paths.data_dir)
                    .map(|s| s.effective_playwright_fallback())
                    .unwrap_or(true),
            ),
        ),
        ("shell", "Shell", crate::interactive_config::shell_status(&paths.data_dir)),
        ("statusline", "Status line", "configure \u{203a}".into()),
        (
            "superAgent.agents.coder.model",
            "Coder model",
            model(members.coder.model),
        ),
        (
            "superAgent.agents.reviewer.model",
            "Reviewer model",
            model(members.reviewer.model),
        ),
        (
            "superAgent.agents.tester.enabled",
            "Enable Tester",
            members.tester.enabled.to_string(),
        ),
        (
            "superAgent.agents.tester.model",
            "Tester model",
            model(members.tester.model),
        ),
    ];
    let rows: Vec<TableRow> = settings
        .iter()
        .map(|(key, label, value)| {
            let description = setting_description(key);
            TableRow {
                name: (*label).to_owned(),
                value: value.clone(),
                description: description.to_owned(),
                alias: (*key).to_owned(),
            }
        })
        .collect();
    let bar = tab_bar(1);
    let picker = TablePicker {
        heading: &bar,
        subtitle: notice,
        rows: &rows,
        search: true,
        hint: "Type to filter \u{b7} Enter/Space to change \u{b7} \u{2190}/\u{2192} to switch tabs \u{b7} Esc to close",
        selected,
    };
    let index = match picker.run_keys_with(&[Key::Left, Key::Right, Key::Space], frame)? {
        Picked::Entry(index) | Picked::Key(Key::Space, Some(index)) => index,
        Picked::Key(Key::Left, _) => return Ok(ConfigOutcome::Switch(-1)),
        Picked::Key(Key::Right, _) => return Ok(ConfigOutcome::Switch(1)),
        _ => return Ok(ConfigOutcome::Close),
    };
    let (key, label, value) = &settings[index];
    let choices: &[&str] = match *key {
        "language" => &ui_language::CHOICES,
        "permissions" => &["ask", "accept-edits", "plan", "auto", "dont-ask"],
        "sandbox" => &["read-only", "workspace-write", "danger-full-access"],
        "effort" => &crate::session_commands::EFFORTS,
        "autocompact" => &["default", "off", "70%", "80%", "90%"],
        "compact-reminder" => &["default", "30%", "40%", "50%", "60%", "70%", "80%", "90%"],
        "compact-min" => &["default", "5%", "10%", "20%", "30%", "40%", "50%"],
        key if key.starts_with("memory.") => &["on", "off"],
        "experience" | "knowledge" | "idle-compaction" | "fetch-playwright" => &["on", "off"],
        "theme" => &["dark", "light", "dark-daltonized", "light-daltonized", "dark-ansi", "light-ansi"],
        "color-scheme" => &["default", "e-ink"],
        "tool-display" => &["default", "compact"],
        "superAgent.agents.tester.enabled" => &["true", "false"],
        "color" => &["default", "red", "orange", "yellow", "green", "blue", "purple", "pink", "cyan"],
        "focus" => &["on", "off"],
        "editor" => &["normal", "vim"],
        "output-style" => &["default", "explanatory", "learning"],
        "tui" => &["default", "fullscreen"],
        _ => &[],
    };
    let result = if choices.is_empty() {
        // Model, provider, search and the proxy keep their own pickers or prompts.
        // The line-oriented prompt starts on a clean screen and cursor.
        let _ = crossterm::execute!(
            crate::terminal_output::stderr(),
            crossterm::terminal::Clear(crossterm::terminal::ClearType::All),
            crossterm::cursor::MoveTo(0, 0)
        );
        let result = if let Some(field) = key.strip_prefix("superAgent.agents.") {
            if let Some(value) = input
                .read_answer("Model ID (inherit uses the Router model): ")
                .await?
            {
                deepseek_code_core::super_agent::SuperAgentConfig::set_member(
                    &crate::services::context(paths)?,
                    field,
                    value.trim(),
                )
            } else {
                Ok(())
            }
        } else if *key == assistant_name::KEY {
            crate::interactive_config::configure_assistant_name(paths, input, None).await
        } else {
            let command = match *key {
                "model" => "/model".to_owned(),
                "search" => "/search-config".to_owned(),
                "fetch-proxy" => "/config fetch-proxy".to_owned(),
                "shell" => "/config shell".to_owned(),
                _ => format!("/{key}"),
            };
            Box::pin(crate::interactive_config::handle(&command, paths, session, input)).await.map(|_| ())
        };
        // The line-oriented prompt drew over the alternate screen; repaint this frame.
        frame.reflow();
        result
    } else {
        // As in the reference CLI, Enter or Space moves to the next value in place.
        let choice = choices.iter().position(|choice| choice == value).map_or(0, |current| (current + 1) % choices.len());
        match Some(choice) {
            Some(choice) if choices[choice] != value => match *key {
                "superAgent.agents.tester.enabled" => {
                    deepseek_code_core::super_agent::SuperAgentConfig::set_member(
                        &crate::services::context(paths)?,
                        "tester.enabled",
                        choices[choice],
                    )
                }
                "language" => crate::interactive_config::set_language(paths, choices[choice]).map(|_| ()),
                "color-scheme" | "tool-display" => {
                    crate::terminal::presentation::set(paths, key, choices[choice])
                }
                "permissions" => session.set_permission_mode(choices[choice]).await,
                "sandbox" => set_sandbox_mode(paths, session, choices[choice]),
                "editor" => crate::terminal::vim::set_enabled(&paths.data_dir, choices[choice] == "vim").map(|()| input.set_vim(choices[choice] == "vim")),
                key if key.starts_with("memory.") => crate::config::set_memory_switch(paths, &key["memory.".len()..], choices[choice] == "on"),
                "idle-compaction" => {
                    crate::idle_compaction::set_enabled(paths, choices[choice] == "on")
                }
                "experience" => deepseek_code_core::experience::set_enabled(
                    &crate::services::context(paths)?,
                    choices[choice] == "on",
                ),
                "knowledge" => deepseek_code_core::project_knowledge::set_enabled(
                    &crate::services::context(paths)?,
                    choices[choice] == "on",
                ),
                "fetch-playwright" => {
                    deepseek_code_core::config::web_fetch::set_playwright_fallback(
                        &paths.data_dir,
                        choices[choice] == "on",
                    )
                }
                "effort" | "autocompact" | "compact-reminder" | "compact-min" => crate::session_commands::handle(&format!("/{key}"), choices[choice], paths, session).await.map(|_| ()),
                _ => crate::display_commands::handle(&format!("/{key}"), choices[choice], paths, session).await.map(|_| ()),
            },
            _ => Ok(()),
        }
    };
    let mut notice = outcome_notice(label, &result);
    if result.is_ok() {
        match *key {
            "search" => {
                notice = Some(format!(
                    "{label}: {}",
                    crate::interactive_config::search_status(&paths.read_config()?.deepseek_search)
                ))
            }
            "fetch-proxy" => {
                notice = Some(format!(
                    "{label}: {}",
                    crate::interactive_config::fetch_proxy_status(&paths.read_config()?.web_fetch)
                ))
            }
            "shell" => {
                notice = Some(format!(
                    "{label}: {}",
                    crate::interactive_config::shell_status(&paths.data_dir)
                ))
            }
            _ => {}
        }
    }
    Ok(ConfigOutcome::Stay(index, notice))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_config_actions_keep_their_message_for_the_redraw() {
        let error: Result<()> = Err(anyhow::anyhow!("bad value"));
        assert_eq!(
            outcome_notice("Web fetch proxy", &error).as_deref(),
            Some("Web fetch proxy: bad value")
        );
        let ok: Result<()> = Ok(());
        assert!(outcome_notice("Theme", &ok).is_none());
    }
}
