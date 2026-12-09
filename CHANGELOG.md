# Changelog

本项目的所有重要变更都会记录在此文件中。版本号遵循 [Semantic Versioning](https://semver.org/)。

## [Unreleased]

### 变更（Changed）

- **项目更名为 Slim（`slim`）**：包名、CLI 命令、默认数据目录（`~/.slim/`）、环境变量前缀（`SLIM_LANG` / `SLIM_DISABLE`）与仓库地址统一更名为 `slim`（原 SlimGate）；`slim shell install` 与 `slim shell uninstall` 兼容自动清理旧版 `slimgate` Shell 集成块。
- **多 Agent 适配层（`src/agents.rs`）**：抽离独立的只读配置发现与无侵入 `wrap` 适配层，支持 Claude Code、Codex CLI（`~/.codex/config.toml` 与 `-c` 覆盖）、Aider（`~/.aider.conf.yml`）以及通用 `*_BASE_URL` / `*_API_BASE` 环境变量。

## [0.2.0] - 2026-12-09

### 新增（Added）

- **智能初始化向导（`slimgate init`）**：只读识别 `~/.claude/settings.json` 与当前环境变量中的上游地址（绝不修改客户端原文件），识别到 DeepSeek 等已知上游时自动附带参考定价，并可在向导末尾一键开启终端快捷接管；新增 `--force` 支持按需重置配置。
- **一键 Shell 集成（`slimgate shell install|uninstall|print`）**：支持 PowerShell、Bash、Zsh，在 Shell 配置文件中写入带标记块的轻量包装函数（可幂等更新与一键无残留卸载），之后直接输入 `claude` / `codex` 即可自动走 SlimGate，无需手敲 `slimgate wrap --`。随时可通过 `SLIMGATE_DISABLE=1` 临时跳过代理。
- **会话退出一行战报与速览统计（`slimgate stats`）**：退出 `slimgate wrap` 时自动在 stderr 打印一行本次会话的请求数、压缩节省 Token、缓存命中率与预估花费；新增 `slimgate stats [--days N|--session ID] [--json]` 随时快速查看汇总与渠道明细，无需另开全屏 TUI。
- **后台生命周期管理（`slimgate status` / `slimgate stop`）**：后台模式自动维护 `slimgate.pid`，支持一键查看运行状态与今日统计、一键停止后台进程，并阻止重复启动后台实例。

## [0.1.1] - 2026-12-09

### 修复（Fixed）

- **`slimgate wrap -- claude` 零侵入接管**：包裹 `claude` 时自动通过临时 `--settings` JSON 文件在当次会话覆盖 `env.ANTHROPIC_BASE_URL` 指向本地代理，退出后自动删除，**不再需要修改 `~/.claude/settings.json`**；即使原有配置已固定 DeepSeek 或第三方中转地址也能直接接管。若命令中已传入 `--settings`，会自动复制到临时文件合并，不改动原文件。
- **Windows 命令封装解析**：修复 Windows 上 `slimgate wrap` 无法直接启动 npm 安装的 `.cmd` / `.bat` 命令（如 `claude.cmd`、`codex.cmd`）的问题，按 `PATHEXT` 自动解析真实可执行文件。
- **回环代理排除**：`slimgate wrap` 自动为子进程追加 `127.0.0.1,localhost` 到 `NO_PROXY` / `no_proxy`，避免开启系统代理时发往本地 SlimGate 的请求被错误绕走。
- **CI 稳定性**：放宽 `tests/pipeline.rs` 停止与统计落盘等待超时并补充错误上下文，消除 Windows CI 偶发超时。

### 文档（Docs）

- 在 README 中补充 macOS / Linux（Shell）与 Windows（PowerShell）预编译二进制一键安装命令，以及 `slimgate wrap -- claude` 零侵入机制说明。

## [0.1.0] - 2026-12-09

### 新增（Added）

- 支持 Anthropic（`/v1/messages`、`/v1/messages/count_tokens`）、OpenAI（`/v1/chat/completions`、`/v1/responses`）与 `/v1/models` 的本地 Rust HTTP/SSE 反向代理。
- 内置 7 条确定性工具输出压缩规则、内容寻址磁盘缓存与超限截断 `blobs/` 原文快照机制，维持上游 Prompt Cache 前缀稳定。
- 支持多上游 `tier` 分层与平滑加权轮询（SWRR）、`model_map` 模型映射、`429` 限流冷却、连续失败 30 秒熔断探测与 SSE 首包前无感故障切换，支持 `config.yaml` 保存热重载。
- 内置 `slimgate init`、`slimgate start`（前后台）、`slimgate wrap` 及中英双语实时终端看板 `slimgate top`，本地 SQLite（WAL）仅保存统计元数据不落盘正文。
- 接入 `cargo-dist` 与 GitHub Actions，提供 Windows、Linux（musl）、macOS 预编译二进制包与一键安装脚本。
