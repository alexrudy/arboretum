-- The tables and their search indexes. A database which had these before `monarch-db`
-- counted them as `user_version` 1, so they stay one migration. Everything is
-- `IF NOT EXISTS` for a database from before there was search, which counted nothing.

CREATE TABLE IF NOT EXISTS logs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    timestamp INTEGER NOT NULL,
    service_name TEXT,
    level INTEGER,
    target TEXT,
    message TEXT,
    span_id TEXT,
    trace_id TEXT,
    attributes TEXT,
    created_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_logs_timestamp ON logs(timestamp);

CREATE INDEX IF NOT EXISTS idx_logs_service_name ON logs(service_name);

CREATE INDEX IF NOT EXISTS idx_logs_level ON logs(level);

CREATE INDEX IF NOT EXISTS idx_logs_target ON logs(target);

CREATE INDEX IF NOT EXISTS idx_logs_span_id ON logs(span_id);

CREATE TABLE IF NOT EXISTS spans (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    trace_id TEXT NOT NULL,
    span_id TEXT NOT NULL UNIQUE,
    parent_span_id TEXT,
    service_name TEXT,
    name TEXT NOT NULL,
    kind TEXT,
    start_time INTEGER NOT NULL,
    end_time INTEGER,
    level INTEGER,
    target TEXT,
    attributes TEXT,
    events TEXT,
    status TEXT,
    created_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_spans_trace_id ON spans(trace_id);

CREATE INDEX IF NOT EXISTS idx_spans_span_id ON spans(span_id);

CREATE INDEX IF NOT EXISTS idx_spans_service_name ON spans(service_name);

CREATE INDEX IF NOT EXISTS idx_spans_target ON spans(target);

CREATE INDEX IF NOT EXISTS idx_spans_level ON spans(level);

CREATE TABLE IF NOT EXISTS span_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    span_id TEXT NOT NULL,
    trace_id TEXT NOT NULL,
    service_name TEXT,
    name TEXT NOT NULL,
    timestamp INTEGER NOT NULL,
    level INTEGER,
    target TEXT,
    attributes TEXT,
    created_at INTEGER NOT NULL,
    FOREIGN KEY (span_id) REFERENCES spans(span_id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_span_events_span_id ON span_events(span_id);

CREATE INDEX IF NOT EXISTS idx_span_events_trace_id ON span_events(trace_id);

CREATE INDEX IF NOT EXISTS idx_span_events_timestamp ON span_events(timestamp);

CREATE INDEX IF NOT EXISTS idx_span_events_service_name ON span_events(service_name);

CREATE INDEX IF NOT EXISTS idx_span_events_level ON span_events(level);

CREATE VIRTUAL TABLE IF NOT EXISTS logs_fts USING fts5(text, tokenize = 'trigram');

CREATE TRIGGER IF NOT EXISTS logs_search_insert AFTER INSERT ON logs BEGIN
    INSERT INTO logs_fts(rowid, text) VALUES (new.id, coalesce(new.message, '') || ' ' || coalesce(CASE WHEN json_valid(new.attributes) THEN (SELECT group_concat(value, ' ') FROM json_each(new.attributes)) END, ''));
END;

CREATE TRIGGER IF NOT EXISTS logs_search_delete AFTER DELETE ON logs BEGIN
    DELETE FROM logs_fts WHERE rowid = old.id;
END;

CREATE VIRTUAL TABLE IF NOT EXISTS spans_fts USING fts5(text, tokenize = 'trigram');

CREATE TRIGGER IF NOT EXISTS spans_search_insert AFTER INSERT ON spans BEGIN
    INSERT INTO spans_fts(rowid, text) VALUES (new.id, coalesce(new.name, '') || ' ' || coalesce(CASE WHEN json_valid(new.attributes) THEN (SELECT group_concat(value, ' ') FROM json_each(new.attributes)) END, ''));
END;

CREATE TRIGGER IF NOT EXISTS spans_search_delete AFTER DELETE ON spans BEGIN
    DELETE FROM spans_fts WHERE rowid = old.id;
END;

CREATE VIRTUAL TABLE IF NOT EXISTS span_events_fts USING fts5(text, tokenize = 'trigram');

CREATE TRIGGER IF NOT EXISTS span_events_search_insert AFTER INSERT ON span_events BEGIN
    INSERT INTO span_events_fts(rowid, text) VALUES (new.id, coalesce(new.name, '') || ' ' || coalesce(CASE WHEN json_valid(new.attributes) THEN (SELECT group_concat(value, ' ') FROM json_each(new.attributes)) END, ''));
END;

CREATE TRIGGER IF NOT EXISTS span_events_search_delete AFTER DELETE ON span_events BEGIN
    DELETE FROM span_events_fts WHERE rowid = old.id;
END;

-- Index whatever the tables already hold; the triggers above cover new rows.
INSERT INTO logs_fts(rowid, text) SELECT id, coalesce(logs.message, '') || ' ' || coalesce(CASE WHEN json_valid(logs.attributes) THEN (SELECT group_concat(value, ' ') FROM json_each(logs.attributes)) END, '') FROM logs;
INSERT INTO spans_fts(rowid, text) SELECT id, coalesce(spans.name, '') || ' ' || coalesce(CASE WHEN json_valid(spans.attributes) THEN (SELECT group_concat(value, ' ') FROM json_each(spans.attributes)) END, '') FROM spans;
INSERT INTO span_events_fts(rowid, text) SELECT id, coalesce(span_events.name, '') || ' ' || coalesce(CASE WHEN json_valid(span_events.attributes) THEN (SELECT group_concat(value, ' ') FROM json_each(span_events.attributes)) END, '') FROM span_events;
