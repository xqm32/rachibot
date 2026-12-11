-- SQLite-native schema (v1): STRICT typing, WITHOUT ROWID clustered primary keys,
-- cascading session ownership, and a partial TTL index on nullable plugin expirations.

CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
) WITHOUT ROWID, STRICT;

CREATE TABLE IF NOT EXISTS entries (
    kind       TEXT    NOT NULL,
    name       TEXT    NOT NULL,
    value      TEXT    NOT NULL,
    updated_by TEXT    NOT NULL DEFAULT '',
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (kind, name)
) WITHOUT ROWID, STRICT;

CREATE TABLE IF NOT EXISTS entry_revisions (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    kind       TEXT    NOT NULL,
    name       TEXT    NOT NULL,
    value      TEXT    NOT NULL,
    updated_by TEXT    NOT NULL DEFAULT '',
    updated_at INTEGER NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS idx_entry_revisions_lookup ON entry_revisions (kind, name, id);

CREATE TABLE IF NOT EXISTS user_prefs (
    user_id         TEXT NOT NULL,
    scope           TEXT NOT NULL,
    context_enabled INTEGER,
    cheerio_enabled INTEGER,
    context_len     INTEGER,
    lang            TEXT,
    extra_json      TEXT NOT NULL DEFAULT '{}',
    PRIMARY KEY (user_id, scope)
) WITHOUT ROWID, STRICT;

CREATE TABLE IF NOT EXISTS sessions (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id    TEXT    NOT NULL,
    group_id   TEXT    NOT NULL,
    thread     TEXT    NOT NULL DEFAULT '',
    expires_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    UNIQUE (user_id, group_id, thread)
) STRICT;
CREATE INDEX IF NOT EXISTS idx_sessions_expires ON sessions (expires_at);

CREATE TABLE IF NOT EXISTS session_turns (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id    INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    messages_json TEXT    NOT NULL,
    created_at    INTEGER NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS idx_session_turns_session ON session_turns (session_id, id);

CREATE TABLE IF NOT EXISTS session_usage (
    user_id        TEXT    NOT NULL,
    group_id       TEXT    NOT NULL,
    last_model     TEXT    NOT NULL DEFAULT '',
    last_in        INTEGER NOT NULL DEFAULT 0,
    last_out       INTEGER NOT NULL DEFAULT 0,
    last_reasoning INTEGER NOT NULL DEFAULT 0,
    last_total     INTEGER NOT NULL DEFAULT 0,
    last_cost      REAL,
    total_calls    INTEGER NOT NULL DEFAULT 0,
    total_in       INTEGER NOT NULL DEFAULT 0,
    total_out      INTEGER NOT NULL DEFAULT 0,
    total_cost     REAL    NOT NULL DEFAULT 0.0,
    updated_at     INTEGER NOT NULL DEFAULT 0,
    expires_at     INTEGER NOT NULL,
    PRIMARY KEY (user_id, group_id)
) WITHOUT ROWID, STRICT;
CREATE INDEX IF NOT EXISTS idx_session_usage_expires ON session_usage (expires_at);

CREATE TABLE IF NOT EXISTS plugin_kv (
    ns         TEXT    NOT NULL,
    scope      TEXT    NOT NULL,
    key        TEXT    NOT NULL,
    value      TEXT    NOT NULL,
    updated_at INTEGER NOT NULL,
    expires_at INTEGER,
    PRIMARY KEY (ns, scope, key)
) WITHOUT ROWID, STRICT;
CREATE INDEX IF NOT EXISTS idx_plugin_kv_expires ON plugin_kv (expires_at) WHERE expires_at IS NOT NULL;
