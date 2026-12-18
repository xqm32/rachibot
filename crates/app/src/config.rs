//! Application configuration loaded from environment variables.
//!
//! Fields are grouped by domain (`server`, `providers`, `s3`, `logs_s3`,
//! `telegram`, `discord`, `memos`, `integrations`), and sensitive credentials are wrapped
//! in [`Secret`] so accidental `{cfg:?}` logging never leaks key material.

use std::fmt;
use std::path::PathBuf;

use serde::Serialize;

/// Redacted heap string for API keys, bearer tokens, and webhook secrets.
///
/// `Debug` always prints `"[REDACTED]"` regardless of contents.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Secret(Box<str>);

impl Secret {
    /// Creates a [`Secret`] from any string value.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into().into_boxed_str())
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
        Self::new(value)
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

/// HTTP server and runtime tuning configuration.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub port: u16,
    pub bind_addr: Option<String>,
    pub log_level: String,
    pub tokio_worker_threads: usize,
    pub rate_limit_per_min: u32,
    pub api_token: Secret,
    pub otel_enabled: bool,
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
            tokio_worker_threads: 0,
            rate_limit_per_min: 0,
            api_token: Secret::default(),
            otel_enabled: false,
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
    pub const fn effective_shutdown_budget(&self) -> (std::time::Duration, bool) {
        match self.railway_draining_secs {
            Some(0) => (std::time::Duration::ZERO, true),
            Some(secs) => (std::time::Duration::from_secs(secs), false),
            None => (
                std::time::Duration::from_secs(self.shutdown_timeout_secs),
                false,
            ),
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
    pub const fn opencode_timeout(&self) -> std::time::Duration {
        let secs = if self.opencode_timeout_secs == 0 {
            DEFAULT_OPENCODE_TIMEOUT_SECS
        } else if self.opencode_timeout_secs < MIN_OPENCODE_TIMEOUT_SECS {
            MIN_OPENCODE_TIMEOUT_SECS
        } else if self.opencode_timeout_secs > MAX_OPENCODE_TIMEOUT_SECS {
            MAX_OPENCODE_TIMEOUT_SECS
        } else {
            self.opencode_timeout_secs
        };
        std::time::Duration::from_secs(secs)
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

fn parse_opt_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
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
#[allow(clippy::struct_excessive_bools)]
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
        }
    }
}

impl Config {
    /// Loads configuration from process environment variables.
    #[must_use]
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
    pub fn from_lookup<F>(lookup: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let get = |k: &str| lookup(k).unwrap_or_default();
        let first_non_empty = |keys: &[&str]| -> String {
            for k in keys {
                let v = get(k);
                let trimmed = v.trim();
                if !trimmed.is_empty() {
                    return trimmed.to_string();
                }
            }
            String::new()
        };

        let port = get("PORT").trim().parse::<u16>().ok().unwrap_or(3000);

        let log_level = {
            let v = get("LOG_LEVEL");
            if v.trim().is_empty() {
                "info".to_string()
            } else {
                v.trim().to_string()
            }
        };

        let db_path = {
            let v = get("DB_PATH");
            let trimmed = v.trim();
            if trimmed.is_empty() {
                PathBuf::from("./data/rachibot.db")
            } else {
                PathBuf::from(trimmed)
            }
        };

        let tokio_worker_threads = get("TOKIO_WORKER_THREADS")
            .trim()
            .parse::<usize>()
            .ok()
            .unwrap_or(0);

        let s3_region = first_non_empty(&["S3_REGION"]);
        let logs_s3_region = first_non_empty(&["LOGS_S3_REGION"]);

        let rate_limit_per_min = get("RATE_LIMIT_PER_MIN")
            .trim()
            .parse::<i64>()
            .ok()
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(0);

        let otel_enabled = {
            let disabled = get("OTEL_SDK_DISABLED").trim().eq_ignore_ascii_case("true");
            let traces_none = get("OTEL_TRACES_EXPORTER")
                .trim()
                .eq_ignore_ascii_case("none");
            let has_endpoint = !first_non_empty(&[
                "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
                "OTEL_EXPORTER_OTLP_ENDPOINT",
            ])
            .is_empty();
            !disabled && !traces_none && has_endpoint
        };

        let bind_addr = {
            let v = get("BIND_ADDR");
            let t = v.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        };

        let admin_user_ids: Vec<String> = get("ADMIN_USER_IDS")
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();

        let railway_draining_secs = {
            let raw = get("RAILWAY_DEPLOYMENT_DRAINING_SECONDS");
            let t = raw.trim();
            if t.is_empty() {
                None
            } else {
                t.parse::<u64>().ok()
            }
        };

        let shutdown_timeout_secs = get("SHUTDOWN_TIMEOUT_SECS")
            .trim()
            .parse::<u64>()
            .ok()
            .unwrap_or(8);

        Self {
            server: ServerConfig {
                port,
                bind_addr,
                log_level,
                tokio_worker_threads,
                rate_limit_per_min,
                api_token: Secret::new(first_non_empty(&["API_TOKEN", "RACHIBOT_API_TOKEN"])),
                otel_enabled,
                admin_user_ids,
                railway_draining_secs,
                shutdown_timeout_secs,
            },
            db_path,
            s3: S3Config {
                access_key_id: get("S3_ACCESS_KEY_ID").trim().to_string(),
                secret_access_key: Secret::new(get("S3_SECRET_ACCESS_KEY").trim()),
                bucket: get("S3_BUCKET").trim().to_string(),
                endpoint: get("S3_ENDPOINT").trim().to_string(),
                region: if s3_region.is_empty() {
                    "auto".to_string()
                } else {
                    s3_region
                },
                force_path_style: parse_opt_bool(&get("S3_FORCE_PATH_STYLE")),
            },
            logs_s3: S3Config {
                access_key_id: get("LOGS_S3_ACCESS_KEY_ID").trim().to_string(),
                secret_access_key: Secret::new(get("LOGS_S3_SECRET_ACCESS_KEY").trim()),
                bucket: get("LOGS_S3_BUCKET").trim().to_string(),
                endpoint: get("LOGS_S3_ENDPOINT").trim().to_string(),
                region: if logs_s3_region.is_empty() {
                    "auto".to_string()
                } else {
                    logs_s3_region
                },
                force_path_style: parse_opt_bool(&get("LOGS_S3_FORCE_PATH_STYLE")),
            },
            providers: ProvidersConfig {
                google_api_key: Secret::new(first_non_empty(&[
                    "GOOGLE_GENERATIVE_AI_API_KEY",
                    "GEMINI_API_KEY",
                    "GOOGLE_API_KEY",
                ])),
                google_genai_api_version: get("GOOGLE_GENAI_API_VERSION").trim().to_string(),
                gemini_base_url: first_non_empty(&["GEMINI_BASE_URL", "GOOGLE_GENAI_BASE_URL"])
                    .trim_end_matches('/')
                    .to_string(),
                openrouter_api_key: Secret::new(get("OPENROUTER_API_KEY").trim()),
                openrouter_base_url: get("OPENROUTER_BASE_URL")
                    .trim()
                    .trim_end_matches('/')
                    .to_string(),
                opencode_url: get("OPENCODE_URL").trim().trim_end_matches('/').to_string(),
                opencode_server_password: Secret::new(get("OPENCODE_SERVER_PASSWORD").trim()),
                opencode_timeout_secs: get("OPENCODE_TIMEOUT_SECS")
                    .trim()
                    .parse::<u64>()
                    .ok()
                    .filter(|&secs| secs > 0)
                    .unwrap_or(DEFAULT_OPENCODE_TIMEOUT_SECS),
                deepseek_api_key: Secret::new(get("DEEPSEEK_API_KEY").trim()),
                deepseek_base_url: get("DEEPSEEK_BASE_URL")
                    .trim()
                    .trim_end_matches('/')
                    .to_string(),
            },
            telegram: TelegramConfig {
                bot_token: Secret::new(get("BOT_TOKEN").trim()),
                webhook_secret: Secret::new(get("TELEGRAM_WEBHOOK_SECRET").trim()),
            },
            discord: DiscordConfig {
                bot_token: Secret::new(get("DISCORD_BOT_TOKEN").trim()),
            },
            memos: MemosConfig {
                url: get("MEMOS_URL").trim().trim_end_matches('/').to_string(),
                token: Secret::new(get("MEMOS_TOKEN").trim()),
            },
            integrations: IntegrationsConfig {
                fuzzy_match_url: get("FUZZY_MATCH_URL").trim().to_string(),
                cer: {
                    let raw = get("CER");
                    let t = raw.trim();
                    if t.is_empty() || parse_opt_bool(t) == Some(false) {
                        String::new()
                    } else {
                        t.to_string()
                    }
                },
                github_token: Secret::new(get("GITHUB_TOKEN").trim()),
                lol_api_token: Secret::new(get("LOL_API_TOKEN").trim()),
                aliyun_access_key_id: first_non_empty(&[
                    "ALIBABA_CLOUD_ACCESS_KEY_ID",
                    "ALIBABA_CLOUD_ACCESS_KEY_Id",
                ])
                .trim()
                .to_string(),
                aliyun_access_key_secret: Secret::new(
                    get("ALIBABA_CLOUD_ACCESS_KEY_SECRET").trim(),
                ),
                aliyun_security_token: Secret::new(get("ALIBABA_CLOUD_SECURITY_TOKEN").trim()),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[test]
    fn config_defaults_and_fallbacks() {
        let mut env_map = HashMap::new();
        env_map.insert("PORT", "8080");
        env_map.insert("GEMINI_API_KEY", "gem-key");
        env_map.insert("RACHIBOT_API_TOKEN", "api-tok");
        env_map.insert("MEMOS_URL", "https://memos.example.com///");
        env_map.insert("ALIBABA_CLOUD_ACCESS_KEY_Id", " ak-id ");
        env_map.insert("RATE_LIMIT_PER_MIN", "-5");

        let cfg = Config::from_lookup(|k| env_map.get(k).map(|v| (*v).to_string()));
        assert_eq!(cfg.server.port, 8080);
        assert_eq!(cfg.providers.google_api_key.as_str(), "gem-key");
        assert_eq!(cfg.server.api_token.as_str(), "api-tok");
        assert_eq!(cfg.memos.url, "https://memos.example.com");
        assert_eq!(cfg.integrations.aliyun_access_key_id, "ak-id");
        assert_eq!(cfg.server.rate_limit_per_min, 0);
        assert_eq!(cfg.server.tokio_worker_threads, 0);
        assert_eq!(cfg.db_path, PathBuf::from("./data/rachibot.db"));
        assert!(!cfg.s3.configured());

        let caps = cfg.capabilities();
        assert!(caps.gemini);
        assert!(!caps.openrouter);
        assert!(!caps.deepseek);
        assert!(caps.api_auth);
        assert!(!caps.otel);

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
        let cer_false = Config::from_lookup(|k| env_map.get(k).map(|v| (*v).to_string()));
        assert!(!cer_false.capabilities().cer);
        env_map.insert("CER", "0");
        let cer_zero = Config::from_lookup(|k| env_map.get(k).map(|v| (*v).to_string()));
        assert!(!cer_zero.capabilities().cer);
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
            std::time::Duration::from_secs(3600)
        );
    }

    #[test]
    fn opencode_timeout_env_parsing_and_clamping() {
        let mut env_map = HashMap::from([("OPENCODE_TIMEOUT_SECS", "1800")]);
        let cfg = Config::from_lookup(|k| env_map.get(k).map(|v| (*v).to_string()));
        assert_eq!(cfg.providers.opencode_timeout_secs, 1800);
        assert_eq!(
            cfg.providers.opencode_timeout(),
            std::time::Duration::from_mins(30)
        );

        env_map.insert("OPENCODE_TIMEOUT_SECS", "not-a-number");
        let invalid = Config::from_lookup(|k| env_map.get(k).map(|v| (*v).to_string()));
        assert_eq!(
            invalid.providers.opencode_timeout_secs,
            DEFAULT_OPENCODE_TIMEOUT_SECS
        );

        env_map.insert("OPENCODE_TIMEOUT_SECS", "0");
        let zero = Config::from_lookup(|k| env_map.get(k).map(|v| (*v).to_string()));
        assert_eq!(
            zero.providers.opencode_timeout(),
            std::time::Duration::from_secs(3600)
        );

        let too_low = ProvidersConfig {
            opencode_timeout_secs: 3,
            ..Default::default()
        };
        assert_eq!(
            too_low.opencode_timeout(),
            std::time::Duration::from_secs(10)
        );

        let too_high = ProvidersConfig {
            opencode_timeout_secs: 200_000,
            ..Default::default()
        };
        assert_eq!(
            too_high.opencode_timeout(),
            std::time::Duration::from_hours(24)
        );

        assert_eq!(
            ProvidersConfig::default().opencode_timeout(),
            std::time::Duration::from_secs(3600)
        );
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
            (std::time::Duration::from_secs(8), false)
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
            (std::time::Duration::ZERO, true)
        );

        let non_zero_railway = ServerConfig {
            railway_draining_secs: Some(12),
            shutdown_timeout_secs: 5,
            ..Default::default()
        };
        assert_eq!(
            non_zero_railway.effective_shutdown_budget(),
            (std::time::Duration::from_secs(12), false)
        );
    }
}
