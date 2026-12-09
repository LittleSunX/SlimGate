use std::{
    env,
    ffi::OsString,
    fs,
    io::{self, IsTerminal, Write},
    net::IpAddr,
    path::{Path, PathBuf},
    process::ExitCode,
};

use anyhow::{Context, Result, bail};
use clap::{Arg, ArgAction, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use reqwest::Url;
use slimgate::{
    config::Config,
    locale::Language,
    telemetry::stats::{StatsScope, format_stats_report, read_stats},
    tui,
};
use tracing_subscriber::EnvFilter;

mod service;
mod shell;

const OFFICIAL_ANTHROPIC_URL: &str = "https://api.anthropic.com";
const OFFICIAL_OPENAI_URL: &str = "https://api.openai.com";

#[derive(Parser)]
#[command(version, about = "A local reverse proxy for coding agent APIs")]
struct Cli {
    /// YAML configuration path (default: ~/.slimgate/config.yaml)
    #[arg(global = true, long, value_name = "PATH")]
    config: Option<PathBuf>,

    /// Local data directory (default: ~/.slimgate)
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

        /// Overwrite an existing configuration file
        #[arg(long)]
        force: bool,
    },
    /// Start the local proxy
    Start {
        /// Run the proxy in a detached process and write to slimgate.log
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
    /// Manage shell integration so running claude/codex automatically uses SlimGate
    Shell {
        #[command(subcommand)]
        action: ShellAction,
    },
}

#[derive(Subcommand)]
enum ShellAction {
    /// Add SlimGate shell wrappers to your shell profile (never modifies Agent settings)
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
    /// Remove SlimGate shell wrappers from your shell profile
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
    Both,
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
        .mut_arg("config", |arg| arg.help("YAML 配置文件路径（默认 ~/.slimgate/config.yaml）"))
        .mut_arg("data_dir", |arg| arg.help("本地数据目录（默认 ~/.slimgate）"))
        .mut_arg("lang", |arg| arg.help("显示语言（en 或 zh-CN，默认跟随系统语言）"))
        .mut_subcommand("init", |command| {
            chinese_help_flag(command)
                .about("生成初始配置（自动识别本机上游，可选开启终端一键接管）")
                .mut_arg("protocol", |arg| arg.help("直接选择上游协议"))
                .mut_arg("force", |arg| arg.help("覆盖已有配置文件"))
        })
        .mut_subcommand("start", |command| {
            chinese_help_flag(command)
                .about("启动本地代理")
                .mut_arg("background", |arg| arg.help("后台运行代理，并将日志写入 slimgate.log"))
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
                        .about("写入 Shell 包装函数，之后直接输入 claude 即可自动走 SlimGate")
                        .mut_arg("shell", |arg| arg.help("目标 Shell（powershell / bash / zsh）"))
                        .mut_arg("agents", |arg| arg.help("要包装的 Agent 命令，逗号分隔（默认 claude,codex）"))
                        .mut_arg("profile", |arg| arg.help("自定义要写入的 Shell 配置文件路径"))
                })
                .mut_subcommand("uninstall", |sub| {
                    chinese_help_flag(sub)
                        .about("从 Shell 配置文件中移除 SlimGate 包装函数")
                        .mut_arg("shell", |arg| arg.help("目标 Shell（powershell / bash / zsh）"))
                        .mut_arg("profile", |arg| arg.help("自定义要清理的 Shell 配置文件路径"))
                })
                .mut_subcommand("print", |sub| {
                    chinese_help_flag(sub)
                        .about("仅打印 Shell 集成代码片段，不修改文件")
                        .mut_arg("shell", |arg| arg.help("目标 Shell（powershell / bash / zsh）"))
                        .mut_arg("agents", |arg| arg.help("要包装的 Agent 命令，逗号分隔（默认 claude,codex）"))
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
    let path = cli.config.unwrap_or_else(|| data_dir.join("config.yaml"));
    match cli.command {
        Command::Init { protocol, force } => init(&path, protocol, force, language),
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
        Command::Top { session } => tui::run_session_with_language(
            &service::db_path(&data_dir),
            session.as_deref(),
            language,
        ),
        Command::Wrap { command } => {
            init_logging();
            std::process::exit(service::wrap(&path, &data_dir, &command, language).await?);
        }
        Command::Shell { action } => run_shell(action, language),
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
                    "No telemetry recorded yet. Start SlimGate with `slimgate wrap -- claude` or `slimgate start`.",
                    "暂无统计数据。请运行 slimgate wrap -- claude 或 slimgate start 启动代理。",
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
                        "Open a new terminal (or run `{hint}`) to use SlimGate automatically. Set SLIMGATE_DISABLE=1 to bypass."
                    ),
                    Language::SimplifiedChinese => println!(
                        "重开终端（或执行 `{hint}`）后即可直接输入 claude 自动走 SlimGate；临时跳过可设置 SLIMGATE_DISABLE=1。"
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
                        "No SlimGate shell integration block found",
                        "未在 Shell 配置中找到 SlimGate 集成块",
                    )
                );
            } else {
                for path in paths {
                    println!(
                        "{} {}",
                        language.text("Removed SlimGate block from:", "已移除 Shell 集成："),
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

#[derive(Clone, Debug, Eq, PartialEq)]
struct DetectedUpstreams {
    anthropic_url: String,
    anthropic_source: Option<String>,
    openai_url: String,
    openai_source: Option<String>,
    has_anthropic_key: bool,
    has_openai_key: bool,
}

fn init(
    path: &Path,
    protocol: Option<InitProtocol>,
    force: bool,
    language: Language,
) -> Result<()> {
    let interactive = io::stdin().is_terminal() && protocol.is_none();
    let mut detected = detect_upstreams();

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
                language.text(
                    "Use this upstream in SlimGate?",
                    "直接在 SlimGate 中使用该上游？",
                ),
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
                language.text(
                    "Use this upstream in SlimGate?",
                    "直接在 SlimGate 中使用该上游？",
                ),
                true,
                language,
            )? {
                detected.openai_url = OFFICIAL_OPENAI_URL.into();
                detected.openai_source = None;
            }
        }
    }

    let has_anthropic = detected.has_anthropic_key || detected.anthropic_source.is_some();
    let has_openai = detected.has_openai_key || detected.openai_source.is_some();
    let default = match (has_anthropic, has_openai) {
        (true, true) => InitProtocol::Both,
        (false, true) => InitProtocol::Openai,
        _ => InitProtocol::Anthropic,
    };
    let protocol = match protocol {
        Some(protocol) => protocol,
        None if io::stdin().is_terminal() => prompt_protocol(default, language)?,
        None => default,
    };

    let yaml = render_starter_config(protocol, &detected);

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
                "Enable shell integration so typing `claude` runs through SlimGate automatically?",
                "是否开启终端快捷接管（仅写入 Shell 配置，不改 Claude 配置，之后直接输入 claude 即可）？",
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
                    "Tip: run `slimgate shell install` anytime, or use `slimgate wrap -- claude`.",
                    "提示：后续可随时运行 slimgate shell install 开启，或直接执行 slimgate wrap -- claude。",
                )
            );
        }
    }
    Ok(())
}

fn detect_upstreams() -> DetectedUpstreams {
    let claude_url = claude_settings_path()
        .and_then(|path| fs::read_to_string(&path).ok().map(|raw| (path, raw)))
        .and_then(|(path, raw)| {
            extract_claude_base_url(&raw).map(|url| (url, path.display().to_string()))
        });
    let env_anthropic = env::var("ANTHROPIC_BASE_URL")
        .ok()
        .and_then(|raw| sanitize_upstream_url(&raw))
        .map(|url| (url, "ANTHROPIC_BASE_URL".to_owned()));
    let (anthropic_url, anthropic_source) = claude_url
        .or(env_anthropic)
        .filter(|(url, _)| url.trim_end_matches('/') != OFFICIAL_ANTHROPIC_URL)
        .map_or_else(
            || (OFFICIAL_ANTHROPIC_URL.to_owned(), None),
            |(url, source)| (url, Some(source)),
        );

    let env_openai = env::var("OPENAI_BASE_URL")
        .ok()
        .and_then(|raw| sanitize_upstream_url(&raw))
        .filter(|url| url.trim_end_matches('/') != OFFICIAL_OPENAI_URL)
        .map(|url| (url, "OPENAI_BASE_URL".to_owned()));
    let (openai_url, openai_source) = env_openai.map_or_else(
        || (OFFICIAL_OPENAI_URL.to_owned(), None),
        |(url, source)| (url, Some(source)),
    );

    DetectedUpstreams {
        anthropic_url,
        anthropic_source,
        openai_url,
        openai_source,
        has_anthropic_key: has_key("ANTHROPIC_API_KEY"),
        has_openai_key: has_key("OPENAI_API_KEY"),
    }
}

fn claude_settings_path() -> Option<PathBuf> {
    #[cfg(windows)]
    let home = env::var_os("USERPROFILE")
        .filter(|v| !v.is_empty())
        .or_else(|| env::var_os("HOME").filter(|v| !v.is_empty()))
        .map(PathBuf::from)?;
    #[cfg(not(windows))]
    let home = env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)?;
    Some(home.join(".claude").join("settings.json"))
}

fn extract_claude_base_url(content: &str) -> Option<String> {
    let parsed: serde_json::Value = serde_json::from_str(content).ok()?;
    let raw = parsed
        .get("env")
        .and_then(|env| env.get("ANTHROPIC_BASE_URL"))
        .and_then(serde_json::Value::as_str)?;
    sanitize_upstream_url(raw)
}

fn sanitize_upstream_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let url = Url::parse(trimmed).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let host = url.host_str()?;
    if host.eq_ignore_ascii_case("localhost")
        || host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
    {
        return None;
    }
    Some(trimmed.trim_end_matches('/').to_owned())
}

fn render_starter_config(protocol: InitProtocol, detected: &DetectedUpstreams) -> String {
    let mut yaml = String::from(
        "server:\n  listen: 127.0.0.1:8787\n  first_byte_timeout: 15s\n\nproviders:\n",
    );
    if matches!(protocol, InitProtocol::Anthropic | InitProtocol::Both) {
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
    if matches!(protocol, InitProtocol::Openai | InitProtocol::Both) {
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
    yaml
}

fn append_builtin_pricing(yaml: &mut String, base_url: &str) {
    let Ok(url) = Url::parse(base_url) else {
        return;
    };
    if url
        .host_str()
        .is_some_and(|host| host.eq_ignore_ascii_case("api.deepseek.com"))
    {
        yaml.push_str(
            "    pricing:\n      deepseek-flash: {input: 0.30, cached_input: 0.006, output: 1.20}\n      deepseek-v4-pro: {input: 1.32, cached_input: 0.044, output: 3.96}\n",
        );
    }
}

fn has_key(name: &str) -> bool {
    env::var(name).is_ok_and(|value| !value.trim().is_empty())
}

fn prompt_protocol(default: InitProtocol, language: Language) -> Result<InitProtocol> {
    let name = default
        .to_possible_value()
        .expect("all protocols are selectable");
    let name = name.get_name();
    match language {
        Language::English => print!("Upstream protocol [anthropic/openai/both] (default {name}): "),
        Language::SimplifiedChinese => print!("上游协议 [anthropic/openai/both]（默认 {name}）："),
    }
    io::stdout().flush()?;
    let mut input = String::new();
    io::stdin().read_line(&mut input)?;
    if input.trim().is_empty() {
        return Ok(default);
    }
    InitProtocol::from_str(input.trim(), true).map_err(|error| match language {
        Language::English => anyhow::Error::msg(error),
        Language::SimplifiedChinese => anyhow::anyhow!("上游协议可选 anthropic、openai 或 both"),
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
    fn extracts_non_loopback_claude_base_url_and_skips_local_proxy_loops() {
        assert_eq!(
            extract_claude_base_url(
                r#"{"env":{"ANTHROPIC_BASE_URL":"https://api.deepseek.com/anthropic/"}}"#
            ),
            Some("https://api.deepseek.com/anthropic".into())
        );
        assert_eq!(
            extract_claude_base_url(r#"{"env":{"ANTHROPIC_BASE_URL":"http://127.0.0.1:8787"}}"#),
            None
        );
        assert_eq!(
            extract_claude_base_url(r#"{"env":{"ANTHROPIC_BASE_URL":"http://localhost:8787"}}"#),
            None
        );
    }

    #[test]
    fn starter_config_includes_deepseek_pricing_and_parses_cleanly() -> Result<()> {
        let detected = DetectedUpstreams {
            anthropic_url: "https://api.deepseek.com/anthropic".into(),
            anthropic_source: Some("~/.claude/settings.json".into()),
            openai_url: OFFICIAL_OPENAI_URL.into(),
            openai_source: None,
            has_anthropic_key: false,
            has_openai_key: false,
        };
        let yaml = render_starter_config(InitProtocol::Both, &detected);
        let config = Config::from_yaml(&yaml)?;
        assert_eq!(config.providers.len(), 2);
        assert_eq!(
            config.providers[0].base_url.as_str(),
            "https://api.deepseek.com/anthropic"
        );
        assert!(config.providers[0].forward_client_auth);
        assert!(config.providers[0].pricing.contains_key("deepseek-v4-pro"));
        assert!(config.providers[0].pricing.contains_key("deepseek-flash"));
        Ok(())
    }
}
