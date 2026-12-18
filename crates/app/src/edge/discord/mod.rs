//! Discord Bot Gateway v10 + REST adapter sharing [`Engine`] with Telegram & HTTP.

pub mod api;
pub mod gateway;
pub mod parse;
pub mod stream;
pub mod types;

use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures_util::FutureExt as _;
use parking_lot::RwLock;
use rb_core::i18n::{Locale, LocaleTable, render};
use rb_core::{ActionButton, DomainError, Request, Result, SessionKey, Surface};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tracing::Instrument as _;

use crate::edge::common::{CallbackLimit, build_card_suggestion_rows, parse_card_callback};
use crate::edge::discord::api::DiscordApi;
use crate::edge::discord::parse::{
    DiscordCommand, channel_group, parse_interaction, parse_message, user_qq,
};
use crate::edge::discord::types::{DcInteraction, DcMessage};
use crate::engine::Engine;
use crate::infra::CardRenderOutput;
use crate::skills::{CallbackAction, decode_callback_action};

const MAX_DISCORD_FILE_BYTES: usize = 12 << 20;
const MAX_DISCORD_CONCURRENT_JOBS: usize = 64;

struct DiscordText {
    card_choose: &'static str,
    busy: &'static str,
}

static TEXT: LocaleTable<DiscordText> = LocaleTable {
    zh: &DiscordText {
        card_choose: "🔍 找到多张相关卡牌「{query}」，请点击选择：",
        busy: "⏳ 当前请求较多，请稍后再试。",
    },
    en: &DiscordText {
        card_choose: "🔍 Multiple cards matched \"{query}\"; click to choose:",
        busy: "⏳ Server is busy right now, please try again shortly.",
    },
};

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
            self.engine.tasks().spawn(async move {
                if let Err(err) = api.register_global_commands(&app_id).await {
                    tracing::warn!(%err, "discord register global slash commands failed");
                }
            });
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
            "discord.message",
            otel.kind = "consumer",
            trace_id = tracing::field::Empty,
            channel_id = %msg.channel_id
        );
        crate::infra::otel::record_span_trace_id(&span);
        let bot = Arc::clone(self);
        let msg_id = msg.id;
        self.engine.tasks().spawn(
            async move {
                let _permit = permit;
                if AssertUnwindSafe(bot.process_message(msg_id.clone(), cmd))
                    .catch_unwind()
                    .await
                    .is_err()
                {
                    tracing::error!(message_id = %msg_id, "discord message handler panicked");
                }
            }
            .instrument(span),
        );
    }

    pub(crate) fn spawn_interaction(self: &Arc<Self>, inter: DcInteraction) {
        let Some(cmd) = parse_interaction(&inter) else {
            return;
        };
        let Ok(permit) = self.semaphore.clone().try_acquire_owned() else {
            let bot = Arc::clone(self);
            let inter_id = inter.id;
            let token = inter.token;
            self.engine.tasks().spawn(async move {
                let loc = match &cmd {
                    DiscordCommand::SlashCard { locale, .. } => *locale,
                    DiscordCommand::SlashX { req, .. } => {
                        bot.effective_locale(&req.qq, &req.group, &req.msg).await
                    }
                    DiscordCommand::Button {
                        user_id,
                        guild_id,
                        channel_id,
                        ..
                    } => {
                        bot.effective_locale(
                            &user_qq(user_id),
                            &channel_group(guild_id.as_deref(), channel_id),
                            "",
                        )
                        .await
                    }
                    DiscordCommand::MessageX { .. } | DiscordCommand::MessageCard { .. } => {
                        Locale::default()
                    }
                };
                let busy = TEXT.get(loc).busy;
                let _ = bot
                    .api
                    .respond_interaction_ephemeral(&inter_id, &token, busy)
                    .await;
            });
            return;
        };
        let span = tracing::info_span!(
            "discord.interaction",
            otel.kind = "consumer",
            trace_id = tracing::field::Empty,
            kind = inter.kind
        );
        crate::infra::otel::record_span_trace_id(&span);
        let bot = Arc::clone(self);
        let inter_id = inter.id;
        let inter_app_id = inter.application_id;
        self.engine.tasks().spawn(
            async move {
                let _permit = permit;
                if AssertUnwindSafe(bot.process_interaction(inter_id.clone(), inter_app_id, cmd))
                    .catch_unwind()
                    .await
                    .is_err()
                {
                    tracing::error!(
                        interaction_id = %inter_id,
                        "discord interaction handler panicked"
                    );
                }
            }
            .instrument(span),
        );
    }

    async fn effective_locale(&self, qq: &str, group: &str, msg: &str) -> Locale {
        if let Some(loc) = rb_core::dsl::peek_raw_header_locale(msg) {
            return loc;
        }
        let qq_owned = qq.to_string();
        let group_owned = group.to_string();
        self.engine
            .db()
            .read(move |db| {
                db.prefs().effective(SessionKey {
                    qq: &qq_owned,
                    group: &group_owned,
                })
            })
            .await
            .ok()
            .and_then(|p| p.lang)
            .unwrap_or_default()
    }

    async fn process_message(&self, msg_id: String, cmd: DiscordCommand) {
        let Some(lease) = self.engine.guards().dedup.claim(&format!("dc:{msg_id}")) else {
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
                    let loc = self.effective_locale(&req.qq, &req.group, &req.msg).await;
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
                            let err_msg = err.render(loc);
                            let _ = self
                                .api
                                .send_message(&channel_id, Some(&message_id), &err_msg, &[])
                                .await;
                            return;
                        }
                    }
                }
                let turn_stream = self.engine.run_stream(req);
                stream::deliver_channel_stream(&self.api, &channel_id, &message_id, turn_stream)
                    .await;
            }
            DiscordCommand::SlashX { .. }
            | DiscordCommand::SlashCard { .. }
            | DiscordCommand::Button { .. } => {}
        }

        lease.commit();
    }

    async fn process_interaction(&self, inter_id: String, mut app_id: String, cmd: DiscordCommand) {
        let Some(lease) = self
            .engine
            .guards()
            .dedup
            .claim(&format!("dc_int:{inter_id}"))
        else {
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
                req,
            } => {
                if self
                    .api
                    .defer_interaction(&interaction_id, &token, false)
                    .await
                    .is_ok()
                {
                    let turn_stream = self
                        .engine
                        .run_stream_with_hard_cap(req, Some(Duration::from_mins(14)));
                    stream::deliver_interaction_stream(&self.api, &app_id, &token, turn_stream)
                        .await;
                }
            }
            DiscordCommand::SlashCard {
                interaction_id,
                token,
                qq,
                is_chs,
                query,
                locale,
            } => {
                if self
                    .api
                    .defer_interaction(&interaction_id, &token, false)
                    .await
                    .is_ok()
                {
                    self.handle_interaction_card(&qq, &app_id, &token, is_chs, &query, locale)
                        .await;
                }
            }
            DiscordCommand::Button {
                interaction_id,
                token,
                channel_id,
                guild_id,
                user_id,
                user_name,
                custom_id,
            } => {
                let is_card = custom_id.starts_with("c:") || custom_id.starts_with("card:");
                if self
                    .api
                    .defer_interaction(&interaction_id, &token, !is_card)
                    .await
                    .is_ok()
                {
                    self.handle_button(
                        &app_id,
                        &token,
                        &channel_id,
                        guild_id.as_deref(),
                        &user_id,
                        user_name,
                        &custom_id,
                    )
                    .await;
                }
            }
            DiscordCommand::MessageX { .. } | DiscordCommand::MessageCard { .. } => {}
        }

        lease.commit();
    }

    async fn render_card_or_suggestions(
        &self,
        qq: &str,
        is_chs: bool,
        query: &str,
        loc: Locale,
    ) -> Result<CardRenderResult> {
        self.engine.check_rate_limit(qq, loc)?;
        if query.trim().is_empty() {
            let cmd = if is_chs { "/7s" } else { "/card" };
            return Err(DomainError::bad_input(rb_core::ui::usage(
                loc,
                &format!("{cmd} <card>"),
                &format!("{cmd} Klee"),
                &[],
            )));
        }
        let output = self
            .engine
            .runtime()
            .cards
            .render_card(query, is_chs)
            .await
            .map_err(|e| e.with_locale(loc))?;
        Ok(match output {
            CardRenderOutput::Image(bytes) => CardRenderResult::Image(bytes),
            CardRenderOutput::Suggestions(names) => {
                let rows = build_card_suggestion_rows(&names, is_chs, CallbackLimit::Chars(100));
                let mut prompt = render(TEXT.get(loc).card_choose, &[("query", query)]);
                if rows.is_empty() {
                    prompt.push('\n');
                    prompt.push_str(&names.join(", "));
                }
                CardRenderResult::Suggestions { prompt, rows }
            }
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_channel_card(
        &self,
        qq: &str,
        channel_id: &str,
        reply_to: &str,
        is_chs: bool,
        query: &str,
        loc: Locale,
    ) {
        match self
            .render_card_or_suggestions(qq, is_chs, query, loc)
            .await
        {
            Ok(CardRenderResult::Image(bytes)) => {
                if let Err(err) = self
                    .api
                    .send_file_bytes(channel_id, Some(reply_to), "card.webp", bytes, "")
                    .await
                {
                    let msg = err.render(loc);
                    let _ = self
                        .api
                        .send_message(channel_id, Some(reply_to), &msg, &[])
                        .await;
                }
            }
            Ok(CardRenderResult::Suggestions { prompt, rows }) => {
                let _ = self
                    .api
                    .send_message(channel_id, Some(reply_to), &prompt, &rows)
                    .await;
            }
            Err(err) => {
                let msg = err.render(loc);
                let _ = self
                    .api
                    .send_message(channel_id, Some(reply_to), &msg, &[])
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
        match self
            .render_card_or_suggestions(qq, is_chs, query, loc)
            .await
        {
            Ok(CardRenderResult::Image(bytes)) => {
                if let Err(err) = self
                    .api
                    .edit_interaction_original_file(app_id, token, "card.webp", bytes, "")
                    .await
                {
                    let msg = err.render(loc);
                    let _ = self
                        .api
                        .edit_interaction_original(app_id, token, &msg, &[])
                        .await;
                }
            }
            Ok(CardRenderResult::Suggestions { prompt, rows }) => {
                let _ = self
                    .api
                    .edit_interaction_original(app_id, token, &prompt, &rows)
                    .await;
            }
            Err(err) => {
                let msg = err.render(loc);
                let _ = self
                    .api
                    .edit_interaction_original(app_id, token, &msg, &[])
                    .await;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_button(
        &self,
        app_id: &str,
        token: &str,
        channel_id: &str,
        guild_id: Option<&str>,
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
        let group = channel_group(guild_id, channel_id);
        let res = match action {
            CallbackAction::TodoComplete {
                group_mode,
                id,
                mac,
            } => {
                crate::skills::complete_todo_callback(
                    Arc::clone(self.engine.runtime()),
                    qq,
                    group,
                    group_mode,
                    id,
                    mac,
                )
                .await
            }
            other => {
                let loc = self.effective_locale(&qq, &group, "").await;
                match other.into_verified_command(self.engine.runtime(), &qq, &group, loc) {
                    Ok(Some(cmd_text)) => {
                        self.engine
                            .execute(Request {
                                qq,
                                user_name,
                                group,
                                surface: Surface::Discord,
                                msg: cmd_text,
                                ..Default::default()
                            })
                            .await
                    }
                    Ok(None) => return,
                    Err(err) => Err(err),
                }
            }
        };

        match res {
            Ok(reply) if is_followup => {
                stream::deliver_interaction_followup_reply(&self.api, app_id, token, reply).await;
            }
            Ok(reply) => {
                stream::deliver_interaction_reply(&self.api, app_id, token, reply).await;
            }
            Err(err) => {
                let _ = self
                    .api
                    .send_interaction_ephemeral_followup(app_id, token, &err.user_message(), &[])
                    .await;
            }
        }
    }
}

enum CardRenderResult {
    Image(bytes::Bytes),
    Suggestions {
        prompt: String,
        rows: Vec<Vec<ActionButton>>,
    },
}
