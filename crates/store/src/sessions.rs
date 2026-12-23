//! Normalized conversation sessions (`sessions` + `session_turns`) with O(1) TTL refresh,
//! cascade cleanup, and structured per-session token/cost telemetry (`session_usage`).

use rb_core::{DomainError, ErrorKind, MAX_HISTORY_TEXT_BYTES, Message, Result, SessionKey, Usage};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::{Db, sqlite_err};

const MAX_CONTEXT_TURNS: i64 = rb_core::dsl::MAX_CONTEXT_LENGTH as i64;
const MAX_SINGLE_TURN_TOKENS: u64 = 1_000_000_000_000_000;

/// Structured usage summary stored per `(user_id, group_id)` in `session_usage`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageSummary {
    pub last_model: String,
    pub last_in: u64,
    pub last_out: u64,
    pub last_reasoning: u64,
    pub last_total: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_cost: Option<f64>,
    pub total_calls: u64,
    pub total_in: u64,
    pub total_out: u64,
    pub total_cost: f64,
    pub updated_at: i64,
}

/// Typed repository view over `sessions`, `session_turns`, and `session_usage`.
#[derive(Debug, Clone, Copy)]
pub struct SessionsRepo<'a> {
    db: &'a Db,
}

impl<'a> SessionsRepo<'a> {
    pub(crate) const fn new(db: &'a Db) -> Self {
        Self { db }
    }

    /// Loads up to `limit` non-expired conversation turns in chronological order.
    pub fn load_context(
        &self,
        session: SessionKey<'_>,
        limit: usize,
        now_unix: i64,
    ) -> Result<Vec<Message>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let capped_limit = i64::try_from(limit)
            .unwrap_or(MAX_CONTEXT_TURNS)
            .min(MAX_CONTEXT_TURNS);
        let raws = self.db.with_read_conn(|conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT t.messages_json
                     FROM session_turns t
                     JOIN sessions s ON s.id = t.session_id
                     WHERE s.user_id = ?1 AND s.group_id = ?2 AND s.thread = '' AND s.expires_at > ?3
                     ORDER BY t.id DESC
                     LIMIT ?4",
                )
                .map_err(sqlite_err("prepare load_context"))?;
            let rows = stmt
                .query_map(
                    params![session.qq, session.group, now_unix, capped_limit],
                    |row| row.get::<_, String>(0),
                )
                .map_err(sqlite_err("query load_context"))?;
            let mut collected = Vec::with_capacity(usize::try_from(capped_limit).unwrap_or(16));
            for row in rows {
                collected.push(row.map_err(sqlite_err("read context row"))?);
            }
            Ok(collected)
        })?;

        let mut out = Vec::with_capacity(raws.len() * 2);
        for raw in raws.into_iter().rev() {
            match serde_json::from_str::<Vec<Message>>(&raw) {
                Ok(turn) => out.extend(turn),
                Err(err) => {
                    tracing::warn!(qq = session.qq, group = session.group, error = %err, "skipping corrupt context turn");
                }
            }
        }
        Ok(out)
    }

    /// Appends one sanitized conversation turn, refreshes the parent session TTL in O(1),
    /// and trims history to the newest 42 turns atomically.
    pub fn append_turn(
        &self,
        session: SessionKey<'_>,
        turn: &[Message],
        expires_at: i64,
        now_unix: i64,
    ) -> Result<()> {
        let Some(messages_json) = serialize_turn(turn)? else {
            return Ok(());
        };
        self.db.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sqlite_err("begin append_turn"))?;
            append_turn_tx(&tx, session, &messages_json, expires_at, now_unix)?;
            tx.commit().map_err(sqlite_err("commit append_turn"))?;
            Ok(())
        })
    }

    /// Returns the monotonic clear-fence epoch for `session` to prevent in-flight turns resurrecting cleared sessions.
    pub fn clear_epoch(&self, session: SessionKey<'_>) -> u64 {
        self.db.current_clear_epoch(session)
    }

    /// Clears conversation context for `session` (`ON DELETE CASCADE` removes child turns).
    /// Returns `true` when an active/stored session existed and was deleted.
    pub fn clear_context(&self, session: SessionKey<'_>) -> Result<bool> {
        self.db.with_conn(|conn| {
            let mut stmt = conn
                .prepare_cached(
                    "DELETE FROM sessions WHERE user_id = ?1 AND group_id = ?2 AND thread = ''",
                )
                .map_err(sqlite_err("prepare clear_context"))?;
            let deleted = stmt
                .execute(params![session.qq, session.group])
                .map_err(sqlite_err("clear_context"))?;
            let _ = self.db.record_clear_fence(session);
            Ok(deleted > 0)
        })
    }

    /// Atomically records token and cost statistics for `session` in a single SQLite `UPSERT`,
    /// resetting cumulative counters automatically when the prior TTL has expired.
    pub fn record_usage(
        &self,
        session: SessionKey<'_>,
        model_id: &str,
        usage: &Usage,
        expires_at: i64,
        now_unix: i64,
    ) -> Result<()> {
        self.db.with_conn(|conn| {
            record_usage_conn(conn, session, model_id, usage, expires_at, now_unix)
        })
    }

    /// Serializes `turn` after stripping large binary attachments so callers can drop media buffers
    /// before moving persistence work into `spawn_blocking`.
    pub fn prepare_turn_json(turn: &[Message]) -> Result<Option<String>> {
        serialize_turn(turn)
    }

    /// Atomically persists optional explicit context length, pre-serialized turn JSON, and usage stats.
    #[allow(
        clippy::too_many_arguments,
        reason = "atomic turn-state persistence API mirrors SQLite columns"
    )]
    pub fn persist_turn_state_json(
        &self,
        session: SessionKey<'_>,
        explicit_len: Option<u8>,
        serialized_turn: Option<&str>,
        context_expires_at: i64,
        model_id: &str,
        usage: &Usage,
        usage_expires_at: i64,
        now_unix: i64,
    ) -> Result<()> {
        self.db.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sqlite_err("begin persist_turn_state"))?;
            if let Some(len) = explicit_len {
                crate::prefs::upsert_context_len_tx(&tx, session.qq, session.pref_scope(), len)?;
            }
            if let Some(messages_json) = serialized_turn {
                append_turn_tx(&tx, session, messages_json, context_expires_at, now_unix)?;
            }
            record_usage_conn(&tx, session, model_id, usage, usage_expires_at, now_unix)?;
            tx.commit()
                .map_err(sqlite_err("commit persist_turn_state"))?;
            Ok(())
        })
    }

    /// Atomically persists turn state only if `session` was not cleared since `expected_clear_epoch`.
    /// Usage metrics are always recorded even if history resurrection was skipped.
    #[allow(
        clippy::too_many_arguments,
        reason = "atomic turn-state persistence API mirrors SQLite columns"
    )]
    pub fn persist_turn_state_json_guarded(
        &self,
        session: SessionKey<'_>,
        expected_clear_epoch: u64,
        explicit_len: Option<u8>,
        serialized_turn: Option<&str>,
        context_expires_at: i64,
        model_id: &str,
        usage: &Usage,
        usage_expires_at: i64,
        now_unix: i64,
    ) -> Result<bool> {
        self.db.with_conn(|conn| {
            let stale = self.db.current_clear_epoch(session) != expected_clear_epoch;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sqlite_err("begin persist_turn_state_guarded"))?;
            if !stale {
                if let Some(len) = explicit_len {
                    crate::prefs::upsert_context_len_tx(
                        &tx,
                        session.qq,
                        session.pref_scope(),
                        len,
                    )?;
                }
                if let Some(messages_json) = serialized_turn {
                    append_turn_tx(&tx, session, messages_json, context_expires_at, now_unix)?;
                }
            }
            record_usage_conn(&tx, session, model_id, usage, usage_expires_at, now_unix)?;
            tx.commit()
                .map_err(sqlite_err("commit persist_turn_state_guarded"))?;
            Ok(!stale)
        })
    }

    /// Atomically persists optional explicit context length, conversation turn, and usage stats
    /// in a single `BEGIN IMMEDIATE` transaction (pre-serializing JSON before locking SQLite).
    #[allow(
        clippy::too_many_arguments,
        reason = "atomic turn-state persistence API mirrors SQLite columns"
    )]
    pub fn persist_turn_state(
        &self,
        session: SessionKey<'_>,
        explicit_len: Option<u8>,
        turn: Option<&[Message]>,
        context_expires_at: i64,
        model_id: &str,
        usage: &Usage,
        usage_expires_at: i64,
        now_unix: i64,
    ) -> Result<()> {
        let serialized_turn = match turn {
            Some(msgs) => serialize_turn(msgs)?,
            None => None,
        };
        self.persist_turn_state_json(
            session,
            explicit_len,
            serialized_turn.as_deref(),
            context_expires_at,
            model_id,
            usage,
            usage_expires_at,
            now_unix,
        )
    }

    /// Reads non-expired typed usage stats for `session`.
    pub fn get_usage(
        &self,
        session: SessionKey<'_>,
        now_unix: i64,
    ) -> Result<Option<UsageSummary>> {
        self.db.with_read_conn(|conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT last_model, last_in, last_out, last_reasoning, last_total, last_cost,
                            total_calls, total_in, total_out, total_cost, updated_at
                     FROM session_usage
                     WHERE user_id = ?1 AND group_id = ?2 AND expires_at > ?3",
                )
                .map_err(sqlite_err("prepare get_usage"))?;
            stmt.query_row(params![session.qq, session.group, now_unix], |row| {
                Ok(UsageSummary {
                    last_model: row.get(0)?,
                    last_in: crate::to_u64(row.get(1)?),
                    last_out: crate::to_u64(row.get(2)?),
                    last_reasoning: crate::to_u64(row.get(3)?),
                    last_total: crate::to_u64(row.get(4)?),
                    last_cost: row.get(5)?,
                    total_calls: crate::to_u64(row.get(6)?),
                    total_in: crate::to_u64(row.get(7)?),
                    total_out: crate::to_u64(row.get(8)?),
                    total_cost: row.get(9)?,
                    updated_at: row.get(10)?,
                })
            })
            .optional()
            .map_err(sqlite_err("get_usage"))
        })
    }
}

fn serialize_turn(turn: &[Message]) -> Result<Option<String>> {
    if turn.is_empty() {
        return Ok(None);
    }
    let sanitized: Vec<Message> = turn
        .iter()
        .map(|m| m.sanitize_for_history(MAX_HISTORY_TEXT_BYTES))
        .collect();
    let json = serde_json::to_string(&sanitized).map_err(|e| {
        DomainError::wrap(
            ErrorKind::Internal,
            format!("serialize context turn: {e}"),
            e,
        )
    })?;
    Ok(Some(json))
}

fn append_turn_tx(
    conn: &rusqlite::Connection,
    session: SessionKey<'_>,
    messages_json: &str,
    expires_at: i64,
    now_unix: i64,
) -> Result<()> {
    let mut prune_stmt = conn
        .prepare_cached(
            "DELETE FROM sessions
             WHERE user_id = ?1 AND group_id = ?2 AND thread = '' AND expires_at <= ?3",
        )
        .map_err(sqlite_err("prepare prune expired session"))?;
    prune_stmt
        .execute(params![session.qq, session.group, now_unix])
        .map_err(sqlite_err("prune expired session"))?;

    let mut upsert_sess = conn
        .prepare_cached(
            "INSERT INTO sessions (user_id, group_id, thread, expires_at, updated_at)
             VALUES (?1, ?2, '', ?3, ?4)
             ON CONFLICT(user_id, group_id, thread) DO UPDATE SET
               expires_at = excluded.expires_at,
               updated_at = excluded.updated_at
             RETURNING id",
        )
        .map_err(sqlite_err("prepare upsert session"))?;
    let session_id: i64 = upsert_sess
        .query_row(
            params![session.qq, session.group, expires_at, now_unix],
            |row| row.get(0),
        )
        .map_err(sqlite_err("upsert session"))?;

    let mut insert_turn = conn
        .prepare_cached(
            "INSERT INTO session_turns (session_id, messages_json, created_at)
             VALUES (?1, ?2, ?3)",
        )
        .map_err(sqlite_err("prepare insert session_turn"))?;
    insert_turn
        .execute(params![session_id, messages_json, now_unix])
        .map_err(sqlite_err("insert session_turn"))?;

    let mut trim_stmt = conn
        .prepare_cached(
            "DELETE FROM session_turns
             WHERE session_id = ?1
               AND id <= (
                   SELECT id FROM session_turns
                   WHERE session_id = ?1
                   ORDER BY id DESC
                   LIMIT 1 OFFSET ?2
               )",
        )
        .map_err(sqlite_err("prepare trim session_turns"))?;
    trim_stmt
        .execute(params![session_id, MAX_CONTEXT_TURNS])
        .map_err(sqlite_err("trim session_turns"))?;
    Ok(())
}

fn record_usage_conn(
    conn: &rusqlite::Connection,
    session: SessionKey<'_>,
    model_id: &str,
    usage: &Usage,
    expires_at: i64,
    now_unix: i64,
) -> Result<()> {
    let last_in = to_i64_saturating(usage.input_tokens);
    let last_out = to_i64_saturating(usage.output_tokens);
    let last_reasoning = to_i64_saturating(usage.reasoning_tokens);
    let last_total = to_i64_saturating(usage.effective_total());
    let last_cost = usage
        .cost
        .filter(|c| c.is_finite() && *c >= 0.0 && *c <= 1e12);
    let cost_delta = last_cost.unwrap_or(0.0);

    let mut stmt = conn
        .prepare_cached(
            "INSERT INTO session_usage (
                 user_id, group_id,
                 last_model, last_in, last_out, last_reasoning, last_total, last_cost,
                 total_calls, total_in, total_out, total_cost, updated_at, expires_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 1, ?4, ?5, ?9, ?10, ?11)
             ON CONFLICT(user_id, group_id) DO UPDATE SET
                 last_model     = excluded.last_model,
                 last_in        = excluded.last_in,
                 last_out       = excluded.last_out,
                 last_reasoning = excluded.last_reasoning,
                 last_total     = excluded.last_total,
                 last_cost      = excluded.last_cost,
                 total_calls    = CASE
                     WHEN session_usage.expires_at <= excluded.updated_at THEN 1
                     ELSE session_usage.total_calls + 1
                 END,
                 total_in       = CASE
                     WHEN session_usage.expires_at <= excluded.updated_at THEN excluded.total_in
                     ELSE min(9223372036854775807 - excluded.total_in, session_usage.total_in) + excluded.total_in
                 END,
                 total_out      = CASE
                     WHEN session_usage.expires_at <= excluded.updated_at THEN excluded.total_out
                     ELSE min(9223372036854775807 - excluded.total_out, session_usage.total_out) + excluded.total_out
                 END,
                 total_cost     = CASE
                     WHEN session_usage.expires_at <= excluded.updated_at THEN excluded.total_cost
                     ELSE session_usage.total_cost + excluded.total_cost
                 END,
                 updated_at     = excluded.updated_at,
                 expires_at     = excluded.expires_at",
        )
        .map_err(sqlite_err("prepare record_usage"))?;
    stmt.execute(params![
        session.qq,
        session.group,
        model_id,
        last_in,
        last_out,
        last_reasoning,
        last_total,
        last_cost,
        cost_delta,
        now_unix,
        expires_at,
    ])
    .map_err(sqlite_err("record_usage"))?;
    Ok(())
}

fn to_i64_saturating(v: u64) -> i64 {
    i64::try_from(v.min(MAX_SINGLE_TURN_TOKENS)).unwrap_or(i64::MAX)
}
