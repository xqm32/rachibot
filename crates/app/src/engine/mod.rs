//! Unified streaming-first AI & skill orchestration engine.

mod eval;
pub mod guards;
pub mod plan;
mod prepare;
pub mod race;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rb_core::i18n::Locale;
use rb_core::time::now_unix_secs;
use rb_core::{Reply, Request, Result, TurnEvent};
use rb_store::Db;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

pub(crate) use eval::{evaluate_ai_plan, stream_ai_plan};
use prepare::{TurnPreparation, prepare_turn};

use crate::config::Config;
use crate::engine::guards::Guards;
use crate::engine::race::DEFAULT_RACE_TIMEOUT;
use crate::infra::{ChannelStream, Runtime, STREAM_CHANNEL_CAPACITY};

const JANITOR_INTERVAL: Duration = Duration::from_secs(600);

/// Concrete, cancellable [`TurnEvent`] stream returned by [`Engine::run_stream`].
pub type TurnStream = ChannelStream<TurnEvent>;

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
    race_timeout: Duration,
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
            race_timeout: DEFAULT_RACE_TIMEOUT,
        }
    }

    /// Constructs the full [`Engine`] from [`Config`] and [`Db`].
    pub fn from_config(cfg: Config, db: Db) -> Result<Self> {
        let rt = Runtime::new(cfg, db)?;
        Ok(Self::new(rt))
    }

    /// Overrides the foreground timeout ceiling before detaching to Memos.
    pub const fn with_race_timeout(mut self, timeout: Duration) -> Self {
        self.race_timeout = timeout;
        self
    }

    pub const fn runtime(&self) -> &Arc<Runtime> {
        &self.rt
    }

    pub fn config(&self) -> &Config {
        &self.rt.cfg
    }

    pub fn db(&self) -> &Db {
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
    }

    /// Checks the per-sender rate limit outside the turn pipeline (e.g., `/7s` / `/card`),
    /// recording any rate-limit rejection in engine metrics.
    pub fn check_rate_limit(&self, qq: &str, loc: Locale) -> Result<()> {
        if self.guards.limiter.allow(qq) {
            return Ok(());
        }
        self.metrics.rate_limited.fetch_add(1, Ordering::Relaxed);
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

    /// Closes the task tracker and awaits all tracked background tasks to drain cleanly.
    pub async fn shutdown(&self) {
        self.tasks.close();
        self.tasks.wait().await;
    }

    /// Verifies SQLite readiness for health probes.
    pub fn ready(&self) -> Result<()> {
        self.rt.db.ping()
    }

    /// Resolves an alias chain against SQLite and stamps errors with `loc`.
    pub fn resolve_alias(&self, alias: &str, loc: Locale) -> Result<String> {
        let resolved = self
            .rt
            .db
            .entries()
            .resolve_alias(&[alias.to_string()], 42)
            .map_err(|e| e.with_locale(loc))?;
        Ok(resolved.target_spec)
    }

    /// Spawns a periodic background janitor pruning expired SQLite rows and in-memory guards.
    pub fn start_janitor(&self, cancel: CancellationToken) {
        let rt = Arc::clone(&self.rt);
        let guards = Arc::clone(&self.guards);
        self.tasks.spawn(async move {
            let mut ticker = tokio::time::interval(JANITOR_INTERVAL);
            ticker.tick().await;
            loop {
                tokio::select! {
                    () = cancel.cancelled() => break,
                    _ = ticker.tick() => {
                        let now = now_unix_secs();
                        let db = rt.db.clone();
                        match tokio::task::spawn_blocking(move || db.purge_expired(now)).await {
                            Ok(Ok(purged)) if purged > 0 => {
                                tracing::debug!(purged, "janitor purged expired sqlite rows");
                            }
                            Ok(Ok(_)) => {}
                            Ok(Err(err)) => {
                                tracing::warn!(%err, "janitor purge_expired failed");
                            }
                            Err(err) => {
                                tracing::warn!(%err, "janitor blocking task failed");
                            }
                        }
                        guards.prune();
                    }
                }
            }
        });
    }

    /// Executes `req` via the streaming core, racing against the 90s Memos async fallback.
    pub async fn execute(&self, req: Request) -> Result<Reply> {
        self.metrics.requests_total.fetch_add(1, Ordering::Relaxed);
        let res = match prepare_turn(&self.rt, &self.guards, &self.metrics, req).await {
            Ok(TurnPreparation::Immediate(reply)) => Ok(reply),
            Ok(TurnPreparation::Ai(plan)) => {
                race::execute_ai_with_race(
                    Arc::clone(&self.rt),
                    self.tasks.clone(),
                    plan,
                    self.race_timeout,
                )
                .await
            }
            Err(err) => Err(err),
        };
        if res.is_ok() {
            self.metrics.requests_ok.fetch_add(1, Ordering::Relaxed);
        } else {
            self.metrics.requests_err.fetch_add(1, Ordering::Relaxed);
        }
        res
    }

    /// Runs `req` and yields incremental [`TurnEvent`]s for `curl` SSE and Telegram/Discord progressive editing.
    pub fn run_stream(&self, req: Request) -> TurnStream {
        let rt = Arc::clone(&self.rt);
        let guards = Arc::clone(&self.guards);
        let metrics = Arc::clone(&self.metrics);
        let tasks = self.tasks.clone();
        let race_timeout = self.race_timeout;
        metrics.requests_total.fetch_add(1, Ordering::Relaxed);

        ChannelStream::spawn_channel(STREAM_CHANNEL_CAPACITY, move |tx| async move {
            match prepare_turn(&rt, &guards, &metrics, req).await {
                Ok(TurnPreparation::Immediate(reply)) => {
                    metrics.requests_ok.fetch_add(1, Ordering::Relaxed);
                    let _ = tx.send(Ok(TurnEvent::Done(reply))).await;
                }
                Ok(TurnPreparation::Ai(plan)) => {
                    if race::stream_ai_with_race(rt, tasks, plan, race_timeout, tx).await {
                        metrics.requests_ok.fetch_add(1, Ordering::Relaxed);
                    } else {
                        metrics.requests_err.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Err(err) => {
                    metrics.requests_err.fetch_add(1, Ordering::Relaxed);
                    let _ = tx.send(Err(err)).await;
                }
            }
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use futures_util::StreamExt;
    use rb_core::dsl::TagSet;
    use rb_core::{Message, Part, Role, Target};
    use rb_store::EntryKind;
    use smallvec::smallvec;

    use super::*;
    use crate::engine::plan::ResolvedAIPlan;

    fn test_engine() -> Engine {
        let mut cfg = Config::default();
        cfg.server.rate_limit_per_min = 60;
        let db = Db::open_in_memory().unwrap();
        Engine::from_config(cfg, db).unwrap()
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
            .entries()
            .set(EntryKind::Alias, "fast", "g", "u1", 1)
            .unwrap();
        engine
            .db()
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
        let events: Vec<_> = engine
            .run_stream(Request {
                qq: "u1".to_string(),
                msg: "#en help".to_string(),
                ..Default::default()
            })
            .collect()
            .await;
        assert_eq!(events.len(), 1);
        match events[0].as_ref().unwrap() {
            TurnEvent::Done(Reply::Text { text, .. }) => {
                assert!(text.contains("rachibot Guide"));
            }
            other => panic!("unexpected event {other:?}"),
        }

        // Prefixed model `ping` passes Stage 1 (supports_prefixed_model() == false), reaches AI plan,
        // and fails cleanly with missing Gemini key rather than hijacking into "pong".
        engine
            .db()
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
        let mut cfg = Config::default();
        cfg.server.rate_limit_per_min = 60;
        let db = Db::open_in_memory().unwrap();
        let rt = Runtime::new(cfg, db).unwrap();
        let engine = Engine::new(rt).with_race_timeout(Duration::from_nanos(1));

        let plan = Box::new(ResolvedAIPlan {
            qq: "u1".to_string(),
            group: String::new(),
            locale: Locale::En,
            target: Target::parse("gemini/gemini-2.5-flash").unwrap(),
            image_opts: None,
            jev_rule_yaml: None,
            versus: Vec::new(),
            judge: None,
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
            post_process: None,
        });
        let res = race::execute_ai_with_race(
            Arc::clone(engine.runtime()),
            engine.tasks().clone(),
            plan,
            Duration::from_nanos(1),
        )
        .await;
        assert!(res.is_err());
    }

    #[tokio::test]
    async fn stateless_zero_context_and_versus_image_tag_consumption() {
        let engine = test_engine();
        engine
            .db()
            .entries()
            .set(EntryKind::Alias, "g", "gemini/gemini-2.5-flash", "u1", 1)
            .unwrap();
        engine
            .db()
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
        let TurnPreparation::Ai(plan) = prep.unwrap() else {
            panic!("expected Ai turn preparation");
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
}
