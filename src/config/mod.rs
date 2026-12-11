use std::{
    collections::{BTreeMap, HashSet},
    env, fmt, fs, io,
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    time::Duration,
};

use reqwest::{
    Url,
    header::{HeaderName, HeaderValue},
};
use serde::Deserialize;
use thiserror::Error;

#[derive(Clone, Debug)]
pub struct Config {
    pub server: Server,
    pub providers: Vec<Provider>,
    pub routes: Vec<Route>,
    pub compression: Compression,
    pub storage: Storage,
    pub budget: Budget,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum BudgetAction {
    #[default]
    Warn,
    FallbackTier,
    Block,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Budget {
    pub daily_usd: Option<f64>,
    pub session_usd: Option<f64>,
    pub action: BudgetAction,
    pub fallback_min_tier: u32,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            daily_usd: None,
            session_usd: None,
            action: BudgetAction::Warn,
            fallback_min_tier: 2,
        }
    }
}

impl Budget {
    fn validate(&self) -> Result<(), ConfigError> {
        for (name, value) in [
            ("budget.daily_usd", self.daily_usd),
            ("budget.session_usd", self.session_usd),
        ] {
            if let Some(limit) = value
                && (!limit.is_finite() || limit <= 0.0)
            {
                return Err(ConfigError::Invalid(format!(
                    "{name} must be a positive finite USD amount"
                )));
            }
        }
        if self.fallback_min_tier == 0 {
            return Err(ConfigError::Invalid(
                "budget.fallback_min_tier must be positive".into(),
            ));
        }
        Ok(())
    }

    pub fn is_enabled(&self) -> bool {
        self.daily_usd.is_some() || self.session_usd.is_some()
    }
}

#[derive(Clone, Debug)]
pub struct Server {
    pub listen: SocketAddr,
    pub first_byte_timeout: Duration,
}

pub const DEFAULT_COMPRESSION_MIN_CHARS: usize = 2_000;
pub const DEFAULT_STRUCTURED_MIN_CHARS: usize = 800;

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Compression {
    pub enabled: bool,
    pub min_chars: usize,
    pub structured_min_chars: usize,
    pub save_overflow_blobs: bool,
    pub rules: Vec<String>,
    pub skip_tools: Vec<String>,
}

impl Compression {
    pub fn effective_structured_min_chars(&self) -> usize {
        self.structured_min_chars.min(self.min_chars)
    }

    pub fn should_skip_tool(&self, tool_name: Option<&str>) -> bool {
        let Some(name) = tool_name.map(str::trim).filter(|n| !n.is_empty()) else {
            return false;
        };
        let lower = name.to_ascii_lowercase();
        let leaf = lower
            .rsplit_once("__")
            .or_else(|| lower.rsplit_once(':'))
            .or_else(|| lower.rsplit_once('/'))
            .map_or(lower.as_str(), |(_, tail)| tail);
        self.skip_tools.iter().any(|pattern| {
            let pat = pattern.trim().to_ascii_lowercase();
            if pat.is_empty() {
                return false;
            }
            if pat.contains("__") || pat.contains(':') || pat.contains('/') {
                glob_matches(&pat, &lower)
            } else {
                glob_matches(&pat, &lower) || glob_matches(&pat, leaf)
            }
        })
    }
}

impl Default for Compression {
    fn default() -> Self {
        Self {
            enabled: true,
            min_chars: DEFAULT_COMPRESSION_MIN_CHARS,
            structured_min_chars: DEFAULT_STRUCTURED_MIN_CHARS,
            save_overflow_blobs: true,
            rules: crate::compress::RULE_NAMES
                .iter()
                .map(|&name| name.into())
                .collect(),
            skip_tools: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Storage {
    pub blob_max_bytes: u64,
    pub blob_retention_days: u64,
    pub cache_max_bytes: u64,
    pub cache_retention_days: u64,
    pub telemetry_retention_days: u64,
    pub telemetry_max_rows: u64,
}

impl Default for Storage {
    fn default() -> Self {
        Self {
            blob_max_bytes: 1024 * 1024 * 1024,
            blob_retention_days: 30,
            cache_max_bytes: 128 * 1024 * 1024,
            cache_retention_days: 7,
            telemetry_retention_days: 30,
            telemetry_max_rows: 100_000,
        }
    }
}

impl Storage {
    fn validate(&self) -> Result<(), ConfigError> {
        for (name, value) in [
            ("blob_max_bytes", self.blob_max_bytes),
            ("blob_retention_days", self.blob_retention_days),
            ("cache_max_bytes", self.cache_max_bytes),
            ("cache_retention_days", self.cache_retention_days),
            ("telemetry_retention_days", self.telemetry_retention_days),
            ("telemetry_max_rows", self.telemetry_max_rows),
        ] {
            if value == 0 {
                return Err(ConfigError::Invalid(format!(
                    "storage.{name} must be positive"
                )));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq)]
pub enum Protocol {
    #[serde(rename = "anthropic")]
    Anthropic,
    #[serde(rename = "openai")]
    OpenAi,
    #[serde(rename = "gemini")]
    Gemini,
}

/// USD per million text tokens for this provider and model.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ModelPrice {
    pub input: f64,
    pub cached_input: f64,
    pub output: f64,
}

#[derive(Clone, PartialEq)]
pub struct Provider {
    pub name: String,
    pub protocol: Protocol,
    pub base_url: Url,
    pub append_v1: Option<bool>,
    pub api_key: Option<String>,
    pub forward_client_auth: bool,
    pub weight: u32,
    pub tier: u32,
    pub model_map: BTreeMap<String, String>,
    pub extra_headers: BTreeMap<String, String>,
    pub pricing: std::sync::Arc<BTreeMap<String, ModelPrice>>,
}

impl fmt::Debug for Provider {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_headers: BTreeMap<&str, &str> = self
            .extra_headers
            .keys()
            .map(|name| (name.as_str(), "[redacted]"))
            .collect();
        formatter
            .debug_struct("Provider")
            .field("name", &self.name)
            .field("protocol", &self.protocol)
            .field("base_url", &self.base_url)
            .field("append_v1", &self.append_v1)
            .field("api_key", &self.api_key.as_ref().map(|_| "[redacted]"))
            .field("forward_client_auth", &self.forward_client_auth)
            .field("weight", &self.weight)
            .field("tier", &self.tier)
            .field("model_map", &self.model_map)
            .field("extra_headers", &redacted_headers)
            .finish()
    }
}

/// Wildcard glob matcher supporting `*` anywhere in `pattern` without overlapping literal parts.
pub fn glob_matches(pattern: &str, text: &str) -> bool {
    let Some((prefix, rest)) = pattern.split_once('*') else {
        return text == pattern;
    };
    let Some(text) = text.strip_prefix(prefix) else {
        return false;
    };
    let Some((middle, suffix)) = rest.rsplit_once('*') else {
        return text.ends_with(rest);
    };
    let Some(mut remaining) = text.strip_suffix(suffix) else {
        return false;
    };
    for part in middle.split('*') {
        let Some(index) = remaining.find(part) else {
            return false;
        };
        remaining = &remaining[index + part.len()..];
    }
    true
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    pub match_model: String,
    pub providers: Vec<String>,
}

impl Route {
    pub fn matches(&self, model: &str) -> bool {
        glob_matches(&self.match_model, model)
    }
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("could not determine your home directory. Pass --config explicitly")]
    NoHomeDirectory,
    #[error("could not read configuration {}", .path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("invalid configuration YAML at line {line}, column {column}")]
    InvalidYamlLocation { line: usize, column: usize },
    #[error("invalid configuration YAML")]
    InvalidYaml,
    #[error("{0}")]
    Invalid(String),
}

impl Config {
    pub fn default_dir() -> Result<PathBuf, ConfigError> {
        env::home_dir()
            .filter(|home| !home.as_os_str().is_empty())
            .map(|home| home.join(".slim"))
            .ok_or(ConfigError::NoHomeDirectory)
    }

    pub fn default_path() -> Result<PathBuf, ConfigError> {
        Ok(Self::default_dir()?.join("config.yaml"))
    }

    pub fn load(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let path = path.as_ref();
        let yaml = fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_owned(),
            source,
        })?;
        Self::from_yaml(yaml.trim_start_matches('\u{feff}'))
    }

    pub fn from_yaml(yaml: &str) -> Result<Self, ConfigError> {
        Self::parse(yaml, |name| env::var(name).ok())
    }

    pub fn mixed_protocol_routes(&self) -> impl Iterator<Item = (usize, &Route)> {
        self.routes.iter().enumerate().filter_map(|(index, route)| {
            let mut protocols = route.providers.iter().filter_map(|name| {
                self.providers
                    .iter()
                    .find(|provider| provider.name == *name)
                    .map(|provider| provider.protocol)
            });
            let first = protocols.next()?;
            protocols
                .any(|protocol| protocol != first)
                .then_some((index + 1, route))
        })
    }

    fn parse(
        yaml: &str,
        mut env_value: impl FnMut(&str) -> Option<String>,
    ) -> Result<Self, ConfigError> {
        // YAML diagnostics can quote an offending scalar, including an API key.
        let raw: RawConfig = yaml_serde::from_str(yaml).map_err(|error| {
            error
                .location()
                .map_or(ConfigError::InvalidYaml, |location| {
                    ConfigError::InvalidYamlLocation {
                        line: location.line(),
                        column: location.column(),
                    }
                })
        })?;

        let server = Server {
            listen: raw
                .server
                .listen
                .unwrap_or_else(|| SocketAddr::from((Ipv4Addr::LOCALHOST, 8787))),
            first_byte_timeout: raw
                .server
                .first_byte_timeout
                .as_deref()
                .map(parse_duration)
                .transpose()?
                .unwrap_or(Duration::from_secs(15)),
        };

        if raw.providers.is_empty() {
            return Err(ConfigError::Invalid(
                "at least one provider is required".into(),
            ));
        }
        let mut names = HashSet::with_capacity(raw.providers.len());
        let mut providers = Vec::with_capacity(raw.providers.len());
        for provider in raw.providers {
            if !names.insert(provider.name.clone()) {
                return Err(ConfigError::Invalid(format!(
                    "duplicate provider {:?}",
                    provider.name
                )));
            }
            providers.push(provider.validate(&mut env_value)?);
        }

        let mut routes = Vec::with_capacity(raw.routes.len());
        for (index, route) in raw.routes.into_iter().enumerate() {
            routes.push(route.validate(index + 1, &names)?);
        }

        if raw.compression.min_chars == 0 {
            return Err(ConfigError::Invalid(
                "compression.min_chars must be positive".into(),
            ));
        }
        if raw.compression.structured_min_chars == 0 {
            return Err(ConfigError::Invalid(
                "compression.structured_min_chars must be positive".into(),
            ));
        }
        for rule in &raw.compression.rules {
            if !crate::compress::RULE_NAMES.contains(&rule.as_str()) {
                return Err(ConfigError::Invalid(format!(
                    "unknown compression rule {rule:?}"
                )));
            }
        }
        for pattern in &raw.compression.skip_tools {
            if pattern.trim().is_empty() {
                return Err(ConfigError::Invalid(
                    "compression.skip_tools patterns must be nonempty".into(),
                ));
            }
        }
        raw.storage.validate()?;
        raw.budget.validate()?;

        Ok(Self {
            server,
            providers,
            routes,
            compression: raw.compression,
            storage: raw.storage,
            budget: raw.budget,
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    #[serde(default)]
    server: RawServer,
    #[serde(default)]
    compression: Compression,
    #[serde(default)]
    storage: Storage,
    #[serde(default)]
    budget: Budget,
    providers: Vec<RawProvider>,
    #[serde(default)]
    routes: Vec<RawRoute>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawServer {
    listen: Option<SocketAddr>,
    first_byte_timeout: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProvider {
    name: String,
    protocol: Protocol,
    base_url: String,
    append_v1: Option<bool>,
    api_key: Option<String>,
    #[serde(default)]
    forward_client_auth: bool,
    #[serde(default = "default_weight_or_tier")]
    weight: u32,
    #[serde(default = "default_weight_or_tier")]
    tier: u32,
    #[serde(default)]
    model_map: BTreeMap<String, String>,
    #[serde(default)]
    extra_headers: BTreeMap<String, String>,
    #[serde(default)]
    pricing: BTreeMap<String, ModelPrice>,
}

fn default_weight_or_tier() -> u32 {
    1
}

impl RawProvider {
    fn validate(
        self,
        env_value: &mut impl FnMut(&str) -> Option<String>,
    ) -> Result<Provider, ConfigError> {
        let invalid =
            |reason: &str| ConfigError::Invalid(format!("provider {:?} {reason}", self.name));
        if self.name.is_empty() || self.name.trim() != self.name {
            return Err(invalid(
                "must have a nonempty name without surrounding whitespace",
            ));
        }
        if self.weight == 0 || self.tier == 0 {
            return Err(invalid("requires a positive weight and tier"));
        }
        if self.api_key.is_some() && self.forward_client_auth {
            return Err(invalid(
                "cannot set api_key and enable forward_client_auth together",
            ));
        }
        let invalid_url =
            || invalid("requires an HTTP(S) base_url without credentials, a query, or a fragment");
        let base_url = Url::parse(&self.base_url).map_err(|_| invalid_url())?;
        if !matches!(base_url.scheme(), "http" | "https")
            || base_url.host().is_none()
            || !base_url.username().is_empty()
            || base_url.password().is_some()
            || base_url.query().is_some()
            || base_url.fragment().is_some()
        {
            return Err(invalid_url());
        }
        if self
            .model_map
            .iter()
            .any(|(from, to)| from.trim().is_empty() || to.trim().is_empty())
        {
            return Err(invalid("requires nonempty model_map keys and values"));
        }

        for (model, price) in &self.pricing {
            if model.is_empty()
                || model.trim() != model
                || [price.input, price.cached_input, price.output]
                    .iter()
                    .any(|v| !v.is_finite() || *v < 0.0)
            {
                return Err(invalid(
                    "requires a model name and finite nonnegative pricing rates",
                ));
            }
        }
        let api_key = self
            .api_key
            .as_deref()
            .map(|template| {
                let key = expand_env_template(template, &self.name, "api_key", env_value)?;
                if key.trim().is_empty() || HeaderValue::from_str(&key).is_err() {
                    return Err(invalid(
                        "requires a nonempty api_key valid as an HTTP header value",
                    ));
                }
                Ok(key)
            })
            .transpose()?;

        let mut extra_headers = BTreeMap::new();
        let mut seen_headers = HashSet::new();
        for (name, template) in self.extra_headers {
            if name.is_empty() || name.trim() != name {
                return Err(invalid(
                    "requires nonempty extra_headers names without surrounding whitespace",
                ));
            }
            let parsed_name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
                invalid(&format!(
                    "has invalid HTTP header name {name:?} in extra_headers"
                ))
            })?;
            if is_forbidden_extra_header(parsed_name.as_str()) {
                return Err(invalid(&format!(
                    "cannot set hop-by-hop or framing header {name:?} in extra_headers"
                )));
            }
            if !seen_headers.insert(parsed_name.as_str().to_owned()) {
                return Err(invalid(&format!(
                    "sets duplicate header {name:?} in extra_headers"
                )));
            }
            let value = expand_env_template(
                &template,
                &self.name,
                &format!("extra_headers.{name}"),
                env_value,
            )?;
            if value.trim().is_empty() || HeaderValue::from_str(&value).is_err() {
                return Err(invalid(&format!(
                    "requires a nonempty valid HTTP header value for extra_headers.{name}"
                )));
            }
            extra_headers.insert(name, value);
        }

        Ok(Provider {
            name: self.name,
            protocol: self.protocol,
            base_url,
            append_v1: self.append_v1,
            api_key,
            forward_client_auth: self.forward_client_auth,
            weight: self.weight,
            tier: self.tier,
            model_map: self.model_map,
            extra_headers,
            pricing: self.pricing.into(),
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRoute {
    match_model: String,
    providers: Vec<String>,
    #[serde(default, rename = "strategy")]
    _strategy: Strategy,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Strategy {
    #[default]
    SwrrWithFallback,
}

impl RawRoute {
    fn validate(
        self,
        index: usize,
        provider_names: &HashSet<String>,
    ) -> Result<Route, ConfigError> {
        let invalid = |reason: &str| ConfigError::Invalid(format!("route {index} {reason}"));
        if self.match_model.trim().is_empty() {
            return Err(invalid("requires a nonempty match_model pattern"));
        }
        if self.providers.is_empty() {
            return Err(invalid("requires at least one provider"));
        }
        let mut seen = HashSet::new();
        for name in &self.providers {
            if !provider_names.contains(name) {
                return Err(invalid(&format!("references unknown provider {name:?}")));
            }
            if !seen.insert(name) {
                return Err(invalid(&format!("lists provider {name:?} more than once")));
            }
        }
        Ok(Route {
            match_model: self.match_model,
            providers: self.providers,
        })
    }
}

fn parse_duration(value: &str) -> Result<Duration, ConfigError> {
    let invalid = || {
        ConfigError::Invalid(
            "server.first_byte_timeout requires a positive duration with an ms, s, m, or h suffix"
                .into(),
        )
    };
    let value = value.trim();
    let suffix = value.trim_start_matches(|character: char| character.is_ascii_digit());
    let milliseconds: u64 = match suffix {
        "ms" => 1,
        "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        _ => return Err(invalid()),
    };
    let amount = value[..value.len() - suffix.len()]
        .parse::<u64>()
        .map_err(|_| invalid())?;
    amount
        .checked_mul(milliseconds)
        .filter(|amount| *amount != 0)
        .map(Duration::from_millis)
        .ok_or_else(invalid)
}

fn is_forbidden_extra_header(lower_name: &str) -> bool {
    matches!(
        lower_name,
        "host"
            | "content-length"
            | "transfer-encoding"
            | "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "proxy-connection"
            | "te"
            | "trailer"
            | "upgrade"
    )
}

fn expand_env_template(
    template: &str,
    provider: &str,
    field: &str,
    env_value: &mut impl FnMut(&str) -> Option<String>,
) -> Result<String, ConfigError> {
    let invalid = || {
        ConfigError::Invalid(format!(
            "provider {provider:?} has an invalid {field} environment placeholder"
        ))
    };
    let mut expanded = String::with_capacity(template.len());
    let mut remaining = template;
    while let Some((prefix, placeholder)) = remaining.split_once("${") {
        expanded.push_str(prefix);
        let (name, suffix) = placeholder.split_once('}').ok_or_else(invalid)?;
        let mut characters = name.chars();
        if !characters
            .next()
            .is_some_and(|character| character.is_ascii_alphabetic() || character == '_')
            || !characters.all(|character| character.is_ascii_alphanumeric() || character == '_')
        {
            return Err(invalid());
        }
        let value = env_value(name).filter(|value| !value.trim().is_empty()).ok_or_else(|| {
            ConfigError::Invalid(format!("provider {provider:?} requires environment variable {name} to be set to a nonempty value"))
        })?;
        expanded.push_str(&value);
        remaining = suffix;
    }
    expanded.push_str(remaining);
    Ok(expanded)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_deepseek_sample_and_rejects_invalid_tariffs() {
        let sample = include_str!("../../config.deepseek.yaml")
            .replace("${DEEPSEEK_API_KEY}", "example-key");
        let config = Config::from_yaml(&sample).unwrap();
        assert_eq!(
            config.providers[0].pricing["deepseek-flash"].cached_input,
            0.006
        );
        for value in ["-1", ".nan", ".inf"] {
            assert!(Config::from_yaml(&sample.replace("0.006", value)).is_err());
        }
    }

    #[test]
    fn reports_mixed_protocol_routes_and_validates_storage_budgets() {
        let yaml = "providers:\n  - { name: first, protocol: anthropic, base_url: 'http://localhost:8001' }\n  - { name: second, protocol: openai, base_url: 'http://localhost:8002', append_v1: false }\nroutes:\n  - { match_model: '*', providers: [first, second] }\n";
        let config = Config::from_yaml(yaml).unwrap();
        assert_eq!(
            config
                .mixed_protocol_routes()
                .map(|(index, _)| index)
                .collect::<Vec<_>>(),
            [1]
        );
        assert_eq!(config.providers[1].append_v1, Some(false));
        assert!(
            Config::from_yaml(&format!("{yaml}storage: {{blob_max_bytes: 0}}\n"))
                .unwrap_err()
                .to_string()
                .contains("storage.blob_max_bytes")
        );
        assert!(
            Config::from_yaml(&format!("{yaml}compression: {{structured_min_chars: 0}}\n"))
                .unwrap_err()
                .to_string()
                .contains("compression.structured_min_chars")
        );
        let budgeted = Config::from_yaml(&format!(
            "{yaml}budget: {{daily_usd: 15.0, session_usd: 2.5, action: fallback_tier, fallback_min_tier: 2}}\n"
        ))
        .unwrap();
        assert_eq!(budgeted.budget.daily_usd, Some(15.0));
        assert_eq!(budgeted.budget.session_usd, Some(2.5));
        assert_eq!(budgeted.budget.action, BudgetAction::FallbackTier);
        assert_eq!(budgeted.budget.fallback_min_tier, 2);
        assert!(
            Config::from_yaml(&format!("{yaml}budget: {{daily_usd: 0}}\n"))
                .unwrap_err()
                .to_string()
                .contains("budget.daily_usd")
        );
        assert!(
            Config::from_yaml(&format!("{yaml}budget: {{fallback_min_tier: 0}}\n"))
                .unwrap_err()
                .to_string()
                .contains("budget.fallback_min_tier")
        );
    }

    const MINIMAL_YAML: &str =
        "providers:\n  - name: local\n    protocol: openai\n    base_url: http://127.0.0.1:11434\n";

    #[test]
    fn loads_defaults_and_an_optional_key() {
        let config = Config::from_yaml(MINIMAL_YAML).unwrap();
        assert_eq!(config.server.listen, "127.0.0.1:8787".parse().unwrap());
        assert_eq!(config.server.first_byte_timeout, Duration::from_secs(15));
        assert_eq!(config.providers[0].weight, 1);
        assert_eq!(config.providers[0].tier, 1);
        assert!(config.providers[0].api_key.is_none());
        assert!(!config.providers[0].forward_client_auth);
        assert!(config.routes.is_empty());
    }

    #[test]
    fn loads_the_example_and_redacts_resolved_keys_in_debug_output() {
        let config = Config::parse(include_str!("../../config.example.yaml"), |name| {
            (name == "ANTHROPIC_API_KEY").then(|| "example-secret".into())
        })
        .unwrap();
        assert_eq!(
            config.providers[0].api_key.as_deref(),
            Some("example-secret")
        );
        assert!(config.routes[0].matches("claude-sonnet"));
        assert!(!format!("{config:?}").contains("example-secret"));
    }

    #[test]
    fn rejects_missing_key_and_invalid_route_reference() {
        let yaml = format!("{MINIMAL_YAML}    api_key: '${{SLIM_TEST_KEY}}'\n");
        let error = Config::parse(&yaml, |_| None).unwrap_err();
        assert!(error.to_string().contains("SLIM_TEST_KEY"));
        let yaml =
            format!("{MINIMAL_YAML}routes:\n  - {{ match_model: '*', providers: [missing] }}\n");
        let error = Config::from_yaml(&yaml).unwrap_err();
        assert!(error.to_string().contains("unknown provider"));
    }

    #[test]
    fn matches_globs_without_overlapping_literal_parts() {
        let route = Route {
            match_model: "a*β*b".into(),
            providers: Vec::new(),
        };
        assert!(route.matches("aaβbb"));
        assert!(route.matches("aβb"));
        assert!(!route.matches("aβbbx"));
        assert!(!route.matches("axyb"));
        let route = Route {
            match_model: "abc*abc".into(),
            providers: Vec::new(),
        };
        assert!(!route.matches("abc"));
        assert!(route.matches("abcabc"));
        let config = Config::from_yaml(
            "providers:\n  - { name: g, protocol: gemini, base_url: 'https://generativelanguage.googleapis.com' }\nroutes:\n  - { match_model: 'gemini-*', providers: [g] }\n",
        )
        .unwrap();
        assert_eq!(config.providers[0].protocol, Protocol::Gemini);
        assert!(config.routes[0].matches("gemini-2.5-pro"));
    }

    #[test]
    fn parses_positive_durations_without_overflow() {
        assert_eq!(parse_duration("50ms").unwrap(), Duration::from_millis(50));
        assert_eq!(parse_duration("2m").unwrap(), Duration::from_secs(120));
        assert!(parse_duration("0s").is_err());
        assert!(parse_duration("3000000000000000000h").is_err());
    }

    #[test]
    fn validates_and_redacts_provider_extra_headers() {
        let yaml = format!(
            "{MINIMAL_YAML}    extra_headers:\n      HTTP-Referer: 'https://slim.local'\n      X-Custom-Token: 'Bearer ${{CUSTOM_TOKEN}}'\n"
        );
        let config = Config::parse(&yaml, |name| {
            (name == "CUSTOM_TOKEN").then(|| "top-secret-header-val".into())
        })
        .unwrap();
        assert_eq!(
            config.providers[0]
                .extra_headers
                .get("HTTP-Referer")
                .map(String::as_str),
            Some("https://slim.local")
        );
        assert_eq!(
            config.providers[0]
                .extra_headers
                .get("X-Custom-Token")
                .map(String::as_str),
            Some("Bearer top-secret-header-val")
        );
        let debug = format!("{config:?}");
        assert!(debug.contains("X-Custom-Token"));
        assert!(!debug.contains("top-secret-header-val"));

        for bad in [
            "    extra_headers:\n      Host: 'evil.example'\n",
            "    extra_headers:\n      Content-Length: '12'\n",
            "    extra_headers:\n      X-Title: 'a'\n      x-title: 'b'\n",
            "    extra_headers:\n      'Bad Header': 'value'\n",
            "    extra_headers:\n      X-Missing: '${MISSING_ENV_VAR}'\n",
        ] {
            let err = Config::parse(&format!("{MINIMAL_YAML}{bad}"), |_| None).unwrap_err();
            assert!(!err.to_string().is_empty());
        }

        let skip_cfg = Config::from_yaml(&format!(
            "{MINIMAL_YAML}compression:\n  skip_tools: ['Read', 'mcp__db__*']\n"
        ))
        .unwrap();
        assert!(skip_cfg.compression.should_skip_tool(Some("Read")));
        assert!(skip_cfg.compression.should_skip_tool(Some("builtin:read")));
        assert!(
            skip_cfg
                .compression
                .should_skip_tool(Some("mcp__db__query"))
        );
        assert!(!skip_cfg.compression.should_skip_tool(Some("Bash")));
        assert!(
            Config::from_yaml(&format!(
                "{MINIMAL_YAML}compression:\n  skip_tools: ['  ']\n"
            ))
            .unwrap_err()
            .to_string()
            .contains("skip_tools")
        );
    }
}
