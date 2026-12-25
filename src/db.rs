use crate::level::Level;
use chrono::{Duration, Utc};
use std::path::Path;
use std::sync::Arc;
use tokio_rusqlite::Connection as AsyncConnection;
use tokio_rusqlite::rusqlite::{Connection, Result as SqliteResult, params};

/// The tables that have a full-text index.
///
/// Each index holds one `text` column: the record's message (or name) followed
/// by the values of its attributes, so a search finds a record by anything a
/// person reading it would see. It uses the trigram tokenizer, which matches any
/// substring (3 characters or more) without regard to case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchSource {
    Logs,
    Spans,
    Events,
}

impl SearchSource {
    pub const ALL: [SearchSource; 3] = [Self::Logs, Self::Spans, Self::Events];

    fn table(self) -> &'static str {
        match self {
            Self::Logs => "logs",
            Self::Spans => "spans",
            Self::Events => "span_events",
        }
    }

    /// Name of the full-text index for this table.
    pub fn index(self) -> &'static str {
        match self {
            Self::Logs => "logs_fts",
            Self::Spans => "spans_fts",
            Self::Events => "span_events_fts",
        }
    }

    /// The indexed text for a row, as SQL over the row alias `row`
    /// (`new` or `old` in a trigger, the table name in a plain query).
    fn text_expr(self, row: &str) -> String {
        let title = match self {
            Self::Logs => "message",
            Self::Spans | Self::Events => "name",
        };
        format!(
            "coalesce({row}.{title}, '') || ' ' || coalesce(\
                CASE WHEN json_valid({row}.attributes) \
                THEN (SELECT group_concat(value, ' ') FROM json_each({row}.attributes)) END, '')"
        )
    }

    fn search_index_ddl(self) -> String {
        let (table, index) = (self.table(), self.index());
        let new_text = self.text_expr("new");
        format!(
            "CREATE VIRTUAL TABLE IF NOT EXISTS {index} USING fts5(text, tokenize = 'trigram');

             CREATE TRIGGER IF NOT EXISTS {table}_search_insert AFTER INSERT ON {table} BEGIN
                 INSERT INTO {index}(rowid, text) VALUES (new.id, {new_text});
             END;

             CREATE TRIGGER IF NOT EXISTS {table}_search_delete AFTER DELETE ON {table} BEGIN
                 DELETE FROM {index} WHERE rowid = old.id;
             END;"
        )
    }

    fn search_index_backfill(self) -> String {
        let (table, index) = (self.table(), self.index());
        let text = self.text_expr(table);
        format!("INSERT INTO {index}(rowid, text) SELECT id, {text} FROM {table};")
    }
}

/// A record together with the row identity the database assigned to it.
///
/// Derefs to the record, so callers that only care about the fields can ignore
/// the wrapper.
#[derive(Debug, Clone)]
pub struct Stored<T> {
    /// Autoincrement row id; strictly increases in insertion order within a table.
    pub id: i64,
    /// Wall-clock time (ns) at which this server stored the row.
    pub created_at: i64,
    pub record: T,
}

impl<T> std::ops::Deref for Stored<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.record
    }
}

/// A position in the stream of stored records: the highest row id already seen
/// in each table. Rows are only ever appended with increasing ids, so asking for
/// everything past a cursor can't skip or repeat a record, whatever its own
/// timestamps say.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RecordCursor {
    pub logs: i64,
    pub spans: i64,
    pub events: i64,
}

impl RecordCursor {
    /// The cursor that is at least as far along as both `self` and `other`.
    pub fn max(self, other: Self) -> Self {
        Self {
            logs: self.logs.max(other.logs),
            spans: self.spans.max(other.spans),
            events: self.events.max(other.events),
        }
    }
}

impl std::fmt::Display for RecordCursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.logs, self.spans, self.events)
    }
}

impl std::str::FromStr for RecordCursor {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut parts = s.split('.').map(|p| {
            p.parse::<i64>()
                .ok()
                .filter(|id| *id >= 0)
                .ok_or_else(|| format!("invalid cursor {s:?}"))
        });
        let cursor = Self {
            logs: parts.next().ok_or("empty cursor")??,
            spans: parts
                .next()
                .ok_or_else(|| format!("invalid cursor {s:?}"))??,
            events: parts
                .next()
                .ok_or_else(|| format!("invalid cursor {s:?}"))??,
        };
        if parts.next().is_some() {
            return Err(format!("invalid cursor {s:?}"));
        }
        Ok(cursor)
    }
}

#[derive(Debug, Clone)]
pub struct Database {
    conn: Arc<AsyncConnection>,
}

impl Database {
    pub async fn new<P: AsRef<Path>>(path: P) -> Result<Self, tokio_rusqlite::Error> {
        let conn = AsyncConnection::open(path).await?;

        conn.call(|conn| {
            Self::configure(conn, true)?;
            Self::create_tables(conn)?;
            Self::migrate(conn)?;
            Ok(())
        })
        .await?;

        Ok(Self {
            conn: Arc::new(conn),
        })
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub async fn in_memory() -> Result<Self, tokio_rusqlite::Error> {
        let conn = AsyncConnection::open_in_memory().await?;

        conn.call(|conn| {
            Self::configure(conn, false)?;
            Self::create_tables(conn)?;
            Self::migrate(conn)?;
            Ok(())
        })
        .await?;

        Ok(Self {
            conn: Arc::new(conn),
        })
    }

    /// Per-connection settings.
    fn configure(conn: &Connection, persistent: bool) -> SqliteResult<()> {
        if persistent {
            // Readers don't block the writer, and commits don't each wait for a
            // full fsync. A crash can lose the last few commits, which is fine
            // for a cache of recent telemetry.
            conn.pragma_update(None, "journal_mode", "WAL")?;
            conn.pragma_update(None, "synchronous", "NORMAL")?;
        }
        // `INSERT OR REPLACE` on spans deletes the old row implicitly. SQLite
        // only runs delete triggers for that when this is on, and the search
        // index relies on those triggers to forget the old row.
        conn.pragma_update(None, "recursive_triggers", true)?;
        Ok(())
    }

    /// Bring the schema up to date. `user_version` records how far a database
    /// file has got, so new objects are added to existing files exactly once.
    fn migrate(conn: &Connection) -> SqliteResult<()> {
        let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;

        if version < 1 {
            let tx = conn.unchecked_transaction()?;
            for source in SearchSource::ALL {
                tx.execute_batch(&source.search_index_ddl())?;
            }
            // Index whatever the tables already hold; new rows are covered by
            // the triggers created above.
            for source in SearchSource::ALL {
                tx.execute_batch(&source.search_index_backfill())?;
            }
            tx.pragma_update(None, "user_version", 1)?;
            tx.commit()?;
        }

        Ok(())
    }

    fn create_tables(conn: &Connection) -> SqliteResult<()> {
        conn.execute(
            "CREATE TABLE IF NOT EXISTS logs (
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
            )",
            [],
        )?;

        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_logs_timestamp ON logs(timestamp)",
            [],
        )?;

        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_logs_service_name ON logs(service_name)",
            [],
        )?;

        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_logs_level ON logs(level)",
            [],
        )?;

        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_logs_target ON logs(target)",
            [],
        )?;

        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_logs_span_id ON logs(span_id)",
            [],
        )?;

        conn.execute(
            "CREATE TABLE IF NOT EXISTS spans (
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
            )",
            [],
        )?;

        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_spans_trace_id ON spans(trace_id)",
            [],
        )?;

        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_spans_span_id ON spans(span_id)",
            [],
        )?;

        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_spans_service_name ON spans(service_name)",
            [],
        )?;

        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_spans_target ON spans(target)",
            [],
        )?;

        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_spans_level ON spans(level)",
            [],
        )?;

        conn.execute(
            "CREATE TABLE IF NOT EXISTS span_events (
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
            )",
            [],
        )?;

        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_span_events_span_id ON span_events(span_id)",
            [],
        )?;

        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_span_events_trace_id ON span_events(trace_id)",
            [],
        )?;

        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_span_events_timestamp ON span_events(timestamp)",
            [],
        )?;

        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_span_events_service_name ON span_events(service_name)",
            [],
        )?;

        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_span_events_level ON span_events(level)",
            [],
        )?;

        Ok(())
    }

    pub async fn insert_log(&self, log: LogRecord) -> Result<(), tokio_rusqlite::Error> {
        let conn = Arc::clone(&self.conn);
        conn.call(move |conn| {
            conn.execute(
                "INSERT INTO logs (timestamp, service_name, level, target, message, span_id, trace_id, attributes, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    log.timestamp,
                    log.service_name,
                    log.level.map(|l| l.to_int()),
                    log.target,
                    log.message,
                    log.span_id,
                    log.trace_id,
                    log.attributes,
                    Utc::now().timestamp_nanos_opt().unwrap_or(0),
                ],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn insert_span(&self, span: SpanRecord) -> Result<(), tokio_rusqlite::Error> {
        let conn = Arc::clone(&self.conn);
        conn.call(move |conn| {
            conn.execute(
                "INSERT OR REPLACE INTO spans (trace_id, span_id, parent_span_id, service_name, name, kind, start_time, end_time, level, target, attributes, events, status, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                params![
                    span.trace_id,
                    span.span_id,
                    span.parent_span_id,
                    span.service_name,
                    span.name,
                    span.kind,
                    span.start_time,
                    span.end_time,
                    span.level.map(|l| l.to_int()),
                    span.target,
                    span.attributes,
                    span.events,
                    span.status,
                    Utc::now().timestamp_nanos_opt().unwrap_or(0),
                ],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn insert_span_event(
        &self,
        event: SpanEventRecord,
    ) -> Result<(), tokio_rusqlite::Error> {
        let conn = Arc::clone(&self.conn);
        conn.call(move |conn| {
            conn.execute(
                "INSERT INTO span_events (span_id, trace_id, service_name, name, timestamp, level, target, attributes, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    event.span_id,
                    event.trace_id,
                    event.service_name,
                    event.name,
                    event.timestamp,
                    event.level.map(|l| l.to_int()),
                    event.target,
                    event.attributes,
                    Utc::now().timestamp_nanos_opt().unwrap_or(0),
                ],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn query_logs(
        &self,
        filter: LogFilter,
    ) -> Result<Vec<Stored<LogRecord>>, tokio_rusqlite::Error> {
        let conn = Arc::clone(&self.conn);
        conn.call(move |conn| {
            let mut query = String::from("SELECT id, timestamp, service_name, level, target, message, span_id, trace_id, attributes, created_at FROM logs WHERE 1=1");
            let mut params: Vec<Box<dyn tokio_rusqlite::rusqlite::ToSql>> = Vec::new();

            filter.cursor.filter_logs(&mut query, &mut params);
            filter.common.filter_logs(&mut query, &mut params);


            if let Some(span_id) = &filter.span_id {
                query.push_str(" AND span_id = ?");
                params.push(Box::new(span_id.clone()));
            }

            let newest_first = filter.cursor.order_and_limit(&mut query, &mut params, " ORDER BY timestamp ASC");

            let param_refs: Vec<&dyn tokio_rusqlite::rusqlite::ToSql> = params.iter().map(|p| p.as_ref()).collect();

            let mut stmt = conn.prepare(&query)?;
            let mut logs = stmt
                .query_map(param_refs.as_slice(), |row| {
                    let level_int: Option<i32> = row.get(3)?;
                    Ok(Stored {
                        id: row.get(0)?,
                        created_at: row.get(9)?,
                        record: LogRecord {
                            timestamp: row.get(1)?,
                            service_name: row.get(2)?,
                            level: level_int.and_then(Level::from_int),
                            target: row.get(4)?,
                            message: row.get(5)?,
                            span_id: row.get(6)?,
                            trace_id: row.get(7)?,
                            attributes: row.get(8)?,
                        },
                    })
                })?
                .collect::<SqliteResult<Vec<_>>>()?;

            if newest_first {
                logs.reverse();
            }

            Ok(logs)
        })
        .await
    }

    pub async fn query_spans(
        &self,
        filter: SpanFilter,
    ) -> Result<Vec<Stored<SpanRecord>>, tokio_rusqlite::Error> {
        let conn = Arc::clone(&self.conn);
        let resume = filter.cursor.after_id.is_some();
        let initial_spans = conn.call(move |conn| {
            let mut query = String::from("SELECT trace_id, span_id, parent_span_id, service_name, name, kind, start_time, end_time, level, target, attributes, events, status, id, created_at FROM spans WHERE 1=1");
            let mut params: Vec<Box<dyn tokio_rusqlite::rusqlite::ToSql>> = Vec::new();

            filter.cursor.filter_spans(&mut query, &mut params);
            filter.common.filter_spans(&mut query, &mut params);


            if let Some(span_id) = &filter.span_id {
                query.push_str(" AND span_id = ?");
                params.push(Box::new(span_id.clone()));
            }

            if let Some(trace_id) = &filter.trace_id {
                query.push_str(" AND trace_id = ?");
                params.push(Box::new(trace_id.clone()));
            }

            let newest_first = filter.cursor.order_and_limit(&mut query, &mut params, " ORDER BY start_time ASC");

            let param_refs: Vec<&dyn tokio_rusqlite::rusqlite::ToSql> = params.iter().map(|p| p.as_ref()).collect();

            let mut stmt = conn.prepare(&query)?;
            let mut spans = stmt
                .query_map(param_refs.as_slice(), |row| {
                    let level_int: Option<i32> = row.get(8)?;
                    Ok(Stored {
                        id: row.get(13)?,
                        created_at: row.get(14)?,
                        record: SpanRecord {
                            trace_id: row.get(0)?,
                            span_id: row.get(1)?,
                            parent_span_id: row.get(2)?,
                            service_name: row.get(3)?,
                            name: row.get(4)?,
                            kind: row.get(5)?,
                            start_time: row.get(6)?,
                            end_time: row.get(7)?,
                            level: level_int.and_then(Level::from_int),
                            target: row.get(9)?,
                            attributes: row.get(10)?,
                            events: row.get(11)?,
                            status: row.get(12)?,
                        },
                    })
                })?
                .collect::<SqliteResult<Vec<_>>>()?;

            if newest_first {
                spans.reverse();
            }

            Ok(spans)
        })
        .await?;

        if resume {
            // Resuming from a cursor returns exactly the rows stored since, in
            // order. Pulling in already-delivered descendants would repeat
            // records the caller has seen and that the cursor can't account for.
            return Ok(initial_spans);
        }

        self.get_spans_with_children(initial_spans).await
    }

    async fn get_spans_with_children(
        &self,
        spans: Vec<Stored<SpanRecord>>,
    ) -> Result<Vec<Stored<SpanRecord>>, tokio_rusqlite::Error> {
        let mut result = Vec::new();
        let mut to_process = spans;

        while !to_process.is_empty() {
            let current_span_ids: Vec<String> =
                to_process.iter().map(|s| s.span_id.clone()).collect();
            result.append(&mut to_process);

            if current_span_ids.is_empty() {
                break;
            }

            let conn = Arc::clone(&self.conn);
            to_process = conn.call(move |conn| {
                let placeholders = current_span_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
                let query = format!(
                    "SELECT trace_id, span_id, parent_span_id, service_name, name, kind, start_time, end_time, level, target, attributes, events, status, id, created_at FROM spans WHERE parent_span_id IN ({})",
                    placeholders
                );

                let params: Vec<&dyn tokio_rusqlite::rusqlite::ToSql> = current_span_ids.iter().map(|s| s as &dyn tokio_rusqlite::rusqlite::ToSql).collect();

                let mut stmt = conn.prepare(&query)?;
                let children = stmt
                    .query_map(params.as_slice(), |row| {
                        let level_int: Option<i32> = row.get(8)?;
                        Ok(Stored {
                            id: row.get(13)?,
                            created_at: row.get(14)?,
                            record: SpanRecord {
                                trace_id: row.get(0)?,
                                span_id: row.get(1)?,
                                parent_span_id: row.get(2)?,
                                service_name: row.get(3)?,
                                name: row.get(4)?,
                                kind: row.get(5)?,
                                start_time: row.get(6)?,
                                end_time: row.get(7)?,
                                level: level_int.and_then(Level::from_int),
                                target: row.get(9)?,
                                attributes: row.get(10)?,
                                events: row.get(11)?,
                                status: row.get(12)?,
                            },
                        })
                    })?
                    .collect::<SqliteResult<Vec<_>>>()?;

                Ok(children)
            })
            .await?;
        }

        Ok(result)
    }

    pub async fn query_span_events(
        &self,
        filter: SpanEventFilter,
    ) -> Result<Vec<Stored<SpanEventRecord>>, tokio_rusqlite::Error> {
        let conn = Arc::clone(&self.conn);
        conn.call(move |conn| {
            let mut query = String::from("SELECT span_id, trace_id, service_name, name, timestamp, level, target, attributes, id, created_at FROM span_events WHERE 1=1");
            let mut params: Vec<Box<dyn tokio_rusqlite::rusqlite::ToSql>> = Vec::new();

            filter.cursor.filter_events(&mut query, &mut params);
            filter.common.filter_events(&mut query, &mut params);
            if let Some(span_id) = &filter.span_id {
                query.push_str(" AND span_id = ?");
                params.push(Box::new(span_id.clone()));
            }

            if let Some(trace_id) = &filter.trace_id {
                query.push_str(" AND trace_id = ?");
                params.push(Box::new(trace_id.clone()));
            }

            let newest_first = filter.cursor.order_and_limit(&mut query, &mut params, " ORDER BY timestamp ASC");

            let param_refs: Vec<&dyn tokio_rusqlite::rusqlite::ToSql> = params.iter().map(|p| p.as_ref()).collect();

            let mut stmt = conn.prepare(&query)?;
            let mut events = stmt
                .query_map(param_refs.as_slice(), |row| {
                    let level_int: Option<i32> = row.get(5)?;
                    Ok(Stored {
                        id: row.get(8)?,
                        created_at: row.get(9)?,
                        record: SpanEventRecord {
                            span_id: row.get(0)?,
                            trace_id: row.get(1)?,
                            service_name: row.get(2)?,
                            name: row.get(3)?,
                            timestamp: row.get(4)?,
                            level: level_int.and_then(Level::from_int),
                            target: row.get(6)?,
                            attributes: row.get(7)?,
                        },
                    })
                })?
                .collect::<SqliteResult<Vec<_>>>()?;

            if newest_first {
                events.reverse();
            }

            Ok(events)
        })
        .await
    }

    pub async fn cleanup_old_records(
        &self,
        max_age_seconds: i64,
    ) -> Result<(), tokio_rusqlite::Error> {
        let conn = Arc::clone(&self.conn);
        conn.call(move |conn| {
            let cutoff =
                Utc::now().timestamp_nanos_opt().unwrap_or(0) - (max_age_seconds * 1_000_000_000);

            conn.execute("DELETE FROM logs WHERE created_at < ?1", params![cutoff])?;
            conn.execute("DELETE FROM spans WHERE created_at < ?1", params![cutoff])?;
            conn.execute(
                "DELETE FROM span_events WHERE created_at < ?1",
                params![cutoff],
            )?;

            Ok(())
        })
        .await
    }

    pub async fn cleanup_by_count(
        &self,
        max_logs: i64,
        max_spans: i64,
    ) -> Result<(), tokio_rusqlite::Error> {
        let conn = Arc::clone(&self.conn);
        conn.call(move |conn| {
            // Delete oldest logs beyond max_logs
            conn.execute(
                "DELETE FROM logs WHERE id IN (
                    SELECT id FROM logs ORDER BY created_at DESC LIMIT -1 OFFSET ?1
                )",
                params![max_logs],
            )?;

            // Delete oldest spans beyond max_spans
            conn.execute(
                "DELETE FROM spans WHERE id IN (
                    SELECT id FROM spans ORDER BY created_at DESC LIMIT -1 OFFSET ?1
                )",
                params![max_spans],
            )?;

            Ok(())
        })
        .await
    }

    /// The cursor positioned after every row currently stored.
    pub async fn latest_cursor(&self) -> Result<RecordCursor, tokio_rusqlite::Error> {
        let conn = Arc::clone(&self.conn);
        conn.call(move |conn| {
            let max_id = |table: &str| -> SqliteResult<i64> {
                // AUTOINCREMENT ids are never reused, so sqlite_sequence is the
                // high-water mark even after cleanup deletes the newest rows.
                let seq: Option<i64> = conn
                    .query_row(
                        "SELECT seq FROM sqlite_sequence WHERE name = ?1",
                        params![table],
                        |row| row.get(0),
                    )
                    .ok();
                Ok(seq.unwrap_or(0))
            };

            Ok(RecordCursor {
                logs: max_id("logs")?,
                spans: max_id("spans")?,
                events: max_id("span_events")?,
            })
        })
        .await
    }

    pub async fn get_stats(&self) -> Result<DatabaseStats, tokio_rusqlite::Error> {
        let conn = Arc::clone(&self.conn);
        conn.call(move |conn| {
            let total_logs: i64 =
                conn.query_row("SELECT COUNT(*) FROM logs", [], |row| row.get(0))?;
            let total_spans: i64 =
                conn.query_row("SELECT COUNT(*) FROM spans", [], |row| row.get(0))?;

            let oldest_log_timestamp: Option<i64> = conn
                .query_row("SELECT MIN(timestamp) FROM logs", [], |row| row.get(0))
                .ok();

            let newest_log_timestamp: Option<i64> = conn
                .query_row("SELECT MAX(timestamp) FROM logs", [], |row| row.get(0))
                .ok();

            let oldest_span_timestamp: Option<i64> = conn
                .query_row("SELECT MIN(start_time) FROM spans", [], |row| row.get(0))
                .ok();

            let newest_span_timestamp: Option<i64> = conn
                .query_row("SELECT MAX(start_time) FROM spans", [], |row| row.get(0))
                .ok();

            let database_size_bytes: Option<i64> = conn
                .query_row(
                    "SELECT page_count * page_size FROM pragma_page_count(), pragma_page_size()",
                    [],
                    |row| row.get(0),
                )
                .ok();

            Ok(DatabaseStats {
                total_logs,
                total_spans,
                oldest_log_timestamp,
                newest_log_timestamp,
                oldest_span_timestamp,
                newest_span_timestamp,
                database_size_bytes,
            })
        })
        .await
    }
}

#[derive(Debug, Clone)]
pub struct LogRecord {
    pub timestamp: i64,
    pub service_name: Option<String>,
    pub level: Option<Level>,
    pub target: Option<String>,
    pub message: Option<String>,
    pub span_id: Option<String>,
    pub trace_id: Option<String>,
    pub attributes: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SpanRecord {
    pub trace_id: String,
    pub span_id: String,
    pub parent_span_id: Option<String>,
    pub service_name: Option<String>,
    pub name: String,
    pub kind: Option<String>,
    pub start_time: i64,
    pub end_time: Option<i64>,
    pub level: Option<Level>,
    pub target: Option<String>,
    pub attributes: Option<String>,
    pub events: Option<String>,
    pub status: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SpanEventRecord {
    pub span_id: String,
    pub trace_id: String,
    pub service_name: Option<String>,
    pub name: String,
    pub timestamp: i64,
    pub level: Option<Level>,
    pub target: Option<String>,
    pub attributes: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct CursorFilter {
    pub lookback_seconds: Option<i64>,
    pub since: Option<i64>,
    pub until: Option<i64>,
    /// Only rows with an id greater than this (rows stored after a cursor).
    pub after_id: Option<i64>,
    /// Maximum number of rows to return. With `after_id`, these are the oldest
    /// rows past it, oldest first. Without it, they are the newest rows.
    /// Either way the result is ordered oldest first.
    pub limit: Option<i64>,
}

impl CursorFilter {
    /// Appends the ordering and limit for a query. Returns true when rows come
    /// back newest-first and the caller must reverse them.
    fn order_and_limit(
        &self,
        query: &mut String,
        params: &mut Vec<Box<dyn tokio_rusqlite::rusqlite::ToSql>>,
        default_order: &str,
    ) -> bool {
        match (self.limit, self.after_id) {
            (None, _) => {
                query.push_str(default_order);
                false
            }
            (Some(limit), after) => {
                query.push_str(if after.is_some() {
                    " ORDER BY id ASC LIMIT ?"
                } else {
                    " ORDER BY id DESC LIMIT ?"
                });
                params.push(Box::new(limit));
                after.is_none()
            }
        }
    }

    fn filter_after_id(
        &self,
        query: &mut String,
        params: &mut Vec<Box<dyn tokio_rusqlite::rusqlite::ToSql>>,
    ) {
        if let Some(after_id) = self.after_id {
            query.push_str(" AND id > ?");
            params.push(Box::new(after_id));
        }
    }

    pub fn filter_events(
        &self,
        query: &mut String,
        params: &mut Vec<Box<dyn tokio_rusqlite::rusqlite::ToSql>>,
    ) {
        self.filter_query(query, params)
    }

    pub fn filter_logs(
        &self,
        query: &mut String,
        params: &mut Vec<Box<dyn tokio_rusqlite::rusqlite::ToSql>>,
    ) {
        self.filter_query(query, params)
    }

    fn filter_query(
        &self,
        query: &mut String,
        params: &mut Vec<Box<dyn tokio_rusqlite::rusqlite::ToSql>>,
    ) {
        self.filter_after_id(query, params);

        // Timestamp-based filtering
        if let Some(lookback) = self.lookback_seconds {
            tracing::debug!(%lookback, "Applying lookback filter");
            let cutoff = Utc::now() - Duration::seconds(lookback);
            query.push_str(" AND timestamp > ?");
            params.push(Box::new(
                cutoff.timestamp_nanos_opt().expect("valid timestamp"),
            ));
        }

        if let Some(after) = self.since {
            tracing::debug!(%after, "Applying starting_at filter");
            query.push_str(" AND timestamp > ?");
            params.push(Box::new(after));
        }

        if let Some(before) = self.until {
            tracing::debug!(%before, "Applying ending_at filter");
            query.push_str(" AND timestamp < ?");
            params.push(Box::new(before));
        }
    }

    pub fn filter_spans(
        &self,
        query: &mut String,
        params: &mut Vec<Box<dyn tokio_rusqlite::rusqlite::ToSql>>,
    ) {
        self.filter_after_id(query, params);

        // Timestamp-based filtering
        if let Some(lookback) = self.lookback_seconds {
            tracing::debug!(%lookback, "Applying lookback filter");
            let cutoff = Utc::now() - Duration::seconds(lookback);
            query.push_str(" AND start_time > ?");
            params.push(Box::new(
                cutoff.timestamp_nanos_opt().expect("valid timestamp"),
            ));
        }

        if let Some(after) = self.since {
            tracing::debug!(%after, "Applying starting_at filter");
            query.push_str(" AND start_time > ?");
            params.push(Box::new(after));
        }

        if let Some(before) = self.until {
            tracing::debug!(%before, "Applying ending_at filter");
            query.push_str(" AND end_time < ?");
            params.push(Box::new(before));
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct CommonFilters {
    pub service_name: Option<String>,
    pub level: Option<Level>,
    pub target: Option<String>,
    pub message: Option<String>,
    pub span_id: Option<String>,
    pub trace_id: Option<String>,
    /// A parsed `q` search, ANDed with the filters above.
    pub query: Option<crate::query::Query>,
}

impl CommonFilters {
    fn filter_common(
        &self,
        query: &mut String,
        params: &mut Vec<Box<dyn tokio_rusqlite::rusqlite::ToSql>>,
    ) {
        if let Some(service_name) = &self.service_name {
            query.push_str(" AND service_name = ?");
            params.push(Box::new(service_name.clone()));
        }

        if let Some(level) = &self.level {
            // Filter for minimum level (e.g., if level is WARN, show WARN, ERROR, and FATAL)
            query.push_str(" AND level >= ?");
            params.push(Box::new(level.to_int()));
        }

        if let Some(target) = &self.target {
            query.push_str(" AND target = ?");
            params.push(Box::new(target.clone()));
        }

        if let Some(span_id) = &self.span_id {
            query.push_str(" AND span_id = ?");
            params.push(Box::new(span_id.clone()));
        }

        if let Some(trace_id) = &self.trace_id {
            query.push_str(" AND trace_id = ?");
            params.push(Box::new(trace_id.clone()));
        }
    }

    fn filter_query(
        &self,
        source: SearchSource,
        query: &mut String,
        params: &mut Vec<Box<dyn tokio_rusqlite::rusqlite::ToSql>>,
    ) {
        if let Some(q) = &self.query {
            q.apply(source, query, params);
        }
    }

    pub fn filter_spans(
        &self,
        query: &mut String,
        params: &mut Vec<Box<dyn tokio_rusqlite::rusqlite::ToSql>>,
    ) {
        self.filter_common(query, params);
        self.filter_query(SearchSource::Spans, query, params);
        if let Some(message) = &self.message {
            query.push_str(" AND name LIKE ?");
            params.push(Box::new(format!("%{message}%")));
        }
    }

    pub fn filter_events(
        &self,
        query: &mut String,
        params: &mut Vec<Box<dyn tokio_rusqlite::rusqlite::ToSql>>,
    ) {
        self.filter_common(query, params);
        self.filter_query(SearchSource::Events, query, params);
        if let Some(message) = &self.message {
            query.push_str(" AND name LIKE ?");
            params.push(Box::new(format!("%{message}%")));
        }
    }

    pub fn filter_logs(
        &self,
        query: &mut String,
        params: &mut Vec<Box<dyn tokio_rusqlite::rusqlite::ToSql>>,
    ) {
        self.filter_common(query, params);
        self.filter_query(SearchSource::Logs, query, params);
        if let Some(message) = &self.message {
            query.push_str(" AND message LIKE ?");
            params.push(Box::new(format!("%{message}%")));
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct LogFilter {
    pub common: CommonFilters,
    pub cursor: CursorFilter,
    pub span_id: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct SpanFilter {
    pub common: CommonFilters,
    pub cursor: CursorFilter,
    pub span_id: Option<String>,
    pub trace_id: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct SpanEventFilter {
    pub common: CommonFilters,
    pub cursor: CursorFilter,
    pub span_id: Option<String>,
    pub trace_id: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct DatabaseStats {
    pub total_logs: i64,
    pub total_spans: i64,
    pub oldest_log_timestamp: Option<i64>,
    pub newest_log_timestamp: Option<i64>,
    pub oldest_span_timestamp: Option<i64>,
    pub newest_span_timestamp: Option<i64>,
    pub database_size_bytes: Option<i64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_insert_and_query_logs() {
        let db = Database::in_memory().await.unwrap();

        let log = LogRecord {
            timestamp: Utc::now().timestamp_nanos_opt().unwrap_or(0),
            service_name: Some("test-service".to_string()),
            level: Some(Level::Info),
            target: Some("test::module".to_string()),
            message: Some("Test message".to_string()),
            span_id: Some("span123".to_string()),
            trace_id: Some("trace456".to_string()),
            attributes: Some("{}".to_string()),
        };

        db.insert_log(log.clone()).await.unwrap();

        let filter = LogFilter {
            common: CommonFilters {
                service_name: Some("test-service".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };

        let logs = db.query_logs(filter).await.unwrap();
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].message, Some("Test message".to_string()));
    }

    #[tokio::test]
    async fn test_insert_and_query_spans() {
        let db = Database::in_memory().await.unwrap();

        let span = SpanRecord {
            trace_id: "trace123".to_string(),
            span_id: "span456".to_string(),
            parent_span_id: None,
            service_name: Some("test-service".to_string()),
            name: "test_span".to_string(),
            kind: Some("internal".to_string()),
            start_time: Utc::now().timestamp_nanos_opt().unwrap_or(0),
            end_time: None,
            level: Some(Level::Info),
            target: Some("test::module".to_string()),
            attributes: Some("{}".to_string()),
            events: Some("[]".to_string()),
            status: Some("Ok".to_string()),
        };

        db.insert_span(span.clone()).await.unwrap();

        let filter = SpanFilter {
            trace_id: Some("trace123".to_string()),
            ..Default::default()
        };

        let spans = db.query_spans(filter).await.unwrap();
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].name, "test_span");
    }

    #[tokio::test]
    async fn test_log_filtering() {
        let db = Database::in_memory().await.unwrap();

        let log1 = LogRecord {
            timestamp: Utc::now().timestamp_nanos_opt().unwrap_or(0),
            service_name: Some("service1".to_string()),
            level: Some(Level::Error),
            target: Some("module1".to_string()),
            message: Some("Error occurred".to_string()),
            span_id: None,
            trace_id: None,
            attributes: None,
        };

        let log2 = LogRecord {
            timestamp: Utc::now().timestamp_nanos_opt().unwrap_or(0),
            service_name: Some("service2".to_string()),
            level: Some(Level::Info),
            target: Some("module2".to_string()),
            message: Some("Info message".to_string()),
            span_id: None,
            trace_id: None,
            attributes: None,
        };

        db.insert_log(log1).await.unwrap();
        db.insert_log(log2).await.unwrap();

        let filter = LogFilter {
            common: CommonFilters {
                level: Some(Level::Error),
                ..Default::default()
            },
            ..Default::default()
        };

        let logs = db.query_logs(filter).await.unwrap();
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].level, Some(Level::Error));
    }

    #[tokio::test]
    async fn test_recursive_child_span_retrieval() {
        let db = Database::in_memory().await.unwrap();

        let parent_span = SpanRecord {
            trace_id: "trace789".to_string(),
            span_id: "parent".to_string(),
            parent_span_id: None,
            service_name: Some("test-service".to_string()),
            name: "parent_span".to_string(),
            kind: Some("internal".to_string()),
            start_time: Utc::now().timestamp_nanos_opt().unwrap_or(0),
            end_time: None,
            level: Some(Level::Info),
            target: Some("test::module".to_string()),
            attributes: None,
            events: None,
            status: None,
        };

        let child_span1 = SpanRecord {
            trace_id: "trace789".to_string(),
            span_id: "child1".to_string(),
            parent_span_id: Some("parent".to_string()),
            service_name: Some("test-service".to_string()),
            name: "child_span_1".to_string(),
            kind: Some("internal".to_string()),
            start_time: Utc::now().timestamp_nanos_opt().unwrap_or(0),
            end_time: None,
            level: Some(Level::Info),
            target: Some("test::module".to_string()),
            attributes: None,
            events: None,
            status: None,
        };

        let child_span2 = SpanRecord {
            trace_id: "trace789".to_string(),
            span_id: "child2".to_string(),
            parent_span_id: Some("parent".to_string()),
            service_name: Some("test-service".to_string()),
            name: "child_span_2".to_string(),
            kind: Some("internal".to_string()),
            start_time: Utc::now().timestamp_nanos_opt().unwrap_or(0),
            end_time: None,
            level: Some(Level::Info),
            target: Some("test::module".to_string()),
            attributes: None,
            events: None,
            status: None,
        };

        let grandchild_span = SpanRecord {
            trace_id: "trace789".to_string(),
            span_id: "grandchild".to_string(),
            parent_span_id: Some("child1".to_string()),
            service_name: Some("test-service".to_string()),
            name: "grandchild_span".to_string(),
            kind: Some("internal".to_string()),
            start_time: Utc::now().timestamp_nanos_opt().unwrap_or(0),
            end_time: None,
            level: Some(Level::Info),
            target: Some("test::module".to_string()),
            attributes: None,
            events: None,
            status: None,
        };

        db.insert_span(parent_span).await.unwrap();
        db.insert_span(child_span1).await.unwrap();
        db.insert_span(child_span2).await.unwrap();
        db.insert_span(grandchild_span).await.unwrap();

        let filter = SpanFilter {
            span_id: Some("parent".to_string()),
            ..Default::default()
        };

        let spans = db.query_spans(filter).await.unwrap();

        assert_eq!(spans.len(), 4);

        let span_names: Vec<&str> = spans.iter().map(|s| s.name.as_str()).collect();
        assert!(span_names.contains(&"parent_span"));
        assert!(span_names.contains(&"child_span_1"));
        assert!(span_names.contains(&"child_span_2"));
        assert!(span_names.contains(&"grandchild_span"));
    }

    #[tokio::test]
    async fn test_duplicate_span_handling() {
        let db = Database::in_memory().await.unwrap();

        let span1 = SpanRecord {
            trace_id: "trace-duplicate".to_string(),
            span_id: "duplicate-span".to_string(),
            parent_span_id: None,
            service_name: Some("test-service".to_string()),
            name: "first_insert".to_string(),
            kind: Some("internal".to_string()),
            start_time: 1000,
            end_time: None,
            level: Some(Level::Info),
            target: Some("test::module".to_string()),
            attributes: Some("{}".to_string()),
            events: Some("[]".to_string()),
            status: Some("Ok".to_string()),
        };

        let span2 = SpanRecord {
            trace_id: "trace-duplicate".to_string(),
            span_id: "duplicate-span".to_string(), // Same span_id
            parent_span_id: None,
            service_name: Some("test-service".to_string()),
            name: "second_insert".to_string(), // Different name
            kind: Some("internal".to_string()),
            start_time: 2000, // Different timestamp
            end_time: None,
            level: Some(Level::Warn), // Different level
            target: Some("test::module".to_string()),
            attributes: Some("{}".to_string()),
            events: Some("[]".to_string()),
            status: Some("Ok".to_string()),
        };

        // Insert the same span_id twice
        db.insert_span(span1).await.unwrap();
        db.insert_span(span2).await.unwrap();

        let filter = SpanFilter {
            span_id: Some("duplicate-span".to_string()),
            ..Default::default()
        };

        let spans = db.query_spans(filter).await.unwrap();

        // Should only have one span (the second one replaces the first)
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].name, "second_insert");
        assert_eq!(spans[0].start_time, 2000);
        assert_eq!(spans[0].level, Some(Level::Warn));
    }
}

#[cfg(test)]
mod cursor_tests {
    use super::*;

    #[test]
    fn cursor_round_trips() {
        let cursor = RecordCursor {
            logs: 12,
            spans: 0,
            events: 345,
        };
        assert_eq!(cursor.to_string().parse::<RecordCursor>(), Ok(cursor));
    }

    #[test]
    fn cursor_rejects_malformed_input() {
        for bad in ["", "1", "1.2", "1.2.3.4", "a.b.c", "1.-2.3", "1..3"] {
            assert!(bad.parse::<RecordCursor>().is_err(), "{bad:?}");
        }
    }
}

#[cfg(test)]
mod search_tests {
    use super::*;
    use crate::query::Query;

    fn log(message: &str, attributes: Option<&str>) -> LogRecord {
        LogRecord {
            timestamp: 1,
            service_name: Some("svc".into()),
            level: Some(Level::Info),
            target: None,
            message: Some(message.into()),
            span_id: None,
            trace_id: None,
            attributes: attributes.map(String::from),
        }
    }

    async fn search(db: &Database, q: &str) -> Vec<String> {
        let filter = LogFilter {
            common: CommonFilters {
                query: Some(Query::parse(q).unwrap()),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut messages: Vec<String> = db
            .query_logs(filter)
            .await
            .unwrap()
            .into_iter()
            .map(|l| l.message.clone().unwrap())
            .collect();
        messages.sort();
        messages
    }

    async fn sample() -> Database {
        let db = Database::in_memory().await.unwrap();
        for (message, attributes) in [
            (
                "Connection reset by peer",
                Some(r#"{"http.status":502,"user.id":"u-42"}"#),
            ),
            (
                "request ok",
                Some(r#"{"http.status":200,"http.route":"/api/items"}"#),
            ),
            (
                "request failed",
                Some(r#"{"http.status":"500","http.route":"/health"}"#),
            ),
            ("plain 100% done_now", None),
        ] {
            db.insert_log(log(message, attributes)).await.unwrap();
        }
        db
    }

    #[tokio::test]
    async fn free_text_is_case_insensitive_substring() {
        let db = sample().await;
        assert_eq!(search(&db, "reset").await, ["Connection reset by peer"]);
        assert_eq!(
            search(&db, "CONNECTION").await,
            ["Connection reset by peer"]
        );
        assert_eq!(search(&db, "nnectio").await, ["Connection reset by peer"]);
        assert_eq!(
            search(&db, r#""reset by""#).await,
            ["Connection reset by peer"]
        );
        assert_eq!(
            search(&db, "reset peer").await,
            ["Connection reset by peer"]
        );
        assert!(search(&db, r#""peer reset""#).await.is_empty());
    }

    #[tokio::test]
    async fn free_text_searches_attribute_values() {
        let db = sample().await;
        assert_eq!(search(&db, "u-42").await, ["Connection reset by peer"]);
        assert_eq!(search(&db, "/api/items").await, ["request ok"]);
        // Keys are not indexed, only values.
        assert!(search(&db, "user.id").await.is_empty());
    }

    #[tokio::test]
    async fn short_terms_and_wildcards_are_literal() {
        let db = sample().await;
        assert_eq!(search(&db, "ok").await, ["request ok"]);
        assert_eq!(search(&db, "%").await, ["plain 100% done_now"]);
        assert_eq!(search(&db, "_").await, ["plain 100% done_now"]);
        assert_eq!(search(&db, "100%").await, ["plain 100% done_now"]);
        assert_eq!(search(&db, "e_n").await, ["plain 100% done_now"]);
        assert!(search(&db, "d%e").await.is_empty());
    }

    #[tokio::test]
    async fn attribute_fields() {
        let db = sample().await;
        assert_eq!(
            search(&db, "http.status:502").await,
            ["Connection reset by peer"]
        );
        assert_eq!(search(&db, "http.status:500").await, ["request failed"]);
        // Numeric comparison only looks at real numbers: the string "500" is not one.
        assert_eq!(
            search(&db, "http.status:>=200").await,
            ["Connection reset by peer", "request ok"]
        );
        assert_eq!(search(&db, "http.status:<300").await, ["request ok"]);
        assert_eq!(search(&db, "http.route:/api/*").await, ["request ok"]);
        assert_eq!(search(&db, "http.route:/API/*").await, ["request ok"]);
        assert_eq!(search(&db, "user.id:*").await, ["Connection reset by peer"]);
        assert_eq!(search(&db, "nope:*").await, Vec::<String>::new());
    }

    #[tokio::test]
    async fn negation_keeps_records_without_the_field() {
        let db = sample().await;
        assert_eq!(
            search(&db, "-http.status:200").await,
            [
                "Connection reset by peer",
                "plain 100% done_now",
                "request failed"
            ]
        );
        assert_eq!(search(&db, "request -failed").await, ["request ok"]);
        assert_eq!(search(&db, "-user.id:*").await.len(), 3);
    }

    #[tokio::test]
    async fn builtin_fields_and_combinations() {
        let db = sample().await;
        assert_eq!(search(&db, "service:svc level:info").await.len(), 4);
        assert!(search(&db, "service:other").await.is_empty());
        assert_eq!(search(&db, "level:>=warn").await.len(), 0);
        assert_eq!(
            search(&db, "level:>=info request http.status:200").await,
            ["request ok"]
        );
    }

    #[tokio::test]
    async fn hostile_input_is_data_not_syntax() {
        let db = sample().await;
        for q in [
            r#""'; DROP TABLE logs; --""#,
            r#"a:"x' OR '1'='1""#,
            r#""AND OR NOT NEAR(""#,
            r#""\"""#,
            "x*y",
            r#"f":"#,
        ] {
            if let Ok(parsed) = Query::parse(q) {
                let filter = LogFilter {
                    common: CommonFilters {
                        query: Some(parsed),
                        ..Default::default()
                    },
                    ..Default::default()
                };
                db.query_logs(filter).await.unwrap();
            }
        }
        assert_eq!(search(&db, "reset").await.len(), 1);
    }

    #[tokio::test]
    async fn index_follows_deletes_and_replaced_spans() {
        let db = Database::in_memory().await.unwrap();
        let span = |name: &str| SpanRecord {
            trace_id: "t".into(),
            span_id: "s1".into(),
            parent_span_id: None,
            service_name: None,
            name: name.into(),
            kind: None,
            start_time: 1,
            end_time: Some(2),
            level: None,
            target: None,
            attributes: Some(r#"{"k":"alpha"}"#.into()),
            events: None,
            status: None,
        };
        let count = |db: &Database, q: &str| {
            let filter = SpanFilter {
                common: CommonFilters {
                    query: Some(Query::parse(q).unwrap()),
                    ..Default::default()
                },
                ..Default::default()
            };
            let db = db.clone();
            async move { db.query_spans(filter).await.unwrap().len() }
        };

        db.insert_span(span("first version")).await.unwrap();
        assert_eq!(count(&db, "first").await, 1);

        // Replacing the row must drop its old index entry.
        db.insert_span(span("second version")).await.unwrap();
        assert_eq!(count(&db, "first").await, 0);
        assert_eq!(count(&db, "second").await, 1);

        db.cleanup_old_records(-10).await.unwrap();
        assert_eq!(count(&db, "second").await, 0);
        let leftover: i64 = db
            .conn
            .call(|c| c.query_row("SELECT count(*) FROM spans_fts", [], |r| r.get(0)))
            .await
            .unwrap();
        assert_eq!(leftover, 0);
    }

    #[tokio::test]
    async fn existing_database_is_indexed_on_upgrade() {
        let dir = std::env::temp_dir().join(format!("arboretum-migrate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("old.db");
        let _ = std::fs::remove_file(&path);

        // A database from before search existed: tables and rows, user_version 0.
        {
            let conn = Connection::open(&path).unwrap();
            Database::create_tables(&conn).unwrap();
            conn.execute(
                "INSERT INTO logs (timestamp, message, attributes, created_at)
                 VALUES (1, 'legacy entry', '{\"k\":\"needle\"}', 1)",
                [],
            )
            .unwrap();
        }

        let db = Database::new(&path).await.unwrap();
        assert_eq!(search(&db, "needle").await, ["legacy entry"]);

        // Opening it again must not index everything a second time.
        drop(db);
        let db = Database::new(&path).await.unwrap();
        assert_eq!(search(&db, "legacy").await.len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
