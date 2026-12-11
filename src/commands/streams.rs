//! `hotdata streams` — tables you post rows to without declaring their columns.
//!
//! A stream's first request sets its columns from its rows. The verbs map one
//! to one onto the streams API: create under `/v1/databases/{id}/streams`, and
//! show, append and remove under `/v1/streams/{stream_id}`. There is no list
//! endpoint, so `create` prints the stream id for the user to keep.
//!
//! Requests go through the seam's raw helpers rather than the SDK's generated
//! stream models, for three reasons. `-o json|yaml` prints the stream as the
//! server sent it, including fields the generated model lacks
//! (`id_index_up_to_date`). A column hint's `indexed` flag is not in the
//! generated hint model, so it could not be sent. And `append` sends each row
//! as the JSON text it was read as: the generated request carries rows as
//! `HashMap`s, which would shuffle the key order the first request turns into
//! the table's column order.

use crate::client::sdk::{Api, ApiError};
use crate::commands::{databases, json_rows};
use reqwest::{Method, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::{BufReader, Read, Write};
use std::sync::mpsc;
use std::time::Duration;

/// Subcommands for `hotdata streams`.
#[derive(clap::Subcommand)]
pub enum StreamsCommands {
    /// Create a stream: a new table whose columns its first rows set
    ///
    /// Prints the stream id. Keep it: there is no command that lists streams,
    /// and `append`, `show` and `remove` take the id.
    ///
    /// Without --time-column, Hotdata adds an `_ingested_at` column set to the
    /// time each request arrives. The table is partitioned by day of its time
    /// column.
    Create {
        /// Table the stream writes to. It must not exist yet
        #[arg(long)]
        table: String,

        /// Schema of the table (defaults to the database's default schema)
        #[arg(long)]
        schema: Option<String>,

        /// Database to create the stream in (id, catalog, or name; defaults to
        /// the current database)
        #[arg(long, short = 'd')]
        database: Option<String>,

        /// Row field that holds each row's time; every row must have it
        #[arg(long = "time-column", requires = "time_unit")]
        time_column: Option<String>,

        /// Format of --time-column: `ns`, `us`, `ms` or `s` for an integer
        /// since the Unix epoch, or `rfc3339` for text
        #[arg(long = "time-unit", requires = "time_column", value_parser = TIME_UNITS)]
        time_unit: Option<String>,

        /// Define a column up front, as `name:type[:role][:indexed]`; repeat
        /// for more. Types: string, int64, float64, boolean, timestamp(ns|us|ms|s),
        /// list<T>, map<T>. Roles: large_text (stored apart, read only by
        /// queries that use it) or normal. `indexed` adds a text index for
        /// faster `has_tokens` searches (string columns only). The type may be
        /// left out (`body:large_text`). Other columns come from the first rows
        #[arg(long = "column", value_name = "NAME:TYPE[:ROLE][:indexed]", value_parser = parse_column)]
        columns: Vec<ColumnHint>,

        /// Days of rows to keep (stored, not yet enforced)
        #[arg(long = "retention-days", value_parser = clap::value_parser!(i32).range(1..))]
        retention_days: Option<i32>,

        /// Output format
        #[arg(long = "output", short = 'o', default_value = "table", value_parser = ["table", "json", "yaml"])]
        output: String,
    },

    /// Show a stream: its table, status, row count and columns
    Show {
        /// Stream id (`strm…`, printed by `hotdata streams create`)
        id: String,

        /// Output format
        #[arg(long = "output", short = 'o', default_value = "table", value_parser = ["table", "json", "yaml"])]
        output: String,
    },

    /// Append rows to a stream from a file or stdin
    ///
    /// Reads JSON objects: a JSON array, a single object, or JSON Lines (one
    /// object per line). Without --file, reads stdin, so a program can pipe
    /// rows in: `my-generator | hotdata streams append <id>`. Rows are sent in
    /// requests under the API's 64 MiB limit, and while reading a pipe, rows
    /// are sent after a second without new input.
    ///
    /// The stream's first request sets its columns from its rows; after that,
    /// a field with no column, or a value of the wrong type, goes to the
    /// `_extra` column.
    Append {
        /// Stream id (`strm…`, printed by `hotdata streams create`)
        id: String,

        /// File of rows to append (defaults to stdin)
        #[arg(long, short = 'f')]
        file: Option<String>,

        /// Output format
        #[arg(long = "output", short = 'o', default_value = "table", value_parser = ["table", "json", "yaml"])]
        output: String,
    },

    /// Remove a stream, with its table and all its rows
    Remove {
        /// Stream id (`strm…`, printed by `hotdata streams create`)
        id: String,
    },
}

pub fn dispatch(workspace_id: &str, command: StreamsCommands) {
    match command {
        StreamsCommands::Create {
            table,
            schema,
            database,
            time_column,
            time_unit,
            columns,
            retention_days,
            output,
        } => create(
            workspace_id,
            database.as_deref(),
            &CreateRequest {
                table: &table,
                schema: schema.as_deref(),
                time_column: time_column.as_deref(),
                time_unit: time_unit.as_deref(),
                columns: &columns,
                retention_days,
            },
            &output,
        ),
        StreamsCommands::Show { id, output } => show(workspace_id, &id, &output),
        StreamsCommands::Append { id, file, output } => {
            append(workspace_id, &id, file.as_deref(), &output)
        }
        StreamsCommands::Remove { id } => remove(workspace_id, &id),
    }
}

// --- column hints ------------------------------------------------------------

/// The formats `--time-unit` takes.
const TIME_UNITS: [&str; 5] = ["ns", "us", "ms", "s", "rfc3339"];

/// The column types the API accepts, besides `list<T>` and `map<T>`.
const COLUMN_TYPES: [&str; 8] = [
    "string",
    "int64",
    "float64",
    "boolean",
    "timestamp(ns)",
    "timestamp(us)",
    "timestamp(ms)",
    "timestamp(s)",
];

/// The roles a column hint can set.
const ROLES: [&str; 2] = ["large_text", "normal"];

/// One `--column`: a column defined when the stream is created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnHint {
    name: String,
    column_type: Option<String>,
    role: Option<String>,
    indexed: bool,
}

fn is_column_type(t: &str) -> bool {
    COLUMN_TYPES.contains(&t)
        || ["list<", "map<"]
            .iter()
            .any(|open| t.len() > open.len() + 1 && t.starts_with(open) && t.ends_with('>'))
}

/// Parse a `--column` value: `name:type[:role][:indexed]`, or a name with only
/// a role and/or `indexed`.
///
/// Read from the right, so a name may hold a colon when a type follows it
/// (`http:status:int64`).
fn parse_column(spec: &str) -> Result<ColumnHint, String> {
    let mut rest = spec;
    let mut indexed = false;
    if let Some((head, "indexed")) = rest.rsplit_once(':') {
        indexed = true;
        rest = head;
    }
    let mut role = None;
    if let Some((head, r)) = rest.rsplit_once(':')
        && ROLES.contains(&r)
    {
        role = Some(r.to_string());
        rest = head;
    }
    let (name, column_type) = match rest.rsplit_once(':') {
        Some((name, t)) => (name, Some(t)),
        None => (rest, None),
    };
    if name.is_empty() {
        return Err(format!(
            "'{spec}' has no column name: use 'name:type[:role][:indexed]'"
        ));
    }
    if let Some(t) = column_type
        && !is_column_type(t)
    {
        return Err(format!(
            "unknown column type '{t}' in '{spec}': use {}, list<T> or map<T>",
            COLUMN_TYPES.join(", ")
        ));
    }
    if column_type.is_none() && role.is_none() && !indexed {
        return Err(format!(
            "'{spec}' sets nothing about the column: use 'name:type[:role][:indexed]'"
        ));
    }
    if indexed {
        if role.as_deref() == Some("normal") {
            return Err(format!(
                "'{spec}': an indexed column is large_text, so its role cannot be normal"
            ));
        }
        if column_type.is_some_and(|t| t != "string") {
            return Err(format!("'{spec}': only a string column can be indexed"));
        }
    }
    Ok(ColumnHint {
        name: name.to_string(),
        column_type: column_type.map(str::to_string),
        role,
        indexed,
    })
}

// --- the API -----------------------------------------------------------------

/// What `create` sends, besides the database.
struct CreateRequest<'a> {
    table: &'a str,
    schema: Option<&'a str>,
    time_column: Option<&'a str>,
    time_unit: Option<&'a str>,
    columns: &'a [ColumnHint],
    retention_days: Option<i32>,
}

/// The body of a create request. Optional fields are left out rather than sent
/// as `null`.
fn create_body(r: &CreateRequest<'_>) -> Value {
    let mut body = json!({ "table": r.table });
    if let Some(schema) = r.schema {
        body["schema"] = json!(schema);
    }
    if let Some(column) = r.time_column {
        body["time_column"] = json!(column);
    }
    if let Some(unit) = r.time_unit {
        body["time_unit"] = json!(unit);
    }
    if !r.columns.is_empty() {
        let hints: Vec<Value> = r
            .columns
            .iter()
            .map(|c| {
                let mut hint = json!({ "name": c.name });
                if let Some(t) = &c.column_type {
                    hint["type"] = json!(t);
                }
                if let Some(role) = &c.role {
                    hint["role"] = json!(role);
                }
                if c.indexed {
                    hint["indexed"] = json!(true);
                }
                hint
            })
            .collect();
        body["columns"] = Value::Array(hints);
    }
    if let Some(days) = r.retention_days {
        body["retention_days"] = json!(days);
    }
    body
}

fn stream_path(id: &str) -> String {
    format!("/streams/{id}")
}

fn parse_json(body: &str) -> Result<Value, ApiError> {
    serde_json::from_str(body)
        .map_err(|e| ApiError::Transport(format!("error parsing response: {e}")))
}

/// Send one request; a non-success status is an error carrying the server's
/// body.
fn send(api: &Api, method: Method, path: &str, body: Option<&Value>) -> Result<String, ApiError> {
    let (status, _, text) = api.send_raw(method, path, &[], body, None)?;
    if status.is_success() {
        Ok(text)
    } else {
        Err(ApiError::Status { status, body: text })
    }
}

fn create_stream(api: &Api, database_id: &str, body: &Value) -> Result<Value, ApiError> {
    parse_json(&send(
        api,
        Method::POST,
        &format!("/databases/{database_id}/streams"),
        Some(body),
    )?)
}

fn get_stream(api: &Api, id: &str) -> Result<Value, ApiError> {
    parse_json(&send(api, Method::GET, &stream_path(id), None)?)
}

fn delete_stream(api: &Api, id: &str) -> Result<(), ApiError> {
    send(api, Method::DELETE, &stream_path(id), None).map(|_| ())
}

/// Whether the server refused because streams are off where the request went.
/// It answers that with a 404, like a stream that does not exist, so the
/// message tells them apart.
fn streams_not_enabled(e: &ApiError) -> bool {
    matches!(e, ApiError::Status { status, body }
        if *status == StatusCode::NOT_FOUND && body.contains("streams are not enabled"))
}

/// Print an API error, with a plain explanation when streams are not enabled.
fn print_error(e: &ApiError) {
    use crossterm::style::Stylize;
    if streams_not_enabled(e) {
        eprintln!(
            "{}",
            "error: streams aren't enabled for this workspace".red()
        );
        eprintln!(
            "{}",
            "Streams are available only where they are enabled. To ask for them, run \
             `hotdata support report`."
                .dark_grey()
        );
    } else {
        e.print();
    }
}

fn fail(e: &ApiError) -> ! {
    print_error(e);
    std::process::exit(1);
}

fn exit_with(message: &str) -> ! {
    use crossterm::style::Stylize;
    eprintln!("{}", format!("error: {message}").red());
    std::process::exit(1);
}

/// The database `create` addresses: `--database`, else the current one
/// (`HOTDATA_DATABASE`, or the one set with `databases use`).
fn database_id(api: &Api, flag: Option<&str>) -> String {
    match flag.or(api.database_id()) {
        Some(key) => databases::resolve_database_flag(api, key),
        None => exit_with(
            "no database: pass --database <id>, or set a current database with \
             `hotdata databases use <id>`",
        ),
    }
}

/// A stream id as a path segment. Ids are opaque tokens `create` prints;
/// anything else (a table name, say) is refused here rather than sent.
fn checked_id(id: &str) -> &str {
    if id.is_empty()
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        exit_with(&format!(
            "'{id}' is not a stream id; `hotdata streams create` prints one (`strm…`)"
        ));
    }
    id
}

// --- appending ---------------------------------------------------------------

/// The API refuses an append body over 64 MiB.
const MAX_REQUEST_BYTES: usize = 64 * 1024 * 1024;
/// The most one request carries: the limit, less headroom for the request's
/// own framing and for whatever a proxy in front of the server counts.
const BATCH_BYTES: usize = MAX_REQUEST_BYTES - 4 * 1024 * 1024;
const _: () = assert!(BATCH_BYTES < MAX_REQUEST_BYTES);
/// How long a partly filled request waits for more rows before it is sent, so
/// rows piped in slowly reach the stream without waiting for a full request.
const IDLE_FLUSH: Duration = Duration::from_secs(1);
/// Rows read ahead of the request being sent.
const READ_AHEAD_ROWS: usize = 1024;
/// How often, and how long at most, a request the server is too busy for
/// (429) is retried.
const MAX_BUSY_RETRIES: u32 = 8;
const MAX_BUSY_WAIT: Duration = Duration::from_secs(30);

const BODY_OPEN: &[u8] = b"{\"spans\":[";
const BODY_CLOSE: &[u8] = b"]}";

/// When a request is sent.
struct Limits {
    /// Largest request body, in bytes.
    batch_bytes: usize,
    /// Send a partly filled request after this long without a new row. Set
    /// for a pipe, whose next row may be a long time coming; a file is read
    /// as fast as it can be, so its requests are filled.
    idle_flush: Option<Duration>,
}

/// What an append came to.
#[derive(Debug, Default)]
struct Appended {
    rows_added: u64,
    requests: u64,
    /// The columns the stream's first request set, when one of these was it.
    columns: Option<Value>,
}

#[derive(Debug)]
enum AppendError {
    /// The input is not rows of JSON objects.
    Input(String),
    /// One row is too large for a request on its own.
    RowTooLarge { row: u64, bytes: usize },
    /// The server refused a request.
    Api(ApiError),
}

/// A request body being filled with rows.
struct Batch {
    body: Vec<u8>,
    rows: u64,
}

impl Batch {
    fn new() -> Self {
        Batch {
            body: BODY_OPEN.to_vec(),
            rows: 0,
        }
    }

    /// The body's size once `row` is added and the body closed.
    fn size_with(&self, row: &[u8]) -> usize {
        self.body.len() + usize::from(self.rows > 0) + row.len() + BODY_CLOSE.len()
    }

    fn push(&mut self, row: &[u8]) {
        if self.rows > 0 {
            self.body.push(b',');
        }
        self.body.extend_from_slice(row);
        self.rows += 1;
    }

    fn finish(mut self) -> Vec<u8> {
        self.body.extend_from_slice(BODY_CLOSE);
        self.body
    }
}

/// How long the server asks a busy request to wait, from `Retry-After`, or a
/// doubling wait when it names none.
fn busy_wait(headers: &reqwest::header::HeaderMap, attempt: u32) -> Duration {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or_else(|| Duration::from_millis(500 << attempt.min(6)))
        .min(MAX_BUSY_WAIT)
}

/// Send one request of rows. A 429 (too many rows waiting to be stored, or
/// the first rows still being set up) is retried; it means nothing was added.
fn send_batch(
    api: &Api,
    path: &str,
    body: Vec<u8>,
    pause: &mut impl FnMut(Duration),
) -> Result<Value, ApiError> {
    let mut attempt = 0;
    loop {
        let (status, headers, text) = api.post_json_text(path, body.clone())?;
        if status.is_success() {
            return parse_json(&text);
        }
        if status == StatusCode::TOO_MANY_REQUESTS && attempt < MAX_BUSY_RETRIES {
            pause(busy_wait(&headers, attempt));
            attempt += 1;
            continue;
        }
        return Err(ApiError::Status { status, body: text });
    }
}

/// The rows `to_ndjson` writes, one per line, handed over a channel as each
/// line completes.
struct LineSender {
    tx: mpsc::SyncSender<Vec<u8>>,
    line: Vec<u8>,
}

impl Write for LineSender {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        for chunk in buf.split_inclusive(|b| *b == b'\n') {
            match chunk.strip_suffix(b"\n") {
                Some(end) => {
                    self.line.extend_from_slice(end);
                    let line = std::mem::take(&mut self.line);
                    self.tx
                        .send(line)
                        .map_err(|_| std::io::Error::from(std::io::ErrorKind::BrokenPipe))?;
                }
                None => self.line.extend_from_slice(chunk),
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Read until the first byte that is not whitespace, which says whether the
/// input is one array of rows or a sequence of objects. Reads no further, so
/// a pipe that sends one row and waits is not held up.
fn sniff_shape<R: Read>(src: &mut R) -> std::io::Result<(Vec<u8>, json_rows::Shape)> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        if src.read(&mut byte)? == 0 {
            return Ok((head, json_rows::Shape::Ndjson));
        }
        head.push(byte[0]);
        if !byte[0].is_ascii_whitespace() {
            let shape = if byte[0] == b'[' {
                json_rows::Shape::Array
            } else {
                // A stream of whole values; to_ndjson reads one pretty-printed
                // object the same way.
                json_rows::Shape::Ndjson
            };
            return Ok((head, shape));
        }
    }
}

/// Read rows from `src` and append them to stream `id`, in requests no larger
/// than `limits.batch_bytes`.
///
/// Rows are read on a thread of their own and sent as each request fills, so
/// memory holds one request, and a slow pipe's rows are sent after
/// `limits.idle_flush` without a new one. On an error, the rows sent before it
/// stay added; `added` reports them.
fn append_rows<R: Read + Send + 'static>(
    api: &Api,
    id: &str,
    src: R,
    limits: &Limits,
    added: &mut Appended,
    mut pause: impl FnMut(Duration),
    mut progress: impl FnMut(&Appended),
) -> Result<(), AppendError> {
    let path = format!("{}/spans/ingest/sync", stream_path(id));
    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(READ_AHEAD_ROWS);
    let reader = std::thread::spawn(move || -> Result<u64, String> {
        let mut src = BufReader::new(src);
        let (head, shape) = sniff_shape(&mut src).map_err(|e| e.to_string())?;
        let out = LineSender {
            tx,
            line: Vec::new(),
        };
        json_rows::to_ndjson(shape, std::io::Cursor::new(head).chain(src), out)
    });

    let mut send = |batch: Batch, added: &mut Appended| -> Result<(), AppendError> {
        let rows = batch.rows;
        if rows == 0 {
            return Ok(());
        }
        let response =
            send_batch(api, &path, batch.finish(), &mut pause).map_err(AppendError::Api)?;
        added.requests += 1;
        added.rows_added += response["rows_added"].as_u64().unwrap_or(rows);
        if let Some(columns) = response.get("columns").filter(|c| !c.is_null()) {
            added.columns = Some(columns.clone());
        }
        progress(added);
        Ok(())
    };

    let mut batch = Batch::new();
    let mut row_number = 0u64;
    let read_result = loop {
        let next = match limits.idle_flush {
            Some(idle) if batch.rows > 0 => rx.recv_timeout(idle),
            _ => rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
        };
        match next {
            Ok(row) => {
                row_number += 1;
                if Batch::new().size_with(&row) > limits.batch_bytes {
                    drop(rx);
                    let _ = reader.join();
                    return Err(AppendError::RowTooLarge {
                        row: row_number,
                        bytes: row.len(),
                    });
                }
                if batch.size_with(&row) > limits.batch_bytes {
                    let full = std::mem::replace(&mut batch, Batch::new());
                    if let Err(e) = send(full, added) {
                        drop(rx);
                        let _ = reader.join();
                        return Err(e);
                    }
                }
                batch.push(&row);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let ready = std::mem::replace(&mut batch, Batch::new());
                if let Err(e) = send(ready, added) {
                    drop(rx);
                    let _ = reader.join();
                    return Err(e);
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                break reader
                    .join()
                    .unwrap_or_else(|_| Err("reading the rows failed".to_string()));
            }
        }
    };
    // Rows after a malformed one are not read, so the request being filled is
    // not sent either: the input is refused from the bad row on.
    read_result.map_err(AppendError::Input)?;
    send(batch, added)
}

// --- output ------------------------------------------------------------------

fn print_value(value: &Value, output: &str) {
    match output {
        "json" => println!("{}", serde_json::to_string_pretty(value).unwrap()),
        _ => print!("{}", serde_yaml::to_string(value).unwrap()),
    }
}

/// A column of a stream, as `show` displays it.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Column {
    name: String,
    #[serde(rename = "type")]
    column_type: Option<String>,
    role: Option<String>,
    indexed: Option<bool>,
}

/// The fields of a stream the CLI displays. A field this build does not know
/// is ignored, and one it expects but does not get shows as empty.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Stream {
    id: String,
    schema: String,
    table: String,
    status: String,
    rows: u64,
    time_column: Option<String>,
    time_unit: Option<String>,
    retention_days: Option<i64>,
    last_flushed_at: Option<String>,
    pending_bytes: Option<u64>,
    oldest_pending_age_ms: Option<u64>,
    id_index_up_to_date: Option<bool>,
    columns: Option<Vec<Column>>,
    column_hints: Option<Vec<Column>>,
}

impl Stream {
    fn from_value(value: &Value) -> Result<Self, ApiError> {
        Stream::deserialize(value)
            .map_err(|e| ApiError::Transport(format!("error parsing response: {e}")))
    }
}

/// `show` in table mode: one `key: value` line per field.
fn show_lines(s: &Stream) -> Vec<String> {
    let line = |label: &str, value: &str| format!("{:<14}{value}", format!("{label}:"));
    let mut lines = vec![
        line("id", &s.id),
        line("table", &format!("{}.{}", s.schema, s.table)),
        line("status", &s.status),
        line("rows", &s.rows.to_string()),
        line(
            "time column",
            &match (&s.time_column, &s.time_unit) {
                (Some(column), Some(unit)) => format!("{column} ({unit})"),
                (Some(column), None) => column.clone(),
                _ => "_ingested_at (set by Hotdata)".to_string(),
            },
        ),
        line(
            "retention",
            &s.retention_days
                .map_or_else(|| "-".to_string(), |d| format!("{d} days")),
        ),
        line(
            "last flushed",
            &s.last_flushed_at
                .as_deref()
                .map_or_else(|| "-".to_string(), crate::util::format_date),
        ),
    ];
    if let Some(bytes) = s.pending_bytes {
        let age = s
            .oldest_pending_age_ms
            .map(|ms| format!(", oldest {ms} ms"))
            .unwrap_or_default();
        lines.push(line(
            "pending",
            &format!("{}{age}", crate::util::human_bytes(bytes)),
        ));
    }
    if let Some(up_to_date) = s.id_index_up_to_date {
        lines.push(line(
            "id index",
            if up_to_date {
                "up to date"
            } else {
                "catching up"
            },
        ));
    }
    lines
}

const COLUMN_HEADERS: [&str; 4] = ["COLUMN", "TYPE", "ROLE", "INDEXED"];

fn column_rows(columns: &[Column]) -> Vec<Vec<String>> {
    let or_dash = |v: &Option<String>| v.clone().unwrap_or_else(|| "-".to_string());
    columns
        .iter()
        .map(|c| {
            vec![
                c.name.clone(),
                or_dash(&c.column_type),
                or_dash(&c.role),
                if c.indexed == Some(true) { "yes" } else { "" }.to_string(),
            ]
        })
        .collect()
}

fn print_stream(s: &Stream) {
    use crossterm::style::Stylize;
    for line in show_lines(s) {
        println!("{line}");
    }
    println!();
    match (&s.columns, &s.column_hints) {
        (Some(columns), _) if !columns.is_empty() => {
            crate::output::table::print(&COLUMN_HEADERS, &column_rows(columns));
        }
        (_, hints) => {
            if let Some(hints) = hints.as_ref().filter(|h| !h.is_empty()) {
                println!("Columns defined at creation:");
                crate::output::table::print(&COLUMN_HEADERS, &column_rows(hints));
            }
            eprintln!(
                "{}",
                format!(
                    "No rows yet: the first `hotdata streams append {}` sets the columns.",
                    s.id
                )
                .dark_grey()
            );
        }
    }
}

// --- the verbs ---------------------------------------------------------------

fn create(workspace_id: &str, database: Option<&str>, request: &CreateRequest<'_>, output: &str) {
    use crossterm::style::Stylize;
    let api = Api::new(Some(workspace_id));
    let database_id = database_id(&api, database);
    let stream =
        create_stream(&api, &database_id, &create_body(request)).unwrap_or_else(|e| fail(&e));
    let view = Stream::from_value(&stream).unwrap_or_else(|e| e.exit());
    if output != "table" {
        print_value(&stream, output);
    } else {
        println!("{}", format!("Stream created: {}", view.id).green());
        println!("table:  {}.{}", view.schema, view.table);
        println!("status: {}", view.status);
    }
    eprintln!(
        "{}",
        format!(
            "Keep the stream id: no command lists streams. Append rows with\n  \
             hotdata streams append {id} --file rows.jsonl\nor pipe JSON to \
             `hotdata streams append {id}`.",
            id = view.id
        )
        .dark_grey()
    );
}

fn show(workspace_id: &str, id: &str, output: &str) {
    let id = checked_id(id);
    let api = Api::new(Some(workspace_id));
    let stream = get_stream(&api, id).unwrap_or_else(|e| fail(&e));
    if output != "table" {
        return print_value(&stream, output);
    }
    print_stream(&Stream::from_value(&stream).unwrap_or_else(|e| e.exit()));
}

fn append(workspace_id: &str, id: &str, file: Option<&str>, output: &str) {
    use crossterm::style::Stylize;
    use std::io::IsTerminal;
    let id = checked_id(id);
    let src: Box<dyn Read + Send> = match file {
        Some(path) => Box::new(
            std::fs::File::open(path)
                .unwrap_or_else(|e| exit_with(&format!("cannot open '{path}': {e}"))),
        ),
        None if std::io::stdin().is_terminal() => exit_with(
            "no rows: pass --file <path>, or pipe JSON rows to stdin \
             (`my-generator | hotdata streams append <id>`)",
        ),
        None => Box::new(std::io::stdin()),
    };
    let api = Api::new(Some(workspace_id));
    let limits = Limits {
        batch_bytes: BATCH_BYTES,
        idle_flush: file.is_none().then_some(IDLE_FLUSH),
    };

    let spinner = std::io::stderr()
        .is_terminal()
        .then(|| crate::util::spinner("appending rows..."));
    let mut added = Appended::default();
    let result = append_rows(
        &api,
        id,
        src,
        &limits,
        &mut added,
        std::thread::sleep,
        |a| {
            if let Some(s) = &spinner {
                s.set_message(format!("appending rows... {} added", a.rows_added));
            }
        },
    );
    if let Some(s) = spinner {
        s.finish_and_clear();
    }

    if let Err(e) = result {
        match &e {
            AppendError::Input(message) => eprintln!("{}", format!("error: {message}").red()),
            AppendError::RowTooLarge { row, bytes } => eprintln!(
                "{}",
                format!(
                    "error: row {row} is {}, over the {} MiB a request can carry",
                    crate::util::human_bytes(*bytes as u64),
                    MAX_REQUEST_BYTES / (1024 * 1024)
                )
                .red()
            ),
            AppendError::Api(e) => print_error(e),
        }
        if added.rows_added > 0 {
            eprintln!(
                "{}",
                format!(
                    "{} rows were added before the error; they stay in the stream.",
                    added.rows_added
                )
                .dark_grey()
            );
        }
        std::process::exit(1);
    }

    if output != "table" {
        let mut summary = json!({
            "stream_id": id,
            "rows_added": added.rows_added,
            "requests": added.requests,
        });
        if let Some(columns) = &added.columns {
            summary["columns"] = columns.clone();
        }
        return print_value(&summary, output);
    }
    if added.requests == 0 {
        eprintln!(
            "{}",
            "No rows in the input; nothing was appended.".dark_grey()
        );
        return;
    }
    println!(
        "{}",
        format!(
            "Added {} rows to {id} in {} request{}.",
            added.rows_added,
            added.requests,
            if added.requests == 1 { "" } else { "s" }
        )
        .green()
    );
    if let Some(columns) = &added.columns
        && let Ok(columns) = Vec::<Column>::deserialize(columns)
    {
        println!("These rows set the stream's columns:");
        crate::output::table::print(&COLUMN_HEADERS, &column_rows(&columns));
    }
}

fn remove(workspace_id: &str, id: &str) {
    use crossterm::style::Stylize;
    let id = checked_id(id);
    let api = Api::new(Some(workspace_id));
    match delete_stream(&api, id) {
        Ok(()) => println!(
            "{}",
            format!("Stream {id} removed, with its table and rows.").green()
        ),
        Err(e) => {
            print_error(&e);
            if matches!(&e, ApiError::Status { status, .. } if *status == StatusCode::CONFLICT) {
                eprintln!(
                    "{}",
                    format!("The table is busy. Retry shortly: `hotdata streams remove {id}`.")
                        .dark_grey()
                );
            }
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DB: &str = "dbid1";
    const ID: &str = "strm123";

    fn api(server: &mockito::Server) -> Api {
        Api::test_new(&server.url(), "k", Some("ws"))
    }

    fn stream_json(status: &str) -> Value {
        json!({
            "id": ID,
            "schema": "public",
            "table": "traces",
            "status": status,
            "rows": 0,
            "time_column": "Timestamp",
            "time_unit": "ns",
            "column_hints": [{"name": "Body", "type": "string", "role": "large_text"}],
            "last_flushed_at": null,
            "pending_bytes": null,
            "oldest_pending_age_ms": null
        })
    }

    fn not_enabled() -> String {
        json!({"error": {"message": "streams are not enabled on this instance", "code": "NOT_FOUND"}})
            .to_string()
    }

    fn hint(name: &str, t: Option<&str>, role: Option<&str>, indexed: bool) -> ColumnHint {
        ColumnHint {
            name: name.to_string(),
            column_type: t.map(str::to_string),
            role: role.map(str::to_string),
            indexed,
        }
    }

    fn limits(batch_bytes: usize) -> Limits {
        Limits {
            batch_bytes,
            idle_flush: None,
        }
    }

    fn run_append(
        server: &mockito::Server,
        input: &str,
        batch_bytes: usize,
    ) -> (Result<(), AppendError>, Appended) {
        let mut added = Appended::default();
        let result = append_rows(
            &api(server),
            ID,
            std::io::Cursor::new(input.as_bytes().to_vec()),
            &limits(batch_bytes),
            &mut added,
            |_| {},
            |_| {},
        );
        (result, added)
    }

    // --- column hints ---

    #[test]
    fn columns_parse_in_each_form() {
        assert_eq!(
            parse_column("Duration:int64"),
            Ok(hint("Duration", Some("int64"), None, false))
        );
        assert_eq!(
            parse_column("Body:string:large_text:indexed"),
            Ok(hint("Body", Some("string"), Some("large_text"), true))
        );
        assert_eq!(
            parse_column("Body:large_text"),
            Ok(hint("Body", None, Some("large_text"), false))
        );
        assert_eq!(
            parse_column("Body:indexed"),
            Ok(hint("Body", None, None, true))
        );
        assert_eq!(
            parse_column("At:timestamp(ns):normal"),
            Ok(hint("At", Some("timestamp(ns)"), Some("normal"), false))
        );
        assert_eq!(
            parse_column("Tags:map<string>"),
            Ok(hint("Tags", Some("map<string>"), None, false))
        );
        // A name may hold a colon when a type follows it.
        assert_eq!(
            parse_column("http:status:int64"),
            Ok(hint("http:status", Some("int64"), None, false))
        );
    }

    #[test]
    fn columns_refuse_what_the_server_would() {
        for (spec, says) in [
            ("Body", "sets nothing"),
            (":int64", "no column name"),
            ("Body:text", "unknown column type"),
            ("Tags:list<>", "unknown column type"),
            ("Body:string:normal:indexed", "role cannot be normal"),
            ("Count:int64:indexed", "only a string column"),
        ] {
            let err = parse_column(spec).unwrap_err();
            assert!(err.contains(says), "{spec}: {err}");
        }
    }

    #[test]
    fn create_body_leaves_out_what_was_not_given() {
        let bare = create_body(&CreateRequest {
            table: "events",
            schema: None,
            time_column: None,
            time_unit: None,
            columns: &[],
            retention_days: None,
        });
        assert_eq!(bare, json!({"table": "events"}));

        let columns = [
            parse_column("Body:string:large_text:indexed").unwrap(),
            parse_column("Duration:int64").unwrap(),
        ];
        let full = create_body(&CreateRequest {
            table: "traces",
            schema: Some("otel"),
            time_column: Some("Timestamp"),
            time_unit: Some("ns"),
            columns: &columns,
            retention_days: Some(30),
        });
        assert_eq!(
            full,
            json!({
                "table": "traces",
                "schema": "otel",
                "time_column": "Timestamp",
                "time_unit": "ns",
                "columns": [
                    {"name": "Body", "type": "string", "role": "large_text", "indexed": true},
                    {"name": "Duration", "type": "int64"}
                ],
                "retention_days": 30
            })
        );
    }

    // --- create, show, remove ---

    #[test]
    fn create_posts_to_the_database() {
        let mut server = mockito::Server::new();
        let body = json!({"table": "traces", "time_column": "Timestamp", "time_unit": "ns"});
        let mock = server
            .mock("POST", format!("/v1/databases/{DB}/streams").as_str())
            .match_header("Authorization", "Bearer k")
            .match_header("X-Workspace-Id", "ws")
            .match_body(mockito::Matcher::Json(body.clone()))
            .with_status(201)
            .with_body(stream_json("waiting_for_data").to_string())
            .create();
        let stream = create_stream(&api(&server), DB, &body).unwrap();
        mock.assert();
        assert_eq!(stream["id"], ID);
        assert_eq!(stream["status"], "waiting_for_data");
    }

    #[test]
    fn a_404_for_disabled_streams_is_recognised() {
        let mut server = mockito::Server::new();
        server
            .mock("POST", format!("/v1/databases/{DB}/streams").as_str())
            .with_status(404)
            .with_body(not_enabled())
            .create();
        server
            .mock("GET", format!("/v1/streams/{ID}").as_str())
            .with_status(404)
            .with_body(not_enabled())
            .create();
        let err = create_stream(&api(&server), DB, &json!({"table": "t"})).unwrap_err();
        assert!(streams_not_enabled(&err), "{err:?}");
        let err = get_stream(&api(&server), ID).unwrap_err();
        assert!(streams_not_enabled(&err), "{err:?}");

        // A stream that does not exist is a 404 too, and is not mistaken for it.
        let missing = ApiError::Status {
            status: StatusCode::NOT_FOUND,
            body: json!({"error": {"message": "stream strmx not found", "code": "NOT_FOUND"}})
                .to_string(),
        };
        assert!(!streams_not_enabled(&missing));
    }

    #[test]
    fn show_reads_the_stream_and_keeps_fields_it_does_not_know() {
        let mut server = mockito::Server::new();
        let mut body = stream_json("active");
        body["rows"] = json!(42);
        body["id_index_up_to_date"] = json!(false);
        body["columns"] = json!([
            {"name": "Timestamp", "type": "timestamp(ns)", "role": "time"},
            {"name": "Body", "type": "string", "role": "large_text", "indexed": true},
            {"name": "_extra", "type": "string", "role": "extra"}
        ]);
        server
            .mock("GET", format!("/v1/streams/{ID}").as_str())
            .with_status(200)
            .with_body(body.to_string())
            .create();
        let value = get_stream(&api(&server), ID).unwrap();
        assert_eq!(value["id_index_up_to_date"], false);

        let stream = Stream::from_value(&value).unwrap();
        let lines = show_lines(&stream);
        assert!(
            lines.contains(&"table:        public.traces".to_string()),
            "{lines:?}"
        );
        assert!(lines.contains(&"rows:         42".to_string()), "{lines:?}");
        assert!(
            lines.contains(&"time column:  Timestamp (ns)".to_string()),
            "{lines:?}"
        );
        assert!(
            lines.contains(&"id index:     catching up".to_string()),
            "{lines:?}"
        );
        let rows = column_rows(stream.columns.as_deref().unwrap());
        assert_eq!(rows[1], ["Body", "string", "large_text", "yes"]);
    }

    #[test]
    fn show_says_where_the_time_comes_from_without_a_time_column() {
        let mut body = stream_json("waiting_for_data");
        body["time_column"] = Value::Null;
        body["time_unit"] = Value::Null;
        let lines = show_lines(&Stream::from_value(&body).unwrap());
        assert!(
            lines.contains(&"time column:  _ingested_at (set by Hotdata)".to_string()),
            "{lines:?}"
        );
    }

    #[test]
    fn remove_deletes_the_stream() {
        let mut server = mockito::Server::new();
        let mock = server
            .mock("DELETE", format!("/v1/streams/{ID}").as_str())
            .with_status(204)
            .create();
        delete_stream(&api(&server), ID).unwrap();
        mock.assert();
    }

    #[test]
    fn remove_reports_a_busy_table() {
        let mut server = mockito::Server::new();
        server
            .mock("DELETE", format!("/v1/streams/{ID}").as_str())
            .with_status(409)
            .with_body(r#"{"error":{"message":"table is busy","code":"CONFLICT"}}"#)
            .create();
        let err = delete_stream(&api(&server), ID).unwrap_err();
        assert!(matches!(err, ApiError::Status { status, .. } if status == StatusCode::CONFLICT));
    }

    // --- append ---

    fn ingest_path() -> String {
        format!("/v1/streams/{ID}/spans/ingest/sync")
    }

    #[test]
    fn append_sends_json_lines_as_one_request_keeping_each_row_as_written() {
        let mut server = mockito::Server::new();
        // Key order and a number wider than u64 survive: the first request
        // sets the columns, in the order of its keys.
        let mock = server
            .mock("POST", ingest_path().as_str())
            .match_header("content-type", "application/json")
            .match_body(
                r#"{"spans":[{"z":1,"a":"x"},{"z":2,"a":"y","big":123456789012345678901234567890}]}"#,
            )
            .with_status(200)
            .with_body(r#"{"rows_added":2,"columns":[{"name":"z","type":"int64","role":"normal"}]}"#)
            .create();
        let input = "{\"z\": 1, \"a\": \"x\"}\n\n{\"z\": 2, \"a\": \"y\", \"big\": 123456789012345678901234567890}\n";
        let (result, added) = run_append(&server, input, BATCH_BYTES);
        result.unwrap();
        mock.assert();
        assert_eq!(added.rows_added, 2);
        assert_eq!(added.requests, 1);
        assert_eq!(added.columns.unwrap()[0]["name"], "z");
    }

    #[test]
    fn append_reads_an_array_and_a_single_pretty_printed_object() {
        let mut server = mockito::Server::new();
        let array = server
            .mock("POST", ingest_path().as_str())
            .match_body(r#"{"spans":[{"a":1},{"a":2}]}"#)
            .with_status(200)
            .with_body(r#"{"rows_added":2}"#)
            .create();
        let (result, added) =
            run_append(&server, " [\n  {\"a\": 1},\n  {\"a\": 2}\n]\n", BATCH_BYTES);
        result.unwrap();
        array.assert();
        assert_eq!(added.rows_added, 2);

        let object = server
            .mock("POST", ingest_path().as_str())
            .match_body(r#"{"spans":[{"a":{"b":[1,2]}}]}"#)
            .with_status(200)
            .with_body(r#"{"rows_added":1}"#)
            .create();
        let (result, added) = run_append(
            &server,
            "{\n  \"a\": {\n    \"b\": [1, 2]\n  }\n}\n",
            BATCH_BYTES,
        );
        result.unwrap();
        object.assert();
        assert_eq!(added.rows_added, 1);
    }

    #[test]
    fn append_splits_rows_across_requests_under_the_size_limit() {
        let mut server = mockito::Server::new();
        // Each row is 9 bytes (`{"a":"x"}`). Two rows make a 31-byte body
        // (`{"spans":[` is 10, the comma 1, `]}` 2) and three make 41, so a
        // 32-byte limit sends five rows as 2 + 2 + 1.
        let row = r#"{"a":"x"}"#;
        let two = server
            .mock("POST", ingest_path().as_str())
            .match_body(format!(r#"{{"spans":[{row},{row}]}}"#).as_str())
            .with_status(200)
            .with_body(r#"{"rows_added":2}"#)
            .expect(2)
            .create();
        let one = server
            .mock("POST", ingest_path().as_str())
            .match_body(format!(r#"{{"spans":[{row}]}}"#).as_str())
            .with_status(200)
            .with_body(r#"{"rows_added":1}"#)
            .expect(1)
            .create();
        let input = format!("{row}\n").repeat(5);
        let (result, added) = run_append(&server, &input, 32);
        result.unwrap();
        two.assert();
        one.assert();
        assert_eq!(added.rows_added, 5);
        assert_eq!(added.requests, 3);
    }

    #[test]
    fn every_request_stays_within_the_limit() {
        let mut batch = Batch::new();
        let row = br#"{"k":"vvvv"}"#;
        while batch.size_with(row) <= 100 {
            batch.push(row);
        }
        assert!(batch.finish().len() <= 100);
    }

    #[test]
    fn a_row_too_large_for_any_request_is_refused_before_sending() {
        let server = mockito::Server::new();
        let input = format!("{{\"a\":\"{}\"}}\n", "x".repeat(100));
        let (result, added) = run_append(&server, &input, 64);
        assert!(
            matches!(result, Err(AppendError::RowTooLarge { row: 1, .. })),
            "{result:?}"
        );
        assert_eq!(added.requests, 0);
    }

    #[test]
    fn append_refuses_rows_that_are_not_objects() {
        let server = mockito::Server::new();
        let (result, _) = run_append(&server, "[1, 2]", BATCH_BYTES);
        assert!(matches!(result, Err(AppendError::Input(_))), "{result:?}");
        let (result, _) = run_append(&server, "{\"a\": 1}\n{not json\n", BATCH_BYTES);
        assert!(matches!(result, Err(AppendError::Input(_))), "{result:?}");
    }

    #[test]
    fn empty_input_sends_nothing() {
        let server = mockito::Server::new();
        let (result, added) = run_append(&server, "  \n", BATCH_BYTES);
        result.unwrap();
        assert_eq!(added.requests, 0);
        assert_eq!(added.rows_added, 0);
    }

    #[test]
    fn a_busy_server_is_retried_and_other_errors_keep_the_count() {
        let mut server = mockito::Server::new();
        let busy = server
            .mock("POST", ingest_path().as_str())
            .with_status(429)
            .with_header("retry-after", "2")
            .with_body(
                r#"{"error":{"message":"too many rows waiting","code":"TOO_MANY_REQUESTS"}}"#,
            )
            .expect(1)
            .create();
        let ok = server
            .mock("POST", ingest_path().as_str())
            .with_status(200)
            .with_body(r#"{"rows_added":1}"#)
            .create();
        let mut waits = Vec::new();
        let mut added = Appended::default();
        append_rows(
            &api(&server),
            ID,
            std::io::Cursor::new(b"{\"a\":1}\n".to_vec()),
            &limits(BATCH_BYTES),
            &mut added,
            |d| waits.push(d),
            |_| {},
        )
        .unwrap();
        busy.assert();
        ok.assert();
        assert_eq!(waits, [Duration::from_secs(2)]);
        assert_eq!(added.rows_added, 1);
    }

    #[test]
    fn a_failed_request_reports_the_rows_added_before_it() {
        let mut server = mockito::Server::new();
        let row = r#"{"a":"x"}"#;
        server
            .mock("POST", ingest_path().as_str())
            .with_status(200)
            .with_body(r#"{"rows_added":1}"#)
            .expect(1)
            .create();
        server
            .mock("POST", ingest_path().as_str())
            .with_status(400)
            .with_body(r#"{"error":{"message":"row lacks the time column","code":"BAD_REQUEST"}}"#)
            .create();
        // 21 bytes fit exactly one row per request.
        let (result, added) = run_append(&server, &format!("{row}\n{row}\n"), 21);
        assert!(matches!(result, Err(AppendError::Api(_))), "{result:?}");
        assert_eq!(added.rows_added, 1);
    }

    #[test]
    fn a_slow_pipe_is_sent_without_waiting_for_a_full_request() {
        use std::io::{Read, Result as IoResult};
        // A reader that gives one row, then blocks until the test releases it:
        // the row must be sent during the wait, not after.
        struct Slow {
            first: Option<Vec<u8>>,
            gate: mpsc::Receiver<()>,
        }
        impl Read for Slow {
            fn read(&mut self, buf: &mut [u8]) -> IoResult<usize> {
                if let Some(first) = self.first.take() {
                    buf[..first.len()].copy_from_slice(&first);
                    return Ok(first.len());
                }
                let _ = self.gate.recv();
                Ok(0)
            }
        }
        let mut server = mockito::Server::new();
        let mock = server
            .mock("POST", ingest_path().as_str())
            .with_status(200)
            .with_body(r#"{"rows_added":1}"#)
            .expect(1)
            .create();
        let (release, gate) = mpsc::channel();
        let src = Slow {
            first: Some(b"{\"a\":1}\n".to_vec()),
            gate,
        };
        let mut added = Appended::default();
        append_rows(
            &api(&server),
            ID,
            src,
            &Limits {
                batch_bytes: BATCH_BYTES,
                idle_flush: Some(Duration::from_millis(50)),
            },
            &mut added,
            |_| {},
            |a| {
                // The first request went out while the reader was still blocked.
                assert_eq!(a.rows_added, 1);
                let _ = release.send(());
            },
        )
        .unwrap();
        mock.assert();
        assert_eq!(added.requests, 1);
    }
}
