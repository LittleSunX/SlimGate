use std::{
    env,
    ffi::OsString,
    fs,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    process::ExitCode,
};

use anyhow::{Context, Result};
use clap::{Arg, ArgAction, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use slimgate::{config::Config, locale::Language, tui};
use tracing_subscriber::EnvFilter;

mod service;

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
    /// Create a starter configuration for the official upstreams
    Init {
        /// Select upstream protocols without an interactive prompt
        #[arg(long, value_enum)]
        protocol: Option<InitProtocol>,
    },
    /// Start the local proxy
    Start {
        /// Run the proxy in a detached process and write to slimgate.log
        #[arg(short, long, conflicts_with = "notify_ready")]
        background: bool,
        #[arg(long, hide = true)]
        notify_ready: bool,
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
                .about("生成官方上游的初始配置")
                .mut_arg("protocol", |arg| arg.help("直接选择上游协议"))
        })
        .mut_subcommand("start", |command| {
            chinese_help_flag(command)
                .about("启动本地代理")
                .mut_arg("background", |arg| arg.help("后台运行代理，并将日志写入 slimgate.log"))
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
        Command::Init { protocol } => init(&path, protocol, language),
        Command::Start {
            background: true, ..
        } => service::background(&path, &data_dir, language).await,
        Command::Start { notify_ready, .. } => {
            init_logging();
            service::foreground(&path, &data_dir, notify_ready, language).await
        }
        Command::Top { session } => tui::run_session_with_language(
            &service::db_path(&data_dir),
            session.as_deref(),
            language,
        ),
        Command::Wrap { command } => {
            init_logging();
            std::process::exit(service::wrap(&path, &data_dir, &command, language).await?);
        }
    }
}

fn init(path: &Path, protocol: Option<InitProtocol>, language: Language) -> Result<()> {
    let has_anthropic = has_key("ANTHROPIC_API_KEY");
    let has_openai = has_key("OPENAI_API_KEY");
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

    let mut yaml = String::from(
        "server:\n  listen: 127.0.0.1:8787\n  first_byte_timeout: 15s\n\nproviders:\n",
    );
    if matches!(protocol, InitProtocol::Anthropic | InitProtocol::Both) {
        yaml.push_str("  - name: anthropic-main\n    protocol: anthropic\n    base_url: https://api.anthropic.com\n");
        yaml.push_str(if has_anthropic {
            "    api_key: '${ANTHROPIC_API_KEY}'\n"
        } else {
            "    forward_client_auth: true\n"
        });
    }
    if matches!(protocol, InitProtocol::Openai | InitProtocol::Both) {
        yaml.push_str(
            "  - name: openai-main\n    protocol: openai\n    base_url: https://api.openai.com\n",
        );
        yaml.push_str(if has_openai {
            "    api_key: '${OPENAI_API_KEY}'\n"
        } else {
            "    forward_client_auth: true\n"
        });
    }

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
    options.write(true).create_new(true);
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
    Ok(())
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

fn init_logging() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_writer(io::stderr)
        .init();
}
