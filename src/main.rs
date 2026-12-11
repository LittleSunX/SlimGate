use std::{
    env,
    ffi::OsString,
    fs,
    io::{self, IsTerminal, Read, Write},
    path::{Path, PathBuf},
    process::ExitCode,
};

use anyhow::{Context, Result, bail};
use clap::{Arg, ArgAction, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use slim::{
    compress::{
        CompressionDebugReport, RULE_NAMES, RequestDebugReport, ToolCallContext, inspect_request,
        inspect_text,
    },
    config::{Compression, Config, Protocol},
    locale::Language,
    telemetry::{
        pricing::{PlatformPreset, preset_by_id, preset_for_url},
        stats::{StatsScope, format_stats_report, read_stats},
    },
    tui,
};
use tracing_subscriber::EnvFilter;

mod agents;
mod diagnostics;
mod service;
mod shell;

use agents::{
    DiscoveredUpstreams, OFFICIAL_ANTHROPIC_URL, OFFICIAL_GEMINI_URL, OFFICIAL_OPENAI_URL,
};

#[derive(Parser)]
#[command(version, about = "A local reverse proxy for coding agent APIs")]
struct Cli {
    /// YAML configuration path (default: ~/.slim/config.yaml)
    #[arg(global = true, long, value_name = "PATH")]
    config: Option<PathBuf>,

    /// Local data directory (default: ~/.slim)
    #[arg(global = true, long, value_name = "PATH")]
    data_dir: Option<PathBuf>,

    /// Display language (en or zh-CN, defaults to the system language)
    #[arg(global = true, long, value_name = "LANG")]
    lang: Option<Language>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create a starter configuration and optionally enable shell integration
    Init {
        /// Select upstream protocols without an interactive prompt
        #[arg(long, value_enum)]
        protocol: Option<InitProtocol>,

        /// Generate configuration from a built-in cloud platform preset
        #[arg(long, value_enum)]
        preset: Option<InitPreset>,

        /// Overwrite an existing configuration file
        #[arg(long)]
        force: bool,
    },
    /// Start the local proxy
    Start {
        /// Run the proxy in a detached process and write to slim.log
        #[arg(short, long, conflicts_with = "notify_ready")]
        background: bool,
        #[arg(long, hide = true)]
        notify_ready: bool,
    },
    /// Show background proxy status and today's quick summary
    Status,
    /// Stop the running background proxy
    Stop,
    /// Print cost, compression, and cache statistics without opening full-screen TUI
    Stats {
        /// Number of recent local calendar days to include (default: 1 = today)
        #[arg(long, value_name = "DAYS", conflicts_with = "session")]
        days: Option<u32>,

        /// Show all-time statistics for this session ID
        #[arg(long, value_name = "ID")]
        session: Option<String>,

        /// Print machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// View live cost, compression, and upstream statistics
    Top {
        /// Show only requests associated with this session ID
        #[arg(long)]
        session: Option<String>,
    },
    /// Start a local proxy and run an Agent with its API base URLs
    Wrap {
        /// Command and arguments (use -- before the command)
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<OsString>,
    },
    /// Manage shell integration so running claude/codex automatically uses Slim
    Shell {
        #[command(subcommand)]
        action: ShellAction,
    },
    /// Test compression rules locally on a log file, stdin, or full request JSON
    Compress {
        /// Input file path (omit or pass '-' to read from stdin)
        #[arg(value_name = "FILE")]
        file: Option<PathBuf>,

        /// Show compression stats and triggered rules without printing the compressed body
        #[arg(long)]
        dry_run: bool,

        /// Print machine-readable JSON report
        #[arg(long)]
        json: bool,

        /// Simulate tool name context (e.g. Bash, Grep, Glob, Read, mcp__github__list_issues)
        #[arg(long, value_name = "NAME")]
        tool: Option<String>,

        /// Simulate shell command context (e.g. "cargo build", "pnpm install")
        #[arg(long, value_name = "CMD")]
        command: Option<String>,

        /// Parse input as a full Anthropic, OpenAI, or Gemini JSON request payload
        #[arg(long, value_enum)]
        protocol: Option<CompressProtocol>,

        /// Override compression rules (comma-separated rule names)
        #[arg(long, value_name = "RULES", value_delimiter = ',')]
        rules: Vec<String>,

        /// Override fallback truncation threshold in Unicode characters (default: 2000)
        #[arg(long, value_name = "CHARS")]
        min_chars: Option<usize>,

        /// Override structured rule threshold in Unicode characters (default: 800)
        #[arg(long, value_name = "CHARS")]
        structured_min_chars: Option<usize>,
    },
    /// Diagnose configuration, daemon status, storage usage, and optional upstream reachability
    Doctor {
        /// Probe each configured upstream's models endpoint for live reachability and latency
        #[arg(long)]
        probe: bool,

        /// Print machine-readable JSON diagnostic report
        #[arg(long)]
        json: bool,
    },
    /// Inspect and clean saved overflow output blobs
    Blobs {
        #[command(subcommand)]
        action: BlobAction,
    },
}

#[derive(Subcommand)]
enum BlobAction {
    /// List saved overflow output blobs
    List {
        /// Maximum number of recent blobs to display
        #[arg(long, default_value_t = 20, value_name = "N")]
        limit: usize,

        /// Print machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// Print the raw content of a saved blob by full hash or unique prefix
    Show {
        /// Blob SHA-256 hash or prefix (at least 6 hex characters)
        #[arg(value_name = "ID")]
        id: String,
    },
    /// Remove saved blobs older than N days or remove all blobs
    Clean {
        /// Delete blobs older than this many days
        #[arg(long, value_name = "DAYS", conflicts_with = "all")]
        days: Option<u64>,

        /// Delete all saved blobs
        #[arg(long)]
        all: bool,
    },
}

#[derive(Subcommand)]
enum ShellAction {
    /// Add Slim shell wrappers to your shell profile (never modifies Agent settings)
    Install {
        /// Target shell (defaults to the current platform shell)
        #[arg(long, value_enum)]
        shell: Option<shell::ShellKind>,

        /// Comma-separated Agent commands to wrap (default: claude,codex)
        #[arg(long, value_name = "NAMES")]
        agents: Vec<String>,

        /// Custom shell profile path to update
        #[arg(long, value_name = "PATH")]
        profile: Option<PathBuf>,
    },
    /// Remove Slim shell wrappers from your shell profile
    Uninstall {
        /// Target shell (defaults to the current platform shell)
        #[arg(long, value_enum)]
        shell: Option<shell::ShellKind>,

        /// Custom shell profile path to update
        #[arg(long, value_name = "PATH")]
        profile: Option<PathBuf>,
    },
    /// Print the shell integration snippet without modifying any file
    Print {
        /// Target shell (defaults to the current platform shell)
        #[arg(long, value_enum)]
        shell: Option<shell::ShellKind>,

        /// Comma-separated Agent commands to wrap (default: claude,codex)
        #[arg(long, value_name = "NAMES")]
        agents: Vec<String>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum InitProtocol {
    Anthropic,
    Openai,
    Gemini,
    Both,
    All,
}

#[derive(Clone, Copy, ValueEnum)]
enum InitPreset {
    Anthropic,
    Openai,
    Gemini,
    Deepseek,
    Openrouter,
    Glm,
    Kimi,
    Qwen,
    Minimax,
}

impl InitPreset {
    fn preset(self) -> &'static PlatformPreset {
        let id = match self {
            Self::Anthropic => "anthropic",
            Self::Openai => "openai",
            Self::Gemini => "gemini",
            Self::Deepseek => "deepseek",
            Self::Openrouter => "openrouter",
            Self::Glm => "glm",
            Self::Kimi => "kimi",
            Self::Qwen => "qwen",
            Self::Minimax => "minimax",
        };
        preset_by_id(id).expect("all InitPreset variants exist in PLATFORM_PRESETS")
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum CompressProtocol {
    Anthropic,
    Openai,
    Gemini,
}

impl From<CompressProtocol> for Protocol {
    fn from(value: CompressProtocol) -> Self {
        match value {
            CompressProtocol::Anthropic => Self::Anthropic,
            CompressProtocol::Openai => Self::OpenAi,
            CompressProtocol::Gemini => Self::Gemini,
        }
    }
}

#[tokio::main(worker_threads = 2)]
async fn main() -> ExitCode {
    let cli = parse_cli(env::args_os().collect()).unwrap_or_else(|error| error.exit());
    let language = cli.lang.unwrap_or_else(Language::detect);
    match run(cli, language).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{} {error:#}", language.text("Error:", "错误："));
            ExitCode::FAILURE
        }
    }
}

fn parse_cli(args: Vec<OsString>) -> clap::error::Result<Cli> {
    let language = help_language(&args);
    let command = Cli::command();
    let command = match language {
        Language::English => command,
        Language::SimplifiedChinese => chinese_help(command),
    };
    let mut matches = command.try_get_matches_from(args)?;
    Cli::from_arg_matches_mut(&mut matches)
}

fn help_language(args: &[OsString]) -> Language {
    // Clap renders --help before it returns parsed arguments.
    let mut args = args.iter().skip(1);
    let mut explicit = None;
    while let Some(arg) = args.next() {
        let Some(arg) = arg.to_str() else { continue };
        if arg == "--" {
            break;
        }
        let value = if arg == "--lang" {
            args.next().and_then(|value| value.to_str())
        } else {
            arg.strip_prefix("--lang=")
        };
        if let Some(language) = value.and_then(|value| value.parse().ok()) {
            explicit = Some(language);
        }
    }
    explicit.unwrap_or_else(Language::detect)
}

fn chinese_help(command: clap::Command) -> clap::Command {
    let mut command = chinese_help_flag(command)
        .about("面向编程 Agent API 的本地反向代理")
        .help_template("{about-with-newline}\n用法：{usage}\n\n命令：\n{subcommands}\n\n选项：\n{options}\n")
        .disable_version_flag(true)
        .arg(Arg::new("version").short('V').long("version").action(ArgAction::Version).help("显示版本"))
        .mut_arg("config", |arg| arg.help("YAML 配置文件路径（默认 ~/.slim/config.yaml）"))
        .mut_arg("data_dir", |arg| arg.help("本地数据目录（默认 ~/.slim）"))
        .mut_arg("lang", |arg| arg.help("显示语言（en 或 zh-CN，默认跟随系统语言）"))
        .mut_subcommand("init", |command| {
            chinese_help_flag(command)
                .about("生成初始配置（自动识别本机上游，可选开启终端一键接管）")
                .mut_arg("protocol", |arg| arg.help("直接选择上游协议"))
                .mut_arg("preset", |arg| arg.help("按内置平台预设生成配置（gemini / deepseek / openrouter / glm / kimi / qwen / minimax 等）"))
                .mut_arg("force", |arg| arg.help("覆盖已有配置文件"))
        })
        .mut_subcommand("start", |command| {
            chinese_help_flag(command)
                .about("启动本地代理")
                .mut_arg("background", |arg| arg.help("后台运行代理，并将日志写入 slim.log"))
        })
        .mut_subcommand("status", |command| {
            chinese_help_flag(command).about("查看后台代理运行状态与今日简要统计")
        })
        .mut_subcommand("stop", |command| {
            chinese_help_flag(command).about("停止正在后台运行的代理")
        })
        .mut_subcommand("stats", |command| {
            chinese_help_flag(command)
                .about("快速打印费用、压缩收益与缓存命中统计")
                .mut_arg("days", |arg| arg.help("统计最近 N 个自然日（默认 1 表示今日）"))
                .mut_arg("session", |arg| arg.help("只统计此会话 ID 的累计数据"))
                .mut_arg("json", |arg| arg.help("以 JSON 格式输出"))
        })
        .mut_subcommand("top", |command| {
            chinese_help_flag(command)
                .about("查看实时费用、压缩收益和上游统计")
                .mut_arg("session", |arg| arg.help("只显示此会话 ID 的请求"))
        })
        .mut_subcommand("wrap", |command| {
            chinese_help_flag(command)
                .about("启动本地代理并为 Agent 设置 API 地址")
                .help_template("{about-with-newline}\n用法：{usage}\n\n参数：\n{positionals}\n\n选项：\n{options}\n")
                .mut_arg("command", |arg| arg.help("Agent 命令及参数，在命令前使用 --"))
        })
        .mut_subcommand("shell", |command| {
            chinese_help_flag(command)
                .about("管理 Shell 快捷接管（写入 Shell 配置，不改动 Agent 配置文件）")
                .help_template("{about-with-newline}\n用法：{usage}\n\n命令：\n{subcommands}\n\n选项：\n{options}\n")
                .mut_subcommand("install", |sub| {
                    chinese_help_flag(sub)
                        .about("写入 Shell 包装函数，之后直接输入 claude 即可自动走 Slim")
                        .mut_arg("shell", |arg| arg.help("目标 Shell（powershell / bash / zsh）"))
                        .mut_arg("agents", |arg| arg.help("要包装的 Agent 命令，逗号分隔（默认 claude,codex）"))
                        .mut_arg("profile", |arg| arg.help("自定义要写入的 Shell 配置文件路径"))
                })
                .mut_subcommand("uninstall", |sub| {
                    chinese_help_flag(sub)
                        .about("从 Shell 配置文件中移除 Slim 包装函数")
                        .mut_arg("shell", |arg| arg.help("目标 Shell（powershell / bash / zsh）"))
                        .mut_arg("profile", |arg| arg.help("自定义要清理的 Shell 配置文件路径"))
                })
                .mut_subcommand("print", |sub| {
                    chinese_help_flag(sub)
                        .about("仅打印 Shell 集成代码片段，不修改文件")
                        .mut_arg("shell", |arg| arg.help("目标 Shell（powershell / bash / zsh）"))
                        .mut_arg("agents", |arg| arg.help("要包装的 Agent 命令，逗号分隔（默认 claude,codex）"))
                })
        })
        .mut_subcommand("compress", |command| {
            chinese_help_flag(command)
                .about("本地调试日志或请求体的压缩效果，便于排查误压")
                .help_template("{about-with-newline}\n用法：{usage}\n\n参数：\n{positionals}\n\n选项：\n{options}\n")
                .mut_arg("file", |arg| arg.help("输入文件路径（省略或传 - 表示从标准输入读取）"))
                .mut_arg("dry_run", |arg| arg.help("仅输出压缩统计与各规则命中明细，不打印压缩正文"))
                .mut_arg("json", |arg| arg.help("以 JSON 格式输出调试报告"))
                .mut_arg("tool", |arg| arg.help("模拟工具名上下文（如 Bash、Grep、Glob、Read、mcp__github__list_issues）"))
                .mut_arg("command", |arg| arg.help("模拟命令上下文（如 \"cargo build\"、\"pnpm install\"）"))
                .mut_arg("protocol", |arg| arg.help("按完整 Anthropic、OpenAI 或 Gemini 请求 JSON 解析并自动关联工具调用上下文"))
                .mut_arg("rules", |arg| arg.help("临时覆盖压缩规则列表（逗号分隔）"))
                .mut_arg("min_chars", |arg| arg.help("临时覆盖兜底截断字符阈值（默认 2000）"))
                .mut_arg("structured_min_chars", |arg| arg.help("临时覆盖结构化规则字符阈值（默认 800）"))
        })
        .mut_subcommand("doctor", |command| {
            chinese_help_flag(command)
                .about("一键检查配置文件、后台服务、Shell 集成、存储占用与上游连通性")
                .mut_arg("probe", |arg| arg.help("向各上游模型端点发送探测请求，检查实时连通性与延迟"))
                .mut_arg("json", |arg| arg.help("以 JSON 格式输出自检报告"))
        })
        .mut_subcommand("blobs", |command| {
            chinese_help_flag(command)
                .about("查看与清理超长工具输出的原始快照文件")
                .help_template("{about-with-newline}\n用法：{usage}\n\n命令：\n{subcommands}\n\n选项：\n{options}\n")
                .mut_subcommand("list", |sub| {
                    chinese_help_flag(sub)
                        .about("列出已保存的原始输出快照")
                        .mut_arg("limit", |arg| arg.help("最多显示的快照条数（默认 20）"))
                        .mut_arg("json", |arg| arg.help("以 JSON 格式输出"))
                })
                .mut_subcommand("show", |sub| {
                    chinese_help_flag(sub)
                        .about("按完整哈希或前缀查看指定快照的原始内容")
                        .help_template("{about-with-newline}\n用法：{usage}\n\n参数：\n{positionals}\n\n选项：\n{options}\n")
                        .mut_arg("id", |arg| arg.help("快照 SHA-256 哈希或至少 6 位十六进制前缀"))
                })
                .mut_subcommand("clean", |sub| {
                    chinese_help_flag(sub)
                        .about("按保留天数或全部清理已保存的快照")
                        .mut_arg("days", |arg| arg.help("删除早于指定天数的快照"))
                        .mut_arg("all", |arg| arg.help("删除全部已保存的快照"))
                })
        });
    command.build();
    command.mut_subcommand("help", |command| command.about("显示帮助或指定命令的帮助"))
}

fn chinese_help_flag(command: clap::Command) -> clap::Command {
    command
        .help_template("{about-with-newline}\n用法：{usage}\n\n选项：\n{options}\n")
        .disable_help_flag(true)
        .arg(
            Arg::new("help")
                .short('h')
                .long("help")
                .action(ArgAction::Help)
                .help("显示帮助"),
        )
}

async fn run(cli: Cli, language: Language) -> Result<()> {
    let data_dir = match cli.data_dir {
        Some(dir) => dir,
        None => Config::default_dir()
            .context(language.text("Could not determine data directory", "无法确定本地数据目录"))?,
    };
    let explicit_config = cli.config.is_some();
    let path = cli.config.unwrap_or_else(|| data_dir.join("config.yaml"));
    match cli.command {
        Command::Init {
            protocol,
            preset,
            force,
        } => init(&path, protocol, preset, force, language),
        Command::Start {
            background: true, ..
        } => service::background(&path, &data_dir, language).await,
        Command::Start { notify_ready, .. } => {
            init_logging();
            service::foreground(&path, &data_dir, notify_ready, language).await
        }
        Command::Status => service::status(&data_dir, language).await,
        Command::Stop => service::stop(&data_dir, language).await,
        Command::Stats {
            days,
            session,
            json,
        } => run_stats(&service::db_path(&data_dir), days, session, json, language),
        Command::Top { session } => {
            let budget = Config::load(&path)
                .ok()
                .map(|config| config.budget)
                .filter(slim::config::Budget::is_enabled);
            tui::run_session_with_options(
                &service::db_path(&data_dir),
                session.as_deref(),
                language,
                budget,
            )
        }
        Command::Wrap { command } => {
            init_logging();
            std::process::exit(service::wrap(&path, &data_dir, &command, language).await?);
        }
        Command::Shell { action } => run_shell(action, language),
        Command::Compress {
            file,
            dry_run,
            json,
            tool,
            command,
            protocol,
            rules,
            min_chars,
            structured_min_chars,
        } => run_compress(
            &path,
            explicit_config,
            CompressOptions {
                file,
                dry_run,
                as_json: json,
                tool,
                command,
                protocol: protocol.map(Protocol::from),
                rules,
                min_chars,
                structured_min_chars,
            },
            language,
        ),
        Command::Doctor { probe, json } => {
            diagnostics::run_doctor(&path, &data_dir, probe, json, language).await
        }
        Command::Blobs { action } => match action {
            BlobAction::List { limit, json } => {
                diagnostics::run_blobs_list(&data_dir, limit, json, language)
            }
            BlobAction::Show { id } => diagnostics::run_blobs_show(&data_dir, &id, language),
            BlobAction::Clean { days, all } => {
                diagnostics::run_blobs_clean(&data_dir, days, all, language)
            }
        },
    }
}

fn run_stats(
    db_path: &Path,
    days: Option<u32>,
    session: Option<String>,
    as_json: bool,
    language: Language,
) -> Result<()> {
    if let Some(0) = days {
        bail!(language.text("--days must be at least 1", "--days 必须大于等于 1"));
    }
    let scope = match session {
        Some(id) => StatsScope::Session(id),
        None => StatsScope::Days(days.unwrap_or(1)),
    };
    let Some(summary) = read_stats(db_path, &scope)? else {
        if as_json {
            println!("null");
        } else {
            println!(
                "{}",
                language.text(
                    "No telemetry recorded yet. Start Slim with `slim wrap -- claude` or `slim start`.",
                    "暂无统计数据。请运行 slim wrap -- claude 或 slim start 启动代理。",
                )
            );
        }
        return Ok(());
    };
    if as_json {
        println!("{}", serde_json::to_string_pretty(&summary)?);
    } else {
        println!("{}", format_stats_report(&summary, &scope, language));
    }
    Ok(())
}

fn run_shell(action: ShellAction, language: Language) -> Result<()> {
    match action {
        ShellAction::Install {
            shell,
            agents,
            profile,
        } => {
            let agents = if agents.is_empty() {
                shell::default_agents()
            } else {
                agents
            };
            let (kind, paths) = shell::install(shell, &agents, profile.as_deref(), language)?;
            for path in &paths {
                println!(
                    "{} {}",
                    language.text("Updated shell profile:", "已写入 Shell 配置："),
                    path.display()
                );
            }
            if let Some(first) = paths.first() {
                let hint = kind.reload_hint(first);
                match language {
                    Language::English => println!(
                        "Open a new terminal (or run `{hint}`) to use Slim automatically. Set SLIM_DISABLE=1 to bypass."
                    ),
                    Language::SimplifiedChinese => println!(
                        "重开终端（或执行 `{hint}`）后即可直接输入 claude 自动走 Slim；临时跳过可设置 SLIM_DISABLE=1。"
                    ),
                }
            }
        }
        ShellAction::Uninstall { shell, profile } => {
            let paths = shell::uninstall(shell, profile.as_deref(), language)?;
            if paths.is_empty() {
                println!(
                    "{}",
                    language.text(
                        "No Slim shell integration block found",
                        "未在 Shell 配置中找到 Slim 集成块",
                    )
                );
            } else {
                for path in paths {
                    println!(
                        "{} {}",
                        language.text("Removed Slim block from:", "已移除 Shell 集成："),
                        path.display()
                    );
                }
            }
        }
        ShellAction::Print { shell, agents } => {
            let agents = if agents.is_empty() {
                shell::default_agents()
            } else {
                agents
            };
            let kind = shell.unwrap_or_else(shell::ShellKind::detect);
            print!("{}", shell::render_snippet(kind, &agents)?);
        }
    }
    Ok(())
}

struct CompressOptions {
    file: Option<PathBuf>,
    dry_run: bool,
    as_json: bool,
    tool: Option<String>,
    command: Option<String>,
    protocol: Option<Protocol>,
    rules: Vec<String>,
    min_chars: Option<usize>,
    structured_min_chars: Option<usize>,
}

fn run_compress(
    config_path: &Path,
    explicit_config: bool,
    options: CompressOptions,
    language: Language,
) -> Result<()> {
    let mut settings = if explicit_config {
        Config::load(config_path)
            .with_context(|| {
                format!(
                    "{} {}",
                    language.text("Could not load config", "无法加载配置"),
                    config_path.display()
                )
            })?
            .compression
    } else if config_path.exists() {
        Config::load(config_path)
            .map(|config| config.compression)
            .unwrap_or_default()
    } else {
        Compression::default()
    };
    settings.enabled = true;

    if !options.rules.is_empty() {
        for rule in &options.rules {
            if !RULE_NAMES.contains(&rule.as_str()) {
                bail!(
                    "{} {rule:?} ({}: {})",
                    language.text("Unknown compression rule", "未知的压缩规则"),
                    language.text("available", "可用规则"),
                    RULE_NAMES.join(", ")
                );
            }
        }
        settings.rules = options.rules;
    }
    if let Some(min_chars) = options.min_chars {
        if min_chars == 0 {
            bail!(language.text("--min-chars must be positive", "--min-chars 必须大于 0"));
        }
        settings.min_chars = min_chars;
    }
    if let Some(structured_min_chars) = options.structured_min_chars {
        if structured_min_chars == 0 {
            bail!(language.text(
                "--structured-min-chars must be positive",
                "--structured-min-chars 必须大于 0"
            ));
        }
        settings.structured_min_chars = structured_min_chars;
    }

    let input = read_compress_input(options.file.as_deref(), language)?;

    if let Some(protocol) = options.protocol {
        let request: serde_json::Value = serde_json::from_str(&input).context(language.text(
            "Input is not valid JSON for --protocol mode",
            "--protocol 模式下输入必须是合法的 JSON",
        ))?;
        let report = inspect_request(&request, protocol, &settings, !options.dry_run);
        if options.as_json {
            println!("{}", serde_json::to_string_pretty(&report)?);
        } else if options.dry_run {
            print!("{}", format_request_debug_report(&report, language));
        } else {
            if let Some(output) = &report.output {
                println!("{}", serde_json::to_string_pretty(output)?);
            }
            eprintln!("{}", format_request_summary_line(&report, language));
        }
        return Ok(());
    }

    let context = ToolCallContext {
        tool_name: options.tool,
        command: options.command,
    };
    let report = inspect_text(&input, &settings, &context, !options.dry_run);
    if options.as_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else if options.dry_run {
        print!("{}", format_text_debug_report(&report, &settings, language));
    } else {
        if let Some(output) = &report.output {
            io::stdout().write_all(output.as_bytes())?;
            io::stdout().flush()?;
        }
        eprintln!("{}", format_text_summary_line(&report, language));
    }
    Ok(())
}

fn read_compress_input(file: Option<&Path>, language: Language) -> Result<String> {
    if let Some(path) = file
        && path != Path::new("-")
    {
        return fs::read_to_string(path).with_context(|| {
            format!(
                "{} {}",
                language.text("Could not read input file", "无法读取输入文件"),
                path.display()
            )
        });
    }
    if io::stdin().is_terminal() {
        bail!(language.text(
            "No input provided. Pass a file path or pipe text via stdin.",
            "未提供输入。请传入文件路径或通过标准输入管道传入日志。"
        ));
    }
    let mut buffer = String::new();
    io::stdin().read_to_string(&mut buffer)?;
    Ok(buffer)
}

fn reduction_percent(before: u64, after: u64) -> f64 {
    if before == 0 {
        0.0
    } else {
        100.0 * before.saturating_sub(after) as f64 / before as f64
    }
}

fn format_text_debug_report(
    report: &CompressionDebugReport,
    settings: &Compression,
    language: Language,
) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let pct = reduction_percent(report.original_bytes as u64, report.compressed_bytes as u64);
    let _ = writeln!(
        out,
        "{}",
        language.text("Slim compress (dry-run)", "Slim 压缩预览（dry-run）")
    );
    if report.tool_name.is_some() || report.command.is_some() {
        let mut parts = Vec::new();
        if let Some(tool) = &report.tool_name {
            parts.push(format!("tool={tool}"));
        }
        if let Some(command) = &report.command {
            parts.push(format!("command={command:?}"));
        }
        let _ = writeln!(
            out,
            "{} {}",
            language.text("Context:", "上下文："),
            parts.join(" · ")
        );
    }
    match language {
        Language::English => {
            let _ = writeln!(
                out,
                "Input:   {} bytes ({} chars)",
                report.original_bytes, report.original_chars
            );
            let _ = writeln!(
                out,
                "Output:  {} bytes ({} chars)",
                report.compressed_bytes, report.compressed_chars
            );
            let _ = writeln!(
                out,
                "Saved:   {} bytes ({pct:.1}%) · ~{} tokens",
                report.saved_bytes, report.estimated_tokens_saved
            );
        }
        Language::SimplifiedChinese => {
            let _ = writeln!(
                out,
                "输入：   {} 字节（{} 字符）",
                report.original_bytes, report.original_chars
            );
            let _ = writeln!(
                out,
                "输出：   {} 字节（{} 字符）",
                report.compressed_bytes, report.compressed_chars
            );
            let _ = writeln!(
                out,
                "节省：   {} 字节（{pct:.1}%）· 约 {} 个词元",
                report.saved_bytes, report.estimated_tokens_saved
            );
        }
    }
    if report.rules.is_empty() {
        let structured_threshold = settings.effective_structured_min_chars();
        if report.original_chars <= structured_threshold {
            match language {
                Language::English => {
                    let _ = writeln!(
                        out,
                        "No compression triggered (input {} chars <= structured threshold {} chars)",
                        report.original_chars, structured_threshold
                    );
                }
                Language::SimplifiedChinese => {
                    let _ = writeln!(
                        out,
                        "未触发压缩（输入 {} 字符 ≤ 结构化阈值 {} 字符）",
                        report.original_chars, structured_threshold
                    );
                }
            }
        } else {
            let _ = writeln!(
                out,
                "{}",
                language.text(
                    "No compression rules reduced this input.",
                    "未触发压缩（所有启用规则均未缩减字节数）。"
                )
            );
        }
    } else {
        let _ = writeln!(out, "{}", language.text("Rules triggered:", "命中规则："));
        for (idx, step) in report.rules.iter().enumerate() {
            let _ = writeln!(
                out,
                "  {}. {:<24} {} -> {} B  (-{} B)",
                idx + 1,
                step.rule,
                step.before_bytes,
                step.after_bytes,
                step.saved_bytes
            );
        }
    }
    out
}

fn format_text_summary_line(report: &CompressionDebugReport, language: Language) -> String {
    let pct = reduction_percent(report.original_bytes as u64, report.compressed_bytes as u64);
    let rules = if report.rules.is_empty() {
        "-".to_owned()
    } else {
        report
            .rules
            .iter()
            .map(|r| r.rule)
            .collect::<Vec<_>>()
            .join(", ")
    };
    match language {
        Language::English => format!(
            "[slim compress] {} -> {} B (-{pct:.1}%, ~{} tokens) · rules: {rules}",
            report.original_bytes, report.compressed_bytes, report.estimated_tokens_saved
        ),
        Language::SimplifiedChinese => format!(
            "[slim compress] {} -> {} B（减少 {pct:.1}%，约省 {} 个词元）· 规则：{rules}",
            report.original_bytes, report.compressed_bytes, report.estimated_tokens_saved
        ),
    }
}

fn format_request_debug_report(report: &RequestDebugReport, language: Language) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let pct = reduction_percent(report.original_bytes, report.compressed_bytes);
    let _ = writeln!(
        out,
        "{}",
        language.text(
            "Slim compress request preview (dry-run)",
            "Slim 请求体压缩预览（dry-run）"
        )
    );
    match language {
        Language::English => {
            let _ = writeln!(
                out,
                "Blocks:  {} total · {} compressed",
                report.blocks.len(),
                report.changed_blocks
            );
            let _ = writeln!(
                out,
                "Bytes:   {} -> {} B (-{} B, {pct:.1}%) · ~{} tokens",
                report.original_bytes,
                report.compressed_bytes,
                report.saved_bytes,
                report.estimated_tokens_saved
            );
        }
        Language::SimplifiedChinese => {
            let _ = writeln!(
                out,
                "工具块： 共 {} 个 · 命中压缩 {} 个",
                report.blocks.len(),
                report.changed_blocks
            );
            let _ = writeln!(
                out,
                "字节数： {} -> {} B（节省 {} B，{pct:.1}%）· 约 {} 个词元",
                report.original_bytes,
                report.compressed_bytes,
                report.saved_bytes,
                report.estimated_tokens_saved
            );
        }
    }
    for (idx, block) in report.blocks.iter().enumerate() {
        let block_pct = reduction_percent(
            block.report.original_bytes as u64,
            block.report.compressed_bytes as u64,
        );
        let ctx = match (&block.report.tool_name, &block.report.command) {
            (Some(tool), Some(cmd)) => format!(" [{tool}: {cmd}]"),
            (Some(tool), None) => format!(" [{tool}]"),
            (None, Some(cmd)) => format!(" [{cmd}]"),
            (None, None) => String::new(),
        };
        let rules = if block.report.rules.is_empty() {
            "-".to_owned()
        } else {
            block
                .report
                .rules
                .iter()
                .map(|r| r.rule)
                .collect::<Vec<_>>()
                .join(", ")
        };
        let _ = writeln!(
            out,
            "  {}. {}{}: {} -> {} B (-{block_pct:.1}%) · {}",
            idx + 1,
            block.call_id,
            ctx,
            block.report.original_bytes,
            block.report.compressed_bytes,
            rules
        );
    }
    out
}

fn format_request_summary_line(report: &RequestDebugReport, language: Language) -> String {
    let pct = reduction_percent(report.original_bytes, report.compressed_bytes);
    match language {
        Language::English => format!(
            "[slim compress] {}/{} blocks compressed · {} -> {} B (-{pct:.1}%, ~{} tokens)",
            report.changed_blocks,
            report.blocks.len(),
            report.original_bytes,
            report.compressed_bytes,
            report.estimated_tokens_saved
        ),
        Language::SimplifiedChinese => format!(
            "[slim compress] 命中 {}/{} 个工具块 · {} -> {} B（减少 {pct:.1}%，约省 {} 个词元）",
            report.changed_blocks,
            report.blocks.len(),
            report.original_bytes,
            report.compressed_bytes,
            report.estimated_tokens_saved
        ),
    }
}

fn init(
    path: &Path,
    protocol: Option<InitProtocol>,
    preset: Option<InitPreset>,
    force: bool,
    language: Language,
) -> Result<()> {
    let interactive = io::stdin().is_terminal() && protocol.is_none() && preset.is_none();

    let yaml = if let Some(selected_preset) = preset {
        let info = selected_preset.preset();
        let has_key = env::var(info.api_key_env).is_ok_and(|v| !v.trim().is_empty());
        render_preset_config(info, protocol, has_key)
    } else {
        let mut detected = agents::discover_upstreams();

        if interactive {
            if let Some(source) = &detected.anthropic_source {
                match language {
                    Language::English => println!(
                        "Detected Anthropic upstream {} from {} (read-only; original file untouched).",
                        detected.anthropic_url, source
                    ),
                    Language::SimplifiedChinese => println!(
                        "检测到现有 Anthropic 上游：{}（来源：{}，仅只读识别，不修改原文件）",
                        detected.anthropic_url, source
                    ),
                }
                if !prompt_yes_no(
                    language.text("Use this upstream in Slim?", "直接在 Slim 中使用该上游？"),
                    true,
                    language,
                )? {
                    detected.anthropic_url = OFFICIAL_ANTHROPIC_URL.into();
                    detected.anthropic_source = None;
                }
            }
            if let Some(source) = &detected.openai_source {
                match language {
                    Language::English => println!(
                        "Detected OpenAI upstream {} from {}.",
                        detected.openai_url, source
                    ),
                    Language::SimplifiedChinese => println!(
                        "检测到现有 OpenAI 上游：{}（来源：{}）",
                        detected.openai_url, source
                    ),
                }
                if !prompt_yes_no(
                    language.text("Use this upstream in Slim?", "直接在 Slim 中使用该上游？"),
                    true,
                    language,
                )? {
                    detected.openai_url = OFFICIAL_OPENAI_URL.into();
                    detected.openai_source = None;
                }
            }
            if let Some(source) = &detected.gemini_source {
                match language {
                    Language::English => println!(
                        "Detected Gemini upstream {} from {}.",
                        detected.gemini_url, source
                    ),
                    Language::SimplifiedChinese => println!(
                        "检测到现有 Gemini 上游：{}（来源：{}）",
                        detected.gemini_url, source
                    ),
                }
                if !prompt_yes_no(
                    language.text("Use this upstream in Slim?", "直接在 Slim 中使用该上游？"),
                    true,
                    language,
                )? {
                    detected.gemini_url = OFFICIAL_GEMINI_URL.into();
                    detected.gemini_source = None;
                }
            }
        }

        let has_anthropic = detected.has_anthropic_key || detected.anthropic_source.is_some();
        let has_openai = detected.has_openai_key || detected.openai_source.is_some();
        let has_gemini = detected.has_gemini_key || detected.gemini_source.is_some();
        let default = match (has_anthropic, has_openai, has_gemini) {
            (_, _, true) if has_anthropic || has_openai => InitProtocol::All,
            (false, false, true) => InitProtocol::Gemini,
            (true, true, false) => InitProtocol::Both,
            (false, true, false) => InitProtocol::Openai,
            _ => InitProtocol::Anthropic,
        };
        let protocol = match protocol {
            Some(protocol) => protocol,
            None if io::stdin().is_terminal() => prompt_protocol(default, language)?,
            None => default,
        };

        render_starter_config(protocol, &detected)
    };

    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).with_context(|| {
            format!(
                "{} {}",
                language.text("Could not create", "无法创建"),
                parent.display()
            )
        })?;
    }
    let mut options = fs::OpenOptions::new();
    options.write(true);
    if force {
        options.create(true).truncate(true);
    } else {
        options.create_new(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).with_context(|| {
        format!(
            "{} {}",
            language.text("Could not create", "无法创建"),
            path.display()
        )
    })?;
    file.write_all(yaml.as_bytes()).with_context(|| {
        format!(
            "{} {}",
            language.text("Could not write", "无法写入"),
            path.display()
        )
    })?;
    println!(
        "{} {}",
        language.text("Configuration created at", "配置已创建于"),
        path.display()
    );

    if interactive {
        let enable_shell = prompt_yes_no(
            language.text(
                "Enable shell integration so typing `claude` / `codex` runs through Slim automatically?",
                "是否开启终端快捷接管（仅写入 Shell 配置，不改任何 Agent 配置文件，之后直接输入 claude / codex 即可）？",
            ),
            true,
            language,
        )?;
        if enable_shell {
            run_shell(
                ShellAction::Install {
                    shell: None,
                    agents: shell::default_agents(),
                    profile: None,
                },
                language,
            )?;
        } else {
            println!(
                "{}",
                language.text(
                    "Tip: run `slim shell install` anytime, or use `slim wrap -- claude`.",
                    "提示：后续可随时运行 slim shell install 开启，或直接执行 slim wrap -- claude。",
                )
            );
        }
    }
    Ok(())
}

fn render_starter_config(protocol: InitProtocol, detected: &DiscoveredUpstreams) -> String {
    let mut yaml = String::from(
        "server:\n  listen: 127.0.0.1:8787\n  first_byte_timeout: 15s\n\nproviders:\n",
    );
    if matches!(
        protocol,
        InitProtocol::Anthropic | InitProtocol::Both | InitProtocol::All
    ) {
        let use_env_key = detected.has_anthropic_key && detected.anthropic_source.is_none();
        yaml.push_str(&format!(
            "  - name: anthropic-main\n    protocol: anthropic\n    base_url: {}\n",
            detected.anthropic_url
        ));
        yaml.push_str(if use_env_key {
            "    api_key: '${ANTHROPIC_API_KEY}'\n"
        } else {
            "    forward_client_auth: true\n"
        });
        append_builtin_pricing(&mut yaml, &detected.anthropic_url);
    }
    if matches!(
        protocol,
        InitProtocol::Openai | InitProtocol::Both | InitProtocol::All
    ) {
        let use_env_key = detected.has_openai_key && detected.openai_source.is_none();
        yaml.push_str(&format!(
            "  - name: openai-main\n    protocol: openai\n    base_url: {}\n",
            detected.openai_url
        ));
        yaml.push_str(if use_env_key {
            "    api_key: '${OPENAI_API_KEY}'\n"
        } else {
            "    forward_client_auth: true\n"
        });
        append_builtin_pricing(&mut yaml, &detected.openai_url);
    }
    if matches!(protocol, InitProtocol::Gemini | InitProtocol::All) {
        let use_env_key = detected.has_gemini_key && detected.gemini_source.is_none();
        yaml.push_str(&format!(
            "  - name: gemini-main\n    protocol: gemini\n    base_url: {}\n",
            detected.gemini_url
        ));
        yaml.push_str(if use_env_key {
            "    api_key: '${GEMINI_API_KEY}'\n"
        } else {
            "    forward_client_auth: true\n"
        });
        append_builtin_pricing(&mut yaml, &detected.gemini_url);
    }
    yaml
}

fn render_preset_config(
    preset: &PlatformPreset,
    protocol: Option<InitProtocol>,
    has_env_key: bool,
) -> String {
    let resolved = protocol.unwrap_or(
        match (
            preset.anthropic_base_url,
            preset.openai_base_url,
            preset.gemini_base_url,
        ) {
            (None, _, Some(_)) => InitProtocol::Gemini,
            (Some(_), Some(_), None) => InitProtocol::Both,
            (Some(_), None, None) => InitProtocol::Anthropic,
            (None, Some(_), None) => InitProtocol::Openai,
            (Some(_), _, Some(_)) => InitProtocol::All,
            (None, None, None) => InitProtocol::Openai,
        },
    );
    let mut yaml = format!(
        "# Slim preset: {} (env: {})\nserver:\n  listen: 127.0.0.1:8787\n  first_byte_timeout: 15s\n\nproviders:\n",
        preset.display_name, preset.api_key_env
    );
    let auth_line = if has_env_key {
        format!("    api_key: '${{{}}}'\n", preset.api_key_env)
    } else {
        format!(
            "    forward_client_auth: true\n    # api_key: '${{{}}}'\n",
            preset.api_key_env
        )
    };
    let include_anthropic = matches!(
        resolved,
        InitProtocol::Anthropic | InitProtocol::Both | InitProtocol::All
    ) && preset.anthropic_base_url.is_some();
    let include_openai = matches!(
        resolved,
        InitProtocol::Openai | InitProtocol::Both | InitProtocol::All
    ) && preset.openai_base_url.is_some();
    let include_gemini = matches!(resolved, InitProtocol::Gemini | InitProtocol::All)
        && preset.gemini_base_url.is_some();
    let total =
        usize::from(include_anthropic) + usize::from(include_openai) + usize::from(include_gemini);

    if include_anthropic && let Some(url) = preset.anthropic_base_url {
        let name = if total > 1 {
            format!("{}-anthropic", preset.id)
        } else {
            preset.id.to_owned()
        };
        yaml.push_str(&format!(
            "  - name: {name}\n    protocol: anthropic\n    base_url: {url}\n{auth_line}"
        ));
        append_starter_prices(&mut yaml, preset);
    }
    if include_openai && let Some(url) = preset.openai_base_url {
        let name = if total > 1 {
            format!("{}-openai", preset.id)
        } else {
            preset.id.to_owned()
        };
        yaml.push_str(&format!(
            "  - name: {name}\n    protocol: openai\n    base_url: {url}\n{auth_line}"
        ));
        append_starter_prices(&mut yaml, preset);
    }
    if include_gemini && let Some(url) = preset.gemini_base_url {
        let name = if total > 1 {
            format!("{}-gemini", preset.id)
        } else {
            preset.id.to_owned()
        };
        yaml.push_str(&format!(
            "  - name: {name}\n    protocol: gemini\n    base_url: {url}\n{auth_line}"
        ));
        append_starter_prices(&mut yaml, preset);
    }
    // If user requested --protocol anthropic on an OpenAI-only preset (or vice versa),
    // fall back to the available endpoint so Slim can still generate a valid config.
    if total == 0
        && let Some((proto, url)) = preset
            .openai_base_url
            .map(|url| ("openai", url))
            .or_else(|| preset.anthropic_base_url.map(|url| ("anthropic", url)))
            .or_else(|| preset.gemini_base_url.map(|url| ("gemini", url)))
    {
        yaml.push_str(&format!(
            "  - name: {}\n    protocol: {proto}\n    base_url: {url}\n{auth_line}",
            preset.id
        ));
        append_starter_prices(&mut yaml, preset);
    }
    yaml
}

fn append_builtin_pricing(yaml: &mut String, base_url: &str) {
    if let Some(preset) = preset_for_url(base_url) {
        append_starter_prices(yaml, preset);
    }
}

fn append_starter_prices(yaml: &mut String, preset: &PlatformPreset) {
    if preset.starter_prices.is_empty() {
        return;
    }
    yaml.push_str("    pricing:\n");
    for price in preset.starter_prices {
        yaml.push_str(&format!(
            "      {}: {{input: {}, cached_input: {}, output: {}}}\n",
            price.model, price.input, price.cached_input, price.output
        ));
    }
}

fn prompt_protocol(default: InitProtocol, language: Language) -> Result<InitProtocol> {
    let name = default
        .to_possible_value()
        .expect("all protocols are selectable");
    let name = name.get_name();
    match language {
        Language::English => {
            print!("Upstream protocol [anthropic/openai/gemini/both/all] (default {name}): ")
        }
        Language::SimplifiedChinese => {
            print!("上游协议 [anthropic/openai/gemini/both/all]（默认 {name}）：")
        }
    }
    io::stdout().flush()?;
    let mut input = String::new();
    io::stdin().read_line(&mut input)?;
    if input.trim().is_empty() {
        return Ok(default);
    }
    InitProtocol::from_str(input.trim(), true).map_err(|error| match language {
        Language::English => anyhow::Error::msg(error),
        Language::SimplifiedChinese => {
            anyhow::anyhow!("上游协议可选 anthropic、openai、gemini、both 或 all")
        }
    })
}

fn prompt_yes_no(prompt: &str, default_yes: bool, language: Language) -> Result<bool> {
    let suffix = if default_yes { "[Y/n]" } else { "[y/N]" };
    match language {
        Language::English => print!("{prompt} {suffix}: "),
        Language::SimplifiedChinese => print!("{prompt} {suffix}："),
    }
    io::stdout().flush()?;
    let mut input = String::new();
    io::stdin().read_line(&mut input)?;
    let answer = input.trim().to_ascii_lowercase();
    if answer.is_empty() {
        return Ok(default_yes);
    }
    Ok(matches!(answer.as_str(), "y" | "yes" | "1"))
}

fn init_logging() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_writer(io::stderr)
        .init();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starter_config_includes_deepseek_pricing_and_parses_cleanly() -> Result<()> {
        let detected = DiscoveredUpstreams {
            anthropic_url: "https://api.deepseek.com/anthropic".into(),
            anthropic_source: Some("~/.claude/settings.json".into()),
            openai_url: "https://api.deepseek.com/v1".into(),
            openai_source: Some("~/.codex/config.toml".into()),
            gemini_url: OFFICIAL_GEMINI_URL.into(),
            gemini_source: None,
            has_anthropic_key: false,
            has_openai_key: false,
            has_gemini_key: false,
        };
        let yaml = render_starter_config(InitProtocol::Both, &detected);
        let config = Config::from_yaml(&yaml)?;
        assert_eq!(config.providers.len(), 2);
        assert_eq!(
            config.providers[0].base_url.as_str(),
            "https://api.deepseek.com/anthropic"
        );
        assert_eq!(
            config.providers[1].base_url.as_str(),
            "https://api.deepseek.com/v1"
        );
        assert!(config.providers[0].forward_client_auth);
        assert!(config.providers[1].forward_client_auth);
        assert!(config.providers[0].pricing.contains_key("deepseek-v4-pro"));
        assert!(config.providers[1].pricing.contains_key("deepseek-flash"));

        let all_yaml = render_starter_config(InitProtocol::All, &detected);
        let all_config = Config::from_yaml(&all_yaml)?;
        assert_eq!(all_config.providers.len(), 3);
        assert_eq!(all_config.providers[2].protocol, Protocol::Gemini);
        assert!(
            all_config.providers[2]
                .pricing
                .contains_key("gemini-2.5-pro")
        );
        Ok(())
    }

    #[test]
    fn all_builtin_platform_presets_render_valid_configs() -> Result<()> {
        for preset in slim::telemetry::pricing::PLATFORM_PRESETS {
            let yaml = render_preset_config(preset, None, false);
            let config = Config::from_yaml(&yaml)?;
            assert!(!config.providers.is_empty(), "{}", preset.id);
            for provider in &config.providers {
                assert!(provider.forward_client_auth, "{}", preset.id);
            }
        }
        let glm_yaml = render_preset_config(preset_by_id("glm").unwrap(), None, false);
        let glm_config = Config::from_yaml(&glm_yaml)?;
        assert_eq!(glm_config.providers.len(), 2);
        assert!(glm_config.providers[0].pricing.contains_key("glm-4.7"));

        let gemini_yaml = render_preset_config(preset_by_id("gemini").unwrap(), None, false);
        let gemini_config = Config::from_yaml(&gemini_yaml)?;
        assert_eq!(gemini_config.providers.len(), 1);
        assert_eq!(gemini_config.providers[0].protocol, Protocol::Gemini);
        assert!(
            gemini_config.providers[0]
                .pricing
                .contains_key("gemini-2.5-pro")
        );
        Ok(())
    }
}
