# Repository Guidelines

## Project Structure & Architecture

- `src/`: React/TypeScript UI, API adapters, hooks, stores, and colocated tests. Assets live in `src/assets/` and `public/`.
- `crates/core/`: shared Rust engine, persistence, permissions, and services. Keep business logic here, independent of Tauri.
- `crates/computer-use/`: cross-platform Accessibility-first Rust Computer Use engine (Windows/Linux/macOS) and stdio MCP server (`dcl cua mcp`).
- `crates/computer-control/`: legacy global-coordinate + full-screen screenshot desktop control crate (`computer_control` on-demand tool).
- `crates/design-converter/`: standalone embedded reference design-converter assets crate.
- `crates/toolscript/`: embedded QuickJS (`rquickjs`) bounded scripting and persistent REPL (`ReplSession`) engine.
- `crates/cli/`: standalone `dcl` executable; it must work without Desktop or the port 30085 Bridge.
- `src-tauri/`: Desktop adapters and Bridge routes.
- `scripts/`: build orchestration; `docs/`: architecture and migration references.

## 项目地图：按任务找入口

在本仓库根目录运行 CodeGraph，而不是在包含多个仓库的上级目录：`codegraph node compose_customized` 看实现，`codegraph callers compose_customized` 找调用方，`codegraph impact cache_blocks` 查改动会影响谁。同名符号可用 `--file` 限定；遇到索引标注文件已变更，以工作区源码为准。

- Bash 与输出预览: `crates/core/src/tools/bash_process.rs`, `crates/core/src/tools/bash_spill.rs`, `crates/core/src/native_engine/model_tool_output.rs`
- CLI 启动与会话: `crates/cli/src/main.rs`, `crates/cli/src/session.rs`, `crates/cli/src/worker_frontend.rs`
- Desktop 前端与 Bridge: `src/api/customization.ts`, `crates/server/src/bridge/routes/customization.rs`, `src-tauri/src/lib.rs`
- GitHub 工具: `crates/core/src/tools/github.rs`, `crates/core/src/tools/github`
- MCP: `crates/core/src/mcp`, `crates/cli/src/mcp_menu.rs`
- Provider 面板: `crates/cli/src/provider_panel.rs`
- ToolScript: `crates/toolscript`, `crates/core/src/native_engine/toolscript_job.rs`
- 会话存储: `crates/core/src/runtime.rs`, `crates/core/src/db/session_store`, `crates/core/src/db/message_repo.rs`
- 定时任务: `src/components/SettingsPage.tsx`, `crates/core/src/scheduler`
- 工具循环: `crates/core/src/native_engine/tool_loop.rs`, `crates/core/src/native_engine/tool_loop`
- 权限判定: `crates/core/src/permissions`, `crates/core/src/native_engine/tool_loop/permission_check.rs`
- 界面语言: `src/locales`, `src/hooks/useI18n.ts`
- 桌面操控: `crates/computer-use`, `crates/computer-control`
- 系统提示词: `crates/core/src/prompt`, `crates/core/src/native_engine/engine_core.rs`, `crates/core/src/performance/mod.rs`
- 经验文件: `crates/core/src/experience.rs`, `crates/core/src/experience`
- 配置与 /config: `crates/cli/src/config.rs`, `crates/cli/src/interactive_config.rs`, `crates/cli/src/settings_dialog.rs`, `crates/core/src/config`
- 项目知识: `crates/core/src/project_knowledge`, `crates/core/src/prompt/knowledge.rs`, `crates/cli/src/doctor_commands/knowledge.rs`

## Build, Test, and Development Commands

Use Node.js 22+, Rust, and the platform's Tauri prerequisites.

- `npm ci`: install locked frontend dependencies.
- `npm run tauri -- dev`: launch Desktop with the Vite development server.
- `npm run dev`: run the frontend development server alone (`TAURI_DEV_HOST` or `-- --host <ip>` to serve it beyond loopback).
- `npm run build:all`: build CLI, Desktop, and installers into `artifacts/`.
- `cargo build --locked -p deepseek-code-cli`: build only the standalone CLI.
- `npx tsc --noEmit`: check TypeScript types.
- `npm run test:run`: execute frontend tests once.
- `cargo test --locked -p deepseek-code-core --lib --tests`: run core tests; use `-p deepseek-code-cli` or `-p deepseek-code-desktop` for those packages.
- `cargo check --locked -p deepseek-code-desktop --all-targets`: check Desktop targets.

Cargo output is configured under the workspace root `target/`.

## Coding Style & Naming

Match surrounding code: TypeScript uses two-space indentation, PascalCase components, and camelCase functions/hooks. Rust uses four-space indentation, snake_case modules/functions, and PascalCase types. Format changed Rust code with `rustfmt`; avoid unrelated formatting churn. No ESLint or Prettier configuration is currently provided. Run `git diff --check` before committing.

## Testing Guidelines

Frontend tests use Vitest, jsdom, and React Testing Library; name files `*.test.ts(x)` or `*.spec.ts(x)`. Rust integration tests live in each crate's `tests/` directory. No numeric coverage threshold is configured. After changing `crates/cli` or `crates/core`, read `docs/cli-regression-tests.md` and run the checks it selects for the changed files, so other features are confirmed unaffected. After changing `src/` or `src-tauri/`, do the same with `docs/desktop-regression-tests.md`. New features need unit tests; what code cannot test goes into those documents as test instructions. Test changed behavior, failures, cancellation, and persistence where applicable; use temporary directories and local mock endpoints instead of real credentials.

When a task carries an explicit plan or requirements, keep a lightweight requirement-to-evidence list in the task's own record instead of a new workflow. Before implementing, name each requirement and how it will be verified. Before reporting, bind each one to the exact command or scenario, its result, and the evidence path. Report implemented, verified, and unverified separately, and leave unrun items unverified rather than inferring them from related tests. Check the test names and counts actually produced: a filter can match another module, and a suite may be ignored or cover only one protocol. Do not move a scale or a result from one evidence layer (unit, integration, ConPTY, Desktop) to another. A completed run status means the process ended normally, not that every requirement passed.

## Commits & Pull Requests

Use English imperative messages with existing prefixes such as `feat:` and `fix:`. Describe the problem, resulting behavior, and validation in PRs; link relevant issues and include screenshots for UI changes. Identify unverified platforms or external integrations explicitly.

## Agent & Documentation Instructions

Read PowerShell text explicitly as UTF-8; avoid console tables. The sibling `deepseek-code-docs` repository holds user documentation. Keep reusable development records, acceptance evidence and test scripts in the sibling `dev-support/deepseek-code` directory, screenshots in its `assets/` folder, and reusable test environments in `D:\wsl`. Use `temp` only for disposable work. For browser testing, use `D:/code/project/project-browser-use/deepseek-browser-use`, read its skills, and show the test process. Continue CLI work from `docs/cli-remaining-work.md`. Never commit credentials or modify the original CLI repository.

<!-- aoci:begin -->
