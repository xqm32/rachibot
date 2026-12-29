//! Thin typed AI provider adapters (`Gemini`, `DeepSeek`, `OpenRouter`, `OpenCode`) with SSE streaming.
//!
//! ## Adding a new AI provider (DX checklist)
//! 1. Add its variant + route parser arm to `rb_core::Target` (`crates/core/src/types.rs`).
//! 2. Add endpoint/key fields (using `crate::config::Secret`) to `ProvidersConfig` (`config.rs`) and `CapabilitySummary`.
//! 3. Implement the adapter in `crates/infra/src/providers/<name>.rs` using shared `crate::http` / `transport::SseFrameParser` and register it on `Providers`.
//! 4. Handle its `Target` arm in `Providers::{generate, generate_stream}` and `crates/engine/src/plan.rs` (`validate_target`, `extract_image_options`).

pub mod deepseek;
pub mod gemini;
mod openai_compat;
pub mod opencode;
pub mod openrouter;
pub(crate) mod transport;

use rb_core::types::is_gemini_image_model;
use rb_core::{ImageFile, ImageOptions, Message, Result, Target, Usage};

use crate::config::Config;
use crate::http::HttpClients;
use crate::providers::deepseek::{DeepSeekClient, DeepSeekRequest};
use crate::providers::gemini::{GeminiClient, GeminiRequest};
use crate::providers::opencode::{OpenCodeClient, OpenCodeRequest};
use crate::providers::openrouter::{OpenRouterClient, OpenRouterRequest};
use crate::stream::ChannelStream;

/// Concrete, cancellable event stream emitted by streaming-capable AI providers.
pub type ProviderStream = ChannelStream<ProviderEvent>;

/// Unified generation request passed to [`Providers::generate`] / [`Providers::generate_stream`].
#[derive(Debug, Clone, Copy)]
pub struct GenerateRequest<'a> {
    pub target: &'a Target,
    pub instructions: &'a [String],
    pub messages: &'a [Message],
    pub image_opts: Option<&'a ImageOptions>,
    pub jev_rule_yaml: Option<&'a str>,
    pub raw_msg: &'a str,
    pub raw_ref: &'a str,
    pub user_id: &'a str,
}

/// Unified AI provider facade dispatching across `Gemini`, `DeepSeek`, `OpenRouter`, and `OpenCode`.
#[derive(Debug, Clone)]
pub struct Providers {
    pub gemini: GeminiClient,
    pub deepseek: DeepSeekClient,
    pub openrouter: OpenRouterClient,
    pub opencode: OpenCodeClient,
}

impl Providers {
    /// Builds all upstream provider clients from [`Config`] and shared [`HttpClients`].
    pub fn from_config(cfg: &Config, http: &HttpClients) -> Self {
        let mut gemini = GeminiClient::new(
            cfg.providers.google_api_key.as_str(),
            &cfg.providers.google_genai_api_version,
            http.clone(),
        );
        if !cfg.providers.gemini_base_url.is_empty() {
            gemini = gemini.with_base_url(&cfg.providers.gemini_base_url);
        }
        let mut openrouter =
            OpenRouterClient::new(cfg.providers.openrouter_api_key.as_str(), http.clone());
        if !cfg.providers.openrouter_base_url.is_empty() {
            openrouter = openrouter.with_base_url(&cfg.providers.openrouter_base_url);
        }
        Self {
            gemini,
            deepseek: DeepSeekClient::new(
                cfg.providers.deepseek_api_key.as_str(),
                &cfg.providers.deepseek_base_url,
                http.clone(),
            ),
            openrouter,
            opencode: {
                let timeout = cfg.providers.opencode_timeout();
                let client = if cfg.providers.opencode_url.is_empty() {
                    http.trusted.clone()
                } else {
                    crate::http::build_long_running_client(timeout).unwrap_or_else(|err| {
                        tracing::warn!(error = %err, "failed to build long-running OpenCode HTTP client, falling back to shared client");
                        http.trusted.clone()
                    })
                };
                OpenCodeClient::new(
                    &cfg.providers.opencode_url,
                    cfg.providers.opencode_server_password.as_str(),
                    client,
                )
                .with_timeout(timeout)
            },
        }
    }

    /// Executes a buffered model generation request routed by `req.target`.
    pub async fn generate(&self, req: GenerateRequest<'_>) -> Result<GenerateOutput> {
        match req.target {
            Target::Gemini { model, variant, .. } => {
                self.gemini
                    .generate(GeminiRequest {
                        model,
                        variant: variant.as_deref(),
                        instructions: req.instructions,
                        messages: req.messages,
                        image_opts: req.image_opts,
                    })
                    .await
            }
            Target::DeepSeek { model, variant, .. } => {
                self.deepseek
                    .generate(DeepSeekRequest {
                        model,
                        variant: variant.as_deref(),
                        instructions: req.instructions,
                        messages: req.messages,
                    })
                    .await
            }
            Target::OpenRouter {
                model,
                provider,
                variant,
                agent_mode,
                ..
            } => {
                self.openrouter
                    .generate(OpenRouterRequest {
                        model,
                        provider: provider.as_deref(),
                        variant: variant.as_deref(),
                        agent_mode: *agent_mode,
                        instructions: req.instructions,
                        messages: req.messages,
                    })
                    .await
            }
            Target::OpenCode {
                provider,
                model,
                variant,
                ..
            } => {
                self.opencode
                    .generate(OpenCodeRequest {
                        provider,
                        model,
                        variant: variant.as_deref(),
                        raw_msg: req.raw_msg,
                        raw_ref: req.raw_ref,
                    })
                    .await
            }
            Target::Jev { model, .. } => {
                let mut joined = String::new();
                let extra_instructions = if req.jev_rule_yaml.is_some() {
                    req.instructions.get(1..).unwrap_or(&[])
                } else {
                    req.instructions
                };
                for inst in extra_instructions {
                    if !inst.trim().is_empty() {
                        if !joined.is_empty() {
                            joined.push_str("\n\n");
                        }
                        joined.push_str(inst.trim());
                    }
                }
                for msg in req.messages {
                    for part in &msg.parts {
                        if let rb_core::Part::Text(t) = part
                            && !t.trim().is_empty()
                        {
                            if !joined.is_empty() {
                                joined.push_str("\n\n");
                            }
                            joined.push_str(t.trim());
                        }
                    }
                }
                let state = if joined.is_empty() {
                    req.raw_msg
                } else {
                    joined.as_str()
                };
                self.openrouter
                    .decide(model, state, req.jev_rule_yaml.unwrap_or(""), req.user_id)
                    .await
            }
        }
    }

    /// Executes a streaming request when supported by `req.target`, or wraps buffered output
    /// as a single-turn [`ProviderStream`].
    pub async fn generate_stream(&self, req: GenerateRequest<'_>) -> Result<ProviderStream> {
        match req.target {
            Target::Gemini { model, variant, .. } if !is_gemini_image_model(model) => {
                self.gemini
                    .generate_stream(GeminiRequest {
                        model,
                        variant: variant.as_deref(),
                        instructions: req.instructions,
                        messages: req.messages,
                        image_opts: req.image_opts,
                    })
                    .await
            }
            Target::DeepSeek { model, variant, .. } => {
                self.deepseek
                    .generate_stream(DeepSeekRequest {
                        model,
                        variant: variant.as_deref(),
                        instructions: req.instructions,
                        messages: req.messages,
                    })
                    .await
            }
            Target::OpenRouter {
                model,
                provider,
                variant,
                agent_mode,
                ..
            } => {
                self.openrouter
                    .generate_stream(OpenRouterRequest {
                        model,
                        provider: provider.as_deref(),
                        variant: variant.as_deref(),
                        agent_mode: *agent_mode,
                        instructions: req.instructions,
                        messages: req.messages,
                    })
                    .await
            }
            _ => {
                let out = self.generate(req).await?;
                let mut items = Vec::with_capacity(3 + out.images.len());
                if !out.text.is_empty() {
                    items.push(Ok(ProviderEvent::CompleteText(out.text)));
                }
                for img in out.images {
                    items.push(Ok(ProviderEvent::Image(img)));
                }
                items.push(Ok(ProviderEvent::Usage(out.usage)));
                if !out.model_id.is_empty() {
                    items.push(Ok(ProviderEvent::ModelId(out.model_id)));
                }
                Ok(ChannelStream::from_items(items))
            }
        }
    }
}

/// Incremental event produced by an AI provider call.
#[derive(Debug, Clone, PartialEq)]
pub enum ProviderEvent {
    Delta(String),
    CompleteText(String),
    Image(ImageFile),
    Usage(Usage),
    ModelId(String),
}

/// Normalized output returned by a buffered AI provider call.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GenerateOutput {
    pub text: String,
    pub images: Vec<ImageFile>,
    pub usage: Usage,
    pub model_id: String,
}
