use std::{
    fs::{self, File, Metadata},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use futures_util::future::join_all;
use serde::Serialize;
use slim::{
    config::{Config, Protocol, Provider},
    locale::Language,
    proxy::probe_request_parts,
};

use crate::{agents, service, shell};

const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const PREVIEW_READ_BYTES: u64 = 512;

#[derive(Serialize)]
struct DoctorReport {
    healthy: bool,
    config: ConfigCheck,
    daemon: DaemonCheck,
    shell: ShellCheck,
    storage: StorageCheck,
    discovered_agents: DiscoveredAgentsCheck,
    providers: Vec<ProviderCheck>,
    warnings: Vec<String>,
}

#[derive(Serialize)]
struct ConfigCheck {
    path: String,
    exists: bool,
    valid: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    listen: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    compression_enabled: Option<bool>,
    skip_tools_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    budget_daily_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    budget_session_usd: Option<f64>,
}

#[derive(Serialize)]
struct DaemonCheck {
    running: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    listen: Option<String>,
}

#[derive(Serialize)]
struct ShellCheck {
    kind: String,
    installed: bool,
    profiles: Vec<ShellProfileCheck>,
}

#[derive(Serialize)]
struct ShellProfileCheck {
    path: String,
    installed: bool,
}

#[derive(Serialize)]
struct StorageCheck {
    data_dir: String,
    telemetry_db_bytes: u64,
    blobs_count: usize,
    blobs_bytes: u64,
    cache_count: usize,
    cache_bytes: u64,
}

#[derive(Serialize)]
struct DiscoveredAgentsCheck {
    anthropic: DiscoveredChannel,
    openai: DiscoveredChannel,
    gemini: DiscoveredChannel,
}

#[derive(Serialize)]
struct DiscoveredChannel {
    url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<String>,
}

#[derive(Serialize)]
struct ProviderCheck {
    name: String,
    protocol: &'static str,
    base_url: String,
    auth_mode: &'static str,
    extra_headers_count: usize,
    model_map_count: usize,
    tier: u32,
    weight: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    probe: Option<ProbeResult>,
}

#[derive(Clone, Serialize)]
struct ProbeResult {
    url: String,
    reachable: bool,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<u16>,
    latency_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

pub async fn run_doctor(
    config_path: &Path,
    data_dir: &Path,
    probe: bool,
    as_json: bool,
    language: Language,
) -> Result<()> {
    let mut warnings = Vec::new();
    let config_exists = config_path.exists();
    let loaded_config = if config_exists {
        match Config::load(config_path) {
            Ok(config) => Some(config),
            Err(error) => {
                warnings.push(format!(
                    "{} {error}",
                    language.text("Configuration error:", "配置解析错误：")
                ));
                None
            }
        }
    } else {
        warnings.push(
            language
                .text(
                    "Configuration file does not exist yet. Run `slim init` to create one.",
                    "配置文件尚未创建，请先运行 `slim init` 生成。",
                )
                .to_owned(),
        );
        None
    };

    let config_check = match &loaded_config {
        Some(cfg) => ConfigCheck {
            path: config_path.display().to_string(),
            exists: true,
            valid: true,
            error: None,
            listen: Some(cfg.server.listen.to_string()),
            compression_enabled: Some(cfg.compression.enabled),
            skip_tools_count: cfg.compression.skip_tools.len(),
            budget_daily_usd: cfg.budget.daily_usd,
            budget_session_usd: cfg.budget.session_usd,
        },
        None => ConfigCheck {
            path: config_path.display().to_string(),
            exists: config_exists,
            valid: false,
            error: config_exists
                .then(|| Config::load(config_path).err().map(|e| e.to_string()))
                .flatten(),
            listen: None,
            compression_enabled: None,
            skip_tools_count: 0,
            budget_daily_usd: None,
            budget_session_usd: None,
        },
    };

    let daemon_check = match service::daemon_status(data_dir).await {
        Some((pid, listen)) => DaemonCheck {
            running: true,
            pid: Some(pid),
            listen: Some(listen.to_string()),
        },
        None => DaemonCheck {
            running: false,
            pid: None,
            listen: None,
        },
    };

    let shell_check = match shell::integration_status(None, None, language) {
        Ok((kind, profiles)) => {
            let installed = profiles.iter().any(|(_, found)| *found);
            ShellCheck {
                kind: kind.name().to_owned(),
                installed,
                profiles: profiles
                    .into_iter()
                    .map(|(path, installed)| ShellProfileCheck {
                        path: path.display().to_string(),
                        installed,
                    })
                    .collect(),
            }
        }
        Err(_) => ShellCheck {
            kind: shell::ShellKind::detect().name().to_owned(),
            installed: false,
            profiles: Vec::new(),
        },
    };

    let telemetry_db_bytes = fs::metadata(service::db_path(data_dir))
        .map(|meta| meta.len())
        .unwrap_or(0);
    let (blobs_count, blobs_bytes) = managed_dir_stats(&data_dir.join("blobs"));
    let (cache_count, cache_bytes) = managed_dir_stats(&data_dir.join("compression-cache"));
    let storage_check = StorageCheck {
        data_dir: data_dir.display().to_string(),
        telemetry_db_bytes,
        blobs_count,
        blobs_bytes,
        cache_count,
        cache_bytes,
    };

    let discovered = agents::discover_upstreams();
    let discovered_agents = DiscoveredAgentsCheck {
        anthropic: DiscoveredChannel {
            url: discovered.anthropic_url,
            source: discovered.anthropic_source,
        },
        openai: DiscoveredChannel {
            url: discovered.openai_url,
            source: discovered.openai_source,
        },
        gemini: DiscoveredChannel {
            url: discovered.gemini_url,
            source: discovered.gemini_source,
        },
    };

    let mut providers = Vec::new();
    let mut probe_failed = false;

    if let Some(cfg) = &loaded_config {
        for (index, route) in cfg.mixed_protocol_routes() {
            warnings.push(match language {
                Language::English => format!(
                    "Route {index} ({}) mixes protocols across [{}] (Anthropic->OpenAI bridge enabled for /v1/messages).",
                    route.match_model,
                    route.providers.join(", ")
                ),
                Language::SimplifiedChinese => format!(
                    "路由 {index}（{}）混用了不同协议 [{}]（/v1/messages 将自动启用 Anthropic→OpenAI 跨协议桥接）。",
                    route.match_model,
                    route.providers.join(", ")
                ),
            });
        }

        let probe_results = if probe {
            let client = reqwest::Client::builder()
                .timeout(PROBE_TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .build()?;
            let futures = cfg
                .providers
                .iter()
                .map(|provider| probe_provider(&client, provider));
            join_all(futures).await.into_iter().map(Some).collect()
        } else {
            vec![None; cfg.providers.len()]
        };

        for (provider, probe_result) in cfg.providers.iter().zip(probe_results) {
            let auth_mode = if provider.api_key.is_some() {
                "api_key"
            } else if provider.forward_client_auth {
                "forward_client_auth"
            } else {
                "none"
            };
            if auth_mode == "none"
                && provider.extra_headers.is_empty()
                && !is_local_host(&provider.base_url)
            {
                warnings.push(match language {
                    Language::English => format!(
                        "Provider {:?} has no api_key and forward_client_auth is false (remote host {}).",
                        provider.name, provider.base_url
                    ),
                    Language::SimplifiedChinese => format!(
                        "渠道 {:?} 未配置 api_key 且未开启 forward_client_auth（远端地址 {}）。",
                        provider.name, provider.base_url
                    ),
                });
            }
            if let Some(ref res) = probe_result {
                if !res.reachable {
                    probe_failed = true;
                    warnings.push(match language {
                        Language::English => format!(
                            "Probe failed for provider {:?}: {}",
                            provider.name,
                            res.error.as_deref().unwrap_or("unreachable")
                        ),
                        Language::SimplifiedChinese => format!(
                            "渠道 {:?} 连通性探测失败：{}",
                            provider.name,
                            res.error.as_deref().unwrap_or("无法连接")
                        ),
                    });
                } else if matches!(res.status, Some(401 | 403)) {
                    probe_failed = true;
                    warnings.push(match language {
                        Language::English => format!(
                            "Provider {:?} returned HTTP {} (verify api_key or forward_client_auth).",
                            provider.name,
                            res.status.unwrap_or_default()
                        ),
                        Language::SimplifiedChinese => format!(
                            "渠道 {:?} 返回 HTTP {}（请检查 api_key 或 forward_client_auth 配置）。",
                            provider.name,
                            res.status.unwrap_or_default()
                        ),
                    });
                } else if res.status.is_some_and(|code| code >= 500) {
                    probe_failed = true;
                    warnings.push(match language {
                        Language::English => format!(
                            "Provider {:?} returned upstream server error HTTP {}.",
                            provider.name,
                            res.status.unwrap_or_default()
                        ),
                        Language::SimplifiedChinese => format!(
                            "渠道 {:?} 返回上游服务异常 HTTP {}。",
                            provider.name,
                            res.status.unwrap_or_default()
                        ),
                    });
                }
            }
            providers.push(ProviderCheck {
                name: provider.name.clone(),
                protocol: protocol_name(provider.protocol),
                base_url: provider.base_url.to_string(),
                auth_mode,
                extra_headers_count: provider.extra_headers.len(),
                model_map_count: provider.model_map.len(),
                tier: provider.tier,
                weight: provider.weight,
                probe: probe_result,
            });
        }
    }

    let report = DoctorReport {
        healthy: config_check.valid && !probe_failed,
        config: config_check,
        daemon: daemon_check,
        shell: shell_check,
        storage: storage_check,
        discovered_agents,
        providers,
        warnings,
    };

    if as_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", format_doctor_report(&report, probe, language));
    }
    Ok(())
}

async fn probe_provider(client: &reqwest::Client, provider: &Provider) -> ProbeResult {
    let (mut url, headers) = probe_request_parts(provider);
    let display_url = {
        url.set_query(None);
        url.to_string()
    };
    let started = Instant::now();
    match client.get(url).headers(headers).send().await {
        Ok(response) => {
            let status = response.status().as_u16();
            ProbeResult {
                url: display_url,
                reachable: true,
                ok: (200..300).contains(&status),
                status: Some(status),
                latency_ms: started.elapsed().as_millis() as u64,
                error: None,
            }
        }
        Err(error) => ProbeResult {
            url: display_url,
            reachable: false,
            ok: false,
            status: None,
            latency_ms: started.elapsed().as_millis() as u64,
            error: Some(sanitize_reqwest_error(error)),
        },
    }
}

fn sanitize_reqwest_error(error: reqwest::Error) -> String {
    if error.is_timeout() {
        "request timed out".into()
    } else if error.is_connect() {
        "connection refused or host unreachable".into()
    } else {
        error.without_url().to_string()
    }
}

fn is_local_host(url: &reqwest::Url) -> bool {
    url.host_str().is_some_and(|host| {
        host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1"
    })
}

const fn protocol_name(protocol: Protocol) -> &'static str {
    match protocol {
        Protocol::Anthropic => "anthropic",
        Protocol::OpenAi => "openai",
        Protocol::Gemini => "gemini",
    }
}

fn format_doctor_report(report: &DoctorReport, probed: bool, language: Language) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let status_badge = if report.healthy {
        language.text("OK", "正常")
    } else {
        language.text("ATTENTION", "需关注")
    };
    let _ = writeln!(
        out,
        "{} [{status_badge}]",
        language.text("Slim Doctor", "Slim 环境自检")
    );
    let _ = writeln!(out);

    // 1. Config
    let cfg_state = if report.config.valid {
        language.text("valid", "有效")
    } else if report.config.exists {
        language.text("invalid", "无效")
    } else {
        language.text("missing", "未创建")
    };
    let _ = writeln!(
        out,
        "{} {} ({cfg_state})",
        language.text("Config: ", "配置：  "),
        report.config.path
    );
    if let Some(ref listen) = report.config.listen {
        let comp = if report.config.compression_enabled.unwrap_or(false) {
            language.text("on", "开启")
        } else {
            language.text("off", "关闭")
        };
        let mut extras = vec![
            format!("listen={listen}"),
            format!("{}={comp}", language.text("compression", "压缩")),
        ];
        if report.config.skip_tools_count > 0 {
            extras.push(format!("skip_tools={}", report.config.skip_tools_count));
        }
        if let Some(daily) = report.config.budget_daily_usd {
            extras.push(format!("daily_budget=${daily:.2}"));
        }
        if let Some(session) = report.config.budget_session_usd {
            extras.push(format!("session_budget=${session:.2}"));
        }
        let _ = writeln!(out, "        {}", extras.join(" · "));
    } else if let Some(ref err) = report.config.error {
        let _ = writeln!(out, "        {err}");
    }

    // 2. Daemon
    if report.daemon.running {
        let _ = writeln!(
            out,
            "{} {} ({}, PID {})",
            language.text("Daemon: ", "后台：  "),
            language.text("running", "运行中"),
            report.daemon.listen.as_deref().unwrap_or("—"),
            report.daemon.pid.unwrap_or(0)
        );
    } else {
        let _ = writeln!(
            out,
            "{} {}",
            language.text("Daemon: ", "后台：  "),
            language.text("not running", "未运行")
        );
    }

    // 3. Shell integration
    let shell_state = if report.shell.installed {
        language.text("installed", "已安装")
    } else {
        language.text("not installed", "未安装")
    };
    let _ = writeln!(
        out,
        "{} {} ({shell_state})",
        language.text("Shell:  ", "终端：  "),
        report.shell.kind
    );

    // 4. Storage
    let _ = writeln!(
        out,
        "{} {} · db {} · blobs {} ({}) · cache {} ({})",
        language.text("Storage:", "存储：  "),
        report.storage.data_dir,
        format_bytes(report.storage.telemetry_db_bytes),
        report.storage.blobs_count,
        format_bytes(report.storage.blobs_bytes),
        report.storage.cache_count,
        format_bytes(report.storage.cache_bytes),
    );

    // 5. Providers
    if !report.providers.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "{} ({}):",
            language.text("Providers", "上游渠道"),
            report.providers.len()
        );
        for provider in &report.providers {
            let mut details = vec![
                provider.protocol.to_owned(),
                format!("tier={}", provider.tier),
                format!("auth={}", provider.auth_mode),
            ];
            if provider.extra_headers_count > 0 {
                details.push(format!("extra_headers={}", provider.extra_headers_count));
            }
            if provider.model_map_count > 0 {
                details.push(format!("model_map={}", provider.model_map_count));
            }
            let probe_tag = match &provider.probe {
                Some(res) if res.reachable => {
                    format!(
                        " · HTTP {} ({} ms)",
                        res.status.unwrap_or(0),
                        res.latency_ms
                    )
                }
                Some(res) => format!(
                    " · {} ({} ms: {})",
                    language.text("FAILED", "失败"),
                    res.latency_ms,
                    res.error.as_deref().unwrap_or("error")
                ),
                None => String::new(),
            };
            let _ = writeln!(
                out,
                "  - {} [{}] -> {}{probe_tag}",
                provider.name,
                details.join(", "),
                provider.base_url
            );
        }
        if !probed {
            let _ = writeln!(
                out,
                "  {}",
                language.text(
                    "(Tip: pass --probe to test live upstream connectivity)",
                    "（提示：加 --probe 参数可探测各上游实时连通性与延迟）"
                )
            );
        }
    }

    // 6. Discovered local Agent upstreams (read-only)
    let discovered_rows = [
        ("Anthropic", &report.discovered_agents.anthropic),
        ("OpenAI", &report.discovered_agents.openai),
        ("Gemini", &report.discovered_agents.gemini),
    ];
    let custom_discovered: Vec<_> = discovered_rows
        .into_iter()
        .filter(|(_, ch)| ch.source.is_some())
        .collect();
    if !custom_discovered.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "{}:",
            language.text(
                "Detected Agent upstream overrides (read-only)",
                "检测到的本机 Agent 上游配置（只读）"
            )
        );
        for (label, ch) in custom_discovered {
            let _ = writeln!(
                out,
                "  - {label}: {} ({})",
                ch.url,
                ch.source.as_deref().unwrap_or("")
            );
        }
    }

    // 7. Warnings
    if !report.warnings.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "{}:", language.text("Notes / Warnings", "提示与告警"));
        for warning in &report.warnings {
            let _ = writeln!(out, "  ! {warning}");
        }
    }

    out
}

#[derive(Clone, Serialize)]
struct BlobEntry {
    id: String,
    short_id: String,
    bytes: u64,
    modified_epoch: u64,
    age_seconds: u64,
    path: String,
    preview: String,
}

#[derive(Serialize)]
struct BlobListReport {
    directory: String,
    total_count: usize,
    total_bytes: u64,
    shown: usize,
    blobs: Vec<BlobEntry>,
}

pub fn run_blobs_list(
    data_dir: &Path,
    limit: usize,
    as_json: bool,
    language: Language,
) -> Result<()> {
    let dir = data_dir.join("blobs");
    let entries = collect_managed_blobs(&dir)?;
    let total_count = entries.len();
    let total_bytes: u64 = entries.iter().map(|entry| entry.bytes).sum();
    let shown_entries: Vec<BlobEntry> = entries.into_iter().take(limit).collect();

    if as_json {
        let report = BlobListReport {
            directory: dir.display().to_string(),
            total_count,
            total_bytes,
            shown: shown_entries.len(),
            blobs: shown_entries,
        };
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    if total_count == 0 {
        println!(
            "{} ({})",
            language.text(
                "No saved overflow blobs found.",
                "暂无已保存的原始输出快照。",
            ),
            dir.display()
        );
        return Ok(());
    }

    match language {
        Language::English => println!(
            "Blobs in {} ({total_count} total, {}, showing {}):",
            dir.display(),
            format_bytes(total_bytes),
            shown_entries.len()
        ),
        Language::SimplifiedChinese => println!(
            "快照目录 {}（共 {total_count} 个，{}，显示前 {} 个）：",
            dir.display(),
            format_bytes(total_bytes),
            shown_entries.len()
        ),
    }
    for entry in &shown_entries {
        println!(
            "  {}  {:>9}  {:>7}  {}",
            entry.short_id,
            format_bytes(entry.bytes),
            format_age(entry.age_seconds, language),
            entry.preview
        );
    }
    Ok(())
}

pub fn run_blobs_show(data_dir: &Path, raw_id: &str, language: Language) -> Result<()> {
    let normalized = raw_id.trim().strip_suffix(".txt").unwrap_or(raw_id.trim());
    let query = normalized.to_ascii_lowercase();
    if query.len() < 6 || query.len() > 64 || !query.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!(language.text(
            "Blob ID must be a 6 to 64 character hexadecimal hash or prefix.",
            "快照 ID 必须是 6 到 64 位十六进制哈希或前缀。",
        ));
    }

    let dir = data_dir.join("blobs");
    let entries = collect_managed_blobs(&dir)?;
    let matches: Vec<&BlobEntry> = entries
        .iter()
        .filter(|entry| entry.id.starts_with(&query))
        .collect();
    match matches.as_slice() {
        [] => bail!(
            "{} {query}",
            language.text("No blob found matching", "未找到匹配的快照")
        ),
        [only] => {
            let path = Path::new(&only.path);
            let _ = regular_file_metadata(path).context(language.text(
                "Refusing to read non-regular blob file",
                "拒绝读取非常规快照文件",
            ))?;
            let mut file = File::open(path).with_context(|| {
                format!(
                    "{} {}",
                    language.text("Could not open blob", "无法打开快照"),
                    path.display()
                )
            })?;
            let mut stdout = io::stdout().lock();
            io::copy(&mut file, &mut stdout)?;
            stdout.flush()?;
            Ok(())
        }
        many => {
            let candidates = many
                .iter()
                .take(5)
                .map(|entry| entry.short_id.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            bail!(
                "{} {query} ({candidates})",
                language.text(
                    "Ambiguous blob prefix; provide more characters:",
                    "快照前缀不唯一，请提供更多字符："
                )
            );
        }
    }
}

pub fn run_blobs_clean(
    data_dir: &Path,
    days: Option<u64>,
    all: bool,
    language: Language,
) -> Result<()> {
    if !all && days.is_none() {
        bail!(language.text(
            "Specify --days <N> or --all to clean saved blobs.",
            "请指定 --days <天数> 或 --all 以清理快照。",
        ));
    }
    let dir = data_dir.join("blobs");
    let entries = collect_managed_blobs(&dir)?;
    let min_age_secs = if all {
        0
    } else {
        days.unwrap_or(0).saturating_mul(86_400)
    };

    let mut removed_count = 0usize;
    let mut reclaimed_bytes = 0u64;
    for entry in entries {
        if all || entry.age_seconds >= min_age_secs {
            let path = Path::new(&entry.path);
            if regular_file_metadata(path).is_ok() && fs::remove_file(path).is_ok() {
                removed_count += 1;
                reclaimed_bytes = reclaimed_bytes.saturating_add(entry.bytes);
            }
        }
    }

    match language {
        Language::English => println!(
            "Removed {removed_count} blob(s), reclaimed {}.",
            format_bytes(reclaimed_bytes)
        ),
        Language::SimplifiedChinese => println!(
            "已清理 {removed_count} 个快照，释放 {}。",
            format_bytes(reclaimed_bytes)
        ),
    }
    Ok(())
}

fn managed_dir_stats(directory: &Path) -> (usize, u64) {
    let Ok(read_dir) = fs::read_dir(directory) else {
        return (0, 0);
    };
    let mut count = 0usize;
    let mut bytes = 0u64;
    for entry in read_dir.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !is_managed_blob_filename(name) {
            continue;
        }
        if let Ok(meta) = regular_file_metadata(&entry.path()) {
            count += 1;
            bytes = bytes.saturating_add(meta.len());
        }
    }
    (count, bytes)
}

fn collect_managed_blobs(directory: &Path) -> Result<Vec<BlobEntry>> {
    let read_dir = match fs::read_dir(directory) {
        Ok(dir) => dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let now = SystemTime::now();
    let mut entries = Vec::new();
    for item in read_dir.flatten() {
        let name = item.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !is_managed_blob_filename(name) {
            continue;
        }
        let path: PathBuf = item.path();
        let Ok(meta) = regular_file_metadata(&path) else {
            continue;
        };
        let modified = meta.modified().unwrap_or(UNIX_EPOCH);
        let modified_epoch = modified
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let age_seconds = now.duration_since(modified).unwrap_or_default().as_secs();
        let id = name.trim_end_matches(".txt").to_ascii_lowercase();
        let short_id = id[..12].to_owned();
        let preview = read_blob_preview(&path);
        entries.push(BlobEntry {
            id,
            short_id,
            bytes: meta.len(),
            modified_epoch,
            age_seconds,
            path: path.display().to_string(),
            preview,
        });
    }
    entries.sort_by(|a, b| {
        b.modified_epoch
            .cmp(&a.modified_epoch)
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok(entries)
}

fn read_blob_preview(path: &Path) -> String {
    let Ok(file) = File::open(path) else {
        return String::new();
    };
    let mut buf = Vec::new();
    let _ = file.take(PREVIEW_READ_BYTES).read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf);
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let cleaned: String = line
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .take(64)
        .collect();
    if line.chars().count() > 64 {
        format!("{cleaned}…")
    } else {
        cleaned
    }
}

fn is_managed_blob_filename(name: &str) -> bool {
    name.strip_suffix(".txt")
        .is_some_and(|key| key.len() == 64 && key.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

fn regular_file_metadata(path: &Path) -> io::Result<Metadata> {
    let metadata = fs::symlink_metadata(path)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "managed path must not be a reparse point",
            ));
        }
    }
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "managed path must be a regular file",
        ));
    }
    Ok(metadata)
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let value = bytes as f64;
    if value >= GIB {
        format!("{:.2} GiB", value / GIB)
    } else if value >= MIB {
        format!("{:.1} MiB", value / MIB)
    } else if value >= KIB {
        format!("{:.1} KiB", value / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn format_age(seconds: u64, language: Language) -> String {
    if seconds < 60 {
        match language {
            Language::English => format!("{seconds}s"),
            Language::SimplifiedChinese => format!("{seconds}秒前"),
        }
    } else if seconds < 3600 {
        let mins = seconds / 60;
        match language {
            Language::English => format!("{mins}m"),
            Language::SimplifiedChinese => format!("{mins}分前"),
        }
    } else if seconds < 86_400 {
        let hours = seconds / 3600;
        match language {
            Language::English => format!("{hours}h"),
            Language::SimplifiedChinese => format!("{hours}小时前"),
        }
    } else {
        let days = seconds / 86_400;
        match language {
            Language::English => format!("{days}d"),
            Language::SimplifiedChinese => format!("{days}天前"),
        }
    }
}
