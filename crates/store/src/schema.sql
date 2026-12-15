-- One database holds every session. Rows are keyed by session and position, and
-- a save only replaces the changed suffix of each sequence.
--
-- Bodies are documents (see `document.rs`): JSON whose large strings live once in
-- `blobs`, so the same tool output, image or reasoning block costs its bytes once
-- however many rows, sessions and forks hold it.

CREATE TABLE sessions (
    sid INTEGER PRIMARY KEY,
    id TEXT NOT NULL UNIQUE,
    parent_id TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    title TEXT,
    slug TEXT,
    cwd TEXT,
    mode TEXT,
    reasoning_effort TEXT,
    model TEXT,
    fast_mode INTEGER,
    accounting TEXT,
    context_tokens INTEGER,
    context_tokens_history_len INTEGER,
    display_context_tokens INTEGER,
    cost_usd REAL NOT NULL DEFAULT 0,
    last_turn_id INTEGER NOT NULL DEFAULT 0,
    history_len INTEGER NOT NULL DEFAULT 0,
    record_count INTEGER NOT NULL DEFAULT 0,
    text_bytes INTEGER NOT NULL DEFAULT 0,
    -- The first 512 characters of the first user message, which the session
    -- list shows without reading `session_values`.
    preview TEXT
);
CREATE INDEX sessions_by_updated ON sessions (updated_at DESC, id DESC);
CREATE INDEX sessions_by_cwd ON sessions (cwd, updated_at DESC, id DESC);
CREATE INDEX sessions_by_parent ON sessions (parent_id) WHERE parent_id IS NOT NULL;

-- Session values that are large and change rarely, kept out of the session row so
-- that ordinary saves do not rewrite them. Tables with large values keep a rowid:
-- in a WITHOUT ROWID table a value is part of the key, and a lookup that passes
-- a large one reads its overflow pages.
CREATE TABLE session_values (
    sid INTEGER NOT NULL REFERENCES sessions (sid) ON DELETE CASCADE,
    name TEXT NOT NULL,
    value TEXT NOT NULL,
    PRIMARY KEY (sid, name)
);

-- Model history. The leading columns describe the item so navigation queries
-- never decode bodies.
CREATE TABLE history (
    sid INTEGER NOT NULL REFERENCES sessions (sid) ON DELETE CASCADE,
    idx INTEGER NOT NULL,
    -- Plain user turns in [0, idx].
    users INTEGER NOT NULL,
    user_turn INTEGER NOT NULL,
    visible INTEGER NOT NULL,
    note_kind TEXT,
    context TEXT,
    mode TEXT,
    base_mode TEXT,
    text_bytes INTEGER NOT NULL,
    body BLOB NOT NULL,
    -- `protocol::HistoryChain` over the conversation in [0, idx]. Upgraded
    -- databases declare it nullable, but no row holds NULL.
    chain BLOB NOT NULL,
    PRIMARY KEY (sid, idx)
);
CREATE INDEX history_user_turns ON history (sid, idx) WHERE user_turn;
CREATE INDEX history_visible ON history (sid, idx) WHERE visible;
CREATE INDEX history_contexts ON history (sid, context, idx) WHERE context IS NOT NULL;
CREATE INDEX history_modes ON history (sid, idx) WHERE mode IS NOT NULL;
CREATE INDEX history_base_modes ON history (sid, idx) WHERE base_mode IS NOT NULL;

-- Rows keyed by history position (turn metadata, title and context snapshots)
-- or by ordinal (checkpoint events).
CREATE TABLE side_rows (
    sid INTEGER NOT NULL REFERENCES sessions (sid) ON DELETE CASCADE,
    tbl INTEGER NOT NULL,
    key INTEGER NOT NULL,
    value TEXT NOT NULL,
    PRIMARY KEY (sid, tbl, key)
);

-- Transcript records. `rows_*` hold the cumulative estimated row count through
-- this record at each profile width, so any range's extent is one subtraction.
-- `indexed_text` is the record's search text as a document holding one JSON string.
-- `payload` is a document of the block, origin and tool state, one JSON line each.
CREATE TABLE transcript (
    sid INTEGER NOT NULL REFERENCES sessions (sid) ON DELETE CASCADE,
    idx INTEGER NOT NULL,
    block_idx INTEGER NOT NULL,
    history_idx INTEGER,
    kind TEXT NOT NULL,
    role TEXT NOT NULL,
    rows_20 INTEGER NOT NULL,
    rows_40 INTEGER NOT NULL,
    rows_80 INTEGER NOT NULL,
    rows_120 INTEGER NOT NULL,
    rows_160 INTEGER NOT NULL,
    rows_240 INTEGER NOT NULL,
    text_bytes INTEGER NOT NULL,
    tool_render_revision INTEGER NOT NULL,
    tool_call_id TEXT,
    tool_name TEXT,
    content_hash TEXT NOT NULL,
    first_line TEXT NOT NULL,
    indexed_text BLOB NOT NULL,
    payload BLOB NOT NULL,
    PRIMARY KEY (sid, idx)
);
CREATE INDEX transcript_blocks ON transcript (sid, block_idx, idx);
CREATE INDEX transcript_history ON transcript (sid, history_idx, idx) WHERE history_idx IS NOT NULL;
CREATE INDEX transcript_kinds ON transcript (sid, kind, idx);
CREATE INDEX transcript_roles ON transcript (sid, role, idx);

-- Large JSON string contents shared by every document that holds them, keyed by
-- their SHA-256. `data` is compressed like any other body.
CREATE TABLE blobs (
    id INTEGER PRIMARY KEY,
    hash BLOB NOT NULL UNIQUE,
    data BLOB NOT NULL
);

-- Which rows hold which blobs. `tbl` is the owning table (0 history, 1 transcript,
-- 2 requests) and `key` its position or request id. A blob lives while any row
-- refers to it.
CREATE TABLE blob_refs (
    sid INTEGER NOT NULL REFERENCES sessions (sid) ON DELETE CASCADE,
    tbl INTEGER NOT NULL,
    key INTEGER NOT NULL,
    blob INTEGER NOT NULL REFERENCES blobs (id),
    PRIMARY KEY (sid, tbl, key, blob)
) WITHOUT ROWID;
CREATE INDEX blob_refs_by_blob ON blob_refs (blob);

-- Conversation text of each history item that has any: user input, assistant
-- replies and compaction summaries. `search` indexes it for finding sessions.
CREATE TABLE search_text (
    id INTEGER PRIMARY KEY,
    sid INTEGER NOT NULL REFERENCES sessions (sid) ON DELETE CASCADE,
    idx INTEGER NOT NULL,
    text TEXT NOT NULL,
    UNIQUE (sid, idx)
);
CREATE VIRTUAL TABLE search USING fts5 (
    text,
    content = 'search_text',
    content_rowid = 'id',
    tokenize = 'trigram'
);
CREATE TRIGGER search_text_insert AFTER INSERT ON search_text BEGIN
    INSERT INTO search (rowid, text) VALUES (new.id, new.text);
END;
CREATE TRIGGER search_text_delete AFTER DELETE ON search_text BEGIN
    INSERT INTO search (search, rowid, text) VALUES ('delete', old.id, old.text);
END;

CREATE TABLE requests (
    id INTEGER PRIMARY KEY,
    sid INTEGER NOT NULL REFERENCES sessions (sid) ON DELETE CASCADE,
    request_id TEXT,
    kind TEXT,
    turn_id TEXT,
    ask_id TEXT,
    started_at INTEGER NOT NULL,
    completed_at INTEGER,
    provider TEXT,
    model TEXT,
    api_base TEXT,
    url TEXT,
    http_status INTEGER,
    history_len INTEGER,
    attempt INTEGER NOT NULL,
    stream INTEGER NOT NULL,
    prompt_cache_key TEXT,
    background INTEGER NOT NULL,
    raw_body_size INTEGER NOT NULL,
    response_kind TEXT,
    response_summary TEXT,
    error_summary TEXT,
    input_tokens INTEGER,
    output_tokens INTEGER,
    cache_read_tokens INTEGER,
    cache_write_tokens INTEGER,
    reasoning_tokens INTEGER,
    context_tokens INTEGER,
    cost_micros INTEGER,
    tokens_per_sec REAL,
    usage TEXT,
    body BLOB,
    response BLOB,
    error BLOB
);
CREATE INDEX requests_by_session ON requests (sid, started_at, id);

-- Prompts the user submitted, oldest first, for input recall.
CREATE TABLE prompts (
    id INTEGER PRIMARY KEY,
    text TEXT NOT NULL
);

-- Older calls fold by UTC day, provider, model, session and background flag.
-- Session deletion does not erase usage. Unknown attribution stays NULL.
CREATE TABLE usage (
    id INTEGER PRIMARY KEY,
    timestamp_ms INTEGER NOT NULL,
    calls INTEGER NOT NULL,
    model TEXT NOT NULL,
    prompt_tokens INTEGER NOT NULL,
    completion_tokens INTEGER NOT NULL,
    cost_usd REAL,
    cache_read_tokens INTEGER,
    cache_write_tokens INTEGER,
    reasoning_tokens INTEGER,
    provider TEXT,
    session_id TEXT,
    background INTEGER,
    folded INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX usage_by_time ON usage (timestamp_ms);
CREATE INDEX usage_pending ON usage (timestamp_ms) WHERE folded = 0;
