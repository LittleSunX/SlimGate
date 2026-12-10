use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    io::Write,
    net::IpAddr,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use reqwest::Url;
use serde_json::{Map, Value, json};
use slim::config::Protocol;
use tempfile::TempPath;

pub const OFFICIAL_ANTHROPIC_URL: &str = "https://api.anthropic.com";
pub const OFFICIAL_OPENAI_URL: &str = "https://api.openai.com";
pub const OFFICIAL_GEMINI_URL: &str = "https://generativelanguage.googleapis.com";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiscoveredUpstreams {
    pub anthropic_url: String,
    pub anthropic_source: Option<String>,
    pub openai_url: String,
    pub openai_source: Option<String>,
    pub gemini_url: String,
    pub gemini_source: Option<String>,
    pub has_anthropic_key: bool,
    pub has_openai_key: bool,
    pub has_gemini_key: bool,
}

pub struct WrapLaunch {
    pub args: Vec<OsString>,
    pub env: Vec<(String, String)>,
    _temp_files: Vec<TempPath>,
}

pub fn discover_upstreams() -> DiscoveredUpstreams {
    let opencode = read_opencode_config();
    let opencode_for = |protocol: Protocol| {
        opencode.as_ref().and_then(|(path, config)| {
            config
                .first_for_protocol(protocol)
                .map(|url| (url.to_owned(), path.display().to_string()))
        })
    };

    let claude_url = claude_settings_path()
        .and_then(|path| fs::read_to_string(&path).ok().map(|raw| (path, raw)))
        .and_then(|(path, raw)| {
            extract_claude_base_url(&raw).map(|url| (url, path.display().to_string()))
        });
    let env_anthropic = ["ANTHROPIC_BASE_URL", "ANTHROPIC_API_BASE"]
        .into_iter()
        .find_map(|name| {
            env::var(name)
                .ok()
                .and_then(|raw| sanitize_upstream_url(&raw))
                .map(|url| (url, name.to_owned()))
        });
    let (anthropic_url, anthropic_source) = claude_url
        .or_else(|| opencode_for(Protocol::Anthropic))
        .or(env_anthropic)
        .filter(|(url, _)| !is_official_url(url, OFFICIAL_ANTHROPIC_URL))
        .map_or_else(
            || (OFFICIAL_ANTHROPIC_URL.to_owned(), None),
            |(url, source)| (url, Some(source)),
        );

    let codex_url = codex_config_path()
        .and_then(|path| fs::read_to_string(&path).ok().map(|raw| (path, raw)))
        .and_then(|(path, raw)| {
            extract_codex_upstream(&raw)
                .map(|upstream| (upstream.base_url, path.display().to_string()))
        });
    let aider_url = aider_config_path()
        .and_then(|path| fs::read_to_string(&path).ok().map(|raw| (path, raw)))
        .and_then(|(path, raw)| {
            extract_aider_base_url(&raw).map(|url| (url, path.display().to_string()))
        });
    let env_openai = ["OPENAI_BASE_URL", "OPENAI_API_BASE"]
        .into_iter()
        .find_map(|name| {
            env::var(name)
                .ok()
                .and_then(|raw| sanitize_upstream_url(&raw))
                .map(|url| (url, name.to_owned()))
        });
    let (openai_url, openai_source) = codex_url
        .or(aider_url)
        .or_else(|| opencode_for(Protocol::OpenAi))
        .or(env_openai)
        .filter(|(url, _)| !is_official_url(url, OFFICIAL_OPENAI_URL))
        .map_or_else(
            || (OFFICIAL_OPENAI_URL.to_owned(), None),
            |(url, source)| (url, Some(source)),
        );

    let env_gemini = [
        "GOOGLE_GEMINI_BASE_URL",
        "GEMINI_API_BASE",
        "GOOGLE_GENERATIVE_AI_BASE_URL",
    ]
    .into_iter()
    .find_map(|name| {
        env::var(name)
            .ok()
            .and_then(|raw| sanitize_upstream_url(&raw))
            .map(|url| (url, name.to_owned()))
    });
    let (gemini_url, gemini_source) = opencode_for(Protocol::Gemini)
        .or(env_gemini)
        .filter(|(url, _)| !is_official_gemini_url(url))
        .map_or_else(
            || (OFFICIAL_GEMINI_URL.to_owned(), None),
            |(url, source)| (url, Some(source)),
        );

    DiscoveredUpstreams {
        anthropic_url,
        anthropic_source,
        openai_url,
        openai_source,
        gemini_url,
        gemini_source,
        has_anthropic_key: has_env_value("ANTHROPIC_API_KEY"),
        has_openai_key: has_env_value("OPENAI_API_KEY"),
        has_gemini_key: has_env_value("GEMINI_API_KEY") || has_env_value("GOOGLE_API_KEY"),
    }
}

pub fn prepare_wrap_launch(
    program: &OsStr,
    args: &[OsString],
    base: &str,
    data_dir: &Path,
) -> Result<WrapLaunch> {
    let openai_base = format!("{base}/v1");
    let gemini_v1beta = format!("{base}/v1beta");
    let no_proxy = loopback_no_proxy(
        env::var("NO_PROXY")
            .ok()
            .or_else(|| env::var("no_proxy").ok())
            .as_deref(),
    );
    let mut env_vars = vec![
        ("ANTHROPIC_BASE_URL".into(), base.to_owned()),
        ("ANTHROPIC_API_BASE".into(), base.to_owned()),
        ("OPENAI_BASE_URL".into(), openai_base.clone()),
        ("OPENAI_API_BASE".into(), openai_base.clone()),
        ("GOOGLE_GEMINI_BASE_URL".into(), base.to_owned()),
        ("GEMINI_API_BASE".into(), base.to_owned()),
        ("GOOGLE_GENERATIVE_AI_BASE_URL".into(), gemini_v1beta),
        ("NO_PROXY".into(), no_proxy.clone()),
        ("no_proxy".into(), no_proxy),
    ];

    if is_agent_command(program, "claude") {
        let (launch_args, temp) = prepare_claude_args(args, base, data_dir)?;
        return Ok(WrapLaunch {
            args: launch_args,
            env: env_vars,
            _temp_files: temp.into_iter().collect(),
        });
    }

    if is_agent_command(program, "codex") {
        let codex_config = codex_config_path().and_then(|path| fs::read_to_string(path).ok());
        let launch_args = prepare_codex_args(args, &openai_base, codex_config.as_deref());
        return Ok(WrapLaunch {
            args: launch_args,
            env: env_vars,
            _temp_files: Vec::new(),
        });
    }

    if is_agent_command(program, "opencode")
        && should_inject_opencode_config(args)
        && !has_env_value("OPENCODE_CONFIG_CONTENT")
        && let Some((_, config)) = read_opencode_config()
        && let Some(content) = build_opencode_override_json(&config, base)
    {
        env_vars.push(("OPENCODE_CONFIG_CONTENT".into(), content));
    }

    Ok(WrapLaunch {
        args: args.to_vec(),
        env: env_vars,
        _temp_files: Vec::new(),
    })
}

fn is_agent_command(program: &OsStr, target: &str) -> bool {
    let Some(name) = Path::new(program).file_name().and_then(OsStr::to_str) else {
        return false;
    };
    let stem = name
        .rsplit_once('.')
        .filter(|(_, ext)| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "exe" | "cmd" | "bat" | "com"
            )
        })
        .map_or(name, |(stem, _)| stem);
    #[cfg(windows)]
    {
        stem.eq_ignore_ascii_case(target)
    }
    #[cfg(not(windows))]
    {
        stem == target
    }
}

fn has_env_value(name: &str) -> bool {
    env::var(name).is_ok_and(|value| !value.trim().is_empty())
}

fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        env::var_os("USERPROFILE")
            .filter(|v| !v.is_empty())
            .or_else(|| env::var_os("HOME").filter(|v| !v.is_empty()))
            .map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }
}

fn claude_settings_path() -> Option<PathBuf> {
    Some(home_dir()?.join(".claude").join("settings.json"))
}

fn codex_config_path() -> Option<PathBuf> {
    if let Some(codex_home) = env::var_os("CODEX_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(codex_home).join("config.toml"));
    }
    Some(home_dir()?.join(".codex").join("config.toml"))
}

fn aider_config_path() -> Option<PathBuf> {
    Some(home_dir()?.join(".aider.conf.yml"))
}

fn opencode_config_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(explicit) = env::var_os("OPENCODE_CONFIG").filter(|v| !v.is_empty()) {
        paths.push(PathBuf::from(explicit));
    }
    let mut dirs = Vec::new();
    if let Some(dir) = env::var_os("OPENCODE_CONFIG_DIR").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(dir));
    }
    if let Some(xdg) = env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(xdg).join("opencode"));
    }
    if let Some(home) = home_dir() {
        dirs.push(home.join(".config").join("opencode"));
    }
    #[cfg(windows)]
    if let Some(appdata) = env::var_os("APPDATA").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(appdata).join("opencode"));
    }
    for dir in dirs {
        for filename in ["opencode.jsonc", "opencode.json"] {
            let candidate = dir.join(filename);
            if !paths.contains(&candidate) {
                paths.push(candidate);
            }
        }
    }
    paths
}

fn read_opencode_config() -> Option<(PathBuf, OpenCodeConfig)> {
    for path in opencode_config_paths() {
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        if let Some(config) = extract_opencode_config(&raw)
            && !config.providers.is_empty()
        {
            return Some((path, config));
        }
    }
    None
}

fn is_official_url(url: &str, official: &str) -> bool {
    let normalized = url.trim_end_matches('/');
    normalized.eq_ignore_ascii_case(official)
        || normalized.eq_ignore_ascii_case(&format!("{official}/v1"))
}

fn is_official_gemini_url(url: &str) -> bool {
    let normalized = url.trim_end_matches('/');
    normalized.eq_ignore_ascii_case(OFFICIAL_GEMINI_URL)
        || normalized.eq_ignore_ascii_case(&format!("{OFFICIAL_GEMINI_URL}/v1beta"))
        || normalized.eq_ignore_ascii_case(&format!("{OFFICIAL_GEMINI_URL}/v1"))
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

fn extract_claude_base_url(content: &str) -> Option<String> {
    let parsed: Value = serde_json::from_str(content).ok()?;
    let raw = parsed
        .get("env")
        .and_then(|env| env.get("ANTHROPIC_BASE_URL"))
        .and_then(Value::as_str)?;
    sanitize_upstream_url(raw)
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct CodexUpstream {
    provider: Option<String>,
    base_url: String,
}

fn extract_codex_upstream(content: &str) -> Option<CodexUpstream> {
    let mut section = String::new();
    let mut active_provider: Option<String> = None;
    let mut top_base_url: Option<String> = None;
    let mut provider_urls: Vec<(String, String)> = Vec::new();

    for raw_line in content.lines() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if let Some(header) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            if !header.starts_with('[') {
                section = header.trim().to_owned();
            }
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let Some(parsed) = parse_toml_string(value.trim()) else {
            continue;
        };
        if section.is_empty() {
            if key == "model_provider" {
                active_provider = Some(parsed);
            } else if key == "openai_base_url" {
                top_base_url = Some(parsed);
            }
        } else if key == "base_url"
            && let Some(provider_name) = parse_codex_provider_section(&section)
        {
            provider_urls.push((provider_name, parsed));
        }
    }

    let target = active_provider.as_deref().unwrap_or("openai");
    if let Some((provider, raw)) = provider_urls.iter().find(|(name, _)| name == target)
        && let Some(base_url) = sanitize_upstream_url(raw)
    {
        return Some(CodexUpstream {
            provider: Some(provider.clone()),
            base_url,
        });
    }
    if let Some(raw) = top_base_url.as_deref()
        && let Some(base_url) = sanitize_upstream_url(raw)
    {
        return Some(CodexUpstream {
            provider: None,
            base_url,
        });
    }
    None
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (index, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_double => escaped = true,
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            '#' if !in_double && !in_single => return &line[..index],
            _ => {}
        }
    }
    line
}

fn parse_toml_string(value: &str) -> Option<String> {
    if let Some(inner) = value.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        serde_json::from_str::<String>(value)
            .ok()
            .or_else(|| Some(inner.to_owned()))
    } else {
        value
            .strip_prefix('\'')
            .and_then(|s| s.strip_suffix('\''))
            .map(str::to_owned)
    }
}

fn parse_codex_provider_section(section: &str) -> Option<String> {
    let rest = section.strip_prefix("model_providers.")?.trim();
    if rest.is_empty() {
        return None;
    }
    let name = parse_toml_string(rest).unwrap_or_else(|| rest.to_owned());
    (!name.is_empty() && !name.contains('.')).then_some(name)
}

fn extract_aider_base_url(content: &str) -> Option<String> {
    let parsed: yaml_serde::Value = yaml_serde::from_str(content).ok()?;
    let raw = parsed.get("openai-api-base")?.as_str()?;
    sanitize_upstream_url(raw)
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct OpenCodeProvider {
    id: String,
    protocol: Protocol,
    base_url: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct OpenCodeConfig {
    providers: Vec<OpenCodeProvider>,
}

impl OpenCodeConfig {
    fn first_for_protocol(&self, protocol: Protocol) -> Option<&str> {
        self.providers
            .iter()
            .find(|provider| provider.protocol == protocol)
            .map(|provider| provider.base_url.as_str())
    }
}

fn extract_opencode_config(content: &str) -> Option<OpenCodeConfig> {
    let stripped = strip_jsonc(content);
    let parsed: Value = serde_json::from_str(&stripped).ok()?;
    let active_provider = parsed
        .get("model")
        .and_then(Value::as_str)
        .and_then(|model| model.split_once('/'))
        .map(|(provider, _)| provider.trim().to_owned())
        .filter(|provider| !provider.is_empty());

    let providers_obj = parsed
        .get("provider")
        .or_else(|| parsed.get("providers"))
        .and_then(Value::as_object)?;

    let mut providers = Vec::new();
    for (id, entry) in providers_obj {
        let Some(raw_url) = entry
            .get("options")
            .and_then(|options| {
                options
                    .get("baseURL")
                    .or_else(|| options.get("baseUrl"))
                    .or_else(|| options.get("base_url"))
            })
            .or_else(|| {
                entry
                    .get("baseURL")
                    .or_else(|| entry.get("baseUrl"))
                    .or_else(|| entry.get("base_url"))
            })
            .and_then(Value::as_str)
        else {
            continue;
        };
        let Some(base_url) = sanitize_upstream_url(raw_url) else {
            continue;
        };
        let npm = entry.get("npm").and_then(Value::as_str);
        let protocol = classify_opencode_protocol(id, npm, &base_url);
        providers.push(OpenCodeProvider {
            id: id.clone(),
            protocol,
            base_url,
        });
    }

    if let Some(ref active) = active_provider
        && let Some(pos) = providers.iter().position(|p| p.id == *active)
    {
        let chosen = providers.remove(pos);
        providers.insert(0, chosen);
    }

    Some(OpenCodeConfig { providers })
}

fn classify_opencode_protocol(id: &str, npm: Option<&str>, base_url: &str) -> Protocol {
    if let Some(package) = npm {
        let lower = package.to_ascii_lowercase();
        if lower.contains("anthropic") {
            return Protocol::Anthropic;
        }
        if lower.contains("google") {
            return Protocol::Gemini;
        }
        if lower.contains("openai") {
            return Protocol::OpenAi;
        }
    }
    let id_lower = id.to_ascii_lowercase();
    let url_lower = base_url.to_ascii_lowercase();
    if id_lower == "anthropic" || url_lower.contains("/anthropic") {
        Protocol::Anthropic
    } else if matches!(id_lower.as_str(), "google" | "gemini" | "google-vertex")
        || (url_lower.contains("generativelanguage.googleapis.com")
            && !url_lower.contains("/openai"))
    {
        Protocol::Gemini
    } else {
        Protocol::OpenAi
    }
}

fn strip_jsonc(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut no_comments = Vec::with_capacity(bytes.len());
    let mut index = 0;
    let mut in_string = false;
    let mut escaped = false;

    while index < bytes.len() {
        let byte = bytes[index];
        if in_string {
            no_comments.push(byte);
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            index += 1;
            continue;
        }
        if byte == b'"' {
            in_string = true;
            no_comments.push(byte);
            index += 1;
            continue;
        }
        if byte == b'/' && index + 1 < bytes.len() && bytes[index + 1] == b'/' {
            index += 2;
            while index < bytes.len() && bytes[index] != b'\n' {
                index += 1;
            }
            continue;
        }
        if byte == b'/' && index + 1 < bytes.len() && bytes[index + 1] == b'*' {
            index += 2;
            while index + 1 < bytes.len() && !(bytes[index] == b'*' && bytes[index + 1] == b'/') {
                index += 1;
            }
            index = (index + 2).min(bytes.len());
            continue;
        }
        no_comments.push(byte);
        index += 1;
    }

    let mut cleaned = Vec::with_capacity(no_comments.len());
    in_string = false;
    escaped = false;
    for (idx, &byte) in no_comments.iter().enumerate() {
        if in_string {
            cleaned.push(byte);
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        if byte == b'"' {
            in_string = true;
            cleaned.push(byte);
            continue;
        }
        if byte == b',' {
            let next_non_ws = no_comments[idx + 1..]
                .iter()
                .find(|&&b| !b.is_ascii_whitespace());
            if matches!(next_non_ws, Some(b'}' | b']')) {
                continue;
            }
        }
        cleaned.push(byte);
    }
    String::from_utf8(cleaned).unwrap_or_else(|_| input.to_owned())
}

fn should_inject_opencode_config(args: &[OsString]) -> bool {
    if let Some(first) = args.first().and_then(|arg| arg.to_str())
        && matches!(
            first,
            "auth" | "completion" | "help" | "mcp" | "models" | "uninstall" | "upgrade"
        )
    {
        return false;
    }
    for arg in args {
        let Some(text) = arg.to_str() else { continue };
        if text == "--" {
            break;
        }
        if matches!(text, "-h" | "--help" | "-v" | "-V" | "--version") {
            return false;
        }
    }
    true
}

fn build_opencode_override_json(config: &OpenCodeConfig, base: &str) -> Option<String> {
    if config.providers.is_empty() {
        return None;
    }
    let mut providers = Map::new();
    for provider in &config.providers {
        let slim_url = match provider.protocol {
            Protocol::Anthropic | Protocol::OpenAi => format!("{base}/v1"),
            Protocol::Gemini => format!("{base}/v1beta"),
        };
        providers.insert(
            provider.id.clone(),
            json!({
                "options": {
                    "baseURL": slim_url
                }
            }),
        );
    }
    serde_json::to_string(&json!({ "provider": providers })).ok()
}

fn should_inject_claude_settings(args: &[OsString]) -> bool {
    if let Some(first) = args.first().and_then(|arg| arg.to_str())
        && matches!(
            first,
            "accept-program"
                | "agents"
                | "attach"
                | "auth"
                | "auto-mode"
                | "doctor"
                | "gateway"
                | "help"
                | "import"
                | "install"
                | "kill"
                | "logs"
                | "mcp"
                | "plugin"
                | "plugins"
                | "purge"
                | "respawn"
                | "rm"
                | "setup-token"
                | "stop"
                | "ultrareview"
                | "update"
                | "upgrade"
        )
    {
        return false;
    }
    for arg in args {
        let Some(text) = arg.to_str() else { continue };
        if text == "--" {
            break;
        }
        if matches!(text, "-h" | "--help" | "-v" | "--version") {
            return false;
        }
    }
    true
}

fn prepare_claude_args(
    args: &[OsString],
    base: &str,
    data_dir: &Path,
) -> Result<(Vec<OsString>, Option<TempPath>)> {
    if !should_inject_claude_settings(args) {
        return Ok((args.to_vec(), None));
    }
    let mut existing = None;
    for (index, arg) in args.iter().enumerate() {
        let Some(text) = arg.to_str() else { continue };
        if text == "--" {
            break;
        }
        if text == "--settings" {
            existing = args
                .get(index + 1)
                .map(|value| (index, true, value.as_os_str()));
            break;
        }
        if let Some(value) = text.strip_prefix("--settings=") {
            existing = Some((index, false, OsStr::new(value)));
            break;
        }
    }
    if let Some((index, separate, value)) = existing {
        let Some(mut settings) = load_settings_object(value) else {
            return Ok((args.to_vec(), None));
        };
        if !set_anthropic_base_url(&mut settings, base) {
            return Ok((args.to_vec(), None));
        }
        let temp = write_claude_settings(data_dir, &Value::Object(settings))?;
        let mut launch_args = args.to_vec();
        if separate {
            launch_args[index + 1] = temp.as_os_str().to_os_string();
        } else {
            let mut flag = OsString::from("--settings=");
            flag.push(temp.as_os_str());
            launch_args[index] = flag;
        }
        return Ok((launch_args, Some(temp)));
    }
    let settings = json!({
        "env": {
            "ANTHROPIC_BASE_URL": base,
        }
    });
    let temp = write_claude_settings(data_dir, &settings)?;
    let mut launch_args = Vec::with_capacity(args.len() + 2);
    launch_args.push(OsString::from("--settings"));
    launch_args.push(temp.as_os_str().to_os_string());
    launch_args.extend(args.iter().cloned());
    Ok((launch_args, Some(temp)))
}

fn load_settings_object(value: &OsStr) -> Option<Map<String, Value>> {
    if let Some(text) = value.to_str().map(str::trim)
        && text.starts_with('{')
    {
        return serde_json::from_str::<Value>(text)
            .ok()
            .and_then(|json| json.as_object().cloned());
    }
    let content = fs::read_to_string(Path::new(value)).ok()?;
    serde_json::from_str::<Value>(&content)
        .ok()
        .and_then(|json| json.as_object().cloned())
}

fn set_anthropic_base_url(settings: &mut Map<String, Value>, base: &str) -> bool {
    let env = settings
        .entry("env")
        .or_insert_with(|| Value::Object(Map::new()));
    let Some(env) = env.as_object_mut() else {
        return false;
    };
    env.insert("ANTHROPIC_BASE_URL".into(), Value::String(base.to_owned()));
    true
}

fn write_claude_settings(data_dir: &Path, settings: &Value) -> Result<TempPath> {
    let mut file = tempfile::Builder::new()
        .prefix("wrap-claude-")
        .suffix(".json")
        .tempfile_in(data_dir)
        .context("Could not create temporary Claude settings file")?;
    serde_json::to_writer(&mut file, settings)
        .context("Could not write temporary Claude settings")?;
    file.flush()
        .context("Could not flush temporary Claude settings")?;
    Ok(file.into_temp_path())
}

fn should_inject_codex_config(args: &[OsString]) -> bool {
    if let Some(first) = args.first().and_then(|arg| arg.to_str())
        && matches!(
            first,
            "app-server"
                | "cloud"
                | "completion"
                | "debug"
                | "features"
                | "help"
                | "login"
                | "logout"
                | "mcp"
                | "mcp-server"
                | "sandbox"
        )
    {
        return false;
    }
    let mut index = 0;
    while index < args.len() {
        let Some(text) = args[index].to_str() else {
            index += 1;
            continue;
        };
        if text == "--" {
            break;
        }
        if matches!(text, "-h" | "--help" | "-V" | "--version") {
            return false;
        }
        if text == "-c" || text == "--config" {
            if let Some(val) = args.get(index + 1).and_then(|v| v.to_str())
                && val.contains("base_url")
            {
                return false;
            }
            index += 2;
            continue;
        }
        if let Some(val) = text
            .strip_prefix("--config=")
            .or_else(|| text.strip_prefix("-c="))
            && val.contains("base_url")
        {
            return false;
        }
        index += 1;
    }
    true
}

fn prepare_codex_args(
    args: &[OsString],
    openai_base: &str,
    codex_config: Option<&str>,
) -> Vec<OsString> {
    if !should_inject_codex_config(args) {
        return args.to_vec();
    }
    let Some(upstream) = codex_config.and_then(extract_codex_upstream) else {
        return args.to_vec();
    };
    let Some(override_expr) = codex_base_url_override(&upstream, openai_base) else {
        return args.to_vec();
    };
    let mut launch_args = Vec::with_capacity(args.len() + 2);
    launch_args.push(OsString::from("-c"));
    launch_args.push(OsString::from(override_expr));
    launch_args.extend(args.iter().cloned());
    launch_args
}

fn codex_base_url_override(upstream: &CodexUpstream, openai_base: &str) -> Option<String> {
    match &upstream.provider {
        Some(provider) => {
            if !provider
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            {
                return None;
            }
            Some(format!(
                "model_providers.{provider}.base_url=\"{openai_base}\""
            ))
        }
        None => Some(format!("openai_base_url=\"{openai_base}\"")),
    }
}

pub fn loopback_no_proxy(existing: Option<&str>) -> String {
    let mut entries: Vec<String> = existing
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(str::to_owned)
        .collect();
    for host in ["127.0.0.1", "localhost"] {
        if !entries.iter().any(|entry| entry.eq_ignore_ascii_case(host)) {
            entries.push(host.into());
        }
    }
    entries.join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_claude_codex_and_aider_base_urls_and_skips_loopback() {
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

        let codex_toml = r#"
model = "deepseek-v4-pro"
model_provider = "deepseek" # inline comment

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1" # trailing comment
env_key = "DEEPSEEK_API_KEY"
"#;
        assert_eq!(
            extract_codex_upstream(codex_toml),
            Some(CodexUpstream {
                provider: Some("deepseek".into()),
                base_url: "https://api.deepseek.com/v1".into(),
            })
        );

        let aider_yml =
            "model: deepseek/deepseek-chat\nopenai-api-base: https://api.deepseek.com/v1\n";
        assert_eq!(
            extract_aider_base_url(aider_yml),
            Some("https://api.deepseek.com/v1".into())
        );
    }

    #[test]
    fn injects_and_merges_temporary_claude_settings_without_touching_user_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let base = "http://127.0.0.1:45678";

        let launch = prepare_wrap_launch(
            OsStr::new("claude.cmd"),
            &[OsString::from("-p"), OsString::from("hello")],
            base,
            dir.path(),
        )?;
        assert_eq!(launch.args.len(), 4);
        assert_eq!(launch.args[0], "--settings");
        let temp_path = PathBuf::from(&launch.args[1]);
        let written: Value = serde_json::from_str(&fs::read_to_string(&temp_path)?)?;
        assert_eq!(written["env"]["ANTHROPIC_BASE_URL"], base);
        assert!(
            launch
                .env
                .iter()
                .any(|(k, v)| k == "OPENAI_API_BASE" && v == "http://127.0.0.1:45678/v1")
        );
        drop(launch);
        assert!(!temp_path.exists());

        let user_settings = dir.path().join("custom.json");
        let original =
            r#"{"model":"opus","env":{"ANTHROPIC_BASE_URL":"https://old.example","FOO":"bar"}}"#;
        fs::write(&user_settings, original)?;
        let merged_launch = prepare_wrap_launch(
            OsStr::new("claude"),
            &[
                OsString::from("--settings"),
                user_settings.as_os_str().to_os_string(),
            ],
            base,
            dir.path(),
        )?;
        let merged: Value = serde_json::from_str(&fs::read_to_string(&merged_launch.args[1])?)?;
        assert_eq!(merged["model"], "opus");
        assert_eq!(merged["env"]["FOO"], "bar");
        assert_eq!(merged["env"]["ANTHROPIC_BASE_URL"], base);
        assert_eq!(fs::read_to_string(&user_settings)?, original);

        let skipped_help = prepare_wrap_launch(
            OsStr::new("claude"),
            &[OsString::from("--help")],
            base,
            dir.path(),
        )?;
        assert_eq!(skipped_help.args, vec![OsString::from("--help")]);

        let skipped_sub = prepare_wrap_launch(
            OsStr::new("claude"),
            &[OsString::from("mcp"), OsString::from("list")],
            base,
            dir.path(),
        )?;
        assert_eq!(
            skipped_sub.args,
            vec![OsString::from("mcp"), OsString::from("list")]
        );
        Ok(())
    }

    #[test]
    fn injects_codex_config_override_when_custom_provider_base_url_exists() {
        let codex_toml = r#"
model_provider = "deepseek"

[model_providers.deepseek]
base_url = "https://api.deepseek.com/v1"
"#;
        let args = prepare_codex_args(
            &[OsString::from("exec"), OsString::from("fix tests")],
            "http://127.0.0.1:45678/v1",
            Some(codex_toml),
        );
        assert_eq!(
            args,
            vec![
                OsString::from("-c"),
                OsString::from(r#"model_providers.deepseek.base_url="http://127.0.0.1:45678/v1""#),
                OsString::from("exec"),
                OsString::from("fix tests"),
            ]
        );

        let explicit_override = prepare_codex_args(
            &[
                OsString::from("-c"),
                OsString::from(r#"model_providers.deepseek.base_url="https://manual.example/v1""#),
            ],
            "http://127.0.0.1:45678/v1",
            Some(codex_toml),
        );
        assert_eq!(explicit_override.len(), 2);

        let login = prepare_codex_args(
            &[OsString::from("login")],
            "http://127.0.0.1:45678/v1",
            Some(codex_toml),
        );
        assert_eq!(login, vec![OsString::from("login")]);

        let no_config =
            prepare_codex_args(&[OsString::from("fix")], "http://127.0.0.1:45678/v1", None);
        assert_eq!(no_config, vec![OsString::from("fix")]);
    }

    #[test]
    fn extracts_opencode_jsonc_upstreams_and_builds_non_invasive_override() {
        let jsonc = r#"{
            // OpenCode supports JSONC comments and trailing commas
            "model": "deepseek/deepseek-v4-pro",
            "provider": {
                "anthropic": {
                    "npm": "@ai-sdk/anthropic",
                    "options": {
                        "baseURL": "https://relay.example.com/anthropic/",
                    },
                },
                "deepseek": {
                    "npm": "@ai-sdk/openai-compatible",
                    "options": {
                        "baseURL": "https://api.deepseek.com/v1",
                    },
                },
                /* Gemini native provider */
                "google": {
                    "npm": "@ai-sdk/google",
                    "options": {
                        "baseURL": "https://gemini-relay.example.com/v1beta",
                    },
                },
                "local-ignored": {
                    "options": {
                        "baseURL": "http://127.0.0.1:8787/v1",
                    },
                },
            },
        }"#;
        let parsed = extract_opencode_config(jsonc).expect("parse OpenCode JSONC");
        assert_eq!(parsed.providers[0].id, "deepseek");
        assert_eq!(
            parsed.first_for_protocol(Protocol::Anthropic),
            Some("https://relay.example.com/anthropic")
        );
        assert_eq!(
            parsed.first_for_protocol(Protocol::OpenAi),
            Some("https://api.deepseek.com/v1")
        );
        assert_eq!(
            parsed.first_for_protocol(Protocol::Gemini),
            Some("https://gemini-relay.example.com/v1beta")
        );
        assert!(parsed.providers.iter().all(|p| p.id != "local-ignored"));

        let override_str = build_opencode_override_json(&parsed, "http://127.0.0.1:45678").unwrap();
        let override_json: Value = serde_json::from_str(&override_str).unwrap();
        assert_eq!(
            override_json["provider"]["deepseek"]["options"]["baseURL"],
            "http://127.0.0.1:45678/v1"
        );
        assert_eq!(
            override_json["provider"]["anthropic"]["options"]["baseURL"],
            "http://127.0.0.1:45678/v1"
        );
        assert_eq!(
            override_json["provider"]["google"]["options"]["baseURL"],
            "http://127.0.0.1:45678/v1beta"
        );
        assert!(!should_inject_opencode_config(&[OsString::from("--help")]));
        assert!(!should_inject_opencode_config(&[OsString::from("auth")]));
        assert!(should_inject_opencode_config(&[OsString::from(".")]));
    }

    #[test]
    fn appends_loopback_hosts_to_no_proxy_without_duplicates() {
        assert_eq!(loopback_no_proxy(None), "127.0.0.1,localhost");
        assert_eq!(
            loopback_no_proxy(Some("internal.corp, 127.0.0.1")),
            "internal.corp,127.0.0.1,localhost"
        );
    }
}
