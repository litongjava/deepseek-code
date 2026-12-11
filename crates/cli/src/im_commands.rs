//! CLI commands for built-in IM channels (`dcl im login|run|restart|status|disconnect`).
//!
//! Shares `<data_dir>/state/im/state.json` with Desktop (`dcd`) and `dc-server`,
//! so logging in via `dcl im login wechat` works seamlessly across all hosts.

use crate::args::ImCommands;
use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use deepseek_code_core::config::ui_language::{is_chinese, text as t};
use deepseek_code_core::db::conversation_repo::WorkspaceMode;
use deepseek_code_core::db::session_store::{Projects, Stores};
use deepseek_code_core::native_engine::engine_core::ChatRequest;
use deepseek_code_core::native_engine::provider_manager::ProviderManager;
use deepseek_code_core::native_engine::tool_loop::EngineEvent;
use deepseek_code_core::native_engine::NativeEngine;
use deepseek_code_core::permissions::{AuditLogger, PermissionManager, PermissionMode};
use deepseek_code_core::runtime::{self, RuntimePaths};
use deepseek_code_core::cache::FileCache;
use deepseek_code_im::agent_port::{
    AgentPort, AgentTurnEvent, ImRestartRequest, ModelCatalog, ModelInfo, ModelSelection,
    PermissionDecision, PromptInput, QuestionAnswer, RestartSupport, SessionSummary, WorkspaceInfo,
};
use deepseek_code_im::channel::{AuthState, ImChannel};
use deepseek_code_im::channels::dingtalk::{DingTalkAccount, DingTalkChannel};
use deepseek_code_im::channels::feishu::{FeishuAccount, FeishuChannel};
use deepseek_code_im::channels::qq::QqChannel;
use deepseek_code_im::channels::slack::SlackChannel;
use deepseek_code_im::channels::{is_builtin, normalize_channel_id, BUILTIN_CHANNELS};
use deepseek_code_im::channels::telegram::{TelegramAccount, TelegramChannel};
use deepseek_code_im::channels::wechat::{render_qr_terminal, WeChatChannel};
use deepseek_code_im::hub::ImHub;
use deepseek_code_im::state::{AccountRecord, ImStateStore};
use deepseek_code_im::{ImError, ImResult};
use futures::stream::BoxStream;
use std::collections::HashMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Mutex;

/// Resolve `<data_dir>/state/im` and transparently migrate any legacy `<data_dir>/im/state.json`.
fn resolve_im_dir(paths: &RuntimePaths) -> PathBuf {
    let target = paths.layout().state_root().join("im");
    let legacy = paths.data_dir.join("im");
    let legacy_state = legacy.join("state.json");
    let target_state = target.join("state.json");
    if legacy_state.exists() && !target_state.exists() {
        let _ = std::fs::create_dir_all(&target);
        if std::fs::rename(&legacy_state, &target_state).is_ok() {
            let _ = std::fs::remove_dir(&legacy);
        }
    }
    target
}

pub async fn run(paths: &RuntimePaths, action: &ImCommands) -> Result<()> {
    deepseek_code_im::i18n::set_language_source(deepseek_code_core::config::ui_language::is_chinese);
    let result = run_command(paths, action).await;
    if matches!(action, ImCommands::Login { .. }) {
        return result.map_err(|err| anyhow::anyhow!("{err:#}\n{}", t(
            "After correcting the error, retry login. If you already have configured accounts, you can still run `dcl im run` to listen for them.",
            "请修正错误后重新登录。如已有其他配置好的账号，仍可运行 `dcl im run` 监听这些账号的消息。"
        )));
    }
    result
}

async fn run_command(paths: &RuntimePaths, action: &ImCommands) -> Result<()> {
    let im_dir = resolve_im_dir(paths);
    let state = Arc::new(ImStateStore::open(im_dir.join("state.json"))?);
    let media_dir = im_dir.join("media");

    match action {
        ImCommands::Login {
            channel,
            app_id,
            app_secret,
            token,
            app_token,
            robot_code,
            webhook_url,
            name,
        } => {
            let ch = normalize_channel_id(channel);
            let required = |value: &Option<String>, flag: &str| {
                value.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
                    .ok_or_else(|| anyhow::anyhow!("{ch}: {} {flag}", t("missing", "缺少参数")))
            };
            match ch.as_str() {
                "wechat" => {
                    login_wechat(state.clone(), media_dir.clone(), name.clone()).await?;
                }
                "feishu" | "lark" => {
                    let account = FeishuAccount {
                        app_id: required(app_id, "--app-id")?,
                        app_secret: required(app_secret, "--app-secret")?,
                        verification_token: None,
                    };
                    let channel = if ch == "lark" {
                        FeishuChannel::lark(state.clone())?
                    } else {
                        FeishuChannel::feishu(state.clone())?
                    };
                    channel.login(account, name.as_deref()).await.map_err(|err| {
                        let hint = if matches!(err, ImError::AuthRequired(_)) {
                            t("Login failed. Check the App ID and App Secret for this platform.",
                              "登录失败，请核对该平台上同一应用的 App ID 和 App Secret。")
                        } else {
                            t("Login failed.", "登录失败。")
                        };
                        anyhow::Error::new(err).context(format!("{ch}: {hint}"))
                    })?;
                }
                "dingtalk" => {
                    let key = app_id
                        .as_deref()
                        .map(str::trim)
                        .unwrap_or("")
                        .to_string();
                    let secret = app_secret
                        .as_deref()
                        .map(str::trim)
                        .unwrap_or("")
                        .to_string();
                    if key.is_empty() && webhook_url.as_deref().unwrap_or("").trim().is_empty() {
                        bail!("Provide --app-id + --app-secret, or --webhook-url for dingtalk");
                    }
                    let acc_id = if !key.is_empty() {
                        key.clone()
                    } else {
                        "webhook".to_string()
                    };
                    let data = serde_json::to_value(DingTalkAccount {
                        app_key: key,
                        app_secret: secret,
                        robot_code: robot_code.clone(),
                        webhook_url: webhook_url.clone(),
                    })?;
                    state
                        .save_account(AccountRecord {
                            channel_id: "dingtalk".into(),
                            account_id: acc_id.clone(),
                            display_name: Some(acc_id),
                            data,
                            updated_at: Utc::now(),
                        })
                        .await?;
                }
                "slack" => {
                    let bot_token = required(token, "--token")?;
                    let app_token = required(app_token, "--app-token")?;
                    SlackChannel::new(state.clone())?
                        .login(&bot_token, &app_token, name.as_deref())
                        .await
                        .map_err(|err| anyhow::Error::new(err).context(t(
                            "slack: login failed. Check the Bot User OAuth Token (xoxb-) and the App-Level Token (xapp-, scope connections:write); run /im slack for the steps",
                            "slack：登录失败，请核对 Bot User OAuth Token（xoxb-）和 App-Level Token（xapp-，需 connections:write 权限）；运行 /im slack 查看步骤",
                        )))?;
                }
                "qq" => {
                    if app_id.is_some() || app_secret.is_some() {
                        let id = required(app_id, "--app-id")?;
                        let secret = required(app_secret, "--app-secret")?;
                        QqChannel::new(state.clone())?
                            .login(&id, &secret, name.as_deref())
                            .await
                            .map_err(|err| anyhow::Error::new(err).context(t(
                                "qq: login failed. Check the bot's AppID and AppSecret on q.qq.com",
                                "qq：登录失败，请在 q.qq.com 核对机器人的 AppID 和 AppSecret",
                            )))?;
                    } else {
                        login_qq(state.clone(), name.clone()).await?;
                    }
                }
                "telegram" => {
                    let bot_token = token
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .ok_or_else(|| anyhow::anyhow!("--token is required for telegram"))?
                        .trim()
                        .to_string();
                    let acc_id = bot_token
                        .split(':')
                        .next()
                        .filter(|s| !s.is_empty())
                        .unwrap_or("telegram-bot")
                        .to_string();
                    let data = serde_json::to_value(TelegramAccount {
                        account_id: acc_id.clone(),
                        bot_token,
                        bot_username: robot_code.clone(),
                    })?;
                    state
                        .save_account(AccountRecord {
                            channel_id: "telegram".into(),
                            account_id: acc_id.clone(),
                            display_name: robot_code.clone().or(Some(acc_id)),
                            data,
                            updated_at: Utc::now(),
                        })
                        .await?;
                }
                other => bail!(
                    "Unsupported built-in IM channel '{other}'. Supported: {}.",
                    BUILTIN_CHANNELS.join(", ")
                ),
            }
            println!();
            print_status(&state, &media_dir, false).await?;
            println!(
                "{}",
                t(
                    "Run `dcl im run` to start listening for messages in this terminal.",
                    "运行 `dcl im run` 即可在当前终端开始监听消息。"
                )
            );
            Ok(())
        }
        ImCommands::Rename {
            channel,
            account_id,
            name,
        } => {
            let ch = normalize_channel_id(channel);
            let key = ImStateStore::account_key(&ch, account_id);
            let updated = state
                .update(|s| {
                    if let Some(rec) = s.accounts.get_mut(&key) {
                        rec.display_name = Some(name.clone());
                        rec.updated_at = Utc::now();
                        true
                    } else {
                        false
                    }
                })
                .await?;
            if !updated {
                bail!("Account '{account_id}' not found on channel '{ch}'.");
            }
            println!("✅ Renamed {ch}/{account_id} -> {name}");
            print_status(&state, &media_dir, false).await
        }
        ImCommands::Run { workspace, model } => {
            run_daemon(paths, &im_dir, state, media_dir, workspace.clone(), model.clone()).await
        }
        ImCommands::Restart {
            workspace,
            model,
            detach,
        } => {
            restart_daemon(
                paths,
                &im_dir,
                state,
                media_dir,
                workspace.clone(),
                model.clone(),
                *detach,
            )
            .await
        }
        ImCommands::Status { json } => print_status(&state, &media_dir, *json).await,
        ImCommands::Disconnect { channel, account } => {
            let ch = normalize_channel_id(channel);
            if !is_builtin(&ch) {
                bail!("Unsupported IM channel '{ch}'.");
            }
            if let Some(acc_id) = account {
                let removed = state.remove_account(&ch, acc_id).await?.is_some();
                if removed {
                    println!("✅ Disconnected {ch} account {acc_id}.");
                } else {
                    println!("⚠️ Account {acc_id} not found on {ch}.");
                }
            } else {
                for a in state.list_channel_accounts(&ch).await {
                    let _ = state.remove_account(&ch, &a.account_id).await;
                }
                println!("✅ Disconnected all accounts on {ch}.");
            }
            Ok(())
        }
    }
}

async fn print_status(state: &Arc<ImStateStore>, media_dir: &Path, json_out: bool) -> Result<()> {
    let channels = builtin_channels(state, media_dir)?;
    let strict = state.read(|s| s.settings.strict_account_isolation).await;

    if json_out {
        let mut arr = Vec::new();
        for (id, ch) in &channels {
            let accounts = state.list_channel_accounts(id).await;
            let st = ch.status().await;
            arr.push(serde_json::json!({
                "channel_id": st.channel_id,
                "display_name": st.display_name,
                "configured": !accounts.is_empty(),
                "accounts": accounts.iter().map(|a| serde_json::json!({
                    "account_id": a.account_id,
                    "display_name": a.display_name,
                    "updated_at": a.updated_at,
                })).collect::<Vec<_>>(),
                "capabilities": st.capabilities,
            }));
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "state_file": state.path(),
                "strict_account_isolation": strict,
                "channels": arr,
            }))?
        );
        return Ok(());
    }

    print!("{}", status_text(state, &channels).await);
    Ok(())
}

async fn status_text(state: &ImStateStore, channels: &[(&str, Box<dyn ImChannel>)]) -> String {
    let strict = state.read(|s| s.settings.strict_account_isolation).await;
    let mut text = format!(
        "{}: {}\n{}: {}\n",
        t("IM state file", "IM 状态文件"),
        state.path().display(),
        t("Strict multi-account isolation", "多账号严格会话隔离"),
        if strict { t("enabled", "开启") } else { t("disabled", "关闭") }
    );
    for (id, ch) in channels {
        let accounts = state.list_channel_accounts(id).await;
        if accounts.is_empty() {
            text.push_str(&format!("  {id}: {}\n", t("not configured", "未配置")));
            continue;
        }
        text.push_str(&format!("  {id} ({}): {} account(s)\n", ch.display_name(), accounts.len()));
        for acc in &accounts {
            text.push_str(&format!(
                "    - account_id={} user={}\n",
                acc.account_id,
                acc.display_name.as_deref().unwrap_or("-")
            ));
        }
    }
    text
}

fn builtin_channels(state: &Arc<ImStateStore>, media_dir: &Path) -> Result<Vec<(&'static str, Box<dyn ImChannel>)>> {
    Ok(vec![
        ("wechat", Box::new(WeChatChannel::new(state.clone(), media_dir.to_path_buf())?)),
        ("feishu", Box::new(FeishuChannel::feishu(state.clone())?.with_long_connection())),
        ("lark", Box::new(FeishuChannel::lark(state.clone())?.with_long_connection())),
        ("dingtalk", Box::new(DingTalkChannel::new(state.clone())?)),
        ("telegram", Box::new(TelegramChannel::new(state.clone())?)),
        ("slack", Box::new(SlackChannel::new(state.clone())?)),
        ("qq", Box::new(QqChannel::new(state.clone())?)),
    ])
}

/// `/im [status|CHANNEL [manifest]]`: account status and the built-in
/// channels' setup guides. It only reads state; logging in stays a terminal
/// command, since QR codes and secrets do not belong in the conversation.
pub async fn slash(argument: &str, paths: &RuntimePaths) -> Result<String> {
    deepseek_code_im::i18n::set_language_source(deepseek_code_core::config::ui_language::is_chinese);
    let mut words = argument.split_whitespace();
    match words.next() {
        None | Some("status") => {
            let im_dir = resolve_im_dir(paths);
            let state = Arc::new(ImStateStore::open(im_dir.join("state.json"))?);
            let channels = builtin_channels(&state, &im_dir.join("media"))?;
            Ok(format!("{}\n{}", status_text(&state, &channels).await, crate::im_guide::overview()))
        }
        Some(name) => crate::im_guide::guide(&normalize_channel_id(name), words.next().unwrap_or("")).ok_or_else(|| {
            anyhow::anyhow!("Usage: /im [status|CHANNEL]; channels: {}", BUILTIN_CHANNELS.join(", "))
        }),
    }
}

async fn login_wechat(
    state: Arc<ImStateStore>,
    media_dir: PathBuf,
    alias: Option<String>,
) -> Result<()> {
    let wechat = WeChatChannel::new(state.clone(), media_dir)?;
    println!(
        "{}",
        t(
            "Requesting WeChat iLink login QR code...",
            "正在向微信 iLink 请求登录二维码…"
        )
    );
    let mut session = wechat.start_login().await?;

    while let Some(ev) = session.events.recv().await {
        match ev {
            AuthState::QrReady { qr_content, .. } => {
                println!(
                    "\n{}\n",
                    t(
                        "Scan this QR code with WeChat on your phone:",
                        "请使用手机微信扫描下方二维码："
                    )
                );
                if let Some(art) = render_qr_terminal(&qr_content) {
                    println!("{art}");
                } else {
                    println!("QR: {qr_content}");
                }
                println!(
                    "{}",
                    t(
                        "Waiting for scan... (press Ctrl+C to cancel)",
                        "等待扫码中…（按 Ctrl+C 取消）"
                    )
                );
            }
            AuthState::QrScanned => {
                println!(
                    "{}",
                    t(
                        "📱 Scanned! Please tap Confirm on your phone...",
                        "📱 已扫码，请在手机微信上点击确认登录…"
                    )
                );
            }
            AuthState::VerifyCodeRequired => {
                print!(
                    "{}",
                    t(
                        "🔐 Enter WeChat verification code: ",
                        "🔐 需要输入微信安全验证码："
                    )
                );
                io::stdout().flush()?;
                let mut line = String::new();
                io::stdin().read_line(&mut line)?;
                if let Some(ref tx) = session.verify_tx {
                    let _ = tx.send(line.trim().to_string()).await;
                }
            }
            AuthState::Connected {
                account_id,
                display_name,
            } => {
                let effective_name = if let Some(ref custom) = alias.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    let key = ImStateStore::account_key("wechat", &account_id);
                    let _ = state
                        .update(|s| {
                            if let Some(rec) = s.accounts.get_mut(&key) {
                                rec.display_name = Some((*custom).to_string());
                            }
                        })
                        .await;
                    Some((*custom).to_string())
                } else {
                    display_name
                };
                if is_chinese() {
                    println!(
                        "✅ 微信登录成功！account_id={} user={}",
                        account_id,
                        effective_name.as_deref().unwrap_or("-")
                    );
                } else {
                    println!(
                        "✅ WeChat login succeeded! account_id={} user={}",
                        account_id,
                        effective_name.as_deref().unwrap_or("-")
                    );
                }
                return Ok(());
            }
            AuthState::Error { message } => {
                bail!("WeChat login failed: {message}");
            }
            AuthState::Disconnected { reason } => {
                bail!(
                    "WeChat login cancelled: {}",
                    reason.unwrap_or_else(|| "disconnected".into())
                );
            }
            _ => {}
        }
    }
    bail!("Login stream ended unexpectedly");
}

async fn login_qq(state: Arc<ImStateStore>, alias: Option<String>) -> Result<()> {
    let mut session = QqChannel::new(state.clone())?.start_login().await?;
    while let Some(event) = session.events.recv().await {
        match event {
            AuthState::QrReady { qr_content, .. } => {
                println!(
                    "\n{}\n",
                    t(
                        "Scan this QR code with mobile QQ to create and bind a QQ bot:",
                        "请使用手机 QQ 扫描下方二维码，创建并绑定 QQ 机器人："
                    )
                );
                if let Some(art) = render_qr_terminal(&qr_content) {
                    println!("{art}");
                }
                println!("{} {qr_content}", t("Or open this link in mobile QQ:", "也可以在手机 QQ 中打开此链接："));
                println!("{}", t("Waiting for scan... (press Ctrl+C to cancel)", "等待扫码中…（按 Ctrl+C 取消）"));
            }
            AuthState::Connected { account_id, .. } => {
                if let Some(custom) = alias.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    let key = ImStateStore::account_key("qq", &account_id);
                    state
                        .update(|s| {
                            if let Some(rec) = s.accounts.get_mut(&key) {
                                rec.display_name = Some(custom.to_string());
                            }
                        })
                        .await?;
                }
                println!("{} account_id={account_id}", t("✅ QQ bot bound.", "✅ QQ 机器人绑定成功。"));
                return Ok(());
            }
            AuthState::Error { message } => bail!("QQ login failed: {message}"),
            _ => {}
        }
    }
    bail!("Login stream ended unexpectedly");
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct DaemonRecord {
    pid: u32,
    started_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    data_dir: PathBuf,
}

fn daemon_record_path(im_dir: &Path) -> PathBuf {
    im_dir.join("daemon.json")
}

fn restart_continue_path(im_dir: &Path) -> PathBuf {
    im_dir.join("restart_continue.json")
}

fn write_restart_continue(im_dir: &Path, req: &ImRestartRequest) -> Result<()> {
    std::fs::create_dir_all(im_dir)?;
    let path = restart_continue_path(im_dir);
    let tmp = im_dir.join(format!("restart_continue.{}.tmp", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec_pretty(req)?)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

fn take_restart_continue(im_dir: &Path) -> Option<ImRestartRequest> {
    let path = restart_continue_path(im_dir);
    let raw = std::fs::read_to_string(&path).ok()?;
    let _ = std::fs::remove_file(&path);
    serde_json::from_str(&raw).ok()
}

fn read_daemon_record(im_dir: &Path) -> Option<DaemonRecord> {
    let raw = std::fs::read_to_string(daemon_record_path(im_dir)).ok()?;
    serde_json::from_str(&raw).ok()
}

fn write_daemon_record(im_dir: &Path, record: &DaemonRecord) -> Result<()> {
    std::fs::create_dir_all(im_dir)?;
    let path = daemon_record_path(im_dir);
    let tmp = im_dir.join(format!("daemon.{}.tmp", record.pid));
    std::fs::write(&tmp, serde_json::to_vec_pretty(record)?)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

struct DaemonPidGuard {
    path: PathBuf,
    pid: u32,
}

impl Drop for DaemonPidGuard {
    fn drop(&mut self) {
        if let Ok(raw) = std::fs::read_to_string(&self.path) {
            if let Ok(rec) = serde_json::from_str::<DaemonRecord>(&raw) {
                if rec.pid == self.pid {
                    let _ = std::fs::remove_file(&self.path);
                }
            }
        }
    }
}

#[cfg(unix)]
fn is_pid_alive(pid: u32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(not(unix))]
fn is_pid_alive(pid: u32) -> bool {
    std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH"])
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains(&pid.to_string()))
}

#[cfg(unix)]
fn find_fallback_im_run_pids(self_pid: u32, data_dir: &Path) -> Vec<u32> {
    let Ok(output) = std::process::Command::new("ps")
        .args(["-ax", "-o", "pid=,command="])
        .output()
    else {
        return Vec::new();
    };
    let default_dir = deepseek_code_core::runtime::resolve_default_data_dir().ok();
    let is_default_dir = default_dir.as_deref() == Some(data_dir);
    let data_dir_str = data_dir.to_string_lossy();
    let mut pids = Vec::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let trimmed = line.trim();
        let Some((pid_str, cmd)) = trimmed.split_once(char::is_whitespace) else {
            continue;
        };
        let Ok(pid) = pid_str.trim().parse::<u32>() else {
            continue;
        };
        if pid == self_pid {
            continue;
        }
        let tokens: Vec<&str> = cmd.split_whitespace().collect();
        let Some(first) = tokens.first() else {
            continue;
        };
        let exe_name = Path::new(first)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        if !exe_name.starts_with("dcl") {
            continue;
        }
        let has_im_run = tokens.windows(2).any(|w| w[0] == "im" && w[1] == "run");
        if !has_im_run {
            continue;
        }
        let mentions_data_dir = cmd.contains(data_dir_str.as_ref());
        let has_explicit_data_dir = tokens.iter().any(|t| *t == "--data-dir" || t.starts_with("--data-dir="));
        if mentions_data_dir || (is_default_dir && !has_explicit_data_dir) {
            pids.push(pid);
        }
    }
    pids
}

#[cfg(not(unix))]
fn find_fallback_im_run_pids(_self_pid: u32, _data_dir: &Path) -> Vec<u32> {
    Vec::new()
}

async fn stop_pid_gracefully(pid: u32) -> bool {
    if !is_pid_alive(pid) {
        return false;
    }
    #[cfg(unix)]
    {
        let _ = std::process::Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        for _ in 0..50 {
            if !is_pid_alive(pid) {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        let _ = std::process::Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        for _ in 0..10 {
            if !is_pid_alive(pid) {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        !is_pid_alive(pid)
    }
    #[cfg(not(unix))]
    {
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        for _ in 0..20 {
            if !is_pid_alive(pid) {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        !is_pid_alive(pid)
    }
}

async fn restart_daemon(
    paths: &RuntimePaths,
    im_dir: &Path,
    state: Arc<ImStateStore>,
    media_dir: PathBuf,
    workspace: Option<PathBuf>,
    model_override: Option<String>,
    detach: bool,
) -> Result<()> {
    let self_pid = std::process::id();
    let prev = read_daemon_record(im_dir);
    let mut target_pids = Vec::new();
    if let Some(ref rec) = prev {
        if rec.pid != self_pid && is_pid_alive(rec.pid) {
            target_pids.push(rec.pid);
        }
    }
    for pid in find_fallback_im_run_pids(self_pid, &paths.data_dir) {
        if !target_pids.contains(&pid) {
            target_pids.push(pid);
        }
    }

    if target_pids.is_empty() {
        println!(
            "{}",
            t(
                "No running `dcl im run` process found; starting a new one...",
                "未发现正在运行的 `dcl im run` 进程，直接启动新实例…"
            )
        );
    } else {
        for pid in &target_pids {
            if is_chinese() {
                println!("🛑 正在停止旧的 `dcl im run` 进程 (PID {pid})…");
            } else {
                println!("🛑 Stopping existing `dcl im run` process (PID {pid})...");
            }
            if !stop_pid_gracefully(*pid).await {
                bail!(
                    "{}",
                    if is_chinese() {
                        format!("无法停止旧的 `dcl im run` 进程 (PID {pid})")
                    } else {
                        format!("Failed to stop existing `dcl im run` process (PID {pid})")
                    }
                );
            }
        }
    }

    let _ = std::fs::remove_file(daemon_record_path(im_dir));

    let effective_workspace = workspace.or_else(|| prev.as_ref().and_then(|r| r.workspace.clone()));
    let effective_model = model_override.or_else(|| prev.as_ref().and_then(|r| r.model.clone()));

    if detach {
        std::fs::create_dir_all(im_dir)?;
        let log_path = im_dir.join("daemon.log");
        let log_file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)?;
        let err_file = log_file.try_clone()?;
        let exe = std::env::current_exe().context("Failed to locate current dcl executable")?;
        let mut cmd = std::process::Command::new(exe);
        cmd.arg("--data-dir").arg(&paths.data_dir);
        cmd.args(["im", "run"]);
        if let Some(ref ws) = effective_workspace {
            cmd.arg("--workspace").arg(ws);
        }
        if let Some(ref model) = effective_model {
            cmd.arg("--model").arg(model);
        }
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::from(log_file))
            .stderr(std::process::Stdio::from(err_file));
        let child = cmd.spawn().context("Failed to spawn new `dcl im run` daemon")?;
        let new_pid = child.id();
        if is_chinese() {
            println!(
                "🚀 已在后台启动新的 `dcl im run` 进程 (PID {new_pid})，日志：{}",
                log_path.display()
            );
        } else {
            println!(
                "🚀 Started new `dcl im run` daemon in background (PID {new_pid}), log: {}",
                log_path.display()
            );
        }
        return Ok(());
    }

    run_daemon(
        paths,
        im_dir,
        state,
        media_dir,
        effective_workspace,
        effective_model,
    )
    .await
}

async fn wait_for_shutdown_signal() -> Result<()> {
    #[cfg(unix)]
    {
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            res = tokio::signal::ctrl_c() => { res?; }
            _ = sigterm.recv() => {}
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await?;
        Ok(())
    }
}

async fn run_daemon(
    paths: &RuntimePaths,
    im_dir: &Path,
    state: Arc<ImStateStore>,
    media_dir: PathBuf,
    workspace: Option<PathBuf>,
    model_override: Option<String>,
) -> Result<()> {
    let mut any_configured = false;
    for ch_id in BUILTIN_CHANNELS {
        if !state.list_channel_accounts(ch_id).await.is_empty() {
            any_configured = true;
            break;
        }
    }
    if !any_configured {
        println!(
            "{}",
            t(
                "No IM accounts configured yet — daemon will stay running and hot-load newly logged-in WeChat/Telegram/Slack/QQ accounts.",
                "尚未配置任何 IM 账号，服务仍将启动并自动热加载后续登录的微信 / Telegram / Slack / QQ 账号。"
            )
        );
    }

    // Set default workspace if provided (or fall back to current directory).
    let default_ws = match workspace {
        Some(w) => Some(std::fs::canonicalize(&w).with_context(|| format!("Invalid workspace: {}", w.display()))?),
        None => std::env::current_dir().ok(),
    };
    if let Some(ref ws) = default_ws {
        let _ = state
            .update(|s| {
                if s.settings.default_workspace.is_none() {
                    s.settings.default_workspace = Some(ws.clone());
                }
            })
            .await;
    }

    let db = paths.open_database()?;
    let app_config = paths.read_config().unwrap_or_default();
    let provider_list: Vec<_> = app_config
        .providers
        .iter()
        .map(runtime::provider_from_config)
        .collect();
    let providers = Arc::new(Mutex::new(ProviderManager::in_memory(
        provider_list,
        paths.layout().config_file("providers.json"),
    )));
    let permissions = Arc::new(PermissionManager::new(Arc::new(AuditLogger::new(500))));
    permissions.set_mode(PermissionMode::Auto);

    let engine = runtime::create_engine(
        paths,
        db.clone(),
        providers,
        permissions,
        Arc::new(FileCache::new()),
    );

    let default_model = resolve_cli_default_model(paths, &app_config, model_override.clone());
    let daemon_record = DaemonRecord {
        pid: std::process::id(),
        started_at: Utc::now(),
        workspace: default_ws.clone(),
        model: model_override.clone(),
        data_dir: paths.data_dir.clone(),
    };
    let _ = write_daemon_record(im_dir, &daemon_record);
    let pid_guard = DaemonPidGuard {
        path: daemon_record_path(im_dir),
        pid: daemon_record.pid,
    };
    let (restart_tx, restart_rx) = tokio::sync::oneshot::channel::<ImRestartRequest>();
    let agent: Arc<dyn AgentPort> = Arc::new(CliAgentPort {
        paths: paths.clone(),
        db,
        engine: Arc::new(engine),
        app_config,
        default_model: default_model.clone(),
        pending_tools: Arc::new(Mutex::new(HashMap::new())),
        session_models: Arc::new(Mutex::new(HashMap::new())),
        restart_tx: Arc::new(Mutex::new(Some(restart_tx))),
    });

    let hub = Arc::new(ImHub::new(agent, state.clone(), media_dir.clone()));
    hub.register_channel(Arc::new(WeChatChannel::new(state.clone(), media_dir.clone())?)).await;
    hub.register_channel(Arc::new(FeishuChannel::feishu(state.clone())?.with_long_connection())).await;
    hub.register_channel(Arc::new(FeishuChannel::lark(state.clone())?.with_long_connection())).await;
    hub.register_channel(Arc::new(DingTalkChannel::new(state.clone())?)).await;
    hub.register_channel(Arc::new(TelegramChannel::new(state.clone())?)).await;
    hub.register_channel(Arc::new(SlackChannel::new(state.clone())?)).await;
    hub.register_channel(Arc::new(QqChannel::new(state.clone())?)).await;

    let mut started = Vec::new();
    for &ch_id in BUILTIN_CHANNELS {
        if !state.list_channel_accounts(ch_id).await.is_empty() {
            if let Err(e) = hub.start_channel(ch_id).await {
                eprintln!("[IM] Failed to start {ch_id}: {e}");
            } else {
                started.push(ch_id);
            }
        }
    }
    // Keep the token and QR channels hot-reloading accounts logged in after startup.
    for ch_id in ["wechat", "telegram", "slack", "qq"] {
        if !started.contains(&ch_id) {
            let _ = hub.start_channel(ch_id).await;
        }
    }

    if is_chinese() {
        println!(
            "🚀 IM 监听已启动：已配置渠道 {:?}（模型：{}，工作区：{}）",
            started,
            default_model.1,
            default_ws
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "(默认)".into())
        );
        println!("支持热加载新增的 WeChat / Telegram / Slack / QQ 账号…（按 Ctrl+C 退出）");
    } else {
        println!(
            "🚀 IM daemon started: configured={:?} (model: {}, workspace: {})",
            started,
            default_model.1,
            default_ws
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "(default)".into())
        );
        println!("Hot-reloading WeChat, Telegram, Slack & QQ accounts... (press Ctrl+C to stop)");
    }

    if let Some(pending_restart) = take_restart_continue(im_dir) {
        let hub_c = hub.clone();
        tokio::spawn(async move {
            // Give channel pollers/sockets a brief moment to settle after startup.
            tokio::time::sleep(std::time::Duration::from_millis(800)).await;
            if let Err(err) = hub_c.handle_post_restart(pending_restart).await {
                eprintln!("[IM] Post-restart continuation failed: {err}");
            }
        });
    }

    let pending_self_restart = tokio::select! {
        res = wait_for_shutdown_signal() => {
            res?;
            None
        }
        res = restart_rx => res.ok(),
    };

    if let Some(req) = pending_self_restart {
        // Allow the "Restarting..." outbound message to flush before stopping channels.
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        if let Err(err) = write_restart_continue(im_dir, &req) {
            eprintln!("[IM] Failed to persist restart continuation state: {err}");
        }
        println!(
            "\n{}",
            t(
                "Restarting `dcl im run`...",
                "正在重启 `dcl im run`…"
            )
        );
        for ch_id in BUILTIN_CHANNELS {
            hub.stop_channel(ch_id).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        drop(pid_guard);
        return relaunch_im_run(paths, default_ws.as_deref(), model_override.as_deref());
    }

    println!(
        "\n{}",
        t(
            "Stopping IM channels gracefully...",
            "正在优雅停止 IM 监听…"
        )
    );
    for ch_id in BUILTIN_CHANNELS {
        hub.stop_channel(ch_id).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    drop(pid_guard);
    Ok(())
}

fn relaunch_im_run(
    paths: &RuntimePaths,
    workspace: Option<&Path>,
    model_override: Option<&str>,
) -> Result<()> {
    let exe = std::env::current_exe().context("Failed to locate current dcl executable")?;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("--data-dir").arg(&paths.data_dir);
    cmd.args(["im", "run"]);
    if let Some(ws) = workspace {
        cmd.arg("--workspace").arg(ws);
    }
    if let Some(model) = model_override {
        cmd.arg("--model").arg(model);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = cmd.exec();
        bail!("Failed to exec new `dcl im run`: {err}");
    }
    #[cfg(not(unix))]
    {
        cmd.spawn().context("Failed to spawn new `dcl im run`")?;
        Ok(())
    }
}

fn resolve_cli_default_model(
    paths: &RuntimePaths,
    cfg: &deepseek_code_core::config::AppConfig,
    override_model: Option<String>,
) -> (Option<String>, String) {
    if let Some(m) = override_model.filter(|s| !s.trim().is_empty()) {
        return (cfg.default_provider_id.clone(), m);
    }
    if let Some((provider, model)) = crate::config::default_model(paths) {
        return (Some(provider), model);
    }
    let preferred = cfg
        .default_provider_id
        .as_deref()
        .and_then(|id| cfg.providers.iter().find(|p| p.id == id))
        .or_else(|| cfg.providers.first());
    if let Some(p) = preferred {
        if let Some(m) = p.models.iter().find(|m| m.enabled).or_else(|| p.models.first()) {
            return (Some(p.id.clone()), m.id.clone());
        }
    }
    (None, "deepseek-chat".to_string())
}

fn effort_to_string(effort: deepseek_code_core::db::session_store::settings::Effort) -> String {
    serde_json::to_value(effort)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

struct CliAgentPort {
    paths: RuntimePaths,
    db: Arc<Stores>,
    engine: Arc<NativeEngine>,
    app_config: deepseek_code_core::config::AppConfig,
    default_model: (Option<String>, String),
    pending_tools: Arc<Mutex<HashMap<String, String>>>,
    session_models: Arc<Mutex<HashMap<String, ModelSelection>>>,
    restart_tx: Arc<Mutex<Option<tokio::sync::oneshot::Sender<ImRestartRequest>>>>,
}

impl CliAgentPort {
    async fn resolve_session_selection(&self, session_id: &str) -> ModelSelection {
        if let Some(sel) = self.session_models.lock().await.get(session_id).cloned() {
            return sel;
        }
        let db = self.db.clone();
        let sid = session_id.to_string();
        let paths = self.paths.clone();
        let default_model = self.default_model.clone();
        tokio::task::spawn_blocking(move || {
            use deepseek_code_core::db::session_store::{settings, SessionAccess};
            let (mut provider_id, mut model_id) = crate::config::default_model(&paths)
                .map(|(p, m)| (Some(p), m))
                .unwrap_or(default_model);
            if let Ok(Some(meta)) = db.conversation_metadata(&sid) {
                if let Some(m) = meta.model.filter(|s| !s.trim().is_empty()) {
                    if let Some((p, id)) = m.split_once("::") {
                        if !p.is_empty() && !id.is_empty() {
                            provider_id = Some(p.to_string());
                            model_id = id.to_string();
                        }
                    } else {
                        model_id = m;
                    }
                }
            }
            let session_effort = db
                .select_session(&sid)
                .ok()
                .and_then(|s| s.preference(settings::PREFERENCES).ok().flatten())
                .and_then(|p| p.effort)
                .map(effort_to_string)
                .filter(|s| !s.is_empty());
            let global_effort = crate::config::default_effort(&paths)
                .ok()
                .flatten()
                .map(effort_to_string)
                .filter(|s| !s.is_empty());
            ModelSelection {
                provider_id,
                model_id,
                reasoning_effort: session_effort.or(global_effort),
            }
        })
        .await
        .unwrap_or_else(|_| ModelSelection {
            provider_id: self.default_model.0.clone(),
            model_id: self.default_model.1.clone(),
            reasoning_effort: None,
        })
    }
}

#[async_trait]
impl AgentPort for CliAgentPort {
    async fn list_workspaces(&self) -> ImResult<Vec<WorkspaceInfo>> {
        let db = self.db.clone();
        let projects = tokio::task::spawn_blocking(move || db.projects())
            .await
            .map_err(|e| ImError::Other(e.into()))?
            .map_err(ImError::Other)?;
        Ok(projects
            .into_iter()
            .filter_map(|p| {
                let ws = p.workspace_path.filter(|s| !s.is_empty())?;
                Some(WorkspaceInfo {
                    id: p.id,
                    path: PathBuf::from(ws),
                    title: p.name,
                })
            })
            .collect())
    }

    async fn list_sessions(&self, workspace: Option<&Path>) -> ImResult<Vec<SessionSummary>> {
        let db = self.db.clone();
        let ws_filter = workspace.map(|p| p.to_path_buf());
        let rows = tokio::task::spawn_blocking(move || db.conversations())
            .await
            .map_err(|e| ImError::Other(e.into()))?
            .map_err(ImError::Other)?;

        let mut list = Vec::new();
        for row in rows {
            let ws_path = row
                .workspace_path
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(PathBuf::from);
            if let Some(ref filter) = ws_filter {
                if ws_path.as_deref() != Some(filter.as_path()) {
                    continue;
                }
            }
            let updated_at = DateTime::parse_from_rfc3339(&row.updated_at)
                .map(|dt| dt.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now());
            list.push(SessionSummary {
                session_id: row.id,
                title: row.title.unwrap_or_else(|| "IM Session".to_string()),
                workspace_path: ws_path,
                updated_at,
                archived: false,
            });
        }
        Ok(list)
    }

    async fn create_session(
        &self,
        title: Option<&str>,
        workspace: Option<&Path>,
    ) -> ImResult<SessionSummary> {
        let id = uuid::Uuid::new_v4().to_string();
        let title_str = title
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("IM Session")
            .to_string();
        let model_key = match &self.default_model.0 {
            Some(p) if !p.is_empty() => Some(format!("{p}::{}", self.default_model.1)),
            _ => Some(self.default_model.1.clone()),
        };
        let db = self.db.clone();
        let id_c = id.clone();
        let title_c = title_str.clone();
        let ws_c = workspace.map(|p| p.to_path_buf());
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            use deepseek_code_core::db::session_store::{CreateOptions, ProjectSelection};
            db.create(
                &id_c,
                CreateOptions {
                    title: Some(title_c),
                    research: false,
                    workspace_mode: Some(WorkspaceMode::Code.as_str().into()),
                    project: ws_c.map(ProjectSelection::Workspace),
                    ..CreateOptions::from_desktop_model(model_key.as_deref())?
                },
            )?;
            Ok(())
        })
        .await
        .map_err(|e| ImError::Other(e.into()))?
        .map_err(ImError::Other)?;

        Ok(SessionSummary {
            session_id: id,
            title: title_str,
            workspace_path: workspace.map(|p| p.to_path_buf()),
            updated_at: Utc::now(),
            archived: false,
        })
    }

    async fn session_exists(&self, session_id: &str) -> ImResult<bool> {
        let db = self.db.clone();
        let sid = session_id.to_string();
        let exists = tokio::task::spawn_blocking(move || db.conversation_metadata(&sid))
            .await
            .map_err(|e| ImError::Other(e.into()))?
            .map_err(ImError::Other)?
            .is_some();
        Ok(exists)
    }

    async fn list_models(&self, session_id: Option<&str>) -> ImResult<ModelCatalog> {
        let mut models = Vec::new();
        for p in &self.app_config.providers {
            if !p.enabled {
                continue;
            }
            for m in &p.models {
                if !m.enabled {
                    continue;
                }
                models.push(ModelInfo {
                    provider_id: p.id.clone(),
                    model_id: m.id.clone(),
                    display_name: format!("{}:{}", p.name, m.name),
                    supports_reasoning: false,
                    effort: None,
                });
            }
        }
        let current = match session_id {
            Some(sid) => Some(self.resolve_session_selection(sid).await),
            None => None,
        };
        Ok(ModelCatalog { current, models })
    }

    async fn select_model(
        &self,
        session_id: &str,
        selection: ModelSelection,
    ) -> ImResult<ModelSelection> {
        self.session_models
            .lock()
            .await
            .insert(session_id.to_string(), selection.clone());
        let db = self.db.clone();
        let paths = self.paths.clone();
        let sid = session_id.to_string();
        let sel = selection.clone();
        let _ = tokio::task::spawn_blocking(move || {
            use deepseek_code_core::db::session_store::{settings, SessionAccess};
            if let Ok(session) = db.select_session(&sid) {
                let mut prefs = session
                    .preference(settings::PREFERENCES)
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                prefs.effort = sel
                    .reasoning_effort
                    .as_deref()
                    .and_then(|e| serde_json::from_value(serde_json::Value::String(e.to_string())).ok());
                let _ = session.set_preference(settings::PREFERENCES, Some(&prefs));
            }
            let _ = crate::config::save_default_effort(&paths, sel.reasoning_effort.as_deref());
            if let Some(ref provider) = sel.provider_id {
                if !provider.is_empty() && !sel.model_id.is_empty() {
                    let _ = crate::config::save_default_model(&paths, provider, &sel.model_id);
                }
            }
        })
        .await;
        Ok(selection)
    }

    async fn prompt(
        &self,
        session_id: &str,
        input: PromptInput,
    ) -> ImResult<BoxStream<'static, AgentTurnEvent>> {
        let sel = self.resolve_session_selection(session_id).await;
        let (provider_id, model, effort) = (sel.provider_id, sel.model_id, sel.reasoning_effort);

        let mut content = String::new();
        if let Some(ref q) = input.quote_text {
            content.push_str(&format!("> Quote: {q}\n\n"));
        }
        if !input.text.trim().is_empty() {
            content.push_str(input.text.trim());
        }
        if !input.attachments.is_empty() {
            if !content.is_empty() {
                content.push_str("\n\n");
            }
            content.push_str("[Attachments]\n");
            for att in &input.attachments {
                content.push_str(&format!(
                    "- {} ({:?}): {}\n",
                    att.filename,
                    att.kind,
                    att.path.display()
                ));
            }
        }

        println!(
            "[IM -> Agent] session={session_id} text={}",
            content.chars().take(80).collect::<String>()
        );

        // Acquire execution lease + start tracked turn + persist user message so
        // `/resume` observes live tools in real time and displays real turn duration.
        let api_format = self
            .engine
            .resolve_provider(&model)
            .await
            .map(|p| p.provider.api_format)
            .unwrap_or(deepseek_code_core::native_engine::provider_manager::ApiFormat::OpenAI);
        let db_admit = self.db.clone();
        let sid_admit = session_id.to_string();
        let content_admit = content.clone();
        let (lease, turn_id, assistant_id, messages, context_boundary) =
            tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
                let shard = db_admit.open_session(&sid_admit)?;
                let lease = Arc::new(shard.acquire_execution()?);
                let _ = shard.admit_prompt(&content_admit, None, "typed")?;
                let (turn_id, assistant_id) = shard.write(|w| {
                    let turn_id = w.start_turn()?;
                    let assistant_id = w.segment(&turn_id)?;
                    Ok((turn_id, assistant_id))
                })?;
                let (messages, boundary) = shard.read(|r| r.model_history(&api_format))?;
                Ok((lease, turn_id, assistant_id, messages, boundary))
            })
            .await
            .map_err(|e| ImError::Other(e.into()))?
            .map_err(ImError::Other)?;

        let messages = if messages.is_empty() {
            vec![serde_json::json!({
                "role": "user",
                "content": content,
            })]
        } else {
            messages
        };

        let session_origin = Some(match input.origin {
            Some(origin) => deepseek_code_core::prompt::SessionOrigin {
                surface: "im".to_string(),
                channel: Some(origin.channel_id),
                chat_type: Some(if origin.is_group { "group" } else { "direct" }.to_string()),
                account_id: (!origin.account_id.is_empty()).then_some(origin.account_id),
                sender_id: (!origin.sender_id.is_empty()).then_some(origin.sender_id),
                sender_name: origin.sender_name,
            },
            None => deepseek_code_core::prompt::SessionOrigin {
                surface: "im".to_string(),
                ..Default::default()
            },
        });

        let chat_req = ChatRequest {
            max_turns: None,
            response_schema: None,
            provider_id,
            effort,
            conversation_id: session_id.to_string(),
            context_boundary,
            assistant_message_id: Some(assistant_id.clone()),
            messages,
            model,
            system_prompt: None,
            standalone_frontend: false,
            max_tokens: None,
            workspace_path: input
                .workspace_path
                .map(|p| p.to_string_lossy().to_string()),
            temperature: None,
            top_p: None,
            reasoning_mode: None,
            session_origin,
        };

        // Pass `save_response = false` because we persist into the turn-linked `assistant_id`
        // row and record exact `elapsed_ms` via `finish_turn` (no duplicate assistant row).
        let mut engine_rx = self
            .engine
            .send_message_with_lease(chat_req, false, lease.clone())
            .await
            .map_err(ImError::Other)?;

        let pending_tools = self.pending_tools.clone();
        let db_persist = self.db.clone();
        let sid_log = session_id.to_string();
        let started_at = std::time::Instant::now();
        let stream = async_stream::stream! {
            let _turn_lease = lease;
            let mut acc_assistant = String::new();
            let mut acc_thinking = String::new();
            let mut separate_thinking = false;
            let mut live_tools: Vec<deepseek_code_core::db::message_repo::ToolCallRow> = Vec::new();
            let mut snapshots: Vec<serde_json::Value> = Vec::new();
            let mut finished_turn = false;
            while let Some(ev) = engine_rx.recv().await {
                match ev {
                    EngineEvent::MessageStart { model } => {
                        separate_thinking = true;
                        yield AgentTurnEvent::TurnStarted { model };
                    }
                    EngineEvent::Text(delta) => {
                        acc_assistant.push_str(&delta);
                        yield AgentTurnEvent::TextDelta(delta);
                    }
                    EngineEvent::Thinking(delta) => {
                        if !delta.is_empty() {
                            if std::mem::take(&mut separate_thinking)
                                && !acc_thinking.is_empty()
                                && !acc_thinking.ends_with('\n')
                            {
                                acc_thinking.push_str("\n\n");
                            }
                            acc_thinking.push_str(&delta);
                        }
                        yield AgentTurnEvent::ThinkingDelta(delta);
                    }
                    EngineEvent::RequestSnapshot(snapshot) => {
                        if let Some(old) = snapshots.iter_mut().find(|s| s["id"] == snapshot["id"]) {
                            *old = snapshot;
                        } else {
                            snapshots.push(snapshot);
                        }
                        let db_c = db_persist.clone();
                        let sid_c = sid_log.clone();
                        let aid_c = assistant_id.clone();
                        let content_c = acc_assistant.clone();
                        let thinking_c = acc_thinking.clone();
                        let tools_c = live_tools.clone();
                        let snapshots_c = snapshots.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            if let Ok(shard) = db_c.open_session(&sid_c) {
                                let history = deepseek_code_core::db::session_store::ExecutorHistory::Session(shard);
                                let snapshots_val = serde_json::Value::Array(snapshots_c);
                                let _ = history.save_live_segment(
                                    &aid_c,
                                    deepseek_code_core::db::session_store::SegmentUpdate {
                                        text: Some(&content_c),
                                        thinking: (!thinking_c.is_empty()).then_some(thinking_c.as_str()),
                                        tools: &tools_c,
                                        snapshots: Some(&snapshots_val),
                                        ..Default::default()
                                    },
                                );
                            }
                        })
                        .await;
                    }
                    EngineEvent::ToolUseStart { tool_use_id, tool_name, tool_input, display_title, .. } => {
                        let detail = tool_input
                            .get("command")
                            .or_else(|| tool_input.get("file_path"))
                            .or_else(|| tool_input.get("path"))
                            .and_then(|v| v.as_str())
                            .map(|s| s.chars().take(100).collect::<String>())
                            .unwrap_or_default();
                        if detail.is_empty() {
                            println!("[IM Tool Start] session={sid_log} tool={tool_name}");
                        } else {
                            println!("[IM Tool Start] session={sid_log} tool={tool_name} ({detail})");
                        }
                        let sort_order = live_tools.len() as i64;
                        let input_str = serde_json::to_string(&tool_input).ok();
                        if let Some(existing) = live_tools.iter_mut().find(|t| t.id == tool_use_id) {
                            existing.input = input_str;
                        } else {
                            live_tools.push(deepseek_code_core::db::message_repo::ToolCallRow {
                                id: tool_use_id.clone(),
                                message_id: assistant_id.clone(),
                                name: tool_name.clone(),
                                input: input_str,
                                output: None,
                                is_error: false,
                                sort_order,
                            });
                        }
                        let db_c = db_persist.clone();
                        let sid_c = sid_log.clone();
                        let aid_c = assistant_id.clone();
                        let content_c = acc_assistant.clone();
                        let thinking_c = acc_thinking.clone();
                        let tools_c = live_tools.clone();
                        let snapshots_c = snapshots.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            if let Ok(shard) = db_c.open_session(&sid_c) {
                                let history = deepseek_code_core::db::session_store::ExecutorHistory::Session(shard);
                                let snapshots_val = (!snapshots_c.is_empty()).then(|| serde_json::Value::Array(snapshots_c));
                                let _ = history.save_live_segment(
                                    &aid_c,
                                    deepseek_code_core::db::session_store::SegmentUpdate {
                                        text: Some(&content_c),
                                        thinking: (!thinking_c.is_empty()).then_some(thinking_c.as_str()),
                                        tools: &tools_c,
                                        snapshots: snapshots_val.as_ref(),
                                        ..Default::default()
                                    },
                                );
                            }
                        })
                        .await;
                        yield AgentTurnEvent::ToolStarted { tool_use_id, tool_name, display_title };
                    }
                    EngineEvent::ToolUseDone { tool_use_id, tool_name, output, is_error, .. } => {
                        println!("[IM Tool Done]  session={sid_log} tool={tool_name} is_error={is_error}");
                        if let Some(existing) = live_tools.iter_mut().find(|t| t.id == tool_use_id) {
                            existing.output = Some(output);
                            existing.is_error = is_error;
                        }
                        let db_c = db_persist.clone();
                        let sid_c = sid_log.clone();
                        let aid_c = assistant_id.clone();
                        let content_c = acc_assistant.clone();
                        let thinking_c = acc_thinking.clone();
                        let tools_c = live_tools.clone();
                        let snapshots_c = snapshots.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            if let Ok(shard) = db_c.open_session(&sid_c) {
                                let history = deepseek_code_core::db::session_store::ExecutorHistory::Session(shard);
                                let snapshots_val = (!snapshots_c.is_empty()).then(|| serde_json::Value::Array(snapshots_c));
                                let _ = history.save_live_segment(
                                    &aid_c,
                                    deepseek_code_core::db::session_store::SegmentUpdate {
                                        text: Some(&content_c),
                                        thinking: (!thinking_c.is_empty()).then_some(thinking_c.as_str()),
                                        tools: &tools_c,
                                        snapshots: snapshots_val.as_ref(),
                                        ..Default::default()
                                    },
                                );
                            }
                        })
                        .await;
                        yield AgentTurnEvent::ToolFinished { tool_use_id, tool_name, is_error };
                    }
                    EngineEvent::ToolPermission { request_id, tool_use_id, tool_name, input } => {
                        pending_tools.lock().await.insert(request_id.clone(), tool_use_id.clone());
                        yield AgentTurnEvent::ApprovalRequested {
                            request_id,
                            tool_use_id,
                            tool_name,
                            input,
                        };
                    }
                    EngineEvent::AskUser { request_id, tool_use_id, question, options, tool_input } => {
                        pending_tools.lock().await.insert(request_id.clone(), tool_use_id.clone());
                        yield AgentTurnEvent::question_requested(request_id, tool_use_id, question, options, &tool_input);
                    }
                    EngineEvent::MessageStop { full_text, stop_reason } => {
                        let to_save = if !full_text.trim().is_empty() {
                            full_text.clone()
                        } else {
                            acc_assistant.clone()
                        };
                        let elapsed_ms = started_at.elapsed().as_millis() as u64;
                        let status = if stop_reason.as_deref() == Some("cancelled") {
                            deepseek_code_core::db::turn_repo::TurnStatus::Cancelled
                        } else {
                            deepseek_code_core::db::turn_repo::TurnStatus::Completed
                        };
                        let db_c = db_persist.clone();
                        let sid_c = sid_log.clone();
                        let aid_c = assistant_id.clone();
                        let tid_c = turn_id.clone();
                        let thinking_c = acc_thinking.clone();
                        let tools_c = live_tools.clone();
                        let snapshots_c = snapshots.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            if let Ok(shard) = db_c.open_session(&sid_c) {
                                let history = deepseek_code_core::db::session_store::ExecutorHistory::Session(shard.clone());
                                let snapshots_val = (!snapshots_c.is_empty()).then(|| serde_json::Value::Array(snapshots_c));
                                let _ = history.save_segment(
                                    &aid_c,
                                    deepseek_code_core::db::session_store::SegmentUpdate {
                                        text: Some(&to_save),
                                        thinking: (!thinking_c.is_empty()).then_some(thinking_c.as_str()),
                                        tools: &tools_c,
                                        snapshots: snapshots_val.as_ref(),
                                        ..Default::default()
                                    },
                                );
                                let _ = shard.write(|w| w.finish_turn(&tid_c, status, elapsed_ms));
                            }
                        })
                        .await;
                        finished_turn = true;
                        let restart_req = {
                            let db_r = db_persist.clone();
                            let sid_r = sid_log.clone();
                            tokio::task::spawn_blocking(move || {
                                deepseek_code_core::services::restart_requests::take(&db_r, &sid_r)
                                    .ok()
                                    .flatten()
                            })
                            .await
                            .ok()
                            .flatten()
                        };
                        if let Some(req) = restart_req {
                            use deepseek_code_core::services::restart_requests::Request;
                            let (auto_continue, reason) = match req {
                                Request::Wait(reason) => (false, (!reason.is_empty()).then_some(reason)),
                                Request::Continue { reason } => (true, (!reason.is_empty()).then_some(reason)),
                            };
                            yield AgentTurnEvent::RestartRequested { auto_continue, reason };
                        }
                        yield AgentTurnEvent::TurnCompleted { full_text, stop_reason };
                        break;
                    }
                    EngineEvent::Error(error) => {
                        let elapsed_ms = started_at.elapsed().as_millis() as u64;
                        let db_c = db_persist.clone();
                        let sid_c = sid_log.clone();
                        let aid_c = assistant_id.clone();
                        let tid_c = turn_id.clone();
                        let content_c = acc_assistant.clone();
                        let thinking_c = acc_thinking.clone();
                        let tools_c = live_tools.clone();
                        let snapshots_c = snapshots.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            if let Ok(shard) = db_c.open_session(&sid_c) {
                                if !content_c.is_empty() || !thinking_c.is_empty() || !tools_c.is_empty() || !snapshots_c.is_empty() {
                                    let history = deepseek_code_core::db::session_store::ExecutorHistory::Session(shard.clone());
                                    let snapshots_val = (!snapshots_c.is_empty()).then(|| serde_json::Value::Array(snapshots_c));
                                    let _ = history.save_segment(
                                        &aid_c,
                                        deepseek_code_core::db::session_store::SegmentUpdate {
                                            text: (!content_c.is_empty()).then_some(content_c.as_str()),
                                            thinking: (!thinking_c.is_empty()).then_some(thinking_c.as_str()),
                                            tools: &tools_c,
                                            snapshots: snapshots_val.as_ref(),
                                            ..Default::default()
                                        },
                                    );
                                }
                                let _ = shard.write(|w| {
                                    w.finish_turn(
                                        &tid_c,
                                        deepseek_code_core::db::turn_repo::TurnStatus::Failed,
                                        elapsed_ms,
                                    )
                                });
                            }
                        })
                        .await;
                        finished_turn = true;
                        yield AgentTurnEvent::TurnFailed { error };
                        break;
                    }
                    _ => {}
                }
            }
            if !finished_turn {
                let elapsed_ms = started_at.elapsed().as_millis() as u64;
                let db_c = db_persist.clone();
                let sid_c = sid_log.clone();
                let aid_c = assistant_id.clone();
                let tid_c = turn_id.clone();
                let content_c = acc_assistant.clone();
                let thinking_c = acc_thinking.clone();
                let tools_c = live_tools.clone();
                let snapshots_c = snapshots.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    if let Ok(shard) = db_c.open_session(&sid_c) {
                        if !content_c.is_empty() || !thinking_c.is_empty() || !tools_c.is_empty() || !snapshots_c.is_empty() {
                            let history = deepseek_code_core::db::session_store::ExecutorHistory::Session(shard.clone());
                            let snapshots_val = (!snapshots_c.is_empty()).then(|| serde_json::Value::Array(snapshots_c));
                            let _ = history.save_segment(
                                &aid_c,
                                deepseek_code_core::db::session_store::SegmentUpdate {
                                    text: (!content_c.is_empty()).then_some(content_c.as_str()),
                                    thinking: (!thinking_c.is_empty()).then_some(thinking_c.as_str()),
                                    tools: &tools_c,
                                    snapshots: snapshots_val.as_ref(),
                                    ..Default::default()
                                },
                            );
                        }
                        let _ = shard.write(|w| {
                            w.finish_turn(
                                &tid_c,
                                deepseek_code_core::db::turn_repo::TurnStatus::Cancelled,
                                elapsed_ms,
                            )
                        });
                    }
                })
                .await;
            }
            drop(_turn_lease);
        };

        Ok(Box::pin(stream))
    }

    async fn cancel(&self, session_id: &str) -> ImResult<()> {
        self.engine.cancel_turn(session_id).await;
        Ok(())
    }

    async fn compact(&self, session_id: &str) -> ImResult<String> {
        let sel = self.resolve_session_selection(session_id).await;
        let (provider_id_opt, model) = (sel.provider_id, sel.model_id);
        let provider_id = match provider_id_opt.filter(|s| !s.trim().is_empty()) {
            Some(id) => id,
            None => self
                .engine
                .resolve_provider(&model)
                .await
                .map(|r| r.provider.id)
                .ok_or_else(|| ImError::Protocol(format!("Cannot resolve provider for model `{model}`")))?,
        };
        let db_lease = self.db.clone();
        let sid_lease = session_id.to_string();
        let _lease = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            let shard = db_lease.open_session(&sid_lease)?;
            shard.acquire_execution()
        })
        .await
        .map_err(|e| ImError::Other(e.into()))?
        .map_err(ImError::Other)?;

        let result = deepseek_code_core::services::compaction::compact(
            self.engine.as_ref(),
            self.db.as_ref(),
            session_id,
            &provider_id,
            &model,
            "",
        )
        .await
        .map_err(ImError::Other)?;

        let mut summary = format!("{} messages summarized", result.summarized_messages);
        if let (Some(before), Some(after)) = (result.context_tokens_before, result.context_tokens_after) {
            summary.push_str(&format!(" (~{before} -> ~{after} tokens)"));
        }
        Ok(summary)
    }

    async fn respond_permission(
        &self,
        session_id: &str,
        request_id: &str,
        decision: PermissionDecision,
    ) -> ImResult<()> {
        let tool_use_id = self
            .pending_tools
            .lock()
            .await
            .remove(request_id)
            .unwrap_or_default();
        let behavior = match decision {
            PermissionDecision::AllowOnce | PermissionDecision::AllowSession => "allow",
            PermissionDecision::Deny | PermissionDecision::Cancel => "deny",
        };
        self.engine
            .resume_scoped_answer(session_id, request_id, &tool_use_id, behavior.to_string(), true)
            .await
            .map_err(ImError::Other)?;
        Ok(())
    }

    async fn respond_question(
        &self,
        session_id: &str,
        request_id: &str,
        answer: QuestionAnswer,
    ) -> ImResult<()> {
        let tool_use_id = self
            .pending_tools
            .lock()
            .await
            .remove(request_id)
            .unwrap_or_default();
        let answer_text = answer
            .custom_text
            .unwrap_or_else(|| answer.selected.join(", "));
        self.engine
            .resume_scoped_answer(session_id, request_id, &tool_use_id, answer_text, false)
            .await
            .map_err(ImError::Other)?;
        Ok(())
    }

    async fn request_restart(&self, req: ImRestartRequest) -> ImResult<RestartSupport> {
        if let Some(tx) = self.restart_tx.lock().await.take() {
            let _ = tx.send(req);
        }
        Ok(RestartSupport::Scheduled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_pid_guard_only_removes_matching_pid() {
        let dir = tempfile::tempdir().unwrap();
        let rec1 = DaemonRecord {
            pid: 11111,
            started_at: Utc::now(),
            workspace: Some(PathBuf::from("/tmp/ws1")),
            model: Some("deepseek-chat".into()),
            data_dir: dir.path().to_path_buf(),
        };
        write_daemon_record(dir.path(), &rec1).unwrap();
        let guard1 = DaemonPidGuard {
            path: daemon_record_path(dir.path()),
            pid: 11111,
        };
        // Overwrite with a newer daemon PID before the old guard drops.
        let rec2 = DaemonRecord {
            pid: 22222,
            ..rec1.clone()
        };
        write_daemon_record(dir.path(), &rec2).unwrap();
        drop(guard1);
        let kept = read_daemon_record(dir.path()).expect("newer daemon.json should remain");
        assert_eq!(kept.pid, 22222);

        let guard2 = DaemonPidGuard {
            path: daemon_record_path(dir.path()),
            pid: 22222,
        };
        drop(guard2);
        assert!(read_daemon_record(dir.path()).is_none());
    }
}
