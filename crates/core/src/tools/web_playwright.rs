//! Optional shared headless local Chrome fallback driven by Playwright.
//!
//! Multiple `dcl` and `dcd` processes sharing the same `<DATA_DIR>` reuse a
//! single detached headless Chrome daemon backed by a persistent (non-isolated)
//! Chrome profile under `<DATA_DIR>/cache/webfetch-chrome-profile/` so site
//! caches, bundles, and cookies are reused across visits. The daemon exits
//! automatically after an idle period (default 5 minutes).
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};

const PLAYWRIGHT_FETCH_TIMEOUT: Duration = Duration::from_secs(45);
const DAEMON_START_TIMEOUT: Duration = Duration::from_secs(12);
const DAEMON_HEALTH_TIMEOUT: Duration = Duration::from_millis(800);
const DEFAULT_IDLE_TIMEOUT_MS: u64 = 5 * 60 * 1000;

pub(crate) const MISSING_PLAYWRIGHT_MARKER: &str =
    "Neither playwright-core nor playwright is installed for Node.js";

pub(crate) fn missing_playwright_reminder(urls: &[String]) -> String {
    let mut out = String::from(
        "<system-reminder>\nWebFetch Playwright fallback is enabled, but `playwright-core` is not installed for Node.js. Install it first with `npm i -g playwright-core` via Bash, then retry WebFetch on the blocked URL instead of abandoning the primary source.",
    );
    if !urls.is_empty() {
        out.push_str("\nurl:");
        for url in urls {
            out.push_str("\n- ");
            out.push_str(url);
        }
    }
    out.push_str("\n</system-reminder>");
    out
}

#[derive(Debug, Clone)]
pub(super) struct PlaywrightFetchOutput {
    pub final_url: String,
    pub content_type: String,
    pub bytes: Vec<u8>,
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct DaemonState {
    port: u16,
    token: String,
    pid: u32,
    #[serde(default)]
    chrome_path: String,
    #[serde(default)]
    proxy: String,
}

#[derive(Debug, Deserialize)]
struct ScriptOutput {
    ok: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    status: Option<u16>,
    #[serde(default, rename = "finalUrl")]
    final_url: Option<String>,
    #[serde(default, rename = "contentType")]
    content_type: Option<String>,
    #[serde(default)]
    html: Option<String>,
}

/// Detached Node.js daemon script that launches a single persistent
/// (non-isolated) headless Chrome context, serves authenticated loopback
/// `POST /fetch` requests shared across `dcl`/`dcd`, and exits automatically
/// after `idleMs` of inactivity.
const PLAYWRIGHT_DAEMON_SCRIPT: &str = r#"
const fs = require('fs');
const http = require('http');
const path = require('path');
const { execSync } = require('child_process');

function loadPlaywright() {
  const candidates = ['playwright-core', 'playwright'];
  for (const name of candidates) {
    try { return require(name); } catch (_) {}
  }
  const extraDirs = [];
  if (process.env.NODE_PATH) {
    for (const dir of process.env.NODE_PATH.split(path.delimiter)) {
      if (dir) extraDirs.push(dir);
    }
  }
  if (process.platform === 'win32' && process.env.APPDATA) {
    extraDirs.push(path.join(process.env.APPDATA, 'npm', 'node_modules'));
  } else {
    extraDirs.push('/usr/local/lib/node_modules', '/usr/lib/node_modules');
  }
  for (const dir of extraDirs) {
    for (const name of candidates) {
      const full = path.join(dir, name);
      if (fs.existsSync(full)) {
        try { return require(full); } catch (_) {}
      }
    }
  }
  try {
    const globalRoot = execSync('npm root -g', {
      encoding: 'utf8',
      timeout: 3000,
      stdio: ['ignore', 'pipe', 'ignore'],
      windowsHide: true,
    }).trim();
    if (globalRoot) {
      for (const name of candidates) {
        const full = path.join(globalRoot, name);
        if (fs.existsSync(full)) {
          try { return require(full); } catch (_) {}
        }
      }
    }
  } catch (_) {}
  throw new Error('Neither playwright-core nor playwright is installed for Node.js (install via `npm i -g playwright-core`)');
}

(async () => {
  const statePath = process.argv[1];
  const profileDir = process.argv[2];
  const token = process.argv[3];
  const chromePath = process.argv[4] || '';
  const proxyServer = process.argv[5] || '';
  const idleMs = Math.max(5000, Number(process.argv[6] || '300000'));

  fs.mkdirSync(path.dirname(statePath), { recursive: true });
  fs.mkdirSync(profileDir, { recursive: true });

  const pw = loadPlaywright();
  const launchOpts = {
    headless: true,
    viewport: { width: 1280, height: 800 },
    locale: 'en-US',
  };
  if (chromePath) {
    launchOpts.executablePath = chromePath;
  } else {
    launchOpts.channel = 'chrome';
  }
  if (proxyServer) {
    launchOpts.proxy = { server: proxyServer };
  }

  let context = await pw.chromium.launchPersistentContext(profileDir, launchOpts);
  let activeRequests = 0;
  let lastActivity = Date.now();
  let shuttingDown = false;

  const cleanupState = () => {
    try {
      const raw = fs.readFileSync(statePath, 'utf8');
      const current = JSON.parse(raw);
      if (current && current.token === token) {
        fs.unlinkSync(statePath);
      }
    } catch (_) {}
  };

  const shutdown = async () => {
    if (shuttingDown) return;
    shuttingDown = true;
    cleanupState();
    try { server.close(); } catch (_) {}
    try { if (context) await context.close(); } catch (_) {}
    process.exit(0);
  };

  const idleTimer = setInterval(() => {
    if (!shuttingDown && activeRequests === 0 && Date.now() - lastActivity >= idleMs) {
      clearInterval(idleTimer);
      shutdown();
    }
  }, Math.min(15000, Math.max(1000, Math.floor(idleMs / 4))));
  idleTimer.unref();

  context.on('close', () => {
    if (!shuttingDown) {
      cleanupState();
      process.exit(0);
    }
  });

  const handleFetch = async (targetUrl, timeoutMs) => {
    const page = await context.newPage();
    try {
      await page.route('**/*', (route) => {
        const url = route.request().url();
        if (!url.startsWith('http://') && !url.startsWith('https://')) {
          return route.abort();
        }
        const type = route.request().resourceType();
        if (type === 'media' || type === 'font') {
          return route.abort();
        }
        return route.continue();
      });
      const response = await page.goto(targetUrl, {
        waitUntil: 'domcontentloaded',
        timeout: timeoutMs,
      });
      try {
        await page.waitForLoadState('networkidle', { timeout: 5000 });
      } catch (_) {}
      const status = response ? response.status() : 0;
      const headers = response ? response.headers() : {};
      const contentType = headers['content-type'] || 'text/html; charset=utf-8';
      const finalUrl = page.url() || targetUrl;
      const html = await page.content();
      return { ok: true, status, finalUrl, contentType, html };
    } finally {
      try { await page.close(); } catch (_) {}
    }
  };

  const server = http.createServer((req, res) => {
    if (req.method === 'GET' && req.url === '/health') {
      res.writeHead(200, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify({ ok: true, pid: process.pid }));
      return;
    }
    if (req.method === 'POST' && req.url === '/fetch') {
      if (req.headers['x-auth-token'] !== token) {
        res.writeHead(401, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify({ ok: false, error: 'Unauthorized' }));
        return;
      }
      let body = '';
      req.on('data', (chunk) => { body += chunk; });
      req.on('end', async () => {
        activeRequests += 1;
        lastActivity = Date.now();
        try {
          const payload = JSON.parse(body || '{}');
          const url = String(payload.url || '');
          const timeoutMs = Number(payload.timeoutMs || '30000');
          const result = await handleFetch(url, timeoutMs);
          res.writeHead(200, { 'Content-Type': 'application/json' });
          res.end(JSON.stringify(result));
        } catch (err) {
          res.writeHead(200, { 'Content-Type': 'application/json' });
          res.end(JSON.stringify({
            ok: false,
            error: err && err.message ? String(err.message) : String(err),
          }));
        } finally {
          activeRequests = Math.max(0, activeRequests - 1);
          lastActivity = Date.now();
        }
      });
      return;
    }
    res.writeHead(404);
    res.end();
  });

  server.listen(0, '127.0.0.1', () => {
    const addr = server.address();
    const state = {
      port: addr.port,
      token,
      pid: process.pid,
      chromePath,
      proxy: proxyServer,
    };
    const tmp = `${statePath}.${process.pid}.tmp`;
    fs.writeFileSync(tmp, JSON.stringify(state));
    fs.renameSync(tmp, statePath);
  });

  process.on('SIGINT', shutdown);
  process.on('SIGTERM', shutdown);
})().catch((err) => {
  try {
    const statePath = process.argv[1];
    if (statePath) {
      fs.writeFileSync(`${statePath}.err`, err && err.message ? String(err.message) : String(err));
    }
  } catch (_) {}
  process.exit(1);
});
"#;

/// Detect a local Google Chrome / Chromium executable path when none is
/// explicitly configured.
pub(super) fn detect_local_chrome() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        let mut candidates = Vec::new();
        for env_key in ["PROGRAMFILES", "PROGRAMFILES(X86)", "LOCALAPPDATA"] {
            if let Ok(base) = std::env::var(env_key) {
                candidates.push(
                    PathBuf::from(base)
                        .join("Google")
                        .join("Chrome")
                        .join("Application")
                        .join("chrome.exe"),
                );
            }
        }
        return candidates.into_iter().find(|p| p.is_file());
    }
    #[cfg(target_os = "macos")]
    {
        let mac = PathBuf::from("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome");
        if mac.is_file() {
            return Some(mac);
        }
        None
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        for name in [
            "google-chrome",
            "google-chrome-stable",
            "chromium",
            "chromium-browser",
        ] {
            if let Ok(path_var) = std::env::var("PATH") {
                for dir in std::env::split_paths(&path_var) {
                    let candidate = dir.join(name);
                    if candidate.is_file() {
                        return Some(candidate);
                    }
                }
            }
        }
        None
    }
}

pub(super) fn parse_script_output(
    raw_stdout: &[u8],
    requested_url: &reqwest::Url,
    allow_local_target: bool,
    max_bytes: usize,
) -> Result<PlaywrightFetchOutput> {
    let text = String::from_utf8_lossy(raw_stdout);
    let parsed: ScriptOutput = serde_json::from_str(text.trim())
        .with_context(|| format!("Invalid Playwright helper output: {}", text.trim()))?;
    if !parsed.ok {
        bail!(
            "{}",
            parsed
                .error
                .unwrap_or_else(|| "Playwright helper reported an unknown error".to_owned())
        );
    }
    let final_url = parsed
        .final_url
        .filter(|u| !u.trim().is_empty())
        .unwrap_or_else(|| requested_url.to_string());
    if !allow_local_target && crate::permissions::web_fetch::requires_local_approval(&final_url) {
        bail!(
            "WebFetch refuses Playwright redirect from a public address to a local or private address"
        );
    }
    if let Some(status) = parsed.status {
        if status >= 400 {
            bail!("HTTP status error ({status}) for url ({final_url})");
        }
    }
    let html = parsed.html.unwrap_or_default();
    if html.trim().is_empty() {
        bail!("Playwright Chrome returned an empty page");
    }
    let mut bytes = html.into_bytes();
    let truncated = bytes.len() > max_bytes;
    if truncated {
        bytes.truncate(max_bytes);
    }
    let content_type = parsed
        .content_type
        .filter(|c| !c.trim().is_empty())
        .unwrap_or_else(|| "text/html; charset=utf-8".to_owned());
    Ok(PlaywrightFetchOutput {
        final_url,
        content_type,
        bytes,
        truncated,
    })
}

fn daemon_paths(data_root: Option<&Path>) -> (PathBuf, PathBuf, PathBuf) {
    if let Some(root) = data_root {
        let layout = crate::data_layout::DataLayout::from_root(root);
        let state_dir = layout.state_dir("webfetch-playwright");
        let state_path = state_dir.join("daemon.json");
        let lock_path = state_dir.join("daemon.lock");
        let profile_dir = layout.cache_dir("webfetch-chrome-profile");
        (state_path, lock_path, profile_dir)
    } else {
        let base = std::env::temp_dir().join("deepseek-code-webfetch-playwright");
        (
            base.join("webfetch-playwright.json"),
            base.join("webfetch-playwright.lock"),
            base.join("chrome-profile"),
        )
    }
}

fn local_daemon_client(timeout: Duration) -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .no_proxy()
        .timeout(timeout)
        .connect_timeout(Duration::from_secs(2))
        .build()?)
}

fn read_daemon_state(state_path: &Path) -> Option<DaemonState> {
    let raw = std::fs::read_to_string(state_path).ok()?;
    serde_json::from_str(&raw).ok()
}

async fn daemon_healthy(client: &reqwest::Client, state: &DaemonState) -> bool {
    let url = format!("http://127.0.0.1:{}/health", state.port);
    match client.get(url).timeout(DAEMON_HEALTH_TIMEOUT).send().await {
        Ok(resp) => resp.status().is_success(),
        Err(_) => false,
    }
}

async fn request_daemon_fetch(
    client: &reqwest::Client,
    state: &DaemonState,
    url: &reqwest::Url,
    allow_local_target: bool,
    max_bytes: usize,
) -> Result<PlaywrightFetchOutput> {
    let endpoint = format!("http://127.0.0.1:{}/fetch", state.port);
    let response = client
        .post(endpoint)
        .header("x-auth-token", &state.token)
        .json(&serde_json::json!({
            "url": url.as_str(),
            "timeoutMs": 30_000,
        }))
        .timeout(PLAYWRIGHT_FETCH_TIMEOUT)
        .send()
        .await
        .context("Failed to contact shared Playwright Chrome daemon")?;
    if !response.status().is_success() {
        bail!(
            "Shared Playwright Chrome daemon returned HTTP {}",
            response.status()
        );
    }
    let body = response.bytes().await?;
    parse_script_output(&body, url, allow_local_target, max_bytes)
}

fn idle_timeout_ms() -> u64 {
    std::env::var("DEEPSEEK_CODE_WEBFETCH_PLAYWRIGHT_IDLE_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&ms| ms >= 5_000)
        .unwrap_or(DEFAULT_IDLE_TIMEOUT_MS)
}

struct StartupLock {
    path: PathBuf,
}

impl Drop for StartupLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

async fn acquire_startup_lock(lock_path: &Path) -> Result<StartupLock> {
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let deadline = Instant::now() + DAEMON_START_TIMEOUT;
    loop {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(lock_path)
        {
            Ok(_) => {
                return Ok(StartupLock {
                    path: lock_path.to_path_buf(),
                });
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                // Reclaim stale locks left by a crashed process.
                if let Ok(meta) = std::fs::metadata(lock_path) {
                    if let Ok(modified) = meta.modified() {
                        if modified.elapsed().unwrap_or_default() > Duration::from_secs(30) {
                            let _ = std::fs::remove_file(lock_path);
                            continue;
                        }
                    }
                }
                if Instant::now() >= deadline {
                    bail!("Timed out waiting for shared Playwright Chrome startup lock");
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(err) => return Err(err.into()),
        }
    }
}

fn spawn_detached_daemon(
    state_path: &Path,
    profile_dir: &Path,
    token: &str,
    chrome_arg: &str,
    proxy_arg: &str,
    idle_ms: u64,
) -> Result<()> {
    let err_path = PathBuf::from(format!("{}.err", state_path.display()));
    let _ = std::fs::remove_file(&err_path);

    let mut command = std::process::Command::new("node");
    command
        .arg("-e")
        .arg(PLAYWRIGHT_DAEMON_SCRIPT)
        .arg(state_path)
        .arg(profile_dir)
        .arg(token)
        .arg(chrome_arg)
        .arg(proxy_arg)
        .arg(idle_ms.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        // Use CREATE_NO_WINDOW alone (avoiding DETACHED_PROCESS which can
        // conflict and flash a console window when child helpers run).
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }

    command
        .spawn()
        .context("Failed to launch `node` for Playwright Chrome daemon (ensure Node.js is installed)")?;
    Ok(())
}

async fn ensure_shared_daemon(
    client: &reqwest::Client,
    state_path: &Path,
    lock_path: &Path,
    profile_dir: &Path,
    chrome_arg: &str,
    proxy_arg: &str,
) -> Result<DaemonState> {
    if let Some(state) = read_daemon_state(state_path) {
        if state.chrome_path == chrome_arg
            && state.proxy == proxy_arg
            && daemon_healthy(client, &state).await
        {
            return Ok(state);
        }
    }

    let _lock = acquire_startup_lock(lock_path).await?;
    // Re-check after acquiring the lock in case another dcl/dcd just started it.
    if let Some(state) = read_daemon_state(state_path) {
        if state.chrome_path == chrome_arg
            && state.proxy == proxy_arg
            && daemon_healthy(client, &state).await
        {
            return Ok(state);
        }
    }

    let token = uuid::Uuid::new_v4().to_string();
    let _ = std::fs::remove_file(state_path);
    spawn_detached_daemon(
        state_path,
        profile_dir,
        &token,
        chrome_arg,
        proxy_arg,
        idle_timeout_ms(),
    )?;

    let err_path = PathBuf::from(format!("{}.err", state_path.display()));
    let deadline = Instant::now() + DAEMON_START_TIMEOUT;
    loop {
        if let Ok(err_text) = std::fs::read_to_string(&err_path) {
            let _ = std::fs::remove_file(&err_path);
            let msg = err_text.trim();
            if !msg.is_empty() {
                bail!("{msg}");
            }
        }
        if let Some(state) = read_daemon_state(state_path) {
            if state.token == token && daemon_healthy(client, &state).await {
                return Ok(state);
            }
        }
        if Instant::now() >= deadline {
            bail!(
                "Shared Playwright Chrome daemon failed to become ready within {}s",
                DAEMON_START_TIMEOUT.as_secs()
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

pub(super) async fn fetch_page_via_playwright(
    url: &reqwest::Url,
    proxy: Option<&str>,
    chrome_path: Option<&str>,
    data_root: Option<&Path>,
    allow_local_target: bool,
    max_bytes: usize,
) -> Result<PlaywrightFetchOutput> {
    let resolved_chrome = chrome_path
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(detect_local_chrome);
    if let Some(explicit) = chrome_path.map(str::trim).filter(|p| !p.is_empty()) {
        if !Path::new(explicit).is_file() {
            bail!("Configured Chrome executable not found: {explicit}");
        }
    }
    let chrome_arg = resolved_chrome
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let proxy_arg = if allow_local_target {
        String::new()
    } else {
        proxy.map(str::trim).unwrap_or_default().to_owned()
    };

    let (state_path, lock_path, profile_dir) = daemon_paths(data_root);
    let client = local_daemon_client(PLAYWRIGHT_FETCH_TIMEOUT)?;
    let state = ensure_shared_daemon(
        &client,
        &state_path,
        &lock_path,
        &profile_dir,
        &chrome_arg,
        &proxy_arg,
    )
    .await?;
    request_daemon_fetch(&client, &state, url, allow_local_target, max_bytes).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::HeaderMap, routing::{get, post}, Json, Router};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    #[test]
    fn parse_script_output_accepts_html_and_enforces_limits_and_security() {
        let req = reqwest::Url::parse("https://public.example/article").unwrap();

        let ok_json = serde_json::json!({
            "ok": true,
            "status": 200,
            "finalUrl": "https://public.example/article",
            "contentType": "text/html; charset=utf-8",
            "html": "<html><body><main><p>Rendered content</p></main></body></html>"
        })
        .to_string();
        let parsed = parse_script_output(ok_json.as_bytes(), &req, false, 1024).unwrap();
        assert_eq!(parsed.final_url, "https://public.example/article");
        assert!(!parsed.truncated);
        assert!(String::from_utf8_lossy(&parsed.bytes).contains("Rendered content"));

        let truncated = parse_script_output(ok_json.as_bytes(), &req, false, 10).unwrap();
        assert!(truncated.truncated);
        assert_eq!(truncated.bytes.len(), 10);

        let err_status = serde_json::json!({
            "ok": true,
            "status": 403,
            "finalUrl": "https://public.example/article",
            "html": "<html><body>Forbidden</body></html>"
        })
        .to_string();
        assert!(parse_script_output(err_status.as_bytes(), &req, false, 1024)
            .unwrap_err()
            .to_string()
            .contains("403"));

        let local_redirect = serde_json::json!({
            "ok": true,
            "status": 200,
            "finalUrl": "http://127.0.0.1:8080/secret",
            "html": "<html><body>secret</body></html>"
        })
        .to_string();
        assert!(parse_script_output(local_redirect.as_bytes(), &req, false, 1024)
            .unwrap_err()
            .to_string()
            .contains("local or private"));
    }

    #[tokio::test]
    async fn shared_daemon_state_reuses_healthy_loopback_server_with_auth_token() {
        let dir = tempfile::tempdir().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = hits.clone();
        let token = "test-shared-token".to_owned();
        let token_clone = token.clone();

        let app = Router::new()
            .route("/health", get(|| async { Json(serde_json::json!({"ok": true})) }))
            .route(
                "/fetch",
                post(move |headers: HeaderMap, Json(body): Json<serde_json::Value>| {
                    let hits = hits_clone.clone();
                    let expected = token_clone.clone();
                    async move {
                        let got = headers
                            .get("x-auth-token")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or_default();
                        if got != expected {
                            return (
                                axum::http::StatusCode::UNAUTHORIZED,
                                Json(serde_json::json!({"ok": false, "error": "Unauthorized"})),
                            );
                        }
                        let count = hits.fetch_add(1, Ordering::SeqCst) + 1;
                        let url = body["url"].as_str().unwrap_or_default();
                        (
                            axum::http::StatusCode::OK,
                            Json(serde_json::json!({
                                "ok": true,
                                "status": 200,
                                "finalUrl": url,
                                "contentType": "text/html; charset=utf-8",
                                "html": format!("<html><body><main><p>Shared visit #{count}</p></main></body></html>")
                            })),
                        )
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let (state_path, lock_path, profile_dir) = daemon_paths(Some(dir.path()));
        std::fs::create_dir_all(state_path.parent().unwrap()).unwrap();
        let state = DaemonState {
            port,
            token: token.clone(),
            pid: std::process::id(),
            chrome_path: String::new(),
            proxy: String::new(),
        };
        std::fs::write(&state_path, serde_json::to_string(&state).unwrap()).unwrap();

        let client = local_daemon_client(PLAYWRIGHT_FETCH_TIMEOUT).unwrap();
        let reused = ensure_shared_daemon(&client, &state_path, &lock_path, &profile_dir, "", "")
            .await
            .unwrap();
        assert_eq!(reused.port, port);

        let target = reqwest::Url::parse("https://public.example/cached-site").unwrap();
        let r1 = request_daemon_fetch(&client, &reused, &target, false, 4096)
            .await
            .unwrap();
        let r2 = request_daemon_fetch(&client, &reused, &target, false, 4096)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&r1.bytes).contains("Shared visit #1"));
        assert!(String::from_utf8_lossy(&r2.bytes).contains("Shared visit #2"));
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        server.abort();
    }

    #[test]
    fn missing_playwright_reminder_lists_failed_urls() {
        let reminder = missing_playwright_reminder(&[
            "https://www.nasdaq.com/articles/a".into(),
            "https://apnews.com/article/b".into(),
        ]);
        assert!(reminder.starts_with("<system-reminder>\n"), "{reminder}");
        assert!(reminder.ends_with("\n</system-reminder>"), "{reminder}");
        assert!(
            reminder.contains("url:\n- https://www.nasdaq.com/articles/a\n- https://apnews.com/article/b"),
            "{reminder}"
        );
    }
}
