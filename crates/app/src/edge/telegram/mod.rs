//! Telegram Bot webhook/long-polling coordinator with progressive streaming and `/7s` / `/card`.

pub mod api;
pub mod html;
pub mod parse;
pub mod stream;
pub mod types;

use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use futures_util::FutureExt as _;
use parking_lot::RwLock;
use rb_core::i18n::{Locale, LocaleTable, render};
use rb_core::media::{truncate_utf16, utf16_len};
use rb_core::{Request, Result, Surface};
use tracing::Instrument as _;

struct TelegramText {
    welcome: &'static str,
    card_choose: &'static str,
}

static TEXT: LocaleTable<TelegramText> = LocaleTable {
    zh: &TelegramText {
        welcome: "👋 欢迎使用 rachibot！\n• 对话：/x/g 你好（私聊可直接发消息，支持图片、PDF 与回复上下文）\n• 链接：/x#links <链接> 总结网页或 PDF\n• 卡牌：/7s <卡牌> · /card <card>\n• 语言：/x lang en | /x lang zh（单次覆盖：/x#en / /x#zh）\n• 指南：/x help（/x help <问题> 可直接问 AI）",
        card_choose: "🔍 找到多张相关卡牌「{query}」，请点击选择：",
    },
    en: &TelegramText {
        welcome: "👋 Welcome to rachibot!\n• Chat: /x/g hello (DM works without /x; supports images, PDFs & reply context)\n• Links: /x#links <url> summarize web pages or PDFs\n• Cards: /7s <card> · /card <card>\n• Language: /x lang en | /x lang zh (one-off: /x#en / /x#zh)\n• Guide: /x help (/x help <question> asks AI directly)",
        card_choose: "🔍 Multiple cards matched \"{query}\"; tap to choose:",
    },
};
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use tokio_util::sync::CancellationToken;

use crate::edge::common::{CallbackLimit, build_card_suggestion_rows, parse_card_callback};
use crate::edge::telegram::api::TelegramApi;
use crate::edge::telegram::html::{
    MAX_TELEGRAM_CHARS, html_has_visible_text, markdown_to_telegram_html,
};
use crate::edge::telegram::parse::{BotCommand, chat_group, message_has_at_mention, parse_update};
use crate::edge::telegram::types::{ReplyTarget, TgChat, Update};
use crate::engine::Engine;
use crate::infra::CardRenderOutput;
use crate::skills::{CallbackAction, decode_callback_action};

const MAX_TELEGRAM_FILE_BYTES: usize = 12 << 20;
const MAX_BOT_CONCURRENT_JOBS: usize = 64;

/// Telegram Bot orchestrator sharing [`Engine`] across HTTP webhooks and long polling.
#[derive(Debug, Clone)]
pub struct TelegramBot {
    engine: Arc<Engine>,
    api: TelegramApi,
    semaphore: Arc<Semaphore>,
    bot_username: Arc<RwLock<Option<String>>>,
    get_me_lock: Arc<AsyncMutex<()>>,
}

impl TelegramBot {
    /// Builds a [`TelegramBot`] sharing `engine`'s runtime HTTP client pool.
    pub fn new(engine: Arc<Engine>) -> Self {
        let token = engine.config().telegram.bot_token.as_str();
        let api = TelegramApi::new(token, engine.runtime().http.clone());
        Self {
            engine,
            api,
            semaphore: Arc::new(Semaphore::new(MAX_BOT_CONCURRENT_JOBS)),
            bot_username: Arc::new(RwLock::new(None)),
            get_me_lock: Arc::new(AsyncMutex::new(())),
        }
    }

    pub fn configured(&self) -> bool {
        self.api.configured()
    }

    /// Non-blocking webhook dispatcher (`503` backpressure when concurrency permits are exhausted).
    pub fn try_handle_update(self: &Arc<Self>, upd: Update) -> bool {
        if upd.message.is_none() && upd.callback_query.is_none() {
            return true;
        }
        let Ok(permit) = self.semaphore.clone().try_acquire_owned() else {
            return false;
        };
        let update_id = upd.update_id;
        let span = tracing::info_span!(
            "telegram.update",
            otel.kind = "consumer",
            trace_id = tracing::field::Empty,
            update_id
        );
        crate::infra::otel::record_span_trace_id(&span);
        let bot = Arc::clone(self);
        self.engine.tasks().spawn(
            async move {
                let _permit = permit;
                if AssertUnwindSafe(bot.process_update(upd))
                    .catch_unwind()
                    .await
                    .is_err()
                {
                    tracing::error!(update_id, "telegram update handler panicked");
                }
            }
            .instrument(span),
        );
        true
    }

    /// Bounded async dispatcher used by the `getUpdates` long-polling loop.
    pub async fn handle_update(self: &Arc<Self>, upd: Update) {
        if upd.message.is_none() && upd.callback_query.is_none() {
            return;
        }
        let Ok(permit) = self.semaphore.clone().acquire_owned().await else {
            return;
        };
        let update_id = upd.update_id;
        let span = tracing::info_span!(
            "telegram.update",
            otel.kind = "consumer",
            trace_id = tracing::field::Empty,
            update_id
        );
        crate::infra::otel::record_span_trace_id(&span);
        let bot = Arc::clone(self);
        self.engine.tasks().spawn(
            async move {
                let _permit = permit;
                if AssertUnwindSafe(bot.process_update(upd))
                    .catch_unwind()
                    .await
                    .is_err()
                {
                    tracing::error!(update_id, "telegram update handler panicked");
                }
            }
            .instrument(span),
        );
    }

    /// Registers the slash command menu in Telegram (best-effort, non-fatal).
    pub async fn register_commands(&self) {
        if !self.configured() {
            return;
        }
        if let Err(err) = self.api.set_my_commands().await {
            tracing::warn!(%err, "telegram setMyCommands failed");
        }
    }

    /// Runs `getUpdates` long polling until `cancel` is triggered.
    pub async fn run_polling(self: &Arc<Self>, cancel: CancellationToken) -> Result<()> {
        if !self.configured() {
            return Err(rb_core::DomainError::unavailable("BOT_TOKEN is not set"));
        }
        tokio::select! {
            biased;
            () = cancel.cancelled() => return Ok(()),
            () = self.register_commands() => {}
        }
        let mut offset: i64 = self
            .engine
            .db()
            .read(|db| {
                db.namespace::<i64>("_sys")
                    .get("telegram", "polling_offset", 0)
            })
            .await
            .ok()
            .flatten()
            .unwrap_or(0)
            .max(0);
        let mut retry_delay = Duration::from_secs(1);

        loop {
            if cancel.is_cancelled() {
                return Ok(());
            }
            let updates = tokio::select! {
                res = self.api.get_updates(offset, 30) => match res {
                    Ok(list) => {
                        retry_delay = Duration::from_secs(1);
                        list
                    }
                    Err(err) => {
                        tracing::error!(%err, "telegram getUpdates failed");
                        let wait = rb_core::media::jitter_duration(retry_delay / 2, retry_delay);
                        tokio::select! {
                            () = tokio::time::sleep(wait) => {}
                            () = cancel.cancelled() => return Ok(()),
                        }
                        retry_delay = (retry_delay * 2).min(Duration::from_secs(30));
                        continue;
                    }
                },
                () = cancel.cancelled() => return Ok(()),
            };

            let batch_start = offset;
            let mut cancelled = false;
            for upd in updates {
                let next_off = upd.update_id.saturating_add(1);
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => {
                        cancelled = true;
                        break;
                    }
                    () = self.handle_update(upd) => {
                        if next_off > offset {
                            offset = next_off;
                        }
                    }
                }
            }
            if offset > batch_start
                && let Err(err) = self
                    .engine
                    .db()
                    .write(move |db| {
                        db.namespace::<i64>("_sys")
                            .set("telegram", "polling_offset", &offset, 0)
                    })
                    .await
            {
                tracing::warn!(%err, "failed to persist telegram polling offset");
            }
            if cancelled {
                return Ok(());
            }
        }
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
                db.prefs().effective(rb_core::SessionKey {
                    qq: &qq_owned,
                    group: &group_owned,
                })
            })
            .await
            .ok()
            .and_then(|p| p.lang)
            .unwrap_or_default()
    }

    async fn resolve_bot_username(&self, upd: &Update) -> String {
        if let Some(cached) = self.bot_username.read().as_ref() {
            return cached.clone();
        }
        if let Some(msg) = &upd.message
            && !message_has_at_mention(msg)
        {
            return String::new();
        }
        if !self.api.configured() {
            return String::new();
        }
        let _guard = self.get_me_lock.lock().await;
        if let Some(cached) = self.bot_username.read().as_ref() {
            return cached.clone();
        }
        match self.api.get_me().await {
            Ok(username) if !username.is_empty() => {
                *self.bot_username.write() = Some(username.clone());
                username
            }
            Ok(_) => String::new(),
            Err(err) => {
                tracing::warn!(%err, "telegram getMe failed");
                String::new()
            }
        }
    }

    async fn process_update(&self, upd: Update) {
        let lease = if upd.update_id > 0 {
            let Some(lease) = self
                .engine
                .guards()
                .dedup
                .claim(&format!("tg:{}", upd.update_id))
            else {
                self.engine.record_dedup_hit();
                return;
            };
            Some(lease)
        } else {
            None
        };

        let username = self.resolve_bot_username(&upd).await;
        let strict_mention = self.api.configured() && username.is_empty();
        let Some(cmd) = parse_update(&upd, &username, strict_mention) else {
            if let Some(l) = lease {
                l.commit();
            }
            return;
        };

        match cmd {
            BotCommand::Start {
                target,
                from_user_id,
                group,
            } => {
                let qq = if from_user_id > 0 {
                    from_user_id.to_string()
                } else {
                    String::new()
                };
                let loc = self.effective_locale(&qq, &group, "").await;
                let welcome = TEXT.get(loc).welcome;
                if let Err(err) = self.api.send_message(target, welcome, false, &[]).await {
                    tracing::error!(chat_id = target.chat_id, %err, "send welcome failed");
                }
            }
            BotCommand::Card {
                target,
                from_user_id,
                is_chs,
                query,
                locale,
            } => {
                let qq = from_user_id.to_string();
                let _ = self.api.send_chat_action(target, "typing").await;
                if let Err(err) = self.handle_card(&qq, target, is_chs, &query, locale).await {
                    let msg = err.render(locale);
                    let _ = self.api.send_message(target, &msg, false, &[]).await;
                }
            }
            BotCommand::X {
                target,
                mut req,
                file_id,
                file_mime,
            } => {
                if let Some(fid) = file_id {
                    let loc = self.effective_locale(&req.qq, &req.group, &req.msg).await;
                    match self
                        .api
                        .download_file(&fid, file_mime.as_deref(), MAX_TELEGRAM_FILE_BYTES)
                        .await
                    {
                        Ok((bytes, mime)) => {
                            req.image_data = Some(bytes);
                            req.image_mime = Some(mime);
                        }
                        Err(err) => {
                            if let Some(l) = lease {
                                l.commit();
                            }
                            let msg = err.render(loc);
                            let _ = self.api.send_message(target, &msg, false, &[]).await;
                            return;
                        }
                    }
                }
                let turn_stream = self.engine.run_stream(req);
                stream::deliver_streaming_reply(&self.api, target, turn_stream).await;
            }
            BotCommand::Callback {
                query_id,
                target,
                chat_type,
                from_user_id,
                from_user_name,
                data,
            } => {
                self.handle_callback(
                    query_id,
                    target,
                    chat_type,
                    from_user_id,
                    from_user_name,
                    data,
                )
                .await;
            }
        }

        if let Some(l) = lease {
            l.commit();
        }
    }

    async fn handle_card(
        &self,
        qq: &str,
        target: ReplyTarget,
        is_chs: bool,
        query: &str,
        loc: Locale,
    ) -> Result<()> {
        self.engine.check_rate_limit(qq, loc)?;
        if query.trim().is_empty() {
            let cmd = if is_chs { "/7s" } else { "/card" };
            return Err(rb_core::DomainError::bad_input(rb_core::ui::usage(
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
        match output {
            CardRenderOutput::Image(bytes) => {
                let _ = self.api.send_chat_action(target, "upload_photo").await;
                self.api
                    .send_photo_bytes(target, bytes, "card.webp", "")
                    .await?;
            }
            CardRenderOutput::Suggestions(names) => {
                let rows = build_card_suggestion_rows(&names, is_chs, CallbackLimit::Bytes(64));
                let mut prompt = render(TEXT.get(loc).card_choose, &[("query", query)]);
                if rows.is_empty() {
                    prompt.push('\n');
                    prompt.push_str(&names.join(", "));
                }
                let _ = self.api.send_message(target, &prompt, false, &rows).await?;
            }
        }
        Ok(())
    }

    async fn handle_callback(
        &self,
        query_id: String,
        target: ReplyTarget,
        chat_type: String,
        from_user_id: i64,
        from_user_name: String,
        data: String,
    ) {
        let qq = from_user_id.to_string();
        if let Some((is_chs, loc, card_name)) = parse_card_callback(&data) {
            let _ = self.api.answer_callback_query(&query_id, "").await;
            if let Err(err) = self.handle_card(&qq, target, is_chs, card_name, loc).await {
                let msg = err.render(loc);
                let _ = self.api.send_message(target, &msg, false, &[]).await;
            }
            return;
        }

        let group = chat_group(&TgChat {
            id: target.chat_id,
            kind: chat_type,
            ..Default::default()
        });

        let Some(action) = decode_callback_action(&data) else {
            let _ = self.api.answer_callback_query(&query_id, "").await;
            return;
        };

        let is_followup = action.is_followup();
        let is_todo_complete = matches!(action, CallbackAction::TodoComplete { .. });
        if !is_todo_complete {
            let _ = self.api.answer_callback_query(&query_id, "").await;
        }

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
                                user_name: from_user_name,
                                group,
                                surface: Surface::Telegram,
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
                stream::deliver_final_reply(&self.api, target.without_reply(), None, reply).await;
            }
            Ok(reply) => {
                let (text, buttons) = match reply {
                    rb_core::Reply::Text { text, buttons } => (text, buttons),
                    other => (
                        std::borrow::Cow::Owned(other.plain_text().into_owned()),
                        Vec::new(),
                    ),
                };
                let html = markdown_to_telegram_html(&text);
                let (body, is_html) =
                    if html_has_visible_text(&html) && utf16_len(&html) <= MAX_TELEGRAM_CHARS {
                        (html.as_str(), true)
                    } else {
                        (truncate_utf16(text.as_ref(), MAX_TELEGRAM_CHARS), false)
                    };
                let _ = self
                    .api
                    .edit_message_text(target.chat_id, target.message_id, body, is_html, &buttons)
                    .await;
                if is_todo_complete {
                    let _ = self.api.answer_callback_query(&query_id, "✅").await;
                }
            }
            Err(err) => {
                if is_todo_complete {
                    let _ = self
                        .api
                        .answer_callback_query(&query_id, &err.user_message())
                        .await;
                } else {
                    let raw = err.user_message();
                    let msg = truncate_utf16(raw.as_ref(), MAX_TELEGRAM_CHARS);
                    let _ = self
                        .api
                        .send_message(target.without_reply(), msg, false, &[])
                        .await;
                }
            }
        }
    }
}
