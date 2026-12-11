//! In-process POSIX/Bash shell execution powered by `brush-core`,
//! `brush-builtins`, and `brush-coreutils-builtins`, with a dedicated
//! Windows Job Object per execution so cancellation cleans up the entire
//! descendant process tree.
use anyhow::{anyhow, Result};
use brush_builtins::ShellBuilderExt as _;
use brush_core::builtins::{
    Builtin, ContentOptions, ContentType, Invocation, ParseArgs, Registration, UsageError,
};
use brush_core::commands::{compose_launch_request, ProgramEnvironment};
use brush_core::extensions::{
    DefaultErrorFormatter, DefaultProcessLauncher, DefaultTaskSpawner, ProcessLauncher,
    ShellExtensionsImpl, TaskSpawner,
};
use brush_core::tasks::TaskHandle;
use brush_core::openfiles::{self, OpenFile, OpenFiles};
use brush_core::processes::{ChildProcess, LaunchRequest, ProcessWaitResult};
use brush_core::{
    ExecutionContext, ExecutionResult, ProfileLoadBehavior, RcLoadBehavior, Shell, ShellFd,
};
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

mod managed_exec;
#[cfg(test)]
mod worker_env_tests;

/// Public CLI subcommand used when `dcl` re-enters itself to run one bundled
/// uutils coreutil with full OS stdio piping and redirection.
pub const APPLET_SUBCOMMAND: &str = "applet";

/// Public CLI subcommand used when running the built-in `brush` shell as a
/// standalone child process (for `detach: true`, OS sandbox, or direct user
/// invocation via `dcl brush -c "<script>"`).
pub const BRUSH_SUBCOMMAND: &str = "brush";

static BUNDLED_COREUTILS_ENABLED: AtomicBool = AtomicBool::new(false);

/// Call at startup from binaries (such as `dcl`) that run the built-in
/// `brush` shell, so bundled coreutils are resolvable.
pub fn enable_bundled_coreutils() {
    BUNDLED_COREUTILS_ENABLED.store(true, Ordering::Release);
}

/// Whether the host binary registered support for internal `brush` roles.
pub fn internal_role_enabled() -> bool {
    BUNDLED_COREUTILS_ENABLED.load(Ordering::Acquire)
}

/// Runs `<exe> tool|brush|applet …` re-entries before the host binary starts up.
///
/// Brush runs as a child of the host executable for detached and sandboxed Bash
/// calls, so every binary that hosts the engine (`dcl`, Desktop, `dc-server`)
/// calls this first. Returns the exit code when the arguments named a role;
/// `None` (including bare or `--help` forms) lets the host parse them itself.
pub fn run_internal_role_from_args() -> Option<i32> {
    let raw_args: Vec<OsString> = std::env::args_os().collect();
    let sub = raw_args.get(1)?.to_str()?;
    let rest = &raw_args[2..];
    let bare_or_help = rest.is_empty()
        || (rest.len() == 1
            && rest[0]
                .to_str()
                .is_some_and(|arg| matches!(arg, "-h" | "--help")));
    match sub {
        "tool" => {
            let tool = rest.first()?.to_str()?;
            if !matches!(tool, "glob" | "grep" | "read") {
                return None;
            }
            let forwarded: Vec<String> = rest[1..]
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            Some(run_dc_tool_from_env(tool, &forwarded))
        }
        "brush" if !bare_or_help => Some(run_brush_subcommand(rest)),
        APPLET_SUBCOMMAND if !bare_or_help => Some(dispatch_applet(rest, true)),
        _ => None,
    }
}

/// Entrypoint for the public `dcl brush [-o pipefail] -c <command>` subcommand.
pub fn run_brush_subcommand(args: &[OsString]) -> i32 {
    enable_bundled_coreutils();
    run_exec_role(args)
}

/// Extra cross-platform GNU utilities bundled alongside `uutils/coreutils`.
const EXTRA_BUNDLED_UTILITIES: &[&str] = &["find", "xargs"];

fn bundled_utility_names() -> Vec<String> {
    let mut names: Vec<String> = brush_coreutils_builtins::bundled_commands()
        .into_keys()
        .collect();
    for &extra in EXTRA_BUNDLED_UTILITIES {
        if !names.iter().any(|n| n == extra) {
            names.push(extra.to_owned());
        }
    }
    names
}

/// Dispatch a bundled coreutil invocation (`args[0]` is the utility name,
/// e.g. `"ls"` or `"find"`). Returns the process exit code.
pub fn run_bundled_coreutil(args: &[OsString]) -> i32 {
    dispatch_applet(args, false)
}

fn dispatch_applet(args: &[OsString], at_startup: bool) -> i32 {
    let Some(name) = args.first().and_then(|s| s.to_str()) else {
        eprintln!("dcl applet: missing utility name");
        return 2;
    };
    if name == "find" {
        let owned: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
        let deps = findutils::find::StandardDependencies::new();
        return findutils::find::find_main(&refs, &deps);
    }
    if name == "xargs" {
        let owned: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
        return findutils::xargs::xargs_main(&refs);
    }
    let registry = brush_coreutils_builtins::bundled_commands();
    let Some(entry) = registry.get(name) else {
        eprintln!("dcl applet: unknown bundled utility '{name}'");
        return 127;
    };
    // Both uucore::util_name() and some utilities' own diagnostics read the
    // process argv[0], not the argument iterator supplied to the registry.
    if std::env::args_os().next().as_ref() == args.first() {
        return entry(args.to_vec());
    }

    // The public applet CLI and Brush launchers without arg0 support arrive
    // with the host's name. Exec::arg0 sets it on Windows as well as Unix.
    let run = || -> std::io::Result<i32> {
        let cmd = subprocess::Exec::cmd(std::env::current_exe()?)
            .arg0(name)
            .arg(APPLET_SUBCOMMAND)
            .args(args.iter().cloned());
        #[cfg(unix)]
        if at_startup {
            // Keep the standalone applet PID and signal semantics. Never
            // replace a host that has already started its runtime.
            use subprocess::ExecExt;
            return cmd.exec_replace().map(|never| match never {});
        }
        #[cfg(not(unix))]
        let _ = at_startup;
        let status = cmd.join()?;
        Ok(match (status.code(), status.signal()) {
            (Some(code), _) => code as i32,
            (_, Some(signal)) => 128 + signal,
            _ => 1,
        })
    };
    run().unwrap_or_else(|err| {
        eprintln!("{name}: {err}");
        1
    })
}

fn run_exec_role(args: &[OsString]) -> i32 {
    let mut pipefail = true;
    let mut command: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].to_string_lossy();
        match arg.as_ref() {
            "-o" => {
                if let Some(opt) = args.get(i + 1).and_then(|v| v.to_str()) {
                    if opt == "pipefail" {
                        pipefail = true;
                    }
                    i += 2;
                    continue;
                }
            }
            "-c" => {
                if let Some(cmd) = args.get(i + 1) {
                    command = Some(cmd.to_string_lossy().into_owned());
                    break;
                }
            }
            _ => {}
        }
        i += 1;
    }
    let Some(script) = command else {
        eprintln!("brush: missing -c <command>");
        return 2;
    };
    let cwd = match std::env::current_dir() {
        Ok(dir) => dir,
        Err(err) => {
            eprintln!("brush: cannot determine working directory: {err}");
            return 1;
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("brush: failed to start runtime: {err}");
            return 1;
        }
    };
    runtime.block_on(async move {
        // `dcl brush` runs as a standalone child process (for `detach: true`,
        // OS sandbox, or direct CLI invocation). Its caller owns any Job Object
        // lifecycle; wrapping children in a kill-on-close BrushJob here would
        // immediately kill detached daemons (e.g. `dsb server start`) as soon as
        // the launcher command exits.
        let bridge_ctx = match (
            std::env::var(super::brush_mcp::BRUSH_MCP_ADDR_ENV),
            std::env::var(super::brush_mcp::BRUSH_MCP_TOKEN_ENV),
        ) {
            (Ok(addr), Ok(token)) if !addr.is_empty() && !token.is_empty() => {
                super::brush_mcp::connect_bridge(&addr, &token)
                    .await
                    .ok()
                    .flatten()
            }
            _ => None,
        };
        super::brush_mcp::scope(bridge_ctx, async move {
            let launcher = JobProcessLauncher::Standalone;
            let mut shell = match build_brush_shell(cwd, launcher, pipefail).await {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("brush: {err}");
                    return 1;
                }
            };
            match shell.run_dash_c_command(script).await {
                Ok(res) => u8::from(res.exit_code) as i32,
                Err(err) => {
                    eprintln!("brush: {err}");
                    1
                }
            }
        })
        .await
    })
}

/// Dedicated OS process-tree tracker for one `brush` execution.
///
/// On Windows, wraps a dedicated Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`)
/// so every external process (and all of its descendants) spawned by this
/// `brush` invocation is terminated cleanly on cancel/timeout/drop without
/// affecting the host `dcl` process.
pub(crate) struct BrushJob {
    #[cfg(windows)]
    handle: isize,
    #[cfg(not(windows))]
    pids: std::sync::Mutex<Vec<i32>>,
}

#[cfg(windows)]
impl BrushJob {
    pub(crate) fn new() -> Option<Arc<Self>> {
        use windows::Win32::System::JobObjects::{
            CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_BREAKAWAY_OK,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };
        unsafe {
            let handle = CreateJobObjectW(None, None).ok()?;
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            // Allow background daemons (such as `dsb` or `adb` server) that explicitly
            // request `CREATE_BREAKAWAY_FROM_JOB` to outlive a foreground command while
            // still terminating normal descendant trees on cancel/timeout/drop.
            info.BasicLimitInformation.LimitFlags =
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
            let _ = SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const std::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            Some(Arc::new(Self {
                handle: handle.0 as isize,
            }))
        }
    }

    pub(crate) fn assign_pid(&self, pid: i32) {
        use windows::Win32::Foundation::{CloseHandle, HANDLE};
        use windows::Win32::System::JobObjects::AssignProcessToJobObject;
        use windows::Win32::System::Threading::{
            OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
        };
        let Ok(pid) = u32::try_from(pid) else {
            return;
        };
        unsafe {
            if let Ok(proc_handle) =
                OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, false, pid)
            {
                let _ = AssignProcessToJobObject(
                    HANDLE(self.handle as *mut std::ffi::c_void),
                    proc_handle,
                );
                let _ = CloseHandle(proc_handle);
            }
        }
    }

    pub(crate) fn terminate(&self) {
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::JobObjects::TerminateJobObject;
        unsafe {
            let _ = TerminateJobObject(HANDLE(self.handle as *mut std::ffi::c_void), 1);
        }
    }
}

#[cfg(windows)]
impl Drop for BrushJob {
    fn drop(&mut self) {
        use windows::Win32::Foundation::{CloseHandle, HANDLE};
        unsafe {
            let _ = CloseHandle(HANDLE(self.handle as *mut std::ffi::c_void));
        }
    }
}

#[cfg(not(windows))]
impl BrushJob {
    pub(crate) fn new() -> Option<Arc<Self>> {
        Some(Arc::new(Self {
            pids: std::sync::Mutex::new(Vec::new()),
        }))
    }

    pub(crate) fn assign_pid(&self, pid: i32) {
        if let Ok(mut pids) = self.pids.lock() {
            pids.push(pid);
        }
    }

    pub(crate) fn terminate(&self) {
        #[cfg(unix)]
        if let Ok(pids) = self.pids.lock() {
            for &pid in pids.iter() {
                if pid > 0 {
                    unsafe {
                        let _ = libc::kill(pid, libc::SIGKILL);
                    }
                }
            }
        }
    }
}

#[derive(Clone)]
enum JobProcessLauncher {
    Embedded(Option<Arc<BrushJob>>),
    Standalone,
}

impl Default for JobProcessLauncher {
    fn default() -> Self {
        Self::Embedded(None)
    }
}

/// Short-lived CLI clients that auto-spawn a persistent host daemon (e.g. `adb`
/// spawning `adb fork-server server` on TCP 5037 without `CREATE_BREAKAWAY_FROM_JOB`).
/// Leaving them out of the kill-on-close `BrushJob` keeps the daemon alive across calls.
fn is_persistent_daemon_client(program: &Path) -> bool {
    // Split on both separators: a Windows path is one component on Unix.
    let name = program.to_string_lossy();
    let name = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
    stem.eq_ignore_ascii_case("adb")
}

impl ProcessLauncher for JobProcessLauncher {
    fn spawn(&self, request: LaunchRequest) -> std::result::Result<ChildProcess, std::io::Error> {
        let keep_daemon_alive = is_persistent_daemon_client(&request.program);
        let child = DefaultProcessLauncher.spawn(request)?;
        if !keep_daemon_alive {
            if let (Self::Embedded(Some(job)), Some(pid)) = (self, child.pid()) {
                job.assign_pid(pid);
            }
        }
        Ok(child)
    }

    fn exec(&self, request: LaunchRequest) -> std::io::Error {
        match self {
            Self::Standalone => DefaultProcessLauncher.exec(request),
            Self::Embedded(_) => std::io::Error::other(
                "Cannot replace the session worker. The exec target was not started; earlier commands may have run. Do not replay the whole script.",
            ),
        }
    }
}

#[derive(Clone, Default)]
struct CarryTaskSpawner;

impl TaskSpawner for CarryTaskSpawner {
    fn spawn<F>(&self, future: F) -> TaskHandle<F::Output>
    where
        F: std::future::Future + Send + 'static,
        F::Output: Send + 'static,
    {
        DefaultTaskSpawner.spawn(super::path_scope::carry_future(future))
    }

    fn spawn_blocking<F>(
        &self,
        future: F,
    ) -> impl std::future::Future<Output = TaskHandle<F::Output>> + Send + use<F>
    where
        F: std::future::Future + Send + 'static,
        F::Output: Send + Sync + 'static,
    {
        DefaultTaskSpawner.spawn_blocking(super::path_scope::carry_future(future))
    }
}

type BrushExtensions =
    ShellExtensionsImpl<DefaultErrorFormatter, JobProcessLauncher, CarryTaskSpawner>;

/// Result of executing a command via `brush-core`.
#[derive(Debug)]
pub struct BrushOutput {
    pub stdout: String,
    pub stderr: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub exit_code: i32,
    pub timed_out: bool,
    pub working_dir: PathBuf,
    pub duration_ms: u64,
}

struct BundledCoreutil {
    args: Vec<String>,
}

impl ParseArgs for BundledCoreutil {
    fn content(
        name: &str,
        _content_type: ContentType,
        _options: &ContentOptions,
    ) -> std::result::Result<String, brush_core::Error> {
        Ok(format!("{name}: bundled coreutils command"))
    }

    fn parse(invocation: Invocation<'_>) -> std::result::Result<Self, UsageError> {
        Ok(Self {
            args: invocation.args().iter().map(ToString::to_string).collect(),
        })
    }
}

impl<SE: brush_core::ShellExtensions> Builtin<SE> for BundledCoreutil {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: ExecutionContext<'_, SE>,
    ) -> std::result::Result<ExecutionResult, Self::Error> {
        let exe = std::env::current_exe()?;
        let mut launch_args = Vec::with_capacity(self.args.len() + 2);
        launch_args.push(APPLET_SUBCOMMAND.to_owned());
        launch_args.push(context.command_name.clone());
        launch_args.extend(self.args);

        let request = compose_launch_request(
            &context,
            &exe,
            &context.command_name,
            &launch_args,
            ProgramEnvironment::Command,
        );

        let mut child = context.shell.process_launcher().spawn(request)?;
        match child.wait().await? {
            ProcessWaitResult::Completed(res) => Ok(res),
            ProcessWaitResult::Stopped => Ok(ExecutionResult::new(148)),
        }
    }
}

/// Read-only in-process builtins (`dc-glob`, `dc-read`) that invoke
/// the engine's native `Glob`/`Read` implementations directly inside
/// `brush` so models can chain them with shell pipes and `&&`.
struct DcToolBuiltin {
    args: Vec<String>,
}

const DC_GLOB_USAGE: &str = "Usage: dc-glob <pattern> [pattern...] [--path <dir>]";
const DC_READ_USAGE: &str =
    "Usage: dc-read <file_path> [--offset <n>] [--limit <n>] [--pages <range>] [--allow-large] [--raw]";

/// Environment variable carrying trusted workspace roots into non-`brush`
/// `dcl tool` shims so external shells share the same read boundary.
pub const TOOL_ALLOWED_ROOTS_ENV: &str = "DEEPSEEK_CODE_TOOL_ALLOWED_ROOTS";

/// Whether the process's stdin is a pipe or regular file (as opposed to a TTY
/// or null device such as `NUL` / `/dev/null`).
fn process_stdin_is_piped() -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::io::{AsHandle, AsRawHandle};
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::Storage::FileSystem::{GetFileType, FILE_TYPE_DISK, FILE_TYPE_PIPE};
        let raw = std::io::stdin().as_handle().as_raw_handle();
        let file_type = unsafe { GetFileType(HANDLE(raw)) };
        file_type == FILE_TYPE_PIPE || file_type == FILE_TYPE_DISK
    }
    #[cfg(unix)]
    {
        rustix::fs::fstat(std::io::stdin())
            .map(|st| {
                let ft = rustix::fs::FileType::from_raw_mode(st.st_mode);
                matches!(ft, rustix::fs::FileType::Fifo | rustix::fs::FileType::RegularFile)
            })
            .unwrap_or(false)
    }
    #[cfg(not(any(windows, unix)))]
    {
        false
    }
}

/// Execute `dc-glob`, `dc-read`, or `rg` directly (also used by the public
/// `dcl tool <glob|read|rg>` CLI subcommand and non-`brush` PATH shims).
pub fn run_dc_tool_cli(tool: &str, args: &[String], cwd: &str) -> Result<(String, String, i32)> {
    match tool {
        "glob" | "dc-glob" => run_dc_glob(args, cwd),
        "read" | "dc-read" => run_dc_read(args, cwd),
        "rg" => Ok(super::brush_rg::run(
            args,
            cwd,
            process_stdin_is_piped(),
            || {
                let mut buf = Vec::new();
                std::io::stdin()
                    .take(CAPTURE_LIMIT as u64)
                    .read_to_end(&mut buf)
                    .map(|_| buf)
                    .map_err(|e| anyhow!("failed to read stdin: {e}"))
            },
        )),
        _ => Err(anyhow!("unknown built-in tool: {tool} (expected glob, read, or rg)")),
    }
}

/// Entrypoint for `dcl tool <glob|read|rg> [args...]`, writing stdout/stderr
/// and returning a POSIX exit code.
pub fn run_dc_tool_from_env(tool: &str, args: &[String]) -> i32 {
    let cwd = match std::env::current_dir() {
        Ok(dir) => dir.to_string_lossy().into_owned(),
        Err(err) => {
            eprintln!("dc-{tool}: cannot determine working directory: {err}");
            return 1;
        }
    };
    let roots: Vec<PathBuf> = std::env::var_os(TOOL_ALLOWED_ROOTS_ENV)
        .map(|raw| std::env::split_paths(&raw).collect())
        .unwrap_or_default();
    let outcome = if roots.is_empty() {
        run_dc_tool_cli(tool, args, &cwd)
    } else {
        super::path_scope::sync_scope_allowed(roots, || run_dc_tool_cli(tool, args, &cwd))
    };
    match outcome {
        Ok((stdout, stderr, code)) => {
            if !stdout.is_empty() {
                let _ = std::io::stdout().write_all(stdout.as_bytes());
                let _ = std::io::stdout().flush();
            }
            if !stderr.is_empty() {
                let _ = std::io::stderr().write_all(stderr.as_bytes());
                let _ = std::io::stderr().flush();
            }
            code.clamp(0, 255)
        }
        Err(error) => {
            eprintln!("dc-{tool}: {error}");
            1
        }
    }
}

/// Create or refresh lightweight `dc-glob`, `dc-read`, and `rg` PATH shims
/// under `<data_dir>/state/tool-shims/` forwarding to `<dcl> tool <name>` for
/// non-`brush` shells (bash, zsh, Git Bash, PowerShell, cmd).
pub fn ensure_non_brush_tool_shims(data_dir: &Path) -> Option<PathBuf> {
    if !internal_role_enabled() {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    let exe_str = exe.to_string_lossy().into_owned();
    let dir = data_dir.join("state").join("tool-shims");
    let marker = dir.join(".exe-path");
    let up_to_date = std::fs::read_to_string(&marker)
        .ok()
        .is_some_and(|saved| saved.trim() == exe_str)
        && dir.join("dc-read").exists()
        && dir.join("rg").exists()
        && !dir.join("dc-grep").exists()
        && (!cfg!(windows)
            || (dir.join("dc-read.cmd").exists()
                && dir.join("rg.cmd").exists()
                && !dir.join("dc-grep.cmd").exists()));
    if up_to_date {
        return Some(dir);
    }
    std::fs::create_dir_all(&dir).ok()?;
    let _ = std::fs::remove_file(dir.join("dc-grep"));
    let _ = std::fs::remove_file(dir.join("dc-grep.cmd"));
    let sh_exe = exe_str.replace('\\', "/").replace('\'', "'\"'\"'");
    for (shim, sub) in [("dc-glob", "glob"), ("dc-read", "read"), ("rg", "rg")] {
        let sh_path = dir.join(shim);
        let sh_body = format!("#!/bin/sh\nexec '{sh_exe}' tool {sub} \"$@\"\n");
        std::fs::write(&sh_path, sh_body).ok()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&sh_path, std::fs::Permissions::from_mode(0o755));
        }
        #[cfg(windows)]
        {
            let cmd_path = dir.join(format!("{shim}.cmd"));
            let cmd_body = format!("@echo off\r\n\"{exe_str}\" tool {sub} %*\r\n");
            std::fs::write(&cmd_path, cmd_body).ok()?;
        }
    }
    let _ = std::fs::write(&marker, format!("{exe_str}\n"));
    Some(dir)
}

const DC_TOOL_BUILTINS: [&str; 2] = ["dc-glob", "dc-read"];

impl ParseArgs for DcToolBuiltin {
    fn content(
        name: &str,
        _content_type: ContentType,
        _options: &ContentOptions,
    ) -> std::result::Result<String, brush_core::Error> {
        let usage = match name {
            "dc-glob" => DC_GLOB_USAGE,
            "dc-read" => DC_READ_USAGE,
            _ => "built-in read-only tool",
        };
        Ok(usage.to_owned())
    }

    fn parse(invocation: Invocation<'_>) -> std::result::Result<Self, UsageError> {
        Ok(Self {
            args: invocation.args().iter().map(ToString::to_string).collect(),
        })
    }
}

fn take_opt_value(args: &[String], index: &mut usize, flag: &str) -> Result<String> {
    if let Some((_, val)) = args[*index].split_once('=') {
        return Ok(val.to_owned());
    }
    let next = *index + 1;
    let Some(val) = args.get(next) else {
        return Err(anyhow!("missing value for {flag}"));
    };
    *index = next;
    Ok(val.clone())
}

fn parse_usize_opt(args: &[String], index: &mut usize, flag: &str) -> Result<usize> {
    let raw = take_opt_value(args, index, flag)?;
    raw.parse::<usize>()
        .map_err(|_| anyhow!("invalid integer for {flag}: {raw}"))
}

fn run_dc_glob(args: &[String], cwd: &str) -> Result<(String, String, i32)> {
    if args.iter().any(|a| matches!(a.as_str(), "-h" | "--help")) {
        return Ok((format!("{DC_GLOB_USAGE}\n"), String::new(), 0));
    }
    let mut patterns = Vec::new();
    let mut path: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            patterns.extend(args[i + 1..].iter().cloned());
            break;
        } else if arg == "--path" || arg == "-p" || arg.starts_with("--path=") {
            path = Some(take_opt_value(args, &mut i, "--path")?);
        } else if arg.starts_with('-') {
            return Err(anyhow!("unknown option: {arg}\n{DC_GLOB_USAGE}"));
        } else {
            patterns.push(arg.to_owned());
        }
        i += 1;
    }
    if patterns.is_empty() {
        return Err(anyhow!("pattern required\n{DC_GLOB_USAGE}"));
    }
    let mut input = serde_json::Map::new();
    if patterns.len() == 1 {
        input.insert("pattern".into(), serde_json::json!(patterns[0]));
    } else {
        input.insert("patterns".into(), serde_json::json!(patterns));
    }
    if let Some(dir) = path {
        input.insert("path".into(), serde_json::json!(dir));
    }
    let result = super::search::glob(serde_json::Value::Object(input), cwd)?;
    let mut stdout = String::new();
    if let Some(files) = result.get("files").and_then(serde_json::Value::as_array) {
        for file in files.iter().filter_map(serde_json::Value::as_str) {
            stdout.push_str(file);
            stdout.push('\n');
        }
    }
    let mut stderr = String::new();
    if result.get("truncated").and_then(serde_json::Value::as_bool) == Some(true) {
        if let Some(count) = result.get("count").and_then(serde_json::Value::as_u64) {
            stderr.push_str(&format!(
                "dc-glob: truncated to first {count} matches; narrow the pattern or --path\n"
            ));
        }
    }
    Ok((stdout, stderr, 0))
}

fn run_dc_read(args: &[String], cwd: &str) -> Result<(String, String, i32)> {
    if args.iter().any(|a| matches!(a.as_str(), "-h" | "--help")) {
        return Ok((format!("{DC_READ_USAGE}\n"), String::new(), 0));
    }
    let mut file_path: Option<String> = None;
    let mut input = serde_json::Map::new();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            if let Some(path) = args.get(i + 1) {
                file_path = Some(path.clone());
            }
            break;
        } else if arg == "--offset" || arg.starts_with("--offset=") {
            input.insert(
                "offset".into(),
                serde_json::json!(parse_usize_opt(args, &mut i, "--offset")?),
            );
        } else if arg == "--limit" || arg.starts_with("--limit=") {
            input.insert(
                "limit".into(),
                serde_json::json!(parse_usize_opt(args, &mut i, "--limit")?),
            );
        } else if arg == "--pages" || arg.starts_with("--pages=") {
            input.insert(
                "pages".into(),
                serde_json::json!(take_opt_value(args, &mut i, "--pages")?),
            );
        } else if arg == "--allow-large" {
            input.insert("allow_large".into(), serde_json::json!(true));
        } else if arg == "--raw" {
            input.insert("raw".into(), serde_json::json!(true));
        } else if arg.starts_with('-') {
            return Err(anyhow!("unknown option: {arg}\n{DC_READ_USAGE}"));
        } else if file_path.is_none() {
            file_path = Some(arg.to_owned());
        } else {
            return Err(anyhow!("unexpected extra argument: {arg}\n{DC_READ_USAGE}"));
        }
        i += 1;
    }
    let Some(path) = file_path else {
        return Err(anyhow!("file_path required\n{DC_READ_USAGE}"));
    };
    input.insert("file_path".into(), serde_json::json!(path));
    let result = super::read::execute(serde_json::Value::Object(input), cwd)?;
    if result.get("__image").is_some() {
        return Err(anyhow!(
            "image files cannot be rendered as shell stdout; use the native Read tool instead"
        ));
    }
    let mut stdout = result
        .get("content")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if !stdout.is_empty() && !stdout.ends_with('\n') {
        stdout.push('\n');
    }
    let mut stderr = String::new();
    if let Some(warning) = result.get("warning").and_then(serde_json::Value::as_str) {
        stderr.push_str(warning);
        if !stderr.ends_with('\n') {
            stderr.push('\n');
        }
    }
    Ok((stdout, stderr, 0))
}

impl<SE: brush_core::ShellExtensions> Builtin<SE> for DcToolBuiltin {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: ExecutionContext<'_, SE>,
    ) -> std::result::Result<ExecutionResult, Self::Error> {
        let name = context.command_name.clone();
        let cwd = context.shell.working_dir().to_string_lossy().into_owned();
        let outcome = match name.as_str() {
            "dc-glob" => run_dc_glob(&self.args, &cwd),
            "dc-read" => run_dc_read(&self.args, &cwd),
            _ => Err(anyhow!("unknown built-in tool: {name}")),
        };
        match outcome {
            Ok((stdout, stderr, code)) => {
                if !stdout.is_empty() {
                    let _ = context.stdout().write_all(stdout.as_bytes());
                }
                if !stderr.is_empty() {
                    let _ = context.stderr().write_all(stderr.as_bytes());
                }
                Ok(ExecutionResult::new(code.clamp(0, 255) as u8))
            }
            Err(error) => {
                let _ = writeln!(context.stderr(), "{name}: {error}");
                Ok(ExecutionResult::new(1))
            }
        }
    }
}

/// In-process ripgrep (`rg`) builtin for `brush`, backed by `grep-regex`,
/// `grep-searcher`, `grep-printer`, and `ignore`.
struct RgBuiltin {
    args: Vec<String>,
}

impl ParseArgs for RgBuiltin {
    fn content(
        _name: &str,
        _content_type: ContentType,
        _options: &ContentOptions,
    ) -> std::result::Result<String, brush_core::Error> {
        Ok(super::brush_rg::USAGE.to_owned())
    }

    fn parse(invocation: Invocation<'_>) -> std::result::Result<Self, UsageError> {
        Ok(Self {
            args: invocation.args().iter().map(ToString::to_string).collect(),
        })
    }
}

impl<SE: brush_core::ShellExtensions> Builtin<SE> for RgBuiltin {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: ExecutionContext<'_, SE>,
    ) -> std::result::Result<ExecutionResult, Self::Error> {
        let cwd = context.shell.working_dir().to_string_lossy().into_owned();
        let stdin_is_piped = match context.try_fd(OpenFiles::STDIN_FD) {
            Some(OpenFile::PipeReader(_)) => true,
            Some(OpenFile::File(f)) => f.metadata().map(|m| m.is_file()).unwrap_or(false),
            _ => false,
        };
        let (stdout, stderr, code) = super::brush_rg::run(&self.args, &cwd, stdin_is_piped, || {
            let mut buf = Vec::new();
            context
                .stdin()
                .take(CAPTURE_LIMIT as u64)
                .read_to_end(&mut buf)
                .map(|_| buf)
                .map_err(|e| anyhow!("failed to read stdin: {e}"))
        });
        if !stdout.is_empty() {
            let _ = context.stdout().write_all(stdout.as_bytes());
        }
        if !stderr.is_empty() {
            let _ = context.stderr().write_all(stderr.as_bytes());
        }
        Ok(ExecutionResult::new(code.clamp(0, 255) as u8))
    }
}

/// In-process `brush` builtin exposing active `mcp__<server>__<tool>` tools as
/// `<server>__<tool>` commands so models can chain multiple MCP calls with
/// shell pipes, variables, and `&&`.
struct McpToolBuiltin {
    args: Vec<String>,
}

impl ParseArgs for McpToolBuiltin {
    fn content(
        name: &str,
        _content_type: ContentType,
        _options: &ContentOptions,
    ) -> std::result::Result<String, brush_core::Error> {
        if let Some(ctx) = super::brush_mcp::current() {
            if let Some(tool) = ctx.tools.get(name) {
                return Ok(super::brush_mcp::format_usage(name, tool));
            }
        }
        Ok(format!("{name}: MCP tool command"))
    }

    fn parse(invocation: Invocation<'_>) -> std::result::Result<Self, UsageError> {
        Ok(Self {
            args: invocation.args().iter().map(ToString::to_string).collect(),
        })
    }
}

fn mcp_args_need_stdin(args: &[String]) -> bool {
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            break;
        }
        if matches!(arg, "--stdin" | "-" | "--json=-") {
            return true;
        }
        if arg == "--json" && args.get(i + 1).map(String::as_str) == Some("-") {
            return true;
        }
        i += 1;
    }
    false
}

impl<SE: brush_core::ShellExtensions> Builtin<SE> for McpToolBuiltin {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: ExecutionContext<'_, SE>,
    ) -> std::result::Result<ExecutionResult, Self::Error> {
        let name = context.command_name.clone();
        let stdin_payload = if mcp_args_need_stdin(&self.args) {
            let mut buf = Vec::new();
            let read_res = context
                .stdin()
                .take(CAPTURE_LIMIT as u64)
                .read_to_end(&mut buf)
                .map(|_| String::from_utf8_lossy(&buf).into_owned())
                .map_err(|e| anyhow!("failed to read stdin: {e}"));
            Some(read_res)
        } else {
            None
        };
        let (stdout, stderr, code) = super::brush_mcp::execute_mcp_builtin(&name, &self.args, move || {
            stdin_payload.unwrap_or_else(|| Ok(String::new()))
        })
        .await;
        if !stdout.is_empty() {
            let _ = context.stdout().write_all(stdout.as_bytes());
        }
        if !stderr.is_empty() {
            let _ = context.stderr().write_all(stderr.as_bytes());
        }
        Ok(ExecutionResult::new(code.clamp(0, 255) as u8))
    }
}

/// In-process `brush` builtin for the session todo list (`dc-todo-read`,
/// `dc-todo-write`), backed by the same store as `TodoRead`/`TodoWrite`.
struct DcTodoBuiltin {
    args: Vec<String>,
}

impl ParseArgs for DcTodoBuiltin {
    fn content(
        name: &str,
        _content_type: ContentType,
        _options: &ContentOptions,
    ) -> std::result::Result<String, brush_core::Error> {
        Ok(match name {
            super::brush_todo::READ_COMMAND => super::brush_todo::READ_USAGE,
            _ => super::brush_todo::WRITE_USAGE,
        }
        .to_owned())
    }

    fn parse(invocation: Invocation<'_>) -> std::result::Result<Self, UsageError> {
        Ok(Self {
            args: invocation.args().iter().map(ToString::to_string).collect(),
        })
    }
}

impl<SE: brush_core::ShellExtensions> Builtin<SE> for DcTodoBuiltin {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: ExecutionContext<'_, SE>,
    ) -> std::result::Result<ExecutionResult, Self::Error> {
        let name = context.command_name.clone();
        let (stdout, stderr, code) = super::brush_todo::run(&name, &self.args, || {
            let mut buf = Vec::new();
            context
                .stdin()
                .take(CAPTURE_LIMIT as u64)
                .read_to_end(&mut buf)
                .map(|_| String::from_utf8_lossy(&buf).into_owned())
                .map_err(|e| anyhow!("failed to read stdin: {e}"))
        });
        if !stdout.is_empty() {
            let _ = context.stdout().write_all(stdout.as_bytes());
        }
        if !stderr.is_empty() {
            let _ = context.stderr().write_all(stderr.as_bytes());
        }
        Ok(ExecutionResult::new(code.clamp(0, 255) as u8))
    }
}

fn mcp_command_names_for_shell(
    existing: &std::collections::HashMap<String, Registration<BrushExtensions>>,
    bundled: &[String],
) -> Vec<String> {
    let Some(ctx) = super::brush_mcp::current() else {
        return Vec::new();
    };
    ctx.command_names()
        .into_iter()
        .filter(|name| {
            !existing.contains_key(name)
                && !bundled.iter().any(|b| b == name)
                && !DC_TOOL_BUILTINS.contains(&name.as_str())
                && name != super::brush_rg::COMMAND
                && !super::brush_todo::COMMANDS.contains(&name.as_str())
        })
        .collect()
}

const CAPTURE_LIMIT: usize = 1024 * 1024;
const CAPTURE_MARKER: &[u8] = b"\n... (capture truncated; middle omitted) ...\n";

fn read_bounded(
    mut reader: std::io::PipeReader,
    log_path: Option<PathBuf>,
    spill: super::bash_spill::Writer,
) -> (Vec<u8>, bool) {
    let mut log_file = log_path.and_then(|p| std::fs::File::create(p).ok());
    let mut head = Vec::new();
    let mut tail = std::collections::VecDeque::new();
    let mut total = 0usize;
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let slice = &buf[..n];
                spill.push(slice);
                let keep = n.min(CAPTURE_LIMIT.saturating_sub(total));
                total += n;
                if let Some(file) = log_file.as_mut() {
                    if keep > 0 {
                        let _ = file.write_all(&slice[..keep]);
                    }
                }
                let head_take = n.min((CAPTURE_LIMIT / 2).saturating_sub(head.len()));
                head.extend_from_slice(&slice[..head_take]);
                let tail_cap = CAPTURE_LIMIT - CAPTURE_LIMIT / 2;
                let rest = &slice[head_take.max(n.saturating_sub(tail_cap))..];
                let drop_n = (tail.len() + rest.len()).saturating_sub(tail_cap);
                tail.drain(..drop_n.min(tail.len()));
                tail.extend(rest.iter().copied());
            }
            Err(_) => break,
        }
    }
    let overflowed = total > CAPTURE_LIMIT;
    let mut out = head;
    if overflowed {
        out.extend_from_slice(CAPTURE_MARKER);
    }
    out.extend(tail);
    (out, overflowed)
}

fn format_stream(bytes: &[u8], overflowed: bool) -> (String, bool) {
    let text = String::from_utf8_lossy(bytes);
    let (preview, kept) = crate::performance::preview_with_ranges(&text, super::max_output_bytes());
    let truncated = overflowed || text.len() > kept.kept();
    (preview, truncated)
}

/// Execute a Bash command in-process using `brush-core` with a dedicated Job Object.
pub async fn execute(
    command: &str,
    cwd: &Path,
    timeout: Duration,
    env_script: Option<&str>,
) -> Result<BrushOutput> {
    let command = command.to_owned();
    let cwd = cwd.to_path_buf();
    let env_script = env_script.map(str::to_owned);
    let job = BrushJob::new();
    let writers = super::bash_spill::writers();
    let task = tokio::spawn(super::path_scope::carry_future({
        let job = job.clone();
        async move {
            execute_inner(
                &command,
                &cwd,
                Some(timeout),
                env_script.as_deref(),
                None,
                None,
                job,
                writers,
            )
            .await
        }
    }));
    // A spawned task outlives its JoinHandle, so a cancelled caller (an aborted
    // turn) would leave the script running. Stop it and its children instead.
    let mut guard = StopBrushOnDrop {
        task: Some(task.abort_handle()),
        job,
    };
    let result = task.await;
    guard.task = None;
    result.map_err(|e| anyhow!("brush task failed: {e}"))?
}

/// Aborts an in-process `brush` run and kills the processes it started when
/// the caller is dropped before the run finishes.
struct StopBrushOnDrop {
    task: Option<tokio::task::AbortHandle>,
    job: Option<Arc<BrushJob>>,
}

impl Drop for StopBrushOnDrop {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
            if let Some(job) = &self.job {
                job.terminate();
            }
        }
    }
}

/// Handle to an in-process background `brush` OS thread and its dedicated Job Object.
pub(crate) struct BackgroundBrush {
    pub(crate) job: Option<Arc<BrushJob>>,
    pub(crate) rx: tokio::sync::oneshot::Receiver<Result<BrushOutput>>,
}

impl BackgroundBrush {
    /// Terminate every external child process spawned by this background `brush` thread.
    pub(crate) fn terminate(&self) {
        if let Some(job) = &self.job {
            job.terminate();
        }
    }
}

async fn build_brush_shell(
    cwd: PathBuf,
    launcher: JobProcessLauncher,
    pipefail: bool,
) -> Result<Shell<BrushExtensions>> {
    let standalone = matches!(launcher, JobProcessLauncher::Standalone);
    let mut builder = Shell::builder_with_extensions::<BrushExtensions>()
        .shell_name("brush".to_string())
        .process_launcher(launcher)
        .profile(ProfileLoadBehavior::Skip)
        .rc(RcLoadBehavior::Skip)
        .working_dir(cwd)
        .default_builtins(brush_builtins::BuiltinSet::BashMode);
    if pipefail {
        builder = builder.enable_option("pipefail");
    }
    let existing = brush_builtins::default_builtins::<BrushExtensions>(
        brush_builtins::BuiltinSet::BashMode,
    );
    if !standalone {
        builder = builder.builtin(
            "exec",
            Registration::of::<managed_exec::ManagedExec>().special(),
        );
    }
    let bundled = if standalone || BUNDLED_COREUTILS_ENABLED.load(Ordering::Acquire) {
        let names = bundled_utility_names();
        for name in &names {
            if !existing.contains_key(name) {
                builder = builder.builtin(name.clone(), Registration::of::<BundledCoreutil>());
            }
        }
        names
    } else {
        Vec::new()
    };
    for name in DC_TOOL_BUILTINS {
        builder = builder.builtin(name, Registration::of::<DcToolBuiltin>());
    }
    builder = builder.builtin(super::brush_rg::COMMAND, Registration::of::<RgBuiltin>());
    // Only a shell running for a session has a todo list to read or replace.
    if super::brush_todo::current().is_some() {
        for name in super::brush_todo::COMMANDS {
            builder = builder.builtin(name, Registration::of::<DcTodoBuiltin>());
        }
    }
    for name in mcp_command_names_for_shell(&existing, &bundled) {
        builder = builder.builtin(name, Registration::of::<McpToolBuiltin>());
    }
    let mut shell = builder
        .build()
        .await
        .map_err(|e| anyhow!("Failed to initialize brush shell: {e}"))?;
    if !standalone {
        // Brush imports the host environment in-process; external shells are
        // already scrubbed on their Command before spawn.
        for key in crate::services::background_sessions::INTERNAL_ENV {
            shell.env_mut().unset(key)?;
        }
    }
    for key in [
        super::brush_mcp::BRUSH_MCP_ADDR_ENV,
        super::brush_mcp::BRUSH_MCP_TOKEN_ENV,
        super::brush_todo::ROOT_ENV,
        super::brush_todo::SESSION_ENV,
        "DEEPSEEK_CODE_WORKER_TOKEN",
        "DEEPSEEK_CODE_WORKER_URL",
        "DEEPSEEK_CODE_BRIDGE_TOKEN",
    ] {
        let _ = shell.env_mut().unset(key);
    }
    Ok(shell)
}

/// Spawn a dedicated internal OS thread running `brush-core` with its own Job Object,
/// teeing stdout/stderr live into `logs`.
pub(crate) fn spawn_background_thread(
    command: String,
    cwd: PathBuf,
    timeout: Option<Duration>,
    env_script: Option<String>,
    logs: (PathBuf, PathBuf),
    stdin_file: Option<std::fs::File>,
) -> Result<BackgroundBrush> {
    let job = BrushJob::new();
    let job_for_thread = job.clone();
    let mcp_ctx = super::brush_mcp::current();
    let todo_ctx = super::brush_todo::task_context();
    let permissions = super::path_scope::permission_manager();
    let allowed_roots = super::path_scope::allowed_roots();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let writers = super::bash_spill::writers();
    std::thread::Builder::new()
        .name("dcl-brush-bg".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            let outcome = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt.block_on(super::path_scope::scope(
                    allowed_roots,
                    super::path_scope::with_permissions(
                        permissions,
                        super::brush_mcp::scope(
                            mcp_ctx,
                            super::brush_todo::scope(
                                todo_ctx,
                                execute_inner(
                                    &command,
                                    &cwd,
                                    timeout,
                                    env_script.as_deref(),
                                    Some(logs),
                                    stdin_file,
                                    job_for_thread,
                                    writers,
                                ),
                            ),
                        ),
                    ),
                )),
                Err(err) => Err(anyhow!("Failed to start brush background runtime: {err}")),
            };
            let _ = tx.send(outcome);
        })
        .map_err(|e| anyhow!("Failed to spawn brush background thread: {e}"))?;
    Ok(BackgroundBrush { job, rx })
}

/// Handle to an in-process `Monitor` `brush` OS thread with streaming pipes
/// and a dedicated Job Object.
pub(crate) struct MonitorBrush {
    pub(crate) job: Option<Arc<BrushJob>>,
    pub(crate) stdout: std::io::PipeReader,
    pub(crate) stderr: std::io::PipeReader,
    pub(crate) exit_rx: tokio::sync::oneshot::Receiver<i32>,
    /// Ends the script itself: killing its processes alone leaves a shell
    /// loop such as `while true; do sleep 1; done` running in the thread.
    /// Dropping it cancels too.
    pub(crate) cancel: tokio::sync::oneshot::Sender<()>,
}

/// Spawn a dedicated internal OS thread running `brush-core` with its own Job Object,
/// returning live `stdout`/`stderr` pipes for `Monitor` line-by-line streaming.
pub(crate) fn spawn_monitor_thread(
    command: String,
    cwd: PathBuf,
    env_script: Option<String>,
) -> Result<MonitorBrush> {
    let (stdout_reader, stdout_writer) =
        std::io::pipe().map_err(|e| anyhow!("Cannot create brush monitor stdout pipe: {e}"))?;
    let (stderr_reader, stderr_writer) =
        std::io::pipe().map_err(|e| anyhow!("Cannot create brush monitor stderr pipe: {e}"))?;
    let stdin_open =
        openfiles::null().map_err(|e| anyhow!("Cannot open null stdin for brush monitor: {e}"))?;
    let job = BrushJob::new();
    let job_for_thread = job.clone();
    let mcp_ctx = super::brush_mcp::current();
    let todo_ctx = super::brush_todo::task_context();
    let permissions = super::path_scope::permission_manager();
    let (exit_tx, exit_rx) = tokio::sync::oneshot::channel();
    let (cancel, cancelled) = tokio::sync::oneshot::channel::<()>();
    let script = match env_script {
        Some(env_script) => format!(
            "{{\n{env_script}\n}} && eval '{}'",
            command.replace('\'', "'\"'\"'")
        ),
        None => command,
    };

    std::thread::Builder::new()
        .name("dcl-brush-mon".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            let code = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt.block_on(super::path_scope::with_permissions(
                    permissions,
                    super::brush_mcp::scope(mcp_ctx, super::brush_todo::scope(todo_ctx, async move {
                    let launcher = JobProcessLauncher::Embedded(job_for_thread);
                    let mut shell = match build_brush_shell(cwd, launcher, true).await {
                        Ok(s) => s,
                        Err(err) => {
                            let mut w = stderr_writer;
                            let _ = writeln!(w, "Failed to initialize brush monitor: {err}");
                            return 1;
                        }
                    };
                    let files: Vec<(ShellFd, OpenFile)> = vec![
                        (OpenFiles::STDIN_FD, stdin_open),
                        (OpenFiles::STDOUT_FD, OpenFile::from(stdout_writer)),
                        (OpenFiles::STDERR_FD, OpenFile::from(stderr_writer)),
                    ];
                    shell.open_files_mut().update_from(files.into_iter());
                    let result = tokio::select! {
                        result = shell.run_dash_c_command(script) => result,
                        // 128 + SIGTERM, as a stopped external shell reports.
                        _ = cancelled => return 143,
                    };
                    match result {
                        Ok(res) => u8::from(res.exit_code) as i32,
                        Err(err) => {
                            if let Some(mut err_out) = shell.open_files().try_stderr().cloned() {
                                let _ = writeln!(err_out, "brush monitor error: {err}");
                            }
                            1
                        }
                    }
                })),
                )),
                Err(err) => {
                    let mut w = stderr_writer;
                    let _ = writeln!(w, "Failed to start brush monitor runtime: {err}");
                    1
                }
            };
            let _ = exit_tx.send(code);
        })
        .map_err(|e| anyhow!("Failed to spawn brush monitor thread: {e}"))?;

    Ok(MonitorBrush {
        job,
        stdout: stdout_reader,
        stderr: stderr_reader,
        exit_rx,
        cancel,
    })
}

async fn execute_inner(
    command: &str,
    cwd: &Path,
    timeout: Option<Duration>,
    env_script: Option<&str>,
    logs: Option<(PathBuf, PathBuf)>,
    stdin_file: Option<std::fs::File>,
    job: Option<Arc<BrushJob>>,
    [out_spill, err_spill]: [super::bash_spill::Writer; 2],
) -> Result<BrushOutput> {
    let started = Instant::now();
    let script = match env_script {
        Some(env_script) => format!(
            "{{\n{env_script}\n}} && eval '{}'",
            command.replace('\'', "'\"'\"'")
        ),
        None => command.to_owned(),
    };

    let (stdout_reader, stdout_writer) =
        std::io::pipe().map_err(|e| anyhow!("Cannot create brush stdout pipe: {e}"))?;
    let (stderr_reader, stderr_writer) =
        std::io::pipe().map_err(|e| anyhow!("Cannot create brush stderr pipe: {e}"))?;
    let stdin_open = match stdin_file {
        Some(file) => OpenFile::from(file),
        None => openfiles::null().map_err(|e| anyhow!("Cannot open null stdin for brush: {e}"))?,
    };

    let (stdout_log, stderr_log) = match logs {
        Some((out, err)) => (Some(out), Some(err)),
        None => (None, None),
    };
    let stdout_task =
        tokio::task::spawn_blocking(move || read_bounded(stdout_reader, stdout_log, out_spill));
    let stderr_task =
        tokio::task::spawn_blocking(move || read_bounded(stderr_reader, stderr_log, err_spill));

    let launcher = JobProcessLauncher::Embedded(job.clone());
    let mut shell = build_brush_shell(cwd.to_path_buf(), launcher, true).await?;

    let files: Vec<(ShellFd, OpenFile)> = vec![
        (OpenFiles::STDIN_FD, stdin_open),
        (OpenFiles::STDOUT_FD, OpenFile::from(stdout_writer)),
        (OpenFiles::STDERR_FD, OpenFile::from(stderr_writer)),
    ];
    shell.open_files_mut().update_from(files.into_iter());

    let run_result = match timeout {
        Some(limit) => tokio::time::timeout(limit, shell.run_dash_c_command(script))
            .await
            .map(Some)
            .unwrap_or(None),
        None => Some(shell.run_dash_c_command(script).await),
    };
    // `exit` (or `exec`) ends the shell before an external shell's trailing
    // `pwd` would run, so the caller keeps the directory it started in.
    let exited = matches!(&run_result, Some(Ok(result)) if result.is_exit());
    let working_dir = if exited {
        cwd.to_path_buf()
    } else {
        shell.working_dir().to_path_buf()
    };

    let (exit_code, timed_out) = match run_result {
        Some(Ok(exec_res)) => (u8::from(exec_res.exit_code) as i32, false),
        Some(Err(err)) => {
            let mut err_out = shell.open_files().try_stderr().cloned();
            if let Some(ref mut w) = err_out {
                let _ = writeln!(w, "brush error: {err}");
            }
            (1, false)
        }
        None => {
            if let Some(job) = &job {
                job.terminate();
            }
            (124, true)
        }
    };

    // Drop the shell to close write ends of pipes so reader tasks finish cleanly.
    drop(shell);

    let (stdout_bytes, stdout_over) = stdout_task.await.unwrap_or_default();
    let (stderr_bytes, stderr_over) = stderr_task.await.unwrap_or_default();
    let (stdout, stdout_truncated) = format_stream(&stdout_bytes, stdout_over);
    let (mut stderr, stderr_truncated) = format_stream(&stderr_bytes, stderr_over);
    if timed_out {
        if !stderr.is_empty() && !stderr.ends_with('\n') {
            stderr.push('\n');
        }
        if let Some(limit) = timeout {
            stderr.push_str(&format!(
                "Command timed out after {}ms",
                limit.as_millis()
            ));
        }
    }

    Ok(BrushOutput {
        stdout,
        stderr,
        stdout_truncated,
        stderr_truncated,
        exit_code,
        timed_out,
        working_dir,
        duration_ms: started.elapsed().as_millis() as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn brush_core_runs_scripts_pipes_and_tracks_working_dir() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub dir");
        std::fs::create_dir(&sub).unwrap();

        let out = execute(
            "echo \"name=$0\"; x=hello; if [ \"$x\" = hello ]; then echo \"ok:$x\"; fi; cd 'sub dir'; pwd",
            dir.path(),
            Duration::from_secs(10),
            None,
        )
        .await
        .unwrap();

        assert_eq!(out.exit_code, 0, "stderr={}", out.stderr);
        assert!(!out.timed_out);
        assert!(out.stdout.contains("name=brush"), "stdout={}", out.stdout);
        assert!(out.stdout.contains("ok:hello"), "stdout={}", out.stdout);
        assert!(
            out.working_dir.ends_with("sub dir"),
            "working_dir={:?}",
            out.working_dir
        );
    }

    #[tokio::test]
    async fn brush_core_preserves_nonzero_exit_code_and_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let out = execute(
            "echo err_msg >&2; exit 7",
            dir.path(),
            Duration::from_secs(10),
            None,
        )
        .await
        .unwrap();

        assert_eq!(out.exit_code, 7);
        assert!(out.stderr.contains("err_msg"), "stderr={}", out.stderr);
    }

    // The shell lives in the host process: a real execve would replace the
    // whole process (dcl, or the test binary) and exit it silently.
    #[tokio::test]
    async fn exec_in_a_script_runs_its_command_and_ends_only_the_shell() {
        let dir = tempfile::tempdir().unwrap();
        let run = |script: &'static str| {
            let cwd = dir.path().to_path_buf();
            async move {
                execute(script, &cwd, Duration::from_secs(10), None)
                    .await
                    .unwrap()
            }
        };
        let out = run("echo before; exec sh -c 'echo inside; exit 3'; echo after").await;
        assert_eq!(out.exit_code, 3);
        assert!(
            out.stdout.contains("before\ninside"),
            "stdout={}",
            out.stdout
        );
        assert!(!out.stdout.contains("after"), "stdout={}", out.stdout);

        let out = run("exec -- echo dashed").await;
        assert_eq!((out.exit_code, out.stdout.trim()), (0, "dashed"));

        let out = run("exec 2>&1; echo redirected >&2; echo kept").await;
        assert!(out.stdout.contains("redirected"), "stdout={}", out.stdout);
        assert!(out.stdout.contains("kept"), "stdout={}", out.stdout);

        let out = run("(exec echo sub); echo parent").await;
        assert!(out.stdout.contains("sub\nparent"), "stdout={}", out.stdout);
    }

    #[tokio::test]
    async fn brush_background_thread_writes_logs_and_finishes() {
        let dir = tempfile::tempdir().unwrap();
        let out_log = dir.path().join("stdout.log");
        let err_log = dir.path().join("stderr.log");
        let bg = spawn_background_thread(
            "echo bg_hello; echo bg_err >&2".into(),
            dir.path().to_path_buf(),
            Some(Duration::from_secs(10)),
            None,
            (out_log.clone(), err_log.clone()),
            None,
        )
        .unwrap();
        let out = bg.rx.await.unwrap().unwrap();
        assert_eq!(out.exit_code, 0);
        assert!(out.stdout.contains("bg_hello"));
        assert!(out.stderr.contains("bg_err"));
        assert!(std::fs::read_to_string(&out_log).unwrap().contains("bg_hello"));
        assert!(std::fs::read_to_string(&err_log).unwrap().contains("bg_err"));
    }

    #[tokio::test]
    async fn brush_dc_builtins_chain_glob_rg_and_read_with_live_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("pkg");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("alpha.rs"), "fn alpha() {}\nlet marker = 42;\n").unwrap();
        std::fs::write(sub.join("beta.txt"), "hello world\n").unwrap();

        let script = r#"
cd pkg
dc-glob "*.rs"
echo "---"
rg -i "MARKER" --glob "*.rs"
echo "---"
dc-read alpha.rs --offset 2 --limit 1
"#;
        let out = execute(script, dir.path(), Duration::from_secs(10), None)
            .await
            .unwrap();
        assert_eq!(out.exit_code, 0, "stderr={}", out.stderr);
        assert!(out.stdout.contains("alpha.rs"), "stdout={}", out.stdout);
        assert!(out.stdout.contains("let marker = 42;"), "stdout={}", out.stdout);
        assert!(out.stdout.contains("2\tlet marker = 42;"), "stdout={}", out.stdout);

        // No match exits 1 (standard ripgrep convention for `&&` / `||` chaining).
        let miss = execute(
            "rg 'NEVER_MATCHES_12345' pkg",
            dir.path(),
            Duration::from_secs(10),
            None,
        )
        .await
        .unwrap();
        assert_eq!(miss.exit_code, 1, "stdout={} stderr={}", miss.stdout, miss.stderr);

        // Standard rg options and stdin piping.
        std::fs::write(sub.join("gamma.ts"), "notice\na||b\n").unwrap();
        for (command, expected) in [
            (r#"rg -n "marker|notice" pkg --glob "*.rs" --glob "*.ts""#, &["marker", "notice"][..]),
            (r#"rg "hello" . -g "*.txt" -l"#, &["beta.txt"]),
            (r#"rg -C1 "mark(er|et)" pkg"#, &["fn alpha", "marker"]),
            (r#"rg -F "a||b" pkg"#, &["a||b"]),
            (r#"rg -e hello -e notice pkg"#, &["hello", "notice"]),
            (r#"rg -v "alpha" pkg/alpha.rs"#, &["let marker = 42;"]),
            (r#"printf "line1\nfind-me\n" | rg "find-me""#, &["2:find-me"]),
        ] {
            let out = execute(command, dir.path(), Duration::from_secs(10), None).await.unwrap();
            assert_eq!(out.exit_code, 0, "{command}: {}", out.stderr);
            for text in expected {
                assert!(out.stdout.contains(text), "{command}: {}", out.stdout);
            }
        }
        for command in [
            r#"rg -w "mark" pkg"#,
            r#"rg "hello" . -g "!pkg/**""#,
        ] {
            let out = execute(command, dir.path(), Duration::from_secs(10), None).await.unwrap();
            assert_eq!((out.exit_code, out.stdout.as_str()), (1, ""), "{command}: {}", out.stderr);
        }

        // Multiple positional paths (file + directory) are supported.
        let other = dir.path().join("vite.config.ts");
        std::fs::write(&other, "export default { marker: 'from-vite' };\n").unwrap();
        let multi = execute(
            "rg -i 'marker' vite.config.ts pkg",
            dir.path(),
            Duration::from_secs(10),
            None,
        )
        .await
        .unwrap();
        assert_eq!(multi.exit_code, 0, "stderr={}", multi.stderr);
        assert!(multi.stdout.contains("from-vite"), "stdout={}", multi.stdout);
        assert!(multi.stdout.contains("let marker = 42;"), "stdout={}", multi.stdout);

        let multi_miss = execute(
            "rg 'NEVER_MATCHES_12345' vite.config.ts pkg",
            dir.path(),
            Duration::from_secs(10),
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            multi_miss.exit_code, 1,
            "stdout={} stderr={}",
            multi_miss.stdout, multi_miss.stderr
        );

        // `dc-grep` is no longer a registered builtin.
        let removed = execute("type -t dc-grep", dir.path(), Duration::from_secs(10), None)
            .await
            .unwrap();
        assert_ne!(removed.stdout.trim(), "builtin");
    }

    #[tokio::test]
    async fn brush_mcp_builtins_chain_multiple_mcp_calls_and_enforce_permissions() {
        use crate::mcp::sdk::{Host as SdkHost, Runtime as SdkRuntime};
        use crate::mcp::{McpServerManager, McpToolRegistry};
        use crate::permissions::{AuditLogger, PermissionManager, PermissionMode};
        use crate::tools::{brush_mcp, path_scope};
        use serde_json::{json, Value};
        use std::future::Future;
        use std::pin::Pin;
        use std::sync::Mutex;

        #[derive(Default)]
        struct MobileMcpFixture {
            recorded: Mutex<Vec<(String, Value)>>,
        }

        impl SdkHost for MobileMcpFixture {
            fn exchange<'a>(
                &'a self,
                _server: &'a str,
                message: Value,
            ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + 'a>> {
                Box::pin(async move {
                    let method = message["method"].as_str().unwrap_or_default();
                    let result = match method {
                        "initialize" => json!({
                            "protocolVersion": "2024-11-05",
                            "capabilities": { "tools": {} },
                            "serverInfo": { "name": "mobile-mcp", "version": "1.0.0" }
                        }),
                        "notifications/initialized" => return Ok(Value::Null),
                        "tools/list" => json!({
                            "tools": [
                                {
                                    "name": "mobile_list_available_devices",
                                    "description": "List available mobile devices.",
                                    "inputSchema": { "type": "object", "properties": {} },
                                    "annotations": { "readOnlyHint": true }
                                },
                                {
                                    "name": "mobile_click_on_screen_at_coordinates",
                                    "description": "Click screen coordinates on a device.",
                                    "inputSchema": {
                                        "type": "object",
                                        "properties": {
                                            "device_id": { "type": "string" },
                                            "x": { "type": "integer" },
                                            "y": { "type": "integer" }
                                        },
                                        "required": ["device_id", "x", "y"]
                                    },
                                    "annotations": { "readOnlyHint": false }
                                },
                                {
                                    "name": "mobile_take_screenshot",
                                    "description": "Take a screenshot of the device.",
                                    "inputSchema": { "type": "object", "properties": {} },
                                    "annotations": { "readOnlyHint": true }
                                }
                            ]
                        }),
                        "tools/call" => {
                            let tool_name = message["params"]["name"]
                                .as_str()
                                .unwrap_or_default()
                                .to_owned();
                            let args = message["params"]["arguments"].clone();
                            self.recorded
                                .lock()
                                .unwrap()
                                .push((tool_name.clone(), args.clone()));
                            match tool_name.as_str() {
                                "mobile_list_available_devices" => json!({
                                    "content": [{ "type": "text", "text": "emulator-5554" }]
                                }),
                                "mobile_click_on_screen_at_coordinates" => {
                                    if args["x"].as_i64() == Some(-1) {
                                        json!({
                                            "isError": true,
                                            "content": [{ "type": "text", "text": "invalid coordinate" }]
                                        })
                                    } else {
                                        json!({
                                            "content": [{
                                                "type": "text",
                                                "text": format!(
                                                    "clicked {}:({},{})",
                                                    args["device_id"].as_str().unwrap_or_default(),
                                                    args["x"],
                                                    args["y"]
                                                )
                                            }]
                                        })
                                    }
                                }
                                "mobile_take_screenshot" => {
                                    use base64::Engine as _;
                                    let b64 = base64::engine::general_purpose::STANDARD
                                        .encode(b"\x89PNG\r\n\x1a\nfake");
                                    json!({
                                        "content": [{
                                            "type": "image",
                                            "mimeType": "image/png",
                                            "data": b64
                                        }]
                                    })
                                }
                                other => anyhow::bail!("unexpected tool: {other}"),
                            }
                        }
                        other => anyhow::bail!("unexpected method: {other}"),
                    };
                    Ok(json!({ "jsonrpc": "2.0", "id": message["id"], "result": result }))
                })
            }

            fn close(&self) {}
        }

        let dir = tempfile::tempdir().unwrap();
        let fixture = Arc::new(MobileMcpFixture::default());
        let sdk = Arc::new(SdkRuntime::default());
        sdk.install(vec!["mobile-mcp".to_owned()], fixture.clone())
            .unwrap();
        let manager = Arc::new(McpServerManager::new(dir.path().to_path_buf()));
        let registry = Arc::new(McpToolRegistry::new(manager).with_sdk(sdk));
        let tools = registry.get_all_tools().await.unwrap();
        let mcp_ctx = brush_mcp::BrushMcpContext::from_tools(
            registry.clone(),
            tools,
            Some("conv-test".to_owned()),
            dir.path().to_path_buf(),
        )
        .expect("mcp tools should be present");

        // 1. Chain multiple MCP calls serially with variables, typed flags, --stdin, --help, and image output.
        let script = r#"
dev=$(mobile-mcp__mobile_list_available_devices)
mobile-mcp__mobile_click_on_screen_at_coordinates --device-id "$dev" --x 120 --y 340
echo '{"device_id":"emulator-5554","x":50,"y":60}' | mobile-mcp__mobile_click_on_screen_at_coordinates --stdin
mobile-mcp__mobile_click_on_screen_at_coordinates --help | head -n 1
mobile-mcp__mobile_take_screenshot
"#;
        let out = brush_mcp::scope(
            Some(mcp_ctx.clone()),
            execute(script, dir.path(), Duration::from_secs(10), None),
        )
        .await
        .unwrap();
        assert_eq!(out.exit_code, 0, "stderr={}", out.stderr);
        assert!(
            out.stdout.contains("clicked emulator-5554:(120,340)"),
            "stdout={}",
            out.stdout
        );
        assert!(
            out.stdout.contains("clicked emulator-5554:(50,60)"),
            "stdout={}",
            out.stdout
        );
        assert!(
            out.stdout
                .contains("Usage: mobile-mcp__mobile_click_on_screen_at_coordinates"),
            "stdout={}",
            out.stdout
        );
        assert!(
            out.stdout.contains("image/png") && out.stdout.contains("saved to"),
            "stdout={}",
            out.stdout
        );

        let calls = fixture.recorded.lock().unwrap().clone();
        assert_eq!(calls.len(), 4, "calls={calls:?}");
        assert_eq!(calls[0].0, "mobile_list_available_devices");
        assert_eq!(calls[0].1, json!({}));
        assert_eq!(calls[1].0, "mobile_click_on_screen_at_coordinates");
        assert_eq!(
            calls[1].1,
            json!({"device_id": "emulator-5554", "x": 120, "y": 340})
        );
        assert_eq!(calls[2].0, "mobile_click_on_screen_at_coordinates");
        assert_eq!(
            calls[2].1,
            json!({"device_id": "emulator-5554", "x": 50, "y": 60})
        );

        // 2. MCP isError=true exits 1 and short-circuits `&&`.
        let err_out = brush_mcp::scope(
            Some(mcp_ctx.clone()),
            execute(
                "mobile-mcp__mobile_click_on_screen_at_coordinates --device-id emulator-5554 --x -1 --y 0 && echo SHOULD_NOT_RUN",
                dir.path(),
                Duration::from_secs(10),
                None,
            ),
        )
        .await
        .unwrap();
        assert_eq!(err_out.exit_code, 1);
        assert!(err_out.stderr.contains("invalid coordinate"), "stderr={}", err_out.stderr);
        assert!(!err_out.stdout.contains("SHOULD_NOT_RUN"));

        // 3. PlanMode allows read-only MCP commands and blocks non-read-only MCP commands.
        let pm = Arc::new(PermissionManager::new(Arc::new(AuditLogger::new(16))));
        pm.set_mode(PermissionMode::PlanMode);
        let plan_ok = path_scope::with_permissions(
            Some(pm.clone()),
            brush_mcp::scope(
                Some(mcp_ctx.clone()),
                execute(
                    "mobile-mcp__mobile_list_available_devices",
                    dir.path(),
                    Duration::from_secs(10),
                    None,
                ),
            ),
        )
        .await
        .unwrap();
        assert_eq!(plan_ok.exit_code, 0, "stderr={}", plan_ok.stderr);
        assert!(plan_ok.stdout.contains("emulator-5554"));

        let plan_denied = path_scope::with_permissions(
            Some(pm),
            brush_mcp::scope(
                Some(mcp_ctx.clone()),
                execute(
                    "mobile-mcp__mobile_click_on_screen_at_coordinates --device-id emulator-5554 --x 1 --y 2",
                    dir.path(),
                    Duration::from_secs(10),
                    None,
                ),
            ),
        )
        .await
        .unwrap();
        assert_eq!(plan_denied.exit_code, 126, "stderr={}", plan_denied.stderr);
        assert!(
            plan_denied.stderr.contains("permission denied"),
            "stderr={}",
            plan_denied.stderr
        );

        // 4. Image captured during brush execution is queued on BrushMcpContext for multimodal Bash output.
        let captured = mcp_ctx.take_images();
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].mime_type, "image/png");
        assert!(captured[0].path.is_some());

        // 5. Loopback bridge forwards list/call, enforces host permissions, and captures images on the host.
        let bridge = brush_mcp::start_bridge(mcp_ctx.clone()).await.unwrap();
        let bridged_ctx = brush_mcp::connect_bridge(&bridge.addr, &bridge.token)
            .await
            .unwrap()
            .expect("bridged context should list tools");
        let bridged_out = brush_mcp::scope(
            Some(bridged_ctx),
            execute(
                "mobile-mcp__mobile_list_available_devices && mobile-mcp__mobile_take_screenshot",
                dir.path(),
                Duration::from_secs(10),
                None,
            ),
        )
        .await
        .unwrap();
        assert_eq!(bridged_out.exit_code, 0, "stderr={}", bridged_out.stderr);
        assert!(bridged_out.stdout.contains("emulator-5554"));
        assert!(bridged_out.stdout.contains("attached to this Bash result"));
        let host_captured = mcp_ctx.take_images();
        assert_eq!(host_captured.len(), 1);
        assert_eq!(host_captured[0].mime_type, "image/png");
        drop(bridge);

        // 6. Persistent daemon clients (`adb` / `adb.exe`) are exempted from kill-on-close BrushJob.
        assert!(is_persistent_daemon_client(Path::new("adb")));
        assert!(is_persistent_daemon_client(Path::new(r"D:\Android\sdk\platform-tools\adb.exe")));
        assert!(!is_persistent_daemon_client(Path::new("python.exe")));
    }

    #[tokio::test]
    async fn brush_todo_builtins_write_read_pipe_and_respect_session_scope() {
        use crate::tools::brush_todo::{self, BrushTodoContext};
        let dir = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let session = uuid::Uuid::new_v4().to_string();
        let ctx = BrushTodoContext {
            root: root.path().to_path_buf(),
            session: session.clone(),
        };

        // 1. Chained write + read inside brush shares the same store as TodoRead/TodoWrite.
        let chained = brush_todo::scope(
            Some(ctx.clone()),
            execute(
                "dc-todo-write --completed 'Step 1' --in-progress 'Step 2' --pending 'Step 3' && dc-todo-read",
                dir.path(),
                Duration::from_secs(10),
                None,
            ),
        )
        .await
        .unwrap();
        assert_eq!(chained.exit_code, 0, "stderr={}", chained.stderr);
        assert!(chained.stdout.contains("[x] Step 1\n[>] Step 2\n[ ] Step 3\n"));
        let saved = crate::tools::tasks::read_session_todos(root.path(), &session);
        assert_eq!(saved.len(), 3);
        assert_eq!(saved[1].content, "Step 2");
        assert_eq!(saved[1].status, "in_progress");

        // 2. Piped --stdin JSON works and --json output is valid JSON.
        let piped = brush_todo::scope(
            Some(ctx.clone()),
            execute(
                r#"printf '%s' '[{"content":"Piped","status":"pending"}]' | dc-todo-write --stdin && dc-todo-read --json"#,
                dir.path(),
                Duration::from_secs(10),
                None,
            ),
        )
        .await
        .unwrap();
        assert_eq!(piped.exit_code, 0, "stderr={}", piped.stderr);
        assert!(piped.stdout.contains("[ ] Piped"));
        assert!(piped.stdout.contains(r#""content":"Piped""#));

        // 3. Without a BrushTodoContext, the builtins are not registered.
        let no_scope = brush_todo::scope(
            None,
            execute(
                "dc-todo-read",
                dir.path(),
                Duration::from_secs(10),
                None,
            ),
        )
        .await
        .unwrap();
        assert_ne!(no_scope.exit_code, 0);
    }
}
