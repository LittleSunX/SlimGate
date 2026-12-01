# SlimGate

SlimGate 是面向 Coding Agent 的本地 Rust HTTP 代理。它压缩历史工具输出，在 SSE 首事件前切换故障上游，并在终端显示会话用量和压缩收益。

![SlimGate 看板实录，使用本地模拟数据展示压缩前后及 429 切换](media/slimgate-demo.gif)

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

支持 `POST /v1/messages`、`POST /v1/messages/count_tokens`、`POST /v1/chat/completions`、`POST /v1/responses` 和 `GET /v1/models`，接受最大 64 MiB 的 JSON 请求体。Token 预估与模型列表请求独立于推理统计。

## 多上游配置

参考 [config.example.yaml](config.example.yaml) 配置上游、权重和模型映射。代理先按请求协议选择匹配的模型路由，再在同一优先级内按权重调度。`tier` 越小优先级越高。省略 `routes` 时，所有同协议上游参与调度。混合协议的路由会显示警告，故障切换在请求所属协议内进行。配置保存后自动热重载，监听地址在重启后生效。

`base_url` 含 `/v1beta/openai`、`/api/paas/v4` 等版本段时，代理直接追加接口路径。设 `append_v1: false` 可在任何基地址上使用 `/responses` 等无版本后缀，设为 `true` 则显式追加 `/v1` 和接口路径。

每个上游可以通过 `api_key: '${ENV_VAR}'` 使用独立的凭据。设置 `forward_client_auth: true` 可以将客户端的 `Authorization` 和 `x-api-key` 转交给该上游。`init` 在对应 API Key 环境变量为空时，为所选的官方上游启用此选项。

代理对每个上游尝试使用一个 `first_byte_timeout`，覆盖连接、响应头及首个有效 SSE 事件。429 按 `Retry-After` 冷却，上限为 15 分钟，缺少有效响应头时依次退避 15、30、60 秒。Anthropic SSE 的首事件为可重试错误时也会切换。连续三次 5xx 或连接失败会触发 30 秒熔断，随后允许单个请求探测。首事件一经转发，后续响应持续从同一上游读取。

## 压缩和统计

默认处理超过 2,000 个字符的文本类工具输出。启用的规则和原文共同决定压缩结果，重复发送同一历史片段时会复用相同文本。压缩文本缓存在数据目录的 `compression-cache/`。超限截断会把完整原文保存到 `blobs/`，并在压缩文本中附上路径。可通过 `compression.enabled` 关闭压缩，或通过 `compression.save_overflow_blobs` 控制原文落盘。

默认保留快照 30 天，容量预算 1 GiB。快照预算用完时，仍需要保留原文的工具输出会跳过截断。压缩缓存默认最多 128 MiB、保留 7 天。统计默认保留 30 天与最多 10 万行。可在 `storage` 段调整。

运行 `slimgate top` 查看 SQLite 中的当日花费、压缩收益、上游 P95 延迟和最近请求。`slimgate top --session <id>` 按会话查看记录。通过 `wrap` 启动时会在日志中显示会话 ID，直接接入的客户端也可提供 `x-session-id` 请求头。

命令行和看板支持简体中文与英文。默认根据系统或终端语言选择，可用 `slimgate --lang zh-CN top` 或 `slimgate --lang en top` 指定，也可设置环境变量 `SLIMGATE_LANG`。看板内按 `l` 即可切换语言。

费用按上游返回的 usage 与支持的官方公开价格估算。压缩节省金额按请求实际用量中的缓存读取、缓存写入和普通输入比例折算。第三方中转、未知计价模型和缺少 usage 的请求显示为未知费用。OpenAI Chat Completions 的流式 usage 由客户端通过 `stream_options.include_usage` 请求。

## 验证

```sh
cargo test --locked
python benches/collect_logs.py
cargo bench --locked --bench compression
```

测试使用本地模拟上游，覆盖协议转发、限流冷却、5xx、慢首包、工具输出压缩和 usage 旁路统计。基准采集当前工作区的开发命令输出，报告工具文本字节缩减、输出一致性及压缩阶段的冷、热缓存延迟。

本次 Windows 测量中，22 份项目开发输出从 471,078 字节减至 36,788 字节，缩减 92.19%。对本地模拟上游交替执行 100 对热缓存请求时，带代理与直连的延迟差 P95 为 1.12 ms。空闲工作集约 9.3 MiB。真实供应商侧的 Prompt Cache 命中率需要联调验证。

## 发布

`dist-workspace.toml` 和 GitHub Actions 工作流定义了 Windows、Linux musl、macOS 安装包，以及 Shell、PowerShell 安装脚本和 Homebrew Formula。关联真实 GitHub 仓库后，在 `Cargo.toml` 填写 `package.repository`，再通过版本标签触发发布。
