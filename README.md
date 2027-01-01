# Arboretum

Arboretum is a small server that collects OpenTelemetry logs and traces from
your applications and keeps them for a short time, so you can look at what just
happened. It is meant for low-traffic personal projects: one process, one SQLite
file, no other services to run.

It gives you three things:

- an OTLP/HTTP endpoint that applications send logs and traces to,
- a web UI (served by the same process) for browsing and searching them, and
- a JSON API, plus an optional terminal UI, over the same data.

Records are kept for two hours by default and then deleted. Arboretum is a
place to look at recent activity, not long-term storage.

## Install

You need a recent stable Rust toolchain (the crate uses the 2024 edition) and
Node.js with `npm`. The build runs `npm install` and `npm run build` for the web
UI and embeds the result in the binary.

```sh
cargo build --release
```

The binary is `target/release/arboretum`. SQLite is compiled in, so you don't
need it installed.

To also build the terminal UI, add the `tui` feature:

```sh
cargo build --release --features tui
```

The build script looks for `npm` in `/bin`, `/usr/bin`, `/usr/local/bin`,
`/opt/homebrew/bin` and `~/.local/share/fnm/aliases/default/bin`. If yours is
somewhere else, the build fails with `npm: command not found`.

## Run

```sh
./target/release/arboretum
```

By default it listens on `0.0.0.0:3333` and writes `arboretum.db` in the current
directory. Open <http://localhost:3333> for the web UI.

**There is no authentication.** Anyone who can reach the port can read and write
your data. Bind to loopback unless you have put something in front of it:

```sh
ARBORETUM_LISTEN_ADDR=127.0.0.1:3333 ./target/release/arboretum
```

Set `RUST_LOG` to change the server's own log output. The default is
`arboretum=debug,info`.

## Send it data

Point your application's OpenTelemetry exporter at Arboretum over HTTP with
protobuf encoding. With the standard environment variables:

```sh
export OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:3333
export OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf
export OTEL_SERVICE_NAME=my-app
export OTEL_METRICS_EXPORTER=none
```

What Arboretum accepts:

| Endpoint | Content |
| --- | --- |
| `POST /v1/logs` | OTLP logs, protobuf. |
| `POST /v1/traces` | OTLP traces, protobuf. |

Request bodies can be gzip-compressed. It does **not** accept OTLP/JSON or
gRPC, and it has no `/v1/metrics` endpoint, so turn the metrics exporter off as
shown above or your SDK will log errors.

How fields are read:

- **Service:** the `service.name` resource attribute.
- **Level:** for logs, from the severity number. For spans and events, from a
  `level`, `otel.level`, `log.level` or `severity` attribute. If a span has none,
  the end of the instrumentation scope name is tried (`my_module::info`).
- **Target:** from the `target` attribute, or `code.target` on logs and
  `code.namespace` on spans. The `tracing-opentelemetry` crate sets these.
- **Attributes:** kept as JSON and shown in the UI. Other resource attributes
  are not stored.

To try it without writing any code, run the generator in `arbor-gen`, which
sends fake traces and logs:

```sh
cd arbor-gen
cargo run -- --endpoint http://localhost:3333
```

See [arbor-gen/README.md](arbor-gen/README.md) for its options.

## Configuration

Arboretum reads settings from environment variables, or from a TOML file given
with `--config`. When you use a file, environment variables still override it.

| Setting | Environment variable | Default |
| --- | --- | --- |
| `listen_addr` | `ARBORETUM_LISTEN_ADDR` | `0.0.0.0:3333` |
| `db_path` | `ARBORETUM_DB_PATH` | `arboretum.db` |
| `max_retention_seconds` | `ARBORETUM_MAX_RETENTION_SECONDS` | `7200` (2 hours) |
| `cleanup_interval_seconds` | `ARBORETUM_CLEANUP_INTERVAL_SECONDS` | `300` (5 minutes) |
| `max_logs` | `ARBORETUM_MAX_LOGS` | unset |
| `max_spans` | `ARBORETUM_MAX_SPANS` | unset |

```sh
cp config.example.toml config.toml
arboretum --config config.toml
```

An unknown setting in the file is ignored with a warning. To look for them without starting
Arboretum, run `arboretum config check config.toml`. With `--strict` it fails if there are any.

A few details about cleanup:

- Records older than `max_retention_seconds` are deleted every
  `cleanup_interval_seconds`. Age is counted from when Arboretum received the
  record, not from the record's own timestamp.
- `max_logs` and `max_spans` cap the number of rows, deleting the oldest first.
  They only take effect when **both** are set.
- Invalid numbers in environment variables are silently ignored, and the
  default is used.

The database uses WAL mode, so you will see `arboretum.db-wal` and
`arboretum.db-shm` next to it while it runs.

### Running under systemd

Arboretum can take its listening socket from systemd. Run it with
`serve --systemd`, and name the socket `arboretum`. These are example units;
adjust paths and the user to suit.

```ini
# /etc/systemd/system/arboretum.socket
[Socket]
ListenStream=127.0.0.1:3333
FileDescriptorName=arboretum

[Install]
WantedBy=sockets.target
```

```ini
# /etc/systemd/system/arboretum.service
[Service]
ExecStart=/usr/local/bin/arboretum serve --systemd
Environment=ARBORETUM_DB_PATH=/var/lib/arboretum/arboretum.db
StateDirectory=arboretum
DynamicUser=yes
```

## Using the web UI

The page shows a live-updating list of logs, spans and span events from all
your services, newest at the bottom. Spans are shown as a tree with their
events. Use the buttons above the list to show or hide spans, root spans only,
events and logs.

The boxes in the top bar filter what is loaded:

- **Service name** and **Target** match exactly.
- **Message** matches text inside a log's message (or a span or event's name).
- **Level** shows that level and everything more severe.
- **Search** takes the query language below.

Press Enter in any box, or the Search button, to apply them.

### Search syntax

The search box accepts several terms, and a record has to match all of them.

| You type | It matches |
| --- | --- |
| `timeout` | Records containing "timeout" anywhere in the message or in an attribute value. Case doesn't matter, and it matches inside words. |
| `"connection reset"` | The exact phrase. |
| `-healthcheck` | Records that do **not** contain it. A leading `-` works on any term. |
| `service:api` | The field equals the value. Case matters. |
| `http.status:>=500` | Numeric comparison: `>`, `>=`, `<`, `<=`. |
| `http.route:/api/*` | The field starts with the text. Case doesn't matter. |
| `user.id:*` | The field exists. |
| `level:warn` | Exactly that level. `level:>=warn` means warn and above. |

Put these together freely, for example
`timeout http.status:>=500 -service:cron`.

Field names:

- `service`, `level`, `target`, `trace` and `span` are built in.
  (`service_name`, `trace_id` and `span_id` also work.)
- Anything else is read from the record's attributes. Dotted names such as
  `http.status` are fine.
- A record that doesn't have the field never matches a positive term, and does
  match the negated one (`-user.id:5` keeps records with no `user.id`).

Details worth knowing:

- Numeric comparisons only look at attribute values stored as numbers. A
  string that looks like a number (`"500"`) matches `field:500` but not
  `field:>=200`.
- Words need to be at least three characters to use the search index. Shorter
  words still work, but scan more slowly.
- Text containing a colon needs quotes, or it is read as a field:
  `"12:30"`, `"http://host"`.
- `*`, `>` and `<` are plain characters inside quotes.
- A query that can't be parsed returns an error naming the position of the
  problem.

## Terminal UI

Build with `--features tui`, then, with a server running:

```sh
arboretum tui --url http://localhost:3333
```

The terminal UI follows new records as they arrive. Keys: `q` quits, `s`, `e`
and `l` toggle spans, events and logs, and `f` edits the filter. The filter
uses the familiar `RUST_LOG` style: a level, optionally with per-target
overrides, such as `warn,my_module=debug`. Press Enter to apply it or Esc to
leave the box. It filters what is already loaded and does not use the search
syntax above.

## HTTP API

The web UI and terminal UI use this API, and you can use it from scripts.

### `GET /api/v1/records`

Returns logs, spans and span events, merged and sorted by time.

| Parameter | Meaning |
| --- | --- |
| `service_name`, `target`, `trace_id`, `span_id` | Exact match. |
| `level` | Minimum level: `trace`, `debug`, `info`, `warn`, `error` or `fatal`. |
| `message` | Substring of the message (log) or name (span, event). |
| `q` | A search expression; see [Search syntax](#search-syntax). |
| `lookback` | Only records from the last N seconds. |
| `since`, `until` | Only records with a timestamp after or before this, in Unix nanoseconds. |
| `cursor` | Only records stored after this cursor. See below. |

Each record has a `type` of `log`, `span` or `event`. Timestamps are Unix
nanoseconds. The response looks like this:

```json
{
  "records": [
    {
      "type": "log",
      "id": 41,
      "timestamp": 1767225600000000000,
      "service_name": "my-app",
      "level": "WARN",
      "target": "my_app::db",
      "message": "slow query",
      "trace_id": "5b8efff798038103d269b633813fc60c",
      "span_id": "eee19b7ec3c1b174",
      "attributes": { "db.rows": 12000 }
    }
  ],
  "cursor": "41.7.0"
}
```

At most 1000 records come back per request.

### Following new records

To follow the stream without missing or repeating anything, use the cursor:

1. Make a first request with a `lookback` (for example `lookback=60`). You get
   the newest records in that window.
2. Make the next request with `cursor=` set to the cursor from the last
   response, and repeat. Each response has only records stored since.

The cursor is opaque: don't build or compare them yourself. It follows the
order records were *stored*, not their timestamps, so a span that arrives late
(spans are sent when they end) still shows up. If a request returns the full
1000 records, there is more waiting, so ask again straight away. Filters stay
in effect across requests, but if you change one, start again from step 1.

```sh
curl -s 'http://localhost:3333/api/v1/records?lookback=300&level=warn&q=timeout' | jq .
```

### `GET /api/v1/metadata`

Returns counts and the oldest and newest timestamps of the stored logs and
spans, and the database size in bytes.

## Development

The [Justfile](Justfile) has the common tasks (`just --list` shows them):

```sh
just dev            # server, web dev server and generator together
just dev-backend    # server with all features
just dev-frontend   # Vite dev server for the web UI
just dev-gen        # trace generator
just dev-tui        # terminal UI
just lint           # rustfmt and clippy
just test           # Rust tests
just check-web      # type check the web UI
just test-web       # web UI tests
```

The web UI is a SvelteKit app in `web/`. Rust integration tests are in
`tests/`, and they start a real server on a free port.

## Limits

Arboretum is deliberately small. Things it doesn't do:

- No authentication or TLS. Put a reverse proxy in front of it, or bind to
  loopback.
- No metrics, and no OTLP/gRPC or OTLP/JSON.
- No long-term storage. Data older than the retention window is deleted.
- One SQLite connection, so it suits a modest rate of records, not a busy fleet.

## License

MIT. See [LICENSE](LICENSE).
