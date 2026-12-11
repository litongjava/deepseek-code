#[cfg(test)]
#[path = "../../core/tests/support/session_sql.rs"]
mod fixture_sql;
#[cfg(all(test, target_os = "linux"))]
#[path = "../tests/support/linux_terminal.rs"]
mod linux_terminal;
#[macro_use]
mod terminal_output;
mod request_attempts;
mod acp;
mod app_server;
mod signals;
mod session_export;
// Local command output shares the terminal's display-only history.
macro_rules! command_eprintln {
    ($($arg:tt)*) => {{
        use std::io::IsTerminal as _;
        if std::io::stderr().is_terminal() {
            let _ = crate::terminal::print_recorded(&format!("{}\n", format_args!($($arg)*)));
        } else {
            eprintln!($($arg)*);
        }
    }};
}
macro_rules! command_println {
    ($($arg:tt)*) => {{
        use std::io::IsTerminal as _;
        if std::io::stdout().is_terminal() && std::io::stderr().is_terminal() {
            let _ = crate::terminal::print_recorded(&format!("{}\n", format_args!($($arg)*)));
        } else { println!($($arg)*); }
    }};
}
mod account_commands;
mod server_account;
mod agent_commands;
mod alias_panel;
mod alias_submission;
mod args;
mod background_commands;
mod batch_commands;
mod command_catalog;
mod compaction;
mod config;
mod context_commands;
mod cua_commands;
mod debug_logging;
mod design_commands;
mod display_commands;
mod doctor_commands;
mod env_init;
mod extended_commands;
mod feedback_commands;
mod help;
mod headless;
mod headless_commands;
mod hook_progress;
mod hooks_menu;
mod ide_commands;
mod images;
mod interactive_config;
mod keybindings;
mod launch_permissions;
#[allow(dead_code)]
mod legacy_api_config;
mod local_coordination;
mod lsp_commands;
mod magic_docs;
mod mcp_commands;
mod mcp_menu;
mod mcp_prompts;
mod mcp_states;
mod memory;
mod memory_shortcut;
mod mentions;
mod migration;
mod mode_panel;
mod observe;
mod output;
mod permission_commands;
mod permissions_menu;
mod persistent_worker;
mod plugins;
mod plugins_panel;
mod powerup;
mod idle_compaction;
mod prompt_suggestion;
mod provider_panel;
mod remote_client;
mod remote_commands;
mod remote_host;
mod repl;
mod repl_loop;
mod resource_commands;
mod resource_sampling;
mod restart;
mod rewind_commands;
mod sdk;
mod sdk_control;
mod sdk_hooks;
mod sdk_initialization;
mod sdk_input;
mod sdk_mcp;
mod sdk_messages;
mod sdk_operations;
mod sdk_queries;
mod services;
mod session;
mod session_commands;
mod session_trust;
mod settings_dialog;
mod shell_mode;
mod skill_commands;
mod startup_options;
mod startup_prompts;
mod stats_view;
mod status_commands;
mod statusline_commands;
mod super_agent_tick;
mod im_commands;
mod im_guide;
mod task_commands;
#[allow(dead_code)]
mod terminal;
mod tool_settings;
mod voice;
mod worker_binding;
use deepseek_code_core::db::session_store::GlobalSetting;
use deepseek_code_core::native_engine::session_binding::store as binding_store;
mod worker_frontend;
mod workflow_commands;
mod workflow_runner;
mod workflows_view;

use anyhow::{ensure, Context, Result};
use args::{Cli, Commands, McpCommands, ModeCommands, OutputFormat, SessionCommands, SkillsCommands};
use deepseek_code_core::{
    mcp::McpServerManager,
    runtime::{RuntimePaths, SessionStore},
    skills::SkillsManager,
};
use std::{
    collections::BTreeMap,
    io::{self, IsTerminal, Read, Write},
    path::PathBuf,
};

/// Rebuild the interactive slash list from disk; `/reload-skills` and a
/// successful `/skills state` change both need exactly this.
async fn reload_skill_commands(
    paths: &RuntimePaths,
    workspace: &std::path::Path,
    skills: &mut BTreeMap<String, String>,
    input: &mut Option<terminal::input::TerminalInput>,
) -> Result<usize> {
    let updated = skill_commands::load_for_workspace(paths, workspace).await?;
    *skills = updated;
    input
        .as_mut()
        .context("interactive reader")?
        .set_commands(skill_commands::catalog(skills));
    Ok(skills.len())
}

/// Prints a turn or command error once, after removing an input box a
/// finished turn left on screen for the prompt.
fn report_error(error: anyhow::Error) -> Result<()> {
    if error.is::<terminal_output::StdoutWriteFailed>() {
        return Err(error);
    }
    if !worker_frontend::already_presented(&error) && !deepseek_code_core::foreground::refused(&error) {
        terminal::release_handoff();
        command_eprintln!("Error: {error:#}");
    }
    Ok(())
}

/// Tool calls nest deep futures. Windows gives the main thread a small stack and
/// debug builds overflow it mid-turn, aborting the process (0xc00000fd) before
/// the turn can report anything. Run the runtime on a thread with room.
const MAIN_STACK_SIZE: usize = 16 * 1024 * 1024;

enum MainEvent {
    Changed,
    ExitCode(i32),
    Handoff(u64, std::sync::mpsc::Sender<()>),
    Finished(std::process::ExitCode),
}

tokio::task_local! {
    static MAIN_EVENTS: std::sync::mpsc::Sender<MainEvent>;
}

enum MainDecision {
    Wait(Option<std::time::Instant>),
    Transferred,
    Exit(std::process::ExitCode, bool),
}

fn wait_for_main(events: std::sync::mpsc::Receiver<MainEvent>) -> std::process::ExitCode {
    let mut candidate = None;
    let mut forwarded = None;
    let mut handoff = None;
    loop {
        let deadline = match worker_frontend::Shutdown::seal(candidate, &mut handoff) {
            MainDecision::Exit(status, clean) => {
                if clean && status == std::process::ExitCode::SUCCESS {
                    if let Some(code) = forwarded { std::process::exit(code); }
                }
                return status;
            }
            MainDecision::Transferred => { candidate = None; continue; }
            MainDecision::Wait(deadline) => deadline,
        };
        let event = match deadline {
            Some(end) => match events.recv_timeout(end.saturating_duration_since(std::time::Instant::now())) {
                Ok(event) => event,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(_) => return std::process::ExitCode::FAILURE,
            },
            None => match events.recv() { Ok(event) => event, Err(_) => return std::process::ExitCode::FAILURE },
        };
        match event {
            MainEvent::Changed => {},
            MainEvent::ExitCode(code) => forwarded = Some(code),
            MainEvent::Handoff(scope, ready) => handoff = Some((scope, ready)),
            MainEvent::Finished(code) => candidate = Some(code),
        }
    }
}

async fn startup_enabled_mcp_ids(paths: &RuntimePaths, session: &session::Session) -> Vec<String> {
    use deepseek_code_core::mcp::states::{self as mcp_states, McpState};
    let Ok((servers, _)) = session.mcp_servers_snapshot().await else {
        return Vec::new();
    };
    let stored = mcp_states::load(&paths.data_dir);
    let mut ids: Vec<String> = servers
        .into_iter()
        .filter(|server| !mcp_menu::untouched_preset(server))
        .filter(|server| mcp_states::shown(&stored, &server.id, server.enabled) != McpState::Off)
        .map(|server| server.id)
        .collect();
    ids.sort();
    ids.dedup();
    ids
}

fn startup_loaded_skill_names(paths: &RuntimePaths, session: &session::Session) -> Vec<String> {
    use deepseek_code_core::skills::states::{self as skill_states, SkillState};
    let _ = deepseek_code_core::skills::SkillsManager::with_path(paths.data_dir.join("skills"))
        .ensure_installed();
    let mut commands =
        deepseek_code_core::skills::discovery::discover(&paths.data_dir, &session.workspace)
            .unwrap_or_default();
    if let Ok(context) = services::context(paths) {
        if let Ok(plugin_skills) = deepseek_code_core::services::plugins::skill_commands_for_workspace(
            &context,
            Some(&session.workspace),
        ) {
            commands.extend(plugin_skills);
        }
    }
    let states = skill_states::load(&paths.data_dir);
    let active_mode = deepseek_code_core::modes::active_mode_for_workspace(
        &paths.data_dir,
        Some(&session.workspace),
    );
    let bundled = deepseek_code_core::skills::discovery::bundled_dir(&paths.data_dir);
    let mut names: Vec<String> = commands
        .into_iter()
        .filter(|(name, cmd)| {
            let is_bundled = cmd.path.starts_with(&bundled);
            deepseek_code_core::modes::effective_skill_state(
                &active_mode,
                &states,
                name,
                is_bundled,
            ) != SkillState::Off
        })
        .map(|(name, _)| name)
        .collect();
    names.sort();
    names.dedup();
    names
}

fn forward_exit(code: i32) -> Result<()> {
    MAIN_EVENTS.try_with(|events| events.send(MainEvent::ExitCode(code))).context("Missing frontend exit owner")??;
    Ok(())
}

fn main() -> std::process::ExitCode {
    cli_main(Cli::parse_with_mode_source)
}

/// The executable that hosts this session's worker. Unit tests that run the
/// CLI inside the test binary point it at a wrapper that re-enters that CLI.
pub(crate) fn worker_executable() -> std::io::Result<std::path::PathBuf> {
    #[cfg(test)]
    if let Some(path) = std::env::var_os("DCL_TEST_SELF_EXE") {
        return Ok(path.into());
    }
    std::env::current_exe()
}

fn cli_main(parse_cli: fn() -> Result<Cli, clap::Error>) -> std::process::ExitCode {
    if let Some(code) = deepseek_code_core::tools::brush_shell::run_internal_role_from_args() {
        return std::process::ExitCode::from(code.clamp(0, 255) as u8);
    }
    deepseek_code_core::tools::brush_shell::enable_bundled_coreutils();
    terminal_output::capture_terminals();
    // Internal managed-PTY roles are separate execs of this executable and must
    // run before the Tokio runtime, argument parsing or any database handle
    // exists. Nothing is printed for a normal start.
    match deepseek_code_core::tools::run_internal_pty_role() {
        Ok(Some(code)) => return std::process::ExitCode::from(code.clamp(0, 255) as u8),
        Ok(None) => {}
        Err(error) => {
            eprintln!("Managed PTY role failed: {error:#}");
            return std::process::ExitCode::FAILURE;
        }
    }
    // The ToolScript owner is a private process mode. It must be dispatched
    // before this binary starts its own runtime: the worker builds one itself,
    // and nesting a runtime inside a runtime would panic.
    #[cfg(not(target_os = "android"))]
    match deepseek_code_core::native_engine::toolscript_job::run_worker_from_env() {
        Ok(true) => return std::process::ExitCode::SUCCESS,
        Ok(false) => {}
        Err(error) => {
            eprintln!("ToolScript worker failed: {error:#}");
            return std::process::ExitCode::FAILURE;
        }
    }
    // Only the stack size changes: the runtime keeps its multi-threaded
    // scheduler, and every worker thread gets the same room so a nested tool
    // call cannot overflow any of them.
    let build = || {
        tokio::runtime::Builder::new_multi_thread()
            .thread_stack_size(MAIN_STACK_SIZE)
            .thread_name("dcl-worker")
            .enable_all()
            .build()
    };
    let (events, receive) = std::sync::mpsc::channel();
    match std::thread::Builder::new()
        .name("dcl-main".into())
        .stack_size(MAIN_STACK_SIZE)
        .spawn(move || {
            let status = std::panic::catch_unwind(|| match build() {
                Ok(runtime) => {
                    runtime.block_on(MAIN_EVENTS.scope(events.clone(), async_main(parse_cli)))
                }
                Err(error) => {
                    eprintln!("Starting the runtime: {error}");
                    std::process::ExitCode::FAILURE
                }
            })
            .unwrap_or(std::process::ExitCode::FAILURE);
            let _ = events.send(MainEvent::Finished(status));
        }) {
        // Runtime teardown and final terminal writes take place on dcl-main.
        // A foreground stop can bound them even if that thread cannot wake.
        Ok(_thread) => wait_for_main(receive),
        Err(error) => {
            eprintln!("Starting the main thread: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

async fn async_main(parse_cli: fn() -> Result<Cli, clap::Error>) -> std::process::ExitCode {
    #[cfg(windows)]
    let _console_modes = terminal::screen_mode::ConsoleModes::capture();
    // Inside a sandbox with a domain allowlist: carry the proxy, then run the command.
    if let Some(code) = deepseek_code_core::tools::sandbox::run_bridge_from_args() {
        return std::process::ExitCode::from(code.clamp(0, 255) as u8);
    }
    match deepseek_code_core::services::batch::run_worker_from_env() {
        Ok(true) => return std::process::ExitCode::SUCCESS,
        Ok(false) => {}
        Err(error) => {
            eprintln!("Batch worker failed: {error:#}");
            return std::process::ExitCode::FAILURE;
        }
    }
    match deepseek_code_core::services::background_sessions::run_worker_from_env() {
        Ok(true) => return std::process::ExitCode::SUCCESS,
        Ok(false) => {}
        Err(error) => {
            eprintln!("Background worker failed: {error:#}");
            return std::process::ExitCode::FAILURE;
        }
    }
    match deepseek_code_core::services::session_worker::run_supervisor_from_env() {
        Ok(true) => return std::process::ExitCode::SUCCESS,
        Ok(false) => {}
        Err(error) => {
            eprintln!("Session supervisor failed: {error:#}");
            return std::process::ExitCode::FAILURE;
        }
    }
    match worker_binding::retire_from_env().await {
        Ok(true) => return std::process::ExitCode::SUCCESS,
        Ok(false) => (),
        Err(error) => { eprintln!("Worker retirement failed: {error}"); return std::process::ExitCode::FAILURE; }
    }
    match Box::pin(persistent_worker::run_from_env()).await {
        Ok(true) => return std::process::ExitCode::SUCCESS,
        Ok(false) => {}
        Err(error) => {
            eprintln!("Session host failed: {error:#}");
            return std::process::ExitCode::FAILURE;
        }
    }
    // Register Ctrl-C, SIGTERM and SIGHUP before any turn can start, so a
    // termination signal always reaches the turn's own cancellation instead of
    // killing the process before its owned work is cleaned up. A failed
    // registration stops startup: running with a partial handler set could
    // silently ignore a termination signal.
    if let Err(error) = worker_frontend::Shutdown::install() {
        eprintln!("Error: {error}");
        return std::process::ExitCode::FAILURE;
    }
    let mut cli = match parse_cli() {
        Ok(cli) => cli,
        Err(error) => {
            let code = error.exit_code();
            if error.print().is_err() || forward_exit(code).is_err() { return std::process::ExitCode::FAILURE; }
            return std::process::ExitCode::SUCCESS;
        }
    };
    if cli.agent_teams {
        std::env::set_var("DEEPSEEK_CODE_EXPERIMENTAL_AGENT_TEAMS", "1");
    }
    cli.normalize();
    worker_frontend::Shutdown::single_command(
        single_command(&cli) && cli.input_format != args::InputFormat::StreamJson,
    );
    terminal::configure_accessibility(cli.ax_screen_reader);
    debug_logging::install(cli.verbose);
    let result = deepseek_code_core::foreground::inherit(Box::pin(run(&mut cli))).await;
    let result = result.and_then(|()| worker_frontend::Shutdown::output_result());
    terminal::release_handoff();
    // A termination request ends the process nonzero even when the interrupted
    // command or prompt swallowed the turn's cancellation error.
    if signals::terminating() && !result.as_ref().is_err_and(|e| e.is::<terminal_output::StdoutWriteFailed>()) {
        if result.is_ok() {
            terminal_output::stderr_diagnostic(format_args!("Interrupted."));
        }
        return std::process::ExitCode::FAILURE;
    }
    if let Err(error) = result {
        if !worker_frontend::already_presented(&error) && !deepseek_code_core::foreground::refused(&error) {
            if let Err(output_error) = output::report_startup_error(&cli, &error) {
                terminal_output::stderr_diagnostic(format_args!(
                    "Cannot write error result: {output_error}"
                ));
            }
            terminal_output::stderr_diagnostic(format_args!("Error: {error:#}"));
        }
        std::process::ExitCode::FAILURE
    } else {
        std::process::ExitCode::SUCCESS
    }
}

fn absolute(path: PathBuf) -> Result<PathBuf> {
    Ok(if path.is_absolute() {
        path
    } else {
        std::env::current_dir()?.join(path)
    })
}

use session::TurnOrigin;

/// A submitted prompt's turn; image paths in it are sent as images.
async fn prompt_turn(
    cli: &Cli,
    session: &mut session::Session,
    prompt: &str,
    input: &mut Option<terminal::input::TerminalInput>,
    origin: TurnOrigin<'_>,
) -> Result<()> {
    let typed = match origin {
        TurnOrigin::Alias(literal) => literal,
        _ => prompt,
    };
    terminal::title::name_topic(session, typed);
    if session.uses_worker() {
        let paths = images::image_paths(&session.workspace, typed);
        if !paths.is_empty() {
            session.ensure_writable_workspace("the prompt")?;
            session.allow_automatic_wake();
            return worker_frontend::turn(cli, session, prompt, input, origin, Some(worker_frontend::WorkerInput::Images(paths))).await;
        }
        return session.turn(cli, prompt, input, origin).await;
    }
    let Some(content) = images::content(&session.workspace, typed, prompt)? else {
        return session.turn(cli, prompt, input, origin).await;
    };
    session.sdk_content = Some(content);
    let result = session.turn(cli, prompt, input, origin).await;
    session.sdk_content = None;
    result
}

/// Commands that submit a model turn or a side model request must wait while
/// another process owns the session.
fn starts_turn_command(command: &str, argument: &str) -> bool {
    match command {
        "/plan" | "/btw" | "/compact" => true,
        "/loop" => {
            let argument = argument.trim();
            !argument.is_empty()
                && argument != "list"
                && argument.split_whitespace().next() != Some("stop")
        }
        "/goal" => !argument.trim().is_empty() && !session_commands::is_goal_clear(argument),
        _ => command.starts_with(deepseek_code_core::cli_commands::MCP_PROMPT_PREFIX),
    }
}

/// Whether this REPL must stay read-only: another owner exists now, or the
/// observer watched a turn that is still finalizing.
fn observing_session(
    session: &session::Session,
    announced: bool,
    state: observe::State,
) -> Result<bool> {
    Ok((announced && state == observe::State::Running)
        || worker_frontend::occupancy(session)?.is_some())
}

/// A session that may still own the turn must be left without stopping it.
/// An unreadable occupancy probe is treated as owned: uncertainty never kills
/// another process's work.
fn leaving_observing_session(
    session: &session::Session,
    announced: bool,
    state: observe::State,
) -> bool {
    !matches!(exit_occupancy(session, announced, state), Ok(false))
}

/// Exit only decides who owns cleanup. Recovery can retire a supervisor
/// between spawn and its lifetime lock, so it belongs to admission alone.
fn exit_occupancy(session: &session::Session, announced: bool, state: observe::State) -> Result<bool> {
    use deepseek_code_core::services::{background_sessions, session_worker};
    let root = &session.paths.data_dir;
    Ok((announced && state == observe::State::Running)
        || session_worker::current(root, &session.id)?.is_some_and(|worker| worker.status == "starting")
        || background_sessions::active_session_ids(root)?.contains(&session.id)
        || observe::execution_lease_active(session)?)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExitAction {
    /// Leave the read-only view; the other worker keeps the session.
    LeaveObserver,
    /// No other owner was proven absent; the worker may be stopped.
    StopOwner,
}

fn exit_action(observing: Result<bool>) -> ExitAction {
    match observing {
        Ok(false) => ExitAction::StopOwner,
        // `Ok(true)` is observing; `Err` cannot prove the session is idle.
        _ => ExitAction::LeaveObserver,
    }
}

/// Read-only sessions must not enter multiline composition: a pending
/// composer would swallow `/exit` and `/resume`. Scheduled prompts are already
/// complete and skip composition too.
fn prompt_submission(
    scheduled: bool,
    read_only_missing: bool,
    composer: &mut terminal::prompt::Composer,
    line: String,
) -> terminal::prompt::Input {
    if scheduled || read_only_missing {
        terminal::prompt::Input::Command(line)
    } else {
        composer.push(line)
    }
}

/// A `-C`/`--path` launch must name the resumed project, not another cwd. A
/// missing primary folder can never match the existing launch directory.
fn launch_directory_matches(path: &std::path::Path, cwd: &std::path::Path) -> Result<()> {
    if path.is_dir() {
        ensure!(
            std::fs::canonicalize(path)? == std::fs::canonicalize(cwd)?,
            "--path differs from the resumed session's project"
        );
    } else {
        anyhow::bail!("--path differs from the resumed session's project");
    }
    Ok(())
}
fn single_command(cli: &Cli) -> bool {
    cli.init_only
        || cli.input_format == args::InputFormat::StreamJson
        || cli.print
        || cli.print_short
        || cli.no_interactive
        || cli.no_interactive_short
        || matches!(
            cli.command,
            Some(
                Commands::Query { .. }
                    | Commands::Agent { .. }
                    | Commands::Skills {
                        action: SkillsCommands::Execute { .. }
                    }
            )
        )
        || !io::stdin().is_terminal()
}

async fn run(cli: &mut Cli) -> Result<()> {
    if let Some(Commands::Help { topic, command }) = &cli.command {
        return help::show(topic.as_deref(), command);
    }
    cli.response_schema()?;
    let data_dir = match &cli.data_dir {
        Some(path) => path.clone(),
        None => deepseek_code_core::runtime::resolve_default_data_dir()?,
    };
    let paths = RuntimePaths::new(absolute(data_dir)?)?;
    if let Ok(saved) = paths.read_config() {
        deepseek_code_core::config::ui_language::set_language(saved.language.as_deref());
    }
    // Read-only commands must not initialize a data directory the user only
    // pointed at. Export migrates an existing v1 root before reading it.
    if cli.info {
        println!(
            "dcl {}\nOS: {}\nProject: {}\nData: {}\nEngine: deepseek-code-core (direct; no Bridge)",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::current_dir()?.display(),
            paths.data_dir.display()
        );
        return Ok(());
    }
    if let Some(Commands::Sessions {
        action: SessionCommands::Export { id, output },
    }) = &cli.command
    {
        if paths.data_dir.join("global.db").is_file() || paths.data_dir.join("sessions").is_dir() {
            let outcome = paths.layout().migrate_if_needed()?;
            if !outcome.warnings.is_empty() {
                eprintln!(
                    "Data layout warning: unexpected entries remain in {}: {}",
                    paths.data_dir.display(),
                    outcome.warnings.join(", ")
                );
            }
        }
        return session_export::run(&paths.data_dir, id, output.as_deref());
    }
    // The layout must be settled before logs, resource samples or databases are
    // opened: every one of them writes into a category directory.
    let outcome = paths.layout().migrate_if_needed()?;
    if !outcome.warnings.is_empty() {
        eprintln!(
            "Data layout warning: unexpected entries remain in {}: {}",
            paths.data_dir.display(),
            outcome.warnings.join(", ")
        );
    }
    // The coordination root resolves against the launch directory, before `-C`,
    // and the same absolute root is exported for every host child later.
    let launch_cwd = std::env::current_dir().ok();
    // Read-only coordination inspection runs before the resource sampler, logs,
    // environment mutation, provider setup or conversation database.
    if let Some(Commands::Sessions {
        action: SessionCommands::Live { json },
    }) = &cli.command
    {
        let launch_cwd =
            launch_cwd.as_deref().ok_or_else(|| local_coordination::unavailable(None))?;
        let coordination = local_coordination::resolve_paths(cli, launch_cwd)?;
        return local_coordination::show_live(&coordination, *json);
    }
    // Explicit task maintenance runs before any other startup work so it never
    // creates logs, environment state or task storage on its own, and never
    // imports anything automatically.
    if let Some(Commands::Tasks { action }) = &cli.command {
        return task_commands::run(&paths, action);
    }
    if let Some(Commands::Im { json, action }) = &cli.command {
        let resolved = action
            .clone()
            .unwrap_or(args::ImCommands::Status { json: *json });
        return im_commands::run(&paths, &resolved).await;
    }
    if let Some(Commands::Cua { action }) = &cli.command {
        return cua_commands::run(action).await;
    }
    if let Some(Commands::Tool { name, args }) = &cli.command {
        if let Some(path) = &cli.path {
            std::env::set_current_dir(path).context("Cannot open project directory")?;
        }
        let code = deepseek_code_core::tools::brush_shell::run_dc_tool_from_env(name, args);
        if code != 0 {
            forward_exit(code)?;
        }
        return Ok(());
    }
    if let Some(Commands::Brush { args }) = &cli.command {
        if let Some(path) = &cli.path {
            std::env::set_current_dir(path).context("Cannot open project directory")?;
        }
        let os_args: Vec<std::ffi::OsString> =
            args.iter().map(std::ffi::OsString::from).collect();
        let code = deepseek_code_core::tools::brush_shell::run_brush_subcommand(&os_args);
        if code != 0 {
            forward_exit(code)?;
        }
        return Ok(());
    }
    if let Some(Commands::Applet { name, args }) = &cli.command {
        if let Some(path) = &cli.path {
            std::env::set_current_dir(path).context("Cannot open project directory")?;
        }
        let mut os_args: Vec<std::ffi::OsString> = Vec::with_capacity(args.len() + 1);
        os_args.push(std::ffi::OsString::from(name));
        os_args.extend(args.iter().map(std::ffi::OsString::from));
        let code = deepseek_code_core::tools::brush_shell::run_bundled_coreutil(&os_args);
        if code != 0 {
            forward_exit(code)?;
        }
        return Ok(());
    }
    if let Some(Commands::Requests { session_id }) = &cli.command {
        print!(
            "{}",
            deepseek_code_core::native_engine::request_recording::list(
                &paths.data_dir,
                session_id
            )?
        );
        return Ok(());
    }
    let _resource_sampler = resource_sampling::start(&paths.data_dir);
    // Engine code that has no RuntimePaths (e.g. the task tools) and child
    // processes resolve the data directory from the environment.
    std::env::set_var(deepseek_code_core::runtime::DATA_DIR_ENV, &paths.data_dir);
    debug_logging::configure_terminal(
        paths
            .layout()
            .logs()
            .join(format!("cli-{}.log", std::process::id())),
    )?;
    if let Some(path) = &cli.path {
        std::env::set_current_dir(path).context("Cannot open project directory")?;
    }
    if cli.debug.is_some() || cli.debug_file.is_some() {
        let log = cli.debug_file.clone().unwrap_or_else(|| {
            paths
                .layout()
                .debug_logs()
                .join(format!("debug-{}.log", uuid::Uuid::new_v4()))
        });
        debug_logging::configure_filtered(log, cli.debug.as_deref().unwrap_or(""))?;
    }
    let mut skill_prompt = None;
    match &cli.command {
        Some(
            Commands::Requests { .. }
            | Commands::Cua { .. }
            | Commands::Tool { .. }
            | Commands::Brush { .. }
            | Commands::Applet { .. },
        ) => unreachable!("handled before startup"),
        Some(Commands::Auth { action }) => return account_commands::run(&paths, action).await,
        Some(Commands::Server { action }) => return server_account::run(&paths, action).await,
        Some(Commands::Plugin { action }) => return plugins::run(&paths, action).await,
        Some(Commands::Update { url }) => {
            let update =
                deepseek_code_core::services::updates::check(url, env!("CARGO_PKG_VERSION"))
                    .await?;
            return services::print(
                &serde_json::json!({"up_to_date":update.is_none(),"update":update}),
            );
        }
        Some(Commands::StressTest {
            concurrency,
            iterations,
            endpoint,
            allow_remote,
        }) => {
            return tokio::select! {result=deepseek_code_core::services::diagnostics::stress(*concurrency,*iterations,endpoint.clone(),*allow_remote)=>services::print(&result?), _=crate::signals::interrupted()=>anyhow::bail!("Diagnostics cancelled")};
        }
        Some(Commands::Learning { action }) => return migration::learning(&paths, action).await,
        Some(Commands::Performance { action }) => {
            return migration::performance(&paths, action).await
        }
        Some(Commands::Project { action }) => return migration::project(action).await,
        Some(Commands::Cron { action }) => {
            return migration::cron(&paths, &std::env::current_dir()?, action).await
        }
        Some(Commands::WorkflowRun {
            script,
            run_dir,
            args_json,
            resume_dir,
            agent_args,
            concurrency,
        }) => {
            let source = std::fs::read_to_string(script)
                .with_context(|| format!("Reading workflow script {}", script.display()))?;
            let result = workflow_runner::run(workflow_runner::Run {
                script: &source,
                args: args_json
                    .as_deref()
                    .map(serde_json::from_str)
                    .transpose()?
                    .unwrap_or(serde_json::Value::Null),
                run_dir,
                resume_dir: resume_dir.as_deref(),
                cwd: &std::env::current_dir()?,
                agent_args: serde_json::from_str(agent_args)
                    .context("--agent-args must be a JSON array")?,
                concurrency: *concurrency,
            })
            .await;
            // status.json tells /workflows how the run ended.
            let finished = chrono::Utc::now().timestamp_millis();
            return match result {
                Ok(value) => {
                    std::fs::write(
                        run_dir.join("result.json"),
                        serde_json::to_vec_pretty(&value)?,
                    )?;
                    std::fs::write(
                        run_dir.join("status.json"),
                        serde_json::json!({"status":"completed","finished_ms":finished})
                            .to_string(),
                    )?;
                    println!(
                        "Workflow result:\n{}",
                        serde_json::to_string_pretty(&value)?
                    );
                    Ok(())
                }
                Err(error) => {
                    let _ = std::fs::write(run_dir.join("status.json"), serde_json::json!({"status":"failed","error":format!("{error:#}"),"finished_ms":finished}).to_string());
                    Err(error)
                }
            };
        }
        Some(Commands::Ssh {
            config,
            operation,
            yes,
        }) => {
            return tokio::select! { result=migration::ssh(config,operation,*yes)=>result, _=crate::signals::interrupted()=>anyhow::bail!("SSH operation cancelled") }
        }
        Some(Commands::Lsp {
            action,
            language,
            yes,
        }) => {
            let workspace = cli.path.clone().map_or_else(std::env::current_dir, Ok)?;
            return lsp_commands::command(
                &paths,
                &workspace,
                action.as_deref(),
                language.as_deref(),
                *yes,
            )
            .await;
        }
        Some(command @ (Commands::Acp | Commands::AppServer { .. })) => {
            use clap::ValueEnum;
            let mode = cli
                .permission_mode_explicit
                .then(|| cli.permission_mode.to_possible_value())
                .flatten()
                .map(|value| value.get_name().to_owned());
            return match command {
                Commands::Acp => acp::run(paths.clone(), mode).await,
                _ => app_server::run(paths.clone(), mode).await,
            };
        }
        Some(Commands::InitEnv { target, dry_run }) => {
            let workspace = cli.path.clone().map_or_else(std::env::current_dir, Ok)?;
            return env_init::run(&paths, &workspace, target, *dry_run).await;
        }
        Some(Commands::RemoteControl {
            action: args::RemoteControlCommands::Connect { address, token },
        }) => return remote_client::run(address, token.as_deref()).await,
        Some(Commands::RemoteControl {
            action: args::RemoteControlCommands::Listen { host, port },
        }) => {
            let listening = remote_host::Listening::bind(&remote_host::Options {
                host: *host,
                port: *port,
            })
            .await?;
            // This launcher has no Session row, but its child must still inherit
            // the root prepared from the pre-`-C` launch directory.
            let prepared = local_coordination::prepare_startup(cli, &paths, launch_cwd.as_deref()).await;
            local_coordination::export_child_root(&prepared);
            let workspace = std::env::current_dir()?;
            let launch = restart::fresh(cli, &paths.data_dir, &workspace)?;
            let code = remote_host::run(listening, launch, &workspace).await?;
            return forward_exit(code);
        }
        Some(Commands::Remote { request, yes }) => {
            return tokio::select! { result=migration::remote(request,*yes)=>result, _=crate::signals::interrupted()=>anyhow::bail!("Remote operation cancelled") }
        }
        Some(Commands::Agents { action: None }) => {
            let context = services::context(&paths)?;
            let Some(target) = agent_commands::center::run(&context, None)? else {
                return Ok(());
            };
            anyhow::ensure!(!cli.fork_session && !cli.init_only && !cli.print && !cli.no_interactive, "Select a session in an interactive dcl agents terminal to resume it");
            cli.resume = Some(target);
            cli.path = None; // A cross-project selection uses the saved workspace.
            cli.command = Some(Commands::Repl { prompt: None });
        }
        Some(Commands::Agents { action: Some(action) }) => {
            let context = services::context(&paths)?;
            match action {
                args::AgentCommands::ImportLegacy {
                    source,
                    id,
                    preview,
                } => {
                    return services::print(&deepseek_code_core::services::agent_import::import(
                        &context, source, id, *preview,
                    )?)
                }
                args::AgentCommands::List => {
                    return services::print(&deepseek_code_core::services::agents::list(&context)?)
                }
                args::AgentCommands::Import { source } => {
                    let definition = serde_json::from_slice(&std::fs::read(source)?)?;
                    deepseek_code_core::services::agents::install(&context, definition)?;
                    return services::print(&serde_json::json!({"imported":true}));
                }
                args::AgentCommands::Model { agent, model } => {
                    println!(
                        "{}",
                        agent_commands::model_command(&paths, agent.as_deref(), model.as_deref())?
                    );
                    return Ok(());
                }
            }
        }
        Some(Commands::Agent { agent_type, prompt }) => {
            deepseek_code_core::services::agents::resolve(&services::context(&paths)?, agent_type)?;
            skill_prompt = Some(prompt.clone());
        }
        Some(Commands::MagicDocs { action }) => return magic_docs::run(cli, &paths, action).await,
        Some(Commands::Memory { action }) => return memory::run(cli, &paths, action).await,
        Some(Commands::VoiceConfig {
            endpoint,
            model,
            credential,
            language,
        }) => {
            let context = services::context(&paths)?;
            let config = deepseek_code_core::services::voice::VoiceConfig {
                endpoint: endpoint.clone(),
                model: model.clone(),
                credential: credential.clone(),
                language: language.clone(),
            };
            config.validate()?;
            context.save_global_setting(GlobalSetting::MachinePreference("voice"), &config)?;
            return services::print(&config);
        }
        Some(Commands::Voice {
            file,
            push_to_talk,
            continuous,
            send,
        }) => {
            let context = services::context(&paths)?;
            // Sending constructs a Session, so the launch decision is prepared
            // and exported before voice can change the current directory.
            let coordination = if *send {
                let prepared = local_coordination::prepare_startup(cli, &paths, launch_cwd.as_deref()).await;
                local_coordination::export_child_root(&prepared);
                Some(prepared)
            } else {
                None
            };
            return voice::run(
                cli,
                &paths,
                &context,
                file,
                *push_to_talk,
                *continuous,
                *send,
                coordination,
            )
            .await;
        }
        Some(Commands::TeamSync { action }) => {
            return services::team(&services::context(&paths)?, action).await;
        }
        Some(Commands::Services { action }) => {
            return services::services(&services::context(&paths)?, action).await;
        }
        Some(Commands::Doctor {
            action: args::DoctorCommands::Knowledge { strict },
        }) => {
            return doctor_commands::knowledge::run(&std::env::current_dir()?, &paths, *strict);
        }
        Some(Commands::Config { action }) => return config::run(&paths, action),
        Some(Commands::Mcp { action }) => return mcp(&paths, action).await,
        Some(Commands::Mode { action }) => {
            let workspace = cli
                .path
                .clone()
                .or(launch_cwd)
                .unwrap_or_else(|| std::path::PathBuf::from("."));
            return run_mode_subcommand(&paths, &workspace, action.as_ref()).await;
        }
        Some(Commands::Sessions { action }) => {
            if let SessionCommands::ShutdownWorker { id } = action {
                return session_trust::shutdown_worker(&paths, id).await;
            }
            if let SessionCommands::StopTask { id, task_id } = action {
                return session_trust::stop_task(&paths, id, task_id).await;
            }
            if let SessionCommands::Compact { id, instructions } = action {
                return compaction::run(cli, &paths, id, instructions).await;
            }
            if let SessionCommands::List = action {
                let rows = paths.list_published_sessions()?;
                println!("{}", serde_json::to_string_pretty(&rows)?);
                return Ok(());
            }
            let db = paths.open_database()?;
            let value = match action {
                SessionCommands::List
                | SessionCommands::Export { .. }
                | SessionCommands::Live { .. }
                | SessionCommands::ShutdownWorker { .. }
                | SessionCommands::StopTask { .. } => unreachable!(),
                SessionCommands::Trust { id, folders } => serde_json::to_value(
                    deepseek_code_core::services::session_trust::repair(
                        &db,
                        &paths.data_dir,
                        id,
                        folders,
                    )
                    .map_err(|error| session_trust::repair_error(&paths, id, error))?,
                )?,
                SessionCommands::Compact { .. } => unreachable!(),
                SessionCommands::ImportLegacy { source, preview } => {
                    serde_json::to_value(deepseek_code_core::services::session_import::import(
                        &services::context(&paths)?,
                        source,
                        &std::env::current_dir()?,
                        *preview,
                    )?)?
                }
                SessionCommands::Show { id } => {
                    let store = SessionStore::new(db);
                    serde_json::json!({"session":store.resume(id)?,"messages":store.history(id)?})
                }
                SessionCommands::Send { id, message, mode } => {
                    anyhow::ensure!(!message.trim().is_empty(), "Message must not be empty");
                    let queue_mode = match mode {
                        args::SendModeArg::Steer => {
                            deepseek_code_core::services::input_queue::QueueMode::Steer
                        }
                        args::SendModeArg::NextTurn => {
                            deepseek_code_core::services::input_queue::QueueMode::NextTurn
                        }
                    };
                    let request_id = format!("cli-send:{}", uuid::Uuid::new_v4());
                    let content = deepseek_code_core::services::input_queue::content_with_images(
                        &paths.data_dir,
                        id,
                        message,
                    )
                    .map(serde_json::Value::Array)
                    .unwrap_or_else(|| serde_json::Value::String(message.clone()));
                    let admission = db.open_session(id)?.enqueue(
                        &request_id,
                        &content,
                        queue_mode,
                        deepseek_code_core::services::input_queue::QueueOrigin::User,
                    )?;
                    serde_json::json!({
                        "session_id": id,
                        "mode": match mode {
                            args::SendModeArg::Steer => "steer",
                            args::SendModeArg::NextTurn => "next-turn",
                        },
                        "queued": true,
                        "queue_id": admission.id,
                        "revision": admission.revision,
                        "state": admission.state,
                    })
                }
            };
            println!("{}", serde_json::to_string_pretty(&value)?);
            return Ok(());
        }
        Some(Commands::Init { name }) => {
            let cwd = std::env::current_dir()?;
            terminal::init::ensure_directories(&cwd)?;
            let file = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(cwd.join("CLAUDE.md"));
            match file {
                Ok(mut file) => writeln!(
                    file,
                    "# {}\n\nAdd project instructions and verification commands here.",
                    name.as_deref().unwrap_or("Project")
                )?,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
            eprintln!("Initialized {}", cwd.display());
            return Ok(());
        }
        Some(Commands::Skills { action }) => {
            if let SkillsCommands::ImportLegacy { source, preview } = action {
                return services::print(&deepseek_code_core::skills::import::import_legacy(
                    source,
                    &paths.data_dir.join("skills"),
                    *preview,
                )?);
            }
            let manager = SkillsManager::with_path(paths.data_dir.join("skills"));
            let skills = manager.load_skills().await?;
            match action {
                SkillsCommands::ImportLegacy { .. } => unreachable!(),
                SkillsCommands::List => {
                    let states =
                        deepseek_code_core::skills::states::load(&paths.data_dir);
                    let listed = skills
                        .iter()
                        .map(|skill| {
                            let bundled = skill.source
                                == deepseek_code_core::skills::SkillSource::Bundled;
                            let state = deepseek_code_core::skills::states::effective_in(
                                &states,
                                &skill.name,
                                bundled,
                            );
                            let mut value = serde_json::to_value(skill)?;
                            value["state"] = serde_json::Value::String(state.label().into());
                            value["enabled"] = serde_json::Value::Bool(state.enables(skill.enabled));
                            Ok(value)
                        })
                        .collect::<Result<Vec<_>>>()?;
                    println!("{}", serde_json::to_string_pretty(&listed)?);
                    return Ok(());
                }
                SkillsCommands::State { skill, state } => {
                    let workspace = std::env::current_dir()?;
                    println!(
                        "{}",
                        skill_commands::state_command(
                            &paths,
                            &workspace,
                            skill.as_deref(),
                            state.as_deref()
                        )
                        .await?
                    );
                    return Ok(());
                }
                SkillsCommands::Search { query } => {
                    let query = query.to_lowercase();
                    let selected: Vec<_> = skills
                        .iter()
                        .filter(|s| {
                            format!("{} {}", s.name, s.description)
                                .to_lowercase()
                                .contains(&query)
                        })
                        .collect();
                    println!("{}", serde_json::to_string_pretty(&selected)?);
                    return Ok(());
                }
                SkillsCommands::Help { skill } | SkillsCommands::Execute { skill, .. } => {
                    let found = skills
                        .iter()
                        .find(|s| &s.id == skill || &s.name == skill)
                        .context("Skill not found")?;
                    let content = manager.get_skill_content(&found.id, "SKILL.md")?;
                    if let SkillsCommands::Execute { args, .. } = action {
                        ensure!(found.enabled, "Skill is disabled");
                        cli.original_user_input = Some(args.join(" "));
                        skill_prompt = Some(format!(
                            "Use this skill for the following task:\n\n{content}\n\nTask: {}",
                            args.join(" ")
                        ));
                    } else {
                        println!("{content}");
                        return Ok(());
                    }
                }
            }
        }
        _ => {}
    }
    let explicit_repl = matches!(cli.command, Some(Commands::Repl { .. }));
    let sdk_stream = cli.input_format == args::InputFormat::StreamJson;
    ensure!(
        !cli.replay_user_messages || sdk_stream,
        "--replay-user-messages requires --input-format stream-json"
    );
    ensure!(
        !cli.include_partial_messages || cli.output_format == OutputFormat::StreamJson,
        "--include-partial-messages requires --output-format stream-json"
    );
    ensure!(
        cli.permission_prompt_tool.is_none() || sdk_stream,
        "--permission-prompt-tool stdio requires --input-format stream-json"
    );
    ensure!(
        !sdk_stream || cli.output_format == OutputFormat::StreamJson,
        "--input-format stream-json requires --output-format stream-json"
    );
    let single = single_command(cli);
    ensure!(
        !explicit_repl || !single,
        "repl requires interactive stdin; use query or --print for scripts"
    );
    ensure!(
        single || cli.output_format == OutputFormat::Text,
        "JSON output requires --print or query"
    );
    #[cfg(unix)]
    if !single {
        signals::watch_terminal();
    }
    let mut prompt = skill_prompt
        .or_else(|| match &cli.command {
            Some(Commands::Repl { prompt }) | Some(Commands::Query { prompt }) => prompt.clone(),
            _ => cli.prompt.clone(),
        })
        .unwrap_or_default();
    if !sdk_stream && !io::stdin().is_terminal() {
        let piped = read_piped_stdin(io::stdin(), STDIN_FIRST_BYTE_TIMEOUT)?;
        if !piped.trim().is_empty() {
            if !prompt.is_empty() {
                prompt.push_str("\n\n");
            }
            prompt.push_str(&piped);
            if let Some(raw) = &mut cli.original_user_input {
                if !raw.is_empty() {
                    raw.push_str("\n\n");
                }
                raw.push_str(&piped);
            }
        }
    }

    // Only an interactive REPL may open a saved session whose directory is
    // gone. Print, SDK, forked and init-only runs keep the strict resume.
    let interactive_resume = !single && !sdk_stream && !cli.fork_session && !cli.init_only;
    let mut resumed_missing: Option<session::MissingWorkspace> = None;
    let resumed = if let Some(id) = &cli.resume {
        let store = SessionStore::new(paths.open_database()?);
        if interactive_resume {
            let (_, row, workspace) = store
                .db
                .resume_code_for_inspection(id)
                .map_err(|error| session_trust::diagnose(&store.db, &paths, id, error))?;
            if let deepseek_code_core::db::session_store::ResumedWorkspace::Missing {
                path,
                missing_path,
                reason,
            } = workspace
            {
                resumed_missing = Some(session::MissingWorkspace {
                    path,
                    missing_path,
                    reason,
                });
            }
            Some(row)
        } else {
            Some(
                store
                    .resume(id)
                    .map_err(|error| session_trust::diagnose(&store.db, &paths, id, error))?,
            )
        }
    } else if cli.continue_session {
        Some(
            SessionStore::new(paths.open_database()?)
                .latest(&std::env::current_dir()?)?
                .context("No resumable Code session in this directory")?,
        )
    } else {
        None
    };
    if let Some(resumed) = &resumed {
        if let Some(missing) = &resumed_missing {
            // Keep the launch directory. A `-C` that points elsewhere must not
            // silently attach a read-only session to another project. A
            // multi-folder project can leave its primary folder in place, so
            // compare against it; an absent folder already differs from cwd.
            if cli.path.is_some() {
                launch_directory_matches(&missing.path, &std::env::current_dir()?)?;
            }
        } else {
            let db = paths.open_database()?;
            let workspace = db.open_session(&resumed.id)?.workspace()?;
            if cli.path.is_some() {
                ensure!(
                    std::fs::canonicalize(&workspace)?
                        == std::fs::canonicalize(std::env::current_dir()?)?,
                    "--path differs from the resumed session's project"
                );
            }
            std::env::set_current_dir(workspace)?;
        }
    }
    if cli.init_only {
        ensure!(
            !sdk_stream && cli.worktree.is_none() && !cli.fork_session,
            "--init-only does not support stream-json, worktree or fork-session"
        );
        let context = services::context(&paths)?;
        let workspace = std::env::current_dir()?;
        let store = SessionStore::new(context.db.clone());
        let id = if let Some(resumed) = &resumed {
            resumed.id.clone()
        } else {
            store.create_with_id(
                &workspace,
                "",
                "",
                &cli.session_id
                    .clone()
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            )?
        };
        let work = async {
            let saved_mode = deepseek_code_core::services::session_permission_mode::load(&context.db, &id)?;
            if !matches!(cli.permission_mode, args::PermissionModeArg::Plan)
                && (cli.permission_mode_explicit || saved_mode != Some(deepseek_code_core::permissions::PermissionMode::PlanMode))
            {
                deepseek_code_core::services::memory_files::initialize_startup_indexes(&context, &context.db.open_session(&id)?)?;
            }
            deepseek_code_core::services::lifecycle_events::check_configuration(
                &context, &workspace, &id,
            )
            .await?;
            for warning in deepseek_code_core::services::lifecycle_events::setup(
                &context, &workspace, &id, "init", true,
            )
            .await?
            {
                eprintln!("Setup hook: {warning}");
            }
            let mut hooks =
                deepseek_code_core::services::tool_hooks::HookRunner::load_with_plugins(
                    &context, &workspace,
                )?;
            hooks.force_synchronous();
            let result = hooks
                .run(
                    deepseek_code_core::services::tool_hooks::HookEvent::SessionStart,
                    &id,
                    serde_json::json!({"source":"startup"}),
                )
                .await?;
            for warning in result.warnings {
                eprintln!("SessionStart hook: {warning}");
            }
            if resumed.is_some() {
                repl::show_memory_warning(&context, &id)?;
            }
            Ok::<(), anyhow::Error>(())
        };
        return tokio::select! { result = hook_progress::during(&id, true, work) => result, _ = crate::signals::interrupted() => anyhow::bail!("Setup hooks interrupted") };
    }
    let _exit_cleanup = terminal::screen_mode::ExitCleanup(
        !single
            && !sdk_stream
            && io::stdin().is_terminal()
            && io::stderr().is_terminal()
            && !terminal::screen_reader(),
    );
    let mut input = if single {
        None
    } else {
        Some(session::terminal_input())
    };
    // Observe the selector and its version together, before resolving any configuration.
    let observed = if let Some(saved) = resumed.as_ref() {
        Some(paths.open_database()?.observed_binding(&saved.id)?)
    } else {
        None
    };
    cli.observed_generation = observed.as_ref().map(|row| row.generation);
    if let Some(carried) = cli.binding_generation {
        if Some(carried) != cli.observed_generation { eprintln!("Provider binding changed before relaunch; using the current binding."); }
        std::env::remove_var("API_BASE_URL");
    }
    let normal_frontend = match &resumed {
        Some(saved) => deepseek_code_core::services::background_sessions::worker_directory(&paths.data_dir, &saved.id)?.is_none(),
        None => true,
    };
    if cli.binding_generation.is_some() || (normal_frontend && cli.observes_binding(resumed.is_some())) {
        cli.discard_binding_options();
    }
    let selection = config::select(
        cli,
        &paths,
        observed
            .as_ref()
            .map(|s| s.model.as_str())
            .filter(|s| !s.is_empty()),
        observed
            .as_ref()
            .map(|s| s.provider.as_str())
            .filter(|s| !s.is_empty()),
    );
    let selection = if selection.is_err() && !cli.changes_binding() {
        if let (Some(saved), Some(row)) = (&resumed, &observed) {
            match worker_binding::resident(&paths, &saved.id, row).await? {
                Some(state) => Ok(config::Selection {
                    providers: state.providers,
                    provider_id: state.provider_id,
                    model: state.model,
                }),
                None => selection,
            }
        } else {
            selection
        }
    } else {
        selection
    };

    // Only a successful startup selection consumed the original provider flags.
    let startup_selected = selection.is_ok();
    let selection = match selection {
        Ok(selection) => selection,
        Err(_) if resumed_missing.is_some() => {
            // A read-only viewer must still open when the saved provider or
            // model was removed from config.json. The display binding is
            // observation-only and can never send a request.
            let providers = paths.providers().unwrap_or_default();
            let provider_id = observed
                .as_ref()
                .map(|row| row.provider.clone())
                .filter(|value| !value.is_empty())
                .or_else(|| providers.iter().find(|p| p.enabled).map(|p| p.id.clone()))
                .unwrap_or_default();
            let model = observed
                .as_ref()
                .map(|row| row.model.clone())
                .filter(|value| !value.is_empty())
                .or_else(|| {
                    providers
                        .iter()
                        .find(|p| p.enabled && p.id == provider_id)
                        .and_then(|p| p.models.iter().find(|m| m.enabled))
                        .map(|m| m.id.clone())
                })
                .unwrap_or_default();
            config::Selection {
                providers,
                provider_id,
                model,
            }
        }
        Err(error) if !single => {
            // A first start has nothing configured: the onboarding explains
            // itself. Otherwise show what is wrong with the saved setup.
            if !paths.providers()?.is_empty() {
                eprintln!("Provider setup required: {error:#}");
            }
            interactive_config::setup(&paths, input.as_mut().unwrap()).await?
        }
        Err(error) if single && !sdk_stream && prompt.trim().is_empty() => {
            return Err(error.context("No prompt was supplied; configure a provider before SessionStart can supply initialUserMessage"));
        }
        Err(error) => return Err(error),
    };
    startup_options::validate(cli, &std::env::current_dir()?)?;
    if !single && !sdk_stream && resumed_missing.is_none() {
        // As in the reference CLI, before project settings and hooks load.
        let folder = std::env::current_dir()?;
        startup_prompts::confirm(
            &paths.data_dir,
            &folder,
            matches!(cli.permission_mode, args::PermissionModeArg::Bypass),
            cli.full_access,
        )?;
    }
    deepseek_code_core::permissions::set_full_access(
        cli.full_access && matches!(cli.permission_mode, args::PermissionModeArg::Bypass),
    );
    if let Some(mode) = cli.sandbox.as_deref() {
        deepseek_code_core::tools::sandbox::set_mode_override(
            deepseek_code_core::tools::sandbox::Mode::parse(mode),
        );
    }
    // One prepared decision covers export, activation and later incarnations.
    // It resolves against the launch directory captured before `-C`, and every
    // known host child inherits that absolute native root.
    let prepared = local_coordination::prepare_startup(cli, &paths, launch_cwd.as_deref()).await;
    local_coordination::export_child_root(&prepared);
    let mut session = if !single && !sdk_stream {
        session::Session::open_interactive(
            cli,
            &paths,
            selection,
            resumed.as_ref().map(|s| s.id.as_str()),
        )
        .await?
    } else {
        session::Session::open(
            cli,
            &paths,
            selection,
            resumed.as_ref().map(|s| s.id.as_str()),
        )
        .await?
    };
    // A one-shot JSON document is final only once managed background work can
    // no longer wake another turn; hold it until then.
    if single && !sdk_stream && cli.output_format == OutputFormat::Json {
        session.defer_json_result(true);
    }
    if normal_frontend && resumed.is_some() && session.startup_provider.is_none() {
        // After observation or a rejected selection, raw startup options have no authority.
        cli.discard_binding_options();
    }
    if !startup_selected { session.startup_provider=None; }
    if !session.is_missing_workspace() {
        resource_sampling::session(&session.id);
    }
    let mut screen_mode = terminal::screen_mode::ScreenMode::default();
    // Set by /restart; the replacement starts after this session is closed.
    let mut restart_launch = None;
    let mut observing_exit = false;
    let resume_queue = single && !sdk_stream && normal_frontend && cli.resume.is_some()
        && !cli.fork_session && cli.command.is_none() && prompt.trim().is_empty();
    let result = async {
        session.admit_launch_prompt(&mut prompt, single)?;
        if resume_queue {
            if let Some(owner) = worker_frontend::occupancy(&session)? {
                observing_exit = true;
                anyhow::bail!("{} The queued input was not submitted.", worker_frontend::occupancy_message(&session, &owner));
            }
        }
        // Applied inside the cleanup scope so a startup failure reaches teardown
        // and publishes no incarnation. A missing directory is read-only: no
        // settings, hooks or workspace options may touch it.
        if !session.is_missing_workspace() {
            startup_options::apply(cli, &mut session).await?;
            if session.permission_mode() != "plan" && !session.binding_state().observation_only {
                deepseek_code_core::services::memory_files::initialize_startup_indexes(
                    &session.hook_service_context(), &session.selected_session()?,
                )?;
            }
            if !sdk_stream { session.start_hooks(if resumed.is_some() { "resume" } else { "startup" }).await?; }
            if cli.init || cli.init_only || cli.maintenance {
                anyhow::ensure!(!sdk_stream, "Setup flags with stream-json input are not supported");
                let trigger = if cli.maintenance { "maintenance" } else { "init" };
                let context = session.hook_service_context();
                let outcome = tokio::select! {
                    result = hook_progress::during(&session.id, true, deepseek_code_core::services::lifecycle_events::setup(&context, &session.workspace, &session.id, trigger, false)) => result,
                    _ = crate::signals::interrupted() => anyhow::bail!("Setup hooks interrupted"),
                }?;
                for warning in outcome { eprintln!("Setup hook: {warning}"); }
            }
        } else if !sdk_stream {
            // A non-SDK interactive host still owns the session lifecycle while
            // it inspects a missing directory, so a later writable resume runs
            // SessionStart. No hook runs against the missing folder itself.
            session.remember_lifecycle_host();
        }
        // Startup succeeded and the final workspace is known: publish now, so a
        // failed startup never leaves a registry row or owner lease behind.
        // A one-shot run with nothing to do is rejected before it can publish.
        let queued = if !sdk_stream && single && session.initial_hook_message.is_none() && prompt.trim().is_empty() {
            anyhow::ensure!(resume_queue, "A prompt or piped stdin is required");
            // Peek only: dispatch_input claims this exact revision under the execution lease.
            Some(session.store.db.next_desktop_input(&session.id)?
                .context("No queued input is ready for this session. Supply a prompt or piped stdin.")?)
        } else {
            None
        };
        session.activate_coordination(prepared).await;
        if !single {
            terminal::presentation::Presentation::load(&paths)?.apply();
            let display = display_commands::load(&session)?;
            let _ = screen_mode.set(&display.tui)?;
            terminal::style::configure(&display.theme, &display.color);
            if std::env::var_os(remote_host::HANDOFF_ENV).is_none() {
                let banner = terminal::banner(&session.binding_state().model, &session.workspace);
                let enabled_mcps = startup_enabled_mcp_ids(&paths, &session).await;
                let loaded_skills = startup_loaded_skill_names(&paths, &session);
                let loaded_summary = terminal::startup_loaded_summary(
                    &enabled_mcps,
                    &loaded_skills,
                    terminal::size().0 as usize,
                );
                let search_reminder = terminal::startup_reminder(
                    &deepseek_code_core::config::ConfigManager::new(paths.data_dir.clone())
                        .get_config()
                        .deepseek_search,
                    deepseek_code_core::tools::sandbox::startup_warning(
                        &paths.data_dir,
                        &session.workspace,
                    ),
                );
                let welcome = match search_reminder {
                    Some(reminder) => format!("{banner}\n{loaded_summary}\n{reminder}"),
                    None => format!("{banner}\n{loaded_summary}"),
                };
                eprintln!("{welcome}");
                if resumed.is_none() {
                    let mut history = terminal::scrollback::Scrollback::take();
                    history.set_welcome(format!("{welcome}\n"));
                    history.save();
                }
            }
            // --resume and --continue show the conversation so far, as in the reference CLI.
            if resumed.is_some() && std::env::var_os(remote_host::HANDOFF_ENV).is_none() {
                let display = if cli.restart_continue && !session.is_missing_workspace() {
                    repl::HistoryDisplay::RestartContinue
                } else {
                    repl::HistoryDisplay::Resume
                };
                repl::show_resumed(&session, display)?;
            }
        } else if resumed.is_some() {
            repl::show_memory_warning(&session.hook_service_context(), &session.id)?;
        }
        if session.is_missing_workspace() && !prompt.trim().is_empty() {
            command_eprintln!("{}", session.missing_workspace_notice("the prompt"));
            prompt.clear();
        }
        if !single && cli.restart_continue {
            if session.is_missing_workspace() {
                command_eprintln!("{}", session.missing_workspace_notice("/continue"));
            } else {
                command_eprintln!("\n● Restart complete; continuing this session.");
                if let Err(error) = Box::pin(background_commands::handle(cli, "/continue", "", TurnOrigin::Continuation, &paths, &mut session, &mut input)).await {
                    report_error(error)?;
                }
            }
        }
        let mut ran_turn = false;
        if let Some(item) = queued {
            Box::pin(session.dispatch_input(cli, item, &mut input)).await?;
            ran_turn = true;
        }
        if !sdk_stream {
            let initial = session.initial_hook_message.take();
            if single {
                if let Some(message) = initial {
                    Box::pin(session.turn_initial_hook(cli, &message, &mut input, prompt.trim().is_empty() || cli.output_format == OutputFormat::StreamJson)).await?;
                    ran_turn = true;
                }
            }
        }
        if !sdk_stream && !prompt.trim().is_empty() {
            if !single {
                if io::stderr().is_terminal() && !terminal::screen_reader() {
                    let mut history = terminal::scrollback::Scrollback::take();
                    terminal::prompt_display::write_recorded(
                        &mut crate::terminal_output::stderr(), &mut history, &prompt,
                        crate::terminal::size().0.saturating_sub(1) as usize, false,
                    )?;
                    history.save();
                } else {
                    terminal::prompt_display::write_submitted(
                    &mut crate::terminal_output::stderr(), &format!("{} ", terminal::prompt_glyph()), &prompt,
                    crate::terminal::size().0.saturating_sub(1) as usize,
                    io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none() && !terminal::screen_reader(), false,
                )?;
                }
            }
            let command = if single { headless_commands::parse(&session, &prompt)? } else { None };
            if let Some(command) = command {
                headless_commands::run(cli, &session, command).await?;
            } else {
                alias_submission::terminal(cli, &mut session, &prompt, &mut input, TurnOrigin::command_line(cli, &prompt)).await?;
                ran_turn = true;
            }
        }
        if sdk_stream {
            Box::pin(sdk::run(cli,&mut session,(!prompt.trim().is_empty()).then_some(prompt.as_str()),if resumed.is_some() { "resume" } else { "startup" })).await?;
        }
        if single {
            // A one-shot run keeps its process alive while owned managed work
            // is still running: its completion notification starts the next
            // turn. SDK runs have their own frame pump and handle this inside.
            if !sdk_stream && ran_turn {
                if resume_queue { session.allow_automatic_wake(); }
                Box::pin(background_commands::wait_for_managed_background(cli, &mut session)).await?;
            }
            return Ok(());
        }
        let startup_t0 = std::time::Instant::now();
        let profile_startup = std::env::var("DCL_PROFILE_STARTUP").as_deref() == Ok("1");
        let mut skills =
            skill_commands::load_for_workspace_with_context(&session.hook_service_context(), &session.workspace)
                .await?;
        let mut skills_fresh = true;
        if profile_startup {
            eprintln!("[startup] skills_loaded={}ms", startup_t0.elapsed().as_millis());
        }
        input.as_mut().unwrap().set_commands(skill_commands::catalog(&skills));
        input.as_ref().unwrap().set_history(repl::prompt_history(&session)?);
        let mut composer = terminal::prompt::Composer::default();
        let mut background_refresh = tokio::time::interval(std::time::Duration::from_secs(1));
        // /loop prompts: interval, prompt and when each runs next.
        let mut loops: Vec<(std::time::Duration, String, std::time::Instant)> = Vec::new();
        background_refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut remote = remote_commands::Remote::default();
        if !session.is_missing_workspace() {
            remote.attach_host().await;
            // As in the reference CLI, remoteControlAtStartup connects every session.
            if remote_commands::at_startup(&paths.data_dir) {
                if let Err(error) = remote.command("", &paths, &session, &mut input).await { command_eprintln!("Remote Control: {error:#}"); }
            }
        }
        let mut last_config_error = String::new();
        let mut idle_compaction = idle_compaction::IdleCompaction::default();
        let mut reported_binding_failures = std::collections::HashMap::new();
        // Read-only view of a turn a direct print/json owner still executes.
        let mut execution_observer = observe::Observer::default();
        // A resume already rendered the conversation; the observer continues
        // from those cursors instead of replaying the running turn.
        if let Some(view) = repl::take_resumed_view(&session.id) {
            execution_observer.seed_from_resumed(view);
        }
        // Cross-session state is reset when /resume, /branch or /clear changes
        // session.id; observation state follows the same boundary.
        let mut active_session = session.id.clone();
        let mut observe_announced = false;
        let mut observe_state = observe::State::Idle;
        let mut last_super_tasks = Vec::new();
        let mut last_observation_status = None;
        let mut observing_title: Option<terminal::title::RunningTitle> = None;
        let mut last_occupancy_error = String::new();
        terminal::tips::start_session(&paths.data_dir);
        // Lets other sessions see this one is open while it is idle.
        let mut presence: Option<(String, deepseek_code_core::services::session_messages::PresenceLease)> = None;
        terminal::STARTED.get_or_init(std::time::Instant::now);
        terminal::title::start();
        if let Some(speed) = std::fs::read_to_string(paths.layout().config_file("scroll-speed")).ok().and_then(|text| text.trim().parse::<usize>().ok()).filter(|speed| (1..=20).contains(speed)) {
            terminal::SCROLL_SPEED.store(speed, std::sync::atomic::Ordering::Relaxed);
        }
        'repl: loop {
            if crate::signals::terminating() {
                observing_exit |=
                    leaving_observing_session(&session, observe_announced, observe_state);
                break 'repl;
            }
            if active_session != session.id {
                active_session = session.id.clone();
                // Remote state, loops and drafts belong to the session that was
                // active when they were created. Never carry them across a
                // /resume, /branch or /clear.
                let was_connected = remote.reset_for_session_change().await;
                session.set_remote_relay(None);
                if was_connected {
                    command_eprintln!("Remote Control disconnected because the session changed; reconnect with /remote-control.");
                }
                if !loops.is_empty() {
                    loops.clear();
                    command_eprintln!("/loop prompts from the previous session were cleared.");
                }
                let had_draft = composer.is_pending();
                composer.cancel();
                let had_queued = input.as_mut().is_some_and(|input| input.discard_queued());
                let restored = terminal::NEXT_DRAFT
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .take()
                    .is_some();
                let stashed = {
                    let mut stash = terminal::stash();
                    let had = stash.0.take().is_some();
                    stash.1 = false;
                    had
                };
                if had_draft || had_queued || restored || stashed {
                    command_eprintln!("Draft or queued prompts from the previous session were discarded.");
                }
                execution_observer = observe::Observer::default();
                if let Some(view) = repl::take_resumed_view(&session.id) {
                    execution_observer.seed_from_resumed(view);
                }
                if let Some(reader) = input.as_ref() {
                    reader.reset_observation();
                    reader.set_history(repl::prompt_history(&session)?);
                }
                last_observation_status = None;
                observing_title = None;
                observe_announced = false;
                observe_state = observe::State::Idle;
            }
            if let Some(auto_prompt) = session.take_pending_initial_prompt() {
                if let Err(error) = prompt_turn(
                    cli,
                    &mut session,
                    &auto_prompt,
                    &mut input,
                    TurnOrigin::User(&auto_prompt),
                )
                .await
                {
                    report_error(error)?;
                }
                continue 'repl;
            }
            let read_only_missing = session.is_missing_workspace();
            let occupancy = if read_only_missing {
                None
            } else {
                match worker_frontend::occupancy(&session) {
                    Ok(occupancy) => {
                        last_occupancy_error.clear();
                        occupancy
                    }
                    Err(error) => {
                        let text = format!("{error:#}");
                        if text != last_occupancy_error {
                            command_eprintln!("Session occupancy: {text}");
                            last_occupancy_error = text;
                        }
                        None
                    }
                }
            };
            let automatic_work = !read_only_missing && deepseek_code_core::foreground::check().is_ok();
            let occupied = occupancy.is_some();
            let observing =
                occupied || (observe_announced && observe_state == observe::State::Running);
            if observing || read_only_missing {
                // Keep automatic notifications and remote prompts from opening
                // a turn while another process owns the session, or while the
                // saved directory is read-only.
                session.hold_automatic_wake();
            } else if let Ok(Some(request)) =
                deepseek_code_core::services::restart_requests::take(&session.store.db, &session.id)
            {
                if deepseek_code_core::foreground::check().is_err() { continue; }
                restart_launch = Some((restart::resume(cli, &session)?, request));
                break 'repl;
            }
            if observing && !observe_announced {
                observe_announced = true;
                if occupancy.is_some() {
                    if let Err(error) = execution_observer.preannounce(&session) {
                        command_eprintln!("Observation: {error:#}");
                    }
                }
            }
            if !observing && observe_announced {
                observe_announced = false;
                observing_title = None;
                command_eprintln!("✻ The other turn finished; input is enabled. Nothing queued while observing was submitted.");
            }
            if observing && observing_title.is_none() {
                observing_title = Some(terminal::title::RunningTitle::new());
            } else if !observing && observing_title.is_some() {
                observing_title = None;
            }
            let running_since = observing.then(|| observe::running_since(&session)).flatten();
            let status = worker_frontend::observation_status_with_since(
                occupancy.as_ref(),
                observing,
                execution_observer.activity(),
                running_since.as_deref(),
            );
            if status != last_observation_status {
                if let Some(reader) = input.as_ref() {
                    reader.set_observation_status(status.clone());
                }
                last_observation_status = status;
            }
            // A committed transition may have resolved a root this launch deferred,
            // so children of this iteration inherit the current native value.
            if !read_only_missing {
                local_coordination::export_session_child_root(session.coordination_child_root());
                resource_sampling::session(&session.id);
            }
            // Router sessions advance their tasks between turns. Normal Agent
            // sessions pay only one setting read. A read-only history view never
            // advances tasks or starts hooks.
            if automatic_work {
                if let Err(error) = super_agent_tick::tick(&session, &mut last_super_tasks).await {
                    command_eprintln!("Super Agent: {error:#}");
                }
            }
            terminal::title::apply(&session.id);
            let idle_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
            let mut idle_notified = false;
            if !read_only_missing {
                for notice in background_commands::collect_completed(&session)? { command_eprintln!("{notice}"); }
                // A background command that finished meanwhile starts a turn, as in
                // the reference CLI.
                if automatic_work && last_occupancy_error.is_empty() && !composer.is_pending() && !observing {
                    match background_commands::wake_for_notifications(cli, &mut session, &mut input).await {
                        Ok(true) => continue 'repl,
                        Ok(false) => {},
                        Err(error) => report_error(error)?,
                    }
                }
                if last_occupancy_error.is_empty() && !session.waiting_for_continue() && !observing {
                    if let Some((prompt, origin)) = remote.take_deferred() {
                        if worker_frontend::Shutdown::dispatch(origin).is_err() { continue; }
                        if let Err(error) = session.turn(cli, &prompt, &mut input, TurnOrigin::User(&prompt)).await { report_error(error)?; }
                    }
                }
                if let Err(error) = remote.sync(&session) { command_eprintln!("Remote Control: {error:#}"); }
                if presence.as_ref().is_none_or(|(id, _)| *id != session.id) {
                    drop(presence.take());
                    presence = session.store.db.acquire_presence(&session.id)
                        .ok()
                        .map(|lease| (session.id.clone(), lease));
                }
            } else {
                // No active presence or notification registration for a session
                // that cannot be executed.
                drop(presence.take());
            }
            let suggestions_enabled = !read_only_missing && prompt_suggestion::enabled(&paths.data_dir);
            let reader = input.as_ref().expect("interactive reader");
            let ghost = suggestions_enabled.then(|| prompt_suggestion::Ghost::load(&session)).flatten();
            let mut shown_suggestion = ghost.as_ref().map(|ghost| ghost.saved.clone());
            reader.set_suggestion(ghost);
            let (loaded_skills, context_note, bar) = tokio::join!(
                async {
                    if skills_fresh {
                        Ok(None)
                    } else {
                        skill_commands::load_for_workspace_with_context(
                            &session.hook_service_context(),
                            &session.workspace,
                        )
                        .await
                        .map(Some)
                    }
                },
                async {
                    if read_only_missing {
                        None
                    } else {
                        session_commands::context_status(&session).await
                    }
                },
                session_commands::status_bar(&session),
            );
            if let Some(reloaded) = loaded_skills? {
                skills = reloaded;
            }
            if skills_fresh && profile_startup {
                eprintln!("[startup] first_prompt_ready={}ms", startup_t0.elapsed().as_millis());
            }
            skills_fresh = false;
            if let Err(error) = input.as_mut().unwrap().set_keybindings(&paths.layout().config_file("keybindings.json")) {
                command_eprintln!("Keybindings: {error:#}");
            }
            let display = display_commands::load(&session)?;
            if screen_mode.set(&display.tui)? {
                for row in session.store.history(&session.id)? {
                    let content: String = row["content"].as_str().unwrap_or("").chars().filter(|c| !c.is_control() || matches!(c, '\n' | '\t')).collect();
                    command_eprintln!("\n{}\n{content}", row["role"].as_str().unwrap_or("message"));
                }
            }
            terminal::style::configure(&display.theme, &display.color);
            let mut catalog = skill_commands::catalog(&skills);
            if let Some((_, description)) = catalog.iter_mut().find(|(name, _)| name == "/model") {
                *description = format!("Set the AI model (currently {} · {})", session.binding_state().model, session.binding_state().provider_id);
            }
            input.as_mut().unwrap().set_commands(catalog);
            input
                .as_ref()
                .unwrap()
                .set_provider_ids(interactive_config::provider_ids(&paths));
            input.as_ref().unwrap().set_workspace(&session.workspace);
            input.as_ref().unwrap().set_context_note(context_note);
            let counts = session.background_counts();
            let (shells, monitors) = counts.current();
            input.as_ref().unwrap().set_background(shells, monitors);
            input.as_ref().unwrap().set_background_counter(Box::new(move || counts.current()));
            input
                .as_ref()
                .unwrap()
                .set_effort(Some(bar.render_single_line(session.permission_mode())));
            input.as_ref().unwrap().set_status_bar(bar);
            let agent_context = session.hook_service_context();
            let panel_context = agent_context.clone();
            let parent = session.selected_session()?;
            input.as_ref().unwrap().set_agent_rows(Box::new(move || background_commands::panel_agents(&panel_context, &parent, &[])));
            input.as_ref().unwrap().set_subagents(agent_context.clone(), session.id.clone());
            input.as_ref().unwrap().set_agent_details(Box::new(move |id| background_commands::agent_execution(&agent_context, id)));
            let (todo_paths, todo_session) = (paths.clone(), session.id.clone());
            input.as_ref().unwrap().set_todos(Box::new(move || background_commands::todo_items(&todo_paths, &todo_session)));
            input.as_ref().unwrap().set_vim(terminal::vim::enabled(&paths.data_dir));
            if display.diff_panel && !display.focus && !read_only_missing {
                match deepseek_code_core::services::worktree_diff::snapshot(&session.workspace, display.diff_staged).await {
                    Ok(diff) => input.as_mut().unwrap().set_panel(vec![(if display.diff_staged { "Staged diff" } else { "Uncommitted changes (untracked files listed by name)" }.into(), diff)], true),
                    Err(error) => { command_eprintln!("Diff: {error:#}"); input.as_mut().unwrap().set_details(vec![]); },
                }
            } else {
                input.as_mut().unwrap().set_details(vec![]);
            }
            let transcript = if display.focus || display.diff_panel { None } else {
                Some(repl::TranscriptSource::new(&session, &session.id)?)
            };
            input.as_ref().unwrap().set_transcript(transcript)?;
            match display_commands::statusline(&session, &display).await {
                Ok(Some(line)) => command_eprintln!("{line}"),
                Ok(None) => {},
                Err(error) => command_eprintln!("Status line: {error:#}"),
            }
            input.as_ref().expect("interactive reader").set_permission_mode(session.permission_mode());
            let idle_prompt = format!("\n{} ", terminal::prompt_glyph());
            let prompt = if read_only_missing {
                "\n\u{2026} "
            } else if composer.is_pending() {
                "... "
            } else {
                idle_prompt.as_str()
            };
            let (line, scheduled, action) = 'read: loop { tokio::select! {
                line = input.as_mut().expect("interactive reader").frontend_prompt(prompt) => break 'read match line {
                    Ok(Some((terminal::input::PromptEvent::Line(line), origin))) => (line, false, origin),
                    Ok(Some((terminal::input::PromptEvent::Scheduled(line), action))) => (line, true, action),
                    Ok(Some((terminal::input::PromptEvent::StepEffort(up), _))) => {
                        if read_only_missing {
                            input.as_ref().unwrap().notice(session.missing_workspace_notice("changing reasoning effort"));
                            continue 'read;
                        }
                        if let Err(error) = session_commands::step_effort(&session, up).await {
                            input.as_ref().unwrap().notice(format!("Reasoning effort: {error:#}"));
                        }
                        let bar = session_commands::status_bar(&session).await;
            input
                .as_ref()
                .unwrap()
                .set_effort(Some(bar.render_single_line(session.permission_mode())));
            input.as_ref().unwrap().set_status_bar(bar);
                        continue 'read;
                    },
                    Ok(Some((terminal::input::PromptEvent::CyclePermission, _))) => {
                        if read_only_missing {
                            input.as_ref().unwrap().notice(session.missing_workspace_notice("changing permission modes"));
                            continue 'read;
                        }
                        if let Err(error) = session.cycle_permission_mode().await { command_eprintln!("Permission mode: {error:#}"); }
                        continue 'repl;
                    },
                    Err(_) if signals::terminating() => {
                        observing_exit |= leaving_observing_session(&session, observe_announced, observe_state);
                        break 'repl
                    },
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                        if composer.is_pending() {
                            composer.cancel();
                            command_eprintln!("Prompt discarded.");
                            continue 'repl;
                        }
                        observing_exit |= leaving_observing_session(&session, observe_announced, observe_state);
                        break 'repl;
                    },
                    Err(error) => return Err(error.into()),
                    Ok(None) => {
                        #[cfg(unix)]
                        signals::check_terminal_hangup();
                        if composer.is_pending() { command_eprintln!("Unfinished prompt discarded."); }
                        observing_exit |= leaving_observing_session(&session, observe_announced, observe_state);
                        break 'repl;
                    }
                },
                _ = background_refresh.tick() => {
                    if read_only_missing {
                        // No binding refresh, hook wake, cron, loop, wakeup,
                        // agent question, desktop input or workspace sync may
                        // run against a directory that no longer exists.
                        continue 'read;
                    }
                    let failure = session.store.db.binding_notice(&session.id,&session.binding_requester)?;
                    if let Some((generation, requested, restored, needs_ack)) = failure {
                        let seen = reported_binding_failures.entry(session.id.clone()).or_insert(0);
                        if generation > *seen {
                            let reader = input.as_ref().expect("interactive reader");
                            reader.notice(format!("Provider switch to {requested} did not apply: activation failed. Restored {restored}."));
                            match session.refresh_binding().await {
                                Ok(()) => reader.set_effort(Some(session_commands::model_label(&session).await)),
                                Err(error) => reader.notice(format!("Could not refresh the restored binding: {error:#}")),
                            }
                            *seen = generation;
                        }
                        if needs_ack {
                            session.store.db.acknowledge_binding(&session.id,&session.binding_requester,generation)?;
                        }
                    }
                    if suggestions_enabled {
                        let ghost = prompt_suggestion::Ghost::load(&session);
                        if ghost.as_ref().map(|ghost| &ghost.saved) != shown_suggestion.as_ref() {
                            shown_suggestion = ghost.as_ref().map(|ghost| ghost.saved.clone());
                            input.as_ref().expect("interactive reader").set_suggestion(ghost);
                        }
                    }
                    // Another process can take over while this prompt waits:
                    // stop every automatic source here, then enter the same
                    // read-only view the top of the REPL would show.
                    let occupancy = match worker_frontend::occupancy(&session) {
                        Ok(occupancy) => {
                            last_occupancy_error.clear();
                            occupancy
                        }
                        Err(error) => {
                            let text = format!("{error:#}");
                            if text != last_occupancy_error {
                                input.as_ref().expect("interactive reader").notice(format!("Session occupancy: {text}"));
                                last_occupancy_error = text;
                            }
                            None
                        }
                    };
                    let observing = occupancy.is_some()
                        || (observe_announced && observe_state == observe::State::Running);
                    if observing {
                        // No hook wake, cron, loop, wakeup, agent question or
                        // desktop input may start a turn while another owner
                        // holds the session.
                        idle_compaction.cancel_or_drain(&session, &paths, input.as_ref());
                        session.hold_automatic_wake();
                    }
                    if observing && !observe_announced {
                        observe_announced = true;
                        if occupancy.is_some() {
                            if let Err(error) = execution_observer.preannounce(&session) {
                                let reader = input.as_ref().expect("interactive reader");
                                reader.notice(format!("Observation: {error:#}"));
                            }
                        }
                        if observing_title.is_none() {
                            observing_title = Some(terminal::title::RunningTitle::new());
                        }
                        if input
                            .as_mut()
                            .expect("interactive reader")
                            .yield_prompt()
                            .await?
                        {
                            continue 'repl;
                        }
                    }
                    // While a resumed session is owned elsewhere, show the public
                    // text/tool progress that owner publishes. The observer never
                    // takes the lease, submits input or runs a tool.
                    if session.waiting_for_continue() {
                        match execution_observer.poll(&session) {
                            // Observing never opens the automatic-wake path: a
                            // queued notification waits for explicit input.
                            Ok(result) => {
                                observe_state = result.state;
                                let refresh_transcript = result.state == observe::State::Finished
                                    || result
                                        .updates
                                        .iter()
                                        .any(|update| matches!(update, observe::Update::Tool(_)));
                                if let Some(reader) = input.as_ref() {
                                    reader.observe(result.updates);
                                }
                                if refresh_transcript {
                                    if let (Some(reader), Ok(lines)) =
                                        (input.as_ref(), repl::transcript(&session))
                                    {
                                        reader.set_observation_transcript(lines);
                                    }
                                }
                                if observe_announced && result.state != observe::State::Running {
                                    let occupied = worker_frontend::occupancy(&session)
                                        .ok()
                                        .flatten()
                                        .is_some();
                                    if result.state == observe::State::Finished || !occupied {
                                        observe_announced = false;
                                        observe_state = observe::State::Idle;
                                        observing_title = None;
                                        if let Some(reader) = input.as_ref() {
                                            reader.observe(vec![observe::Update::Notice(
                                                "✻ The other turn finished; input is enabled. Nothing queued while observing was submitted.".into(),
                                            )]);
                                            if last_observation_status.take().is_some() {
                                                reader.set_observation_status(None);
                                            }
                                        }
                                        // The current prompt still shows the
                                        // read-only marker; redraw it as idle.
                                        if input
                                            .as_mut()
                                            .expect("interactive reader")
                                            .yield_prompt()
                                            .await?
                                        {
                                            continue 'repl;
                                        }
                                    }
                                }
                                let observing_now = occupancy.is_some()
                                    || (observe_announced
                                        && observe_state == observe::State::Running);
                                if observing_now && observing_title.is_none() {
                                    observing_title = Some(terminal::title::RunningTitle::new());
                                } else if !observing_now && observing_title.is_some() {
                                    observing_title = None;
                                }
                                let running_since =
                                    observing_now.then(|| observe::running_since(&session)).flatten();
                                let status = worker_frontend::observation_status_with_since(
                                    occupancy.as_ref(),
                                    observing_now,
                                    result.activity.as_deref(),
                                    running_since.as_deref(),
                                )
                                .or_else(|| {
                                    idle_compaction
                                        .is_running()
                                        .then(|| idle_compaction::STATUS_LABEL.into())
                                });
                                if status != last_observation_status {
                                    if let Some(reader) = input.as_ref() {
                                        reader.set_observation_status(status.clone());
                                    }
                                    last_observation_status = status;
                                }
                            }
                            Err(error) => {
                                if let Some(reader) = input.as_ref() { reader.notice(format!("Observation: {error:#}")); }
                            }
                        }
                    }
                    match deepseek_code_core::services::lifecycle_events::check_configuration(&session.hook_service_context(), &session.workspace, &session.id).await {
                        Ok(()) => last_config_error.clear(),
                        Err(error) => { let text = format!("{error:#}"); if last_config_error != text { input.as_ref().expect("interactive reader").notice(text.clone()); last_config_error = text; } }
                    }
                    if last_config_error.is_empty() && !idle_notified && tokio::time::Instant::now() >= idle_deadline {
                        idle_notified = true;
                        if let Err(error) = deepseek_code_core::services::lifecycle_events::run(&session.hook_service_context(), &session.workspace, &session.id,
                            deepseek_code_core::services::tool_hooks::HookEvent::Notification,
                            serde_json::json!({"message":"DeepSeek Code is waiting for your input","notification_type":"idle_prompt"})).await {
                            input.as_ref().expect("interactive reader").notice(format!("Notification hook: {error:#}"));
                        }
                    }
                    if last_occupancy_error.is_empty() && !session.waiting_for_continue() && !composer.is_pending()
                        && deepseek_code_core::services::async_hooks::has_pending_wake(&paths.data_dir, &session.id)
                        && input.as_mut().expect("interactive reader").yield_prompt().await? {
                        if let Err(error) = session.wake_hooks(cli, &mut input).await {
                            if error.is::<terminal_output::StdoutWriteFailed>() { return Err(error); }
                            command_eprintln!("Hook wake: {error:#}");
                        }
                        continue 'repl;
                    }
                    if let Err(error) = session.sync_workspace() { command_eprintln!("Worktree: {error:#}"); }
                    // Process due jobs once the composer is idle.
                    if last_occupancy_error.is_empty() && !session.waiting_for_continue() && !composer.is_pending() {
                        let scope = deepseek_code_core::tools::cron_jobs::Scope { root: &paths.data_dir, session: &session.id, project: &session.workspace };
                        match deepseek_code_core::tools::cron_jobs::take_due(&scope, chrono::Local::now()) {
                            Ok(due) if !due.is_empty() => {
                                if input.as_mut().expect("interactive reader").yield_prompt().await? {
                                    for prompt in due {
                                        command_eprintln!("\u{23f0} Scheduled: {}", prompt.lines().next().unwrap_or_default());
                                        input.as_mut().expect("interactive reader").queue_scheduled(prompt);
                                    }
                                    continue 'repl;
                                }
                                for prompt in due { session.selected_session()?.enqueue_cli_input(deepseek_code_core::services::input_queue::QueueOrigin::Scheduled, &prompt)?; }
                            }
                            Ok(_) => {}
                            Err(error) => command_eprintln!("Scheduled jobs: {error:#}"),
                        }
                    }
                    // A self-paced loop resumes its scheduled prompt.
                    if last_occupancy_error.is_empty() && !session.waiting_for_continue() && !composer.is_pending() && deepseek_code_core::tools::wakeup::is_due(&paths.data_dir, &session.id, chrono::Utc::now().timestamp())
                        && input.as_mut().expect("interactive reader").yield_prompt().await? {
                        if let Some((prompt, reason)) = deepseek_code_core::tools::wakeup::take_due(&paths.data_dir, &session.id, chrono::Utc::now().timestamp()).unwrap_or(None) {
                            command_eprintln!("\u{21bb} Loop wakeup: {reason}");
                            input.as_mut().expect("interactive reader").queue_scheduled(prompt);
                            continue 'repl;
                        }
                    }
                    // Dispatch an interval loop once the composer is idle.
                    if let Some(index) = loops.iter().position(|(_, _, next)| *next <= std::time::Instant::now()) {
                        if last_occupancy_error.is_empty() && !session.waiting_for_continue() && !composer.is_pending() && input.as_mut().expect("interactive reader").yield_prompt().await? {
                            let (every, prompt, next) = &mut loops[index];
                            *next = std::time::Instant::now() + *every;
                            command_eprintln!("\u{21bb} Loop: {prompt}");
                            input.as_mut().expect("interactive reader").queue_scheduled(prompt.clone());
                            continue 'repl;
                        }
                    }
                    // A background agent waiting for approval asks here, as in the
                    // reference CLI, once the input is empty.
                    if last_occupancy_error.is_empty() && !session.waiting_for_continue() && !composer.is_pending()
                        && background_commands::agent_question(&paths, &session).is_some()
                        && input.as_mut().expect("interactive reader").yield_prompt().await? {
                        if let Err(error) = background_commands::answer_agent_question(&paths, &session) { command_eprintln!("Agent question: {error:#}"); }
                        continue 'repl;
                    }
                    let notices = background_commands::collect_completed(&session)?;
                    // A finished background command starts a turn; `wake_for_notifications`
                    // renders its `↳ ...` trigger header at the start of the resumed turn,
                    // so only print non-waking notices (e.g. stopped commands) here.
                    if last_occupancy_error.is_empty() && !session.waiting_for_continue() && !composer.is_pending()
                        && background_commands::next_idle_input(&session).ok().flatten().is_some()
                        && input.as_mut().expect("interactive reader").yield_prompt().await? {
                        for notice in notices {
                            if notice.ends_with(" was stopped") {
                                command_eprintln!("{notice}");
                            }
                        }
                        continue 'repl;
                    }
                    for notice in notices {
                        input.as_ref().expect("interactive reader").notice(notice);
                    }
                    // Nothing else is waiting: compact in the background while
                    // the prompt stays responsive, before the prompt cache expires.
                    if automatic_work && last_occupancy_error.is_empty() && !observing && !session.waiting_for_continue() && !composer.is_pending() {
                        match idle_compaction.due(&session).await {
                            Ok(Some(request)) => {
                                match idle_compaction.start(request, &session) {
                                    Ok(()) => {
                                        if last_observation_status.is_none() {
                                            if let Some(reader) = input.as_ref() {
                                                reader.set_observation_status(Some(idle_compaction::STATUS_LABEL.into()));
                                            }
                                        }
                                    }
                                    Err(error) => {
                                        input.as_ref().expect("interactive reader").notice(format!("Idle compaction: {error:#}"));
                                    }
                                }
                            }
                            Ok(_) => {}
                            Err(error) => {
                                let text = format!("Idle compaction: {error:#}");
                                if last_config_error != text {
                                    input.as_ref().expect("interactive reader").notice(text.clone());
                                    last_config_error = text;
                                }
                            }
                        }
                    }
                },
                Some(finished) = idle_compaction.finished() => {
                    idle_compaction.deliver_finished(finished, &session, &paths, input.as_ref());
                    if let Some(reader) = input.as_ref() {
                        let bar = session_commands::status_bar(&session).await;
                        reader.set_status_bar(bar);
                        if let Some(status) = last_observation_status.as_ref() {
                            reader.set_observation_status(Some(status.clone()));
                        }
                    }
                },
                update = remote.update() => {
                    let reader = input.as_ref().expect("interactive reader");
                    match remote.handle(update, &mut session, |line| reader.notice(line)).await {
                        Ok(remote_commands::Action::Prompt(prompt)) => {
                            let origin = worker_frontend::Shutdown::explicit_action();
                            if read_only_missing {
                                command_eprintln!("{}", session.missing_workspace_notice("the remote prompt"));
                                continue 'repl;
                            }
                            match observing_session(&session, observe_announced, observe_state) {
                                Ok(true) => {
                                    command_eprintln!("Remote prompt not submitted: this session is executing in another process. It was not queued.");
                                }
                                Ok(false) => {
                                    session.allow_automatic_wake();
                                    if !input.as_mut().expect("interactive reader").yield_prompt().await? {
                                        command_eprintln!("Remote prompt queued until the current input is submitted.");
                                        remote.defer(prompt, Default::default());
                                    } else if composer.is_pending() {
                                        command_eprintln!("Remote prompt queued until the multiline prompt is finished.");
                                        remote.defer(prompt, Default::default());
                                    } else {
                                        command_eprintln!("Remote prompt: {}", prompt.lines().next().unwrap_or_default());
                                        remote.defer(prompt, origin);
                                        continue 'repl;
                                    }
                                }
                                Err(error) => command_eprintln!("Remote prompt not submitted: {error:#}"),
                            }
                        },
                        Ok(remote_commands::Action::Refresh) => {
                            if input.as_mut().expect("interactive reader").yield_prompt().await? { continue 'repl; }
                        },
                        Ok(remote_commands::Action::None) => {},
                        Err(error) => command_eprintln!("Remote Control: {error:#}"),
                    }
                    input.as_ref().expect("interactive reader").set_permission_mode(session.permission_mode());
                },
                // Idle Ctrl-C discards a draft and otherwise ends the prompt;
                // Termination, including terminal loss, also stops the prompt.
                _ = tokio::signal::ctrl_c() => {
                    if composer.is_pending() {
                        composer.cancel();
                        command_eprintln!("Prompt discarded.");
                        continue 'repl;
                    }
                    idle_compaction.abort_if_running();
                    observing_exit |= leaving_observing_session(&session, observe_announced, observe_state);
                    break 'repl;
                },
                _ = crate::signals::termination() => {
                    idle_compaction.abort_if_running();
                    observing_exit |= leaving_observing_session(&session, observe_announced, observe_state);
                    break 'repl
                },
            } };
            fn input_origin(scheduled: bool, text: &str) -> TurnOrigin<'_> {
                if scheduled { TurnOrigin::Scheduled } else { TurnOrigin::User(text) }
            }
            let submission = prompt_submission(scheduled, read_only_missing, &mut composer, line);
            use terminal::prompt::Input;
            if matches!(&submission, Input::Prompt(p) | Input::Command(p) if !p.trim().is_empty()) {
                idle_compaction.cancel_or_drain(&session, &paths, input.as_ref());
            }
            if !read_only_missing && matches!(&submission, Input::Prompt(p) | Input::Command(p) if !p.trim().is_empty())
                && worker_frontend::Shutdown::dispatch(action).is_err()
            {
                continue;
            }
            let line = match submission {
                terminal::prompt::Input::Pending => continue,
                terminal::prompt::Input::Cancelled => { command_eprintln!("Prompt discarded."); continue; },
                terminal::prompt::Input::Prompt(prompt) => {
                    if !prompt.trim().is_empty() {
                        if read_only_missing {
                            command_eprintln!("{}", session.missing_workspace_notice("the prompt"));
                            continue;
                        }
                        match observing_session(&session, observe_announced, observe_state) {
                            Ok(true) => {
                                command_eprintln!("The session is executing in another process; the prompt was not submitted. Use /continue to return to it, /tasks to inspect it, or wait for it to finish.");
                                if !scheduled {
                                    if let Some(input) = input.as_ref() { input.restore_draft(prompt); }
                                }
                            }
                            Ok(false) => {
                                if let Err(error) = alias_submission::terminal(cli, &mut session, &prompt, &mut input, input_origin(scheduled, &prompt)).await { report_error(error)?; }
                            }
                            Err(error) => command_eprintln!("Session occupancy: {error:#}"),
                        }
                    }
                    continue;
                },
                terminal::prompt::Input::Command(line) => line,
            };
            let mut line = line;
            if read_only_missing {
                if let Some(action) = session::missing_workspace_rejected_action(&line) {
                    command_eprintln!("{}", session.missing_workspace_notice(&action));
                    continue;
                }
                // The bare picker can offer mutating task actions; use its
                // read-only listing form instead.
                if line.trim() == "/tasks" {
                    line = "/tasks list".to_owned();
                }
            }
            if line.trim() == "/alias" {
                let result = if terminal::picker::available() {
                    alias_panel::run(&paths.data_dir, &session.workspace)
                } else {
                    alias_panel::text(&paths.data_dir, &session.workspace).map(|text| command_eprintln!("{text}"))
                };
                if let Err(error) = result { command_eprintln!("Alias: {error:#}"); }
                continue;
            }
            if line.trim() == "/vim" {
                let on = !terminal::vim::enabled(&paths.data_dir);
                match terminal::vim::set_enabled(&paths.data_dir, on) {
                    Ok(()) => command_eprintln!("{}", if on { "Vim mode on: Esc for normal mode, i/a to insert." } else { "Vim mode off." }),
                    Err(error) => command_eprintln!("Error: {error:#}"),
                }
                continue;
            }
            if let Some(note) = line.trim_start().strip_prefix("# ").filter(|_| !line.contains(['\n', '\r'])) {
                match memory_shortcut::save(&session.workspace, note) {
                    Ok(path) => command_eprintln!("Saved to {}: - {}", path.display(), note.trim()),
                    Err(error) => command_eprintln!("Error: {error:#}"),
                }
                continue;
            }
            if let Some(command) = line.trim_start().strip_prefix('!') {
                if let Err(error) = shell_mode::run(&session, command).await { command_eprintln!("Error: {error:#}"); }
                continue;
            }
            let words: Vec<&str> = line.trim().split_whitespace().collect();
            if words.first() == Some(&"/skills") && words.get(1) == Some(&"state") {
                if words.len() > 4 {
                    command_eprintln!("Usage: /skills state [NAME [STATE]]");
                    continue;
                }
                let skill = words.get(2).copied();
                let state = words.get(3).copied();
                match skill_commands::state_command(&paths, &session.workspace, skill, state).await {
                    Ok(text) => {
                        if let Some(state) = state {
                            match reload_skill_commands(&paths, &session.workspace, &mut skills, &mut input).await {
                                Ok(count) => command_eprintln!("Reloaded: {count} skill commands · {} is now {state}.", skill.unwrap_or_default()),
                                Err(error) => command_eprintln!("Error: {error:#}"),
                            }
                        } else {
                            command_eprintln!("{text}");
                        }
                    }
                    Err(error) => command_eprintln!("Error: {error:#}"),
                }
                continue;
            }
            if let Some(name) = doctor_commands::subcommand(&line) {
                match doctor_commands::run(name, &paths, &session).await {
                    Ok(text) => command_eprintln!("{text}"),
                    Err(error) => command_eprintln!("Error: {error:#}"),
                }
                continue;
            }
            use doctor_commands::StatsDoctor;
            let doctor = StatsDoctor::parse(&line);
            if doctor == Some(StatsDoctor::Knowledge) {
                match StatsDoctor::Knowledge.rows(&session).await {
                    Ok(rows) => command_eprintln!("{}", rows.join("\n")),
                    Err(error) => command_eprintln!("Error: {error:#}"),
                }
                continue;
            }
            if doctor == Some(StatsDoctor::Experience) {
                if terminal::picker::available() {
                    match doctor_commands::experience_rows(&session, plugins_panel::StatsStyle::Panel { notice: false }) {
                        Ok(rows) => {
                            if let Err(error) = plugins_panel::show_stats_page("Experience  [Stats]", &rows) {
                                command_eprintln!("Error: {error:#}");
                            }
                        }
                        Err(error) => command_eprintln!("Error: {error:#}"),
                    }
                } else {
                    match StatsDoctor::Experience.rows(&session).await {
                        Ok(rows) => command_eprintln!("{}", rows.join("\n")),
                        Err(error) => command_eprintln!("Error: {error:#}"),
                    }
                }
                continue;
            }
            if line.trim() == "/plugins" || doctor == Some(StatsDoctor::Skill) {
                let (scope, start) = if doctor == Some(StatsDoctor::Skill) {
                    (plugins_panel::Scope::Skills, "skill-doctor")
                } else {
                    (plugins_panel::Scope::Plugins, "installed")
                };
                if terminal::picker::available() {
                    match plugins_panel::run(scope, start, &paths, &mut session, input.as_mut().unwrap()).await {
                        Ok(true) => match reload_skill_commands(&paths, &session.workspace, &mut skills, &mut input).await {
                            Ok(count) => command_eprintln!("Reloaded: {count} skill commands."),
                            Err(error) => command_eprintln!("Error: {error:#}"),
                        },
                        Ok(false) => {},
                        Err(error) => command_eprintln!("Error: {error:#}"),
                    }
                } else {
                    // Scripts and tests get the same Stats text without a terminal.
                    let report = if doctor == Some(StatsDoctor::Skill) {
                        doctor_commands::skill_report(&paths, &session).await
                    } else {
                        plugins_panel::load(&paths, &session, scope).await.map(|model| {
                            plugins_panel::stats_rows(scope, &model, chrono::Utc::now(), plugins_panel::StatsStyle::Print)
                        })
                    };
                    match report {
                        Ok(rows) => command_eprintln!("{}", rows.join("\n")),
                        Err(error) => command_eprintln!("Error: {error:#}"),
                    }
                }
                continue;
            }
            if line.trim() == "/skills" {
                if terminal::picker::available() {
                    match plugins_panel::run(plugins_panel::Scope::Skills, "installed", &paths, &mut session, input.as_mut().unwrap()).await {
                        Ok(true) => match reload_skill_commands(&paths, &session.workspace, &mut skills, &mut input).await {
                            Ok(count) => command_eprintln!("Reloaded: {count} skill commands."),
                            Err(error) => command_eprintln!("Error: {error:#}"),
                        },
                        Ok(false) => {},
                        Err(error) => command_eprintln!("Error: {error:#}"),
                    }
                } else {
                    // Scripts keep the full JSON listing.
                    let manager = SkillsManager::with_path(paths.data_dir.join("skills"));
                    match manager.load_skills().await {
                        Ok(listed) => match serde_json::to_string_pretty(&listed) {
                            Ok(text) => command_println!("{text}"),
                            Err(error) => command_eprintln!("Error: {error:#}"),
                        },
                        Err(error) => command_eprintln!("Error: {error:#}"),
                    }
                }
                continue;
            }
            if line.trim() == "/mode" || line.trim().starts_with("/mode ") {
                let arg = line.trim().strip_prefix("/mode").unwrap_or("").trim();
                let mut words = arg.split_whitespace();
                match words.next() {
                    None => {
                        if !input.as_ref().is_some_and(|i| i.is_fixture())
                            && terminal::picker::available()
                        {
                            match mode_panel::run(&paths, &mut session).await {
                                Ok(true) => {
                                    let active = deepseek_code_core::modes::active_mode_for_workspace(
                                        &paths.data_dir,
                                        Some(&session.workspace),
                                    );
                                    let _ = session
                                        .mcp_call(deepseek_code_core::services::session_worker::McpOp::SyncMode)
                                        .await;
                                    if let Some(input_ref) = input.as_mut() {
                                        let updated = session_commands::status_bar(&session).await;
                                        input_ref.set_effort(Some(updated.render_single_line(session.permission_mode())));
                                        input_ref.set_status_bar(updated);
                                    }
                                    match reload_skill_commands(&paths, &session.workspace, &mut skills, &mut input).await {
                                        Ok(count) => command_eprintln!("Active mode: {} ({}) · {count} skill commands loaded.", active.name, active.id),
                                        Err(error) => command_eprintln!("Active mode: {} ({}) · skill reload error: {error:#}", active.name, active.id),
                                    }
                                }
                                Ok(false) => {}
                                Err(error) => command_eprintln!("Error: {error:#}"),
                            }
                        } else {
                            command_eprintln!(
                                "{}",
                                mode_panel::format_modes_list(&paths, &session.workspace, Some(&session)).await
                            );
                        }
                    }
                    Some("list") if words.next().is_none() => {
                        command_eprintln!(
                            "{}",
                            mode_panel::format_modes_list(&paths, &session.workspace, Some(&session)).await
                        );
                    }
                    Some("use") => match (words.next(), words.next()) {
                        (Some(id), None) => match deepseek_code_core::modes::set_workspace_mode(&paths.data_dir, &session.workspace, id) {
                            Ok(active) => {
                                let _ = session
                                    .mcp_call(deepseek_code_core::services::session_worker::McpOp::SyncMode)
                                    .await;
                                if let Some(input_ref) = input.as_mut() {
                                    let updated = session_commands::status_bar(&session).await;
                                    input_ref.set_effort(Some(updated.render_single_line(session.permission_mode())));
                                    input_ref.set_status_bar(updated);
                                }
                                match reload_skill_commands(&paths, &session.workspace, &mut skills, &mut input).await {
                                    Ok(count) => command_eprintln!("Switched to mode '{}' ({}) · {count} skill commands loaded.", active.name, active.id),
                                    Err(error) => command_eprintln!("Switched to mode '{}' ({}) · skill reload error: {error:#}", active.name, active.id),
                                }
                            }
                            Err(error) => command_eprintln!("Error: {error:#}"),
                        },
                        _ => command_eprintln!("Usage: /mode [ID|list|use ID|delete ID]"),
                    },
                    Some("delete") => match (words.next(), words.next()) {
                        (Some(id), None) => match deepseek_code_core::modes::delete_mode(&paths.data_dir, id) {
                            Ok(()) => {
                                let _ = session
                                    .mcp_call(deepseek_code_core::services::session_worker::McpOp::SyncMode)
                                    .await;
                                if let Some(input_ref) = input.as_mut() {
                                    let updated = session_commands::status_bar(&session).await;
                                    input_ref.set_effort(Some(updated.render_single_line(session.permission_mode())));
                                    input_ref.set_status_bar(updated);
                                }
                                let _ = reload_skill_commands(&paths, &session.workspace, &mut skills, &mut input).await;
                                command_eprintln!(
                                    "Deleted mode '{id}'. Active mode: {}",
                                    deepseek_code_core::modes::active_mode_id_for_workspace(
                                        &paths.data_dir,
                                        Some(&session.workspace),
                                    )
                                );
                            }
                            Err(error) => command_eprintln!("Error: {error:#}"),
                        },
                        _ => command_eprintln!("Usage: /mode [ID|list|use ID|delete ID]"),
                    },
                    Some(id) if words.next().is_none() => {
                        match deepseek_code_core::modes::set_workspace_mode(&paths.data_dir, &session.workspace, id) {
                            Ok(active) => {
                                let _ = session
                                    .mcp_call(deepseek_code_core::services::session_worker::McpOp::SyncMode)
                                    .await;
                                if let Some(input_ref) = input.as_mut() {
                                    let updated = session_commands::status_bar(&session).await;
                                    input_ref.set_effort(Some(updated.render_single_line(session.permission_mode())));
                                    input_ref.set_status_bar(updated);
                                }
                                match reload_skill_commands(&paths, &session.workspace, &mut skills, &mut input).await {
                                    Ok(count) => command_eprintln!("Switched to mode '{}' ({}) · {count} skill commands loaded.", active.name, active.id),
                                    Err(error) => command_eprintln!("Switched to mode '{}' ({}) · skill reload error: {error:#}", active.name, active.id),
                                }
                            }
                            Err(error) => command_eprintln!("Error: {error:#}"),
                        }
                    }
                    _ => command_eprintln!("Usage: /mode [ID|list|use ID|delete ID]"),
                }
                continue;
            }
            if line.trim() == "/reload-skills" {
                match reload_skill_commands(&paths, &session.workspace, &mut skills, &mut input).await {
                    Ok(count) => command_eprintln!("Loaded {count} skill commands."),
                    Err(error) => command_eprintln!("Cannot reload skills: {error:#}"),
                }
                continue;
            }
            let (command, argument) = line.trim().split_once(char::is_whitespace).unwrap_or((line.trim(), ""));
            let command = command_catalog::canonical(command);
            if starts_turn_command(command, argument) {
                match observing_session(&session, observe_announced, observe_state) {
                    Ok(true) => {
                        command_eprintln!("The session is executing in another process; `{command}` was not submitted. Use /continue to return to it, /tasks to inspect it, or wait for it to finish.");
                        continue;
                    }
                    Ok(false) => {}
                    Err(error) => {
                        command_eprintln!("Session occupancy: {error:#}");
                        continue;
                    }
                }
            }
            if command == "/powerup" && powerup::interactive_topic(argument).is_some() && powerup::available() {
                if let Err(error) = input.as_mut().unwrap().powerup(paths.clone(), argument.to_owned()).await {
                    command_eprintln!("Power-ups: {error:#}");
                }
                continue;
            }
            match design_commands::handle(cli, command, argument, &paths, &mut session).await {
                Ok(true) => continue,
                Err(error) => { command_eprintln!("Error: {error:#}"); continue; },
                Ok(false) => {},
            }
            match batch_commands::handle(cli, command, argument, &paths, &mut session).await {
                Ok(true) => continue,
                Err(error) => { command_eprintln!("Error: {error:#}"); continue; },
                Ok(false) => {},
            }
            match background_commands::handle(cli, command, argument, input_origin(scheduled, argument.trim()), &paths, &mut session, &mut input).await {
                Ok(background_commands::Outcome::Handled) => continue,
                Ok(background_commands::Outcome::Exit) => {
                    observing_exit |= leaving_observing_session(&session, observe_announced, observe_state);
                    break;
                },
                Err(error) => { report_error(error)?; continue; },
                Ok(background_commands::Outcome::NotHandled) => {},
            }
            if command == "/scroll-speed" {
                // As in the reference CLI: lines per mouse wheel notch, kept.
                let file = paths.layout().config_file("scroll-speed");
                match argument.trim() {
                    "" => command_eprintln!("Scroll speed: {} lines per wheel notch. /scroll-speed 1-20 changes it.", terminal::SCROLL_SPEED.load(std::sync::atomic::Ordering::Relaxed)),
                    value => match value.parse::<usize>().ok().filter(|speed| (1..=20).contains(speed)) {
                        Some(speed) => {
                            terminal::SCROLL_SPEED.store(speed, std::sync::atomic::Ordering::Relaxed);
                            if let Err(error) = deepseek_code_core::data_layout::write_config_file(&file, speed.to_string()) { command_eprintln!("Scroll speed set for this session; not saved: {error}"); }
                            else { command_eprintln!("Scroll speed: {speed} lines per wheel notch."); }
                        }
                        None => command_eprintln!("Usage: /scroll-speed 1-20"),
                    },
                }
                continue;
            }
            if command.starts_with(deepseek_code_core::cli_commands::MCP_PROMPT_PREFIX) {
                match mcp_prompts::expand(&session, command, argument).await {
                    Ok(Some(prompt)) => if let Err(error) = session.turn(cli, &prompt, &mut input, TurnOrigin::McpPrompt).await {
                        report_error(error)?;
                    },
                    Ok(None) => {}
                    Err(error) => command_eprintln!("Error: {error:#}"),
                }
                continue;
            }
            if command == "/loop" {
                match repl_loop::run(argument, &mut loops) {
                    Ok(repl_loop::Outcome::Message(message)) => command_eprintln!("{message}"),
                    Ok(repl_loop::Outcome::Run(prompt)) => if let Err(error) = session.turn(cli, &prompt, &mut input, input_origin(scheduled, argument)).await {
                        report_error(error)?;
                    },
                    Err(error) => command_eprintln!("Error: {error:#}"),
                }
                continue;
            }
            if matches!(command, "/remote-control" | "/rc") {
                if let Err(error) = remote.command(argument, &paths, &session, &mut input).await { command_eprintln!("Error: {error:#}"); }
                if let Some(listening) = remote.take_handoff() {
                    if let Err(error) = worker_binding::retain_for_transfer(&session).await {
                        command_eprintln!("Handoff did not apply: {error:#}");
                        continue;
                    }
                    let launch = restart::resume(cli, &session)?;
                    // The session continues in a child dcl that local and remote terminals share.
                    drop(presence.take());
                    // The old OS input reader must be gone before the host owns stdin.
                    drop(input.take());
                    // The relay child inherits this session's current native root.
                    local_coordination::export_session_child_root(session.coordination_child_root());
                    // The child resumes the session; this owner is deliberately
                    // handing it off, so its row closes before the transfer.
                    session.close_coordination().await;
                    let code = remote_host::run(listening, launch, &session.workspace).await?;
                    return forward_exit(code);
                }
                continue;
            }
            if command == "/plan" {
                match extended_commands::plan_task(argument, &paths, &mut session).await {
                    Ok(Some(task)) => if let Err(error) = session.turn(cli, &task, &mut input, input_origin(scheduled, &task)).await {
                        report_error(error)?;
                    },
                    Err(error) => command_eprintln!("Error: {error:#}"),
                    Ok(None) => {},
                }
                continue;
            }
            if command == "/goal" {
                match session_commands::handle(command, argument, &paths, &mut session).await {
                    Ok(_) if !argument.trim().is_empty() && !session_commands::is_goal_clear(argument) => {
                        if let Err(error) = session.turn(cli, argument.trim(), &mut input, input_origin(scheduled, argument.trim())).await {
                            report_error(error)?;
                        }
                    },
                    Err(error) => command_eprintln!("Error: {error:#}"),
                    _ => {},
                }
                continue;
            }
            match lsp_commands::handle(line.trim(), &session, input.as_mut().unwrap()).await {
                Ok(true) => continue,
                Err(error) => { command_eprintln!("Error: {error:#}"); continue; },
                Ok(false) => {},
            }
            let previous_presentation = terminal::presentation::current();
            let config_result = interactive_config::handle(line.trim(), &paths, &mut session, input.as_mut().unwrap()).await;
            let presentation = terminal::presentation::current();
            if presentation != previous_presentation {
                terminal::release_handoff();
                let layout_changed = presentation.compact != previous_presentation.compact;
                match repl::refresh_transcript(&session, layout_changed) {
                    Ok(()) => {
                        if let Some(view) = repl::take_resumed_view(&session.id) {
                            execution_observer.seed_from_resumed(view);
                        }
                    }
                    Err(error) => command_eprintln!("Could not redraw the transcript: {error:#}"),
                }
            }
            match config_result {
                Ok(true) => {
                    if let Some(input) = &input {
                        input.set_provider_ids(interactive_config::provider_ids(&paths));
                    }
                    continue;
                }
                Err(error) => { command_eprintln!("Error: {error:#}"); continue; },
                Ok(false) => {},
            }
            match repl::handle(&line, &paths, &mut session, input.as_mut()).await {
                Ok(true) => {
                    // A command that switched sessions must let the next 'repl
                    // iteration discard the previous session's draft first.
                    if active_session == session.id {
                        if let Some(draft) = terminal::NEXT_DRAFT.lock().unwrap_or_else(|error| error.into_inner()).take() {
                            if let Some(input) = &input { input.restore_draft(draft); }
                        }
                    }
                    continue;
                },
                Err(error) => { command_eprintln!("Error: {error:#}"); continue; },
                Ok(false) => {},
            }
            // Match the exact command so a skill such as /restart-notes still runs.
            let restart_line = line.trim();
            if restart_line == "/restart" || restart_line.starts_with("/restart ") {
                let argument = restart_line.trim_start_matches("/restart").trim();
                if !matches!(argument, "" | "--continue") {
                    command_eprintln!("Usage: /restart [--continue]");
                    continue;
                }
                if let Err(error) = worker_binding::retain_for_transfer(&session).await { command_eprintln!("Relaunch did not apply: {error:#}"); continue; }
                observing_exit |= leaving_observing_session(&session, observe_announced, observe_state);
                let launch = restart::resume(cli, &session)?;
                use deepseek_code_core::services::restart_requests::Request;
                let request = if argument == "--continue" {
                    Request::Continue { reason: String::new() }
                } else {
                    Request::Wait(String::new())
                };
                restart_launch = Some((launch, request));
                break;
            }
            match line.trim() {
                "" => continue,
                "/exit" | "/quit" | "exit" | "quit" | ".exit" | ":q" => {
                    if !session.is_missing_workspace() {
                        match exit_action(exit_occupancy(&session, observe_announced, observe_state)) {
                            ExitAction::LeaveObserver => {
                                command_eprintln!("Leaving read-only view; the session continues running in another worker.");
                                observing_exit = true;
                            }
                            ExitAction::StopOwner => {
                                session_trust::quit_worker(&session.paths, &session.id).await?;
                            }
                        }
                    }
                    break;
                },
                "/" | "/help" | "help" | ".help" | ":h" => {
                    let mut text = command_catalog::help();
                    for (name, description) in &skills { text.push_str(&format!("\n  {name:<24} {description}")); }
                    if terminal::picker::available() {
                        let lines: Vec<_> = text.lines().map(terminal::change_view::body).collect();
                        terminal::transcript_pager::view_help(&lines)?;
                    } else {
                        command_eprintln!("{text}");
                    }
                },
                "status" | ".status" => { if let Err(error) = status_commands::run(&session, "").await { command_eprintln!("Status: {error:#}"); } },
                "/history" | "history" | ".history" if std::io::stdout().is_terminal() && std::io::stderr().is_terminal() => repl::show_history(&session)?,
                "/history" | "history" | ".history" => command_println!("{}", serde_json::to_string_pretty(&session.store.history(&session.id)?)?),
                "/tools" | "tools" | ".tools" => {
                    let result = if terminal::picker::available() {
                        plugins_panel::run(
                            plugins_panel::Scope::Tools,
                            "built-in",
                            &paths,
                            &mut session,
                            input.as_mut().unwrap(),
                        )
                        .await
                        .map(|_| ())
                    } else {
                        tool_settings::print(&paths, &session.workspace)
                    };
                    if let Err(error) = result { command_eprintln!("Tools: {error:#}"); }
                },
                command if command.starts_with('/') => {
                    let word = command.split_whitespace().next().unwrap_or(command);
                    let expanded = if scheduled {
                        None
                    } else {
                        match deepseek_code_core::skills::aliases::resolve(&paths.data_dir, &session.workspace, &line) {
                            Ok(expanded) => expanded,
                            Err(error) => { report_error(error)?; continue; }
                        }
                    };
                    let scheduled_alias = scheduled && deepseek_code_core::skills::aliases::invoked_name(command)
                        .and_then(|name| skills.get(&format!("/{name}")))
                        .is_some_and(|description| description.starts_with("[alias] "));
                    let origin = input_origin(scheduled, &line);
                    if expanded.is_none() && !scheduled_alias {
                        // Discovery for the menu can hide a same-name skill behind an alias
                        // that was removed while this line was being edited.
                        let skill = match skills.get(word) {
                            Some(description) if !scheduled && description.starts_with("[alias] ") => {
                                match services::context(&paths).and_then(|ctx| skill_commands::discover_commands(&ctx, &session.workspace)) {
                                    Ok(commands) => commands.get(&word[1..]).is_some_and(|skill| skill.user_invocable),
                                    Err(error) => { report_error(error)?; continue; }
                                }
                            }
                            entry => entry.is_some(),
                        };
                        if !skill {
                            command_eprintln!("Unknown command: {word}. Use /help; use /multiline to send text starting with /.");
                            continue;
                        }
                    }
                    match observing_session(&session, observe_announced, observe_state) {
                        Ok(true) if expanded.is_some() || scheduled_alias => command_eprintln!("The session is executing in another process; the prompt was not submitted."),
                        Ok(true) => command_eprintln!("The session is executing in another process; the skill prompt was not submitted. Use /continue to return to it, /tasks to inspect it, or wait for it to finish."),
                        Ok(false) => {
                            let result = match expanded {
                                Some(prompt) => {
                                    prompt_turn(cli, &mut session, &prompt, &mut input, TurnOrigin::Alias(&line)).await
                                }
                                None if scheduled_alias => prompt_turn(cli, &mut session, &line, &mut input, origin).await,
                                None => session.turn(cli, &line, &mut input, origin).await,
                            };
                            if let Err(error) = result { report_error(error)?; }
                        }
                        Err(error) => command_eprintln!("Session occupancy: {error:#}"),
                    }
                },
                _ => match observing_session(&session, observe_announced, observe_state) {
                    Ok(true) => command_eprintln!("The session is executing in another process; the prompt was not submitted. Use /continue to return to it, /tasks to inspect it, or wait for it to finish."),
                    Ok(false) => {
                        if let Err(error) = prompt_turn(cli, &mut session, &line, &mut input, input_origin(scheduled, &line)).await { report_error(error)?; }
                    }
                    Err(error) => command_eprintln!("Session occupancy: {error:#}"),
                },
            }
        }
        if remote.is_connected() {
            if let Err(error) = remote.disconnect().await { command_eprintln!("Remote Control: {error:#}"); }
        }
        Ok(())
    }.await;
    if !single {
        terminal::title::clear();
    }
    // A read-only view leaves the session running in the other worker: the
    // conversation did not end and this process must not cancel its hooks.
    if resume_queue && !observing_exit && result.is_err() {
        // An owner may have acquired the lease between our queue peek and dispatch.
        observing_exit = worker_frontend::occupancy(&session).is_ok_and(|owner| owner.is_some());
    }
    if !observing_exit {
        session
            .end_hooks(if result.is_ok() && !single && !signals::terminating() {
                "prompt_input_exit"
            } else {
                "other"
            })
            .await;
    }
    let resume_hint = restart_launch.is_none()
        && !single
        && !sdk_stream
        && session
            .store
            .history(&session.id)
            .is_ok_and(|rows| !rows.is_empty());
    let shutdown = if observing_exit {
        session.close_owned_local().await
    } else {
        session.close_owned().await
    };
    // Restore the shell before printing the one message that must survive cleanup.
    drop(input);
    drop(screen_mode);
    drop(_exit_cleanup);
    if resume_hint {
        eprintln!(
            "\nResume this session with:\ndcl --resume {}",
            session.id
        );
    }
    if let Some((launch, request)) = restart_launch.take() {
        // The replacement inherits the session's current native root.
        local_coordination::export_session_child_root(session.coordination_child_root());
        // Release the session and its database before the replacement opens it.
        shutdown?;
        drop(session);
        use deepseek_code_core::services::restart_requests::Request;
        if let Request::Wait(reason) = &request {
            if reason.is_empty() {
                eprintln!("Restarting dcl in this conversation…");
            } else {
                eprintln!("Restarting dcl ({reason})...");
            }
        }
        return restart::relaunch(launch.with_auto_continue(matches!(request, Request::Continue { .. })));
    }
    // A completed single turn already wrote its terminal result. Shutdown may
    // still fail, but stdout must not acquire a second result record.
    if single && cli.output_format != OutputFormat::Text && result.is_ok() {
        if let Err(error) = shutdown {
            return Err(
                output::ReportedError(format!("Session shutdown failed: {error:#}")).into(),
            );
        }
        let pending = session.pending_suggestion.lock().unwrap().take();
        if let Some(pending) = pending {
            if deepseek_code_core::services::background_sessions::finish_before_suggestion(
                &session.paths.data_dir,
                &session.id,
            )
            .is_ok()
            {
                let _ = pending.generate().await;
            }
        }
        return result;
    }
    result.and(shutdown)
}

async fn run_mode_subcommand(
    paths: &RuntimePaths,
    workspace: &std::path::Path,
    action: Option<&ModeCommands>,
) -> Result<()> {
    match action {
        None => {
            if terminal::picker::available() {
                let changed = mode_panel::run_standalone(paths, workspace).await?;
                if changed {
                    let active = deepseek_code_core::modes::active_mode_for_workspace(
                        &paths.data_dir,
                        Some(workspace),
                    );
                    eprintln!("Active mode: {} ({})", active.name, active.id);
                }
            } else {
                println!(
                    "{}",
                    mode_panel::format_modes_list(paths, workspace, None).await
                );
            }
        }
        Some(ModeCommands::List) => {
            println!(
                "{}",
                mode_panel::format_modes_list(paths, workspace, None).await
            );
        }
        Some(ModeCommands::Use { id }) => {
            let active =
                deepseek_code_core::modes::set_workspace_mode(&paths.data_dir, workspace, id)?;
            println!("Active mode: {} ({})", active.name, active.id);
        }
        Some(ModeCommands::Delete { id }) => {
            deepseek_code_core::modes::delete_mode(&paths.data_dir, id)?;
            println!(
                "Deleted mode '{id}'. Active mode: {}",
                deepseek_code_core::modes::active_mode_id_for_workspace(
                    &paths.data_dir,
                    Some(workspace),
                )
            );
        }
    }
    Ok(())
}

async fn mcp(paths: &RuntimePaths, action: &McpCommands) -> Result<()> {
    std::fs::create_dir_all(&paths.data_dir)?;
    let manager = McpServerManager::new(paths.data_dir.join("mcp-servers.json"));
    let op = mcp_commands::operation(action)?;
    if !matches!(op, deepseek_code_core::services::session_worker::McpOp::ImportLegacy { .. }) {
        manager.initialize().await?;
    }
    let result = mcp_commands::execute(paths, &manager, op, false).await;
    manager.shutdown_all().await?;
    mcp_commands::display(result?)
}

/// How long a non-terminal stdin may stay silent before it is treated as empty.
const STDIN_FIRST_BYTE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Reads piped stdin without hanging when the parent keeps the pipe open but never writes.
/// Once the first byte arrives, the rest is read to EOF without a deadline.
fn read_piped_stdin<R: Read + Send + 'static>(
    mut reader: R,
    first_byte_timeout: std::time::Duration,
) -> Result<String> {
    let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<io::Result<Vec<u8>>>();
    std::thread::spawn(move || {
        let mut data = Vec::new();
        let mut chunk = [0u8; 8192];
        let result = loop {
            match reader.read(&mut chunk) {
                Ok(0) => break Ok(data),
                Ok(n) => {
                    if data.is_empty() {
                        let _ = started_tx.send(());
                    }
                    data.extend_from_slice(&chunk[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => break Err(e),
            }
        };
        let _ = done_tx.send(result);
    });
    match started_rx.recv_timeout(first_byte_timeout) {
        // Data arrived, or the reader finished (EOF/error) before writing anything.
        Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {}
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            eprintln!(
                "Warning: no stdin data received in {}s, proceeding without it; redirect stdin from /dev/null to skip this wait",
                first_byte_timeout.as_secs()
            );
            return Ok(String::new());
        }
    }
    let bytes = done_rx.recv().context("stdin reader exited")??;
    String::from_utf8(bytes).context("stdin is not valid UTF-8")
}

#[cfg(test)]
mod exit_tests {
    use super::{exit_action, ExitAction};

    #[test]
    fn only_a_proven_idle_session_may_stop_the_worker_on_exit() {
        assert_eq!(exit_action(Ok(false)), ExitAction::StopOwner);
        assert_eq!(
            exit_action(Ok(true)),
            ExitAction::LeaveObserver,
            "an occupied session is never stopped by the observer"
        );
        assert_eq!(
            exit_action(Err(anyhow::anyhow!("lock probe unavailable"))),
            ExitAction::LeaveObserver,
            "an unreadable probe must not kill another process's work"
        );
    }
}

#[cfg(test)]
mod turn_command_tests {
    use super::starts_turn_command;

    #[test]
    fn loop_stop_is_recognized_only_as_its_own_first_word() {
        for argument in ["stop", "stop 2", "  stop   now  "] {
            assert!(
                !starts_turn_command("/loop", argument),
                "/loop {argument} does not start a turn"
            );
        }
        for argument in ["", "list"] {
            assert!(
                !starts_turn_command("/loop", argument),
                "/loop {argument} does not start a turn"
            );
        }
        for argument in [
            "stop-watching-build",
            "stopwatch",
            "5m check",
            "watch the build",
            "list extra",
        ] {
            assert!(
                starts_turn_command("/loop", argument),
                "/loop {argument} starts a turn"
            );
        }
    }

    #[test]
    fn only_turn_commands_are_gated_while_occupied() {
        for (command, argument) in [
            ("/plan", ""),
            ("/btw", "question"),
            ("/compact", ""),
            ("/goal", "ship it"),
            ("/mcp__fixture__search", ""),
        ] {
            assert!(starts_turn_command(command, argument), "{command}");
        }
        for (command, argument) in [
            ("/status", ""),
            ("/goal", "clear"),
            ("/loop", "list"),
            ("/clear", ""),
        ] {
            assert!(!starts_turn_command(command, argument), "{command}");
        }
    }
}

#[cfg(test)]
mod read_only_submission_tests {
    use super::prompt_submission;
    use crate::terminal::prompt::{Composer, Input};

    #[test]
    fn read_only_lines_bypass_multiline_composition() {
        let mut composer = Composer::default();
        for line in ["/multiline", "foo\\"] {
            assert_eq!(
                prompt_submission(false, true, &mut composer, line.into()),
                Input::Command(line.into())
            );
            assert!(!composer.is_pending(), "{line} left the composer pending");
        }
        // A writable session still enters multiline mode.
        assert_eq!(
            prompt_submission(false, false, &mut composer, "/multiline".into()),
            Input::Pending
        );
        assert!(composer.is_pending());
        composer.cancel();
    }
}

#[cfg(test)]
mod launch_directory_tests {
    use super::launch_directory_matches;

    #[test]
    fn missing_project_primary_must_match_the_launch_directory() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let other = root.path().join("other");
        std::fs::create_dir(&other).unwrap();

        assert!(launch_directory_matches(&project, &project).is_ok());
        // A non-canonical spelling of the same existing folder still matches.
        assert!(launch_directory_matches(&project.join("."), &project).is_ok());
        let error = launch_directory_matches(&project, &other).unwrap_err();
        assert!(
            format!("{error:#}").contains("--path differs"),
            "{error:#}"
        );

        // The primary folder is gone, so no existing launch directory can match.
        let gone = root.path().join("gone");
        let error = launch_directory_matches(&gone, &other).unwrap_err();
        assert!(
            format!("{error:#}").contains("--path differs"),
            "{error:#}"
        );
    }
}

#[cfg(test)]
mod piped_stdin_tests {
    use super::*;
    use std::time::Duration;

    struct Silent;
    impl Read for Silent {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            std::thread::sleep(Duration::from_secs(3600));
            Ok(0)
        }
    }

    struct Delayed(Option<Vec<u8>>, Duration);
    impl Read for Delayed {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            match self.0.take() {
                Some(data) => {
                    buf[..data.len()].copy_from_slice(&data);
                    Ok(data.len())
                }
                None => {
                    // EOF arrives well after the first-byte deadline.
                    std::thread::sleep(self.1);
                    Ok(0)
                }
            }
        }
    }

    #[test]
    fn silent_open_pipe_times_out_as_empty() {
        let started = std::time::Instant::now();
        assert_eq!(
            read_piped_stdin(Silent, Duration::from_millis(50)).unwrap(),
            ""
        );
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn data_and_eof_are_read_fully() {
        let input = io::Cursor::new(b"hello\nworld".to_vec());
        assert_eq!(
            read_piped_stdin(input, Duration::from_secs(1)).unwrap(),
            "hello\nworld"
        );
        assert_eq!(
            read_piped_stdin(io::empty(), Duration::from_secs(1)).unwrap(),
            ""
        );
    }

    #[test]
    fn slow_body_after_first_byte_has_no_deadline() {
        let input = Delayed(Some(b"late".to_vec()), Duration::from_millis(300));
        assert_eq!(
            read_piped_stdin(input, Duration::from_millis(50)).unwrap(),
            "late"
        );
    }
}

#[cfg(test)]
#[path = "../../core/tests/support/executable.rs"]
mod test_executable;
