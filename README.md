# Slim

面向 Coding Agent 的轻量本地 Rust API 代理：在请求发往模型前确定性地压缩冗长工具输出，在流式首事件下发前自动切换故障上游，并在终端中实时展示会话用量、压缩收益与渠道健康状态。

![Slim 终端实时看板](media/slim-demo.gif)

---

## 为什么用 Slim

AI 编程助手在执行测试、查看 `git diff`、列出目录树或读取大段命令输出时，往往会把数万字符的噪音写入对话历史，不仅迅速耗尽上下文窗口和预算，还容易在单渠道限流（`429`）或波动时中断任务。

Slim 作为运行在 `127.0.0.1` 的本地反向代理，在不改动 Agent 本身的前提下提供三项核心能力：

- **确定性工具输出压缩**：仅针对超过阈值的文本类工具输出做结构化压缩，保留失败堆栈与关键诊断信息；相同内容与规则始终产出完全一致的字节序列，维护服务端 Prompt Cache 前缀稳定，超长截断时自动保存完整原文快照供按需回读。
- **多上游路由与首包前故障切换**：支持 `tier` 分层与平滑加权轮询（SWRR），针对 `429` 限流、`5xx`、连接失败、首包超时及 Anthropic 首事件过载在首个有效 SSE 事件透传前无缝切至备用渠道，内置冷却退避与熔断探测。
- **本地实时看板与零正文落盘统计**：内置中英双语终端看板 `slim top` 与速览命令 `slim stats`，实时呈现花费、预估节省 Token 与金额、缓存命中率、渠道健康状态与 P95 延迟；SQLite 仅保存请求元数据与用量指标，不记录请求或响应正文。

---

## 工作原理

```text
Coding Agent (Claude Code / Codex CLI / Cline / Aider / ...)
       │  HTTP / SSE (ANTHROPIC_BASE_URL / OPENAI_BASE_URL)
       ▼
┌──────────────────────────────────────────────────────────┐
│                   Slim (127.0.0.1:8787)                  │
│                                                          │
│  1. 工具输出压缩引擎 ──▶ compression-cache/ & blobs/      │
│  2. 多上游路由与容错 ──▶ SWRR / Tier / 冷却 / 30s 熔断     │
│  3. 旁路 SSE 用量解析 ──▶ telemetry.sqlite3 (WAL)         │
└──────────────────────────┬───────────────────────────────┘
                           │                  ▲
                           ▼                  │ 只读查询
          Anthropic / OpenAI / 兼容上游    slim top / stats
```

---

## 适用范围与支持协议

Slim 适用于底层走标准 Anthropic / OpenAI / Gemini HTTP 协议，且允许自定义 `ANTHROPIC_BASE_URL`、`OPENAI_BASE_URL` 或 `GOOGLE_GEMINI_BASE_URL` 的 Coding Agent。

| 接入方式 | 说明 |
| :--- | :--- |
| **官方 API Key**<br>✅ 完整支持 | 适用于 Anthropic / OpenAI / Google Gemini 官方接口（Claude Code、Codex CLI API Key 模式、Gemini CLI、OpenCode、Cline、Cursor BYOK 等）。完整支持上下文压缩、多上游故障切换、缓存统计与内置公开费率估算。 |
| **兼容协议 / 套餐 / 中转 / 本地模型**<br>✅ 支持 | 适用于兼容 Anthropic / OpenAI / Gemini 协议的 Coding Plan、包月套餐、中转服务与本地模型。支持压缩、故障切换与延迟统计；缓存统计取决于上游返回的 usage 字段，按量付费上游可在配置中自定义 `pricing` 单价（未配置时费用显示为 `—`）。 |
| **Claude Pro / Max 订阅（OAuth）**<br>⚠️ 受限支持 | 适用于 Claude Code 官方订阅。对官方上游开启 `forward_client_auth: true`（未设置 `ANTHROPIC_API_KEY` 时 `slim init` 默认开启）可透传客户端鉴权头，实现压缩省配额与统计；看板金额按官方 API 单价等价估算。如同时配置第三方备用上游，须为备用上游单独配置 `api_key`，避免透传官方 OAuth 令牌。 |
| **封闭后端订阅**<br>❌ 不支持 | 如 Cursor Pro 默认模式、GitHub Copilot、Windsurf、Codex CLI ChatGPT 订阅默认后端等。默认走私有协议或封闭后端，不经过 `ANTHROPIC_BASE_URL` / `OPENAI_BASE_URL` / `GOOGLE_GEMINI_BASE_URL`，仅在客户端开启 BYOK（自定义 Base URL 与 API Key）后可接入。 |

### 接管端点与请求限制

Slim 显式接管以下标准端点，接受最大 **64 MiB** 的 JSON 请求体，未命中路径返回 `404`（不提供通配透传）：

| 端点 | 协议 | 说明 |
| :--- | :--- | :--- |
| `POST /v1/messages` | Anthropic | 消息推理（支持 SSE 流式与非流式，压缩 `tool_result`） |
| `POST /v1/messages/count_tokens` | Anthropic | Token 预估（应用相同压缩规则，不计入推理统计） |
| `POST /v1/chat/completions` | OpenAI | 对话补全（支持 SSE 流式与非流式，压缩 `role: "tool"`） |
| `POST /v1/responses` | OpenAI | Responses API（压缩 `function_call_output`、`custom_tool_call_output`、`local_shell_call_output`、`shell_call_output`） |
| `POST /v1beta/models/{model}:generateContent` / `:streamGenerateContent` | Gemini | Gemini 原生推理（兼容 `/v1/models/{model}:...`，支持 SSE 与 JSON 数组流式，压缩 `functionResponse`，自动关联 `functionCall` 上下文） |
| `POST /v1beta/models/{model}:countTokens` | Gemini | Gemini Token 预估（兼容 `/v1/models/{model}:countTokens`，应用相同压缩规则，不计入推理统计） |
| `GET /v1/models` · `GET /v1beta/models` | Anthropic / OpenAI / Gemini | 模型列表查询（不计入推理统计） |

---

## 快速开始

### 安装

**预编译二进制一键安装（推荐）：**

```sh
# macOS / Linux
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/LittleSunX/slim/releases/latest/download/slim-installer.sh | sh
```

```powershell
# Windows (PowerShell，装完后重开终端生效)
powershell -ExecutionPolicy Bypass -c "irm https://github.com/LittleSunX/slim/releases/latest/download/slim-installer.ps1 | iex"
```

也可以直接从 [GitHub Releases](https://github.com/LittleSunX/slim/releases) 下载对应平台压缩包，或从源码构建安装（需 **Rust stable** 与目标平台对应的 **C 编译工具链**）：

```sh
cargo install --path . --locked
```

### 方式一：一键向导 + 终端无感接管（推荐，不改客户端配置）

首次安装后只需运行一次 `slim init`，一路回车即可完成初始化：

```sh
slim init
```

- **自动识别现有上游**：`slim init` 会只读检测通用环境变量（`ANTHROPIC_BASE_URL` / `ANTHROPIC_API_BASE` / `OPENAI_BASE_URL` / `OPENAI_API_BASE` / `GOOGLE_GEMINI_BASE_URL` / `GEMINI_API_BASE`）及常见 Agent 配置（Claude Code `~/.claude/settings.json`、Codex CLI `~/.codex/config.toml`、Aider `~/.aider.conf.yml`、OpenCode `~/.config/opencode/opencode.json[c]`），**绝不修改任何原文件**；识别到 DeepSeek、Gemini 等已知上游时还会自动附带参考单价，无需手改 YAML。
- **终端一键接管**：向导最后可选择开启 Shell 集成（也可随时手动执行 `slim shell install`，支持 `--agents claude,codex,opencode,gemini`，卸载执行 `slim shell uninstall`）。开启后重开终端，**平时照常直接输入 `claude` 或 `codex`** 即可自动走 Slim，完全不改动客户端配置文件；临时想绕过代理时设置 `SLIM_DISABLE=1` 即可。
- **手动单次包裹**：若不开启 Shell 集成，也可以直接运行：
  ```sh
  slim wrap -- claude
  slim wrap -- codex
  slim wrap -- opencode
  slim wrap -- gemini
  ```
- **退出自动战报**：通过 `wrap`（或 Shell 集成）退出 Agent 时，终端末尾会自动打印一行本次会话的请求数、压缩节省 Token、缓存命中率与预估花费，无需另开监控窗口。
- `slim wrap` 会为所有 Agent 自动注入 `ANTHROPIC_BASE_URL`、`ANTHROPIC_API_BASE`、`OPENAI_BASE_URL`、`OPENAI_API_BASE`、`GOOGLE_GEMINI_BASE_URL`、`GEMINI_API_BASE`、`GOOGLE_GENERATIVE_AI_BASE_URL` 与本地回环 `NO_PROXY`，Windows 下自动解析 npm 安装的 `.cmd` / `.bat` 命令封装；针对配置文件优先级高于环境变量的客户端，自动通过官方机制做当次会话临时覆盖（Claude Code 注入临时 `--settings` 并在退出后删除，Codex CLI 针对自定义 `model_provider` 注入 `-c model_providers.<name>.base_url=...`，OpenCode 通过 `OPENCODE_CONFIG_CONTENT` 覆盖自定义 provider `baseURL`），全程零侵入。前台 `Ctrl+C` 由 Agent 自身接收处理。

### 方式二：独立常驻运行

前台运行（默认监听 `127.0.0.1:8787`）：

```sh
slim start
```

后台守护运行与启停管理（日志写入数据目录的 `slim.log`）：

```sh
slim start --background   # 后台启动
slim status               # 查看后台状态与今日简要统计
slim stop                 # 一键停止后台代理
```

在运行 Coding Agent 的终端中设置代理地址：

```sh
# POSIX shell (bash / zsh)
export ANTHROPIC_BASE_URL=http://127.0.0.1:8787
export OPENAI_BASE_URL=http://127.0.0.1:8787/v1
```

```powershell
# PowerShell
$env:ANTHROPIC_BASE_URL = 'http://127.0.0.1:8787'
$env:OPENAI_BASE_URL = 'http://127.0.0.1:8787/v1'
```

### 查看统计与实时看板

```sh
# 一行命令快速查看今日 / 近 7 天统计（不占满屏，支持 --json）
slim stats
slim stats --days 7

# 打开全屏实时终端看板
slim top

# 仅查看指定会话的累计记录（可填 wrap 日志输出的会话 ID 或自定义 x-session-id）
slim top --session <SESSION_ID>
```

---

## 命令行参考

### 全局选项

| 选项 | 说明 |
| :--- | :--- |
| `--config <PATH>` | 指定 YAML 配置文件路径（默认 `~/.slim/config.yaml`） |
| `--data-dir <PATH>` | 指定本地数据目录，隔离快照、缓存、日志与数据库（默认 `~/.slim`） |
| `--lang <en\|zh-CN>` | 指定 CLI 与看板显示语言（默认跟随系统语言，也可通过环境变量 `SLIM_LANG` 设置） |

### 子命令

| 命令 | 说明 |
| :--- | :--- |
| `slim init [--protocol anthropic\|openai\|gemini\|both\|all] [--preset <PLATFORM>] [--force]` | 生成初始配置（支持自动只读识别本机上游，或通过 `--preset` 一键生成 `anthropic` / `openai` / `gemini` / `deepseek` / `openrouter` / `glm` / `kimi` / `qwen` / `minimax` 预设，交互模式可选开启 Shell 集成） |
| `slim start [-b\|--background]` | 前台或后台启动本地代理服务 |
| `slim status` | 查看后台代理运行状态与今日简要统计 |
| `slim stop` | 一键停止正在后台运行的代理 |
| `slim stats [--days N\|--session ID] [--json]` | 快速打印今日、近 N 天或指定会话的费用、压缩、缓存与按模型费用统计 |
| `slim wrap -- <COMMAND> [ARGS...]` | 启动临时代理并自动注入 API 地址运行指定 Agent，退出打印会话小结 |
| `slim top [--session <ID>]` | 打开实时终端监控看板（支持 `T` 键切换 1d/7d/30d 时间窗口、实时预算进度条、请求明细查看、按模型费用聚合与交互式会话筛选） |
| `slim doctor [--probe] [--json]` | 一键自检配置文件、后台服务状态、Shell 集成、本地存储占用与只读 Agent 发现结果（加 `--probe` 可并发探测各上游实时连通性与延迟） |
| `slim blobs <list\|show\|clean>` | 列出、按哈希/前缀查看或按天数/全部清理 `blobs/` 中的超长原始输出快照 |
| `slim compress [FILE] [--dry-run] [--tool NAME] [--command CMD] [--protocol anthropic\|openai\|gemini] [--json]` | 本地调试工具输出或完整请求的压缩效果与逐规则命中明细（不写缓存与快照） |
| `slim shell <install\|uninstall\|print>` | 安装、卸载或预览 PowerShell / Bash / Zsh 快捷包装函数 |

---

## 上下文压缩

Slim 只处理工具返回中的文本内容，不改动系统提示词、用户输入、模型回复及图片等非文本块。

- **上下文感知与防误压**：自动关联请求中的 `tool_use` / `tool_calls` / `function_call` / `shell_call` / Gemini `functionCall` 上下文（工具名与执行命令）传入压缩引擎；对 `Read` / `read_file` / `view_file` 等文件读取工具自动跳过日志/搜索/JSON 字段折叠规则，避免误改源码或配置文件内容。
- **分层触发阈值**：结构化规则默认在文本超过 `structured_min_chars`（默认 `800` 个 Unicode 字符）时触发；兜底截断 `head_tail_truncate` 仍保持较高阈值 `min_chars`（默认 `2,000` 个 Unicode 字符）。
- **确定性与缓存**：压缩结果由「规则列表签名 + 阈值配置 + 原文 SHA-256 + 工具调用 ID 与上下文」共同决定，内存 LRU（128 项）配合磁盘 `compression-cache/` 复用，确保多轮对话回放历史工具输出时文本字节完全一致，避免破坏上游 Prompt Cache。
- **按需可回溯**：当所有结构化规则执行后文本仍超长并触发 `head_tail_truncate` 时，完整原文会落盘至 `blobs/`，并在省略标记中附上绝对文件路径，方便 Agent 在需要细节时直接读取原文件。若快照目录达到容量上限导致无法落盘，Slim 会自动跳过截断以防止丢失信息。

### 内置压缩规则

默认按以下顺序依次执行，可在 `compression.rules` 中自由裁剪或调整：

| 规则名称 | 作用说明 |
| :--- | :--- |
| `strip_ansi` | 去除终端 ANSI 转义序列、回车覆写进度条噪音与多余连续空行 |
| `collapse_test_pass` | 折叠 `cargo test` / `pytest` / `go test` / `jest` 等测试输出中的通过用例，保留失败详情与摘要 |
| `collapse_build_logs` | 折叠 `cargo build`/`check`、`npm`/`pnpm`/`yarn`/`bun`、`pip`/`uv` 与 `docker build` 中的常规编译下载进度日志，保留报错、警告与构建摘要 |
| `compact_lint_diagnostics` | 对 `tsc`、`eslint`、`ruff`、`flake8`、`mypy`、`pyright` 与 `cargo clippy` 的大段重复诊断按规则码聚类（每类保留前 3 条完整示例与独立报错，其余折叠为统计摘要并保留总计行） |
| `filter_lockfile_diff` | 在 `git diff` 中省略 `package-lock.json`、`pnpm-lock.yaml`、`yarn.lock`、`Cargo.lock`、`poetry.lock`、`uv.lock`、`go.sum` 等常见 lockfile 变更内容 |
| `compact_search_results` | 面向 `Grep` / `Glob` / `rg` / `find` 提取公共目录前缀（兼容 Unix 与 Windows 盘符路径），折叠超大文件列表与单文件高频刷屏匹配 |
| `collapse_repeated_lines` | 将连续重复出现的日志行折叠为单行加重复次数标记 |
| `filter_directory_tree` | 在 Unix / Windows 目录树输出中省略 `node_modules`、`target`、`.git` 下的子树条目，保留顶层目录节点 |
| `compact_mcp_json` | 面向 MCP 与结构化 JSON 压缩空白缩进、剔除冗余空值/`null`/空集合样板字段、解包压缩嵌套在 MCP `content[].text` 内的 JSON、裁剪多条目数组中的超长非代码字段，并保留错误与状态字段 |
| `truncate_json_array` | 对长度 ≥ 10 且元素结构一致的同质 JSON 数组保留首 3 项与尾 3 项（自动跳过含 `error`/`errors` 字段的对象数组） |
| `head_tail_truncate` | 兜底首尾截断（保留头尾各 40% 字符），并在标记中附上 `blobs/` 原文快照路径 |

可通过 `compression.enabled: false` 关闭全局压缩，通过 `compression.skip_tools`（支持 `*` 通配符，如 `["Read", "mcp__db__*"]`）让指定工具彻底绕过所有压缩规则（含兜底截断），或通过 `compression.save_overflow_blobs: false` 关闭原文落盘；已保存的原文快照可通过 `slim blobs list` / `slim blobs show <ID前缀>` / `slim blobs clean --days 7` 随时检索与清理。

### 本地调试压缩效果

使用 `slim compress` 可在本地直接测试任意日志、MCP JSON 或完整请求体（支持 `--dry-run` 查看逐规则命中明细，不写磁盘缓存或快照）：

```sh
# 预览构建日志压缩收益与命中规则
slim compress build.log --tool Bash --command "cargo build" --dry-run

# 通过管道测试 MCP 返回 JSON，并以 JSON 格式输出调试报告
cat mcp-search.json | slim compress --tool mcp__github__search_issues --dry-run --json

# 直接调试完整的 Anthropic / OpenAI 请求 JSON（自动关联 tool_use / tool_calls 上下文）
slim compress request.json --protocol anthropic --dry-run
```

---

## 多上游路由与配置

完整示例见 [config.example.yaml](config.example.yaml)。配置文件保存后会自动**热重载**生效（修改 `server.listen` 需重启进程）。

### 配置结构速览

```yaml
server:
  listen: "127.0.0.1:8787"
  first_byte_timeout: "15s"

compression:
  enabled: true
  structured_min_chars: 800
  min_chars: 2000
  save_overflow_blobs: true
  rules:
    - strip_ansi
    - collapse_test_pass
    - collapse_build_logs
    - compact_lint_diagnostics
    - filter_lockfile_diff
    - compact_search_results
    - collapse_repeated_lines
    - filter_directory_tree
    - compact_mcp_json
    - truncate_json_array
    - head_tail_truncate
  # skip_tools: ["Read", "mcp__db__*"]

storage:
  blob_max_bytes: 1073741824       # 1 GiB
  blob_retention_days: 30
  cache_max_bytes: 134217728       # 128 MiB
  cache_retention_days: 7
  telemetry_retention_days: 30
  telemetry_max_rows: 100000

providers:
  - name: anthropic-main
    protocol: anthropic
    base_url: "https://api.anthropic.com"
    api_key: "${ANTHROPIC_API_KEY}"
    weight: 10
    tier: 1

  - name: openrouter-backup
    protocol: anthropic
    base_url: "https://openrouter.ai/api"
    api_key: "${OPENROUTER_API_KEY}"
    weight: 5
    tier: 2
    model_map:
      "claude-sonnet-4-6": "anthropic/claude-sonnet-4.6"

routes:
  - match_model: "claude-*"
    strategy: swrr_with_fallback
    providers: [anthropic-main, openrouter-backup]
```

### 路由、跨协议转发、预算护栏与容错机制

- **路由匹配与调度**：按 `routes` 声明顺序匹配 `match_model`（支持 `*` 通配符），先选出同协议匹配的上游，再按 `tier` 从小到大分层、同层内按 `weight` 做平滑加权轮询（SWRR）。省略 `routes` 时，所有兼容上游自动参与调度。
- **Anthropic → OpenAI 跨协议透明转换**：针对 `POST /v1/messages`，可将 `protocol: openai` 上游直接写入 `claude-*` 路由作为主渠道或 Tier 2 `429` 兜底（也可在未配 Anthropic 上游时自动桥接）。Slim 会在压缩工具输出后将请求（含 `system`、`tools`、`tool_use`、`tool_result`、图片块、历史 `thinking` 块与面向推理模型的 `thinking` → `reasoning_effort`）转换为 OpenAI Chat Completions，并将流式 SSE / 非流式响应、工具调用与 `reasoning_content` / `reasoning` / `reasoning_details` 推理过程实时转回标准 Anthropic 事件流；纯 OpenAI 上游时 `/v1/messages/count_tokens` 会自动在本地估算返回。
- **预算护栏与自动降级**：支持在配置中设置 `budget.daily_usd`（本地自然日累计上限）与 `budget.session_usd`（单会话累计上限），支持三种策略：
  - `warn`（默认）：超限后记录警告日志并在响应头附加 `x-slim-budget-action: warn` 与 `x-slim-budget-status`；
  - `fallback_tier`：超限后自动跳过低 Tier 主渠道，仅路由至 `tier >= budget.fallback_min_tier`（默认 `2`）的性价比备用渠道；
  - `block`：超限后直接返回 `429`，立即阻断后续请求消耗。
- **模型名映射、自定义请求头与路径拼接**：`model_map` 可在转发前重写上游模型名；`extra_headers` 支持为每个上游注入自定义请求头（如 OpenRouter `HTTP-Referer` / `X-Title`、租户标识或自定义网关鉴权头，支持 `${ENV_VAR}` 展开与 Debug 日志脱敏）；`base_url` 已包含版本路径段（如 `/v1beta/openai`、`/api/paas/v4`）时直接追加接口路径，也可通过 `append_v1: true/false` 显式控制是否补 `/v1`。
- **凭据隔离**：每个上游支持通过 `api_key: '${ENV_VAR}'` 绑定独立密钥（Anthropic 使用 `x-api-key`，OpenAI 使用 `Authorization: Bearer`，Gemini 使用 `x-goog-api-key` 并自动剥离客户端 `?key=` 查询参数）；设置 `forward_client_auth: true` 时透传客户端鉴权头。
- **首包前故障切换与熔断**：
  - `first_byte_timeout` 覆盖单次上游尝试的连接、响应头以及首个有效 SSE 事件。
  - `429` 按 `Retry-After` 冷却（上限 15 分钟），缺失有效头时依次退避 `15s` → `30s` → `60s`。
  - 连续 3 次 `5xx`、连接失败或首包超时触发 **30 秒熔断**，到期后放行单个请求做半开探测。
  - Anthropic SSE 首事件返回过载或可重试错误时同样触发切换；一旦首个有效事件转发给客户端，该流锁定当前上游不再重发。
- **大请求背压保护**：最多同时处理 4 个大请求（正文 ≥ 64 KiB）；分块传输（`Transfer-Encoding: chunked`）请求在读完正文后若小于 64 KiB 会立即释放大请求名额。名额耗尽时返回 `503` 与 `Retry-After: 1`，已知长度的小请求不受影响。

### DeepSeek 接入示例

仓库内置了开箱即用的 [config.deepseek.yaml](config.deepseek.yaml)（含按模型配置的每百万 Token 美元单价，可按低峰或合同价自行调整）：

```sh
export DEEPSEEK_API_KEY=sk-...
slim --config config.deepseek.yaml start
```

将客户端的 `OPENAI_BASE_URL` 指向 `http://127.0.0.1:8787/v1`，模型选择 `deepseek-flash` 或 `deepseek-v4-pro` 即可接入。

---

## 终端看板与统计

运行 `slim top` 可实时查看与交互排查三个区域（每秒刷新，支持代理退出后离线复盘）：

1. **汇总栏**：今日 / 近 7 天 / 近 30 天（或选中会话累计）花费、上游请求次数、缺价用量计数、压缩字节缩减比与预估节省 Token/金额、缓存读取命中率；当配置了 `budget.daily_usd` 或 `budget.session_usd` 时自动展示实时预算进度条（<80% 绿、80%–99% 黄、≥100% 红）。
2. **渠道状态表 / 按模型费用聚合表（`M` / `Tab` 切换）**：
   - **上游渠道视图**：各上游实时健康状态（正常 / 冷却 / 熔断 / 探测；离线渠道显示 `—`）、尝试次数、错误率与 P95 响应延迟；
   - **按模型费用视图**：按模型聚合当前范围内的请求数、输入/输出 Token、缓存读取 Token、累计花费与预计节省金额。
3. **最近请求列表与明细弹窗**：方向键选中任意请求，按 `Enter` 查看该请求的详细 Token、缓存读写与命中率、耗时、费用、压缩前后字节数及 `blobs/` 原文快照路径（支持在弹窗内继续用 `↑` / `↓` 切换相邻请求）。

### 看板快捷键与计费规则

- **快捷键**：
  - `↑` / `↓`（或 `k` / `j`）：在最近请求列表中上下选择（在明细弹窗内直接切换相邻请求）
  - `Enter` / `D`：打开或关闭选中请求的完整明细弹窗（含 `blobs/` 快照路径）
  - `M` / `Tab`：在「上游渠道状态」与「按模型聚合费用」视图间切换
  - `T`：在「今日（1d）」→「最近 7 天（7d）」→「最近 30 天（30d）」统计窗口间循环切换（未筛选单会话时生效）
  - `S` / `/`：打开交互式会话筛选器（支持直接输入关键词筛选会话，`Enter` 应用，`Esc` 取消，`C` 清除筛选）
  - `L`：实时切换简体中文 / 英文
  - `Q` / `Ctrl+C`：退出看板
- **会话追踪**：`slim wrap` 会自动绑定会话 ID；直连 `slim start` 的客户端可通过 `x-session-id` 请求头归类会话。
- **费用估算**：优先使用上游配置中的 `providers[].pricing`（`input`、`cached_input`、`output`，单位：美元 / 百万文本 Token）；未显式配置时自动按内置公开费率表匹配 Anthropic、OpenAI、Google Gemini（含 >200k 长上下文阶梯价与思考 Token 计费）、DeepSeek、OpenRouter（自动解析 `vendor/model`）、智谱 GLM、Moonshot Kimi、通义千问 Qwen 与 MiniMax 常见模型。缺少 usage 或未知中转且未配定价时显示 `—`。OpenAI Chat Completions 流式场景需客户端开启 `stream_options.include_usage`（跨协议桥接模式会自动补全）。

---

## 本地数据与隐私

所有运行数据默认存放在 `~/.slim/`（可通过 `--data-dir` 覆盖），Unix 系统下目录权限为 `0700`、配置文件为 `0600`：

```text
~/.slim/
├── config.yaml         # 主配置文件（支持保存热重载）
├── telemetry.sqlite3   # SQLite (WAL) 用量与延迟统计（默认保留 30 天 / 10 万行）
├── compression-cache/  # 压缩结果内容寻址缓存（默认上限 128 MiB / 保留 7 天）
├── blobs/              # 超长截断时的原文快照（默认上限 1 GiB / 保留 30 天）
├── slim.pid            # 后台进程 PID 与监听地址记录
└── slim.log            # 后台模式运行日志
```

- **纯本地代理**：除转发给你显式配置的上游外，Slim 不向任何外部服务发送遥测数据。
- **不存对话正文**：`telemetry.sqlite3` 仅记录时间戳、渠道、模型、状态码、延迟、字节数与 Token/费用统计，不保存 Prompt 或模型回复文本。

---

## 基准与验证

### 实测指标

| 指标 | 结果 | 说明 |
| :--- | :--- | :--- |
| 工具输出字节缩减 | **92.19%** | 22 份项目开发命令日志：471,078 字节 → 36,788 字节 |
| 代理附加延迟（P95） | **1.12 ms** | 本地热缓存下代理与直连交替测试（100 对请求） |
| 内存占用（空闲工作集） | **~9.3 MiB** | Windows 平台测量 |

### 运行测试与本地基准

```sh
# 单元测试与端到端集成测试（协议转发、429 冷却、5xx 熔断、慢首包、压缩、usage 统计、热重载）
cargo test --locked

# 采集当前工作区开发命令日志并运行压缩基准
python benches/collect_logs.py
cargo bench --locked --bench compression
```

### 会话对照评测

`benches/compare_sessions.py` 可针对任意 OpenAI Chat Completions 兼容上游自动交替运行开启与关闭压缩的双轮会话，输出 JSON 格式的真实输入/输出/缓存 Token、费用差及任务答案校验结果（任一答案不匹配时退出码为 `1`）：

```sh
python benches/compare_sessions.py \
  --base-url https://api.deepseek.com \
  --key-env DEEPSEEK_API_KEY \
  --model deepseek-flash \
  --rates 0.30 0.006 1.20
```

- `--binary <PATH>`：指定本地构建的 `slim` 可执行文件。
- `--fixture <session.json>`：传入自定义会话 JSON 数组（每项包含完整的 `request` 与预期回复 `expected`）进行回放对照。
- `--pairs <N>`：控制实验对照对数（默认 `2`，共 8 次推理；设为 `1` 可只跑一对）。

---

## 构建与发布

项目使用 [dist-workspace.toml](dist-workspace.toml) 与 GitHub Actions（`.github/workflows/check.yml`、`.github/workflows/release.yml`）管理持续集成与多平台发布，支持以下目标架构及安装渠道：

- **目标平台**：`x86_64-pc-windows-msvc`、`x86_64-unknown-linux-musl`、`aarch64-unknown-linux-musl`、`x86_64-apple-darwin`、`aarch64-apple-darwin`
- **分发方式**：压缩包、Shell 安装脚本、PowerShell 安装脚本与 Homebrew Tap（`LittleSunX/homebrew-tap`）

推送版本标签（如 `v0.1.0`）即可自动触发 Release 构建与发布流程。
