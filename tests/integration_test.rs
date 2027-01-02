use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::any_value::Value as OtelValue;
use opentelemetry_proto::tonic::common::v1::{AnyValue, InstrumentationScope, KeyValue};
use opentelemetry_proto::tonic::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
use opentelemetry_proto::tonic::resource::v1::Resource;
use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span};
use prost::Message;
use std::net::TcpListener;
use std::time::Duration;
use tokio::time::sleep;

/// Helper to find an available port
fn get_available_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Start the arboretum server in a background task
async fn start_test_server(port: u16) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        // Create an in-memory database for testing
        let db = arboretum::db::Database::in_memory().await.unwrap();

        // Use the shared router construction function
        let app = arboretum::server::create_router(db);

        let listener = tokio::net::TcpListener::bind(format!("127.0.0.1:{}", port))
            .await
            .unwrap();

        axum::serve(listener, app).await.unwrap();
    })
}

#[tokio::test]
async fn test_server_startup_and_health() {
    let port = get_available_port();
    let _server = start_test_server(port).await;

    // Give the server time to start
    sleep(Duration::from_millis(100)).await;

    let client = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{}/api/v1/metadata", port);

    // Try to connect to the metadata endpoint
    let response = client.get(&url).send().await.unwrap();
    assert_eq!(response.status(), 200);

    let metadata: serde_json::Value = response.json().await.unwrap();
    assert!(metadata.get("total_logs").is_some());
    assert!(metadata.get("total_spans").is_some());
    assert_eq!(metadata["version"], arboretum::VERSION);
}

#[tokio::test]
async fn test_otlp_log_ingestion_and_query() {
    let port = get_available_port();
    let _server = start_test_server(port).await;
    sleep(Duration::from_millis(100)).await;

    let client = reqwest::Client::new();

    // Create an OTLP log request
    let request = ExportLogsServiceRequest {
        resource_logs: vec![ResourceLogs {
            resource: Some(Resource {
                attributes: vec![KeyValue {
                    key: "service.name".to_string(),
                    value: Some(AnyValue {
                        value: Some(OtelValue::StringValue("integration-test".to_string())),
                    }),
                }],
                dropped_attributes_count: 0,
            }),
            scope_logs: vec![ScopeLogs {
                scope: Some(InstrumentationScope {
                    name: "test".to_string(),
                    version: "1.0".to_string(),
                    attributes: vec![],
                    dropped_attributes_count: 0,
                }),
                log_records: vec![LogRecord {
                    time_unix_nano: 1234567890,
                    severity_number: 9, // INFO
                    severity_text: "INFO".to_string(),
                    body: Some(AnyValue {
                        value: Some(OtelValue::StringValue("Integration test log".to_string())),
                    }),
                    attributes: vec![KeyValue {
                        key: "target".to_string(),
                        value: Some(AnyValue {
                            value: Some(OtelValue::StringValue("integration::test".to_string())),
                        }),
                    }],
                    dropped_attributes_count: 0,
                    flags: 0,
                    trace_id: vec![],
                    span_id: vec![],
                    observed_time_unix_nano: 0,
                }],
                schema_url: String::new(),
            }],
            schema_url: String::new(),
        }],
    };

    // Encode to protobuf
    let mut buf = Vec::new();
    request.encode(&mut buf).unwrap();

    // Send logs to the server
    let response = client
        .post(format!("http://127.0.0.1:{}/v1/logs", port))
        .header("content-type", "application/x-protobuf")
        .body(buf)
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 200);

    // Query the logs back
    sleep(Duration::from_millis(50)).await;

    let response = client
        .get(format!(
            "http://127.0.0.1:{}/api/v1/records?service_name=integration-test",
            port
        ))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 200);

    let logs: serde_json::Value = response.json().await.unwrap();
    let records = logs["records"].as_array().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["message"], "Integration test log");
    assert_eq!(records[0]["service_name"], "integration-test");
    assert_eq!(records[0]["level"], "INFO");
    assert_eq!(records[0]["target"], "integration::test");
}

#[tokio::test]
async fn test_otlp_trace_ingestion_and_query() {
    let port = get_available_port();
    let _server = start_test_server(port).await;
    sleep(Duration::from_millis(100)).await;

    let client = reqwest::Client::new();

    // Create an OTLP trace request
    let trace_id = vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
    let span_id = vec![1, 2, 3, 4, 5, 6, 7, 8];

    let request = ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans {
            resource: Some(Resource {
                attributes: vec![KeyValue {
                    key: "service.name".to_string(),
                    value: Some(AnyValue {
                        value: Some(OtelValue::StringValue("trace-test".to_string())),
                    }),
                }],
                dropped_attributes_count: 0,
            }),
            scope_spans: vec![ScopeSpans {
                scope: Some(InstrumentationScope {
                    name: "test".to_string(),
                    version: "1.0".to_string(),
                    attributes: vec![],
                    dropped_attributes_count: 0,
                }),
                spans: vec![Span {
                    trace_id: trace_id.clone(),
                    span_id: span_id.clone(),
                    parent_span_id: vec![],
                    name: "integration_test_span".to_string(),
                    kind: 1,
                    start_time_unix_nano: 1234567890,
                    end_time_unix_nano: 1234567900,
                    attributes: vec![KeyValue {
                        key: "target".to_string(),
                        value: Some(AnyValue {
                            value: Some(OtelValue::StringValue("integration::test".to_string())),
                        }),
                    }],
                    dropped_attributes_count: 0,
                    events: vec![],
                    dropped_events_count: 0,
                    links: vec![],
                    dropped_links_count: 0,
                    status: None,
                    trace_state: String::new(),
                    flags: 0,
                }],
                schema_url: String::new(),
            }],
            schema_url: String::new(),
        }],
    };

    // Encode to protobuf
    let mut buf = Vec::new();
    request.encode(&mut buf).unwrap();

    // Send traces to the server
    let response = client
        .post(format!("http://127.0.0.1:{}/v1/traces", port))
        .header("content-type", "application/x-protobuf")
        .body(buf)
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 200);

    // Query the spans back
    sleep(Duration::from_millis(50)).await;

    let response = client
        .get(format!(
            "http://127.0.0.1:{}/api/v1/records?service_name=trace-test",
            port
        ))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 200);

    let spans: serde_json::Value = response.json().await.unwrap();
    let records = spans["records"].as_array().unwrap();

    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["name"], "integration_test_span");
    assert_eq!(records[0]["service_name"], "trace-test");
    assert_eq!(records[0]["target"], "integration::test");
}

#[tokio::test]
async fn test_log_filtering() {
    let port = get_available_port();
    let _server = start_test_server(port).await;
    sleep(Duration::from_millis(100)).await;

    let client = reqwest::Client::new();

    // Insert logs with different levels
    for (level, severity) in &[("ERROR", 17), ("WARN", 13), ("INFO", 9)] {
        let request = ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                resource: Some(Resource {
                    attributes: vec![KeyValue {
                        key: "service.name".to_string(),
                        value: Some(AnyValue {
                            value: Some(OtelValue::StringValue("filter-test".to_string())),
                        }),
                    }],
                    dropped_attributes_count: 0,
                }),
                scope_logs: vec![ScopeLogs {
                    scope: Some(InstrumentationScope {
                        name: "test".to_string(),
                        version: "1.0".to_string(),
                        attributes: vec![],
                        dropped_attributes_count: 0,
                    }),
                    log_records: vec![LogRecord {
                        time_unix_nano: 1234567890,
                        severity_number: *severity,
                        severity_text: level.to_string(),
                        body: Some(AnyValue {
                            value: Some(OtelValue::StringValue(format!("{} message", level))),
                        }),
                        attributes: vec![],
                        dropped_attributes_count: 0,
                        flags: 0,
                        trace_id: vec![],
                        span_id: vec![],
                        observed_time_unix_nano: 0,
                    }],
                    schema_url: String::new(),
                }],
                schema_url: String::new(),
            }],
        };

        let mut buf = Vec::new();
        request.encode(&mut buf).unwrap();

        client
            .post(format!("http://127.0.0.1:{}/v1/logs", port))
            .header("content-type", "application/x-protobuf")
            .body(buf)
            .send()
            .await
            .unwrap();
    }

    sleep(Duration::from_millis(50)).await;

    // Query for ERROR level logs only
    let response = client
        .get(format!(
            "http://127.0.0.1:{}/api/v1/records?service_name=filter-test&level=ERROR",
            port
        ))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 200);

    let logs: serde_json::Value = response.json().await.unwrap();
    let records = logs["records"].as_array().unwrap();

    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["level"], "ERROR");
    assert_eq!(records[0]["message"], "ERROR message");
}

#[tokio::test]
async fn test_record_response_shape() {
    let port = get_available_port();
    let _server = start_test_server(port).await;
    sleep(Duration::from_millis(100)).await;

    let client = reqwest::Client::new();

    // Insert a log
    let log_request = ExportLogsServiceRequest {
        resource_logs: vec![ResourceLogs {
            resource: Some(Resource {
                attributes: vec![KeyValue {
                    key: "service.name".to_string(),
                    value: Some(AnyValue {
                        value: Some(OtelValue::StringValue("shape-test".to_string())),
                    }),
                }],
                dropped_attributes_count: 0,
            }),
            scope_logs: vec![ScopeLogs {
                scope: Some(InstrumentationScope {
                    name: "test".to_string(),
                    version: "1.0".to_string(),
                    attributes: vec![],
                    dropped_attributes_count: 0,
                }),
                log_records: vec![LogRecord {
                    time_unix_nano: 1234567890,
                    severity_number: 9,
                    severity_text: "INFO".to_string(),
                    body: Some(AnyValue {
                        value: Some(OtelValue::StringValue("Test message".to_string())),
                    }),
                    attributes: vec![],
                    dropped_attributes_count: 0,
                    flags: 0,
                    trace_id: vec![],
                    span_id: vec![],
                    observed_time_unix_nano: 0,
                }],
                schema_url: String::new(),
            }],
            schema_url: String::new(),
        }],
    };

    let mut buf = Vec::new();
    log_request.encode(&mut buf).unwrap();
    client
        .post(format!("http://127.0.0.1:{}/v1/logs", port))
        .header("content-type", "application/x-protobuf")
        .body(buf)
        .send()
        .await
        .unwrap();

    // Insert a span with an event
    let trace_id = vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
    let span_id = vec![1, 2, 3, 4, 5, 6, 7, 8];

    let trace_request = ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans {
            resource: Some(Resource {
                attributes: vec![KeyValue {
                    key: "service.name".to_string(),
                    value: Some(AnyValue {
                        value: Some(OtelValue::StringValue("shape-test".to_string())),
                    }),
                }],
                dropped_attributes_count: 0,
            }),
            scope_spans: vec![ScopeSpans {
                scope: Some(InstrumentationScope {
                    name: "test".to_string(),
                    version: "1.0".to_string(),
                    attributes: vec![],
                    dropped_attributes_count: 0,
                }),
                spans: vec![Span {
                    trace_id: trace_id.clone(),
                    span_id: span_id.clone(),
                    parent_span_id: vec![],
                    name: "test_span".to_string(),
                    kind: 1,
                    start_time_unix_nano: 1234567891,
                    end_time_unix_nano: 1234567900,
                    attributes: vec![],
                    dropped_attributes_count: 0,
                    events: vec![opentelemetry_proto::tonic::trace::v1::span::Event {
                        time_unix_nano: 1234567895,
                        name: "test_event".to_string(),
                        attributes: vec![],
                        dropped_attributes_count: 0,
                    }],
                    dropped_events_count: 0,
                    links: vec![],
                    dropped_links_count: 0,
                    status: None,
                    trace_state: String::new(),
                    flags: 0,
                }],
                schema_url: String::new(),
            }],
            schema_url: String::new(),
        }],
    };

    let mut buf = Vec::new();
    trace_request.encode(&mut buf).unwrap();
    client
        .post(format!("http://127.0.0.1:{}/v1/traces", port))
        .header("content-type", "application/x-protobuf")
        .body(buf)
        .send()
        .await
        .unwrap();

    sleep(Duration::from_millis(50)).await;

    // Query records endpoint
    let response = client
        .get(format!(
            "http://127.0.0.1:{}/api/v1/records?service_name=shape-test",
            port
        ))
        .send()
        .await
        .unwrap();

    if response.error_for_status_ref().is_err() {
        eprintln!("{}", response.text().await.unwrap());
        panic!("Error response");
    }
    assert_eq!(response.status(), 200);

    let paginated: serde_json::Value = response.json().await.unwrap();
    let records = paginated["records"].as_array().unwrap();
    assert_eq!(records.len(), 3); // 1 log + 1 span + 1 event

    // Validate log response shape
    let log = records.iter().find(|r| r["type"] == "log").unwrap();
    let log_json = serde_json::to_string_pretty(log).unwrap();

    // Check that all expected fields are present
    assert!(log_json.contains("\"type\": \"log\""));
    assert!(log_json.contains("\"timestamp\""));
    assert!(log_json.contains("\"service_name\": \"shape-test\""));
    assert!(log_json.contains("\"level\": \"INFO\""));
    assert!(log_json.contains("\"message\": \"Test message\""));

    // Validate span response shape
    let span = records.iter().find(|r| r["type"] == "span").unwrap();
    let span_json = serde_json::to_string_pretty(span).unwrap();

    assert!(span_json.contains("\"type\": \"span\""));
    assert!(span_json.contains("\"timestamp\""));
    assert!(span_json.contains("\"name\": \"test_span\""));
    assert!(span_json.contains("\"trace_id\""));
    assert!(span_json.contains("\"span_id\""));
    assert!(span_json.contains("\"start_time\""));
    assert!(span_json.contains("\"end_time\""));

    // Validate event response shape
    let event = records.iter().find(|r| r["type"] == "event").unwrap();
    let event_json = serde_json::to_string_pretty(event).unwrap();

    assert!(event_json.contains("\"type\": \"event\""));
    assert!(event_json.contains("\"timestamp\""));
    assert!(event_json.contains("\"name\": \"test_event\""));
    assert!(event_json.contains("\"span_id\""));
    assert!(event_json.contains("\"trace_id\""));
}

fn log_request(time_unix_nano: u64, body: &str) -> Vec<u8> {
    let request = ExportLogsServiceRequest {
        resource_logs: vec![ResourceLogs {
            resource: None,
            scope_logs: vec![ScopeLogs {
                scope: None,
                log_records: vec![LogRecord {
                    time_unix_nano,
                    severity_number: 9,
                    body: Some(AnyValue {
                        value: Some(OtelValue::StringValue(body.to_string())),
                    }),
                    ..Default::default()
                }],
                schema_url: String::new(),
            }],
            schema_url: String::new(),
        }],
    };
    request.encode_to_vec()
}

fn span_request(span_id: u8, start: u64) -> Vec<u8> {
    let request = ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans {
            resource: None,
            scope_spans: vec![ScopeSpans {
                scope: None,
                spans: vec![Span {
                    trace_id: vec![1; 16],
                    span_id: vec![span_id; 8],
                    name: format!("span-{span_id}"),
                    kind: 1,
                    start_time_unix_nano: start,
                    end_time_unix_nano: start + 10,
                    ..Default::default()
                }],
                schema_url: String::new(),
            }],
            schema_url: String::new(),
        }],
    };
    request.encode_to_vec()
}

async fn post(client: &reqwest::Client, port: u16, path: &str, body: Vec<u8>) {
    let response = client
        .post(format!("http://127.0.0.1:{port}{path}"))
        .header("content-type", "application/x-protobuf")
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
}

async fn records(client: &reqwest::Client, port: u16, query: &str) -> serde_json::Value {
    let response = client
        .get(format!("http://127.0.0.1:{port}/api/v1/records?{query}"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    response.json().await.unwrap()
}

fn names(page: &serde_json::Value) -> Vec<String> {
    page["records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            r["message"]
                .as_str()
                .or_else(|| r["name"].as_str())
                .unwrap()
                .to_string()
        })
        .collect()
}

/// Resuming from a cursor returns everything stored since, even records whose
/// own timestamps are older than ones already delivered or equal to each other.
#[tokio::test]
async fn test_cursor_delivers_late_and_simultaneous_records() {
    let port = get_available_port();
    let _server = start_test_server(port).await;
    sleep(Duration::from_millis(100)).await;
    let client = reqwest::Client::new();

    post(&client, port, "/v1/logs", log_request(1000, "first")).await;
    let page = records(&client, port, "").await;
    assert_eq!(names(&page), ["first"]);
    let cursor = page["cursor"].as_str().unwrap().to_string();

    // Nothing new: empty page, same cursor.
    let empty = records(&client, port, &format!("cursor={cursor}")).await;
    assert!(names(&empty).is_empty());
    assert_eq!(empty["cursor"], cursor.as_str());

    // Two logs with the same timestamp as the last one, and a span that
    // started before everything delivered so far (it was stored when it ended).
    post(&client, port, "/v1/logs", log_request(1000, "same-a")).await;
    post(&client, port, "/v1/logs", log_request(1000, "same-b")).await;
    post(&client, port, "/v1/traces", span_request(7, 500)).await;

    let page = records(&client, port, &format!("cursor={cursor}")).await;
    let mut got = names(&page);
    got.sort();
    assert_eq!(got, ["same-a", "same-b", "span-7"]);

    // Logs sharing a timestamp are told apart by id, which clients use as a key.
    let mut ids: Vec<i64> = page["records"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["type"] == "log")
        .map(|r| r["id"].as_i64().unwrap())
        .collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 2);

    // And nothing is repeated afterwards.
    let cursor = page["cursor"].as_str().unwrap();
    let empty = records(&client, port, &format!("cursor={cursor}")).await;
    assert!(names(&empty).is_empty());
}

/// An initial request over an empty window still returns a cursor that only
/// covers records stored afterwards.
#[tokio::test]
async fn test_cursor_from_empty_window_skips_old_records() {
    let port = get_available_port();
    let _server = start_test_server(port).await;
    sleep(Duration::from_millis(100)).await;
    let client = reqwest::Client::new();

    // Old by timestamp, so a lookback window excludes it.
    post(&client, port, "/v1/logs", log_request(1000, "old")).await;
    let page = records(&client, port, "lookback=10").await;
    assert!(names(&page).is_empty());
    let cursor = page["cursor"].as_str().unwrap().to_string();

    let page = records(&client, port, &format!("cursor={cursor}&lookback=10")).await;
    assert!(names(&page).is_empty());

    post(&client, port, "/v1/logs", log_request(2000, "new")).await;
    let page = records(&client, port, &format!("cursor={cursor}")).await;
    assert_eq!(names(&page), ["new"]);
}

#[tokio::test]
async fn test_invalid_cursor_is_rejected() {
    let port = get_available_port();
    let _server = start_test_server(port).await;
    sleep(Duration::from_millis(100)).await;

    let response = reqwest::get(format!(
        "http://127.0.0.1:{port}/api/v1/records?cursor=nonsense"
    ))
    .await
    .unwrap();
    assert_eq!(response.status(), 400);
}

#[tokio::test]
async fn test_q_searches_text_and_attributes() {
    let port = get_available_port();
    let _server = start_test_server(port).await;
    sleep(Duration::from_millis(100)).await;
    let client = reqwest::Client::new();

    post(
        &client,
        port,
        "/v1/logs",
        log_request(1000, "Connection reset by peer"),
    )
    .await;
    post(&client, port, "/v1/logs", log_request(2000, "all fine")).await;
    post(&client, port, "/v1/traces", span_request(7, 3000)).await;

    let page = records(&client, port, "q=reset").await;
    assert_eq!(names(&page), ["Connection reset by peer"]);

    // Several terms are ANDed, and a match in one table doesn't hide the others.
    let page = records(&client, port, "q=-reset%20-span-7").await;
    assert_eq!(names(&page), ["all fine"]);

    // Searching composes with the cursor.
    let page = records(&client, port, "q=fine").await;
    let cursor = page["cursor"].as_str().unwrap().to_string();
    post(&client, port, "/v1/logs", log_request(3000, "fine again")).await;
    let page = records(&client, port, &format!("q=fine&cursor={cursor}")).await;
    assert_eq!(names(&page), ["fine again"]);
}

#[tokio::test]
async fn test_invalid_q_is_rejected_with_position() {
    let port = get_available_port();
    let _server = start_test_server(port).await;
    sleep(Duration::from_millis(100)).await;

    let response = reqwest::get(format!(
        "http://127.0.0.1:{port}/api/v1/records?q=ok%20http.status:%3E%3Dabc"
    ))
    .await
    .unwrap();
    assert_eq!(response.status(), 400);
    let body = response.text().await.unwrap();
    assert!(body.contains("at character 3"), "{body}");
}
