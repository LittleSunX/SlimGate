# SlimGate

SlimGate 是面向 Coding Agent 的本地 Rust HTTP 代理。它压缩历史工具输出，在 SSE 首事件前切换故障上游，并在终端显示会话用量和压缩收益。

![SlimGate 看板实录，使用本地模拟数据展示压缩前后及 429 切换](media/slimgate-demo.gif)

## 适用范围

SlimGate 适用于底层走标准 Anthropic / OpenAI HTTP 协议，且允许自定义 `ANTHROPIC_BASE_URL` 或 `OPENAI_BASE_URL` 的 Coding Agent。是否可用取决于协议与入口地址，而不限于按量付费 API Key。

| 接入方式 | 支持情况 | 说明 |
| :--- | :--- | :--- |
| **官方 API Key**（Anthropic / OpenAI） | 完整支持 | 支持上下文压缩、多上游故障切换、缓存读取统计与官方公开单价估算，适用于 Claude Code、Codex CLI（API Key 模式）、Cline、Cursor BYOK 等。 |
| **兼容协议的包月套餐 / Coding Plan / 中转 / 本地模型** | 支持 | 可使用压缩、故障切换和延迟统计。缓存统计取决于上游返回的用量。按量付费的兼容上游可配置模型单价，未配置时费用显示为 `—`。 |
| **Claude Code + Claude Pro / Max 订阅（OAuth）** | 受限支持 | 对官方上游开启 `forward_client_auth: true`（未配置 `ANTHROPIC_API_KEY` 时 `init` 默认开启）可透传客户端鉴权头，实现压缩省配额与统计；看板金额仅按官方 API 单价等价估算。若配置第三方备用上游，须为备用上游单独配置 `api_key`，避免转发官方 OAuth 令牌。 |
| **封闭后端订阅**（Cursor Pro 默认模式、GitHub Copilot、Windsurf、Codex CLI 的 ChatGPT 订阅默认后端等） | 不支持 | 这类客户端默认使用私有协议或私有后端，不经过 `ANTHROPIC_BASE_URL` / `OPENAI_BASE_URL`。仅在客户端开启 BYOK（自定义 Base URL 与 API Key）后可接入。 |

当前代理仅接管 `POST /v1/messages`、`POST /v1/messages/count_tokens`、`POST /v1/chat/completions`、`POST /v1/responses` 和 `GET /v1/models` 五个路径，接受最大 64 MiB 的 JSON 请求体（Token 预估与模型列表请求独立于推理统计），不含其他路径的通用透传兜底；客户端请求其他路径会返回 `404`。

## 启动

从源码安装需要 Rust stable 和与目标匹配的 C 编译工具链。`init` 会根据当前环境中的 `ANTHROPIC_API_KEY` 和 `OPENAI_API_KEY` 选择默认上游，并在 `~/.slimgate/config.yaml` 写入配置。已有配置会保留。

```sh
cargo install --path . --locked
slimgate init
slimgate wrap -- claude
```

`init --protocol anthropic`、`init --protocol openai` 和 `init --protocol both` 可以直接选择上游。`wrap` 为子进程设置 API 地址，并在子进程退出后关闭临时代理。Agent 自行处理 `Ctrl+C`，可以用它中断本轮生成。`--config <path>` 可指定配置文件，`--data-dir <path>` 可将配置、快照和数据库放在独立目录中。

也可以用 `slimgate start` 独立启动代理，默认监听 `127.0.0.1:8787`。`slimgate start --background` 会输出监听地址和 PID，并把日志写入数据目录的 `slimgate.log`。停止后台代理时，用启动输出的 PID 执行 `kill <PID>`（POSIX）或 `Stop-Process -Id <PID>`（PowerShell）。

在启动 Agent 的终端中设置对应的地址。POSIX shell 使用以下命令。

```sh
export ANTHROPIC_BASE_URL=http://127.0.0.1:8787
export OPENAI_BASE_URL=http://127.0.0.1:8787/v1
```

PowerShell 使用以下命令。

```powershell
$env:ANTHROPIC_BASE_URL = 'http://127.0.0.1:8787'
$env:OPENAI_BASE_URL = 'http://127.0.0.1:8787/v1'
```

## 多上游配置

**使用 DeepSeek** 时，在环境中设置 `DEEPSEEK_API_KEY`，从项目目录运行以下命令。将客户端的 OpenAI Base URL 指向 `http://127.0.0.1:8787/v1`，模型选 `deepseek-flash` 或 `deepseek-v4-pro`。

```sh
slimgate --config config.deepseek.yaml start
```

示例中的 `providers[].pricing` 按模型填写每百万文本 Token 的美元单价。`input` 为缓存未命中输入，`cached_input` 为缓存命中输入，`output` 为输出。示例固定使用 2026-12-02 的高峰费率，低峰或合同定价可自行调整。[DeepSeek 示例](config.deepseek.yaml) · [官方价格表](https://api-docs.deepseek.com/quick_start/pricing/)

参考 [config.example.yaml](config.example.yaml) 配置上游、权重和模型映射。代理先按请求协议选择匹配的模型路由，再在同一优先级内按权重调度。`tier` 越小优先级越高。省略 `routes` 时，所有同协议上游参与调度。混合协议的路由会显示警告，故障切换在请求所属协议内进行。配置保存后自动热重载，监听地址在重启后生效。

`base_url` 含 `/v1beta/openai`、`/api/paas/v4` 等版本段时，代理直接追加接口路径。设 `append_v1: false` 可在任何基地址上使用 `/responses` 等无版本后缀，设为 `true` 则显式追加 `/v1` 和接口路径。

每个上游可以通过 `api_key: '${ENV_VAR}'` 使用独立的凭据。设置 `forward_client_auth: true` 可以将客户端的 `Authorization` 和 `x-api-key` 转交给该上游。`init` 在对应 API Key 环境变量为空时，为所选的官方上游启用此选项。

代理对每个上游尝试使用一个 `first_byte_timeout`，覆盖连接、响应头及首个有效 SSE 事件。429 按 `Retry-After` 冷却，上限为 15 分钟，缺少有效响应头时依次退避 15、30、60 秒。Anthropic SSE 的首事件为可重试错误时也会切换。连续三次 5xx 或连接失败会触发 30 秒熔断，随后允许单个请求探测。首事件一经转发，后续响应持续从同一上游读取。

## 压缩和统计

代理最多同时接收和准备 4 个大请求（正文至少 64 KiB 或长度未知），名额保留到首个可转发响应。名额用完会返回 HTTP 503 和 `Retry-After: 1`。已知长度的小请求可同时通过。

默认处理超过 2,000 个字符的文本类工具输出。启用的规则和原文共同决定压缩结果，重复发送同一历史片段时会复用相同文本。压缩文本缓存在数据目录的 `compression-cache/`。超限截断会把完整原文保存到 `blobs/`，并在压缩文本中附上路径。可通过 `compression.enabled` 关闭压缩，或通过 `compression.save_overflow_blobs` 控制原文落盘。

默认保留快照 30 天，容量预算 1 GiB。快照预算用完时，仍需要保留原文的工具输出会跳过截断。压缩缓存默认最多 128 MiB、保留 7 天。统计默认保留 30 天与最多 10 万行。可在 `storage` 段调整。

运行 `slimgate top` 查看 SQLite 中的当日花费、压缩收益、上游 P95 延迟和最近请求。代理退出后，今日上游指标仍可复盘，离线渠道的实时状态显示为 `—`。`slimgate top --session <id>` 按会话查看记录。通过 `wrap` 启动时会在日志中显示会话 ID，直接接入的客户端也可提供 `x-session-id` 请求头。

命令行和看板支持简体中文与英文。默认根据系统或终端语言选择，可用 `slimgate --lang zh-CN top` 或 `slimgate --lang en top` 指定，也可设置环境变量 `SLIMGATE_LANG`。看板内按 `l` 即可切换语言。

看板的最近请求会标记客户端取消和上游失败。首个 SSE 事件之后的错误、缺少协议结束事件的上游断流均记为失败。取消计入请求数，计算渠道错误率和 P95 时排除。

费用按上游返回的 usage 和模型单价估算，优先使用渠道配置的价格，官方渠道可回退到内置价格。缺少用量、单价或匹配计费方式时显示 `—`。预计节省的 Token 取字节差除以 4，节省金额按请求的实际输入价格组合折算。OpenAI Chat Completions 的流式 usage 由客户端通过 `stream_options.include_usage` 请求。

## 验证

```sh
cargo test --locked
python benches/collect_logs.py
cargo bench --locked --bench compression
```

测试使用本地模拟上游，覆盖协议转发、限流冷却、5xx、慢首包、工具输出压缩和 usage 旁路统计。基准采集当前工作区的开发命令输出，报告工具文本字节缩减、输出一致性及压缩阶段的冷、热缓存延迟。

本次 Windows 测量中，22 份项目开发输出从 471,078 字节减至 36,788 字节，缩减 92.19%。对本地模拟上游交替执行 100 对热缓存请求时，带代理与直连的延迟差 P95 为 1.12 ms。空闲工作集约 9.3 MiB。真实供应商侧的 Prompt Cache 命中率需要联调验证。

**验证实际 Token 用量**可运行下面的对照评测。默认向指定的 Chat Completions 上游发起 8 次推理，交替运行开启和关闭压缩的双轮会话。每组使用独立的缓存前缀。JSON 报告列出上游返回的输入、输出及缓存 Token，按指定单价计算的费用差，以及从同一份工具日志中提取错误码和文件位置的正确率。任一答案不匹配时退出码为 1。

```sh
python benches/compare_sessions.py --base-url https://api.deepseek.com --key-env DEEPSEEK_API_KEY --model deepseek-flash --rates 0.30 0.006 1.20
```

`--binary` 可指定本地构建的 SlimGate。要回放自己的会话，使用 `--fixture session.json` 传入 JSON 数组，每项的 `request` 是一轮完整的 Chat Completions 请求，`expected` 是预期回复文本。每对实验会将这些请求发送到指定上游两遍，`--pairs 1` 可只跑一对。报告中的 `null` 表示上游未提供对应数据或没有可用单价。

## 发布

`dist-workspace.toml` 和 GitHub Actions 工作流定义了 Windows、Linux musl、macOS 安装包，以及 Shell、PowerShell 安装脚本和 Homebrew Formula。仓库地址已写入 `Cargo.toml`，推送版本标签可触发发布流程。
