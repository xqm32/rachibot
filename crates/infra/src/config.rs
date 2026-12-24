//! Application configuration loaded from environment variables.
//!
//! Fields are grouped by domain (`server`, `providers`, `s3`, `logs_s3`,
//! `telegram`, `discord`, `memos`, `integrations`), and sensitive credentials are wrapped
//! in [`Secret`] so accidental `{cfg:?}` logging never leaks key material and drop zeroizes memory.

use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use serde::Serialize;
use zeroize::Zeroizing;

/// Redacted, zeroized heap string for API keys, bearer tokens, and webhook secrets.
///
/// `Debug` always prints `"[REDACTED]"` regardless of contents.
/// `PartialEq` is intentionally omitted to prevent accidental non-constant-time comparisons.
#[derive(Clone)]
pub struct Secret(Zeroizing<Box<str>>);

impl Default for Secret {
    fn default() -> Self {
        Self(Zeroizing::new(Box::from("")))
    }
}

impl Secret {
    /// Creates a [`Secret`] from any string value, zeroizing the temporary buffer on drop.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        let tmp = Zeroizing::new(value.into());
        Self(Zeroizing::new(Box::from(tmp.as_str())))
    }

    /// Exposes the underlying secret string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns `true` when no secret value is configured.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl From<&str> for Secret {
    fn from(value: &str) -> Self {
        Self(Zeroizing::new(Box::from(value)))
    }
}

impl From<String> for Secret {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("\"[REDACTED]\"")
    }
}

/// Redacted, zeroized fixed-size byte array for derived cryptographic keys.
///
/// `Debug` always prints `"[REDACTED]"`; `PartialEq` is omitted to avoid accidental
/// non-constant-time comparisons.
#[derive(Clone)]
pub struct SecretBytes<const N: usize>(Zeroizing<[u8; N]>);

impl<const N: usize> SecretBytes<N> {
    /// Wraps raw key bytes in a zeroizing, redacted container.
    #[must_use]
    pub fn new(bytes: [u8; N]) -> Self {
        Self(Zeroizing::new(bytes))
    }

    /// Exposes the underlying secret byte slice.
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        self.0.as_slice()
    }
}

impl<const N: usize> fmt::Debug for SecretBytes<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("\"[REDACTED]\"")
    }
}

/// Derived graceful-shutdown budgets so sub-tasks finish before outer drain deadlines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShutdownBudget {
    pub http_drain: Duration,
    pub task_drain: Duration,
    pub memo_patch: Duration,
    pub gateway_close: Duration,
    pub db_checkpoint: Duration,
    pub otel_flush: Duration,
}

/// Output format for structured `tracing_subscriber` logs (`LOG_FORMAT`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LogFormat {
    #[default]
    Auto,
    Pretty,
    Json,
}

impl LogFormat {
    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "pretty" | "compact" | "text" => Some(Self::Pretty),
            "json" => Some(Self::Json),
            _ => None,
        }
    }
}

/// HTTP server, telemetry, and runtime tuning configuration.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub port: u16,
    pub bind_addr: Option<String>,
    pub log_level: String,
    pub log_format: LogFormat,
    pub tokio_worker_threads: usize,
    pub rate_limit_per_min: u32,
    pub api_token: Secret,
    pub otel_enabled: bool,
    pub otel_service_name: String,
    pub otel_service_version: String,
    pub admin_user_ids: Vec<String>,
    pub railway_draining_secs: Option<u64>,
    pub shutdown_timeout_secs: u64,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            port: 3000,
            bind_addr: None,
            log_level: "info".to_string(),
            log_format: LogFormat::Auto,
            tokio_worker_threads: 0,
            rate_limit_per_min: 0,
            api_token: Secret::default(),
            otel_enabled: false,
            otel_service_name: "rachibot".to_string(),
            otel_service_version: env!("CARGO_PKG_VERSION").to_string(),
            admin_user_ids: Vec::new(),
            railway_draining_secs: None,
            shutdown_timeout_secs: 8,
        }
    }
}

impl ServerConfig {
    /// Returns `true` when `user_id` is configured in `ADMIN_USER_IDS`.
    #[must_use]
    pub fn is_admin(&self, user_id: &str) -> bool {
        let trimmed = user_id.trim();
        !trimmed.is_empty() && self.admin_user_ids.iter().any(|id| id == trimmed)
    }

    /// Returns `(http_drain_budget, is_railway_zero_drain)` honoring Railway's draining env var.
    #[must_use]
    pub const fn effective_shutdown_budget(&self) -> (Duration, bool) {
        match self.railway_draining_secs {
            Some(0) => (Duration::ZERO, true),
            Some(secs) => (Duration::from_secs(secs), false),
            None => (Duration::from_secs(self.shutdown_timeout_secs), false),
        }
    }

    /// Computes consistent sub-budgets so memo `PATCH` requests and gateway close frames finish inside
    /// `task_drain` and before DB checkpointing.
    #[must_use]
    pub fn shutdown_budget(&self) -> ShutdownBudget {
        let (total_drain, is_zero_drain) = self.effective_shutdown_budget();
        if is_zero_drain {
            return ShutdownBudget {
                http_drain: Duration::ZERO,
                task_drain: Duration::from_millis(1500),
                memo_patch: Duration::from_millis(1200),
                gateway_close: Duration::from_millis(1200),
                db_checkpoint: Duration::from_secs(1),
                otel_flush: Duration::from_secs(1),
            };
        }
        let db_checkpoint = Duration::from_secs(1).min(total_drain / 2);
        let after_db = total_drain.saturating_sub(db_checkpoint);
        let otel_flush = if self.otel_enabled {
            Duration::from_millis(1500).min(after_db / 4)
        } else {
            Duration::ZERO
        };
        let after_otel = after_db.saturating_sub(otel_flush);
        let task_drain = Duration::from_secs(2).min(after_otel);
        let http_drain = after_otel.saturating_sub(task_drain);
        let memo_patch = Duration::from_millis(1200).min(task_drain);
        let gateway_close = Duration::from_millis(1500).min(task_drain);
        ShutdownBudget {
            http_drain,
            task_drain,
            memo_patch,
            gateway_close,
            db_checkpoint,
            otel_flush,
        }
    }
}

/// Default `OpenCode` per-task timeout (1 hour).
pub const DEFAULT_OPENCODE_TIMEOUT_SECS: u64 = 3600;
const MIN_OPENCODE_TIMEOUT_SECS: u64 = 10;
const MAX_OPENCODE_TIMEOUT_SECS: u64 = 86_400;

/// AI provider endpoints and credentials.
#[derive(Debug, Clone, Default)]
pub struct ProvidersConfig {
    pub google_api_key: Secret,
    pub google_genai_api_version: String,
    pub gemini_base_url: String,
    pub openrouter_api_key: Secret,
    pub openrouter_base_url: String,
    pub opencode_url: String,
    pub opencode_server_password: Secret,
    pub opencode_timeout_secs: u64,
    pub deepseek_api_key: Secret,
    pub deepseek_base_url: String,
}

impl ProvidersConfig {
    /// Effective per-task timeout for `OpenCode` requests (defaults to 1 hour).
    #[must_use]
    pub const fn opencode_timeout(&self) -> Duration {
        let secs = if self.opencode_timeout_secs == 0 {
            DEFAULT_OPENCODE_TIMEOUT_SECS
        } else if self.opencode_timeout_secs < MIN_OPENCODE_TIMEOUT_SECS {
            MIN_OPENCODE_TIMEOUT_SECS
        } else if self.opencode_timeout_secs > MAX_OPENCODE_TIMEOUT_SECS {
            MAX_OPENCODE_TIMEOUT_SECS
        } else {
            self.opencode_timeout_secs
        };
        Duration::from_secs(secs)
    }
}

/// S3-compatible object storage configuration.
#[derive(Debug, Clone)]
pub struct S3Config {
    pub access_key_id: String,
    pub secret_access_key: Secret,
    pub bucket: String,
    pub endpoint: String,
    pub region: String,
    pub force_path_style: Option<bool>,
}

impl Default for S3Config {
    fn default() -> Self {
        Self {
            access_key_id: String::new(),
            secret_access_key: Secret::default(),
            bucket: String::new(),
            endpoint: String::new(),
            region: "auto".to_string(),
            force_path_style: None,
        }
    }
}

impl S3Config {
    /// Returns `true` when access key, secret key, and bucket are all present.
    #[must_use]
    pub fn configured(&self) -> bool {
        !self.access_key_id.is_empty()
            && !self.secret_access_key.is_empty()
            && !self.bucket.is_empty()
    }
}

/// Telegram bot token and webhook verification secret.
#[derive(Debug, Clone, Default)]
pub struct TelegramConfig {
    pub bot_token: Secret,
    pub webhook_secret: Secret,
}

impl TelegramConfig {
    /// Returns `true` when a bot token is configured.
    #[must_use]
    pub fn configured(&self) -> bool {
        !self.bot_token.is_empty()
    }
}

/// Discord bot token for Gateway WebSocket and REST delivery.
#[derive(Debug, Clone, Default)]
pub struct DiscordConfig {
    pub bot_token: Secret,
}

impl DiscordConfig {
    /// Returns `true` when a Discord bot token is configured.
    #[must_use]
    pub fn configured(&self) -> bool {
        !self.bot_token.is_empty()
    }
}

/// Memos note-taking service integration.
#[derive(Debug, Clone, Default)]
pub struct MemosConfig {
    pub url: String,
    pub token: Secret,
}

impl MemosConfig {
    /// Returns `true` when both `url` and `token` are configured.
    #[must_use]
    pub fn configured(&self) -> bool {
        !self.url.is_empty() && !self.token.is_empty()
    }
}

/// External tool and cloud integrations.
#[derive(Debug, Clone, Default)]
pub struct IntegrationsConfig {
    pub fuzzy_match_url: String,
    pub cer: String,
    pub github_token: Secret,
    pub lol_api_token: Secret,
    pub aliyun_access_key_id: String,
    pub aliyun_access_key_secret: Secret,
    pub aliyun_security_token: Secret,
}

impl IntegrationsConfig {
    /// Returns `true` when Alibaba Cloud `AccessKey` credentials are present.
    #[must_use]
    pub fn aliyun_configured(&self) -> bool {
        !self.aliyun_access_key_id.is_empty() && !self.aliyun_access_key_secret.is_empty()
    }
}

/// Booleans summarizing which optional integrations are active for startup logs
/// and `rachibot doctor`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CapabilitySummary {
    pub gemini: bool,
    pub openrouter: bool,
    pub opencode: bool,
    pub deepseek: bool,
    pub s3: bool,
    pub logs_s3: bool,
    pub telegram: bool,
    pub discord: bool,
    pub memos: bool,
    pub fuzzy_match: bool,
    pub cer: bool,
    pub aliyun: bool,
    pub api_auth: bool,
    pub otel: bool,
}

impl fmt::Display for CapabilitySummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "gemini={} openrouter={} opencode={} deepseek={} s3={} logs_s3={} telegram={} discord={} memos={} fuzzy_match={} cer={} aliyun={} api_auth={} otel={}",
            self.gemini,
            self.openrouter,
            self.opencode,
            self.deepseek,
            self.s3,
            self.logs_s3,
            self.telegram,
            self.discord,
            self.memos,
            self.fuzzy_match,
            self.cer,
            self.aliyun,
            self.api_auth,
            self.otel
        )
    }
}

/// Parsed application configuration grouped by subsystem.
#[derive(Debug, Clone)]
pub struct Config {
    pub server: ServerConfig,
    pub db_path: PathBuf,
    pub s3: S3Config,
    pub logs_s3: S3Config,
    pub providers: ProvidersConfig,
    pub telegram: TelegramConfig,
    pub discord: DiscordConfig,
    pub memos: MemosConfig,
    pub integrations: IntegrationsConfig,
    pub warnings: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            server: ServerConfig::default(),
            db_path: PathBuf::from("./data/rachibot.db"),
            s3: S3Config::default(),
            logs_s3: S3Config::default(),
            providers: ProvidersConfig::default(),
            telegram: TelegramConfig::default(),
            discord: DiscordConfig::default(),
            memos: MemosConfig::default(),
            integrations: IntegrationsConfig::default(),
            warnings: Vec::new(),
        }
    }
}

fn parse_opt_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

struct Env<'a, F> {
    lookup: &'a F,
    warnings: Vec<String>,
}

impl<F: Fn(&str) -> Option<String>> Env<'_, F> {
    fn get(&self, key: &str) -> String {
        (self.lookup)(key).map_or_default(|v| v.trim().to_string())
    }

    fn opt(&self, key: &str) -> Option<String> {
        let v = self.get(key);
        (!v.is_empty()).then_some(v)
    }

    fn first(&self, keys: &[&str]) -> String {
        for k in keys {
            let v = self.get(k);
            if !v.is_empty() {
                return v;
            }
        }
        String::new()
    }

    fn url(&self, key: &str) -> String {
        self.get(key).trim_end_matches('/').to_string()
    }

    fn first_url(&self, keys: &[&str]) -> String {
        self.first(keys).trim_end_matches('/').to_string()
    }

    fn secret(&self, key: &str) -> Secret {
        Secret::new(self.get(key))
    }

    fn parse_or<T: std::str::FromStr>(&mut self, key: &str, default: T) -> T {
        let raw = self.get(key);
        if raw.is_empty() {
            return default;
        }
        raw.parse::<T>().unwrap_or_else(|_| {
            self.warnings
                .push(format!("invalid {key}={raw:?}; using default"));
            default
        })
    }

    fn parse_opt<T: std::str::FromStr>(&mut self, key: &str) -> Option<T> {
        let raw = self.get(key);
        if raw.is_empty() {
            return None;
        }
        if let Ok(val) = raw.parse::<T>() {
            Some(val)
        } else {
            self.warnings
                .push(format!("invalid {key}={raw:?}; ignoring"));
            None
        }
    }

    fn parse_bool_opt(&mut self, key: &str) -> Option<bool> {
        let raw = self.get(key);
        if raw.is_empty() {
            return None;
        }
        let parsed = parse_opt_bool(&raw);
        if parsed.is_none() {
            self.warnings
                .push(format!("invalid boolean {key}={raw:?}; ignoring"));
        }
        parsed
    }

    fn s3(&mut self, prefix: &str) -> S3Config {
        let region = self.get(&format!("{prefix}REGION"));
        S3Config {
            access_key_id: self.get(&format!("{prefix}ACCESS_KEY_ID")),
            secret_access_key: self.secret(&format!("{prefix}SECRET_ACCESS_KEY")),
            bucket: self.get(&format!("{prefix}BUCKET")),
            endpoint: self.get(&format!("{prefix}ENDPOINT")),
            region: if region.is_empty() {
                "auto".to_string()
            } else {
                region
            },
            force_path_style: self.parse_bool_opt(&format!("{prefix}FORCE_PATH_STYLE")),
        }
    }
}

impl Config {
    /// Loads configuration from process environment variables.
    #[must_use]
    #[allow(clippy::disallowed_methods, reason = "centralized environment reader")]
    pub fn from_env() -> Self {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// Computes which optional capabilities are configured without exposing secrets.
    #[must_use]
    pub fn capabilities(&self) -> CapabilitySummary {
        CapabilitySummary {
            gemini: !self.providers.google_api_key.is_empty(),
            openrouter: !self.providers.openrouter_api_key.is_empty(),
            opencode: !self.providers.opencode_url.is_empty(),
            deepseek: !self.providers.deepseek_api_key.is_empty(),
            s3: self.s3.configured(),
            logs_s3: self.logs_s3.configured(),
            telegram: self.telegram.configured(),
            discord: self.discord.configured(),
            memos: self.memos.configured(),
            fuzzy_match: !self.integrations.fuzzy_match_url.is_empty(),
            cer: !self.integrations.cer.is_empty(),
            aliyun: self.integrations.aliyun_configured(),
            api_auth: !self.server.api_token.is_empty(),
            otel: self.server.otel_enabled,
        }
    }

    /// Loads configuration using an arbitrary key lookup closure (useful in tests).
    #[must_use]
    pub fn from_lookup<F: Fn(&str) -> Option<String>>(lookup: F) -> Self {
        let mut env = Env {
            lookup: &lookup,
            warnings: Vec::new(),
        };

        let port = env.parse_or("PORT", 3000u16);
        let log_level = match env.opt("LOG_LEVEL") {
            None => "info".to_string(),
            Some(raw) => {
                if raw.parse::<tracing_subscriber::filter::Targets>().is_err() {
                    env.warnings
                        .push(format!("invalid LOG_LEVEL={raw:?}; using info"));
                    "info".to_string()
                } else {
                    raw
                }
            }
        };
        let log_format = match env.get("LOG_FORMAT") {
            raw if raw.is_empty() => LogFormat::Auto,
            raw => LogFormat::parse(&raw).unwrap_or_else(|| {
                env.warnings
                    .push(format!("invalid LOG_FORMAT={raw:?}; using auto"));
                LogFormat::Auto
            }),
        };
        let db_path = env
            .opt("DB_PATH")
            .map_or_else(|| PathBuf::from("./data/rachibot.db"), PathBuf::from);
        let tokio_worker_threads = env.parse_or("TOKIO_WORKER_THREADS", 0usize);

        let rate_limit_per_min = match env.get("RATE_LIMIT_PER_MIN") {
            raw if raw.is_empty() => 0,
            raw => raw
                .parse::<i64>()
                .ok()
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or_else(|| {
                    env.warnings
                        .push(format!("invalid RATE_LIMIT_PER_MIN={raw:?}; using 0"));
                    0
                }),
        };

        let otel_enabled = {
            let disabled = env.get("OTEL_SDK_DISABLED").eq_ignore_ascii_case("true");
            let traces_none = env.get("OTEL_TRACES_EXPORTER").eq_ignore_ascii_case("none");
            let has_endpoint = !env
                .first(&[
                    "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
                    "OTEL_EXPORTER_OTLP_ENDPOINT",
                ])
                .is_empty();
            !disabled && !traces_none && has_endpoint
        };
        let otel_service_name = env
            .opt("OTEL_SERVICE_NAME")
            .unwrap_or_else(|| "rachibot".to_string());
        let otel_service_version = env
            .opt("OTEL_SERVICE_VERSION")
            .unwrap_or_else(|| rb_core::APP_VERSION.to_string());

        let bind_addr = env.opt("BIND_ADDR");
        let admin_user_ids: Vec<String> = env
            .get("ADMIN_USER_IDS")
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        let railway_draining_secs = env.parse_opt::<u64>("RAILWAY_DEPLOYMENT_DRAINING_SECONDS");
        let shutdown_timeout_secs = env.parse_or("SHUTDOWN_TIMEOUT_SECS", 8u64);

        let s3 = env.s3("S3_");
        let logs_s3 = env.s3("LOGS_S3_");

        let opencode_timeout_secs = match env.get("OPENCODE_TIMEOUT_SECS") {
            raw if raw.is_empty() => DEFAULT_OPENCODE_TIMEOUT_SECS,
            raw => match raw.parse::<u64>() {
                Err(_) => {
                    env.warnings.push(format!(
                        "invalid OPENCODE_TIMEOUT_SECS={raw:?}; using {DEFAULT_OPENCODE_TIMEOUT_SECS}"
                    ));
                    DEFAULT_OPENCODE_TIMEOUT_SECS
                }
                Ok(0) => DEFAULT_OPENCODE_TIMEOUT_SECS,
                Ok(secs) if secs < MIN_OPENCODE_TIMEOUT_SECS => {
                    env.warnings.push(format!(
                        "OPENCODE_TIMEOUT_SECS={secs} below minimum; clamping to {MIN_OPENCODE_TIMEOUT_SECS}"
                    ));
                    MIN_OPENCODE_TIMEOUT_SECS
                }
                Ok(secs) if secs > MAX_OPENCODE_TIMEOUT_SECS => {
                    env.warnings.push(format!(
                        "OPENCODE_TIMEOUT_SECS={secs} above maximum; clamping to {MAX_OPENCODE_TIMEOUT_SECS}"
                    ));
                    MAX_OPENCODE_TIMEOUT_SECS
                }
                Ok(secs) => secs,
            },
        };

        let cer = {
            let raw = env.get("CER");
            if raw.is_empty() || parse_opt_bool(&raw) == Some(false) {
                String::new()
            } else {
                raw
            }
        };

        let providers = ProvidersConfig {
            google_api_key: Secret::new(env.first(&[
                "GOOGLE_GENERATIVE_AI_API_KEY",
                "GEMINI_API_KEY",
                "GOOGLE_API_KEY",
            ])),
            google_genai_api_version: env.get("GOOGLE_GENAI_API_VERSION"),
            gemini_base_url: env.first_url(&["GEMINI_BASE_URL", "GOOGLE_GENAI_BASE_URL"]),
            openrouter_api_key: env.secret("OPENROUTER_API_KEY"),
            openrouter_base_url: env.url("OPENROUTER_BASE_URL"),
            opencode_url: env.url("OPENCODE_URL"),
            opencode_server_password: env.secret("OPENCODE_SERVER_PASSWORD"),
            opencode_timeout_secs,
            deepseek_api_key: env.secret("DEEPSEEK_API_KEY"),
            deepseek_base_url: env.url("DEEPSEEK_BASE_URL"),
        };

        let telegram = TelegramConfig {
            bot_token: env.secret("BOT_TOKEN"),
            webhook_secret: env.secret("TELEGRAM_WEBHOOK_SECRET"),
        };
        let discord = DiscordConfig {
            bot_token: env.secret("DISCORD_BOT_TOKEN"),
        };
        let memos = MemosConfig {
            url: env.url("MEMOS_URL"),
            token: env.secret("MEMOS_TOKEN"),
        };
        let integrations = IntegrationsConfig {
            fuzzy_match_url: env.get("FUZZY_MATCH_URL"),
            cer,
            github_token: env.secret("GITHUB_TOKEN"),
            lol_api_token: env.secret("LOL_API_TOKEN"),
            aliyun_access_key_id: env
                .first(&["ALIBABA_CLOUD_ACCESS_KEY_ID", "ALIBABA_CLOUD_ACCESS_KEY_Id"]),
            aliyun_access_key_secret: env.secret("ALIBABA_CLOUD_ACCESS_KEY_SECRET"),
            aliyun_security_token: env.secret("ALIBABA_CLOUD_SECURITY_TOKEN"),
        };
        let api_token = Secret::new(env.first(&["API_TOKEN", "RACHIBOT_API_TOKEN"]));

        if !admin_user_ids.is_empty() && api_token.is_empty() {
            env.warnings.push(
                "ADMIN_USER_IDS is set while API_TOKEN is empty; HTTP POST / callers can spoof admin qq IDs".to_string(),
            );
        }
        let s3_partial = !s3.configured()
            && (!s3.access_key_id.is_empty()
                || !s3.secret_access_key.is_empty()
                || !s3.bucket.is_empty()
                || !s3.endpoint.is_empty());
        if s3_partial {
            env.warnings.push(
                "S3 configuration is incomplete (need S3_ACCESS_KEY_ID, S3_SECRET_ACCESS_KEY, S3_BUCKET)".to_string(),
            );
        }
        let logs_s3_partial = !logs_s3.configured()
            && (!logs_s3.access_key_id.is_empty()
                || !logs_s3.secret_access_key.is_empty()
                || !logs_s3.bucket.is_empty()
                || !logs_s3.endpoint.is_empty());
        if logs_s3_partial {
            env.warnings.push(
                "LOGS_S3 configuration is incomplete (need LOGS_S3_ACCESS_KEY_ID, LOGS_S3_SECRET_ACCESS_KEY, LOGS_S3_BUCKET)".to_string(),
            );
        }
        if memos.url.is_empty() != memos.token.is_empty() {
            env.warnings.push(
                "Memos configuration is incomplete (set both MEMOS_URL and MEMOS_TOKEN)"
                    .to_string(),
            );
        }
        if integrations.aliyun_access_key_id.is_empty()
            != integrations.aliyun_access_key_secret.is_empty()
        {
            env.warnings.push(
                "Alibaba Cloud configuration is incomplete (set both ALIBABA_CLOUD_ACCESS_KEY_ID and ALIBABA_CLOUD_ACCESS_KEY_SECRET)".to_string(),
            );
        }

        Self {
            server: ServerConfig {
                port,
                bind_addr,
                log_level,
                log_format,
                tokio_worker_threads,
                rate_limit_per_min,
                api_token,
                otel_enabled,
                otel_service_name,
                otel_service_version,
                admin_user_ids,
                railway_draining_secs,
                shutdown_timeout_secs,
            },
            db_path,
            s3,
            logs_s3,
            providers,
            telegram,
            discord,
            memos,
            integrations,
            warnings: env.warnings,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[test]
    fn config_defaults_warnings_and_fallbacks() {
        let mut env_map = HashMap::new();
        env_map.insert("PORT", "8080");
        env_map.insert("GEMINI_API_KEY", "gem-key");
        env_map.insert("RACHIBOT_API_TOKEN", "api-tok");
        env_map.insert("MEMOS_URL", "https://memos.example.com///");
        env_map.insert("ALIBABA_CLOUD_ACCESS_KEY_Id", " ak-id ");
        env_map.insert("MEMOS_TOKEN", "memos-tok");
        env_map.insert("ALIBABA_CLOUD_ACCESS_KEY_SECRET", "ak-sec");
        env_map.insert("RATE_LIMIT_PER_MIN", "-5");
        env_map.insert("LOG_FORMAT", "json");
        env_map.insert("OTEL_SERVICE_NAME", "my-bot");

        let cfg = Config::from_lookup(|k| env_map.get(k).map(|v| (*v).to_string()));
        assert_eq!(cfg.server.port, 8080);
        assert_eq!(cfg.server.log_format, LogFormat::Json);
        assert_eq!(cfg.server.otel_service_name, "my-bot");
        assert_eq!(cfg.providers.google_api_key.as_str(), "gem-key");
        assert_eq!(cfg.server.api_token.as_str(), "api-tok");
        assert_eq!(cfg.memos.url, "https://memos.example.com");
        assert_eq!(cfg.integrations.aliyun_access_key_id, "ak-id");
        assert_eq!(cfg.server.rate_limit_per_min, 0);
        assert_eq!(cfg.warnings.len(), 1);
        assert!(cfg.warnings[0].contains("RATE_LIMIT_PER_MIN"));
        assert_eq!(cfg.server.tokio_worker_threads, 0);
        assert_eq!(cfg.db_path, PathBuf::from("./data/rachibot.db"));
        assert!(!cfg.s3.configured());

        // Empty/whitespace numeric env vars are silently treated as unset (Railway safety).
        let empty_map = HashMap::from([("PORT", "   "), ("RATE_LIMIT_PER_MIN", "")]);
        let empty_cfg = Config::from_lookup(|k| empty_map.get(k).map(|v| (*v).to_string()));
        assert_eq!(empty_cfg.server.port, 3000);
        assert_eq!(empty_cfg.server.rate_limit_per_min, 0);
        assert_eq!(empty_cfg.warnings, Vec::<String>::new());

        let caps = cfg.capabilities();
        assert!(caps.gemini);
        assert!(!caps.openrouter);
        assert!(!caps.deepseek);
        assert!(caps.api_auth);
        assert!(!caps.otel);
        assert!(caps.to_string().contains("gemini=true"));

        env_map.insert("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:4318");
        let otel_cfg = Config::from_lookup(|k| env_map.get(k).map(|v| (*v).to_string()));
        assert!(otel_cfg.capabilities().otel);

        env_map.insert("OTEL_SDK_DISABLED", "TRUE");
        let otel_disabled = Config::from_lookup(|k| env_map.get(k).map(|v| (*v).to_string()));
        assert!(!otel_disabled.capabilities().otel);

        env_map.remove("OTEL_SDK_DISABLED");
        env_map.insert("OTEL_TRACES_EXPORTER", "none");
        let otel_none = Config::from_lookup(|k| env_map.get(k).map(|v| (*v).to_string()));
        assert!(!otel_none.capabilities().otel);

        env_map.insert("DISCORD_BOT_TOKEN", " discord-secret-tok ");
        let dc_cfg = Config::from_lookup(|k| env_map.get(k).map(|v| (*v).to_string()));
        assert!(dc_cfg.capabilities().discord);
        assert_eq!(dc_cfg.discord.bot_token.as_str(), "discord-secret-tok");

        env_map.insert("DEEPSEEK_API_KEY", " ds-key ");
        env_map.insert("DEEPSEEK_BASE_URL", " https://api.deepseek.com/v1/// ");
        let deepseek_cfg = Config::from_lookup(|k| env_map.get(k).map(|v| (*v).to_string()));
        assert!(deepseek_cfg.capabilities().deepseek);
        assert_eq!(deepseek_cfg.providers.deepseek_api_key.as_str(), "ds-key");
        assert_eq!(
            deepseek_cfg.providers.deepseek_base_url,
            "https://api.deepseek.com/v1"
        );

        env_map.insert("S3_ACCESS_KEY_ID", " ak ");
        env_map.insert("S3_SECRET_ACCESS_KEY", " sk\n");
        env_map.insert("S3_BUCKET", " my-bkt ");
        env_map.insert("S3_ENDPOINT", " https://t3.storageapi.dev ");
        env_map.insert("S3_FORCE_PATH_STYLE", "false");
        let s3_cfg = Config::from_lookup(|k| env_map.get(k).map(|v| (*v).to_string()));
        assert_eq!(s3_cfg.s3.access_key_id, "ak");
        assert_eq!(s3_cfg.s3.secret_access_key.as_str(), "sk");
        assert_eq!(s3_cfg.s3.bucket, "my-bkt");
        assert_eq!(s3_cfg.s3.endpoint, "https://t3.storageapi.dev");
        assert_eq!(s3_cfg.s3.force_path_style, Some(false));

        env_map.insert("CER", "false");
        assert!(
            !Config::from_lookup(|k| env_map.get(k).map(|v| (*v).to_string()))
                .capabilities()
                .cer
        );
        env_map.insert("CER", "0");
        assert!(
            !Config::from_lookup(|k| env_map.get(k).map(|v| (*v).to_string()))
                .capabilities()
                .cer
        );
        env_map.insert("GEMINI_BASE_URL", "http://127.0.0.1:9000/");
        env_map.insert("OPENROUTER_BASE_URL", "http://127.0.0.1:9001/");
        let base_cfg = Config::from_lookup(|k| env_map.get(k).map(|v| (*v).to_string()));
        assert_eq!(base_cfg.providers.gemini_base_url, "http://127.0.0.1:9000");
        assert_eq!(
            base_cfg.providers.openrouter_base_url,
            "http://127.0.0.1:9001"
        );
        assert_eq!(
            base_cfg.providers.opencode_timeout_secs,
            DEFAULT_OPENCODE_TIMEOUT_SECS
        );
        assert_eq!(
            base_cfg.providers.opencode_timeout(),
            Duration::from_secs(3600)
        );
    }

    #[test]
    fn opencode_timeout_env_parsing_and_clamping() {
        let mut env_map = HashMap::from([("OPENCODE_TIMEOUT_SECS", "1800")]);
        let cfg = Config::from_lookup(|k| env_map.get(k).map(|v| (*v).to_string()));
        assert_eq!(cfg.providers.opencode_timeout_secs, 1800);
        assert_eq!(cfg.providers.opencode_timeout(), Duration::from_mins(30));

        env_map.insert("OPENCODE_TIMEOUT_SECS", "not-a-number");
        let invalid = Config::from_lookup(|k| env_map.get(k).map(|v| (*v).to_string()));
        assert_eq!(
            invalid.providers.opencode_timeout_secs,
            DEFAULT_OPENCODE_TIMEOUT_SECS
        );
        assert_eq!(invalid.warnings.len(), 1);

        env_map.insert("OPENCODE_TIMEOUT_SECS", "0");
        let zero = Config::from_lookup(|k| env_map.get(k).map(|v| (*v).to_string()));
        assert_eq!(zero.providers.opencode_timeout(), Duration::from_secs(3600));

        env_map.insert("OPENCODE_TIMEOUT_SECS", "3");
        let clamped_low = Config::from_lookup(|k| env_map.get(k).map(|v| (*v).to_string()));
        assert_eq!(clamped_low.providers.opencode_timeout_secs, 10);
        assert!(
            clamped_low
                .warnings
                .iter()
                .any(|w| w.contains("OPENCODE_TIMEOUT_SECS"))
        );

        env_map.insert("OPENCODE_TIMEOUT_SECS", "200000");
        let clamped_high = Config::from_lookup(|k| env_map.get(k).map(|v| (*v).to_string()));
        assert_eq!(clamped_high.providers.opencode_timeout_secs, 86_400);
        assert!(
            clamped_high
                .warnings
                .iter()
                .any(|w| w.contains("OPENCODE_TIMEOUT_SECS"))
        );

        let too_low = ProvidersConfig {
            opencode_timeout_secs: 3,
            ..Default::default()
        };
        assert_eq!(too_low.opencode_timeout(), Duration::from_secs(10));

        let too_high = ProvidersConfig {
            opencode_timeout_secs: 200_000,
            ..Default::default()
        };
        assert_eq!(too_high.opencode_timeout(), Duration::from_hours(24));

        assert_eq!(
            ProvidersConfig::default().opencode_timeout(),
            Duration::from_secs(3600)
        );
    }

    #[test]
    fn hazard_warnings_and_shutdown_budget_invariants() {
        let hazard_map = HashMap::from([
            ("ADMIN_USER_IDS", "12345"),
            ("LOG_LEVEL", "not=valid=filter[unclosed"),
            ("S3_BUCKET", "orphan-bucket"),
            ("LOGS_S3_ENDPOINT", "https://orphan.example.com"),
            ("MEMOS_URL", "https://memos.example.com"),
            ("ALIBABA_CLOUD_ACCESS_KEY_ID", "orphan-ak"),
        ]);
        let cfg = Config::from_lookup(|k| hazard_map.get(k).map(|v| (*v).to_string()));
        assert_eq!(cfg.server.log_level, "info");
        assert!(cfg.warnings.iter().any(|w| w.contains("ADMIN_USER_IDS")));
        assert!(cfg.warnings.iter().any(|w| w.contains("LOG_LEVEL")));
        assert!(cfg.warnings.iter().any(|w| w.contains("S3 configuration")));
        assert!(
            cfg.warnings
                .iter()
                .any(|w| w.contains("LOGS_S3 configuration"))
        );
        assert!(
            cfg.warnings
                .iter()
                .any(|w| w.contains("Memos configuration"))
        );
        assert!(
            cfg.warnings
                .iter()
                .any(|w| w.contains("Alibaba Cloud configuration"))
        );

        for secs in [0u64, 2, 5, 8, 10, 30] {
            for otel_enabled in [false, true] {
                let srv = ServerConfig {
                    railway_draining_secs: Some(secs),
                    otel_enabled,
                    ..Default::default()
                };
                let b = srv.shutdown_budget();
                assert!(b.task_drain >= b.memo_patch);
                assert!(b.task_drain >= b.gateway_close);
                if secs > 0 {
                    assert!(
                        b.http_drain + b.task_drain + b.db_checkpoint + b.otel_flush
                            <= Duration::from_secs(secs),
                        "budget exceeded for {secs}s (otel={otel_enabled}): {b:?}"
                    );
                } else {
                    assert_eq!(b.http_drain, Duration::ZERO);
                }
            }
        }
    }

    #[test]
    fn debug_redacts_all_secrets() {
        let mut cfg = Config::default();
        cfg.server.api_token = Secret::from("super-secret-api");
        cfg.providers.google_api_key = Secret::from("super-secret-gem");
        cfg.providers.deepseek_api_key = Secret::from("super-secret-ds");
        cfg.s3.secret_access_key = Secret::from("super-secret-s3");
        cfg.telegram.bot_token = Secret::from("123:super-secret-bot");
        cfg.discord.bot_token = Secret::from("dc.super-secret-bot");

        let rendered = format!("{cfg:?}");
        assert!(rendered.contains("[REDACTED]"));
        assert!(!rendered.contains("super-secret-api"));
        assert!(!rendered.contains("super-secret-gem"));
        assert!(!rendered.contains("super-secret-ds"));
        assert!(!rendered.contains("super-secret-s3"));
        assert!(!rendered.contains("super-secret-bot"));
    }

    #[test]
    fn server_bind_admins_and_shutdown_budget() {
        let defaults = Config::from_lookup(|_| None);
        assert_eq!(defaults.server.bind_addr, None);
        assert_eq!(defaults.server.admin_user_ids, [] as [String; 0]);
        assert_eq!(defaults.server.railway_draining_secs, None);
        assert_eq!(defaults.server.shutdown_timeout_secs, 8);
        assert_eq!(
            defaults.server.effective_shutdown_budget(),
            (Duration::from_secs(8), false)
        );
        assert!(!defaults.server.is_admin("u1"));
        assert!(!defaults.server.is_admin(""));

        let env_map = HashMap::from([
            ("BIND_ADDR", " 127.0.0.1:8080 "),
            ("ADMIN_USER_IDS", " u1 , , u2, "),
            ("RAILWAY_DEPLOYMENT_DRAINING_SECONDS", "0"),
            ("SHUTDOWN_TIMEOUT_SECS", "15"),
        ]);
        let cfg = Config::from_lookup(|k| env_map.get(k).map(|v| (*v).to_string()));
        assert_eq!(cfg.server.bind_addr.as_deref(), Some("127.0.0.1:8080"));
        assert_eq!(
            cfg.server.admin_user_ids,
            vec!["u1".to_string(), "u2".to_string()]
        );
        assert!(cfg.server.is_admin(" u1 "));
        assert!(cfg.server.is_admin("u2"));
        assert!(!cfg.server.is_admin("u3"));
        assert_eq!(cfg.server.railway_draining_secs, Some(0));
        assert_eq!(cfg.server.shutdown_timeout_secs, 15);
        assert_eq!(
            cfg.server.effective_shutdown_budget(),
            (Duration::ZERO, true)
        );

        let non_zero_railway = ServerConfig {
            railway_draining_secs: Some(12),
            shutdown_timeout_secs: 5,
            ..Default::default()
        };
        assert_eq!(
            non_zero_railway.effective_shutdown_budget(),
            (Duration::from_secs(12), false)
        );
    }
}
