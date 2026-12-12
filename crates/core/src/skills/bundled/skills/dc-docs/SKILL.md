---
name: dc-docs
description: "DeepSeek Code（dc，包括 CLI dcl 与 Desktop dcd）的使用与排障指南：选择本机 dcl 入口、执行和监督委派的编码回合、运行中引导、续接或分叉会话、审查执行步骤、DEEPSEEK_CODE_DATA_DIR 布局、大模型请求分析、测试分层、REPL 面板，以及 CLI 配置、技能与 MCP 排障。"
whenToUse: "当需要使用 dc（deepseek-code，含 CLI dcl 与 Desktop dcd）执行任务、在运行中向 dcl 发送消息或审查其执行过程、定位 DEEPSEEK_CODE_DATA_DIR 数据目录、分析 dc 发往大模型的 HTTP 请求、驱动 REPL 面板、验证 CLI/core 改动，或配置排障 MCP 服务器时使用。用户询问 dcl 命令用法、指定本机 dcl 或 dclN、要求监督编码回合、恢复会话或排查 CLI 配置与技能时也使用。仅编辑源码且不涉及上述操作时无需加载。"
user-invocable: true
disable-model-invocation: false
---

# DeepSeek Code（dc）使用与诊断指南

DeepSeek Code 的命令行端（dcl）与桌面端（dcd）共用 Rust 引擎、数据目录、权限规则、MCP 配置和工具。dcl 可独立运行，无需启动 Desktop 或端口 30085 的 Bridge。

> **重要约定：优先直接调用本技能 `$SKILL_DIR/scripts/` 中的测试与诊断脚本**
>
> 执行测试、驱动 REPL 面板、审查会话/请求或探测 MCP 时，**必须先检查并直接调用下表中的现有脚本**（均位于本次加载的 `SKILL.md` 同级 `scripts/` 目录），**禁止临时手写一次性 PTY/tmux/管道/日志解析脚本或手工拼装 `config.json`**。若现有脚本缺少某项通用能力，应先向其补充能力再调用，而不是绕开脚本重写一遍。
>
> | 任务场景 | 直接调用的脚本 | 典型用法 |
> | --- | --- | --- |
> | 驱动 REPL 面板（`/config`、`/skills`、`/plugins`、`/tools` 等）并截屏验证（跨平台：macOS/Linux 用 `tmux`，Windows 用 ConPTY） | `scripts/drive_dcl.py` | `python3 "$SKILL_DIR/scripts/drive_dcl.py" --bin "$DCL" --mock-provider --outdir /tmp/shots --rows 20 --cols 120 --steps '/config' '=language' '@Enter' '@Esc'` |
> | 审计会话耗时/缓存命中、解析 `stream-json` 日志、检查发往模型的原始请求/推理块/前缀 diff | `scripts/inspect_dcl.py` | `python3 "$SKILL_DIR/scripts/inspect_dcl.py" stream run.jsonl --tail 15` / `session "$SESSION_ID"` / `requests "$SESSION_ID"` |
> | 启动可监督的委派编码回合（带锁重试与日志分流） | `scripts/launch_round.py` | `python3 "$SKILL_DIR/scripts/launch_round.py" --dcl "$DCL" --worktree "$PROJECT" --prompt-file task.md --out records/round-01` |
> | 双向 `stream-json` 运行与运行中插队引导 | `scripts/steer_run.py` | `python3 "$SKILL_DIR/scripts/steer_run.py" run ...` / `send PREFIX "引导指示"` |
> | 探测 stdio MCP 服务器握手、工具列表与单次调用 | `scripts/probe_mcp.py` | `python3 "$SKILL_DIR/scripts/probe_mcp.py" --command "$SERVER" --arg mcp` |

## 1. 选择并安装 dcl 构建

| 平台 | 临时／开发安装 | 正式安装 |
| --- | --- | --- |
| Linux、macOS | `~/bin/dclN` | `/usr/local/bin/dcl` |
| Windows | `D:\bin\dclN.exe` | `D:\bin\dcl.exe` |

安装候选时，将构建产物复制到下一个编号：从 1 开始，取该目录内已有最大**数字**编号加一，保留正在运行的旧构建。选择入口时，用户点名的构建优先；否则，验证候选用已安装的最大编号，日常使用正式版。始终用绝对路径调用。

以下示例假设待验收的最高编号为 9，从仓库根目录核对 release 产物。若验证 debug 构建，请相应替换 `ARTIFACT`。SHA-256 应与安装来源一致；不同构建可能返回相同的 `--version`。具体参数查所选入口的 `--help`。

```bash
# Linux / macOS；日常使用时设 DCL=/usr/local/bin/dcl
DCL="$HOME/bin/dcl9"
PROJECT="$(pwd -P)"
ARTIFACT="$PROJECT/target/release/dcl"
case "$(uname -s)" in
  Linux)  sha256sum "$ARTIFACT" "$DCL" ;;
  Darwin) shasum -a 256 "$ARTIFACT" "$DCL" ;;
esac
"$DCL" --help
```

```powershell
# Windows；日常使用时设 $DCL = "D:\bin\dcl.exe"
$DCL = "D:\bin\dcl9.exe"
$PROJECT = (Get-Location).Path
$ARTIFACT = Join-Path $PROJECT 'target\release\dcl.exe'
Get-FileHash -Algorithm SHA256 -Path $ARTIFACT, $DCL
& $DCL --help
```

下文的 Bash 示例沿用 `"$DCL"`，PowerShell 用 `& $DCL`。将 `PROJECT` 设为用户任务的工作树，遵守该项目的 AGENTS.md。`SKILL_DIR` 是本次加载的 SKILL.md 所在目录。dcl 默认可设 `SKILL_DIR="$HOME/.deepseek-code/skills/bundled/dc-docs"`；PowerShell 用 `$SKILL_DIR = Join-Path $HOME '.deepseek-code/skills/bundled/dc-docs'`。自定义数据目录、Claude Code、Codex、OpenCode、Antigravity 或源码树均填实际技能目录。

## 2. 运行 dcl

脚本、CI 和代理编排用非交互模式。顶层 `-p` 是 `--print`，执行一轮完整工具循环后退出；`query -p` 是 `query --prompt`。分配了终端、需要持续对话或审批时用 REPL。

```bash
"$DCL" -C "$PROJECT" --print --no-interactive '用户指定的任务' < /dev/null
"$DCL" -C "$PROJECT" query --prompt '用户指定的任务' --print --no-interactive < /dev/null
"$DCL" -C "$PROJECT" repl
```

长提示词用文件重定向。非交互模式把 stdin 追加到提示词；从文件读取可避开命令行长度限制和 shell 对反引号、`$()` 的展开。Bash 下没有 stdin 内容时用 `< /dev/null`，父进程保持空管道打开会多等约 3 秒。以下示例记录事件；要核对实际 HTTP 请求，可另加 `--record-requests`（§8）。

```bash
"$DCL" -C "$PROJECT" --model 'provider::model' --effort max \
  --print --no-interactive --output-format stream-json --verbose \
  < task.md > run.jsonl 2> run.err
```

| 参数 | 用法 |
| --- | --- |
| `-C, --path` | 指定工作树，省略时用当前目录，避免每条工具命令重复切目录。 |
| `--provider`、`-m, --model`、`--effort` | 按用户选择设置平台、模型和强度。可分别指定（如已配置的 `--provider opencode-go --model deepseek-v4.1-flash`），也可用 `provider::model`。effort 可选 `off/low/medium/high/xhigh/max`；委派回合未指定时推荐 `max`。 |
| `--output-format` | 纯文本用 `text`，机器读取结果用 `json`，观察过程用 `stream-json --verbose`。按实际结构解析；stdout 是结果或 NDJSON，stderr 是引擎的 INFO/WARN/ERROR。 |
| `--permission-mode`、`--allowed-tools` | 非交互模式无人审批，`ask` 下需要审批的写操作会被拒。按已有授权精确放行工具（匹配格式查帮助），或使用交互终端。不要为消除提示自行开启 `--permission-mode bypass`、`--full-access`、`--yolo` 或 `--dangerously-skip-permissions`；显式 deny 仍生效。 |
| `--max-turns N` | 每条用户消息的模型／工具迭代上限，默认无限制。一般编码省略，只在用户要求或有界测试中设置。达到上限仍要核对任务结果。 |
| `--data-dir` | 隔离实验状态；目录选择见 §7，测试配置见 §9。 |

## 3. 定位、续接与分叉会话

用 `"$DCL" sessions list --help` 定位会话，按 `sessions show --help` 查看内容。`--continue`（`-c`）继续该项目最近更新的会话，`--resume` 打开指定 ID，另加 `--fork-session` 可在副本中工作。`--session-id` 只用于给新会话指定 UUID。

```bash
"$DCL" -C "$PROJECT" --continue --print --no-interactive '后续任务'
"$DCL" -C "$PROJECT" --resume "$SESSION_ID" --print --no-interactive '后续任务'
"$DCL" -C "$PROJECT" --resume "$SESSION_ID" --fork-session --print --no-interactive '后续任务'
```

交互恢复后显示 “waiting for input” 表示仍在等输入；发新任务、使用 `/continue`，或像上面一样随命令传入提示词。同一会话只有一个执行者。对正在运行的 ID 再次 resume 只会进入观察或被拒绝提交；观察方法见 §6，纠偏用 §4，勿重复投递原任务。

## 4. 引导正在运行的回合

### 4.1 向任意已保存/交互会话投递排队或引导消息（`sessions send`）

若目标会话正在交互式终端或持久 Worker 中运行（或处于空闲等待态），可直接通过 `dcl sessions send` 将消息写入该会话的输入队列，无需事先开启 `stream-json` 或 `/remote-control`：

```bash
# 默认 --mode steer：运行中在当前工具步结束后插队引导；空闲时唤醒交互宿主立即执行
"$DCL" sessions send "$SESSION_ID" "当前步骤完成后请用 ToolLoad 加载并调用 Restart 工具重启"

# --mode next-turn：等当前回合全部完成后再作为下一轮执行
"$DCL" sessions send "$SESSION_ID" --mode next-turn "补充验收清单"
```

### 4.2 用 SDK 双向 `stream-json` 引导

程序也可通过 SDK 双向 `stream-json` 引导；启动时同时指定输入和输出格式，并保持 stdin 打开。纯文本重定向启动的回合无法从这个入口追加指示。该能力从提交 `3916975` 开始提供；早期本机验证中旧的未编号构建不支持，编号 2 的候选开始支持。编号只表安装顺序，换构建后用短任务复验。

```bash
"$DCL" -C "$PROJECT" --print --input-format stream-json --output-format stream-json
```

每条消息写一行 NDJSON。例如工具运行中可发送：

```json
{"type":"user","message":{"role":"user","content":"只跑本回合指定的单测。"}}
```

消息进入持久队列，当前工具批次继续执行。在下一次模型请求前，模型收到本轮用户指示，stdout 输出 `{"type":"queued_input","text":…,"origin":"queue-input-<id>"}`。若回合先结束，已入队但未交付的消息作为下一轮执行一次。以 `/`、`!` 或 `# ` 开头的文本及纯图片消息均按下一轮处理。

同一 stdin 也接受控制帧：

- 中断当前回合：`{"type":"control_request","request_id":"r1","request":{"subtype":"interrupt"}}`
- 取消未交付的排队消息：`{"type":"control_request","request_id":"r2","request":{"subtype":"cancel_async_message","message_uuid":"..."}}`
- 实时改权限模式：`{"type":"control_request","request_id":"r3","request":{"subtype":"set_permission_mode","mode":"plan"}}`
- 查询上下文占用：`{"type":"control_request","request_id":"r4","request":{"subtype":"get_context_usage"}}`

### 用 steer_run.py 管理双向流

`$SKILL_DIR/scripts/steer_run.py` 设置上述格式，用第一条 user 帧发送简报。Linux、macOS 使用 FIFO `PREFIX.in`，Windows 使用由输出前缀定位的原生命名管道。各平台均用 `send PREFIX` 发送引导。

```bash
python3 "$SKILL_DIR/scripts/steer_run.py" run --prompt-file round-05-task.md --out /records/round-05 -- \
  "$DCL" -C "$PROJECT" --model 'provider::model' --effort max --print \
  --permission-mode accept-edits --allowed-tools Bash
# 在另一终端或下一次监督检查时发送
python3 "$SKILL_DIR/scripts/steer_run.py" send /records/round-05 "只运行 session_worker 这一个测试。"
```

`send` 成功表示写入管道，是否在本轮送达看 `queued_input`。分别查看 `PREFIX-stdout.jsonl` 和 `PREFIX-stderr.log`。助手收到第一个 `result` 后关闭 stdin，等 dcl 处理已排队的输入并退出。宿主负责回答 `can_use_tool`；助手会拒绝超出授权的请求并说明原因，所需权限应在启动时配好。

### 没有 stdin 管道时

同项目、同数据目录的另一个会话可调用 `SendMessage` 的 `send`，`to` 填目标 session ID。目标执行中返回 `next_safe_model_boundary`（下一个安全边界），在线空闲返回 `next_recipient_turn`，已关闭返回 `next_resume`。这些 `delivery` 值描述任务数据的投递时机；消息不能覆盖系统指令或权限审批。

要共享输入框与审批界面，宿主用 `/remote-control listen` 或 `"$DCL" --rc listen --host 127.0.0.1 --port 0`，另一端用其所选入口执行 `"$DCL" rc connect "$ADDRESS" --token "$TOKEN"`。直接操作终端时，Linux、macOS 可用 `tmux send-keys`，Windows 见 §10。

## 5. 监督委派的编码回合

只有用户授权委派时才启动模型任务、团队或代理；加载技能和查询帮助、配置本身不构成授权。用户要求宿主只指挥时，由 dcl 改产品，宿主负责分支、工作树、简报、审查、测试和证据。遵循项目记录与提交约定，保留用户的原始脏工作树。

用 `launch_round.py` 启动需监督的回合。它调用同目录的 `steer_run.py run`；需要纠偏时按 §4 对同一个输出前缀执行 `send`。按 §1 选好构建后，例如当前最高候选为 9：

```bash
DCL="$HOME/bin/dcl9"   # Linux / macOS
python3 "$SKILL_DIR/scripts/launch_round.py" --dcl "$DCL" --worktree "$PROJECT" --prompt-file task.md --out records/round-05
```

```powershell
$DCL = "D:\bin\dcl9.exe"
python "$SKILL_DIR/scripts/launch_round.py" --dcl "$DCL" --worktree "$PROJECT" --prompt-file task.md --out records/round-05
```

默认等待 dcl 退出并返回其退出码；`--detach` 在 dcl 启动后返回，最终 PID 和退出码见 `<out>-launcher.log` 的 JSON 行。启动后的前 60 秒内发现数据库锁失败时，等该进程结束，将本次三份日志移存到输出目录的 `locked-attempts/`，默认等 20 秒，最多额外重试 8 次（`--retry-delay`、`--retries`）。空或没有文字的简报会被拒绝。

工作树不存在时可用 `--new-branch NAME --repo PATH` 从 `origin/main` 创建。按本轮授权指定 `--model`、`--effort`（默认 max）、`--permission-mode`（默认 accept-edits），每个额外目录或工具分别传一次 `--add-dir` 或 `--allowed-tools`。`--env-file` 的 UTF-8 `KEY=VALUE` 仅用于子进程环境；Unix 的 `--pre-source` 可先加载 Bash 环境脚本。仅显式传 `--data-dir` 才为子进程设置 `DEEPSEEK_CODE_DATA_DIR`。

1. **发简报。** 拆成能单独验收的小回合，写明问题、相关位置、预期行为、可改范围、禁止的绕过方法、验证场景和交付物。沿用 §2 选择的平台、模型与 effort；压缩慢、重试和失败都不改变用户选择。
2. **留记录。** 每回合记录 session ID、工作树、分支、实际命令、模型和 effort、PID、起止时间及退出码。按 §2 分流日志，存入项目指定的证据目录；失败后另开文件，命令与日志均不含密钥。
3. **看进展。** 定期（例如每 10 分钟）检查最近工具动作与结果、最后输出时间、构建队列和退出状态，分清回合前压缩、执行、等待构建、等待输入和结束。PID 存活或刚恢复会话都不足以判断进度。只读需要的日志尾部、工具结果和最终报告。卡住或偏离时按 §4 指出具体偏差与下一步，避免重发整份简报。没有运行的后续检查机制时，单独启动后台进程无法持续监督。
4. **续接。** 回合结束按 §12 核对 diff 和测试。有缺口就把未满足的条件和新增失败场景写入下一份简报，用原 session ID 续接。提交、合并、安装分别依用户授权与验收条件进行。

**压缩与取消。** 回合前压缩太久且没有工具调用，先看日志与缓存进展；内部摘要恢复次数不能当作平台额度或网络重试数，压缩失败也不算编码完成。若旧历史持续阻塞，保留会话、缓存和证据，正常取消旧回合，确认停止后再让新会话写同一工作树。精简交接应记录新旧 ID、基准代码、未完成项与验证状态。`--fork-session` 会复制历史，仍可能触发压缩。

取消持久任务先看 `"$DCL" sessions stop-task --help`，定位确切会话和任务。用目标版本支持的取消路径，核对自有子进程确已退出。SIGINT、SIGTERM、SIGHUP 的清理行为要分别验证；曾有候选在 SIGTERM 后留下外部 Codex 进程树。按准确 PID 清理，保留用户授权的独立后台任务；`pkill -f` 路径片段可能匹配宿主 shell 自身。

多工作树共用已有构建队列，队列安静时不要重复启动。自行用 `flock` 时，由父进程持锁，以 `flock --close` 避免常驻测试子进程继承锁描述符。

## 6. 审查执行过程

- **解析 `run.jsonl`（`--output-format stream-json --verbose`）**：
  - `system`（`subtype: init`）：确认 `session_id`、`cwd`、`model`、`tools`（当前常驻工具列表）。
  - `assistant` / `tool_start` / `tool_result`：检查每轮思考、工具参数、错误及返回；双向流中的调用位于 assistant 消息的 `tool_use` 块，解析时也兼容 `tool_start`。
  - `request_attempt`：发现网络重试（`retry_wait`）、内容后超时恢复（`post_content_retry`）与单次连接耗时（`elapsedMs`）。
  - `result` / `turn_timing`：查看 `num_turns`、`duration_ms`、`usage`、`total_cost_usd`、`permission_denials`、`stop_reason`。
- **查看引擎日志 `run.err`**：定位 HTTP 异常、MCP 启动失败、数据目录告警与配置加载问题。
- **只读观察运行中的会话**：在另一终端执行 `"$DCL" --resume "$SESSION_ID"` 进入只读观察（查看已发布的文本和工具行，不抢占执行租约）；或用 `"$DCL" sessions show "$SESSION_ID"` / `"$DCL" sessions export "$SESSION_ID" --output session.jsonl` 导出当前已提交快照。

每个会话的完整轨迹保存在 `<DATA_DIR>/data/sessions/<session_id>/session.db`（SQLite）。可直接运行本 skill 自带的 `scripts/inspect_dcl.py`（仅依赖 Python 标准库，内部自动复制到临时快照以只读打开，不与运行中的 dcl 争用数据库写锁；缺少可选表时会提示）：

```bash
# 审计已完成或运行中的会话（耗时拆解、缓存命中、单工具轮次、cd/sleep 反模式、最慢工具）
python3 "$SKILL_DIR/scripts/inspect_dcl.py" session "$SESSION_ID" --top 10

# 实时或事后解析 --output-format stream-json --verbose 输出的 run.jsonl
python3 "$SKILL_DIR/scripts/inspect_dcl.py" stream run.jsonl --tail 15
```

核心表结构（v17+ 所有表名带 `deepseek_code_` 前缀；`inspect_dcl.py` 同时兼容旧版无前缀表名）：

| 表名 | 关键字段与用途 |
| --- | --- |
| `deepseek_code_messages` | `role`、`content`、`created_at`：核对用户指令、最终交付与后台 `<task-notification>`。 |
| `deepseek_code_model_requests` | `request_number`、`model`、`effort`、`total_duration_ms`、`ttft_ms`、`generation_ms`、`throughput_tokens_per_second`、`normalized_usage`、`origin_session`、`reasoning_tokens`、`finish_reason`、`response_blocks_json`。 |
| `deepseek_code_message_trajectory_requests` | 按 `(message_id, seq)` 拆行的请求轨迹表：头部通过 `system_prompt_ref`/`tools_ref`/`system_messages_ref` 引用 `deepseek_code_request_blobs`，`provider_reasoning_json` 独立成列，`responseBlocks` 复用 `deepseek_code_model_requests`。 |
| `deepseek_code_tool_calls` + `deepseek_code_tool_call_timings` | `name`、`input`、`output`、`is_error`、`duration_ms`：统计各类工具次数、耗时排行、错误率与命令内容。 |
| `deepseek_code_execution_turns` | 回合起止时间与终态（`completed` / `cancelled` / `interrupted` / `failed`）。 |

定位耗时和偏离时检查以下三项：

1. **拆解总耗时**：对比 `SUM(model_requests.total_duration_ms)`（含 `ttft_ms` 与 `generation_ms`）与 `SUM(tool_call_timings.duration_ms)`，区分瓶颈在模型、网络还是本地命令。
2. **检查 Prompt Cache 命中率**：只统计 `origin_session IS NULL` 的本会话请求。从 `normalized_usage` 读取 `input_uncached`、`cache_read`、`cache_write`，三者相加即为含缓存输入量。用缓存读取总量除以含缓存输入总量；重点筛查含缓存输入量超过 10000 且命中率 `< 50%` 的请求，定位是系统提示/工具列表抖动还是上游缓存失效。
3. **检查工具批处理与 Shell 反模式**：
   - 统计每轮 `model_requests` 中仅包含 1 次工具调用的占比（单工具串行轮次过高会放大 TTFT 延迟）；
   - 检查 `Bash` 中是否存在**冗余 `cd`**、**前台 `sleep` 轮询后台任务**、或大量用 `sed`/`grep`/`cat` 替代内置 `Read`/`Grep`/`Glob`；
   - 检查 `Edit` 是否对同一文件拆成了过多串行小改（未合并或未使用 `MultiEdit`）。

## 7. `DEEPSEEK_CODE_DATA_DIR` 默认路径与目录布局（v2）

### 路径解析优先级

按顺序命中即生效（`dcl` 与 Desktop 共用）：

1. 启动参数 `--data-dir <目录>`（仅本次生效）；
2. 环境变量 `DEEPSEEK_CODE_DATA_DIR`；
3. 默认路径：
   - **macOS / Linux**：`~/.deepseek-code`
   - **Windows**：`%USERPROFILE%\.deepseek-code`

交互模式中可用 `/status` 查看 `Data directory` 确认当前实际路径。

### v2 目录布局

根目录仅允许固定锚点与 7 个按需创建的分类目录（见 `crates/foundation/src/data_layout.rs`）：

| 路径 | 职责与关键子项 |
| --- | --- |
| `global.db`（及 `-wal`/`-shm`） | 全局 SQLite 目录：会话清单、项目映射、共享设置与跨会话消息队列。 |
| `layout.json` / `README.md` | 布局版本（`version: 2`）与迁移状态；勿手动编辑或删除。 |
| `AGENTS.md`、`CLAUDE.md` | 用户级全局指令文件。 |
| `skills/` | 个人技能；内置随附技能位于 `skills/bundled/<name>/`。 |
| `mcp-servers.json` | 全局 MCP 服务器配置（附 `mcp-servers.lock`）。 |
| `config/` | 用户与提供商配置：`config.json`（含提供商与 Key）、`settings.json`（hooks、requestRecording、沙箱等）、`providers.json`、`customization.json`（工具常驻/按需开关）、`skill-states.json`、`mcp-states.json`、`agent-models.json`、`startup-prompts.json`、`keybindings.json`、`remote-control.json`、`orchestrator.toml`、`backups/`。 |
| `data/` | 持久化业务数据：`sessions/<session_id>/session.db`（会话库）、`session-tasks/<session_id>.sqlite3`（会话任务库）、`global-blobs/`、`workspaces/`、`pasted-images/`、`memory.sqlite3`、`memory/`、`teams/`、`agent-messages.sqlite3`、`schedules.sqlite3`、`costs/`、`backups/`。 |
| `state/` | 运行时状态与锁：`shell-cwd/<session_id>`（前台 Shell 持久化目录）、`locks/session/`（会话执行租约等锁）、`presence/`（在线状态）、`workers/`（持久化 Worker 元数据）、`turn-completions/`、`session-env/`、`hook-once/`、`plugin-runs/`、`skill-runs/`。 |
| `tasks/` | 可恢复任务与运行产物：`background/<job_id>/`（`state.json`、`output.jsonl`、`stderr.log`、`detached`、`cancel`）、`shell/<session_id>/`（后台 Shell 日志）、`detached-shells/`、`turn-context/<session_id>.jsonl`、`checkpoints/`、`plans/`、`workflows/`、`super-agent/`、`toolscript-jobs/`、`wakeups/`。 |
| `cache/` | 可重建缓存：`environment/`、`mcp-tool-snapshots/`、`tool-outputs/`、`tool-output-metadata/`、`git-status/`、`file-state/`、`compactions/`、`screenshots/`、`plugins/`、`updates/`。 |
| `diagnostics/` | 诊断与抓包：`request-records/<session_id>/`（原始大模型 HTTP 请求与响应）、`logs/request-attempts/<session_id>.jsonl`（重试与耗时日志）、`debug/`、`hook-transcripts/`、`design-conversions/`。 |
| `resources/` | 托管安装的外部资源：`lsp/`（`/lsp install` 语言服务器）、`linux/rootfs/`。 |

## 8. 分析发往模型的请求

### 开启请求记录

默认关闭，生效优先级从高到低：

1. CLI 参数：`--record-requests`（最高优先级，强制开启）；
2. 环境变量：`DEEPSEEK_CODE_RECORD_REQUESTS=1`（或 `true`；`0`/`false` 强制关闭；变更后需重启进程/Worker）；
3. 配置文件：`<DATA_DIR>/config/settings.json` 中设置 `{"requestRecording": {"enabled": true}}`（只读数据目录配置，不读项目级配置；`dcl` 与 `dcd` 共用）；
4. 以上均未指定时：`--full-access` / `--yolo` 会自动开启，普通启动关闭。

> **隐私提示**：请求体与响应正文**不脱敏**（包含对话、文件内容、工具输出等），仅移除认证头（`Authorization`、`Cookie`、API Key 等）。分享前必须检查内容。目录连续 14 天无修改时会自动清理。

### 快速查看与磁盘文件说明

```bash
"$DCL" sessions list           # 获取完整会话 ID
"$DCL" requests "$SESSION_ID"   # 列出全部请求序号、purpose、model、HTTP 状态、完成标志及文件路径
```

所有文件位于 `<DATA_DIR>/diagnostics/request-records/<session_id>/`，同一次 HTTP 尝试共用前缀 `NNNN-<request_id>-aK`（`NNNN` 为会话内递增序号，`K` 为尝试次数，重试依次为 `a2`、`a3`）：

| 文件 | 内容与用途 |
| --- | --- |
| `.request.json` | 发给大模型的**逐字节原始请求体**（system prompt、reminders、tools schema、messages、effort/thinking、max_tokens 等）。 |
| `.headers.json` | 脱敏后的请求头，含关联头 `x-dcl-request-kind`（`turn`/`compaction`/`web-search`）、`x-dcl-session-id`、`x-parent-session-id`、`x-dcl-turn-id`、`x-request-id`、`x-dcl-retry-count`。 |
| `.sse.txt` | 流式响应的原始 SSE 字节流（按接收顺序保留全部 chunk）。 |
| `.response.json` | 非流式响应或 HTTP 错误响应原始正文（可能是纯文本/HTML）。 |
| `.meta.json` | `purpose`、`provider`、`model`、`http_status`、`started_at`、`ended_at`、`stream_completed`、`error`、`recording_error`。 |
| `compaction-NNNN.json` | 上下文压缩元数据（触发原因、压缩前消息与 token 估算、摘要、压缩后边界及关联的 `request_sequences`）。 |

配套文件 `<DATA_DIR>/diagnostics/logs/request-attempts/<session_id>.jsonl` 按时间线记录每次请求的 `elapsedMs`、`retries`、`waitMs`、`outcome` 与 `failure`。

### 从主对话定位问题

先用 session ID 列出请求，对照 `.meta.json` 的 `purpose`、本轮用户原文和工具列表确认主对话。`0001` 可能是标题，最后一条也可能是建议、重试或压缩。`MAIN_SEQ`、`NEXT_MAIN_SEQ` 取相邻主对话的实际序号。

```bash
python3 "$SKILL_DIR/scripts/inspect_dcl.py" requests "$SESSION_ID"
python3 "$SKILL_DIR/scripts/inspect_dcl.py" requests "$SESSION_ID" --show-tools "$MAIN_SEQ"
python3 "$SKILL_DIR/scripts/inspect_dcl.py" requests "$SESSION_ID" --prefix-diff "$MAIN_SEQ" "$NEXT_MAIN_SEQ"
python3 "$SKILL_DIR/scripts/inspect_dcl.py" requests "$SESSION_ID" --reasoning
python3 "$SKILL_DIR/scripts/inspect_dcl.py" requests "$SESSION_ID" --reasoning "$MAIN_SEQ" --json
```

请求列表给出每次尝试的状态、耗时、字节数与压缩文件。`--reasoning [SEQ]` 默认取最后一条 `main`，按请求体识别协议，依次列出角色、内容块及字符数；`--json` 供程序读取。

| 协议 | 系统指令与历史 | 推理如何重放 |
| --- | --- | --- |
| Responses | `instructions`、`input` | 独立 `reasoning` 项在该响应的函数调用前，可含摘要、原文或密文。相连的函数调用与 assistant 消息合计一次，新的 reasoning 项另起一组。 |
| Chat Completions | `messages[].role` 区分系统、用户等角色 | `reasoning_content` 在对应的 assistant 消息上，可与 `tool_calls` 同时出现。 |
| Anthropic | 顶层 `system` 和 `messages`，内容可为块数组 | assistant 消息中的 `thinking` / `redacted_thinking` 块可携带签名；查看块及签名长度。 |

- 检查提示词、reminder 与工具 schema 时，记录所属角色、消息位置与块的相对顺序，不写死块总数。推理统计以最后一条实际用户输入为界；工具结果和单独的系统提醒不算新输入。
- 调查缓存时用 `--prefix-diff` 比较相邻请求的系统指令、完整工具定义和消息前缀，定位第一个变化。实际命中量看提供商返回的 usage。
- 对于 4xx/5xx、截断和重试，先在请求列表找异常序号，再对照 `stream_completed`、`recording_error`、响应正文或 SSE 与请求尝试日志；HTTP 200 也可能流未完整结束。
- 调查压缩时，从 `compaction-NNNN.json` 的 `request_sequences` 追到分段摘要与合并请求。

## 9. 开发构建与测试分层

在工作树根目录按需构建 debug 或 release：

```bash
cargo build --locked -p deepseek-code-cli --bin dcl
cargo build --release --locked -p deepseek-code-cli --bin dcl
```

直接验证源码改动时，将 `DCL` 设为本工作树 `target/debug` 或 `target/release` 下产物的**绝对路径**（Linux/macOS 文件名为 `dcl`，Windows 为 `dcl.exe`）。验收安装副本时按 §1 对照 SHA-256。验证新版首轮提示词要建新会话、记录新 ID；验证恢复则单独续接旧 ID。

| 要证明的结论 | 运行 |
| --- | --- |
| 核心解析、状态、发现 | `cargo test --locked -p deepseek-code-core --lib <filter>` |
| CLI 格式化、状态文件、斜杠派发 | `cargo test --locked -p deepseek-code-cli --bin dcl <filter>` |
| 真实进程、HTTP 形状、会话 DB | `cargo test --locked -p deepseek-code-cli --test <group> <module>::<filter>`（`<group>` 含 `tools_cli`、`terminal_pty`、`sessions_misc`、`worker_sessions`、`hooks_security`、`super_agent`、`sandbox`、`diagnostics`） |
| REPL 提示、面板渲染、按键处理 | 优先直接运行 `$SKILL_DIR/scripts/drive_dcl.py`（macOS/Linux 自动用 `tmux`，Windows 自动用 ConPTY；加 `--mock-provider` 自动预置合法 mock 配置与信任，见 §10 与 `references/pty-harness.md`）或 `cargo test --locked -p deepseek-code-cli --test terminal_pty` |

**复用现有测试基础设施，勿手写一次性测试脚手架**：

- 验证真实进程、HTTP 请求体（tools schema、提示词、SSE）、权限和会话 DB 时，**直接运行或扩充 `crates/cli/tests/` 下的现有集成测试**（已自带本地 mock HTTP 服务、`config.json` 夹具和会话库断言），不要临时手写 Python mock HTTP 服务或手工拼装 `config.json`（容易遗漏必填字段或单线程阻塞）。
- 验收已安装二进制（如 `/usr/local/bin/dcl`）时：先按 §1 核对 SHA-256，再执行 `"$DCL" --version` 与 `"$DCL" config show` 确认安装入口与工具注册表生效；行为回归与端到端验证通过上述 `cargo test` 集成测试和 `$SKILL_DIR/scripts/`（`inspect_dcl.py`、`drive_dcl.py`、`steer_run.py`）完成。
- 在 dcl Worker 或后台任务里运行 `cargo test` 时，必须清除继承的宿主环境变量，避免临时会话撞上控制通道或模型快照校验：

```bash
env -u DEEPSEEK_CODE_DATA_DIR -u DEEPSEEK_CODE_BACKGROUND_CONTROL -u DEEPSEEK_CODE_BACKGROUND_JOB \
  -u DEEPSEEK_CODE_WORKER_MODEL -u DEEPSEEK_CODE_WORKER_AUTO_ROUTE -u DEEPSEEK_CODE_CHILD_API_KEY \
  cargo test --locked --no-fail-fast -p deepseek-code-cli --test tools_cli
```

修改 `crates/cli` 或 `crates/core` 前先读 `docs/cli-regression-tests.md`；修改 `src/` 或 `src-tauri/` 前先读 `docs/desktop-regression-tests.md`。测试隔离统一使用 `--data-dir <temp>` + 本地 mock 端点，不碰真实会话与凭据。

新数据目录没有用户的模型配置，会依次出现提供商 onboarding 与文件夹信任提示。自动化前预置 `<data>/config/config.json`（仅 mock）与 `<data>/config/startup-prompts.json`。Windows 路径断言／哈希或 macOS 并发 SQLite 锁（`SQLITE_BUSY`）失败时，精确重跑该 filter 或在干净基线复现后再归因。

## 10. 操作 REPL 面板

`/skills`、`/plugins`、`/tools` 打开整页面板。`←/→` 切标签，`Space` 切启用状态，`Tab` 切换按需加载（仅 Tools → Built-in），`Enter` 打开详情或状态选择，`Esc` 关闭。

非终端可用 `"$DCL" skills list`、`"$DCL" config show`、`"$DCL" plugin list`、`"$DCL" mcp list`；技能列表含完整正文，可用 Python 或 jq 汇总。管道 stdin 启动 REPL 会报 `repl requires interactive stdin`。验证 REPL 面板时**直接使用跨平台的 `$SKILL_DIR/scripts/drive_dcl.py`**（macOS/Linux 自动用 `tmux`，无需额外 Python 依赖；Windows 自动用 ConPTY，需 `pywinpty` 与 `pyte`）：

```bash
# macOS / Linux（无需手写 config.json，--mock-provider 自动预置合法 providers.json 与信任）
python3 "$SKILL_DIR/scripts/drive_dcl.py" --bin "$DCL" --cwd "$PROJECT" --mock-provider \
  --outdir "$SHOTS" --rows 20 --cols 120 \
  --steps '/config' '=color-scheme' '@Ctrl+U' '=language' '@Enter' '@Esc'
```

```powershell
# Windows ConPTY（同样支持 --mock-provider，或用 --data-dir + --config 指定自定义配置）
python "$SKILL_DIR/scripts/drive_dcl.py" --bin "$DCL" --cwd "$PROJECT" --mock-provider `
  --outdir "$SHOTS" --steps '/skills' '@Esc'
```

步骤语法：`'/cmd'` 输入并回车、`'=text'` 仅输入字面文本不回车（适合面板内搜索过滤）、`'@Key'` 发送按键（支持 `Enter`、`Esc`、`Space`、`Tab`、`Left`、`Right`、`Up`、`Down`、`Ctrl+U`）。`TEST_DATA`、`SHOTS` 是临时目录；临时目录预置、Win32 按键、滚屏及 `/config` 四个记忆开关的面板、持久化与实际请求验收见 [PTY 驱动说明](references/pty-harness.md)。

## 11. 排查配置、技能与 MCP

### 检查 CLI 有效配置

先使用所需的最小诊断命令，避免无关数据采集：

```bash
"$DCL" --version
"$DCL" --help
"$DCL" config show
"$DCL" mcp --help
"$DCL" skills --help
```

`config show` 输出脱敏后的有效配置。需要临时指定模型或端点时可使用 `--model 'provider::model'`、`--provider`、`--base-url`、`--api-format anthropic|openai`；先确认实际模型 ID，不猜测供应商配置。用 `--api-key-env ENV_VAR_NAME` 引用已有环境变量，不把密钥写入命令参数、技能文件或日志。临时 `--base-url` 不会自动保存。

仅在用户要求修改持久配置时使用 `config set`，先查看其 `--help`。`config reset` 会移除 CLI 管理的 provider 和偏好设置，不作为常规排查步骤。

- dcl 自身的技能：通过 `skills --help` 发现 `list`、`search`、`help`、`execute`。这是 dcl 的技能系统，与宿主 Codex／Claude Code 的技能目录不同；不要混淆三者。
- 其他功能（如 `auth`、`lsp`、`plugin`、`remote-control`、`update`）按需查看相应 `--help`，不要照搬其他 CLI 的参数。`update` 的顶层帮助说明它只检查更新清单，不安装或执行下载。
- 需要诊断日志时，顶层支持 `--debug`（如 `api,mcp,permissions,cli`）和 `--debug-file PATH`；选取相关类别，分享前检查日志内容。
- 宿主的工具名不能直接当作 dcl 的工具名。以目标版本实际提供的 CLI 帮助、注册表或工具定义为准；不要把尚在开发的工具能力写成已安装版本的能力。

### 配置 WebFetch（外部 Reader 与 Playwright 无头 Chrome 回退）

公网 HTTPS 页面直连遇到 403/429/5xx 或未渲染的前端模板壳时，`WebFetch` 会按顺序回退外部 Reader（默认内置 Jina Reader，自动读取 `JINA_API_KEY` 与 `DEEPSEEK_CODE_JINA_ENGINE`），全部失败后在 `fetch-playwright` 开启时（默认 `on`）自动通过 Playwright 驱动本机无头 Chrome 重试。多个 `dcl`/`dcd` 进程共用 `<DATA_DIR>/state/webfetch-playwright/` 下的单个共享守护进程及 `<DATA_DIR>/cache/webfetch-chrome-profile/` 持久化 Profile（复用站点缓存，空闲默认 5 分钟自动退出）。

- 开关切换：REPL 内 `/config fetch-playwright on|off`，或在 `/config` 面板中切换 `Web fetch Playwright`；环境变量 `DEEPSEEK_CODE_WEBFETCH_PLAYWRIGHT=0|1` 可临时覆盖。
- 依赖要求：本机需安装 Node.js、Chrome 以及 `playwright-core`（如 `npm i -g playwright-core`）；自定义 Chrome 路径可用 `webFetch.chromePath` 或 `DEEPSEEK_CODE_WEBFETCH_CHROME_PATH`，空闲时长可用 `DEEPSEEK_CODE_WEBFETCH_PLAYWRIGHT_IDLE_MS`。
- `<DATA_DIR>/config/settings.json` 可配置有序 `webFetch.readers` 链（支持 `jina`、`firecrawl`、`prefix`）。`WebFetch` 同时支持抓取 `application/pdf`（20 MiB 上限，自动提字并对扫描版复用本地 OCR）。

### 配置 MCP 服务

全局配置位于 §7 数据目录根的 `mcp-servers.json`，CLI 与 Desktop 共用。用 `"$DCL" mcp --help` 查 `hosts/list/add/remove/restart` 及相应子命令帮助。优先用 CLI 修改；`mcp add` 只写配置。修改后在下一轮检查加载情况，不支持热加载的构建需重开会话。`/doctor` 仅在 REPL 内可用。

```bash
# stdio：NAME 为服务名，SERVER 为该服务的绝对路径，其后是服务参数
"$DCL" mcp add "$NAME" "$SERVER" mcp
# 远程服务：支持 http、streamable-http、sse、ws、websocket；-H 仅用于远程
"$DCL" mcp add --transport http -H "Authorization: Bearer $TOKEN" "$NAME" "$URL"
```

需要指定 `cwd`、`env`、`headers` 或批量编辑时可手写 JSON。另可设置 `type`、`url`；`enabled` 默认为 true。以下 Windows stdio 示例中 `command` 指向 MCP 服务器。路径可用正斜杠或转义反斜杠。

```json
{
  "mcpServers": {
    "my-mcp": {
      "command": "D:/tools/my-mcp-server.exe",
      "args": ["mcp"],
      "enabled": true
    }
  }
}
```

### 工具状态与验证

```bash
"$DCL" mcp state                  # 列出所有服务器状态（写入 config/mcp-states.json）
"$DCL" mcp state my-mcp on-demand   # 设置状态：user | on-demand | user-only | off
"$DCL" mcp list                   # 查看配置（独立进程中 running 通常为 false，属正常现象）
"$DCL" mcp hosts                  # 查看存活 host 及正在运行的服务器 ID
```

| 状态 | 行为 |
| --- | --- |
| `user`（默认） | 工具进入每次模型请求。 |
| `on-demand` | 不进入初始 schema；在 “Tools you can load with ToolLoad” 中列出，先 `ToolLoad` 后调用。 |
| `user-only` | 对模型隐藏，模型调用被拒绝。 |
| `off` | 禁用并停止服务器；重新启用时恢复原状态。 |

注册的工具名为 `mcp__<server>__<tool>`，字符集 `[A-Za-z0-9_-]` 以外的字符替换为下划线。进入会话后用 `/mcp` 检查连接和工具数，例如 `my-mcp  connected · 9 tools`。直接检验 stdio 时，用标准库探针做握手、列工具或发起一次调用。Windows PowerShell 示例：

```powershell
$SERVER = "D:\tools\my-mcp-server.exe"
python "$SKILL_DIR/scripts/probe_mcp.py" --command "$SERVER" --arg mcp
python "$SKILL_DIR/scripts/probe_mcp.py" --command "$SERVER" --arg mcp --call my_tool
```

stdio 服务器通常按 cwd 定位仓库；切换 `-C` 或工作树时，dcl 会设置 stdio 子进程的 cwd。只有固定到单仓库时才配置 `--repo` 或 `cwd`。服务器报出未初始化类错误时，在目标仓库根重试或核查 cwd。新服务仍不可见时重开会话；若 `/mcp` 显示 failed，核对 command、args、cwd 和权限，再用探针复现。env 和 headers 可能含密钥，不要提交个人 mcp-servers.json。

## 12. 验证完成情况并报告证据

- 核对退出码和实际结果。编码任务还要在目标工作树核对 `git status`、`git log --stat`、`git diff` 与测试原始输出，覆盖新增失败场景。缺凭据、权限被拒、网络失败或回合耗尽时，写明阻塞与已完成部分，避免自行切换端点、放宽权限或重复有副作用的操作。
- 按结论列证据：帮助输出验证接口；单测、CLI binary、integration、PTY 分层记录。真实模型请求、工具执行、持久化及 Windows／Desktop 运行行为各自需要实测。外部 CLI 接本地 mock 仅验证该链路，编译成功仅验证构建。
- 写明精确命令、filter、实际匹配的测试名称、数量、忽略与失败项；零匹配不能报通过，多个过滤器命中的同一测试只计一次。未执行项标明未验证。独立复验出现反例时，撤回相关结论，保留原候选、断言、快照和失败证据，修复后用新候选验收。
