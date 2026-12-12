//! Persistent session ownership, independent of individual model-turn jobs.
//! Provider credentials cross a local IPC stream in memory, never a job file.
pub(crate) mod mcp_operations;
pub use mcp_operations::{McpClient, McpReceipts};
mod recovery;
#[cfg(target_os = "linux")]
pub use crate::mcp::process::init_worker_mcp;
use super::background_sessions::{self as jobs, Job, SessionClaim};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

pub const SUPERVISOR_ENV: &str = "DEEPSEEK_CODE_SESSION_SUPERVISOR";
pub const HOST_ENV: &str = "DEEPSEEK_CODE_SESSION_HOST";
/// The supervisor's own pid, given to the host it spawns. The host must be able
/// to notice that its owner is gone even when the worker record is unreadable,
/// and the record it inherits at startup can still be missing that pid.
pub const SUPERVISOR_PID_ENV: &str = "DEEPSEEK_CODE_SESSION_SUPERVISOR_PID";
const MAX_FRAME: usize = 16 * 1024 * 1024;

/// Start a supervisor for one session. Inherited worker state is removed first:
/// this process owns a new session, and a parent's job directory or model
/// snapshot would make it reject the launch.
fn supervisor_command(executable: &Path, dir: &Path) -> Command {
    let mut command = Command::new(executable);
    jobs::strip_internal_env(&mut command);
    command.env(SUPERVISOR_ENV, dir);
    command
}

/// Start the engine process the supervisor owns. It gets the supervisor's
/// directory through `HOST_ENV`; worker state inherited from a parent worker
/// must not follow it, since each job supplies its own explicitly.
fn engine_command(executable: &Path, dir: &Path, workspace: &Path) -> Command {
    let mut command = Command::new(executable);
    jobs::strip_internal_env(&mut command);
    command
        .env(HOST_ENV, dir)
        .env(SUPERVISOR_PID_ENV, std::process::id().to_string())
        .env_remove(SUPERVISOR_ENV)
        .current_dir(workspace);
    command
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Worker {
    pub id: String,
    pub session_id: String,
    pub root: PathBuf,
    pub workspace: PathBuf,
    pub executable: PathBuf,
    pub endpoint: String,
    pub status: String,
    pub supervisor_pid: Option<u32>,
    pub child_pid: Option<u32>,
    pub heartbeat_ms: u64,
    pub active_job: Option<String>,
    pub error: Option<String>,
}

/// MCP actions dispatched to the session's worker.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum McpOp {
    ListPlugins,
    ReloadPlugins,
    SetPluginEnabled {
        id: String,
        enabled: bool,
    },
    Reconnect {
        server: String,
        #[serde(default)]
        respect_turn_admission: bool,
    },
    Enable {
        server: String,
    },
    Add {
        config: crate::mcp::McpServerConfig,
    },
    Remove {
        server: String,
    },
    ImportLegacy {
        source: PathBuf,
        preview: bool,
    },
    Hosts,
    Restart { server: String, host: Option<String> },
    List,
    State {
        server: Option<String>,
        state: Option<String>,
    },
    ListServers,
    SyncMode,
    ListPrompts,
    GetPrompt {
        server: String,
        name: String,
        arguments: serde_json::Value,
    },
}

impl McpOp {
    /// Whether this operation may run on the worker while a foreground turn is
    /// active. Configuration-mutating operations (`Add`, `Remove`,
    /// `ImportLegacy`, `ReloadPlugins`, `SetPluginEnabled`) and host-advertised
    /// `Restart` / guarded `Reconnect` still obey turn admission.
    pub fn allows_during_turn(&self) -> bool {
        match self {
            Self::ListServers
            | Self::SyncMode
            | Self::List
            | Self::State { .. }
            | Self::Enable { .. } => true,
            Self::Reconnect {
                respect_turn_admission,
                ..
            } => !*respect_turn_admission,
            _ => false,
        }
    }
}

/// Serializable outcome of one [`McpOp`], carried back in [`Reply::mcp`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum McpResult {
    Pending,
    MissingReceipt,
    Busy,
    Reloaded { notices: Vec<(String, String)> },
    Json { value: serde_json::Value },
    Message { text: String },
    State {
        /// The `NAME  STATE` line `state_command` produced.
        text: String,
        /// A start failure after the state was applied. The state itself took
        /// effect; this is only the interactive session's start report.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failure: Option<String>,
    },
    Servers {
        servers: Vec<crate::mcp::McpServerStatus>,
        /// Tools of the running servers, so the picker can show them without
        /// a second manager.
        tools: Vec<crate::mcp::McpTool>,
    },
    Prompts {
        prompts: Vec<(String, crate::mcp::McpPrompt)>,
    },
    Prompt {
        text: String,
    },
}

/// Frontend launch options used to build the next ordinary request.
#[derive(Clone, Serialize, Deserialize)]
pub struct RequestLaunch {
    pub system: String,
    pub schema: Option<serde_json::Value>,
    pub effort: Option<String>,
    pub max_tokens: Option<u32>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    Mcp(McpOp),
    McpTracked {
        id: uuid::Uuid,
        operation: McpOp,
    },
    McpOutcome {
        id: uuid::Uuid,
    },
    Ping,
    RuntimeStatus,
    RetainedContext {
        launch: RequestLaunch,
        provider: String,
        model: String,
        boundary: String,
        before: Option<String>,
    },
    Bind { identity: String },
    GetBinding { generation: u64 },
    SetBinding { binding: crate::native_engine::session_binding::BindingSnapshot },
    SetPermissionMode {
        job_id: String,
        mode: String,
    },
    GetPermissionMode {
        job_id: String,
    },
    BashSession {
        revoke: bool,
    },
    EditSession {
        revoke: bool,
    },
    ForegroundSubmit {
        id: String,
        prompt: String,
        arguments: Vec<String>,
        environment: Vec<(String, String)>,
    },
    Submit {
        id: String,
        prompt: String,
        arguments: Vec<String>,
        environment: Vec<(String, String)>,
    },
    Shutdown,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct Reply {
    pub ok: bool,
    /// Present on Ping replies from hosts that implement Bind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding_supported: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_supported: Option<bool>,
    /// Ping capability for foreground cancellation before job publication.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submit_cancel_supported: Option<bool>,
    /// ForegroundSubmit requires attachment and publication acknowledgements on the same stream.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submit_attachment_supported: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepared_job: Option<Job>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<crate::native_engine::session_binding::BindingSnapshot>,
    pub job_id: Option<String>,
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bash_session: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edit_session: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_rules: Option<std::collections::HashMap<String, crate::permissions::rules::PermissionAction>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_status: Option<super::runtime_status::RuntimeStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retained_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp: Option<McpResult>,
}
pub fn mcp_reply(result: Result<McpResult>) -> Reply {
    match result {
        Ok(mcp) => {
            let mut reply = Reply::ok(None);
            reply.mcp = Some(mcp);
            reply
        }
        Err(error) => Reply::error(error),
    }
}
impl Reply {
    pub fn supports_foreground_submit(&self) -> bool {
        self.generation_supported == Some(true) && self.submit_attachment_supported == Some(true)
    }

    pub fn ok(id: Option<String>) -> Self {
        Self {
            ok: true,
            binding_supported: None,
            generation_supported: None,
            submit_cancel_supported: None,
            submit_attachment_supported: None,
            prepared_job: None,
            snapshot: None,
            job_id: id,
            error: None,
            permission_mode: None,
            permission_session_id: None,
            bash_session: None,
            edit_session: None,
            launch_rules: None,
            runtime_status: None,
            retained_tokens: None,
            mcp: None,
        }
    }
    pub fn error(error: impl ToString) -> Self {
        Self {
            ok: false,
            binding_supported: None,
            generation_supported: None,
            submit_cancel_supported: None,
            submit_attachment_supported: None,
            prepared_job: None,
            snapshot: None,
            job_id: None,
            error: Some(error.to_string()),
            permission_mode: None,
            permission_session_id: None,
            bash_session: None,
            edit_session: None,
            launch_rules: None,
            runtime_status: None,
            retained_tokens: None,
            mcp: None,
        }
    }
}

pub fn directory(worker: &Worker) -> PathBuf {
    worker
        .root
        .join("state/workers")
        .join(&worker.session_id)
        .join(&worker.id)
}
fn worker_path(root: &Path, session: &str) -> Result<PathBuf> {
    ensure!(
        uuid::Uuid::parse_str(session).is_ok(),
        "Invalid session worker ID"
    );
    Ok(root.join("state/workers").join(session))
}
pub fn read_worker(dir: &Path) -> Result<Worker> {
    let path = dir.join("worker.json");
    serde_json::from_slice(&fs::read(&path)?)
        .with_context(|| format!("Invalid session worker metadata at {}", path.display()))
}

/// Hold this OS lock for the entire host lifetime, independently of JSON state.
pub fn host_lifetime_lock(dir: &Path) -> Result<fs::File> {
    recovery::lifetime_lock(dir, "host.lock")
}

/// Recover only abandoned ownership; never submits or replays an old prompt.
pub fn recover_session(root: &Path, session: &str) -> Result<bool> {
    let base = worker_path(root, session)?;
    if !base.exists() {
        return Ok(false);
    }
    let lock = recovery::startup_lock(&base)?;
    let result = recovery::repair(root, session);
    drop(lock);
    result
}
/// What a frontend finds after clearing abandoned ownership of a session.
#[derive(Debug)]
pub struct SettledSession {
    /// Abandoned worker state was repaired; its old prompt is not replayed.
    pub recovered: bool,
    /// The newest job that still occupies the session.
    pub active: Option<Job>,
}

/// Clears ownership left by exited processes, then reports the job still
/// occupying the session. Jobs whose processes may be alive are never touched.
pub fn settle_session(root: &Path, session: &str) -> Result<SettledSession> {
    let recovered = recover_session(root, session)?;
    let mut active = None;
    for job in jobs::executing_in(root, session)? {
        if !matches!(job.status.as_str(), "starting" | "running" | "unresponsive") {
            continue;
        }
        if recovery::job_abandoned(&job) {
            recovery::fail_abandoned_job(root, job)?;
        } else {
            // `list` sorts by start time, so the newest active job wins.
            active = Some(job);
        }
    }
    Ok(SettledSession { recovered, active })
}

/// True only when the process is positively gone; unknown counts as alive.
pub fn process_exited(pid: u32) -> bool {
    recovery::exited(pid)
}

pub fn current(root: &Path, session: &str) -> Result<Option<Worker>> {
    let base = worker_path(root, session)?;
    let pointer = match fs::read(base.join("current.json")) {
        Ok(data) => data,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let id: String = serde_json::from_slice(&pointer)?;
    ensure!(uuid::Uuid::parse_str(&id).is_ok(), "Invalid worker pointer");
    let worker = read_worker(&base.join(id))?;
    ensure!(
        worker.session_id == session,
        "Worker record belongs to another session"
    );
    Ok(Some(worker))
}

pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}
pub type LocalStream = Box<dyn Stream>;

#[cfg(windows)]
pub struct Listener {
    name: String,
    pipe: tokio::net::windows::named_pipe::NamedPipeServer,
}
#[cfg(unix)]
pub struct Listener {
    socket: tokio::net::UnixListener,
    path: PathBuf,
}
// Explicit protected ACL: only the current token user can access the pipe.
// Default Windows pipe ACLs include Everyone read access; do not inherit them.
#[cfg(windows)]
fn secure_pipe(
    name: &str,
    first: bool,
) -> Result<tokio::net::windows::named_pipe::NamedPipeServer> {
    use windows::{
        core::{PCWSTR, PWSTR},
        Win32::{
            Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL},
            Security::{
                Authorization::{
                    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                },
                GetTokenInformation, TokenUser, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
                TOKEN_QUERY, TOKEN_USER,
            },
            System::Threading::{GetCurrentProcess, OpenProcessToken},
        },
    };
    struct Token(HANDLE);
    impl Drop for Token {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
    struct Allocation(*mut std::ffi::c_void);
    impl Drop for Allocation {
        fn drop(&mut self) {
            unsafe {
                let _ = LocalFree(HLOCAL(self.0));
            }
        }
    }
    // All pointers passed to Windows are backed by aligned live storage, and
    // LocalAlloc-owned descriptors remain alive until CreateNamedPipe returns.
    unsafe {
        let mut handle = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut handle)?;
        let token = Token(handle);
        let mut size = 0;
        let _ = GetTokenInformation(token.0, TokenUser, None, 0, &mut size);
        ensure!(
            size as usize >= std::mem::size_of::<TOKEN_USER>(),
            "Cannot determine pipe owner SID"
        );
        let mut storage = vec![0usize; (size as usize).div_ceil(std::mem::size_of::<usize>())];
        GetTokenInformation(
            token.0,
            TokenUser,
            Some(storage.as_mut_ptr().cast()),
            size,
            &mut size,
        )?;
        let user = &*storage.as_ptr().cast::<TOKEN_USER>();
        let mut sid = PWSTR::null();
        ConvertSidToStringSidW(user.User.Sid, &mut sid)?;
        let _sid = Allocation(sid.0.cast());
        let sddl = format!("D:P(A;;GA;;;{})", sid.to_string()?);
        let wide = sddl.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(wide.as_ptr()),
            1,
            &mut descriptor,
            None,
        )?;
        let _descriptor = Allocation(descriptor.0);
        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: false.into(),
        };
        Ok(tokio::net::windows::named_pipe::ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(
                name,
                (&attributes as *const SECURITY_ATTRIBUTES)
                    .cast_mut()
                    .cast(),
            )?)
    }
}

impl Listener {
    pub fn bind(worker: &Worker) -> Result<Self> {
        Self::bind_endpoint(&worker.endpoint)
    }

    pub fn bind_endpoint(endpoint: &str) -> Result<Self> {
        #[cfg(windows)]
        {
            let pipe = secure_pipe(endpoint, true)?;
            Ok(Self {
                name: endpoint.to_owned(),
                pipe,
            })
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let path = PathBuf::from(endpoint);
            let socket = tokio::net::UnixListener::bind(&path)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
            Ok(Self { socket, path })
        }
    }
    pub async fn accept(&mut self) -> Result<LocalStream> {
        #[cfg(windows)]
        {
            self.pipe.connect().await?;
            let next = secure_pipe(&self.name, false)?;
            Ok(Box::new(std::mem::replace(&mut self.pipe, next)))
        }
        #[cfg(unix)]
        {
            Ok(Box::new(self.socket.accept().await?.0))
        }
    }
}
#[cfg(unix)]
impl Drop for Listener {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

async fn connect(endpoint: &str) -> Result<LocalStream> {
    #[cfg(windows)]
    {
        Ok(Box::new(
            tokio::net::windows::named_pipe::ClientOptions::new().open(endpoint)?,
        ))
    }
    #[cfg(unix)]
    {
        Ok(Box::new(tokio::net::UnixStream::connect(endpoint).await?))
    }
}
pub async fn read_request(stream: LocalStream) -> Result<(LocalStream, Request)> {
    let mut reader = BufReader::new(stream);
    let mut bytes = Vec::new();
    use tokio::io::AsyncReadExt;
    (&mut reader)
        .take(MAX_FRAME as u64 + 1)
        .read_until(b'\n', &mut bytes)
        .await?;
    ensure!(
        bytes.len() <= MAX_FRAME && bytes.last() == Some(&b'\n'),
        "Invalid or oversized worker request"
    );
    let request = serde_json::from_slice(&bytes)?;
    Ok((reader.into_inner(), request))
}
pub async fn reply(mut stream: LocalStream, response: &Reply) -> Result<()> {
    write_reply(&mut stream, response).await
}
async fn write_reply(stream: &mut LocalStream, response: &Reply) -> Result<()> {
    let mut bytes = serde_json::to_vec(response)?;
    bytes.push(b'\n');
    stream.write_all(&bytes).await?;
    stream.flush().await?;
    Ok(())
}
async fn read_reply(stream: LocalStream) -> Result<(LocalStream, Reply)> {
    use tokio::io::AsyncReadExt;
    let mut reader = BufReader::new(stream);
    let mut bytes = Vec::new();
    (&mut reader)
        .take(MAX_FRAME as u64 + 1)
        .read_until(b'\n', &mut bytes)
        .await?;
    ensure!(
        bytes.len() <= MAX_FRAME && bytes.last() == Some(&b'\n'),
        "Invalid worker response"
    );
    let response = serde_json::from_slice(&bytes)?;
    Ok((reader.into_inner(), response))
}
pub async fn call(worker: &Worker, request: &Request) -> Result<Reply> {
    if let Request::Mcp(op) = request {
        return McpClient::default().call(worker, op).await;
    }
    exchange(&worker.endpoint, request, Duration::from_secs(5))
        .await?
        .checked()
}

impl Reply {
    fn checked(self) -> Result<Self> {
        ensure!(
            self.ok,
            "{}",
            self.error.as_deref().unwrap_or("Worker rejected request")
        );
        Ok(self)
    }
}

async fn exchange(endpoint: &str, request: &Request, timeout: Duration) -> Result<Reply> {
    tokio::time::timeout(timeout, async {
        let stream = send_request(endpoint, request).await?;
        let (_, response) = read_reply(stream).await?;
        Ok(response)
    })
    .await
    .context("Session worker IPC timed out")?
}

async fn send_request(endpoint: &str, request: &Request) -> Result<LocalStream> {
    let mut stream = connect(endpoint).await?;
    let mut bytes = serde_json::to_vec(request)?;
    ensure!(bytes.len() < MAX_FRAME, "Worker request exceeds 16 MiB");
    bytes.push(b'\n');
    if matches!(request, Request::Submit { .. } | Request::ForegroundSubmit { .. }) {
        write_admitted(&mut stream, &bytes).await?;
    } else {
        stream.write_all(&bytes).await?;
    }
    stream.flush().await?;
    Ok(stream)
}

/// Keep this connection alive until the frontend has acquired the participant guards.
/// Dropping it at any earlier point abandons the submit.
pub async fn submit_for_attachment(
    worker: &Worker,
    request: &Request,
) -> Result<(LocalStream, Job)> {
    let Request::ForegroundSubmit { id, .. } = request else {
        anyhow::bail!("Expected a foreground submit");
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        let stream = send_request(&worker.endpoint, request).await?;
        let (stream, response) = read_reply(stream).await?;
        let job = response
            .checked()?
            .prepared_job
            .context("Missing prepared foreground job")?;
        ensure!(
            job.id == *id
                && job.parent_session_id == worker.session_id
                && job.session_id == worker.session_id,
            "Worker prepared a different foreground job"
        );
        Ok((stream, job))
    })
    .await
    .context("Session worker IPC timed out")?
}

pub async fn acknowledge_attachment(mut stream: LocalStream, id: &str) -> Result<LocalStream> {
    tokio::time::timeout(Duration::from_secs(5), async {
        write_attachment_ack(&mut stream, id).await?;
        let (stream, response) = read_reply(stream).await?;
        ensure!(
            response.checked()?.job_id.as_deref() == Some(id),
            "Worker published a different job"
        );
        Ok(stream)
    })
    .await
    .context("Session worker IPC timed out")?
}

/// The frontend already holds the published attachment when it sends this grant.
pub async fn grant_turn_start(mut stream: LocalStream, id: &str) -> Result<()> {
    write_attachment_ack(&mut stream, id).await
}

async fn write_attachment_ack(stream: &mut LocalStream, id: &str) -> Result<()> {
    write_admitted(stream, uuid::Uuid::parse_str(id)?.as_bytes()).await?;
    stream.flush().await?;
    Ok(())
}

async fn write_admitted(stream: &mut LocalStream, bytes: &[u8]) -> std::io::Result<()> {
    use std::future::{poll_fn, Future};
    let write = stream.write_all(bytes);
    tokio::pin!(write);
    poll_fn(|cx| crate::foreground::launch(|| std::io::Result::Ok(write.as_mut().poll(cx)))?).await
}

/// `sockaddr_un::sun_path` holds this many bytes including the terminator.
/// macOS uses the smallest capacity of the supported Unix targets.
#[cfg(unix)]
const SUN_PATH_LIMIT: usize = 104;

/// IPC endpoint for a session worker: a named pipe on Windows, a socket in the
/// temp directory elsewhere.
#[cfg(windows)]
fn worker_endpoint(id: &str) -> Result<String> {
    Ok(format!(r"\\.\pipe\deepseek-code-session-{id}"))
}

/// macOS keeps `TMPDIR` in a long per-user directory, which leaves no room for
/// a full UUID in `sun_path`. Compact the identifier and fall back to `/tmp`
/// when even that does not fit.
#[cfg(unix)]
fn worker_endpoint(id: &str) -> Result<String> {
    socket_endpoint(id, [std::env::temp_dir(), PathBuf::from("/tmp")]).context(
        "No temporary directory has room for the session worker socket; point TMPDIR at a shorter path",
    )
}

#[cfg(unix)]
fn socket_endpoint(id: &str, bases: impl IntoIterator<Item = PathBuf>) -> Option<String> {
    use std::os::unix::ffi::OsStrExt;
    let compact: String = id.chars().filter(|character| *character != '-').collect();
    let name = format!("deepseek-code-{compact}.sock");
    bases
        .into_iter()
        .map(|base| base.join(&name))
        .find(|path| path.as_os_str().as_bytes().len() < SUN_PATH_LIMIT)
        .map(|path| path.to_string_lossy().into_owned())
}

pub fn worker_session(worker: &Worker) -> Result<crate::db::session_store::SessionDb> {
    let address: crate::db::session_store::HistoryAddress = serde_json::from_slice(
        &fs::read(directory(worker).join("session-owner.json"))
            .context("Worker lacks a recorded session")?,
    )?;
    ensure!(
        address.session == worker.session_id,
        "Worker session changed"
    );
    crate::db::session_store::Stores::open(&worker.root)?.resume_history(&address)
}

pub async fn ensure_worker(
    root: &Path,
    executable: &Path,
    session: &str,
    workspace: &Path,
) -> Result<Worker> {
    let selected = if root.join("global.db").try_exists()? {
        Some(crate::db::session_store::Stores::open(root)?.open_session(session)?)
    } else {
        None
    };
    let _owner = selected
        .as_ref()
        .map(|s| s.hold_incarnation())
        .transpose()?;
    let base = worker_path(root, session)?;
    fs::create_dir_all(&base)?;
    // Serialize recovery and startup across frontends. OS releases this lock on exit.
    let _lock = recovery::startup_lock(&base)?;
    recovery::repair(root, session)?;
    if let Some(worker) = current(root, session)? {
        ensure!(worker.root == root && worker.session_id == session, "Session worker metadata does not match the requested session");
        if worker.status != "stopped" {
            if jobs::now().saturating_sub(worker.heartbeat_ms) < 10_000 {
                // A crashed engine leaves its supervisor finishing up; once it has
                // stopped, start a new worker instead of reporting the old exit.
                if !worker.child_pid.is_some_and(recovery::exited) {
                    match wait_ready(worker.clone()).await {
                        Ok(ready) => {
                            if root.join("global.db").try_exists()? {
                                worker_session(&ready)?;
                            }
                            return Ok(ready);
                        }
                        Err(error) if read_worker(&directory(&worker))?.status != "stopped" => {
                            return Err(error)
                        }
                        Err(_) => {}
                    }
                }
                wait_stopped(&worker).await?;
            } else {
                recovery::recover(&worker)?;
            }
        }
    }
    crate::foreground::check()?;
    let id = uuid::Uuid::new_v4().to_string();
    fs::create_dir_all(root.join("tasks/background"))?;
    let mut claim = SessionClaim::acquire(root, session, &id)?;
    let dir = worker_path(root, session)?.join(&id);
    fs::create_dir_all(&dir)?;
    if let Some(owner) = &selected {
        jobs::save(&dir.join("session-owner.json"), &owner.address())?;
    }
    let endpoint = worker_endpoint(&id)?;
    let worker = Worker {
        id,
        session_id: session.into(),
        root: root.into(),
        workspace: workspace.into(),
        executable: executable.into(),
        endpoint,
        status: "starting".into(),
        supervisor_pid: None,
        child_pid: None,
        heartbeat_ms: jobs::now(),
        active_job: None,
        error: None,
    };
    recovery::prepare_lifetime_locks(&dir)?;
    jobs::save(&dir.join("worker.json"), &worker)?;
    jobs::save(
        &worker_path(root, session)?.join("current.json"),
        &worker.id,
    )?;
    let mut command = supervisor_command(executable, &dir);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000 | 0x00000200);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = match crate::foreground::launch(|| command.spawn()) {
        Ok(child) => child,
        Err(error) => {
            let mut failed = worker.clone();
            failed.status = "stopped".into();
            failed.error = Some(error.to_string());
            jobs::save(&dir.join("worker.json"), &failed)?;
            return Err(error.into());
        }
    };
    claim.committed = true;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    wait_ready(worker).await
}

async fn wait_ready(worker: Worker) -> Result<Worker> {
    let dir = directory(&worker);
    tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            let observed = read_worker(&dir)?;
            if observed.status == "stopped" {
                anyhow::bail!(
                    "Session worker startup failed: {}",
                    startup_failure(observed.error.as_deref(), &dir)
                );
            }
            if observed.status == "running"
                && observed.child_pid.is_some()
                && call(&observed, &Request::Ping).await.is_ok()
            {
                return Ok(observed);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .context("Session worker did not become ready within 12 seconds")?
}

/// Waits, bounded, for a supervisor whose engine exited to record "stopped" and exit.
async fn wait_stopped(worker: &Worker) -> Result<()> {
    let dir = directory(worker);
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if read_worker(&dir)?.status == "stopped"
                && worker.supervisor_pid.is_none_or(supervisor_exited)
            {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .context("Previous session worker did not stop within 10 seconds")?
}

/// The supervisor records its own error; when it only observed the host exit,
/// the host's stderr log holds the real reason.
fn startup_failure(error: Option<&str>, dir: &Path) -> String {
    if let Some(error) = error.map(str::trim).filter(|error| !error.is_empty()) {
        return error.to_owned();
    }
    let log = dir.join("stderr.log");
    let last = fs::read_to_string(&log).ok().and_then(|text| {
        text.lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .map(|line| line.trim().to_owned())
    });
    last.unwrap_or_else(|| {
        format!(
            "session host exited before becoming ready; see {}",
            log.display()
        )
    })
}

/// The submitting frontend owns a fresh ID even before a Job or its participant
/// records exist. Keep that intent with the worker generation that received it.
fn submit_cancel_path(worker: &Worker, id: &str) -> Result<PathBuf> {
    let id = uuid::Uuid::parse_str(id).context("Invalid foreground submit ID")?;
    Ok(directory(worker).join(format!("cancel-{id}")))
}

pub fn record_unattached_submit(worker: &Worker, id: &str) -> Result<()> {
    jobs::save(&submit_cancel_path(worker, id)?, &true)
}

/// Older clients explicitly persist cancellation for their in-flight Submit.
pub use record_unattached_submit as cancel_pending_submit;

/// A cancellation racing publication uses the same completion path and
/// supervisor-visible marker as cancellation of an attached job.
pub fn check_turn_start(worker: &Worker, id: &str) -> Result<()> {
    let cancel = jobs::directory(&worker.root, id)?.join("cancel");
    if submit_cancel_path(worker, id)?.try_exists()? {
        fs::write(&cancel, b"cancel")?;
        anyhow::bail!("Foreground submit cancelled before turn start");
    }
    ensure!(
        !cancel.try_exists()?,
        "Foreground turn cancelled before start"
    );
    Ok(())
}

pub fn begin_job(worker: &Worker, id: &str, prompt: &str) -> Result<Job> {
    begin_job_with_target(worker, id, prompt, None)
}

pub fn begin_job_with_target(
    worker: &Worker,
    id: &str,
    prompt: &str,
    child: Option<&crate::db::session_store::SessionDb>,
) -> Result<Job> {
    let _publication = jobs::job_publication_fence(&worker.root, false)?;
    ensure!(
        !submit_cancel_path(worker, id)?.try_exists()?,
        "Foreground submit cancelled before job publication"
    );
    let job = prepare_job(worker, id, prompt, child)?;
    publish_prepared_job(worker, &job)?;
    Ok(job)
}

/// Only participant metadata is staged while the client holds the submit connection.
/// Nothing can observe a running job or dispatch a turn until attachment succeeds.
pub async fn begin_foreground_job(
    worker: &Worker,
    id: &str,
    prompt: &str,
    stream: &mut LocalStream,
) -> Result<()> {
    let _publication = jobs::job_publication_fence(&worker.root, false)?;
    let intent = submit_cancel_path(worker, id)?;
    ensure!(intent.try_exists()?, "Missing foreground submit intent");
    let job = prepare_job(worker, id, prompt, None)?;
    let mut response = Reply::ok(None);
    response.prepared_job = Some(job.clone());
    if let Err(error) = confirm_foreground_attachment(stream, &response, id).await {
        // We created this fresh directory under the publication fence. It has
        // never had a state.json, active marker or permission to run.
        let _ = fs::remove_dir_all(jobs::directory(&worker.root, id)?);
        return Err(error);
    }
    publish_prepared_job(worker, &job)?;
    drop(_publication);
    // Keep the intent through publication. If publication outlasts the stop
    // deadline, an abandoned client cannot grant a delayed start.
    let grant = confirm_foreground_attachment(stream, &Reply::ok(Some(id.to_owned())), id)
        .await
        .and_then(|()| fs::remove_file(intent).context("Could not clear foreground submit intent"));
    if let Err(error) = grant {
        let pending = |retry_cancel| PendingForegroundCompletion {
            reason: error.to_string(),
            retry_cancel,
        };
        jobs::cancel(&worker.root, id).with_context(|| pending(true))?;
        finish_job(worker, id, Some(error.to_string()))
            .await
            .with_context(|| pending(false))?;
        return Err(error);
    }
    Ok(())
}

/// The worker still owns this published job. Report the IPC rejection, then
/// finish it before reopening admission. If storage remains unavailable the
/// host exits and its supervisor finalizes the job on confirmed process exit.
#[derive(Debug, thiserror::Error)]
#[error("Foreground job still needs completion: {reason}")]
pub struct PendingForegroundCompletion {
    reason: String,
    retry_cancel: bool,
}

impl PendingForegroundCompletion {
    pub async fn finish(&self, worker: &Worker, id: &str) -> Result<()> {
        let mut reason = self.reason.clone();
        if self.retry_cancel {
            let deadline = tokio::time::Instant::now() + Duration::from_millis(250);
            loop {
                match jobs::cancel(&worker.root, id) {
                    Ok(_) => break,
                    Err(error) if tokio::time::Instant::now() >= deadline => {
                        reason = format!("{reason}. Could not persist cancel marker: {error:#}");
                        break;
                    }
                    Err(_) => tokio::time::sleep(Duration::from_millis(25)).await,
                }
            }
        }
        // An error completion is terminal even without a cancel marker.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        loop {
            match finish_job(worker, id, Some(reason.clone())).await {
                Err(_) if tokio::time::Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                result => return result,
            }
        }
    }
}

async fn confirm_foreground_attachment(
    stream: &mut LocalStream,
    response: &Reply,
    id: &str,
) -> Result<()> {
    use tokio::io::AsyncReadExt;
    tokio::time::timeout(Duration::from_secs(5), async {
        write_reply(stream, response).await?;
        let mut ack = [0; 16];
        stream.read_exact(&mut ack).await?;
        ensure!(
            uuid::Uuid::from_bytes(ack) == uuid::Uuid::parse_str(id)?,
            "Invalid foreground attachment acknowledgement"
        );
        Ok(())
    })
    .await
    .context("Frontend attachment timed out")?
}

fn prepare_job(
    worker: &Worker,
    id: &str,
    prompt: &str,
    child: Option<&crate::db::session_store::SessionDb>,
) -> Result<Job> {
    let active = directory(worker).join("active.json");
    if active.exists() {
        // A finished job's marker is stale: its owner is only about to remove it.
        let finished = fs::read(&active)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<String>(&bytes).ok())
            .and_then(|old| jobs::directory(&worker.root, &old).ok())
            .and_then(|dir| jobs::read_job(&dir).ok())
            .is_some_and(|job| job.finished_ms.is_some());
        ensure!(finished, "Session worker is already executing a turn");
    }
    let dir = jobs::directory(&worker.root, id)?;
    ensure!(
        !dir.exists(),
        "Turn ID already exists; it will not be executed twice"
    );
    fs::create_dir_all(dir.parent().context("Missing job directory parent")?)?;
    fs::create_dir(&dir)?;
    let job = Job {
        id: id.into(),
        foreground: true,
        parent_session_id: worker.session_id.clone(),
        session_id: worker.session_id.clone(),
        title: prompt.chars().take(160).collect(),
        status: "starting".into(),
        supervisor_pid: read_worker(&directory(worker))?.supervisor_pid,
        child_pid: Some(std::process::id()),
        started_ms: jobs::now(),
        heartbeat_ms: jobs::now(),
        finished_ms: None,
        exit_code: None,
        error: None,
        launched: true,
    };
    jobs::JobOwners::publish(&worker.root, &job)?;
    if let Some(child) = child {
        record_job_child(&worker.root, id, child)?;
    }
    fs::File::create(dir.join("output.jsonl"))?;
    Ok(job)
}

fn publish_prepared_job(worker: &Worker, job: &Job) -> Result<()> {
    let dir = jobs::directory(&worker.root, &job.id)?;
    jobs::save(&dir.join("state.json"), job)?;
    jobs::save(&directory(worker).join("active.json"), &job.id)
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum JobChild {
    Bound { id: String, incarnation: String },
    Legacy(String),
}

pub fn record_job_child(
    root: &Path,
    job: &str,
    child: &crate::db::session_store::SessionDb,
) -> Result<()> {
    jobs::save(
        &jobs::directory(root, job)?.join("owned-child.json"),
        &JobChild::Bound {
            id: child.id().to_owned(),
            incarnation: child.incarnation().to_owned(),
        },
    )
}

pub(crate) fn job_child(root: &Path, job: &Job) -> Result<Option<JobChild>> {
    job_child_by_id(root, &job.id)
}

fn job_child_by_id(root: &Path, id: &str) -> Result<Option<JobChild>> {
    match fs::read(jobs::directory(root, id)?.join("owned-child.json")) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub(crate) fn recorded_job_child(root: &Path, id: &str) -> Result<Option<(String, String)>> {
    match job_child_by_id(root, id)? {
        Some(JobChild::Bound { id, incarnation }) => Ok(Some((id, incarnation))),
        Some(JobChild::Legacy(_)) => anyhow::bail!("Child lacks recorded incarnation for job {id}"),
        None => Ok(None),
    }
}

pub(crate) fn bound_child_for_job(root: &Path, job: &Job) -> Result<Option<(String, String)>> {
    match job_child(root, job)? {
        Some(JobChild::Bound { id, incarnation }) => Ok(Some((id, incarnation))),
        Some(JobChild::Legacy(_)) => anyhow::bail!("Owned child has no recorded incarnation"),
        None => Ok(None),
    }
}

/// The durable target lets historical task attachments avoid changing the owner UI state.
pub fn job_execution_session(root: &Path, job: &Job) -> Result<String> {
    jobs::authorize_attachment(root, job, &job.session_id)?;
    recorded_job_target(root, job)
}

pub(crate) fn recorded_job_target(root: &Path, job: &Job) -> Result<String> {
    match job_child(root, job)? {
        Some(JobChild::Bound { id, .. } | JobChild::Legacy(id)) => {
            ensure!(uuid::Uuid::parse_str(&id).is_ok(), "Invalid owned child job target");
            Ok(id)
        }
        None => Ok(job.session_id.clone()),
    }
}
/// Remove the active marker only while it still belongs to `id`, so an old
/// turn finishing cannot delete the marker of a turn another frontend started.
fn release_active(worker: &Worker, id: &str) -> Result<()> {
    let active = directory(worker).join("active.json");
    let bytes = match fs::read(&active) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if serde_json::from_slice::<String>(&bytes)? == id {
        fs::remove_file(active)?;
    }
    Ok(())
}
pub async fn finish_job(worker: &Worker, id: &str, error: Option<String>) -> Result<()> {
    let dir = jobs::directory(&worker.root, id)?;
    jobs::save(&dir.join("completion.json"), &error)?;
    for _ in 0..100 {
        if jobs::read_job(&dir)?.finished_ms.is_some() {
            release_active(worker, id)?;
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    anyhow::bail!("Supervisor did not acknowledge completed turn")
}
pub async fn shutdown(root: &Path, session: &str) -> Result<()> {
    recover_session(root, session)?;
    if let Some(worker) = current(root, session)? {
        shutdown_worker(&worker).await?;
    }
    Ok(())
}

const SHUTDOWN_WAIT_TIMEOUT: Duration = Duration::from_secs(15);

/// Retire the observed incarnation. A concurrently created successor owns a
/// different endpoint and directory.
pub async fn shutdown_worker(worker: &Worker) -> Result<()> {
    if worker.status != "stopped" {
        call(worker, &Request::Shutdown).await?;
        wait_for_worker_stopped(worker, SHUTDOWN_WAIT_TIMEOUT).await?;
    }
    Ok(())
}

// /restart execs the frontend, preserving its child supervisor but losing the
// thread that waited for it. A zombie still passes the ordinary existence probe.
fn supervisor_exited(pid: u32) -> bool {
    #[cfg(unix)]
    {
        use rustix::process::{waitpid, Pid, WaitOptions};
        let Some(child) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
            return false;
        };
        if let Ok(status) = waitpid(Some(child), WaitOptions::NOHANG) {
            return status.is_some_and(|(_, status)| status.exited() || status.signaled());
        }
    }
    recovery::exited(pid)
}

async fn wait_for_worker_stopped(worker: &Worker, timeout: Duration) -> Result<()> {
    tokio::time::timeout(timeout, async {
        loop {
            if read_worker(&directory(worker))?.status == "stopped"
                && worker.supervisor_pid.is_none_or(supervisor_exited)
                && worker.child_pid.is_none_or(recovery::exited)
            {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .context("Session worker shutdown timed out")?
}

#[derive(Debug, Serialize, Deserialize)]
pub struct WorkerRuntimeStatus {
    pub state: String,
    pub pid: Option<u32>,
    pub tools: Option<super::runtime_status::RuntimeStatus>,
}

/// Probe only an existing worker. Never spawns one and supports older binaries
/// by returning a bounded unavailable/incompatible observation.
pub async fn runtime_status(root: &Path, session: &str) -> WorkerRuntimeStatus {
    let mut report = WorkerRuntimeStatus {
        state: "not_started".into(),
        pid: None,
        tools: None,
    };
    let worker = match current(root, session) {
        Ok(Some(worker)) => worker,
        Ok(None) => return report,
        Err(_) => {
            report.state = "metadata_unreadable".into();
            return report;
        }
    };
    if worker.session_id != session || worker.root != root {
        report.state = "metadata_mismatch".into();
        return report;
    }
    report.pid = worker.child_pid;
    if worker.status == "stopped" {
        report.state = "stopped".into();
        return report;
    }
    match tokio::time::timeout(
        Duration::from_millis(1200),
        call(&worker, &Request::RuntimeStatus),
    )
    .await
    {
        Ok(Ok(reply)) => {
            report.state = if reply.runtime_status.is_some() {
                "reachable"
            } else {
                "unsupported_status_protocol"
            }
            .into();
            report.tools = reply.runtime_status;
        }
        Ok(Err(_)) => report.state = "unavailable_or_incompatible".into(),
        Err(_) => report.state = "probe_timeout".into(),
    }
    report
}

pub async fn set_permission_mode(root: &Path, session: &str, job_id: &str, mode: &str) -> Result<()> {
    ensure!(matches!(super::session_permission_mode::parse(mode)?, crate::permissions::PermissionMode::AskPermissions | crate::permissions::PermissionMode::AcceptEdits | crate::permissions::PermissionMode::PlanMode | crate::permissions::PermissionMode::DontAsk | crate::permissions::PermissionMode::Auto), "Live mode switching supports ask, accept-edits, plan, dont-ask and configured auto; bypass requires explicit configuration");
    let worker = current(root, session)?.context("Session has no persistent worker")?;
    let job = jobs::get(root, job_id)?;
    ensure!(job.session_id == session && job.finished_ms.is_none(), "Mode change must target the active job in this session");
    call(&worker, &Request::SetPermissionMode { job_id: job_id.into(), mode: mode.into() }).await?;
    Ok(())
}

pub async fn permission_mode(root: &Path, session: &str, job_id: &str) -> Result<String> {
    Ok(permission_mode_target(root, session, job_id).await?.0)
}

/// Inspect/revoke the living owner only; never persist or restore a grant.
pub async fn bash_session(root: &Path, session: &str, revoke: bool) -> Result<Option<bool>> {
    let Some(worker) = current(root, session)? else { return Ok(None); };
    if worker.status == "stopped" || worker.child_pid.is_some_and(process_exited) { return Ok(None); }
    ensure!(worker.session_id == session && worker.root == root, "Permission owner mismatch");
    let reply = tokio::time::timeout(Duration::from_millis(1200), call(&worker, &Request::BashSession { revoke })).await??;
    ensure!(reply.permission_session_id.as_deref() == Some(session), "Permission response targets another session");
    Ok(Some(reply.bash_session.context("Worker does not support session Bash permissions")?))
}

pub async fn edit_session(root: &Path, session: &str, revoke: bool) -> Result<Option<bool>> {
    let Some(worker) = current(root, session)? else {
        return Ok(None);
    };
    if worker.status == "stopped" || worker.child_pid.is_some_and(process_exited) {
        return Ok(None);
    }
    ensure!(
        worker.session_id == session && worker.root == root,
        "Permission owner mismatch"
    );
    let reply = tokio::time::timeout(
        Duration::from_millis(1200),
        call(&worker, &Request::EditSession { revoke }),
    )
    .await??;
    ensure!(
        reply.permission_session_id.as_deref() == Some(session),
        "Permission response targets another session"
    );
    Ok(Some(reply.edit_session.context(
        "Worker does not support session edit permissions",
    )?))
}

pub async fn permission_mode_target(
    root: &Path,
    session: &str,
    job_id: &str,
) -> Result<(String, String)> {
    let reply = permission_snapshot(root, session, job_id).await?;
    Ok((
        reply
            .permission_mode
            .context("Worker did not return its permission mode")?,
        reply
            .permission_session_id
            .unwrap_or_else(|| session.to_owned()),
    ))
}

/// Read the active executor's authority without changing the frontend's next launch.
pub async fn permission_snapshot(root: &Path, session: &str, job_id: &str) -> Result<Reply> {
    let worker = current(root, session)?.context("Session has no persistent worker")?;
    let job = jobs::get(root, job_id)?;
    ensure!(
        job.session_id == session,
        "Mode query targets another session"
    );
    let reply = call(
        &worker,
        &Request::GetPermissionMode {
            job_id: job_id.into(),
        },
    )
    .await?;
    ensure!(
        reply.job_id.as_deref() == Some(job_id),
        "Permission response targets a different job"
    );
    Ok(reply)
}

pub fn run_supervisor_from_env() -> Result<bool> {
    let Some(value) = std::env::var_os(SUPERVISOR_ENV) else {
        return Ok(false);
    };
    std::env::remove_var(SUPERVISOR_ENV);
    let dir = PathBuf::from(value);
    let _lifetime = recovery::lifetime_lock(&dir, "supervisor.lock")?;
    let mut worker = read_worker(&dir)?;
    let result = supervise(&dir, &mut worker);
    worker.status = "stopped".into();
    worker.heartbeat_ms = jobs::now();
    worker.error = result.err().map(|error| format!("{error:#}"));
    if let (Some(error), Some(id)) = (&worker.error, &worker.active_job) {
        if let Ok(job_dir) = jobs::directory(&worker.root, id) {
            if let Ok(mut job) = jobs::read_job(&job_dir) {
                if job.finished_ms.is_none() {
                    job.status = "failed".into();
                    job.error = Some(error.clone());
                    job.finished_ms = Some(jobs::now());
                    job.heartbeat_ms = jobs::now();
                    job.exit_code = Some(1);
                    let _ = jobs::save(&job_dir.join("state.json"), &job);
                }
            }
        }
    }
    SessionClaim::release(&worker.root, &worker.session_id, &worker.id)?;
    jobs::save(&dir.join("worker.json"), &worker)?;
    Ok(true)
}
/// Only the engine has an outstanding Child handle here. The cancellation
/// helper runs synchronously on this same thread. Peek before reaping so the
/// engine's Child retains its status even when it exits during this pass.
#[cfg(target_os = "linux")]
fn reap_adopted_children(engine: u32) -> std::io::Result<()> {
    // A stream of exits must not starve the worker heartbeat or cancellation.
    for _ in 0..256 {
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let result = unsafe {
            libc::waitid(
                libc::P_ALL,
                0,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if result == -1 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        let pid = unsafe { info.si_pid() };
        if pid == 0 || pid == engine as i32 {
            break;
        }
        if unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) } == -1 {
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
    Ok(())
}

fn supervise(dir: &Path, worker: &mut Worker) -> Result<()> {
    let mut command = engine_command(&worker.executable, dir, &worker.workspace);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(fs::File::create(dir.join("stderr.log"))?));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000 | 0x00000200);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 { return Err(std::io::Error::last_os_error()); }
                Ok(())
            });
        }
    }
    // Publish ownership before the host exists. The host reads this record at
    // startup, and a record that does not yet name its supervisor leaves it
    // unable to notice that the owner is gone if the record is later damaged.
    worker.supervisor_pid = Some(std::process::id());
    jobs::save(&dir.join("worker.json"), worker)?;
    // Orphaned grandchildren must be reaped before another MCP owner starts.
    #[cfg(target_os = "linux")]
    if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } == -1 {
        return Err(std::io::Error::last_os_error().into());
    }
    struct Owner(
        std::process::Child,
        #[cfg(target_os = "linux")] String,
        #[cfg(target_os = "linux")] PathBuf,
        #[cfg(windows)] crate::terminal::TerminalJob,
    );
    impl Drop for Owner {
        fn drop(&mut self) {
            #[cfg(windows)]
            while let Err(error) = self.1.terminate_and_wait() {
                tracing::error!(%error, "Waiting for worker job cleanup");
                std::thread::sleep(Duration::from_secs(1));
            }
            #[cfg(target_os = "linux")]
            if let Err(error) = crate::mcp::process::drain_worker(&self.1, self.2.parent().unwrap()) {
                let message = format!("MCP worker {} could not be stopped: {error}", self.1);
                tracing::error!("{message}");
                // The detached supervisor has no stderr subscriber.
                if let Ok(mut log) = fs::OpenOptions::new().append(true).open(self.2.join("stderr.log")) {
                    let _ = writeln!(log, "{message}");
                }
                return; // The engine itself may still be live; wait() would hang.
            }
            #[cfg(all(unix, not(target_os = "linux")))]
            {
                loop {
                    match crate::mcp::process::drain_worker_session(self.0.id() as i32) {
                        Ok(true) => break,
                        Ok(false) => {}
                        Err(error) => tracing::error!(%error, "Checking worker process groups"),
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            let _ = self.0.wait();
        }
    }
    let child = command.spawn()?;
    #[cfg(windows)]
    let job = {
        use std::os::windows::io::AsRawHandle;
        match crate::terminal::TerminalJob::assign_worker(child.as_raw_handle()) {
            Ok(job) => job,
            Err(error) => {
                let mut child = child;
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
        }
    };
    let mut child = Owner(
        child,
        #[cfg(target_os = "linux")]
        worker.id.clone(),
        #[cfg(target_os = "linux")]
        dir.to_path_buf(),
        #[cfg(windows)]
        job,
    );
    worker.child_pid = Some(child.0.id());
    worker.status = "running".into();
    let mut cancelling: Option<(String, std::time::Instant)> = None;
    loop {
        #[cfg(target_os = "linux")]
        reap_adopted_children(child.0.id())?;
        let exited = child.0.try_wait()?;
        let mut retry_state_write = false;
        worker.active_job = fs::read(dir.join("active.json"))
            .ok()
            .map(|bytes| serde_json::from_slice(&bytes))
            .transpose()?;
        if let Some(id) = &worker.active_job {
            let job_dir = jobs::directory(&worker.root, id)?;
            let mut job = jobs::read_job(&job_dir)?;
            if job.finished_ms.is_none() {
                let cancel = job_dir.join("cancel").exists();
                let complete = fs::read(job_dir.join("completion.json")).ok();
                if complete.is_some() || exited.is_some() {
                    let completion: Option<Option<String>> = complete
                        .map(|bytes| serde_json::from_slice(&bytes))
                        .transpose()?;
                    let successful = matches!(completion, Some(None));
                    let error = completion.flatten();
                    // A bare "No" to an approval stops the turn like Esc does.
                    let declined = error
                        .as_deref()
                        .is_some_and(|error| error.contains("Tool permission interrupted the turn"));
                    job.status = if successful {
                        "completed"
                    } else if cancel || (declined && exited.is_none()) {
                        "cancelled"
                    } else if exited.is_some() || error.is_some() {
                        "failed"
                    } else {
                        "completed"
                    }
                    .into();
                    job.error = error.or_else(|| {
                        exited.filter(|_| !successful).map(|status| format!("Session worker exited unexpectedly: {status}"))
                    });
                    job.exit_code = Some(if job.status == "completed" { 0 } else { 1 });
                    job.finished_ms = Some(jobs::now());
                } else {
                    job.status = "running".into();
                    if cancel {
                        if cancelling
                            .as_ref()
                            .is_none_or(|(previous, _)| previous != id)
                        {
                            cancelling = Some((id.clone(), std::time::Instant::now()));
                        }
                        if cancelling.as_ref().unwrap().1.elapsed() >= Duration::from_secs(2) {
                            #[cfg(windows)]
                            {
                                // taskkill /T follows parent PIDs even after a service left the job.
                                let _ = child.1.terminate();
                            }
                            #[cfg(unix)]
                            {
                                let _ = Command::new("kill")
                                    .args(["-TERM", "--", &format!("-{}", child.0.id())])
                                    .status();
                            }
                            let _ = child.0.kill();
                        }
                    }
                }
                job.heartbeat_ms = jobs::now();
                if let Err(error) = jobs::save(&job_dir.join("state.json"), &job) {
                    if submit_cancel_path(worker, id)?.try_exists()? {
                        // A published, ungranted job can share the worker's transient
                        // storage failure. Retain ownership and retry the state write.
                        retry_state_write = true;
                    } else {
                        return Err(error);
                    }
                }
            }
            if exited.is_some()
                && !retry_state_write
                && submit_cancel_path(worker, id)?.try_exists()?
            {
                release_active(worker, id)?;
                worker.active_job = None;
            }
        } else {
            cancelling = None;
        }
        worker.heartbeat_ms = jobs::now();
        jobs::save(&dir.join("worker.json"), worker)?;
        if exited.is_some() && !retry_state_write {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

static EVENT_SINK: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);
pub fn set_event_sink(path: Option<PathBuf>) {
    *EVENT_SINK.lock().unwrap() = path;
}
pub fn emit_event(value: &serde_json::Value) -> Result<bool> {
    let sink = EVENT_SINK.lock().unwrap();
    let Some(path) = sink.as_ref() else {
        return Ok(false);
    };
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    let mut file = fs::OpenOptions::new().append(true).open(path)?;
    file.write_all(&bytes)?;
    file.flush()?;
    Ok(true)
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::{
        Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL},
        Security::{
            Authorization::{GetSecurityInfo, SE_KERNEL_OBJECT},
            EqualSid, GetAce, GetTokenInformation, TokenUser, ACCESS_ALLOWED_ACE, ACL,
            DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, TOKEN_QUERY, TOKEN_USER,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };

    #[tokio::test]
    async fn named_pipe_dacl_grants_only_current_token_user() {
        let name = format!(r"\\.\pipe\deepseek-code-acl-test-{}", uuid::Uuid::new_v4());
        let pipe = secure_pipe(&name, true).unwrap();
        unsafe {
            let mut descriptor = PSECURITY_DESCRIPTOR::default();
            let mut acl: *mut ACL = std::ptr::null_mut();
            GetSecurityInfo(
                HANDLE(pipe.as_raw_handle()),
                SE_KERNEL_OBJECT,
                DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(&mut acl),
                None,
                Some(&mut descriptor),
            )
            .ok()
            .unwrap();
            assert!(!acl.is_null(), "a null DACL would grant everyone access");
            assert_eq!((*acl).AceCount, 1, "no inherited Everyone or group ACEs");
            let mut ace = std::ptr::null_mut();
            GetAce(acl, 0, &mut ace).unwrap();
            let ace = &*(ace.cast::<ACCESS_ALLOWED_ACE>());
            assert_eq!(ace.Header.AceType, 0, "expected ACCESS_ALLOWED_ACE");
            let mut token = HANDLE::default();
            OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).unwrap();
            let mut size = 0;
            let _ = GetTokenInformation(token, TokenUser, None, 0, &mut size);
            let mut buffer = vec![0usize; (size as usize).div_ceil(std::mem::size_of::<usize>())];
            GetTokenInformation(
                token,
                TokenUser,
                Some(buffer.as_mut_ptr().cast()),
                size,
                &mut size,
            )
            .unwrap();
            let user = &*buffer.as_ptr().cast::<TOKEN_USER>();
            EqualSid(
                PSID((&ace.SidStart as *const u32).cast_mut().cast()),
                user.User.Sid,
            )
            .unwrap();
            CloseHandle(token).unwrap();
            let _ = LocalFree(HLOCAL(descriptor.0));
        }
    }
}

#[cfg(test)]
mod settle_tests {
    use super::*;
    #[cfg(unix)]
    #[test]
    fn unix_endpoint_fits_the_socket_path_limit() {
        let id = uuid::Uuid::new_v4().to_string();
        let endpoint = worker_endpoint(&id).unwrap();
        assert!(endpoint.contains("deepseek-code"), "{endpoint}");
        assert!(endpoint.contains(&id.replace('-', "")), "{endpoint}");
        assert!(!endpoint.contains("claude"), "{endpoint}");
        assert!(
            endpoint.len() < SUN_PATH_LIMIT,
            "{endpoint} has {} bytes",
            endpoint.len()
        );
    }

    #[cfg(unix)]
    #[test]
    fn long_temp_directory_falls_back_to_a_short_one() {
        let long = PathBuf::from("/").join("x".repeat(80));
        let endpoint = socket_endpoint(
            "0123456789abcdef0123456789abcdef",
            [long, PathBuf::from("/tmp")],
        )
        .unwrap();
        assert_eq!(
            Path::new(&endpoint).parent(),
            Some(Path::new("/tmp")),
            "{endpoint}"
        );
        assert!(endpoint.len() < SUN_PATH_LIMIT, "{endpoint}");
    }

    #[cfg(windows)]
    #[test]
    fn windows_endpoint_is_named_after_the_product() {
        let endpoint = worker_endpoint("fixture-id").unwrap();
        assert!(endpoint.contains("deepseek-code"), "{endpoint}");
        assert!(endpoint.contains("fixture-id"), "{endpoint}");
        assert!(!endpoint.contains("claude"), "{endpoint}");
    }

    #[test]
    fn startup_failure_prefers_recorded_error_then_host_stderr() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            startup_failure(Some("supervisor error"), dir.path()),
            "supervisor error"
        );
        fs::write(
            dir.path().join("stderr.log"),
            "banner\n\nSession host failed: path must be shorter than SUN_LEN\n",
        )
        .unwrap();
        assert_eq!(
            startup_failure(None, dir.path()),
            "Session host failed: path must be shorter than SUN_LEN"
        );
    }

    #[test]
    fn session_worker_commands_drop_inherited_worker_state() {
        let dir = Path::new("fixture-session");
        // Both processes belong to a new session: a parent's job directory,
        // model snapshot and auto-route decision must not follow them.
        for command in [
            supervisor_command(Path::new("fixture"), dir),
            engine_command(Path::new("fixture"), dir, Path::new("workspace")),
        ] {
            let envs: Vec<_> = command.get_envs().collect();
            for name in jobs::INTERNAL_ENV {
                assert!(
                    envs.iter()
                        .any(|(entry, value)| *entry == name && value.is_none()),
                    "{name} was not stripped"
                );
            }
        }
        let supervisor = supervisor_command(Path::new("fixture"), dir);
        assert!(supervisor.get_envs().any(|(name, value)| name == SUPERVISOR_ENV
            && value == Some(dir.as_os_str())));
        let engine = engine_command(Path::new("fixture"), dir, Path::new("workspace"));
        assert!(engine
            .get_envs()
            .any(|(name, value)| name == HOST_ENV && value == Some(dir.as_os_str())));
        assert!(engine
            .get_envs()
            .any(|(name, value)| name == SUPERVISOR_ENV && value.is_none()));
        // The host learns its owner out of band: the record it starts with can
        // still lack the supervisor pid, and damage to it must not be able to
        // hide the pid for good.
        let pid = std::process::id().to_string();
        assert!(
            engine.get_envs().any(|(name, value)| name == SUPERVISOR_PID_ENV
                && value == Some(std::ffi::OsStr::new(&pid))),
            "the host was not told which supervisor owns it"
        );
        assert!(
            supervisor_command(Path::new("fixture"), dir)
                .get_envs()
                .all(|(name, _)| name != SUPERVISOR_PID_ENV),
            "only the host should receive the supervisor pid"
        );
    }

    fn exited_pid() -> u32 {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--list")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    }

    #[cfg(unix)]
    #[test]
    fn exec_parent_reaps_only_its_exited_supervisor() {
        use rustix::process::{waitpid, Pid, WaitOptions};
        use std::{os::unix::process::CommandExt, process::Command, time::Instant};

        const STAGE: &str = "DCL_TEST_SUPERVISOR_EXEC_STAGE";
        const TEST: &str =
            "services::session_worker::settle_tests::exec_parent_reaps_only_its_exited_supervisor";
        let mut helper = Command::new(std::env::current_exe().unwrap());
        helper.args(["--exact", TEST, "--nocapture"]);
        match std::env::var(STAGE).as_deref() {
            Ok("launch") => {
                let sibling = Command::new("sh").args(["-c", "exit 42"]).spawn().unwrap();
                let supervisor = Command::new("true").spawn().unwrap();
                let error = helper
                    .env(STAGE, "reap")
                    .env("DCL_TEST_SUPERVISOR_PID", supervisor.id().to_string())
                    .env("DCL_TEST_SIBLING_PID", sibling.id().to_string())
                    .exec();
                panic!("exec failed: {error}");
            }
            Ok("reap") => {
                let pid = |key| std::env::var(key).unwrap().parse::<i32>().unwrap();
                let supervisor = pid("DCL_TEST_SUPERVISOR_PID");
                let deadline = Instant::now() + Duration::from_secs(3);
                while !supervisor_exited(supervisor as u32) {
                    assert!(
                        Instant::now() < deadline,
                        "supervisor {supervisor} still present"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
                let supervisor = Pid::from_raw(supervisor).unwrap();
                assert!(matches!(
                    waitpid(Some(supervisor), WaitOptions::NOHANG),
                    Err(rustix::io::Errno::CHILD)
                ));
                let sibling = Pid::from_raw(pid("DCL_TEST_SIBLING_PID")).unwrap();
                let (reaped, status) = waitpid(Some(sibling), WaitOptions::empty())
                    .unwrap()
                    .unwrap();
                assert_eq!((reaped, status.exit_status()), (sibling, Some(42)));
                println!("verified both child statuses after exec");
            }
            _ => {
                let output = helper.env(STAGE, "launch").output().unwrap();
                assert!(
                    output.status.success()
                        && String::from_utf8_lossy(&output.stdout)
                            .contains("verified both child statuses after exec"),
                    "{output:?}"
                );
            }
        }
    }

    fn job(root: &Path, session: &str, pid: u32, status: &str, heartbeat_ms: u64) -> Job {
        let id = uuid::Uuid::new_v4().to_string();
        let dir = jobs::directory(root, &id).unwrap();
        fs::create_dir_all(&dir).unwrap();
        let job = Job {
            id, foreground: false, parent_session_id: session.into(), session_id: session.into(),
            title: "fixture".into(), status: status.into(), supervisor_pid: Some(pid), child_pid: Some(pid),
            started_ms: jobs::now(), heartbeat_ms, finished_ms: None, exit_code: None, error: None,
            launched: true,
        };
        jobs::save(&dir.join("state.json"), &job).unwrap();
        job
    }

    #[test]
    fn exited_processes_release_the_session_but_live_ones_keep_it() {
        let dir = tempfile::tempdir().unwrap();
        let session = uuid::Uuid::new_v4().to_string();

        let dead = job(dir.path(), &session, exited_pid(), "running", 0);
        let settled = settle_session(dir.path(), &session).unwrap();
        assert!(settled.active.is_none());
        let failed = jobs::get(dir.path(), &dead.id).unwrap();
        assert_eq!(failed.status, "failed");
        assert!(failed.finished_ms.is_some());

        let alive = job(dir.path(), &session, std::process::id(), "running", 0);
        let settled = settle_session(dir.path(), &session).unwrap();
        let active = settled.active.unwrap();
        assert_eq!((active.id.as_str(), active.status.as_str()), (alive.id.as_str(), "unresponsive"));
        assert!(jobs::get(dir.path(), &alive.id).unwrap().finished_ms.is_none());

        // Exited processes need no wait for the heartbeat to expire.
        let crashed = job(dir.path(), &session, exited_pid(), "running", jobs::now());
        settle_session(dir.path(), &session).unwrap();
        assert_eq!(jobs::get(dir.path(), &crashed.id).unwrap().status, "failed");

        let running = job(dir.path(), &session, std::process::id(), "running", jobs::now());
        let active = settle_session(dir.path(), &session).unwrap().active.unwrap();
        assert_eq!((active.id.as_str(), active.status.as_str()), (running.id.as_str(), "running"));

        let other = uuid::Uuid::new_v4().to_string();
        assert!(settle_session(dir.path(), &other).unwrap().active.is_none());
    }
}

#[cfg(test)]
mod runtime_status_tests {
    use super::*;
    #[tokio::test]
    async fn runtime_status_never_starts_worker_and_bounds_old_or_unresponsive_protocols() {
        let dir = tempfile::tempdir().unwrap();
        let session = uuid::Uuid::new_v4().to_string();
        assert_eq!(
            runtime_status(dir.path(), &session).await.state,
            "not_started"
        );
        assert!(!dir.path().join("state/workers").exists());
        for behavior in ["old", "unresponsive"] {
            let id = uuid::Uuid::new_v4().to_string();
            let endpoint = if cfg!(windows) {
                format!(r"\\.\pipe\deepseek-code-status-{id}")
            } else {
                dir.path()
                    .join(format!("{id}.sock"))
                    .to_string_lossy()
                    .into_owned()
            };
            let worker = Worker {
                id: id.clone(),
                session_id: session.clone(),
                root: dir.path().into(),
                workspace: dir.path().into(),
                executable: std::env::current_exe().unwrap(),
                endpoint,
                status: "running".into(),
                supervisor_pid: None,
                child_pid: None,
                heartbeat_ms: 0,
                active_job: None,
                error: None,
            };
            std::fs::create_dir_all(directory(&worker)).unwrap();
            jobs::save(&directory(&worker).join("worker.json"), &worker).unwrap();
            jobs::save(
                &worker_path(dir.path(), &session)
                    .unwrap()
                    .join("current.json"),
                &id,
            )
            .unwrap();
            let mut listener = Listener::bind(&worker).unwrap();
            let server = tokio::spawn(async move {
                let stream = listener.accept().await.unwrap();
                let (stream, _) = read_request(stream).await.unwrap();
                if behavior == "old" {
                    reply(stream, &Reply::ok(None)).await.unwrap();
                } else {
                    let _stream = stream;
                    std::future::pending::<()>().await;
                }
            });
            let report = runtime_status(dir.path(), &session).await;
            assert_eq!(
                report.state,
                if behavior == "old" {
                    "unsupported_status_protocol"
                } else {
                    "probe_timeout"
                }
            );
            assert!(report.tools.is_none());
            server.abort();
        }
    }
}

#[cfg(test)]
mod active_marker_tests {
    use super::*;
    fn new_worker(root: &Path) -> Worker {
        Worker {
            id: uuid::Uuid::new_v4().to_string(),
            session_id: uuid::Uuid::new_v4().to_string(),
            root: root.into(),
            workspace: root.into(),
            executable: std::env::current_exe().unwrap(),
            endpoint: String::new(),
            status: "running".into(),
            supervisor_pid: None,
            child_pid: None,
            heartbeat_ms: jobs::now(),
            active_job: None,
            error: None,
        }
    }
    fn prepare(root: &Path) -> Worker {
        let worker = new_worker(root);
        fs::create_dir_all(directory(&worker)).unwrap();
        jobs::save(&directory(&worker).join("worker.json"), &worker).unwrap();
        worker
    }
    fn finish(worker: &Worker, id: &str) {
        let dir = jobs::directory(&worker.root, id).unwrap();
        let mut job = jobs::read_job(&dir).unwrap();
        job.finished_ms = Some(jobs::now());
        job.status = "completed".into();
        jobs::save(&dir.join("state.json"), &job).unwrap();
    }
    fn active(worker: &Worker) -> String {
        serde_json::from_slice(&fs::read(directory(worker).join("active.json")).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn dropping_prepared_submit_preserves_intent_without_publishing() -> Result<()> {
        let root = tempfile::tempdir()?;
        let worker = prepare(root.path());
        let id = uuid::Uuid::new_v4().to_string();
        record_unattached_submit(&worker, &id)?;
        let (client, server) = tokio::io::duplex(4096);
        let mut server: LocalStream = Box::new(server);
        let (begun, client) = tokio::join!(
            begin_foreground_job(&worker, &id, "prompt", &mut server),
            async {
                let (stream, response) = read_reply(Box::new(client)).await?;
                assert_eq!(response.checked()?.prepared_job.unwrap().id, id);
                assert!(!jobs::directory(root.path(), &id)?
                    .join("state.json")
                    .exists());
                drop(stream);
                Ok::<_, anyhow::Error>(())
            }
        );
        client?;
        assert!(begun.is_err());
        assert!(submit_cancel_path(&worker, &id)?.is_file());
        assert!(!jobs::directory(root.path(), &id)?.exists());
        assert!(!directory(&worker).join("active.json").exists());
        Ok(())
    }

    #[tokio::test]
    async fn published_submit_without_start_grant_takes_cancelled_completion_path() -> Result<()> {
        let root = tempfile::tempdir()?;
        let worker = prepare(root.path());
        let id = uuid::Uuid::new_v4().to_string();
        record_unattached_submit(&worker, &id)?;
        let (client, server) = tokio::io::duplex(4096);
        let mut server: LocalStream = Box::new(server);
        let dir = jobs::directory(root.path(), &id)?;
        let (begun, client) = tokio::join!(
            begin_foreground_job(&worker, &id, "prompt", &mut server),
            async {
                let (stream, _) = read_reply(Box::new(client)).await?;
                let stream = acknowledge_attachment(stream, &id).await?;
                assert_eq!(active(&worker), id);
                assert!(submit_cancel_path(&worker, &id)?.is_file());
                drop(stream);
                tokio::time::timeout(Duration::from_secs(2), async {
                    while !dir.join("completion.json").exists() {
                        tokio::task::yield_now().await;
                    }
                })
                .await?;
                assert!(dir.join("cancel").is_file());
                // Acknowledge completion as the supervisor would.
                finish(&worker, &id);
                Ok::<_, anyhow::Error>(())
            }
        );
        client?;
        assert!(begun.is_err());
        assert!(submit_cancel_path(&worker, &id)?.is_file());
        assert!(!directory(&worker).join("active.json").exists());
        Ok(())
    }

    #[test]
    fn cancellation_after_publication_stops_dispatch_of_only_that_submit() -> Result<()> {
        let root = tempfile::tempdir()?;
        let worker = prepare(root.path());
        let id = uuid::Uuid::new_v4().to_string();
        let other = uuid::Uuid::new_v4().to_string();
        cancel_pending_submit(&worker, &other)?;
        begin_job(&worker, &id, "prompt")?;
        check_turn_start(&worker, &id)?;
        cancel_pending_submit(&worker, &id)?;
        assert!(check_turn_start(&worker, &id).is_err());
        assert_eq!(
            fs::read(jobs::directory(root.path(), &id)?.join("cancel"))?,
            b"cancel"
        );
        Ok(())
    }

    #[test]
    fn idle_job_records_the_child_selected_before_retirement() -> Result<()> {
        let root = tempfile::tempdir()?;
        let worker = prepare(root.path());
        let stores = crate::db::session_store::Stores::open(root.path())?;
        stores.create(&worker.session_id, Default::default())?;
        let id = uuid::Uuid::new_v4().to_string();
        let retained = stores.create(&id, Default::default())?;
        retained.delete()?;
        let replacement = stores.create(&id, Default::default())?;
        let job_id = uuid::Uuid::new_v4().to_string();
        let job = begin_job_with_target(&worker, &job_id, "wake", Some(&retained))?;
        let Some(JobChild::Bound {
            id: target,
            incarnation,
        }) = job_child(root.path(), &job)?
        else {
            anyhow::bail!("Missing idle child identity");
        };
        assert_eq!(target, id);
        assert_eq!(incarnation, retained.incarnation());
        assert_ne!(incarnation, replacement.incarnation());
        assert!(jobs::authorize_attachment(root.path(), &job, &worker.session_id).is_err());
        Ok(())
    }

    #[test]
    fn next_turn_starts_once_previous_job_finished() {
        let root = tempfile::tempdir().unwrap();
        let worker = prepare(root.path());
        let first = uuid::Uuid::new_v4().to_string();
        let second = uuid::Uuid::new_v4().to_string();
        begin_job(&worker, &first, "a").unwrap();
        finish(&worker, &first);
        begin_job(&worker, &second, "b").unwrap();
        assert_eq!(active(&worker), second);
    }

    #[test]
    fn running_job_still_blocks_next_turn() {
        let root = tempfile::tempdir().unwrap();
        let worker = prepare(root.path());
        begin_job(&worker, &uuid::Uuid::new_v4().to_string(), "a").unwrap();
        let error = begin_job(&worker, &uuid::Uuid::new_v4().to_string(), "b").unwrap_err();
        assert!(
            error.to_string().contains("already executing a turn"),
            "{error}"
        );
    }

    #[test]
    fn release_keeps_another_turns_marker() {
        let root = tempfile::tempdir().unwrap();
        let worker = prepare(root.path());
        let first = uuid::Uuid::new_v4().to_string();
        let second = uuid::Uuid::new_v4().to_string();
        begin_job(&worker, &first, "a").unwrap();
        finish(&worker, &first);
        begin_job(&worker, &second, "b").unwrap();
        release_active(&worker, &first).unwrap();
        assert_eq!(active(&worker), second);
        release_active(&worker, &second).unwrap();
        assert!(!directory(&worker).join("active.json").exists());
    }
}

#[cfg(test)]
mod current_session_tests {
    use super::*;

    #[test]
    fn current_rejects_a_worker_record_for_another_session() {
        let dir = tempfile::tempdir().unwrap();
        let session = "11111111-1111-4111-8111-111111111111";
        let other = "22222222-2222-4222-8222-222222222222";
        let id = "33333333-3333-4333-8333-333333333333";
        let base = worker_path(dir.path(), session).unwrap();
        let worker_dir = base.join(id);
        std::fs::create_dir_all(&worker_dir).unwrap();
        std::fs::write(base.join("current.json"), serde_json::to_vec(&id).unwrap()).unwrap();
        let worker = Worker {
            id: id.into(),
            session_id: other.into(),
            root: dir.path().to_owned(),
            workspace: dir.path().to_owned(),
            executable: dir.path().join("dcl"),
            endpoint: "test".into(),
            status: "running".into(),
            supervisor_pid: None,
            child_pid: None,
            heartbeat_ms: 0,
            active_job: None,
            error: None,
        };
        std::fs::write(
            worker_dir.join("worker.json"),
            serde_json::to_vec(&worker).unwrap(),
        )
        .unwrap();
        let error = current(dir.path(), session).unwrap_err();
        assert!(format!("{error:#}").contains("another session"));
    }

    #[tokio::test]
    async fn wait_for_worker_stopped_succeeds_when_stopped_and_times_out_when_stuck() {
        let dir = tempfile::tempdir().unwrap();
        let session = "11111111-1111-4111-8111-111111111111";
        let id = "33333333-3333-4333-8333-333333333333";
        let base = worker_path(dir.path(), session).unwrap();
        let worker_dir = base.join(id);
        std::fs::create_dir_all(&worker_dir).unwrap();
        let worker = Worker {
            id: id.into(),
            session_id: session.into(),
            root: dir.path().to_owned(),
            workspace: dir.path().to_owned(),
            executable: dir.path().join("dcl"),
            endpoint: "test".into(),
            status: "running".into(),
            supervisor_pid: None,
            child_pid: None,
            heartbeat_ms: 0,
            active_job: None,
            error: None,
        };
        jobs::save(&worker_dir.join("worker.json"), &worker).unwrap();

        let err = wait_for_worker_stopped(&worker, Duration::from_millis(120))
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("Session worker shutdown timed out"));

        let mut stopped = worker.clone();
        stopped.status = "stopped".into();
        let writer_dir = worker_dir.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            jobs::save(&writer_dir.join("worker.json"), &stopped).unwrap();
        });
        wait_for_worker_stopped(&worker, Duration::from_secs(2))
            .await
            .unwrap();
    }
}
