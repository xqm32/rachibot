//! Telegram Bot webhook/long-polling coordinator with progressive streaming and `/7s` / `/card`.

pub mod api;
pub mod parse;
pub mod stream;
pub mod types;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use parking_lot::{Mutex, RwLock};
use rb_core::i18n::Locale;
use rb_core::media::truncate_utf16;
use rb_core::{Result, Surface, TextFormat, locale_text};
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use tokio_util::sync::CancellationToken;

use crate::common::{
    Backoff, CallbackLimit, CardOutcome, execute_callback_action, parse_card_callback,
    render_card_or_suggestions, spawn_guarded,
};
use crate::render::telegram::{MAX_TELEGRAM_CHARS, prepare_telegram_chunks};
use crate::telegram::api::TelegramApi;
use crate::telegram::parse::{BotCommand, chat_group, message_has_at_mention, parse_update};
use crate::telegram::types::{ReplyTarget, TgChat, Update};
use rb_engine::Engine;
use rb_skills::{CallbackAction, decode_callback_action};

const MAX_TELEGRAM_FILE_BYTES: usize = 12 << 20;
const MAX_BOT_CONCURRENT_JOBS: usize = 64;

locale_text!(TEXT => {
    welcome: {
        zh: "👋 欢迎使用 rachibot！\n• 对话：/x/g 你好（私聊可直接发消息，支持图片、PDF 与回复上下文）\n• 链接：/x#links <链接> 总结网页或 PDF\n• 卡牌：/7s <卡牌> · /card <card>\n• 语言：/x lang en | /x lang zh（单次覆盖：/x#en / /x#zh）\n• 指南：/x help（/x help <问题> 可直接问 AI）",
        en: "👋 Welcome to rachibot!\n• Chat: /x/g hello (DM works without /x; supports images, PDFs & reply context)\n• Links: /x#links <url> summarize web pages or PDFs\n• Cards: /7s <card> · /card <card>\n• Language: /x lang en | /x lang zh (one-off: /x#en / /x#zh)\n• Guide: /x help (/x help <question> asks AI directly)",
    },
    card_choose: {
        zh: "🔍 找到多张相关卡牌「{query}」，请点击选择：",
        en: "🔍 Multiple cards matched \"{query}\"; tap to choose:",
    },
});

fn initial_draft_id() -> i64 {
    use std::collections::hash_map::RandomState;
    use std::hash::BuildHasher as _;
    let h = RandomState::new().hash_one(0u64);
    let range = u64::try_from(i32::MAX).unwrap_or(1);
    i64::try_from((h % range) + 1).unwrap_or(1)
}

struct ActiveDraftGuard {
    drafts: Arc<Mutex<HashMap<(i64, i64), CancellationToken>>>,
    key: (i64, i64),
}

impl Drop for ActiveDraftGuard {
    fn drop(&mut self) {
        self.drafts.lock().remove(&self.key);
    }
}

/// Telegram Bot orchestrator sharing [`Engine`] across HTTP webhooks and long polling.
#[derive(Debug, Clone)]
pub struct TelegramBot {
    engine: Arc<Engine>,
    api: TelegramApi,
    semaphore: Arc<Semaphore>,
    bot_username: Arc<RwLock<Option<String>>>,
    get_me_lock: Arc<AsyncMutex<Option<std::time::Instant>>>,
    active_drafts: Arc<Mutex<HashMap<(i64, i64), CancellationToken>>>,
    next_draft_id: Arc<AtomicI64>,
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
            get_me_lock: Arc::new(AsyncMutex::new(None)),
            active_drafts: Arc::new(Mutex::new(HashMap::new())),
            next_draft_id: Arc::new(AtomicI64::new(initial_draft_id())),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_api(engine: Arc<Engine>, api: TelegramApi) -> Self {
        Self {
            engine,
            api,
            semaphore: Arc::new(Semaphore::new(MAX_BOT_CONCURRENT_JOBS)),
            bot_username: Arc::new(RwLock::new(None)),
            get_me_lock: Arc::new(AsyncMutex::new(None)),
            active_drafts: Arc::new(Mutex::new(HashMap::new())),
            next_draft_id: Arc::new(AtomicI64::new(initial_draft_id())),
        }
    }

    pub fn configured(&self) -> bool {
        self.api.configured()
    }

    fn alloc_draft_id(&self) -> i64 {
        let max_id = i64::from(i32::MAX);
        let raw = self.next_draft_id.fetch_add(1, Ordering::Relaxed);
        (raw.wrapping_sub(1).rem_euclid(max_id)) + 1
    }

    fn cancel_draft(&self, chat_id: i64, draft_id: i64) {
        if draft_id != 0
            && let Some(tok) = self.active_drafts.lock().get(&(chat_id, draft_id)).cloned()
        {
            tok.cancel();
        }
    }

    fn try_cancel_stopped_draft(&self, upd: &Update) -> bool {
        let Some(stopped) = &upd.stopped_message_generation else {
            return false;
        };
        if let Some(chat_id) = stopped.chat.as_ref().map(|c| c.id) {
            self.cancel_draft(chat_id, stopped.draft_id);
        }
        true
    }

    /// Non-blocking webhook dispatcher (`503` backpressure when concurrency permits are exhausted).
    pub fn try_handle_update(self: &Arc<Self>, upd: Update) -> bool {
        if self.try_cancel_stopped_draft(&upd) {
            return true;
        }
        if upd.message.is_none() && upd.callback_query.is_none() {
            return true;
        }
        let Ok(permit) = self.semaphore.clone().try_acquire_owned() else {
            return false;
        };
        self.spawn_update(upd, permit);
        true
    }

    /// Bounded async dispatcher used by the `getUpdates` long-polling loop.
    pub async fn handle_update(self: &Arc<Self>, upd: Update) {
        if self.try_cancel_stopped_draft(&upd) {
            return;
        }
        if upd.message.is_none() && upd.callback_query.is_none() {
            return;
        }
        let Ok(permit) = self.semaphore.clone().acquire_owned().await else {
            return;
        };
        self.spawn_update(upd, permit);
    }

    fn spawn_update(self: &Arc<Self>, upd: Update, permit: tokio::sync::OwnedSemaphorePermit) {
        let update_id = upd.update_id;
        let span = tracing::info_span!(
            "telegram.update",
            otel.kind = "consumer",
            trace_id = tracing::field::Empty,
            update_id
        );
        rb_infra::otel::record_span_trace_id(&span);
        let bot = Arc::clone(self);
        spawn_guarded(
            self.engine.tasks(),
            span,
            "telegram update handler",
            async move {
                let _permit = permit;
                bot.process_update(upd).await;
            },
        );
    }

    /// Registers the slash command menu in Telegram (best-effort, non-fatal).
    pub async fn register_commands(&self) {
        if !self.configured() {
            return;
        }
        if let Err(err) = self.api.set_my_commands().await {
            tracing::warn!(error = %err, "telegram setMyCommands failed");
        }
    }

    /// Warms up command menu registration and caches the bot username via `getMe`.
    pub async fn warmup(&self) {
        if !self.configured() {
            return;
        }
        let _ = tokio::join!(self.register_commands(), self.warm_bot_username());
    }

    async fn warm_bot_username(&self) -> String {
        if let Some(cached) = self.bot_username.read().as_ref() {
            return cached.clone();
        }
        let mut failed_at = self.get_me_lock.lock().await;
        if let Some(cached) = self.bot_username.read().as_ref() {
            return cached.clone();
        }
        if let Some(at) = *failed_at
            && at.elapsed() < std::time::Duration::from_secs(60)
        {
            return String::new();
        }
        match self.api.get_me().await {
            Ok(username) if !username.is_empty() => {
                *failed_at = None;
                *self.bot_username.write() = Some(username.clone());
                username
            }
            Ok(_) => {
                *failed_at = Some(std::time::Instant::now());
                String::new()
            }
            Err(err) => {
                *failed_at = Some(std::time::Instant::now());
                tracing::warn!(error = %err, "telegram getMe failed");
                String::new()
            }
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
            () = self.warmup() => {}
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
        let mut backoff = Backoff::new(Duration::from_secs(1), Duration::from_secs(30));

        loop {
            if cancel.is_cancelled() {
                return Ok(());
            }
            let updates = tokio::select! {
                res = self.api.get_updates(offset, 30) => match res {
                    Ok(list) => {
                        backoff.reset();
                        list
                    }
                    Err(err) => {
                        if err.upstream_status() == Some(409)
                            && err.user_message().to_ascii_lowercase().contains("webhook")
                        {
                            tracing::error!(
                                error = %err,
                                "telegram getUpdates conflict: an active webhook is configured; refusing to call deleteWebhook automatically"
                            );
                            return Err(err);
                        }
                        tracing::warn!(error = %err, "telegram getUpdates failed");
                        let wait = backoff.next_jittered();
                        tokio::select! {
                            () = tokio::time::sleep(wait) => {}
                            () = cancel.cancelled() => return Ok(()),
                        }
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
                tracing::warn!(error = %err, "failed to persist telegram polling offset");
            }
            if cancelled {
                return Ok(());
            }
        }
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
        self.warm_bot_username().await
    }

    async fn process_update(&self, upd: Update) {
        let lease = if upd.update_id > 0 {
            let id_s = upd.update_id.to_string();
            let Some(lease) = self.engine.guards().dedup.claim_parts("tg", &id_s) else {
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
                let loc = self
                    .engine
                    .effective_locale(&qq, &group, "", Surface::Telegram)
                    .await;
                let welcome = TEXT.get(loc).welcome;
                if let Err(err) = self
                    .api
                    .send_message_ephemeral_or_fallback(target, from_user_id, welcome, false, &[])
                    .await
                {
                    tracing::warn!(chat_id = target.chat_id, error = %err, "send welcome failed");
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
                let show_progress =
                    !query.trim().is_empty() && self.engine.guards().limiter.would_allow(&qq);
                let reacted = if show_progress {
                    let react_fut = async {
                        if target.message_id > 0 {
                            self.api
                                .set_message_reaction(target.chat_id, target.message_id, Some("👀"))
                                .await
                                .is_ok()
                        } else {
                            false
                        }
                    };
                    let (ok, _) =
                        tokio::join!(react_fut, self.api.send_chat_action(target, "typing"));
                    ok
                } else {
                    false
                };
                if let Err(err) = self.handle_card(&qq, target, is_chs, &query, locale).await {
                    let msg = crate::common::safe_user_error(&err, Some(locale));
                    let _ = self
                        .api
                        .send_message(target, msg.as_ref(), false, &[])
                        .await;
                }
                if reacted {
                    let _ = self
                        .api
                        .set_message_reaction(target.chat_id, target.message_id, None)
                        .await;
                }
            }
            BotCommand::X {
                target,
                mut req,
                file_id,
                file_mime,
            } => {
                if let Some(fid) = file_id {
                    let loc = self
                        .engine
                        .effective_locale(&req.qq, &req.group, &req.msg, req.surface)
                        .await;
                    if !self.engine.guards().limiter.would_allow(&req.qq)
                        && let Err(err) = self.engine.check_rate_limit(&req.qq, loc)
                    {
                        if let Some(l) = lease {
                            l.commit();
                        }
                        let msg = err.render(loc);
                        let _ = self.api.send_message(target, &msg, false, &[]).await;
                        return;
                    }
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
                            let msg = crate::common::safe_user_error(&err, Some(loc));
                            let _ = self
                                .api
                                .send_message(target, msg.as_ref(), false, &[])
                                .await;
                            return;
                        }
                    }
                }
                let turn_stream = self.engine.run_stream(req).await;
                if target.is_private {
                    let draft_id = self.alloc_draft_id();
                    let key = (target.chat_id, draft_id);
                    let stop_cancel = CancellationToken::new();
                    self.active_drafts.lock().insert(key, stop_cancel.clone());
                    let _guard = ActiveDraftGuard {
                        drafts: Arc::clone(&self.active_drafts),
                        key,
                    };
                    stream::deliver_streaming_reply_with_stop(
                        &self.api,
                        target,
                        turn_stream,
                        Some(draft_id),
                        Some(stop_cancel),
                    )
                    .await;
                } else {
                    stream::deliver_streaming_reply(&self.api, target, turn_stream).await;
                }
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
        match render_card_or_suggestions(
            &self.engine,
            qq,
            is_chs,
            query,
            loc,
            CallbackLimit::Bytes(64),
            TEXT.get(loc).card_choose,
        )
        .await?
        {
            CardOutcome::Image(bytes) => {
                let _ = self.api.send_chat_action(target, "upload_photo").await;
                self.api
                    .send_photo_bytes(target, bytes, "card.webp", "")
                    .await?;
            }
            CardOutcome::Suggestions { prompt, rows } => {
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
            let _ = self.api.answer_callback_query(&query_id, "", false).await;
            if let Err(err) = self.handle_card(&qq, target, is_chs, card_name, loc).await {
                let msg = crate::common::safe_user_error(&err, Some(loc));
                let _ = self
                    .api
                    .send_message(target, msg.as_ref(), false, &[])
                    .await;
            }
            return;
        }

        let group = chat_group(&TgChat {
            id: target.chat_id,
            kind: chat_type,
            ..Default::default()
        });
        let Some(action) = decode_callback_action(&data) else {
            let _ = self.api.answer_callback_query(&query_id, "", false).await;
            return;
        };

        let is_followup = action.is_followup();
        let is_todo_complete = matches!(action, CallbackAction::TodoComplete { .. });
        if is_followup {
            let _ = self.api.answer_callback_query(&query_id, "", false).await;
        }

        let Some(res) = execute_callback_action(
            &self.engine,
            action,
            qq,
            from_user_name,
            group,
            Surface::Telegram,
        )
        .await
        else {
            if !is_followup {
                let _ = self.api.answer_callback_query(&query_id, "", false).await;
            }
            return;
        };

        match res {
            Ok(reply) if is_followup => {
                stream::deliver_final_reply(&self.api, target.without_reply(), None, reply).await;
            }
            Ok(reply) => {
                let (text, format, buttons) = match reply {
                    rb_core::Reply::Text {
                        text,
                        format,
                        buttons,
                    } => (text, format, buttons),
                    other => (
                        std::borrow::Cow::Owned(other.plain_text().into_owned()),
                        TextFormat::Plain,
                        Vec::new(),
                    ),
                };
                let mut chunks = prepare_telegram_chunks(text.as_ref(), format);
                if chunks.is_empty() {
                    chunks.push((
                        truncate_utf16(text.as_ref(), MAX_TELEGRAM_CHARS).to_string(),
                        false,
                    ));
                }
                let last_idx = chunks.len().saturating_sub(1);
                let first_buttons: &[Vec<rb_core::ActionButton>] =
                    if last_idx == 0 { &buttons } else { &[] };
                let (first_body, first_html) = &chunks[0];
                match self
                    .api
                    .edit_message_text(
                        target.chat_id,
                        target.message_id,
                        first_body,
                        *first_html,
                        first_buttons,
                    )
                    .await
                {
                    Ok(()) => {
                        let toast = if is_todo_complete { "✅" } else { "" };
                        let _ = self
                            .api
                            .answer_callback_query(&query_id, toast, false)
                            .await;
                        for (idx, (body, is_html)) in chunks.into_iter().enumerate().skip(1) {
                            let row_btns: &[Vec<rb_core::ActionButton>] =
                                if idx == last_idx { &buttons } else { &[] };
                            let _ = self
                                .api
                                .send_message(target.without_reply(), &body, is_html, row_btns)
                                .await;
                        }
                    }
                    Err(err) => {
                        let raw = crate::common::safe_user_error(&err, None);
                        let _ = self
                            .api
                            .answer_callback_query(&query_id, raw.as_ref(), true)
                            .await;
                    }
                }
            }
            Err(err) => {
                let raw = crate::common::safe_user_error(&err, None);
                if is_followup {
                    let msg = truncate_utf16(raw.as_ref(), MAX_TELEGRAM_CHARS);
                    let _ = self
                        .api
                        .send_message(target.without_reply(), msg, false, &[])
                        .await;
                } else {
                    let _ = self
                        .api
                        .answer_callback_query(&query_id, raw.as_ref(), true)
                        .await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_infra::config::{Config, Secret};
    use rb_infra::test_support::{MockHttpServer, MockResponse, runtime_with_config};

    fn test_tg_bot(srv_url: &str) -> Arc<TelegramBot> {
        let mut cfg = Config::default();
        cfg.telegram.bot_token = Secret::from("123:TEST");
        let rt = runtime_with_config(cfg).unwrap();
        let http = rt.http.clone();
        let engine = Arc::new(Engine::new(rt));
        let api = TelegramApi::with_bases("123:TEST", srv_url, srv_url, http);
        Arc::new(TelegramBot::with_api(engine, api))
    }

    #[tokio::test]
    async fn run_polling_fails_fast_on_409_webhook_conflict_without_delete_webhook() {
        let srv = MockHttpServer::spawn_handler(|_, req| {
            if req.path().contains("getMe") {
                MockResponse::json(r#"{"ok":true,"result":{"id":1,"username":"rachi_test_bot"}}"#)
            } else if req.path().contains("setMyCommands") {
                MockResponse::json(r#"{"ok":true,"result":true}"#)
            } else {
                MockResponse::status(
                    409,
                    "Conflict",
                    "application/json",
                    r#"{"ok":false,"error_code":409,"description":"Conflict: can't use getUpdates method while webhook is active"}"#,
                )
            }
        })
        .await
        .unwrap();

        let bot = test_tg_bot(srv.url());
        let err = bot.run_polling(CancellationToken::new()).await.unwrap_err();
        assert_eq!(err.upstream_status(), Some(409));
        let reqs = srv.requests();
        assert!(reqs.iter().all(|r| !r.path().contains("deleteWebhook")));
    }

    #[tokio::test]
    async fn run_polling_persists_offset_and_api_retries_429_and_falls_back_html() {
        let srv = MockHttpServer::spawn_sequence(vec![
            MockResponse::status(
                429,
                "Too Many Requests",
                "application/json",
                r#"{"ok":false,"error_code":429,"description":"Too Many Requests","parameters":{"retry_after":0}}"#,
            ),
            MockResponse::status(
                400,
                "Bad Request",
                "application/json",
                r#"{"ok":false,"error_code":400,"description":"Bad Request: can't parse entities"}"#,
            ),
            MockResponse::json(r#"{"ok":true,"result":{"message_id":7,"chat":{"id":99,"type":"private"}}}"#),
        ])
        .await
        .unwrap();

        let bot = test_tg_bot(srv.url());
        // Direct API checks: 429 retry + HTML parse fallback -> plain sendMessage.
        let sent = bot
            .api
            .send_message(
                ReplyTarget {
                    chat_id: 99,
                    thread_id: 0,
                    message_id: 0,
                    is_private: true,
                },
                "<b>broken",
                true,
                &[],
            )
            .await
            .unwrap();
        assert_eq!(sent, 7);
        let reqs = srv.requests();
        assert!(reqs.iter().any(|r| r.body.contains("<b>broken")));

        // Callback error path responds with answerCallbackQuery toast.
        let toast_srv = MockHttpServer::spawn_handler(|_, req| {
            if req.path().contains("editMessageText") {
                MockResponse::status(
                    400,
                    "Bad Request",
                    "application/json",
                    r#"{"ok":false,"error_code":400,"description":"message is not modified"}"#,
                )
            } else {
                MockResponse::json(r#"{"ok":true,"result":true}"#)
            }
        })
        .await
        .unwrap();
        let cb_bot = test_tg_bot(toast_srv.url());
        cb_bot
            .handle_callback(
                "cb1".to_string(),
                ReplyTarget {
                    chat_id: 99,
                    thread_id: 0,
                    message_id: 10,
                    is_private: true,
                },
                "private".to_string(),
                1,
                "u1".to_string(),
                "t:d:999".to_string(),
            )
            .await;
        assert!(
            toast_srv
                .requests()
                .iter()
                .any(|r| r.path().contains("answerCallbackQuery"))
        );

        // Offset persistence across polling batch (cancel cleanly on second poll after batch persists).
        let cancel = CancellationToken::new();
        let cancel_bg = cancel.clone();
        let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let off_srv = MockHttpServer::spawn_handler(move |_, req| {
            if req.path().contains("getMe") {
                MockResponse::json(r#"{"ok":true,"result":{"id":1,"username":"rachi_test_bot"}}"#)
            } else if req.path().contains("setMyCommands") {
                MockResponse::json(r#"{"ok":true,"result":true}"#)
            } else if req.path().contains("getUpdates") {
                if polls.fetch_add(1, std::sync::atomic::Ordering::AcqRel) == 0 {
                    MockResponse::json(r#"{"ok":true,"result":[{"update_id":41}]}"#)
                } else {
                    cancel_bg.cancel();
                    MockResponse::json(r#"{"ok":true,"result":[]}"#)
                }
            } else {
                MockResponse::json(r#"{"ok":true,"result":true}"#)
            }
        })
        .await
        .unwrap();
        let off_bot = test_tg_bot(off_srv.url());
        off_bot.run_polling(cancel).await.unwrap();
        let stored = off_bot
            .engine
            .db()
            .sync_db()
            .namespace::<i64>("_sys")
            .get("telegram", "polling_offset", 0)
            .unwrap();
        assert_eq!(stored, Some(42));

        // Scoped draft cancellation matches (chat_id, draft_id) only and draft IDs stay in 1..=i32::MAX.
        let tok_chat_a = CancellationToken::new();
        let tok_chat_b = CancellationToken::new();
        off_bot
            .active_drafts
            .lock()
            .insert((10, 77), tok_chat_a.clone());
        off_bot
            .active_drafts
            .lock()
            .insert((20, 77), tok_chat_b.clone());

        let missing_chat: Update = serde_json::from_str(
            r#"{"update_id":100,"stopped_message_generation":{"draft_id":77}}"#,
        )
        .unwrap();
        assert!(off_bot.try_cancel_stopped_draft(&missing_chat));
        assert!(!tok_chat_a.is_cancelled());
        assert!(!tok_chat_b.is_cancelled());

        let stop_a: Update = serde_json::from_str(
            r#"{"update_id":101,"stopped_message_generation":{"chat":{"id":10,"type":"private"},"draft_id":77}}"#,
        )
        .unwrap();
        assert!(off_bot.try_cancel_stopped_draft(&stop_a));
        assert!(tok_chat_a.is_cancelled());
        assert!(!tok_chat_b.is_cancelled());

        off_bot
            .next_draft_id
            .store(i64::from(i32::MAX), Ordering::Relaxed);
        assert_eq!(off_bot.alloc_draft_id(), i64::from(i32::MAX));
        assert_eq!(off_bot.alloc_draft_id(), 1);
    }
}
