use crate::db::{
    CommonFilters, CursorFilter, Database, LogFilter, LogRecord, RecordCursor, SpanEventFilter,
    SpanEventRecord, SpanFilter, SpanRecord, Stored,
};
use crate::level::Level;
use crate::otlp::{convert_otlp_logs, convert_otlp_traces};
use crate::query::Query as SearchQuery;
use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tracing::{debug, error};

/// Paginated response wrapper
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaginatedResponse {
    /// Records in this page
    pub records: Vec<RecordResponse>,
    /// Opaque cursor. Pass it back as `cursor` to get the records stored after
    /// this page.
    pub cursor: String,
}

impl PaginatedResponse {
    fn new(records: Vec<RecordResponse>, cursor: RecordCursor) -> Self {
        if !records.is_empty() {
            debug!(%cursor, "fetched {} records", records.len());
        }

        Self {
            records,
            cursor: cursor.to_string(),
        }
    }
}

#[derive(Clone)]
pub struct AppState {
    pub db: Database,
    pub max_records_returned: usize,
}

impl AppState {
    pub fn new(db: Database) -> Self {
        Self {
            db,
            max_records_returned: 1000,
        }
    }
}

pub async fn export_logs(
    State(state): State<Arc<AppState>>,
    body: axum::body::Bytes,
) -> Result<StatusCode, AppError> {
    let request: ExportLogsServiceRequest = prost::Message::decode(body)
        .map_err(|e| AppError::BadRequest(format!("Failed to decode protobuf: {}", e)))?;

    let logs = convert_otlp_logs(request);

    for log in logs {
        state
            .db
            .insert_log(log)
            .await
            .map_err(|e| AppError::Internal(format!("Database error: {}", e)))?;
    }

    Ok(StatusCode::OK)
}

pub async fn export_traces(
    State(state): State<Arc<AppState>>,
    body: axum::body::Bytes,
) -> Result<StatusCode, AppError> {
    let request: ExportTraceServiceRequest = prost::Message::decode(body).map_err(|e| {
        debug!("Failed to decode protobuf: {}", e);
        AppError::BadRequest(format!("Failed to decode protobuf: {}", e))
    })?;

    let (spans, events) = convert_otlp_traces(request);

    debug!("recording {} spans {} events", spans.len(), events.len());

    for span in spans {
        state
            .db
            .insert_span(span)
            .await
            .map_err(|e| AppError::Internal(format!("Database error: {}", e)))?;
    }

    for event in events {
        state
            .db
            .insert_span_event(event)
            .await
            .map_err(|e| AppError::Internal(format!("Database error: {}", e)))?;
    }

    Ok(StatusCode::OK)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogResponse {
    /// Row id, unique among logs. Identifies a log even when others share its timestamp.
    pub id: i64,
    pub timestamp: i64,
    pub service_name: Option<String>,
    pub level: Option<Level>,
    pub target: Option<String>,
    pub message: Option<String>,
    pub span_id: Option<String>,
    pub trace_id: Option<String>,
    pub attributes: Option<serde_json::Value>,
}

impl From<Stored<LogRecord>> for LogResponse {
    fn from(stored: Stored<LogRecord>) -> Self {
        let id = stored.id;
        let log = stored.record;
        Self {
            id,
            timestamp: log.timestamp,
            service_name: log.service_name,
            level: log.level,
            target: log.target,
            message: log.message,
            span_id: log.span_id,
            trace_id: log.trace_id,
            attributes: log.attributes.and_then(|a| serde_json::from_str(&a).ok()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpanResponse {
    pub timestamp: i64,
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
    pub attributes: Option<serde_json::Value>,
    pub events: Option<serde_json::Value>,
    pub status: Option<String>,
}

impl From<SpanRecord> for SpanResponse {
    fn from(span: SpanRecord) -> Self {
        Self {
            timestamp: span.start_time,
            trace_id: span.trace_id,
            span_id: span.span_id,
            parent_span_id: span.parent_span_id,
            service_name: span.service_name,
            name: span.name,
            kind: span.kind,
            start_time: span.start_time,
            end_time: span.end_time,
            level: span.level,
            target: span.target,
            attributes: span.attributes.and_then(|a| serde_json::from_str(&a).ok()),
            events: span.events.and_then(|e| serde_json::from_str(&e).ok()),
            status: span.status,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpanEventResponse {
    /// Row id, unique among span events.
    pub id: i64,
    pub timestamp: i64,
    pub span_id: String,
    pub trace_id: String,
    pub service_name: Option<String>,
    pub name: String,
    pub level: Option<Level>,
    pub target: Option<String>,
    pub attributes: Option<serde_json::Value>,
}

impl From<Stored<SpanEventRecord>> for SpanEventResponse {
    fn from(stored: Stored<SpanEventRecord>) -> Self {
        let id = stored.id;
        let event = stored.record;
        Self {
            id,
            timestamp: event.timestamp,
            span_id: event.span_id,
            trace_id: event.trace_id,
            service_name: event.service_name,
            name: event.name,
            level: event.level,
            target: event.target,
            attributes: event.attributes.and_then(|a| serde_json::from_str(&a).ok()),
        }
    }
}

/// What the web UI shows in its footer.
#[derive(Debug, Serialize)]
pub struct Metadata {
    /// The version of arboretum which is running.
    version: &'static str,
    #[serde(flatten)]
    stats: crate::db::DatabaseStats,
}

pub async fn get_metadata(State(state): State<Arc<AppState>>) -> Result<Json<Metadata>, AppError> {
    let stats = state
        .db
        .get_stats()
        .await
        .map_err(|e| AppError::Internal(format!("Database error: {}", e)))?;

    Ok(Json(Metadata {
        version: crate::VERSION,
        stats,
    }))
}

#[derive(Debug, Default, Deserialize)]
pub struct RecordQueryParams {
    pub service_name: Option<String>,
    pub level: Option<String>,
    pub target: Option<String>,
    pub message: Option<String>,
    pub span_id: Option<String>,
    pub trace_id: Option<String>,
    pub lookback: Option<i64>,
    pub since: Option<i64>,
    pub until: Option<i64>,
    /// Return only records stored after this cursor, from a previous response.
    pub cursor: Option<String>,
    /// A search expression; see [`crate::query`] for the syntax.
    pub q: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum RecordResponse {
    Log(LogResponse),
    Span(SpanResponse),
    Event(SpanEventResponse),
}

impl From<LogResponse> for RecordResponse {
    fn from(log: LogResponse) -> Self {
        RecordResponse::Log(log)
    }
}

impl From<SpanResponse> for RecordResponse {
    fn from(span: SpanResponse) -> Self {
        RecordResponse::Span(span)
    }
}

impl From<SpanEventResponse> for RecordResponse {
    fn from(event: SpanEventResponse) -> Self {
        RecordResponse::Event(event)
    }
}

/// A key for uniquely identifying and ordering records without allocations
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum RecordKey<'a> {
    Log { id: i64 },
    Span { span_id: &'a str },
    Event { id: i64 },
}

impl RecordResponse {
    pub fn timestamp(&self) -> i64 {
        match self {
            RecordResponse::Log(log) => log.timestamp,
            RecordResponse::Span(span) => span.timestamp,
            RecordResponse::Event(event) => event.timestamp,
        }
    }

    /// Get a unique key for this record for deduplication and comparison
    fn record_key(&self) -> RecordKey<'_> {
        match self {
            RecordResponse::Log(log) => RecordKey::Log { id: log.id },
            RecordResponse::Span(span) => RecordKey::Span {
                span_id: &span.span_id,
            },
            RecordResponse::Event(event) => RecordKey::Event { id: event.id },
        }
    }

    /// Compare two records for sorting (timestamp, then type, then unique key)
    pub fn chronological(&self, other: &Self) -> std::cmp::Ordering {
        (self.timestamp(), self.record_key()).cmp(&(other.timestamp(), other.record_key()))
    }
}

pub async fn query_records(
    State(state): State<Arc<AppState>>,
    Query(params): Query<RecordQueryParams>,
) -> Result<Json<PaginatedResponse>, AppError> {
    let common = CommonFilters {
        service_name: params.service_name,
        level: params
            .level
            .map(|l| l.parse())
            .transpose()
            .map_err(|msg| AppError::BadRequest(format!("Invalid level: {msg}")))?,
        target: params.target,
        message: params.message,
        span_id: params.span_id,
        trace_id: params.trace_id,
        query: params
            .q
            .as_deref()
            .map(SearchQuery::parse)
            .transpose()
            .map_err(|e| AppError::BadRequest(format!("Invalid query: {e}")))?
            .filter(|q| !q.is_empty()),
    };
    let after = params
        .cursor
        .as_deref()
        .map(str::parse::<RecordCursor>)
        .transpose()
        .map_err(|msg| AppError::BadRequest(format!("Invalid cursor: {msg}")))?;

    // Read the high-water mark before querying. A row stored after this point
    // is either picked up by the queries below or has an id past the cursor we
    // return, so it is delivered by the next request either way. Without a
    // cursor it also keeps an empty table from resetting to the start.
    let start = match after {
        Some(after) => after,
        None => state
            .db
            .latest_cursor()
            .await
            .map_err(|e| AppError::Internal(format!("Database error: {}", e)))?,
    };

    let limit = state.max_records_returned;
    let cursor_for = |after_id: Option<i64>| CursorFilter {
        lookback_seconds: params.lookback,
        since: params.since,
        until: params.until,
        after_id,
        limit: Some(limit as i64),
    };

    let db_err = |e: tokio_rusqlite::Error| AppError::Internal(format!("Database error: {}", e));

    let logs = state
        .db
        .query_logs(LogFilter {
            common: common.clone(),
            cursor: cursor_for(after.map(|c| c.logs)),
            span_id: None,
        })
        .await
        .map_err(db_err)?;

    let spans = state
        .db
        .query_spans(SpanFilter {
            common: common.clone(),
            cursor: cursor_for(after.map(|c| c.spans)),
            span_id: None,
            trace_id: None,
        })
        .await
        .map_err(db_err)?;

    let events = state
        .db
        .query_span_events(SpanEventFilter {
            common: common.clone(),
            cursor: cursor_for(after.map(|c| c.events)),
            span_id: None,
            trace_id: None,
        })
        .await
        .map_err(db_err)?;

    let (page, next) = select_page(logs, spans, events, limit, after.is_some());

    let mut records: Vec<RecordResponse> = page;

    // Sort by timestamp, then type, then unique key for stable ordering
    records.sort_by(|a, b| a.chronological(b));

    Ok(Json(PaginatedResponse::new(records, start.max(next))))
}

/// Choose which stored rows make up one page, and how far that page advances
/// the cursor.
///
/// Rows are merged across the three tables in the order they were stored. When
/// resuming from a cursor the page is the oldest `limit` rows, so what is left
/// over is still ahead of the returned cursor and arrives next time; because
/// each table's rows are taken in id order, the returned cursor never steps
/// past a row that was left out. For a first request the page is instead the
/// newest `limit` rows, and anything older is skipped on purpose.
fn select_page(
    logs: Vec<Stored<LogRecord>>,
    mut spans: Vec<Stored<SpanRecord>>,
    events: Vec<Stored<SpanEventRecord>>,
    limit: usize,
    resuming: bool,
) -> (Vec<RecordResponse>, RecordCursor) {
    // Descendants pulled in by a first request arrive after the rows that
    // matched (and may repeat a row that matched itself), so restore id order
    // and drop repeats before merging.
    spans.sort_by_key(|s| s.id);
    spans.dedup_by_key(|s| s.id);

    enum Row {
        Log(Stored<LogRecord>),
        Span(Stored<SpanRecord>),
        Event(Stored<SpanEventRecord>),
    }

    let mut logs = logs.into_iter().peekable();
    let mut spans = spans.into_iter().peekable();
    let mut events = events.into_iter().peekable();

    let mut merged: Vec<Row> = Vec::new();
    loop {
        let heads = [
            logs.peek().map(|r| r.created_at),
            spans.peek().map(|r| r.created_at),
            events.peek().map(|r| r.created_at),
        ];
        let Some((which, _)) = heads
            .iter()
            .enumerate()
            .filter_map(|(i, t)| t.map(|t| (i, t)))
            .min_by_key(|(_, t)| *t)
        else {
            break;
        };
        merged.push(match which {
            0 => Row::Log(logs.next().unwrap()),
            1 => Row::Span(spans.next().unwrap()),
            _ => Row::Event(events.next().unwrap()),
        });
    }

    if merged.len() > limit {
        if resuming {
            merged.truncate(limit);
        } else {
            merged.drain(..merged.len() - limit);
        }
    }

    let mut next = RecordCursor::default();
    let mut records = Vec::with_capacity(merged.len());
    for row in merged {
        match row {
            Row::Log(r) => {
                next.logs = next.logs.max(r.id);
                records.push(LogResponse::from(r).into());
            }
            Row::Span(r) => {
                next.spans = next.spans.max(r.id);
                records.push(SpanResponse::from(r.record).into());
            }
            Row::Event(r) => {
                next.events = next.events.max(r.id);
                records.push(SpanEventResponse::from(r).into());
            }
        }
    }

    (records, next)
}

#[derive(Debug)]
pub enum AppError {
    BadRequest(String),
    Internal(String),
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            AppError::BadRequest(msg) => (StatusCode::BAD_REQUEST, msg),
            AppError::Internal(msg) => {
                error!("Internal server error: {msg}");
                (StatusCode::INTERNAL_SERVER_ERROR, msg)
            }
        };

        (status, message).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_query() {
        let Query(params) = Query::<RecordQueryParams>::try_from_uri(
            &("http://localhost:1234/api/v1/records?level=foo&since=5"
                .parse()
                .unwrap()),
        )
        .unwrap();

        assert_eq!(dbg!(params).since, Some(5));
    }

    #[test]
    fn test_record_sorting_with_same_timestamp() {
        use crate::level::Level;

        // Create records with the same timestamp but different types
        let log = LogResponse {
            id: 1,
            timestamp: 100,
            service_name: Some("test".to_string()),
            level: Some(Level::Info),
            target: None,
            message: Some("log".to_string()),
            span_id: None,
            trace_id: None,
            attributes: None,
        };

        let span = SpanResponse {
            timestamp: 100,
            trace_id: "trace1".to_string(),
            span_id: "span1".to_string(),
            parent_span_id: None,
            service_name: Some("test".to_string()),
            name: "span".to_string(),
            kind: None,
            start_time: 100,
            end_time: Some(200),
            level: Some(Level::Info),
            target: None,
            attributes: None,
            events: None,
            status: None,
        };

        let event = SpanEventResponse {
            id: 2,
            timestamp: 100,
            span_id: "span1".to_string(),
            trace_id: "trace1".to_string(),
            service_name: Some("test".to_string()),
            name: "event".to_string(),
            level: Some(Level::Info),
            target: None,
            attributes: None,
        };

        let mut records = [
            RecordResponse::Event(event),
            RecordResponse::Span(span),
            RecordResponse::Log(log),
        ];

        // Sort by cmp which includes timestamp, type discriminator, and unique key
        records.sort_by(|a, b| a.chronological(b));

        // Verify order: Log (0) < Span (1) < Event (2)
        assert!(matches!(records[0], RecordResponse::Log(_)));
        assert!(matches!(records[1], RecordResponse::Span(_)));
        assert!(matches!(records[2], RecordResponse::Event(_)));
    }
}
