//! Immutable AI execution IR (`ExecutionPlan`: `OpenCodePlan` vs `StandardPlan`), image option parsing, `#vs` / lazy `#judge`.

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use crate::skills::PostProcessor;
use rb_core::dsl::TagSet;
use rb_core::i18n::{self, Locale, LocaleTable};
use rb_core::types::is_gemini_image_model;
use rb_core::ui::DIVIDER;
use rb_core::{DomainError, ErrorKind, ImageFile, ImageOptions, Message, Result, Target, Usage};

struct PlanText {
    jev_requires_rule: &'static str,
    versus_judge_title: &'static str,
    versus_judge_prompt: &'static str,
    versus_judge_question: &'static str,
    versus_generated_images: &'static str,
    versus_contender_error: &'static str,
}

static TEXT: LocaleTable<PlanText> = LocaleTable {
    zh: &PlanText {
        jev_requires_rule: "该决策模型需要通过 #标签 指定 YAML 规则\n示例：/x/jev/openai/gpt-5#judge 待评估内容",
        versus_judge_title: "⚖️ 【评审结论 · {model}】\n\n{verdict}",
        versus_judge_prompt: "请作为客观公正的评审专家，根据下方原始问题与多位模型的回答，从准确性、完整性、清晰度三个维度给出简洁对比评审与最终推荐结论。\n\n",
        versus_judge_question: "【原始问题】",
        versus_generated_images: "[生成 {count} 张图片]",
        versus_contender_error: "❌ {msg}",
    },
    en: &PlanText {
        jev_requires_rule: "This decision model requires a #tag pointing to a YAML rule\nExample: /x/jev/openai/gpt-5#judge content",
        versus_judge_title: "⚖️ [Judge Verdict · {model}]\n\n{verdict}",
        versus_judge_prompt: "Act as an impartial judge. Compare the model answers below for accuracy, completeness, and clarity, then give a concise verdict and recommendation.\n\n",
        versus_judge_question: "[Question]",
        versus_generated_images: "[generated {count} image(s)]",
        versus_contender_error: "❌ {msg}",
    },
};

/// Stripped-down execution plan for isolated `OpenCode` turns (no skills, prompts, or session history).
#[derive(Clone)]
pub struct OpenCodePlan {
    pub qq: String,
    pub group: String,
    pub locale: Locale,
    pub target: Target,
    pub raw_msg: String,
    pub raw_ref: String,
    pub want_memo: bool,
    pub post_process: Option<PostProcessor>,
}

impl std::fmt::Debug for OpenCodePlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenCodePlan")
            .field("qq", &self.qq)
            .field("group", &self.group)
            .field("locale", &self.locale)
            .field("target", &self.target.raw_spec())
            .field("want_memo", &self.want_memo)
            .field("has_post_process", &self.post_process.is_some())
            .finish_non_exhaustive()
    }
}

/// Full execution IR for standard single-model, multimodal, `Jev`, and `#vs` turns.
#[derive(Clone)]
pub struct StandardPlan {
    pub qq: String,
    pub group: String,
    pub locale: Locale,
    pub target: Target,
    pub image_opts: Option<ImageOptions>,
    pub jev_rule_yaml: Option<Arc<str>>,
    pub versus: Vec<Target>,
    pub judge: Option<Target>,
    pub effective_tags: TagSet,
    pub instructions: Arc<[String]>,
    pub all_messages: Arc<[Message]>,
    pub turn_messages: Vec<Message>,
    pub raw_msg: String,
    pub raw_ref: String,
    pub judge_question: String,
    pub want_memo: bool,
    pub skip_context: bool,
    pub explicit_len: Option<u8>,
    pub clear_epoch: u64,
    pub post_process: Option<PostProcessor>,
}

impl std::fmt::Debug for StandardPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StandardPlan")
            .field("qq", &self.qq)
            .field("group", &self.group)
            .field("locale", &self.locale)
            .field("target", &self.target.raw_spec())
            .field("versus_count", &self.versus.len())
            .field("has_judge", &self.judge.is_some())
            .field("want_memo", &self.want_memo)
            .field("skip_context", &self.skip_context)
            .finish_non_exhaustive()
    }
}

/// Lowered AI execution IR distinguishing isolated `OpenCode` tasks from standard AI turns.
#[derive(Clone, Debug)]
pub enum ExecutionPlan {
    OpenCode(Box<OpenCodePlan>),
    Standard(Box<StandardPlan>),
}

/// Extracts native Gemini image-generation tag options (`#ratio:`, `#size:`, `#bg:`, `#task:`, `#search`).
pub fn extract_image_options(
    target: &Target,
    tags: &TagSet,
) -> (Option<ImageOptions>, Vec<&'static str>) {
    let Target::Gemini { model, .. } = target else {
        return (None, Vec::new());
    };
    if !is_gemini_image_model(model) {
        return (None, Vec::new());
    }

    let mut consumed = Vec::new();
    let mut opts = ImageOptions::default();

    if let Some(ratio) = tags.first_ignore_ascii_case("ratio") {
        opts.aspect_ratio = ratio.to_string();
        consumed.push("ratio");
    }
    if let Some(size) = tags.first_ignore_ascii_case("size") {
        opts.image_size = size.to_ascii_uppercase();
        consumed.push("size");
    }
    if let Some(bg) = tags.first_ignore_ascii_case("bg") {
        opts.background = bg.to_ascii_lowercase();
        consumed.push("bg");
    }
    if let Some(task) = tags.first_ignore_ascii_case("task") {
        opts.task = task.to_string();
        consumed.push("task");
    }
    if tags.has_ignore_ascii_case("search") {
        opts.search = true;
        consumed.push("search");
    }

    if opts.is_zero() {
        (None, consumed)
    } else {
        (Some(opts), consumed)
    }
}

/// Validates backend-specific requirements (e.g. `jev/<model>` must supply a YAML `#tag` rule).
pub fn validate_target(target: &Target, instructions: &[String]) -> Result<Option<Arc<str>>> {
    match target {
        Target::Gemini { .. }
        | Target::DeepSeek { .. }
        | Target::OpenRouter { .. }
        | Target::OpenCode { .. } => Ok(None),
        Target::Jev { .. } => {
            let Some(first) = instructions.first().filter(|s| !s.trim().is_empty()) else {
                return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                    TEXT.get(loc).jev_requires_rule
                }));
            };
            Ok(Some(Arc::from(first.as_str())))
        }
    }
}

/// Output captured for each contender in `#vs` side-by-side comparison mode.
#[derive(Debug)]
pub struct ContenderOutput {
    pub label: String,
    pub text: String,
    pub images: Vec<ImageFile>,
    pub usage: Usage,
    pub latency: Duration,
    pub err: Option<DomainError>,
}

/// Formats a numbered contender badge + model specification header.
pub fn format_contender_label(idx: usize, target: &Target) -> String {
    const BADGES: [&str; 4] = ["🅰️", "🅱️", "🅲", "🅳"];
    let badge = BADGES.get(idx).copied().unwrap_or("🤖");
    format!("{badge} {} ({})", target.raw_spec(), target.backend())
}

/// Lazily builds the `#judge` comparison prompt ONLY when judging is active and >= 2 models succeeded.
pub fn build_judge_prompt(loc: Locale, question: &str, entries: &[ContenderOutput]) -> String {
    let eng = TEXT.get(loc);
    let mut out = String::with_capacity(1024);
    out.push_str(eng.versus_judge_prompt);
    let _ = writeln!(out, "{}\n{}", eng.versus_judge_question, question.trim());
    for entry in entries {
        if entry.err.is_some() {
            continue;
        }
        let body = if entry.text.trim().is_empty() && !entry.images.is_empty() {
            let count = entry.images.len().to_string();
            i18n::render(eng.versus_generated_images, &[("count", &count)])
        } else {
            entry.text.trim().to_string()
        };
        let _ = writeln!(out, "\n--- {} ---\n{}", entry.label, body);
    }
    out
}

/// Formats side-by-side `#vs` results and optional `#judge` verdict.
pub fn format_versus_result(
    loc: Locale,
    entries: &[ContenderOutput],
    judge_label: &str,
    judge_verdict: &str,
) -> String {
    let eng = TEXT.get(loc);
    let mut blocks = Vec::with_capacity(entries.len() + usize::from(!judge_verdict.is_empty()));
    for e in entries {
        let hdr = format!("▸ {} · {:.2}s", e.label, e.latency.as_secs_f64());
        let body = if let Some(err) = &e.err {
            i18n::render(
                eng.versus_contender_error,
                &[("msg", err.render(loc).as_ref())],
            )
        } else if e.text.trim().is_empty() && !e.images.is_empty() {
            let count = e.images.len().to_string();
            i18n::render(eng.versus_generated_images, &[("count", &count)])
        } else {
            e.text.trim().to_string()
        };
        blocks.push(format!("{hdr}\n{body}"));
    }
    if !judge_verdict.trim().is_empty() {
        let verdict = i18n::render(
            eng.versus_judge_title,
            &[("model", judge_label), ("verdict", judge_verdict.trim())],
        );
        blocks.push(verdict);
    }
    let sep = format!("\n\n{DIVIDER}\n\n");
    blocks.join(&sep)
}

/// Sums usage across all successful `#vs` contenders plus the optional `#judge`.
pub fn aggregate_versus_usage(entries: &[ContenderOutput], judge_usage: &Usage) -> Usage {
    let mut total = Usage::default();
    for e in entries {
        if e.err.is_none() {
            total = total.add(&e.usage);
        }
    }
    total.add(judge_usage)
}

impl ExecutionPlan {
    /// Returns the resolved display locale for this turn.
    #[must_use]
    pub const fn locale(&self) -> Locale {
        match self {
            Self::OpenCode(p) => p.locale,
            Self::Standard(p) => p.locale,
        }
    }

    /// Returns whether the user explicitly requested a `#memo` archive link.
    #[must_use]
    pub const fn want_memo(&self) -> bool {
        match self {
            Self::OpenCode(p) => p.want_memo,
            Self::Standard(p) => p.want_memo,
        }
    }

    /// Returns the primary routed model target.
    #[must_use]
    pub const fn target(&self) -> &Target {
        match self {
            Self::OpenCode(p) => &p.target,
            Self::Standard(p) => &p.target,
        }
    }

    /// Returns `true` if any target in this turn (primary, `#vs` contender, or `#judge`) routes to `OpenCode`.
    #[must_use]
    pub fn uses_opencode(&self) -> bool {
        let is_opencode = |t: &Target| matches!(t, Target::OpenCode { .. });
        match self {
            Self::OpenCode(_) => true,
            Self::Standard(p) => {
                is_opencode(&p.target)
                    || p.versus.iter().any(is_opencode)
                    || p.judge.as_ref().is_some_and(is_opencode)
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn jev_requires_rule_yaml_and_localized_errors() {
        let jev = Target::parse("jev/openai/gpt-5").unwrap();
        assert!(validate_target(&jev, &[]).is_err());
        let err_en = validate_target(&jev, &[])
            .unwrap_err()
            .with_locale(Locale::En);
        assert!(err_en.user_message().contains("YAML rule"));

        let ok = validate_target(&jev, &["verdict: string".to_string()]).unwrap();
        assert_eq!(ok.as_deref(), Some("verdict: string"));
    }

    #[test]
    fn versus_formatting_and_lazy_judge_work_in_both_locales() {
        let t1 = Target::parse("gemini/gemini-2.5-flash").unwrap();
        let t2 = Target::parse("anthropic/claude-sonnet-4").unwrap();
        let entries = vec![
            ContenderOutput {
                label: format_contender_label(0, &t1),
                text: "Rust is fast.".to_string(),
                images: Vec::new(),
                usage: Usage {
                    input_tokens: 10,
                    output_tokens: 5,
                    total_tokens: 15,
                    ..Default::default()
                },
                latency: Duration::from_millis(420),
                err: None,
            },
            ContenderOutput {
                label: format_contender_label(1, &t2),
                text: String::new(),
                images: Vec::new(),
                usage: Usage {
                    input_tokens: 99,
                    ..Default::default()
                },
                latency: Duration::from_millis(100),
                err: Some(DomainError::unavailable("rate limited")),
            },
        ];

        let rendered = format_versus_result(Locale::En, &entries, "openai/o3", "A wins cleanly.");
        assert!(rendered.contains("🅰️ gemini/gemini-2.5-flash (gemini)"));
        assert!(rendered.contains("❌ rate limited"));
        assert!(rendered.contains("[Judge Verdict · openai/o3]"));

        let agg = aggregate_versus_usage(
            &entries,
            &Usage {
                input_tokens: 20,
                output_tokens: 10,
                total_tokens: 30,
                ..Default::default()
            },
        );
        assert_eq!(agg.total_tokens, 45);

        let prompt = build_judge_prompt(Locale::Zh, "Compare Rust vs Go", &entries);
        assert!(prompt.contains("【原始问题】"));
        assert!(prompt.contains("Rust is fast."));
        assert!(!prompt.contains("claude-sonnet-4"));
    }
}
