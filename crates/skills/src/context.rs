//! Execution context, trigger descriptors, and unified reply/prompt outcomes for skills.

use std::borrow::Cow;
use std::fmt::Display;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use bytes::Bytes;
use rb_core::dsl::{Invocation, TagSet};
use rb_core::i18n::{self, Locale, LocaleTable};
use rb_core::media::split_first_word;
use rb_core::{ActionButton, DomainError, ErrorKind, Part, Reply, Result, SessionKey, locale_text};
use rb_infra::{AsyncDb, Runtime};
use rb_store::UserPref;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::net::{MAX_SKILL_RESP_BYTES, SKILL_REQ_TIMEOUT};

locale_text!(ADMIN_REQUIRED (AdminRequiredText) => {
    msg: {
        zh: "需要管理员权限才能执行该操作",
        en: "Administrator privileges are required for this operation",
    },
});

/// Boxed async future returned by a skill [`PostProcessor`].
pub type PostProcessorFuture = Pin<Box<dyn Future<Output = String> + Send>>;

/// Optional async response post-processor attached by a skill.
pub type PostProcessor = Arc<dyn Fn(String) -> PostProcessorFuture + Send + Sync>;

/// Typed dispatch cause passed into `SkillId::run`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerKind<'a> {
    Command { word: &'a str, arg: &'a str },
    Tag { name: &'a str, arg: &'a str },
}

impl<'a> TriggerKind<'a> {
    /// Returns the argument or message tail associated with this trigger.
    pub const fn arg(self) -> &'a str {
        match self {
            Self::Command { arg, .. } | Self::Tag { arg, .. } => arg,
        }
    }

    /// Returns the raw command word or tag name that triggered execution.
    pub const fn token(self) -> &'a str {
        match self {
            Self::Command { word, .. } | Self::Tag { name: word, .. } => word,
        }
    }
}

/// Immutable prompt enrichments emitted by a skill before AI generation.
#[derive(Clone, Default)]
pub struct PromptPatch {
    pub extra_parts: Vec<Part>,
    pub system_notes: Vec<String>,
    pub extra_tags: TagSet,
    pub consumed_tags: Vec<String>,
    pub route_override: Option<String>,
    pub msg_override: Option<String>,
    pub skip_context: bool,
    pub post_process: Option<PostProcessor>,
}

impl std::fmt::Debug for PromptPatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PromptPatch")
            .field("extra_parts", &self.extra_parts)
            .field("system_notes", &self.system_notes)
            .field("extra_tags", &self.extra_tags)
            .field("consumed_tags", &self.consumed_tags)
            .field("route_override", &self.route_override)
            .field("msg_override", &self.msg_override)
            .field("skip_context", &self.skip_context)
            .field("has_post_process", &self.post_process.is_some())
            .finish()
    }
}

impl PromptPatch {
    /// Merges `other` into `self` associatively for composing multi-stage enrichers.
    pub fn merge(&mut self, other: Self) {
        self.extra_parts.extend(other.extra_parts);
        self.system_notes.extend(other.system_notes);
        if !other.extra_tags.is_empty() {
            self.extra_tags = self.extra_tags.merge(&other.extra_tags);
        }
        self.consumed_tags.extend(other.consumed_tags);
        if self.route_override.is_none() {
            self.route_override = other.route_override;
        }
        if other.msg_override.is_some() {
            self.msg_override = other.msg_override;
        }
        self.skip_context |= other.skip_context;
        if let Some(next_pp) = other.post_process {
            self.post_process = Some(match self.post_process.take() {
                Some(prev_pp) => Arc::new(move |s| {
                    let prev_pp = Arc::clone(&prev_pp);
                    let next_pp = Arc::clone(&next_pp);
                    Box::pin(async move {
                        let mid = prev_pp(s).await;
                        next_pp(mid).await
                    })
                }),
                None => next_pp,
            });
        }
    }

    /// Reports whether this patch carries no enrichments or overrides.
    pub fn is_empty(&self) -> bool {
        self.extra_parts.is_empty()
            && self.system_notes.is_empty()
            && self.extra_tags.is_empty()
            && self.consumed_tags.is_empty()
            && self.route_override.is_none()
            && self.msg_override.is_none()
            && !self.skip_context
            && self.post_process.is_none()
    }
}

/// Unified result returned by every skill slice.
#[derive(Debug, Clone)]
pub enum SkillOutcome {
    /// Skill declined to claim this input; orchestration proceeds normally.
    Pass,
    /// Short-circuit directly with a user-facing reply.
    Reply(Reply),
    /// Enrich the prompt and forward to AI generation.
    Prompt(Box<PromptPatch>),
}

impl SkillOutcome {
    /// Boxes a [`PromptPatch`] cleanly to keep [`SkillOutcome`] small on the stack.
    pub fn prompt(patch: PromptPatch) -> Self {
        Self::Prompt(Box::new(patch))
    }
}

impl PartialEq for SkillOutcome {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Pass, Self::Pass) => true,
            (Self::Reply(a), Self::Reply(b)) => a == b,
            _ => false,
        }
    }
}

/// Shared per-invocation context passed into skill handlers with DX helpers.
#[derive(Debug, Clone, Copy)]
pub struct SkillContext<'a> {
    pub rt: &'a Runtime,
    pub inv: &'a Invocation,
    pub pref: &'a UserPref,
    pub trigger: TriggerKind<'a>,
    pub locale: Locale,
    pub now_unix: i64,
}

#[cfg(test)]
pub(crate) fn test_rt() -> Arc<Runtime> {
    rb_infra::test_support::test_runtime().unwrap()
}

#[cfg(test)]
static DEFAULT_TEST_PREF: std::sync::LazyLock<UserPref> =
    std::sync::LazyLock::new(UserPref::default);

impl<'a> SkillContext<'a> {
    #[cfg(test)]
    pub(crate) fn for_test(
        rt: &'a Runtime,
        inv: &'a Invocation,
        word: &'a str,
        arg: &'a str,
        locale: Locale,
        now_unix: i64,
    ) -> Self {
        Self {
            rt,
            inv,
            pref: &DEFAULT_TEST_PREF,
            trigger: TriggerKind::Command { word, arg },
            locale,
            now_unix,
        }
    }

    /// Selects a co-located per-module string bundle for `self.locale`.
    pub const fn text<T: 'static>(self, table: &'static LocaleTable<T>) -> &'static T {
        table.get(self.locale)
    }

    /// Renders a `{key}` localized template string.
    pub fn render(self, template: &str, vars: &[(&str, &str)]) -> String {
        i18n::render(template, vars)
    }

    /// Renders a `{key}` localized template string directly from `Display` values.
    pub fn render_fmt(self, template: &str, vars: &[(&str, &dyn Display)]) -> String {
        i18n::render_fmt(template, vars)
    }

    /// Constructs a standardized localized invalid-input [`DomainError`] from template `vars`.
    pub fn bad_input(self, template: &str, vars: &[(&str, &str)]) -> DomainError {
        DomainError::bad_input(i18n::render(template, vars))
    }

    /// Constructs a standardized localized not-found [`DomainError`] from template `vars`.
    pub fn not_found(self, template: &str, vars: &[(&str, &str)]) -> DomainError {
        DomainError::not_found(i18n::render(template, vars))
    }

    /// Constructs a standardized localized usage error.
    pub fn usage(self, syntax: &str, example: &str) -> DomainError {
        DomainError::bad_input(rb_core::ui::usage(self.locale, syntax, example, &[]))
    }

    /// Returns a borrow of the non-blocking async SQLite adapter.
    pub const fn db(self) -> &'a AsyncDb {
        &self.rt.db
    }

    /// Returns `true` if this caller is trusted local CLI or an explicit `ADMIN_USER_IDS` admin.
    pub fn is_admin(self) -> bool {
        self.rt.is_admin_inv(self.inv)
    }

    /// Enforces admin authorization for mutating/ops commands when `ADMIN_USER_IDS` is configured.
    pub fn require_admin_if_configured(self) -> Result<()> {
        if self.rt.can_admin_mutate(self.inv) {
            Ok(())
        } else {
            Err(
                DomainError::i18n(ErrorKind::Forbidden, |l| ADMIN_REQUIRED.get(l).msg)
                    .with_locale(self.locale),
            )
        }
    }

    /// Returns the trimmed argument or message tail from the triggering command/tag.
    pub const fn arg(self) -> &'a str {
        self.trigger.arg()
    }

    /// Returns trimmed [`Self::arg`], falling back to trimmed `inv.ref_text`.
    pub fn arg_or_ref(self) -> &'a str {
        let a = self.arg().trim();
        if a.is_empty() {
            self.inv.ref_text.trim()
        } else {
            a
        }
    }

    /// Splits [`Self::arg`] into `(first_word, rest)`.
    pub fn split_arg(self) -> (&'a str, &'a str) {
        split_first_word(self.arg())
    }

    /// Returns the session scoping key `(qq, group)` for preference and board storage.
    pub fn scope(self) -> SessionKey<'a> {
        self.inv.session()
    }

    /// Returns `"dm:<qq>"` for private chats or `group` for group chats.
    pub fn group_scope(self) -> String {
        if self.inv.group.is_empty() {
            format!("dm:{}", self.inv.qq)
        } else {
            self.inv.group.clone()
        }
    }

    /// Returns the user identifier (`qq`), falling back to `group`.
    pub fn owner(self) -> &'a str {
        if self.inv.qq.is_empty() {
            &self.inv.group
        } else {
            &self.inv.qq
        }
    }

    /// Returns a human-readable sender label (`user_name` when non-empty, else [`Self::owner`]).
    pub fn sender_label(self) -> &'a str {
        let name = self.inv.user_name.trim();
        if name.is_empty() { self.owner() } else { name }
    }

    /// Returns the originating chat surface (`Http`, `Telegram`, or `Discord`).
    pub const fn surface(self) -> rb_core::Surface {
        self.inv.surface
    }

    /// Reports whether tag `name` is present on this invocation (ASCII case-insensitive).
    pub fn has_tag(self, name: &str) -> bool {
        self.inv.tags.has_ignore_ascii_case(name)
    }

    /// Returns the first value for tag `name`, if provided (ASCII case-insensitive).
    pub fn tag(self, name: &str) -> Option<&'a str> {
        self.inv.tags.first_ignore_ascii_case(name)
    }

    /// Short-circuits with a plain text reply.
    #[allow(
        clippy::unnecessary_wraps,
        reason = "ergonomic SkillOutcome helper matching Result<SkillOutcome> handlers"
    )]
    pub fn reply(self, text: impl Into<Cow<'static, str>>) -> Result<SkillOutcome> {
        Ok(SkillOutcome::Reply(Reply::text(text)))
    }

    /// Short-circuits with a Markdown-formatted reply.
    #[allow(
        clippy::unnecessary_wraps,
        reason = "ergonomic SkillOutcome helper matching Result<SkillOutcome> handlers"
    )]
    pub fn reply_markdown(self, text: impl Into<Cow<'static, str>>) -> Result<SkillOutcome> {
        Ok(SkillOutcome::Reply(Reply::markdown(text)))
    }

    /// Short-circuits with a text reply and inline action buttons.
    #[allow(
        clippy::unnecessary_wraps,
        reason = "ergonomic SkillOutcome helper matching Result<SkillOutcome> handlers"
    )]
    pub fn reply_buttons(
        self,
        text: impl Into<Cow<'static, str>>,
        buttons: Vec<Vec<ActionButton>>,
    ) -> Result<SkillOutcome> {
        Ok(SkillOutcome::Reply(Reply::text_with_buttons(text, buttons)))
    }

    /// Short-circuits with a JSON payload reply.
    #[allow(
        clippy::unnecessary_wraps,
        reason = "ergonomic SkillOutcome helper matching Result<SkillOutcome> handlers"
    )]
    pub const fn reply_json(self, val: serde_json::Value) -> Result<SkillOutcome> {
        Ok(SkillOutcome::Reply(Reply::Json(val)))
    }

    /// Serializes `val` to JSON and short-circuits with a JSON payload reply.
    pub fn reply_json_of(self, val: &impl Serialize) -> Result<SkillOutcome> {
        let json = serde_json::to_value(val)
            .map_err(|e| DomainError::internal(format!("encode skill json: {e}")))?;
        self.reply_json(json)
    }

    /// Short-circuits with one or more image URLs and an optional text caption.
    #[allow(
        clippy::unnecessary_wraps,
        reason = "ergonomic SkillOutcome helper matching Result<SkillOutcome> handlers"
    )]
    pub fn reply_images(self, urls: Vec<String>, text: impl Into<String>) -> Result<SkillOutcome> {
        Ok(SkillOutcome::Reply(Reply::images(urls, text.into())))
    }

    /// Emits a Stage-2 prompt enrichment patch.
    #[allow(
        clippy::unnecessary_wraps,
        reason = "ergonomic SkillOutcome helper matching Result<SkillOutcome> handlers"
    )]
    pub fn prompt(self, patch: PromptPatch) -> Result<SkillOutcome> {
        Ok(SkillOutcome::prompt(patch))
    }

    /// Bounded SSRF-validated GET using the public HTTP client (`4 MiB` cap).
    pub async fn get_bytes(self, url: &str, headers: &[(&str, &str)]) -> Result<Bytes> {
        self.get_bytes_limited(url, headers, MAX_SKILL_RESP_BYTES)
            .await
    }

    /// Bounded SSRF-validated GET with explicit `max_bytes` using the public HTTP client.
    pub async fn get_bytes_limited(
        self,
        url: &str,
        headers: &[(&str, &str)],
        max_bytes: usize,
    ) -> Result<Bytes> {
        self.rt
            .http
            .public_get_bytes(url, headers, SKILL_REQ_TIMEOUT, max_bytes)
            .await
    }

    /// Bounded SSRF-validated GET + JSON decode with explicit `max_bytes`.
    pub async fn get_public_json_limited<T: DeserializeOwned>(
        self,
        url: &str,
        headers: &[(&str, &str)],
        max_bytes: usize,
    ) -> Result<T> {
        self.rt
            .http
            .public_get_json(url, headers, SKILL_REQ_TIMEOUT, max_bytes)
            .await
    }

    /// Bounded SSRF-validated GET + JSON decode using the public HTTP client.
    pub async fn get_json<T: DeserializeOwned>(self, url: &str) -> Result<T> {
        self.get_json_with(url, &[]).await
    }

    /// Bounded SSRF-validated GET with custom headers + JSON decode using the public HTTP client.
    pub async fn get_json_with<T: DeserializeOwned>(
        self,
        url: &str,
        headers: &[(&str, &str)],
    ) -> Result<T> {
        self.get_public_json_limited(url, headers, MAX_SKILL_RESP_BYTES)
            .await
    }

    /// Bounded GET against the GitHub REST API with same-origin redirect pinning and optional `GITHUB_TOKEN`.
    pub async fn get_github_json<T: DeserializeOwned>(self, url: &str) -> Result<T> {
        self.rt
            .http
            .get_github_json(url, self.rt.cfg.integrations.github_token.as_str())
            .await
    }

    /// Bounded SSRF-validated POST (with optional JSON body) + JSON decode using the public HTTP client.
    pub async fn post_json<B: Serialize, T: DeserializeOwned>(
        self,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&B>,
    ) -> Result<T> {
        self.post_public_json_timeout(url, headers, body, SKILL_REQ_TIMEOUT)
            .await
    }

    /// Bounded SSRF-validated POST with an explicit timeout and optional JSON body.
    pub async fn post_public_json_timeout<B: Serialize, T: DeserializeOwned>(
        self,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&B>,
        timeout: std::time::Duration,
    ) -> Result<T> {
        self.rt
            .http
            .public_post_json(url, headers, body, timeout, MAX_SKILL_RESP_BYTES)
            .await
    }

    /// Queries Alibaba Cloud BSS balance via [`Runtime::query_aliyun_balance`].
    pub async fn query_aliyun_balance(self) -> Result<String> {
        self.rt.query_aliyun_balance().await
    }
}
