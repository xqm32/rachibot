//! Discord Bot Gateway v10 + REST adapter sharing [`Engine`] with Telegram & HTTP.

pub mod api;
pub mod gateway;
pub mod parse;
pub mod stream;
pub mod types;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use parking_lot::RwLock;
use rb_core::i18n::Locale;
use rb_core::{DomainError, Result, locale_text};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::common::{
    CallbackLimit, CardOutcome, execute_callback_action, parse_card_callback,
    render_card_or_suggestions, spawn_guarded,
};
use crate::discord::api::DiscordApi;
use crate::discord::parse::{
    ContextMenuAction, DiscordCommand, parse_interaction, parse_message, user_qq,
};
use crate::discord::types::{DcInteraction, DcMessage};
use rb_engine::Engine;
use rb_skills::decode_callback_action;

const MAX_DISCORD_FILE_BYTES: usize = 12 << 20;
const MAX_DISCORD_CONCURRENT_JOBS: usize = 64;
const MAX_DISCORD_AUX_JOBS: usize = 16;

locale_text!(TEXT => {
    card_choose: {
        zh: "🔍 找到多张相关卡牌「{query}」，请点击选择：",
        en: "🔍 Multiple cards matched \"{query}\"; click to choose:",
    },
    busy: {
        zh: "⏳ 当前请求较多，请稍后再试。",
        en: "⏳ Server is busy right now, please try again shortly.",
    },
    empty_target: {
        zh: "该消息没有可用的文本或附件内容。",
        en: "That message has no text or supported attachment.",
    },
    ask_attachment: {
        zh: "请描述或分析附件内容。",
        en: "Please describe or analyze the attached file.",
    },
    ask_message: {
        zh: "请解释或回复引用的消息。",
        en: "Please explain or respond to the referenced message.",
    },
});

#[derive(Debug, Default, Clone)]
struct BotIdentity {
    bot_user_id: String,
    app_id: String,
}

/// Discord Bot orchestrator sharing [`Engine`] across Gateway WS and REST delivery.
#[derive(Clone)]
pub struct DiscordBot {
    engine: Arc<Engine>,
    api: DiscordApi,
    raw_token: String,
    semaphore: Arc<Semaphore>,
    aux_semaphore: Arc<Semaphore>,
    identity: Arc<RwLock<BotIdentity>>,
    commands_registered: Arc<AtomicBool>,
}

impl std::fmt::Debug for DiscordBot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiscordBot")
            .field("configured", &self.configured())
            .finish()
    }
}

impl DiscordBot {
    /// Builds a [`DiscordBot`] sharing `engine`'s pooled HTTP client pools.
    pub fn new(engine: Arc<Engine>) -> Self {
        let token = engine
            .config()
            .discord
            .bot_token
            .as_str()
            .trim()
            .to_string();
        let api = DiscordApi::new(&token, engine.runtime().http.clone());
        Self {
            engine,
            api,
            raw_token: token,
            semaphore: Arc::new(Semaphore::new(MAX_DISCORD_CONCURRENT_JOBS)),
            aux_semaphore: Arc::new(Semaphore::new(MAX_DISCORD_AUX_JOBS)),
            identity: Arc::new(RwLock::new(BotIdentity::default())),
            commands_registered: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn configured(&self) -> bool {
        self.api.configured()
    }

    pub(crate) const fn api(&self) -> &DiscordApi {
        &self.api
    }

    pub(crate) fn raw_token(&self) -> &str {
        &self.raw_token
    }

    pub(crate) fn close_timeout(&self) -> std::time::Duration {
        self.engine.config().server.shutdown_budget().gateway_close
    }

    /// Starts the Discord Gateway v10 loop until `cancel` triggers.
    pub async fn run_gateway(self: &Arc<Self>, cancel: CancellationToken) -> Result<()> {
        if !self.configured() {
            return Err(DomainError::unavailable("DISCORD_BOT_TOKEN is not set"));
        }
        gateway::run_gateway_loop(Arc::clone(self), cancel).await
    }

    pub(crate) fn on_ready(&self, bot_user_id: String, app_id: String) {
        {
            let mut id = self.identity.write();
            id.bot_user_id = bot_user_id;
            id.app_id.clone_from(&app_id);
        }
        if !app_id.is_empty() && !self.commands_registered.swap(true, Ordering::AcqRel) {
            let api = self.api.clone();
            let flag = Arc::clone(&self.commands_registered);
            let span = tracing::info_span!(parent: None, "discord.register_commands");
            spawn_guarded(
                self.engine.tasks(),
                span,
                "discord register_global_commands",
                async move {
                    if let Err(err) = api.register_global_commands(&app_id).await {
                        flag.store(false, Ordering::Release);
                        tracing::warn!(error = %err, "discord register global slash commands failed");
                    }
                },
            );
        }
    }

    pub(crate) fn spawn_message(self: &Arc<Self>, msg: DcMessage) {
        let bot_id = self.identity.read().bot_user_id.clone();
        let Some(cmd) = parse_message(&msg, &bot_id) else {
            return;
        };
        let Ok(permit) = self.semaphore.clone().try_acquire_owned() else {
            return;
        };
        let span = tracing::info_span!(
            parent: None,
            "discord.message",
            otel.kind = "consumer",
            trace_id = tracing::field::Empty,
            channel_id = %msg.channel_id
        );
        rb_infra::otel::record_span_trace_id(&span);
        let bot = Arc::clone(self);
        let msg_id = msg.id;
        spawn_guarded(
            self.engine.tasks(),
            span,
            "discord message handler",
            async move {
                let _permit = permit;
                bot.process_message(msg_id, cmd).await;
            },
        );
    }

    pub(crate) fn spawn_interaction(self: &Arc<Self>, inter: DcInteraction) {
        let Some(cmd) = parse_interaction(&inter) else {
            return;
        };
        if let DiscordCommand::Autocomplete {
            interaction_id,
            token,
            command,
            option,
            focused_value,
            qq,
            group,
        } = cmd
        {
            let Ok(aux_permit) = self.aux_semaphore.clone().try_acquire_owned() else {
                return;
            };
            let bot = Arc::clone(self);
            let span =
                tracing::info_span!(parent: None, "discord.autocomplete", command = %command);
            spawn_guarded(
                self.engine.tasks(),
                span,
                "discord autocomplete handler",
                async move {
                    let _aux_permit = aux_permit;
                    bot.handle_autocomplete(
                        &interaction_id,
                        &token,
                        &command,
                        &option,
                        &focused_value,
                        &qq,
                        &group,
                    )
                    .await;
                },
            );
            return;
        }
        let Ok(permit) = self.semaphore.clone().try_acquire_owned() else {
            let Ok(aux_permit) = self.aux_semaphore.clone().try_acquire_owned() else {
                return;
            };
            let api = self.api.clone();
            let inter_id = inter.id;
            let token = inter.token;
            let loc = match &cmd {
                DiscordCommand::SlashCard { locale, .. } => *locale,
                DiscordCommand::SlashX { req, .. } => {
                    rb_core::dsl::peek_raw_header_locale(&req.msg)
                        .unwrap_or_else(|| req.surface.default_locale())
                }
                DiscordCommand::ContextMenu { .. }
                | DiscordCommand::Button { .. }
                | DiscordCommand::Autocomplete { .. }
                | DiscordCommand::MessageX { .. }
                | DiscordCommand::MessageCard { .. } => rb_core::Surface::Discord.default_locale(),
            };
            let span = tracing::info_span!(parent: None, "discord.interaction_busy");
            spawn_guarded(
                self.engine.tasks(),
                span,
                "discord busy responder",
                async move {
                    let _aux_permit = aux_permit;
                    let _ = api
                        .respond_interaction_ephemeral(&inter_id, &token, TEXT.get(loc).busy)
                        .await;
                },
            );
            return;
        };
        let span = tracing::info_span!(
            parent: None,
            "discord.interaction",
            otel.kind = "consumer",
            trace_id = tracing::field::Empty,
            kind = inter.kind
        );
        rb_infra::otel::record_span_trace_id(&span);
        let bot = Arc::clone(self);
        let inter_id = inter.id;
        let inter_app_id = inter.application_id;
        spawn_guarded(
            self.engine.tasks(),
            span,
            "discord interaction handler",
            async move {
                let _permit = permit;
                bot.process_interaction(inter_id, inter_app_id, cmd).await;
            },
        );
    }

    async fn process_message(&self, msg_id: String, cmd: DiscordCommand) {
        let Some(lease) = self.engine.guards().dedup.claim_parts("dc", &msg_id) else {
            self.engine.record_dedup_hit();
            return;
        };

        match cmd {
            DiscordCommand::MessageCard {
                channel_id,
                message_id,
                qq,
                is_chs,
                query,
                locale,
            } => {
                let _ = self.api.trigger_typing(&channel_id).await;
                self.handle_channel_card(&qq, &channel_id, &message_id, is_chs, &query, locale)
                    .await;
            }
            DiscordCommand::MessageX {
                channel_id,
                message_id,
                mut req,
                attachment,
            } => {
                if let Some((att_url, hint_mime, att_size)) = attachment {
                    let loc = self
                        .engine
                        .effective_locale(&req.qq, &req.group, &req.msg, req.surface)
                        .await;
                    if !self.engine.guards().limiter.would_allow(&req.qq)
                        && let Err(err) = self.engine.check_rate_limit(&req.qq, loc)
                    {
                        let msg = err.render(loc);
                        let _ = self
                            .api
                            .send_message(&channel_id, Some(&message_id), &msg, &[], &[])
                            .await;
                        lease.commit();
                        return;
                    }
                    let _ = self.api.trigger_typing(&channel_id).await;
                    match self
                        .api
                        .download_attachment(
                            &att_url,
                            hint_mime.as_deref(),
                            Some(att_size),
                            MAX_DISCORD_FILE_BYTES,
                        )
                        .await
                    {
                        Ok((bytes, mime)) => {
                            req.image_data = Some(bytes);
                            req.image_mime = Some(mime);
                        }
                        Err(err) => {
                            lease.commit();
                            let err_msg = crate::common::safe_user_error(&err, Some(loc));
                            let _ = self
                                .api
                                .send_message(
                                    &channel_id,
                                    Some(&message_id),
                                    err_msg.as_ref(),
                                    &[],
                                    &[],
                                )
                                .await;
                            return;
                        }
                    }
                }
                let turn_stream = self.engine.run_stream(req).await;
                stream::deliver_channel_stream(&self.api, &channel_id, &message_id, turn_stream)
                    .await;
            }
            DiscordCommand::SlashX { .. }
            | DiscordCommand::ContextMenu { .. }
            | DiscordCommand::SlashCard { .. }
            | DiscordCommand::Button { .. }
            | DiscordCommand::Autocomplete { .. } => {}
        }

        lease.commit();
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "internal Discord autocomplete handler mirrors parsed interaction fields"
    )]
    async fn handle_autocomplete(
        &self,
        interaction_id: &str,
        token: &str,
        command: &str,
        _option: &str,
        focused_value: &str,
        qq: &str,
        group: &str,
    ) {
        use rb_core::Surface;

        let trimmed = focused_value.trim_start();
        let choices = if trimmed.contains(char::is_whitespace) {
            Vec::new()
        } else {
            match command {
                "help" => {
                    let loc = self
                        .engine
                        .effective_locale(qq, group, "", Surface::Discord)
                        .await;
                    rb_skills::autocomplete_help_topics(trimmed, loc, 25)
                }
                "x" => {
                    if let Some(raw_prefix) = trimmed.strip_prefix('/') {
                        let needle = raw_prefix.to_ascii_lowercase();
                        let aliases = self.engine.list_aliases("", 256).await.unwrap_or_default();
                        let mut prefix_hits = Vec::new();
                        let mut contains_hits = Vec::new();
                        for (name, value) in aliases {
                            let val = format!("/{name}");
                            let name_lower = name.to_ascii_lowercase();
                            let label = format!(
                                "/{name} -> {}",
                                rb_core::media::truncate_chars(&value, 60)
                            );
                            if needle.is_empty() || name_lower.starts_with(&needle) {
                                prefix_hits.push((label, val));
                            } else if name_lower.contains(&needle)
                                || value.to_ascii_lowercase().contains(&needle)
                            {
                                contains_hits.push((label, val));
                            }
                        }
                        prefix_hits.extend(contains_hits);
                        prefix_hits.truncate(25);
                        prefix_hits
                    } else if let Some(raw_prefix) = trimmed.strip_prefix('#') {
                        let needle = raw_prefix.to_ascii_lowercase();
                        let prompts = self.engine.list_prompts("", 256).await.unwrap_or_default();
                        let mut prefix_hits = Vec::new();
                        let mut contains_hits = Vec::new();
                        for name in prompts {
                            let name_lower = name.to_ascii_lowercase();
                            let tag = format!("#{name}");
                            if needle.is_empty() || name_lower.starts_with(&needle) {
                                prefix_hits.push((tag.clone(), tag));
                            } else if name_lower.contains(&needle) {
                                contains_hits.push((tag.clone(), tag));
                            }
                        }
                        prefix_hits.extend(contains_hits);
                        prefix_hits.truncate(25);
                        prefix_hits
                    } else {
                        let loc = self
                            .engine
                            .effective_locale(qq, group, "", Surface::Discord)
                            .await;
                        let needle = trimmed.to_ascii_lowercase();
                        let aliases = self.engine.list_aliases("", 256).await.unwrap_or_default();
                        let mut prefix_hits = Vec::new();
                        let mut contains_hits = Vec::new();
                        for (name, value) in aliases {
                            let val = format!("/{name}");
                            let name_lower = name.to_ascii_lowercase();
                            let label = format!(
                                "/{name} -> {}",
                                rb_core::media::truncate_chars(&value, 60)
                            );
                            if needle.is_empty() || name_lower.starts_with(&needle) {
                                prefix_hits.push((label, val));
                            } else if name_lower.contains(&needle)
                                || val.to_ascii_lowercase().contains(&needle)
                            {
                                contains_hits.push((label, val));
                            }
                        }
                        prefix_hits.extend(contains_hits);
                        let mut out = Vec::with_capacity(25);
                        let mut seen = std::collections::HashSet::new();
                        for (label, val) in prefix_hits {
                            if seen.insert(val.clone()) {
                                out.push((label, val));
                                if out.len() >= 25 {
                                    break;
                                }
                            }
                        }
                        if out.len() < 25 {
                            for (label, val) in
                                rb_skills::autocomplete_skill_commands(trimmed, loc, 25 - out.len())
                            {
                                if seen.insert(val.clone()) {
                                    out.push((label, val));
                                    if out.len() >= 25 {
                                        break;
                                    }
                                }
                            }
                        }
                        out
                    }
                }
                _ => Vec::new(),
            }
        };
        if let Err(err) = self
            .api
            .respond_autocomplete(interaction_id, token, &choices)
            .await
        {
            tracing::debug!(error = %err, command, "discord respond_autocomplete failed");
        }
    }

    async fn run_slash_x(
        &self,
        interaction_id: &str,
        app_id: &str,
        token: &str,
        channel_id: &str,
        mut req: rb_core::Request,
        attachment: Option<(String, Option<String>, u64)>,
    ) {
        if let Err(err) = self
            .api
            .defer_interaction(interaction_id, token, false)
            .await
        {
            tracing::warn!(error = %err, interaction_id, "discord defer_interaction failed");
            return;
        }
        if let Some((att_url, hint_mime, att_size)) = attachment {
            let loc = self
                .engine
                .effective_locale(&req.qq, &req.group, &req.msg, req.surface)
                .await;
            if !self.engine.guards().limiter.would_allow(&req.qq)
                && let Err(err) = self.engine.check_rate_limit(&req.qq, loc)
            {
                let msg = err.render(loc);
                let _ = self
                    .api
                    .edit_interaction_original(app_id, token, &msg, &[], &[])
                    .await;
                return;
            }
            match self
                .api
                .download_attachment(
                    &att_url,
                    hint_mime.as_deref(),
                    Some(att_size),
                    MAX_DISCORD_FILE_BYTES,
                )
                .await
            {
                Ok((bytes, mime)) => {
                    req.image_data = Some(bytes);
                    req.image_mime = Some(mime);
                }
                Err(err) => {
                    let err_msg = crate::common::safe_user_error(&err, Some(loc));
                    let _ = self
                        .api
                        .edit_interaction_original(app_id, token, err_msg.as_ref(), &[], &[])
                        .await;
                    return;
                }
            }
        }
        let turn_stream = self
            .engine
            .run_stream_with_hard_cap(req, Some(Duration::from_mins(14)))
            .await;
        let fallback_ch = (!channel_id.is_empty()).then_some(channel_id);
        stream::deliver_interaction_stream(&self.api, app_id, token, fallback_ch, turn_stream)
            .await;
    }

    async fn process_interaction(&self, inter_id: String, mut app_id: String, cmd: DiscordCommand) {
        let Some(lease) = self.engine.guards().dedup.claim_parts("dc_int", &inter_id) else {
            self.engine.record_dedup_hit();
            return;
        };

        if app_id.is_empty() {
            app_id = self.identity.read().app_id.clone();
        }
        if app_id.is_empty() {
            app_id = self.identity.read().bot_user_id.clone();
        }

        match cmd {
            DiscordCommand::SlashX {
                interaction_id,
                token,
                channel_id,
                req,
                attachment,
            } => {
                self.run_slash_x(
                    &interaction_id,
                    &app_id,
                    &token,
                    &channel_id,
                    req,
                    attachment,
                )
                .await;
            }
            DiscordCommand::ContextMenu {
                interaction_id,
                token,
                channel_id,
                action,
                mut req,
                attachment,
            } => {
                let loc = self
                    .engine
                    .effective_locale(&req.qq, &req.group, "", req.surface)
                    .await;
                if req.ref_text.trim().is_empty() && attachment.is_none() {
                    let _ = self
                        .api
                        .respond_interaction_ephemeral(
                            &interaction_id,
                            &token,
                            TEXT.get(loc).empty_target,
                        )
                        .await;
                    lease.commit();
                    return;
                }
                req.msg = match action {
                    ContextMenuAction::AskRachibot => {
                        let txt = TEXT.get(loc);
                        if req.ref_text.trim().is_empty() {
                            txt.ask_attachment.to_string()
                        } else {
                            txt.ask_message.to_string()
                        }
                    }
                    ContextMenuAction::AddToTodo => "todo add".to_string(),
                };
                self.run_slash_x(
                    &interaction_id,
                    &app_id,
                    &token,
                    &channel_id,
                    req,
                    attachment,
                )
                .await;
            }
            DiscordCommand::SlashCard {
                interaction_id,
                token,
                qq,
                is_chs,
                query,
                locale,
            } => {
                if let Err(err) = self
                    .api
                    .defer_interaction(&interaction_id, &token, false)
                    .await
                {
                    tracing::warn!(error = %err, interaction_id, "discord defer_interaction failed");
                    lease.commit();
                    return;
                }
                self.handle_interaction_card(&qq, &app_id, &token, is_chs, &query, locale)
                    .await;
            }
            DiscordCommand::Button {
                interaction_id,
                token,
                group,
                user_id,
                user_name,
                custom_id,
            } => {
                let is_card = crate::common::parse_card_callback(&custom_id).is_some();
                if let Err(err) = self
                    .api
                    .defer_interaction(&interaction_id, &token, !is_card)
                    .await
                {
                    tracing::warn!(error = %err, interaction_id, "discord defer_interaction failed");
                    lease.commit();
                    return;
                }
                self.handle_button(&app_id, &token, group, &user_id, user_name, &custom_id)
                    .await;
            }
            DiscordCommand::MessageX { .. }
            | DiscordCommand::MessageCard { .. }
            | DiscordCommand::Autocomplete { .. } => {}
        }

        lease.commit();
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "internal Discord interaction/card handler mirrors event fields"
    )]
    async fn handle_channel_card(
        &self,
        qq: &str,
        channel_id: &str,
        reply_to: &str,
        is_chs: bool,
        query: &str,
        loc: Locale,
    ) {
        match render_card_or_suggestions(
            &self.engine,
            qq,
            is_chs,
            query,
            loc,
            CallbackLimit::Chars(100),
            TEXT.get(loc).card_choose,
        )
        .await
        {
            Ok(CardOutcome::Image(bytes)) => {
                if let Err(err) = self
                    .api
                    .send_file_bytes(channel_id, Some(reply_to), "card.webp", bytes, "")
                    .await
                {
                    let msg = crate::common::safe_user_error(&err, Some(loc));
                    let _ = self
                        .api
                        .send_message(channel_id, Some(reply_to), msg.as_ref(), &[], &[])
                        .await;
                }
            }
            Ok(CardOutcome::Suggestions { prompt, rows }) => {
                let _ = self
                    .api
                    .send_message(channel_id, Some(reply_to), &prompt, &[], &rows)
                    .await;
            }
            Err(err) => {
                let msg = crate::common::safe_user_error(&err, Some(loc));
                let _ = self
                    .api
                    .send_message(channel_id, Some(reply_to), msg.as_ref(), &[], &[])
                    .await;
            }
        }
    }

    async fn handle_interaction_card(
        &self,
        qq: &str,
        app_id: &str,
        token: &str,
        is_chs: bool,
        query: &str,
        loc: Locale,
    ) {
        match render_card_or_suggestions(
            &self.engine,
            qq,
            is_chs,
            query,
            loc,
            CallbackLimit::Chars(100),
            TEXT.get(loc).card_choose,
        )
        .await
        {
            Ok(CardOutcome::Image(bytes)) => {
                if let Err(err) = self
                    .api
                    .edit_interaction_original_file(app_id, token, "card.webp", bytes, "")
                    .await
                {
                    let msg = crate::common::safe_user_error(&err, Some(loc));
                    let _ = self
                        .api
                        .edit_interaction_original(app_id, token, msg.as_ref(), &[], &[])
                        .await;
                }
            }
            Ok(CardOutcome::Suggestions { prompt, rows }) => {
                let _ = self
                    .api
                    .edit_interaction_original(app_id, token, &prompt, &[], &rows)
                    .await;
            }
            Err(err) => {
                let msg = crate::common::safe_user_error(&err, Some(loc));
                let _ = self
                    .api
                    .edit_interaction_original(app_id, token, msg.as_ref(), &[], &[])
                    .await;
            }
        }
    }

    async fn handle_button(
        &self,
        app_id: &str,
        token: &str,
        group: String,
        user_id: &str,
        user_name: String,
        custom_id: &str,
    ) {
        let qq = user_qq(user_id);
        if let Some((is_chs, loc, card_name)) = parse_card_callback(custom_id) {
            self.handle_interaction_card(&qq, app_id, token, is_chs, card_name, loc)
                .await;
            return;
        }

        let Some(action) = decode_callback_action(custom_id) else {
            return;
        };
        let is_followup = action.is_followup();
        let Some(res) = execute_callback_action(
            &self.engine,
            action,
            qq,
            user_name,
            group,
            rb_core::Surface::Discord,
        )
        .await
        else {
            return;
        };

        match res {
            Ok(reply) if is_followup => {
                stream::deliver_interaction_followup_reply(&self.api, app_id, token, reply).await;
            }
            Ok(reply) => {
                stream::deliver_interaction_update_reply(&self.api, app_id, token, reply).await;
            }
            Err(err) => {
                let msg = crate::common::safe_user_error(&err, None);
                let _ = self
                    .api
                    .send_interaction_ephemeral_followup(app_id, token, msg.as_ref(), &[], &[])
                    .await;
            }
        }
    }
}
