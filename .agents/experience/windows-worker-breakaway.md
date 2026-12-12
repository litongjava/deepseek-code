---
name: Windows Worker 拒绝显式脱离或误杀已脱离服务
description: '持久 Worker 内 Bash(detach: true) 返回 isolated: false，或返回 true 但服务仍随超时强制取消退出。'
---

## Symptom

Windows 下服务启动成功，但提示宿主的 Job Object 不允许 breakaway。只允许显式脱离后，服务仍可能被后续回合的强制取消终止。

## Cause

Supervisor 给会话引擎分配的 Job Object 只设了 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`，导致 `CREATE_BREAKAWAY_FROM_JOB` 被拒绝。即使成功脱离，父进程关系也不会改变，`taskkill /T` 仍会沿父 PID 找到服务。

## Fix

只在 Worker 的 Job 上额外启用 `JOB_OBJECT_LIMIT_BREAKAWAY_OK`，保留普通后代的自动回收和终端、MCP 的原策略。强制取消按 Worker 的 Job 终止成员，不按父 PID 遍历。其他宿主的外层 Job 仍可能限制进程寿命。

## Verification

Windows 上运行 `cargo test --locked -p deepseek-code-cli --test worker_sessions detached_shell_survives`。原实现未通过 `isolated` 断言；只加标志时未通过强制取消后的存活断言。两处修复后，两项测试均通过：固定进程句柄确认服务在 Worker 正常关闭和强制取消后仍存活，托管命令在强制取消时退出。测试随后显式停止服务。

验证正式安装时，测试模块用 `env!("CARGO_BIN_EXE_dcl")` 在编译时选定路径，运行时改环境变量无效。将该模块单独编译并指向正式入口，核对新 Supervisor 和 Worker 的实际可执行文件路径。同一测试在更新前复现 `isolated: false`，更新后两个场景均返回 `isolated: true`，未出现 breakaway 警告。新旧构建的版本号相同，应比对 Release 与安装文件的 SHA-256。
