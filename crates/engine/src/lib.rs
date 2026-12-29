//! Unified streaming-first AI & skill orchestration engine.

mod eval;
pub mod guards;
pub mod plan;
mod prepare;
pub mod race;

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::Stream;
use rb_core::dsl::peek_raw_header_locale;
use rb_core::i18n::Locale;
use rb_core::time::now_unix_secs;
use rb_core::{Reply, Request, Result, SessionKey, Surface, TurnEvent};
use rb_store::Db;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

pub(crate) use eval::stream_ai_plan;
use prepare::{TurnPreparation, prepare_turn};

use crate::guards::Guards;
use crate::plan::ExecutionPlan;
use crate::race::{DEFAULT_AI_TIMEOUT, DEFAULT_RACE_TIMEOUT, TurnDeadlines};
use rb_infra::config::Config;
use rb_infra::{AsyncDb, ChannelStream, Runtime, STREAM_CHANNEL_CAPACITY};

const JANITOR_INTERVAL: Duration = Duration::from_secs(600);

/// Concrete, cancellable [`TurnEvent`] stream returned by [`Engine::run_stream`].
pub struct TurnStream(ChannelStream<TurnEvent>);

impl std::fmt::Debug for TurnStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("TurnStream").field(&self.0).finish()
    }
}

fn surface_label(req: &Request) -> &'static str {
    if req.trusted_cli {
        "cli"
    } else {
        match req.surface {
            Surface::Http => "http",
            Surface::Telegram => "telegram",
            Surface::Discord => "discord",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TurnOutcome {
    Ok,
    Err,
    RateLimited,
}

struct TurnOutcomeGuard {
    metrics: Arc<Metrics>,
    telemetry: Arc<rb_infra::UsageTelemetry>,
    finished: bool,
}

impl TurnOutcomeGuard {
    fn new(metrics: Arc<Metrics>, telemetry: Arc<rb_infra::UsageTelemetry>) -> Self {
        Self {
            metrics,
            telemetry,
            finished: false,
        }
    }

    fn record(mut self, outcome: TurnOutcome) {
        self.finished = true;
        match outcome {
            TurnOutcome::Ok => {
                self.metrics.requests_ok.fetch_add(1, Ordering::Relaxed);
                self.telemetry.record_outcome("ok");
            }
            TurnOutcome::RateLimited => {
                self.metrics.requests_err.fetch_add(1, Ordering::Relaxed);
                self.telemetry.record_outcome("rate_limited");
            }
            TurnOutcome::Err => {
                self.metrics.requests_err.fetch_add(1, Ordering::Relaxed);
                self.telemetry.record_outcome("err");
            }
        }
    }
}

impl Drop for TurnOutcomeGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.metrics.requests_err.fetch_add(1, Ordering::Relaxed);
            self.telemetry.record_outcome("err");
        }
    }
}

impl Stream for TurnStream {
    type Item = Result<TurnEvent>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.get_mut().0).poll_next(cx)
    }
}

/// Zero-allocation atomic counters tracking engine activity across requests.
#[derive(Debug, Default)]
pub(crate) struct Metrics {
    pub requests_total: AtomicU64,
    pub requests_ok: AtomicU64,
    pub requests_err: AtomicU64,
    pub ai_turns: AtomicU64,
    pub skill_turns: AtomicU64,
    pub rate_limited: AtomicU64,
    pub dedup_hits: AtomicU64,
}

/// Point-in-time snapshot of [`Engine`] metrics for diagnostics and health checks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MetricsSnapshot {
    pub requests_total: u64,
    pub requests_ok: u64,
    pub requests_err: u64,
    pub ai_turns: u64,
    pub skill_turns: u64,
    pub rate_limited: u64,
    pub dedup_hits: u64,
}

/// Orchestrates DSL parsing, guards, static skill dispatch, alias resolution, `#vs`, and streaming output.
#[derive(Debug, Clone)]
pub struct Engine {
    rt: Arc<Runtime>,
    guards: Arc<Guards>,
    metrics: Arc<Metrics>,
    tasks: TaskTracker,
    shutdown: CancellationToken,
    race_timeout_override: Option<Duration>,
}

impl Engine {
    /// Constructs an [`Engine`] around an existing shared [`Runtime`].
    pub fn new(rt: Arc<Runtime>) -> Self {
        let guards = Arc::new(Guards::new(rt.cfg.server.rate_limit_per_min));
        Self {
            rt,
            guards,
            metrics: Arc::new(Metrics::default()),
            tasks: TaskTracker::new(),
            shutdown: CancellationToken::new(),
            race_timeout_override: None,
        }
    }

    /// Constructs the full [`Engine`] from [`Config`] and [`Db`].
    pub fn from_config(cfg: Config, db: Db) -> Result<Self> {
        let rt = Runtime::new(cfg, db)?;
        Ok(Self::new(rt))
    }

    /// Overrides the foreground timeout ceiling before detaching to Memos.
    pub const fn with_race_timeout(mut self, timeout: Duration) -> Self {
        self.race_timeout_override = Some(timeout);
        self
    }

    pub(crate) fn plan_timeouts(&self, plan: &ExecutionPlan) -> TurnDeadlines {
        Self::resolve_plan_timeouts(&self.rt, self.race_timeout_override, plan, None)
    }

    fn resolve_plan_timeouts(
        rt: &Runtime,
        override_timeout: Option<Duration>,
        plan: &ExecutionPlan,
        max_hard_timeout: Option<Duration>,
    ) -> TurnDeadlines {
        let (detach, hard) = if let Some(timeout) = override_timeout {
            (timeout, timeout)
        } else {
            let hard = if plan.uses_opencode() {
                rt.cfg.providers.opencode_timeout()
            } else {
                DEFAULT_AI_TIMEOUT
            };
            (DEFAULT_RACE_TIMEOUT, hard)
        };
        let foreground_hard = match max_hard_timeout {
            Some(cap) => hard.min(cap),
            None => hard,
        };
        let detach_timeout = detach.min(foreground_hard);
        let background_hard = if rt.memos.configured() {
            hard
        } else {
            foreground_hard
        };
        TurnDeadlines {
            detach_timeout,
            foreground_hard,
            background_hard,
        }
    }

    pub const fn runtime(&self) -> &Arc<Runtime> {
        &self.rt
    }

    pub fn config(&self) -> &Config {
        &self.rt.cfg
    }

    pub fn db(&self) -> &AsyncDb {
        &self.rt.db
    }

    pub fn guards(&self) -> &Arc<Guards> {
        &self.guards
    }

    /// Returns a relaxed-order snapshot of engine request/outcome counters.
    pub fn metrics(&self) -> MetricsSnapshot {
        MetricsSnapshot {
            requests_total: self.metrics.requests_total.load(Ordering::Relaxed),
            requests_ok: self.metrics.requests_ok.load(Ordering::Relaxed),
            requests_err: self.metrics.requests_err.load(Ordering::Relaxed),
            ai_turns: self.metrics.ai_turns.load(Ordering::Relaxed),
            skill_turns: self.metrics.skill_turns.load(Ordering::Relaxed),
            rate_limited: self.metrics.rate_limited.load(Ordering::Relaxed),
            dedup_hits: self.metrics.dedup_hits.load(Ordering::Relaxed),
        }
    }

    /// Increments the webhook/update deduplication hit counter.
    pub fn record_dedup_hit(&self) {
        self.metrics.dedup_hits.fetch_add(1, Ordering::Relaxed);
        self.rt.telemetry.record_outcome("dedup");
    }

    /// Checks the per-sender rate limit outside the turn pipeline (e.g., `/7s` / `/card`),
    /// recording any rate-limit rejection in engine metrics.
    pub fn check_rate_limit(&self, qq: &str, loc: Locale) -> Result<()> {
        if self.guards.limiter.allow(qq) {
            return Ok(());
        }
        self.metrics.rate_limited.fetch_add(1, Ordering::Relaxed);
        self.rt.telemetry.record_outcome("rate_limited");
        Err(
            rb_core::DomainError::i18n(rb_core::ErrorKind::RateLimited, |l| {
                prepare::PREPARE_TEXT.get(l).rate_limited
            })
            .with_locale(loc),
        )
    }

    /// Returns the shared [`TaskTracker`] managing background engine/edge tasks.
    pub const fn tasks(&self) -> &TaskTracker {
        &self.tasks
    }

    /// Signals detached background tasks to wind down gracefully.
    pub fn begin_shutdown(&self) {
        self.shutdown.cancel();
    }

    /// Returns a clone of the engine's graceful shutdown token.
    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.clone()
    }

    /// Closes the task tracker, awaits all tracked background tasks, and flushes telemetry counters.
    pub async fn shutdown(&self) {
        self.shutdown.cancel();
        self.tasks.close();
        self.tasks.wait().await;
        if let Err(err) = self
            .rt
            .telemetry
            .flush_to_db(&self.rt.db, now_unix_secs())
            .await
        {
            tracing::warn!(error = %err, "failed to flush telemetry on shutdown");
        }
    }

    /// Verifies SQLite readiness for health probes.
    pub async fn ready(&self) -> Result<()> {
        self.rt.db.read(Db::ping).await
    }

    /// Resolves an alias chain against the coherent cache or SQLite and stamps errors with `loc`.
    pub async fn resolve_alias(&self, alias: &str, loc: Locale) -> Result<String> {
        let resolved = self
            .rt
            .db
            .resolve_alias(alias, 42)
            .await
            .map_err(|e| e.with_locale(loc))?;
        Ok(resolved.target_spec)
    }

    /// Lists up to `limit` saved model aliases matching `prefix` as `(name, target)` pairs.
    pub async fn list_aliases(&self, prefix: &str, limit: usize) -> Result<Vec<(String, String)>> {
        let p = prefix.to_string();
        self.rt
            .db
            .read(move |db| {
                Ok(db
                    .entries()
                    .list(rb_store::EntryKind::Alias, &p, limit)?
                    .into_iter()
                    .map(|e| (e.name, e.value))
                    .collect())
            })
            .await
    }

    /// Lists up to `limit` saved `#prompt` preset names matching `prefix`.
    pub async fn list_prompts(&self, prefix: &str, limit: usize) -> Result<Vec<String>> {
        let p = prefix.to_string();
        self.rt
            .db
            .read(move |db| {
                Ok(db
                    .entries()
                    .list(rb_store::EntryKind::Prompt, &p, limit)?
                    .into_iter()
                    .map(|e| e.name)
                    .collect())
            })
            .await
    }

    /// Spawns a periodic background janitor pruning expired SQLite rows and in-memory guards,
    /// flushing zero-PII telemetry rollups, and emitting an hourly metrics summary when non-idle.
    pub fn start_janitor(&self, cancel: CancellationToken) {
        let rt = Arc::clone(&self.rt);
        let guards = Arc::clone(&self.guards);
        let metrics = Arc::clone(&self.metrics);
        self.tasks.spawn(async move {
            let mut ticker = tokio::time::interval(JANITOR_INTERVAL);
            ticker.tick().await;
            let mut ticks = 0u64;
            let mut last_logged_total = 0u64;
            loop {
                tokio::select! {
                    () = cancel.cancelled() => break,
                    _ = ticker.tick() => {
                        ticks = ticks.wrapping_add(1);
                        let _ = rb_infra::task::catch_unwind_logged("engine janitor", async {
                            let now = now_unix_secs();
                            if let Err(err) = rt.telemetry.flush_to_db(&rt.db, now).await {
                                tracing::warn!(error = %err, "janitor telemetry flush failed");
                            }
                            let has_work = match rt.db.read(move |db| db.has_expired_work(now)).await
                            {
                                Ok(v) => v,
                                Err(err) => {
                                    tracing::warn!(error = %err, "janitor has_expired_work failed");
                                    false
                                }
                            };
                            if has_work {
                                let mut total_purged = 0usize;
                                while !cancel.is_cancelled() {
                                    match rt.db.write(move |db| db.purge_expired_step(now)).await {
                                        Ok((purged, has_more)) => {
                                            total_purged += purged;
                                            if !has_more {
                                                break;
                                            }
                                        }
                                        Err(err) => {
                                            tracing::warn!(error = %err, "janitor purge_expired_step failed");
                                            break;
                                        }
                                    }
                                }
                                if total_purged > 0 {
                                    tracing::debug!(
                                        purged = total_purged,
                                        "janitor purged expired sqlite rows"
                                    );
                                }
                            }
                            guards.prune();
                            if ticks.is_multiple_of(6) {
                                let total = metrics.requests_total.load(Ordering::Relaxed);
                                if total > last_logged_total {
                                    last_logged_total = total;
                                    tracing::info!(
                                        requests_total = total,
                                        requests_ok = metrics.requests_ok.load(Ordering::Relaxed),
                                        requests_err = metrics.requests_err.load(Ordering::Relaxed),
                                        ai_turns = metrics.ai_turns.load(Ordering::Relaxed),
                                        skill_turns = metrics.skill_turns.load(Ordering::Relaxed),
                                        rate_limited = metrics.rate_limited.load(Ordering::Relaxed),
                                        dedup_hits = metrics.dedup_hits.load(Ordering::Relaxed),
                                        active_memo_jobs = rt.active_memo_jobs.active_count(),
                                        "engine periodic metrics"
                                    );
                                }
                            }
                        })
                        .await;
                    }
                }
            }
        });
    }

    /// Executes `req` via the streaming core, racing against the 90s Memos async fallback.
    pub async fn execute(&self, req: Request) -> Result<Reply> {
        self.metrics.requests_total.fetch_add(1, Ordering::Relaxed);
        self.rt.telemetry.record_surface(surface_label(&req));
        let outcome =
            TurnOutcomeGuard::new(Arc::clone(&self.metrics), Arc::clone(&self.rt.telemetry));
        let (res, res_outcome) =
            match prepare_turn(&self.rt, &self.guards, &self.metrics, req).await {
                Ok(TurnPreparation::Immediate(reply)) => (Ok(reply), TurnOutcome::Ok),
                Ok(TurnPreparation::RateLimited(err)) => (Err(err), TurnOutcome::RateLimited),
                Ok(TurnPreparation::Ai(plan)) => {
                    let deadlines = self.plan_timeouts(&plan);
                    let out = race::execute_ai_with_race(
                        Arc::clone(&self.rt),
                        self.tasks.clone(),
                        self.shutdown.clone(),
                        plan,
                        deadlines,
                    )
                    .await;
                    let tag = if out.is_ok() {
                        TurnOutcome::Ok
                    } else {
                        TurnOutcome::Err
                    };
                    (out, tag)
                }
                Err(err) => (Err(err), TurnOutcome::Err),
            };
        outcome.record(res_outcome);
        res
    }

    /// Resolves effective locale for `(qq, group, msg, surface)`, skipping SQLite when `msg` has an explicit `#en`/`#zh` tag.
    pub async fn effective_locale(
        &self,
        qq: &str,
        group: &str,
        msg: &str,
        surface: Surface,
    ) -> Locale {
        if let Some(loc) = peek_raw_header_locale(msg) {
            return loc;
        }
        let qq_owned = qq.to_string();
        let group_owned = group.to_string();
        self.rt
            .db
            .read(move |db| {
                Ok(db
                    .prefs()
                    .effective(SessionKey {
                        qq: &qq_owned,
                        group: &group_owned,
                    })?
                    .lang)
            })
            .await
            .ok()
            .flatten()
            .unwrap_or_else(|| surface.default_locale())
    }

    /// Runs `req` and yields incremental [`TurnEvent`]s for `curl` SSE and Telegram/Discord progressive editing.
    pub async fn run_stream(&self, req: Request) -> TurnStream {
        self.run_stream_with_hard_cap(req, None).await
    }

    /// Runs `req` and yields incremental [`TurnEvent`]s while optionally clamping the hard wait ceiling.
    ///
    /// Spawns a background channel immediately so slow skills allow typing indicators and SSE
    /// response headers to start without blocking on `prepare_turn`.
    #[allow(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "preserve public async API signature while deferring prepare_turn into spawned channel (Clippy 1.100 triggers both lints)"
    )]
    pub async fn run_stream_with_hard_cap(
        &self,
        req: Request,
        max_hard_timeout: Option<Duration>,
    ) -> TurnStream {
        self.metrics.requests_total.fetch_add(1, Ordering::Relaxed);
        self.rt.telemetry.record_surface(surface_label(&req));
        let outcome =
            TurnOutcomeGuard::new(Arc::clone(&self.metrics), Arc::clone(&self.rt.telemetry));
        let rt = Arc::clone(&self.rt);
        let guards = Arc::clone(&self.guards);
        let metrics = Arc::clone(&self.metrics);
        let tasks = self.tasks.clone();
        let shutdown = self.shutdown.clone();
        let race_override = self.race_timeout_override;
        TurnStream(ChannelStream::spawn_channel(
            STREAM_CHANNEL_CAPACITY,
            move |tx| async move {
                let prepared = prepare_turn(&rt, &guards, &metrics, req).await;
                match prepared {
                    Ok(TurnPreparation::Immediate(reply)) => {
                        let _ = tx.send(Ok(TurnEvent::done(reply))).await;
                        outcome.record(TurnOutcome::Ok);
                    }
                    Ok(TurnPreparation::RateLimited(err)) => {
                        let _ = tx.send(Err(err)).await;
                        outcome.record(TurnOutcome::RateLimited);
                    }
                    Err(err) => {
                        let _ = tx.send(Err(err)).await;
                        outcome.record(TurnOutcome::Err);
                    }
                    Ok(TurnPreparation::Ai(plan)) => {
                        let deadlines = Self::resolve_plan_timeouts(
                            &rt,
                            race_override,
                            &plan,
                            max_hard_timeout,
                        );
                        let ok =
                            race::stream_ai_with_race(rt, tasks, shutdown, plan, deadlines, tx)
                                .await;
                        outcome.record(if ok {
                            TurnOutcome::Ok
                        } else {
                            TurnOutcome::Err
                        });
                    }
                }
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use futures_util::StreamExt;
    use rb_core::dsl::TagSet;
    use rb_core::{Message, Part, Role, Target};
    use rb_store::EntryKind;
    use smallvec::smallvec;

    use super::*;
    use crate::plan::{ExecutionPlan, StandardPlan};

    fn test_engine() -> Engine {
        let mut cfg = Config::default();
        cfg.server.rate_limit_per_min = 60;
        Engine::new(rb_infra::test_support::runtime_with_config(cfg).unwrap())
    }

    #[tokio::test]
    async fn dsl_errors_and_builtins_work_in_both_locales() {
        let engine = test_engine();

        // Localized DSL syntax errors
        let err_zh = engine
            .execute(Request {
                qq: "u1".to_string(),
                msg: "/g<99> hi".to_string(),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(err_zh.user_message().contains("0~42"));

        let err_en = engine
            .execute(Request {
                qq: "u2".to_string(),
                msg: "/g#en<99> hi".to_string(),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(err_en.user_message().contains("between 0 and 42"));

        // Clear & context builtins
        let clr_empty = engine
            .execute(Request {
                qq: "u1".to_string(),
                msg: "clear".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(clr_empty, Reply::text("📭 当前没有需要清空的会话记忆"));

        let ctx_empty_en = engine
            .execute(Request {
                qq: "u1".to_string(),
                msg: "#en context".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(matches!(
            ctx_empty_en,
            Reply::Text { ref text, .. }
                if text.contains("Context memory: off (limit 7 turns)")
                    && text.contains("No conversation memory yet")
        ));

        // Empty prefixed route shows alias chain; regular words like `name`/`chain` proceed to AI.
        engine
            .db()
            .sync_db()
            .entries()
            .set(EntryKind::Alias, "fast", "g", "u1", 1)
            .unwrap();
        engine
            .db()
            .sync_db()
            .entries()
            .set(EntryKind::Alias, "g", "gemini/gemini-2.5-flash", "u1", 2)
            .unwrap();

        let chain = engine
            .execute(Request {
                qq: "u1".to_string(),
                msg: "/fast".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            chain,
            Reply::text("/fast -> /g -> /gemini/gemini-2.5-flash")
        );

        let name_err = engine
            .execute(Request {
                qq: "u1".to_string(),
                msg: "/fast name".to_string(),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(
            name_err
                .user_message()
                .contains("GOOGLE_GENERATIVE_AI_API_KEY")
        );

        let chain_err = engine
            .execute(Request {
                qq: "u1".to_string(),
                msg: "/fast chain".to_string(),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(
            chain_err
                .user_message()
                .contains("GOOGLE_GENERATIVE_AI_API_KEY")
        );

        let snap = engine.metrics();
        assert!(snap.requests_total >= 6);
        assert!(snap.skill_turns >= 3);
        assert!(snap.ai_turns >= 2);
    }

    #[tokio::test]
    async fn stage1_skills_and_stream_run_cleanly() {
        let engine = test_engine();
        let stream = engine
            .run_stream(Request {
                qq: "u1".to_string(),
                msg: "#en help".to_string(),
                ..Default::default()
            })
            .await;
        let events: Vec<_> = stream.collect().await;
        assert_eq!(events.len(), 1);
        match events[0].as_ref().unwrap() {
            TurnEvent::Done(reply) => match reply.as_ref() {
                Reply::Text { text, .. } => {
                    assert!(text.contains("rachibot Guide"));
                }
                other => panic!("unexpected reply {other:?}"),
            },
            other => panic!("unexpected event {other:?}"),
        }

        // Prefixed model `ping` passes Stage 1 (supports_prefixed_model() == false), reaches AI plan,
        // and fails cleanly with missing Gemini key rather than hijacking into "pong".
        engine
            .db()
            .sync_db()
            .entries()
            .set(EntryKind::Alias, "g", "gemini/gemini-2.5-flash", "u1", 1)
            .unwrap();
        let err = engine
            .execute(Request {
                qq: "u1".to_string(),
                msg: "/g#en ping".to_string(),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(err.user_message().contains("GOOGLE_GENERATIVE_AI_API_KEY"));
    }

    #[tokio::test]
    async fn tag_alias_does_not_hijack_stage1_commands() {
        let engine = test_engine();
        engine
            .db()
            .sync_db()
            .entries()
            .set(EntryKind::Alias, "gemini", "openai/gpt-5", "u1", 1)
            .unwrap();

        // `#gemini` on Stage-1 `models` must trigger Gemini model listing, not `/gemini` AI alias.
        let models_err = engine
            .execute(Request {
                qq: "u1".to_string(),
                msg: "#gemini#en models".to_string(),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(
            models_err
                .user_message()
                .contains("GOOGLE_GENERATIVE_AI_API_KEY")
        );

        // `#gemini` on normal AI prompts must still route via `/gemini` (`openai/gpt-5` -> OpenRouter).
        let chat_err = engine
            .execute(Request {
                qq: "u1".to_string(),
                msg: "#gemini#en hello world".to_string(),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(chat_err.user_message().contains("OPENROUTER_API_KEY"));

        // Explicit `/gemini` model prefix must still bypass non-prefixed Stage-1 `models`.
        let explicit_err = engine
            .execute(Request {
                qq: "u1".to_string(),
                msg: "/gemini#en models".to_string(),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(explicit_err.user_message().contains("OPENROUTER_API_KEY"));
    }

    #[tokio::test]
    async fn race_timeout_without_memos_returns_localized_timeout_unavailable() {
        use rb_infra::test_support::{MockHttpServer, MockResponse};

        let srv = MockHttpServer::spawn_sequence(vec![
            MockResponse::sse("data: [DONE]\n\n").with_delay(Duration::from_secs(5)),
        ])
        .await
        .unwrap();

        let mut cfg = Config::default();
        cfg.server.rate_limit_per_min = 60;
        cfg.providers.openrouter_api_key = rb_infra::config::Secret::from("or-key");
        cfg.providers.openrouter_base_url = srv.url().to_string();
        let rt = rb_infra::test_support::runtime_with_config(cfg).unwrap();
        let engine = Engine::new(rt).with_race_timeout(Duration::from_millis(50));

        let plan = dummy_ai_plan(
            Target::parse("openrouter/openai/gpt-5").unwrap(),
            Vec::new(),
            None,
        );
        let err = race::execute_ai_with_race(
            Arc::clone(engine.runtime()),
            engine.tasks().clone(),
            CancellationToken::new(),
            plan,
            TurnDeadlines {
                detach_timeout: Duration::from_millis(50),
                foreground_hard: Duration::from_millis(50),
                background_hard: Duration::from_millis(50),
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind(), rb_core::ErrorKind::Unavailable);
        let msg = err.render(Locale::En).to_ascii_lowercase();
        assert!(
            msg.contains("timed out"),
            "expected timeout msg, got: {msg}"
        );
    }

    #[tokio::test]
    async fn dropped_stream_keeps_metrics_balanced() {
        use rb_infra::test_support::{MockHttpServer, MockResponse};

        let srv = MockHttpServer::spawn_sequence(vec![
            MockResponse::sse("data: [DONE]\n\n").with_delay(Duration::from_secs(5)),
        ])
        .await
        .unwrap();

        let mut cfg = Config::default();
        cfg.server.rate_limit_per_min = 60;
        cfg.providers.openrouter_api_key = rb_infra::config::Secret::from("or-key");
        cfg.providers.openrouter_base_url = srv.url().to_string();
        let engine = Engine::new(rb_infra::test_support::runtime_with_config(cfg).unwrap());
        engine
            .db()
            .sync_db()
            .entries()
            .set(EntryKind::Alias, "g", "openrouter/openai/gpt-5", "u1", 1)
            .unwrap();

        let stream = engine
            .run_stream(Request {
                qq: "u1".to_string(),
                msg: "/g slow question".to_string(),
                ..Default::default()
            })
            .await;
        drop(stream);
        tokio::time::sleep(Duration::from_millis(30)).await;
        let snap = engine.metrics();
        assert_eq!(snap.requests_total, 1);
        assert_eq!(snap.requests_ok + snap.requests_err, snap.requests_total);
    }

    #[tokio::test]
    async fn stateless_zero_context_and_versus_image_tag_consumption() {
        let engine = test_engine();
        engine
            .db()
            .sync_db()
            .entries()
            .set(EntryKind::Alias, "g", "gemini/gemini-2.5-flash", "u1", 1)
            .unwrap();
        engine
            .db()
            .sync_db()
            .entries()
            .set(
                EntryKind::Alias,
                "img",
                "gemini/gemini-2.5-flash-image",
                "u1",
                1,
            )
            .unwrap();
        engine
            .db()
            .sync_db()
            .entries()
            .set(EntryKind::Alias, "vs", "openai/gpt-5", "u1", 1)
            .unwrap();

        let prep = prepare_turn(
            engine.runtime(),
            engine.guards(),
            &engine.metrics,
            Request {
                qq: "u1".to_string(),
                msg: "/g#en#ratio:16:9#vs:img<0> draw cat".to_string(),
                ..Default::default()
            },
        )
        .await;
        let TurnPreparation::Ai(ExecutionPlan::Standard(plan)) = prep.unwrap() else {
            panic!("expected Standard Ai turn preparation");
        };
        assert!(plan.skip_context);
        assert_eq!(plan.explicit_len, None);
        // `#ratio` is consumed because `#vs:img` is a Gemini image contender, and `#vs:img`
        // should not be routed as the `#vs` alias because `vs` is reserved/keyed.
        assert_eq!(plan.target.raw_spec(), "gemini/gemini-2.5-flash");
        assert!(plan.instructions.is_empty());
    }

    #[tokio::test]
    async fn deepseek_and_openrouter_routing_surfaces_expected_api_keys() {
        let engine = test_engine();

        for msg in [
            "/deepseek/deepseek-flash#en hi",
            "#deepseek#en models",
            "#deepseek#en credits",
        ] {
            let err = engine
                .execute(Request {
                    qq: "u1".to_string(),
                    msg: msg.to_string(),
                    ..Default::default()
                })
                .await
                .unwrap_err();
            assert!(
                err.user_message().contains("DEEPSEEK_API_KEY"),
                "expected DEEPSEEK_API_KEY error for {msg}, got: {}",
                err.user_message()
            );
        }

        for msg in [
            "/openrouter/deepseek/deepseek-r1#en hi",
            "/deepseek/deepseek-r1@together#en hi",
        ] {
            let err = engine
                .execute(Request {
                    qq: "u1".to_string(),
                    msg: msg.to_string(),
                    ..Default::default()
                })
                .await
                .unwrap_err();
            assert!(
                err.user_message().contains("OPENROUTER_API_KEY"),
                "expected OPENROUTER_API_KEY error for {msg}, got: {}",
                err.user_message()
            );
        }
    }

    fn dummy_ai_plan(target: Target, versus: Vec<Target>, judge: Option<Target>) -> ExecutionPlan {
        ExecutionPlan::Standard(Box::new(StandardPlan {
            qq: "u1".to_string(),
            group: String::new(),
            locale: Locale::En,
            target,
            image_opts: None,
            jev_rule_yaml: None,
            versus,
            judge,
            effective_tags: TagSet::new(),
            instructions: Arc::from(Vec::<String>::new()),
            all_messages: Arc::from(vec![Message {
                role: Role::User,
                parts: smallvec![Part::text("hi")],
            }]),
            turn_messages: Vec::new(),
            raw_msg: "hi".to_string(),
            raw_ref: String::new(),
            judge_question: String::new(),
            want_memo: false,
            skip_context: true,
            explicit_len: None,
            clear_epoch: 0,
            post_process: None,
        }))
    }

    #[test]
    fn plan_timeouts_defaults_override_and_opencode_routes() {
        let mut cfg = Config::default();
        cfg.server.rate_limit_per_min = 60;
        let engine = Engine::new(rb_infra::test_support::runtime_with_config(cfg).unwrap());

        let gemini = Target::parse("gemini/gemini-2.5-flash").unwrap();
        let deepseek = Target::parse("deepseek/deepseek-reasoner").unwrap();
        let openrouter = Target::parse("openai/gpt-5").unwrap();
        let opencode = Target::parse("opencode/anthropic/claude-sonnet-4").unwrap();

        let gemini_plan = dummy_ai_plan(gemini.clone(), Vec::new(), None);
        assert!(!gemini_plan.uses_opencode());
        assert_eq!(
            engine.plan_timeouts(&gemini_plan),
            TurnDeadlines {
                detach_timeout: Duration::from_secs(90),
                foreground_hard: Duration::from_secs(3600),
                background_hard: Duration::from_secs(3600),
            }
        );

        let deepseek_plan = dummy_ai_plan(deepseek, Vec::new(), None);
        assert_eq!(
            engine.plan_timeouts(&deepseek_plan),
            TurnDeadlines {
                detach_timeout: Duration::from_secs(90),
                foreground_hard: Duration::from_secs(3600),
                background_hard: Duration::from_secs(3600),
            }
        );

        let openrouter_plan = dummy_ai_plan(openrouter, Vec::new(), None);
        assert_eq!(
            engine.plan_timeouts(&openrouter_plan),
            TurnDeadlines {
                detach_timeout: Duration::from_secs(90),
                foreground_hard: Duration::from_secs(3600),
                background_hard: Duration::from_secs(3600),
            }
        );

        // Without Memos configured, foreground cap clamps both foreground and background hard caps.
        assert_eq!(
            Engine::resolve_plan_timeouts(
                engine.runtime(),
                None,
                &gemini_plan,
                Some(Duration::from_mins(14)),
            ),
            TurnDeadlines {
                detach_timeout: Duration::from_secs(90),
                foreground_hard: Duration::from_mins(14),
                background_hard: Duration::from_mins(14),
            }
        );

        let direct_oc = dummy_ai_plan(opencode.clone(), Vec::new(), None);
        assert!(direct_oc.uses_opencode());
        assert_eq!(
            engine.plan_timeouts(&direct_oc),
            TurnDeadlines {
                detach_timeout: Duration::from_secs(90),
                foreground_hard: Duration::from_secs(3600),
                background_hard: Duration::from_secs(3600),
            }
        );

        let vs_oc = dummy_ai_plan(gemini.clone(), vec![opencode.clone()], None);
        assert!(vs_oc.uses_opencode());
        assert_eq!(
            engine.plan_timeouts(&vs_oc),
            TurnDeadlines {
                detach_timeout: Duration::from_secs(90),
                foreground_hard: Duration::from_secs(3600),
                background_hard: Duration::from_secs(3600),
            }
        );

        let judge_oc = dummy_ai_plan(gemini, Vec::new(), Some(opencode));
        assert!(judge_oc.uses_opencode());
        assert_eq!(
            engine.plan_timeouts(&judge_oc),
            TurnDeadlines {
                detach_timeout: Duration::from_secs(90),
                foreground_hard: Duration::from_secs(3600),
                background_hard: Duration::from_secs(3600),
            }
        );

        // With Memos configured, foreground_hard obeys the 14m cap while background_hard keeps `hard`.
        let mut memos_cfg = Config::default();
        memos_cfg.memos.url = "https://memos.example.invalid".to_string();
        memos_cfg.memos.token = rb_infra::config::Secret::from("memos-tok");
        let memos_engine =
            Engine::new(rb_infra::test_support::runtime_with_config(memos_cfg).unwrap());
        assert_eq!(
            Engine::resolve_plan_timeouts(
                memos_engine.runtime(),
                None,
                &direct_oc,
                Some(Duration::from_mins(14)),
            ),
            TurnDeadlines {
                detach_timeout: Duration::from_secs(90),
                foreground_hard: Duration::from_mins(14),
                background_hard: Duration::from_secs(3600),
            }
        );

        let mut custom_cfg = Config::default();
        custom_cfg.providers.opencode_timeout_secs = 7200;
        let custom_engine =
            Engine::new(rb_infra::test_support::runtime_with_config(custom_cfg).unwrap());
        assert_eq!(
            custom_engine.plan_timeouts(&direct_oc),
            TurnDeadlines {
                detach_timeout: Duration::from_secs(90),
                foreground_hard: Duration::from_secs(7200),
                background_hard: Duration::from_secs(7200),
            }
        );

        let overridden = engine.with_race_timeout(Duration::from_secs(12));
        assert_eq!(
            overridden.plan_timeouts(&gemini_plan),
            TurnDeadlines {
                detach_timeout: Duration::from_secs(12),
                foreground_hard: Duration::from_secs(12),
                background_hard: Duration::from_secs(12),
            }
        );
        assert_eq!(
            overridden.plan_timeouts(&direct_oc),
            TurnDeadlines {
                detach_timeout: Duration::from_secs(12),
                foreground_hard: Duration::from_secs(12),
                background_hard: Duration::from_secs(12),
            }
        );
    }

    fn opencode_mock_response(idx: usize) -> rb_infra::test_support::MockResponse {
        use rb_infra::test_support::MockResponse;
        match idx % 4 {
            0 => MockResponse::json(format!(r#"{{"id":"s_{}"}}"#, idx / 4)),
            1 => MockResponse::json("{}"),
            2 => MockResponse::json("{}").with_delay(Duration::from_millis(120)),
            _ => MockResponse::json(
                r#"{"data":[{"content":[{"type":"text","text":"opencode ok"}]}]}"#,
            ),
        }
    }

    #[tokio::test]
    async fn race_functions_honor_hard_timeout_past_detach_timeout_without_memos() {
        use rb_infra::test_support::{MockHttpServer, shared_http};

        let srv = MockHttpServer::spawn_handler(|idx, _| opencode_mock_response(idx))
            .await
            .unwrap();
        let mut cfg = Config::default();
        cfg.server.rate_limit_per_min = 60;
        cfg.providers.opencode_url = srv.url().to_string();
        let rt = Runtime::with_http(cfg, Db::open_in_memory().unwrap(), shared_http().unwrap());
        let engine = Engine::new(rt);
        let target = Target::parse("opencode/anthropic/claude-sonnet-4").unwrap();

        let deadlines = TurnDeadlines {
            detach_timeout: Duration::from_millis(25),
            foreground_hard: Duration::from_secs(3),
            background_hard: Duration::from_secs(3),
        };
        let reply = race::execute_ai_with_race(
            Arc::clone(engine.runtime()),
            engine.tasks().clone(),
            CancellationToken::new(),
            dummy_ai_plan(target.clone(), Vec::new(), None),
            deadlines,
        )
        .await
        .unwrap();
        assert_eq!(reply, Reply::markdown("opencode ok"));

        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let ok = race::stream_ai_with_race(
            Arc::clone(engine.runtime()),
            engine.tasks().clone(),
            CancellationToken::new(),
            dummy_ai_plan(target, Vec::new(), None),
            deadlines,
            tx,
        )
        .await;
        assert!(ok);
        let mut events = Vec::new();
        while let Some(item) = rx.recv().await {
            events.push(item.unwrap());
        }
        match events.last() {
            Some(TurnEvent::Done(reply)) => match reply.as_ref() {
                Reply::Text { text, .. } => assert_eq!(text, "opencode ok"),
                _ => panic!("expected text"),
            },
            other => panic!("unexpected trailing stream event: {other:?}"),
        }
    }

    #[tokio::test]
    async fn plain_cjk_and_emoji_messages_pass_stage1_without_panic() {
        let engine = test_engine();
        for msg in ["你好", "你", "😀", "你好世界"] {
            let err = engine
                .execute(Request {
                    qq: "u1".to_string(),
                    msg: msg.to_string(),
                    ..Default::default()
                })
                .await
                .unwrap_err();
            assert_eq!(err.kind(), rb_core::ErrorKind::NotFound);
            assert!(
                !err.user_message().is_empty(),
                "expected non-empty error for {msg}"
            );
        }

        engine
            .db()
            .sync_db()
            .entries()
            .set(EntryKind::Alias, "j", "jev/openai/gpt-5", "u1", 1)
            .unwrap();
        let jev_chain = engine
            .execute(Request {
                qq: "u1".to_string(),
                msg: "/j".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(jev_chain, Reply::text("/j -> /jev/openai/gpt-5"));
    }

    #[tokio::test]
    async fn route_override_respects_tag_route_without_false_cycle() {
        let engine = test_engine();
        engine
            .db()
            .sync_db()
            .entries()
            .set(EntryKind::Alias, "fast", "gemini/gemini-2.5-flash", "u1", 1)
            .unwrap();
        engine
            .db()
            .sync_db()
            .entries()
            .set(EntryKind::Alias, "help", "fast", "u1", 1)
            .unwrap();

        let err = engine
            .execute(Request {
                qq: "u1".to_string(),
                msg: "#fast#en help why did my command fail?".to_string(),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(
            err.user_message().contains("GOOGLE_GENERATIVE_AI_API_KEY"),
            "expected Gemini execution error rather than cycle error, got: {}",
            err.user_message()
        );
    }

    #[tokio::test]
    async fn opencode_tag_alias_does_not_hijack_stage1_and_preserves_patch_and_rejects_image_only()
    {
        let engine = test_engine();
        engine
            .db()
            .sync_db()
            .entries()
            .set(
                EntryKind::Alias,
                "oc",
                "opencode/anthropic/claude-sonnet-4",
                "u1",
                1,
            )
            .unwrap();

        // `#oc` tag alias does NOT hijack Stage-1 `#en help`
        let help_reply = engine
            .execute(Request {
                qq: "u1".to_string(),
                msg: "#oc#en help".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(matches!(
            help_reply,
            Reply::Text { ref text, .. } if text.contains("rachibot Guide")
        ));

        // `/oc` with attachment-only rejects with InvalidInput instead of sending empty text
        let att_err = engine
            .execute(Request {
                qq: "u1".to_string(),
                msg: "/oc".to_string(),
                image: "https://example.com/a.png".to_string(),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(att_err.kind(), rb_core::ErrorKind::InvalidInput);

        // `#oc` + Stage-1 PromptPatch (`help <question>`) forwards reference manual to OpenCodePlan
        let prep = prepare_turn(
            engine.runtime(),
            engine.guards(),
            &engine.metrics,
            Request {
                qq: "u1".to_string(),
                msg: "#oc#en help how do I set an alias?".to_string(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        match prep {
            TurnPreparation::Ai(ExecutionPlan::OpenCode(plan)) => {
                assert!(plan.raw_msg.contains("how do I set an alias?"));
                assert!(plan.raw_msg.contains("<reference>"));
            }
            other => panic!("expected OpenCode plan preserving PromptPatch, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn uppercase_vs_judge_and_image_tags_are_recognized() {
        let engine = test_engine();
        engine
            .db()
            .sync_db()
            .entries()
            .set(EntryKind::Alias, "g", "gemini/gemini-2.5-flash", "u1", 1)
            .unwrap();
        engine
            .db()
            .sync_db()
            .entries()
            .set(
                EntryKind::Alias,
                "img",
                "gemini/gemini-2.5-flash-image",
                "u1",
                1,
            )
            .unwrap();
        engine
            .db()
            .sync_db()
            .entries()
            .set(EntryKind::Prompt, "RATIO", "SHOULD_BE_CONSUMED", "u1", 1)
            .unwrap();

        let prep = prepare_turn(
            engine.runtime(),
            engine.guards(),
            &engine.metrics,
            Request {
                qq: "u1".to_string(),
                msg: "/img#en#VS:g#JUDGE:g#RATIO:16:9#SIZE:2k#BG:transparent#SEARCH draw cat"
                    .to_string(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let TurnPreparation::Ai(ExecutionPlan::Standard(plan)) = prep else {
            panic!("expected Standard plan");
        };
        assert_eq!(plan.versus.len(), 1);
        assert_eq!(plan.versus[0].raw_spec(), "gemini/gemini-2.5-flash");
        assert_eq!(
            plan.judge.as_ref().map(Target::raw_spec),
            Some("gemini/gemini-2.5-flash")
        );
        let opts = plan.image_opts.as_ref().unwrap();
        assert_eq!(opts.aspect_ratio, "16:9");
        assert_eq!(opts.image_size, "2K");
        assert_eq!(opts.background, "transparent");
        assert!(opts.search);
        assert!(plan.instructions.is_empty());
    }

    #[tokio::test]
    async fn opencode_alias_with_vs_value_tag_uses_standard_versus_plan() {
        let engine = test_engine();
        engine
            .db()
            .sync_db()
            .entries()
            .set(
                EntryKind::Alias,
                "oc",
                "opencode/anthropic/claude-sonnet-4",
                "u1",
                1,
            )
            .unwrap();
        engine
            .db()
            .sync_db()
            .entries()
            .set(EntryKind::Alias, "g", "gemini/gemini-2.5-flash", "u1", 1)
            .unwrap();

        let prep = prepare_turn(
            engine.runtime(),
            engine.guards(),
            &engine.metrics,
            Request {
                qq: "u1".to_string(),
                msg: "/oc#vs:g compare rust vs go".to_string(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let TurnPreparation::Ai(ExecutionPlan::Standard(plan)) = prep else {
            panic!("expected Standard versus plan, got non-Standard");
        };
        assert_eq!(plan.target.raw_spec(), "opencode/anthropic/claude-sonnet-4");
        assert_eq!(plan.versus.len(), 1);
        assert_eq!(plan.versus[0].raw_spec(), "gemini/gemini-2.5-flash");
    }

    #[tokio::test]
    async fn opencode_bare_vs_and_judge_prompt_isolation() {
        let engine = test_engine();
        engine
            .db()
            .sync_db()
            .entries()
            .set(
                EntryKind::Alias,
                "oc",
                "opencode/anthropic/claude-sonnet-4",
                "u1",
                1,
            )
            .unwrap();
        engine
            .db()
            .sync_db()
            .entries()
            .set(EntryKind::Alias, "g", "gemini/gemini-2.5-flash", "u1", 1)
            .unwrap();
        engine
            .db()
            .sync_db()
            .entries()
            .set(EntryKind::Prompt, "judge", "CUSTOM_JUDGE_PROMPT", "u1", 1)
            .unwrap();

        let oc_vs = prepare_turn(
            engine.runtime(),
            engine.guards(),
            &engine.metrics,
            Request {
                qq: "u1".to_string(),
                msg: "/oc#vs help".to_string(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        match oc_vs {
            TurnPreparation::Ai(ExecutionPlan::OpenCode(plan)) => {
                assert_eq!(plan.raw_msg, "help");
            }
            other => panic!("expected OpenCode plan for `/oc#vs help`, got {other:?}"),
        }

        let jev_judge = prepare_turn(
            engine.runtime(),
            engine.guards(),
            &engine.metrics,
            Request {
                qq: "u1".to_string(),
                msg: "/jev/openai/gpt-5#judge evaluate this".to_string(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        match jev_judge {
            TurnPreparation::Ai(ExecutionPlan::Standard(plan)) => {
                let loaded = plan.instructions.iter().any(|s| s == "CUSTOM_JUDGE_PROMPT")
                    || plan
                        .jev_rule_yaml
                        .as_deref()
                        .is_some_and(|y| y.contains("CUSTOM_JUDGE_PROMPT"));
                assert!(loaded, "expected bare #judge prompt to load for /jev");
            }
            other => panic!("expected Standard plan for /jev#judge, got {other:?}"),
        }

        let vs_judge = prepare_turn(
            engine.runtime(),
            engine.guards(),
            &engine.metrics,
            Request {
                qq: "u1".to_string(),
                msg: "/g#vs:g#judge:g hi".to_string(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        match vs_judge {
            TurnPreparation::Ai(ExecutionPlan::Standard(plan)) => {
                assert!(
                    !plan.instructions.iter().any(|s| s == "CUSTOM_JUDGE_PROMPT"),
                    "valued #judge:g must not inject EntryKind::Prompt(\"judge\") into instructions: {:?}",
                    plan.instructions
                );
            }
            other => panic!("expected Standard plan for /g#vs:g#judge:g, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn race_skips_memos_detach_when_hard_timeout_not_greater_than_detach() {
        use rb_infra::test_support::{MockHttpServer, MockResponse, shared_http};

        let oc_srv = MockHttpServer::spawn_sequence(vec![
            MockResponse::json("{}").with_delay(Duration::from_millis(250)),
        ])
        .await
        .unwrap();
        let memos_srv =
            MockHttpServer::spawn_sequence(vec![MockResponse::json(r#"{"name":"memos/x"}"#)])
                .await
                .unwrap();

        let mut cfg = Config::default();
        cfg.server.rate_limit_per_min = 60;
        cfg.providers.opencode_url = oc_srv.url().to_string();
        cfg.memos.url = memos_srv.url().to_string();
        cfg.memos.token = rb_infra::config::Secret::from("memos-tok");
        let rt = Runtime::with_http(cfg, Db::open_in_memory().unwrap(), shared_http().unwrap());
        let engine = Engine::new(rt);
        let target = Target::parse("opencode/anthropic/claude-sonnet-4").unwrap();

        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let ok = race::stream_ai_with_race(
            Arc::clone(engine.runtime()),
            engine.tasks().clone(),
            CancellationToken::new(),
            dummy_ai_plan(target, Vec::new(), None),
            TurnDeadlines {
                detach_timeout: Duration::from_millis(40),
                foreground_hard: Duration::from_millis(40),
                background_hard: Duration::from_millis(40),
            },
            tx,
        )
        .await;
        assert!(!ok);
        let err = rx.recv().await.unwrap().unwrap_err();
        assert_eq!(err.kind(), rb_core::ErrorKind::Unavailable);
        assert!(memos_srv.requests().is_empty());
    }

    #[tokio::test]
    async fn race_reports_panicking_task_as_internal_error() {
        use rb_infra::test_support::{MockHttpServer, MockResponse, shared_http};

        let oc_srv = MockHttpServer::spawn_handler(|idx, _| match idx % 4 {
            0 => MockResponse::json(r#"{"id":"s_panic"}"#),
            1 | 2 => MockResponse::json("{}"),
            _ => MockResponse::json(r#"{"data":[{"content":[{"type":"text","text":"ok"}]}]}"#),
        })
        .await
        .unwrap();

        let mut cfg = Config::default();
        cfg.providers.opencode_url = oc_srv.url().to_string();
        let rt = Runtime::with_http(cfg, Db::open_in_memory().unwrap(), shared_http().unwrap());
        let engine = Engine::new(rt);
        let mut plan = dummy_ai_plan(
            Target::parse("opencode/anthropic/claude-sonnet-4").unwrap(),
            Vec::new(),
            None,
        );
        if let ExecutionPlan::Standard(ref mut sp) = plan {
            sp.post_process = Some(Arc::new(|_| Box::pin(async { panic!("boom") })));
        }
        let err = race::execute_ai_with_race(
            Arc::clone(engine.runtime()),
            engine.tasks().clone(),
            CancellationToken::new(),
            plan,
            TurnDeadlines {
                detach_timeout: Duration::from_secs(5),
                foreground_hard: Duration::from_secs(5),
                background_hard: Duration::from_secs(5),
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind(), rb_core::ErrorKind::Internal);
    }

    #[tokio::test]
    async fn race_aborts_upstream_on_early_client_drop() {
        use rb_infra::test_support::{MockHttpServer, MockResponse, shared_http};

        let oc_srv = MockHttpServer::spawn_sequence(vec![
            MockResponse::json("{}").with_delay(Duration::from_secs(5)),
        ])
        .await
        .unwrap();
        let mut cfg = Config::default();
        cfg.providers.opencode_url = oc_srv.url().to_string();
        let rt = Runtime::with_http(cfg, Db::open_in_memory().unwrap(), shared_http().unwrap());
        let engine = Engine::new(rt);
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        let started = tokio::time::Instant::now();
        let task = tokio::spawn(race::stream_ai_with_race(
            Arc::clone(engine.runtime()),
            engine.tasks().clone(),
            CancellationToken::new(),
            dummy_ai_plan(
                Target::parse("opencode/anthropic/claude-sonnet-4").unwrap(),
                Vec::new(),
                None,
            ),
            TurnDeadlines {
                detach_timeout: Duration::from_secs(10),
                foreground_hard: Duration::from_secs(10),
                background_hard: Duration::from_secs(10),
            },
            tx,
        ));
        tokio::time::sleep(Duration::from_millis(30)).await;
        drop(rx);
        let ok = task.await.unwrap();
        assert!(!ok);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test]
    async fn race_detached_background_hard_timeout_patches_memo_error() {
        use rb_infra::test_support::{MockHttpServer, MockResponse, shared_http};

        let oc_srv = MockHttpServer::spawn_sequence(vec![
            MockResponse::json("{}").with_delay(Duration::from_secs(5)),
        ])
        .await
        .unwrap();
        let memos_srv = MockHttpServer::spawn_handler(|_, req| {
            if req.method() == "POST" {
                MockResponse::json(r#"{"name":"memos/bg1"}"#)
            } else {
                MockResponse::json("{}")
            }
        })
        .await
        .unwrap();

        let mut cfg = Config::default();
        cfg.providers.opencode_url = oc_srv.url().to_string();
        cfg.memos.url = memos_srv.url().to_string();
        cfg.memos.token = rb_infra::config::Secret::from("memos-tok");
        let rt = Runtime::with_http(cfg, Db::open_in_memory().unwrap(), shared_http().unwrap());
        let engine = Engine::new(rt);
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let ok = race::stream_ai_with_race(
            Arc::clone(engine.runtime()),
            engine.tasks().clone(),
            CancellationToken::new(),
            dummy_ai_plan(
                Target::parse("opencode/anthropic/claude-sonnet-4").unwrap(),
                Vec::new(),
                None,
            ),
            TurnDeadlines {
                detach_timeout: Duration::from_millis(25),
                foreground_hard: Duration::from_secs(5),
                background_hard: Duration::from_millis(100),
            },
            tx,
        )
        .await;
        assert!(ok);
        let ev = rx.recv().await.unwrap().unwrap();
        assert!(matches!(ev, TurnEvent::Detached { memo_url } if memo_url.ends_with("/memos/bg1")));

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let reqs = memos_srv.requests();
            if let Some(patch) = reqs.iter().find(|r| r.method() == "PATCH") {
                assert!(patch.body.contains('❌'));
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for PATCH: {reqs:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn discord_surface_defaults_to_english_and_preserves_overrides() {
        use rb_infra::test_support::shared_http;
        let rt = Runtime::with_http(
            Config::default(),
            Db::open_in_memory().unwrap(),
            shared_http().unwrap(),
        );
        let engine = Engine::new(rt);

        assert_eq!(
            engine
                .effective_locale("u_dc", "g_dc", "", Surface::Discord)
                .await,
            Locale::En
        );
        assert_eq!(
            engine
                .effective_locale("u_dc", "g_dc", "", Surface::Http)
                .await,
            Locale::Zh
        );
        assert_eq!(
            engine
                .effective_locale("u_dc", "g_dc", "", Surface::Telegram)
                .await,
            Locale::Zh
        );

        let dc_labels = engine
            .execute(Request {
                qq: "u_dc".to_string(),
                group: "g_dc".to_string(),
                surface: Surface::Discord,
                msg: "labels".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(dc_labels, Reply::text("📭 No tags on this message"));

        let dc_zh = engine
            .execute(Request {
                qq: "u_dc".to_string(),
                group: "g_dc".to_string(),
                surface: Surface::Discord,
                msg: "#zh lang".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(matches!(dc_zh, Reply::Text { text, .. } if text.contains("zh")));

        let set_zh = engine
            .execute(Request {
                qq: "u_dc".to_string(),
                group: "g_dc".to_string(),
                surface: Surface::Discord,
                msg: "lang zh".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(matches!(set_zh, Reply::Text { text, .. } if text.contains("简体中文")));
        assert_eq!(
            engine
                .effective_locale("u_dc", "g_dc", "", Surface::Discord)
                .await,
            Locale::Zh
        );

        let reset_en = engine
            .execute(Request {
                qq: "u_dc".to_string(),
                group: "g_dc".to_string(),
                surface: Surface::Discord,
                msg: "lang reset".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(
            matches!(reset_en, Reply::Text { text, .. } if text.contains("en") && text.contains("English"))
        );
    }
}
