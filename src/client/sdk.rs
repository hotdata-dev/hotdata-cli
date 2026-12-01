//! Synchronous wrapper over the async Hotdata Rust SDK.
//!
//! This module is the seam that replaces the hand-rolled legacy
//! `ApiClient`. The 15 command modules stay
//! synchronous and call [`Api`] methods; [`Api`] drives the async SDK behind a
//! process-global multi-thread tokio runtime via `block_on`.
//!
//! # Concurrency contract
//!
//! [`Api`] is `Send + Sync + Clone` because `indexes.rs` clones it into a rayon
//! `par_iter` and calls wrapper methods concurrently from worker threads. Each
//! worker calls [`rt().block_on(..)`](rt) on the *shared multi-thread* runtime.
//! A multi-thread runtime tolerates concurrent `block_on` from many non-runtime
//! threads (a `current_thread` runtime would panic). Wrapper methods are plain
//! sync fns that are never themselves inside a runtime task, so `block_on`
//! never nests.
//!
//! # Auth
//!
//! Construction reproduces the old `ApiClient::new` 4-level auth-source
//! precedence by choosing the [`AuthMode`](crate::client::jwt::AuthMode) the installed
//! [`CliTokenProvider`](crate::client::jwt::CliTokenProvider) will serve. The provider
//! returns a ready CLI-minted JWT (`client_id=hotdata-cli`, `/o/token/`), which
//! the SDK passes through unchanged; the CLI keeps full ownership of
//! session.json and the refresh table.

use std::path::Path;
use std::sync::Arc;
use std::sync::OnceLock;

use hotdata::Client;
use hotdata::apis::configuration::{ApiKey, Configuration};
use hotdata::apis::{Error, ResponseContent};
use hotdata::{UploadError, UploadOptions, UploadProgress};

use crate::client::credentials;
use crate::client::jwt::{AuthMode, CliTokenProvider};
use crate::config;
use crate::util;

/// Process-global multi-thread runtime shared by all [`Api`] clones.
///
/// Multi-thread is required: rayon worker threads call `block_on` on this same
/// runtime concurrently. `OnceLock` makes initialization lazy and one-shot.
static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();

/// Lazily initialize and borrow the shared runtime.
pub fn rt() -> &'static tokio::runtime::Runtime {
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("multi-thread tokio runtime should always build")
    })
}

/// Synchronous handle over the Hotdata SDK `Client`.
///
/// Cheap to clone (`Arc<Client>`); all clones share one `Configuration` — one
/// `token_provider`, one reqwest connection pool — across rayon workers.
#[derive(Clone)]
pub struct Api {
    client: Arc<Client>,
    workspace_id: Option<String>,
    database_id: Option<String>,
}

/// Request timeout for SDK-routed calls. Mirrors the old `ApiClient` so a hung
/// server cannot stall the CLI indefinitely. The presigned upload keeps its own
/// no-timeout client (the storage `PUT`s can run for minutes).
const HTTP_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);
/// TCP keepalive probe interval, matching the old client.
const TCP_KEEPALIVE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// Build the `reqwest::Client` backing every SDK call, with a request timeout +
/// TCP keepalive. The CLI shares the SDK's reqwest 0.13, so this is the exact
/// type `Configuration.client` expects.
fn sdk_http_client() -> reqwest::Client {
    let mut headers = reqwest::header::HeaderMap::new();
    if let Ok(value) = reqwest::header::HeaderValue::from_str(&traceparent()) {
        headers.insert("traceparent", value);
    }
    reqwest::Client::builder()
        .default_headers(headers)
        .timeout(HTTP_REQUEST_TIMEOUT)
        .tcp_keepalive(TCP_KEEPALIVE_INTERVAL)
        .build()
        .expect("reqwest client with timeout should build")
}

/// The W3C trace ID this invocation sends on every API request.
///
/// A 5xx response carries a generic message with no cause, so a user who hits
/// one has nothing specific to report. Sending a `traceparent` we generate
/// gives every request an ID the user can quote to support. One ID per
/// process, so every request a command makes shares it.
pub fn trace_id() -> &'static str {
    static TRACE_ID: OnceLock<String> = OnceLock::new();
    TRACE_ID.get_or_init(|| {
        // All-zero is the one value W3C Trace Context forbids.
        let id = rand::random::<u128>().max(1);
        format!("{id:032x}")
    })
}

/// The `traceparent` header value for this invocation: version `00`, our
/// [`trace_id`], a random parent span ID, and the sampled flag.
fn traceparent() -> String {
    let span_id = rand::random::<u64>().max(1);
    format!("00-{}-{span_id:016x}-01", trace_id())
}

/// The line to print after a 5xx, or `None` for any other status. A 4xx
/// carries its own explanation; a 5xx carries none, so the trace ID is the
/// only thing a user can hand to support.
pub fn server_error_trace_hint(status: reqwest::StatusCode) -> Option<String> {
    status.is_server_error().then(|| {
        format!(
            "trace ID: {} (include this when you report the error)",
            trace_id()
        )
    })
}

/// The `reqwest::Client` backing the presigned upload's storage `PUT`s.
/// Deliberately has **no** request timeout: an upload's duration scales with
/// file size and uplink (a 10 GB parquet far outlives [`HTTP_REQUEST_TIMEOUT`],
/// which is sized for slow server-side work), so a wall-clock cap would abort a
/// healthy-but-slow transfer. TCP keepalive is kept so a genuinely dead peer is
/// still reaped by the OS; a live-but-slow upload runs to completion and the
/// user can Ctrl-C.
fn upload_reqwest_client() -> reqwest::Client {
    reqwest::Client::builder()
        .tcp_keepalive(TCP_KEEPALIVE_INTERVAL)
        .build()
        .expect("reqwest client should build without a timeout")
}

const PARQUET_CONTENT_TYPE: &str = "application/vnd.apache.parquet";
const CSV_CONTENT_TYPE: &str = "text/csv";
/// Newline-delimited JSON — one object per line, which is what the load reads
/// for `json`. Not `application/json`, which implies a single document.
const JSON_CONTENT_TYPE: &str = "application/x-ndjson";
/// Announced when the extension names no format we recognise, which is the
/// case the load resolves by reading the bytes.
const UNKNOWN_CONTENT_TYPE: &str = "application/octet-stream";

/// The MIME type to record for `name`, keyed off its extension.
///
/// The recorded content type is **not** advisory to the managed-table load: the
/// load resolves the file's format from it first, and takes a confidently wrong
/// one at its word rather than sniffing past it — CSV bytes announced as
/// parquet fail with "failed to parse parquet metadata: Corrupt footer". So an
/// unrecognised extension announces [`UNKNOWN_CONTENT_TYPE`] rather than
/// guessing, leaving the server to read the bytes.
///
/// `name` is the *user-supplied* file name or URL, never a temp path: `--url`
/// stages its download under a generated name, and typing that would announce
/// the wrong format for the bytes inside.
pub fn content_type_for_path(name: &str) -> &'static str {
    match extension_of(name).to_ascii_lowercase().as_str() {
        "parquet" => PARQUET_CONTENT_TYPE,
        "csv" => CSV_CONTENT_TYPE,
        "json" | "jsonl" | "ndjson" => JSON_CONTENT_TYPE,
        _ => UNKNOWN_CONTENT_TYPE,
    }
}

/// The extension of a file name or URL, as written, or `""` when it has none.
/// Callers lowercase it before matching — extensions arrive in any case.
///
/// A URL's query and fragment are dropped first: a presigned storage URL ends
/// in `…/listings.parquet?X-Amz-Signature=…`, and reading the extension off the
/// raw string would yield `parquet?x-amz-signature=…` and match nothing. Any
/// `/` after the last `.` also means the last path segment has no extension of
/// its own (`…/data.d/export`).
pub fn extension_of(name: &str) -> &str {
    let path = name
        .split_once(['?', '#'])
        .map(|(before, _)| before)
        .unwrap_or(name);
    match path.rsplit_once('.') {
        Some((_, ext)) if !ext.contains('/') => ext,
        _ => "",
    }
}

/// Default number of multipart part `PUT`s the SDK keeps in flight for an
/// upload. 12 saturates a typical uplink without overwhelming the socket pool
/// or buffering too many parts (the SDK still caps effective in-flight by its
/// own memory budget — at the 8 MiB default part size, 256 MiB / 8 MiB = 32 ≥
/// 12, so 12 is the binding limit). Overridable via
/// [`HOTDATA_UPLOAD_CONCURRENCY`](upload_concurrency).
const UPLOAD_CONCURRENCY: usize = 12;

/// Resolve the multipart upload concurrency. Honors `HOTDATA_UPLOAD_CONCURRENCY`
/// when set to a parseable, non-zero value (a power-user knob); otherwise
/// [`UPLOAD_CONCURRENCY`]. A present-but-garbage or zero value falls back to the
/// default rather than erroring — this is a tuning hint, not a hard input.
fn upload_concurrency() -> usize {
    std::env::var("HOTDATA_UPLOAD_CONCURRENCY")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(UPLOAD_CONCURRENCY)
}

// Compile-time guarantee that the rayon bound can never silently regress.
const _: fn() = || {
    fn assert_send_sync_clone<T: Send + Sync + Clone>() {}
    assert_send_sync_clone::<Api>();
};

/// SDK -> CLI error after mapping an `Error<T>`.
///
/// Carries enough to reproduce the old `fail_response` behavior: the HTTP
/// status and a printable body, or a transport/parse description.
#[derive(Debug)]
pub enum ApiError {
    /// The server returned a non-success status.
    Status {
        status: reqwest::StatusCode,
        body: String,
    },
    /// Transport/serialization/IO failure with no HTTP status.
    Transport(String),
}

impl ApiError {
    /// Map any SDK `Error<T>` into an [`ApiError`].
    ///
    /// `ResponseError` carries the HTTP status + raw body the CLI's
    /// `format_fail_message` consumes; everything else collapses to a
    /// transport description (the old "error connecting to API" / "error
    /// parsing response" paths).
    pub fn from_sdk<T: std::fmt::Debug>(err: Error<T>) -> Self {
        match err {
            Error::ResponseError(ResponseContent {
                status, content, ..
            }) => ApiError::Status {
                status,
                body: content,
            },
            Error::Reqwest(e) => ApiError::Transport(format!("error connecting to API: {e}")),
            Error::Serde(e) => ApiError::Transport(format!("error parsing response: {e}")),
            Error::Io(e) => ApiError::Transport(format!("error connecting to API: {e}")),
        }
    }

    /// Map the SDK's [`hotdata::ArrowError`] (the Arrow result-fetch error type,
    /// which is *not* an `Error<T>`) into an [`ApiError`].
    ///
    /// Status-bearing variants are preserved as [`ApiError::Status`] so the 4xx
    /// re-auth hint in [`exit`](Self::exit) still fires; the statusless variants
    /// (decode/transport/not-ready/failed) collapse to [`ApiError::Transport`]
    /// carrying the SDK's own descriptive message. `ArrowError` is
    /// `#[non_exhaustive]`, hence the wildcard arm.
    pub fn from_arrow(err: hotdata::ArrowError) -> Self {
        use hotdata::ArrowError;
        match err {
            ArrowError::NotFound => ApiError::Status {
                status: reqwest::StatusCode::NOT_FOUND,
                body: "result not found".to_string(),
            },
            ArrowError::InvalidParams { ref message } => ApiError::Status {
                status: reqwest::StatusCode::BAD_REQUEST,
                body: message.clone(),
            },
            ArrowError::Http { status, ref body } => ApiError::Status {
                status,
                body: body.clone(),
            },
            other => ApiError::Transport(other.to_string()),
        }
    }

    /// Map the SDK's [`UploadError`] (the presigned-upload error type, which is
    /// neither an `Error<T>` nor an `ArrowError`) into an [`ApiError`].
    ///
    /// The status-bearing variants are preserved as [`ApiError::Status`] so the
    /// 4xx re-auth hint in [`print`](Self::print) still fires and the server
    /// body is shown verbatim. A `501 PRESIGN_UNSUPPORTED` arrives as a
    /// `CreateSession` `ResponseError(501, ...)`, so it surfaces as a status
    /// error with the server's actionable message — never a silent fallback.
    /// The statusless variants (IO, transport, malformed/missing-ETag) collapse
    /// to [`ApiError::Transport`] carrying the SDK's own descriptive message.
    /// `UploadError` is `#[non_exhaustive]`, hence the wildcard arm.
    pub fn from_upload_error(err: UploadError) -> Self {
        // Lift an `Error<T>` (create-session / finalize) into the same Status /
        // Transport mapping every other SDK call uses, so a 4xx/5xx from those
        // ops keeps its status + body.
        fn from_inner<T: std::fmt::Debug>(err: Error<T>) -> ApiError {
            ApiError::from_sdk(err)
        }
        match err {
            UploadError::CreateSession(e) => from_inner(e),
            UploadError::Finalize(e) => from_inner(e),
            UploadError::StorageStatus {
                status,
                part_number,
                body,
            } => {
                let where_ = match part_number {
                    Some(n) => format!("storage rejected part {n}"),
                    None => "storage rejected the upload".to_string(),
                };
                ApiError::Status {
                    status,
                    body: format!("{where_}: {body}"),
                }
            }
            other => ApiError::Transport(format!("upload failed: {other}")),
        }
    }

    /// A printable, single-line description of the failure.
    ///
    /// Used where the error is surfaced inline (folded into a query `warning`,
    /// the `create --attach` warning) rather than printed-and-exited via
    /// [`exit`](Self::exit). Carries the status so a non-JSON body still says
    /// what happened, and runs the body through [`server_explanation`] so an
    /// error envelope renders as the sentence inside it, never as raw JSON.
    /// The exit path ([`format_fail_message`]) shares that base and adds the
    /// credential-probe hints on top, which need a live `Api` this does not
    /// have.
    pub fn message(&self) -> String {
        match self {
            ApiError::Status { status, body } => {
                format!("{status}: {}", server_explanation(*status, body))
            }
            ApiError::Transport(msg) => msg.clone(),
        }
    }

    /// Print the standard error (without exiting), reproducing
    /// `ApiClient::fail_response`'s formatting.
    ///
    /// On a 4xx, re-probe the auth status so a masked 404/403 is upgraded into
    /// the "run hotdata auth login" hint; otherwise surface the server body. Split out
    /// from [`exit`](Self::exit) so callers that want to append their own hint
    /// after the error (e.g. the query cross-source hint) can print, add the
    /// hint, then exit.
    pub fn print(&self) {
        match self {
            ApiError::Status { status, body } => {
                // Probe the stored credential only when auth plausibly caused the
                // failure (401/403). Other 4xx carry their own explanation, and the
                // probe checks the *stored profile* — which can be stale even while
                // the request's own credential (e.g. `--api-key`) is fine — so
                // probing there both wastes a round-trip and risks a misleading hint.
                let auth_status = if matches!(
                    *status,
                    reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
                ) {
                    config::load("default")
                        .ok()
                        .map(|pc| credentials::check_status(&pc))
                } else {
                    None
                };
                // Generated SDK ops bypass `util::send_debug`, so without this
                // `--debug` printed nothing at all for a failed SDK call.
                if util::is_debug() {
                    eprintln!(
                        "{}",
                        crossterm::style::Stylize::dark_grey(
                            format!("<<< {status} (raw body: {body:?})").as_str()
                        )
                    );
                }
                let mut msg = format_fail_message(*status, body, auth_status.as_ref());
                // A bare plain-text "Not Found" on a workspace-scoped call is the
                // gateway's KEDA interceptor saying it has no route for the
                // workspace yet — which is what a freshly created workspace looks
                // like until provisioning finishes (support#26). Ask the
                // always-warm control plane why before printing a bare 404.
                if is_route_not_found(*status, body)
                    && let Some(ws) = scoped_workspace()
                {
                    let provision = probe_provision_status(&ws);
                    msg = route_not_found_message(&ws, provision.as_deref());
                }
                eprintln!("{}", crossterm::style::Stylize::red(msg.as_str()));
                if let Some(hint) = server_error_trace_hint(*status) {
                    eprintln!("{}", crossterm::style::Stylize::dark_grey(hint.as_str()));
                }
            }
            ApiError::Transport(msg) => {
                eprintln!("{msg}");
            }
        }
    }

    /// Print the standard error and exit, reproducing `ApiClient::fail_response`.
    pub fn exit(&self) -> ! {
        self.print();
        std::process::exit(1);
    }
}

/// Run an SDK future to completion on the shared runtime, mapping errors.
pub fn block<F, T, E>(fut: F) -> Result<T, ApiError>
where
    F: std::future::Future<Output = Result<T, Error<E>>>,
    E: std::fmt::Debug,
{
    rt().block_on(fut).map_err(ApiError::from_sdk)
}

/// KEDA scale state of a workspace's runtimedb worker, as reported by the
/// always-warm control plane. Used only to upgrade a spinner message on a
/// cold start — it never affects control flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeState {
    /// At least one ready replica; the request is being served warm.
    Ready,
    /// Scaling up (desired >= 1) but no ready replica yet.
    Waking,
    /// Scaled to zero; the request triggered a cold start.
    Asleep,
    /// Couldn't determine (no control plane, error, non-2xx, unscoped).
    Unknown,
}

impl RuntimeState {
    fn from_state_str(s: &str) -> Self {
        match s {
            "ready" => Self::Ready,
            "waking" => Self::Waking,
            "asleep" => Self::Asleep,
            _ => Self::Unknown,
        }
    }

    /// True when the worker is cold — i.e. the in-flight request is (or will be)
    /// blocked waiting for KEDA to bring a replica up.
    fn is_cold(self) -> bool {
        matches!(self, Self::Waking | Self::Asleep)
    }
}

/// How long a request may run before we suspect a cold start and probe the
/// control plane. Short enough that a real wake-up is flagged promptly, long
/// enough that a warm-but-slow request never triggers the probe.
const WAKE_PROBE_DELAY: std::time::Duration = std::time::Duration::from_millis(1500);
/// Upper bound on the status probe itself, so a slow/stuck probe never delays
/// the real response (the probe runs in a select arm that's dropped the moment
/// the real request completes, but this caps its own footprint regardless).
const WAKE_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
/// Spinner message shown once a cold start is confirmed.
const WAKE_MESSAGE: &str = "waking up worker after inactivity (this can take ~20s)…";

/// Like [`block`], but shows a spinner with `msg` and, if the request hasn't
/// returned within [`WAKE_PROBE_DELAY`], probes the control plane for the
/// worker's scale state. On a confirmed cold start the spinner message is
/// upgraded to explain the wait. Warm requests pay nothing: the probe only
/// fires after the delay, and returns the real result the instant it lands.
pub fn block_with_wakeup<F, T, E>(api: &Api, msg: &str, fut: F) -> Result<T, ApiError>
where
    F: std::future::Future<Output = Result<T, Error<E>>>,
    E: std::fmt::Debug,
{
    let pb = util::spinner(msg);
    let hint_pb = pb.clone();
    let result = rt().block_on(async {
        tokio::pin!(fut);
        // After the delay, probe once and (if cold) upgrade the message, then
        // idle forever so the select keeps driving the real request to
        // completion. Dropped — cancelling any in-flight probe — as soon as
        // `fut` wins.
        let hint = async {
            tokio::time::sleep(WAKE_PROBE_DELAY).await;
            let state = tokio::time::timeout(WAKE_PROBE_TIMEOUT, api.probe_runtime_status())
                .await
                .unwrap_or(RuntimeState::Unknown);
            if state.is_cold() {
                hint_pb.set_message(WAKE_MESSAGE);
            }
            std::future::pending::<()>().await;
        };
        tokio::pin!(hint);
        loop {
            tokio::select! {
                r = &mut fut => break r,
                // `hint` ends in `pending()`, so this arm never completes; it
                // exists only to drive the probe alongside the real request.
                _ = &mut hint => {}
            }
        }
    });
    pb.finish_and_clear();
    result.map_err(ApiError::from_sdk)
}

/// Map a result, returning `Ok(None)` on HTTP 404 instead of an error.
///
/// Reproduces `ApiClient::get_none_if_not_found` / the context-404 / indexes-404
/// semantics: a missing resource is normal for these probes.
pub fn none_if_404<T>(r: Result<T, ApiError>) -> Result<Option<T>, ApiError> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(ApiError::Status { status, .. }) if status == reqwest::StatusCode::NOT_FOUND => {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// Normalize a configured `api_url` into the SDK `base_path`.
///
/// The CLI's `api_url` carries a `/v1` suffix (`DEFAULT_API_URL`), but every
/// generated SDK op appends its own `/v1` to `base_path`, and the seam's raw
/// helpers ([`Api::get_json`] etc.) prepend `/v1` too. Passing the `/v1`-suffixed
/// url through verbatim would produce `/v1/v1/...` on every call. Strip one
/// trailing `/v1` (and any trailing slash) so both paths resolve to a single
/// `/v1`.
pub(crate) fn sdk_base_path(api_url: &str) -> String {
    let trimmed = api_url.trim_end_matches('/');
    trimmed.strip_suffix("/v1").unwrap_or(trimmed).to_string()
}

/// Apply the seam's common request headers to a raw `RequestBuilder`: User-Agent,
/// the `X-Workspace-Id` api_key, the database `X-Database-Id` scope, and the
/// resolved bearer. Generated SDK ops inject the api_key headers themselves; the
/// raw seam helpers ([`Api::get_json`] etc.) bypass the generated client, so
/// they funnel through this one place rather than repeating the block per verb.
async fn apply_seam_headers(
    mut req: reqwest::RequestBuilder,
    cfg: &Configuration,
    database_id: Option<&str>,
) -> reqwest::RequestBuilder {
    if let Some(ref user_agent) = cfg.user_agent {
        req = req.header(reqwest::header::USER_AGENT, user_agent.clone());
    }
    if let Some(apikey) = cfg.api_keys.get(hotdata::client::WORKSPACE_ID_HEADER) {
        let value = match apikey.prefix {
            Some(ref prefix) => format!("{} {}", prefix, apikey.key),
            None => apikey.key.clone(),
        };
        req = req.header(hotdata::client::WORKSPACE_ID_HEADER, value);
    }
    // Database scope — generated ops don't forward it, so the seam must
    // (e.g. `hotdata query --database`).
    if let Some(db) = database_id {
        req = req.header("X-Database-Id", db);
    }
    if let Some(token) = cfg.resolve_bearer_token().await {
        req = req.bearer_auth(token);
    }
    req
}

/// What the result reader hands to the renderer.
///
/// `Done` is explicit because a dropped sender is ambiguous: it is what a clean
/// finish looks like *and* what a panicked reader looks like, and reading the
/// second as the first turns a truncated download into a short result reported
/// as complete.
pub enum BatchMessage {
    Batch(arrow::array::RecordBatch),
    /// The stream ended cleanly. Nothing follows.
    Done,
    Failed(ApiError),
}

/// How often to re-check a result the server is still writing.
const RESULT_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);
/// Upper bound on a single wait, so a generous `Retry-After` cannot stall the
/// poll past the point of being responsive.
const RESULT_POLL_MAX_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

impl Api {
    /// Build an [`Api`], reproducing `ApiClient::new`'s auth-source precedence
    /// by selecting the [`AuthMode`] the installed provider will serve. Exits
    /// with a diagnostic if config can't load or no usable credential exists,
    /// matching the old startup behavior.
    pub fn new(workspace_id: Option<&str>) -> Self {
        let profile_config = match config::load("default") {
            Ok(c) => c,
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        };
        let api_url = profile_config.api_url.to_string();

        // Auth source: ~/.hotdata/session.json + optional api_key fallback.
        //
        // We pre-flight (so a dead/unusable credential exits at startup with
        // the right hint), then hand the CliTokenProvider the mode to
        // re-resolve on every request.
        let api_key_fallback = profile_config
            .api_key
            .as_deref()
            .filter(|k| !k.is_empty() && *k != "PLACEHOLDER")
            .map(String::from);

        if let Err(e) =
            crate::client::jwt::ensure_access_token(&profile_config, api_key_fallback.as_deref())
        {
            use crossterm::style::Stylize;
            eprintln!("{}", format!("error: {e}").red());
            eprintln!(
                "Run {} to log in, or pass --api-key.",
                "hotdata auth login".cyan()
            );
            std::process::exit(1);
        }
        let mode = AuthMode {
            profile: profile_config.clone(),
            api_key_fallback,
        };

        if let Some(ws) = workspace_id {
            record_scoped_workspace(ws);
        }

        let database_id = std::env::var("HOTDATA_DATABASE").ok().or_else(|| {
            workspace_id.and_then(|ws| crate::config::load_current_database("default", ws))
        });

        Self::from_configuration(
            &api_url,
            workspace_id.map(String::from),
            database_id,
            CliTokenProvider::new(mode),
        )
    }

    /// Build the SDK `Configuration` directly (base_path, token_provider,
    /// X-Workspace-Id api_key) and wrap it. Shared by `new` and tests.
    fn from_configuration(
        api_url: &str,
        workspace_id: Option<String>,
        database_id: Option<String>,
        provider: CliTokenProvider,
    ) -> Self {
        let mut configuration = Configuration {
            base_path: sdk_base_path(api_url),
            client: sdk_http_client(),
            // Attribute CLI traffic as the CLI, not the SDK default
            // (`hotdata-rust/...`). The old ApiClient sent no User-Agent; an
            // explicit CLI agent is the correct attribution.
            user_agent: Some(format!("hotdata-cli/{}", env!("CARGO_PKG_VERSION"))),
            ..Configuration::default()
        };
        configuration.token_provider = Some(Arc::new(provider));
        if let Some(ref ws) = workspace_id {
            configuration.api_keys.insert(
                hotdata::client::WORKSPACE_ID_HEADER.to_string(),
                ApiKey {
                    prefix: None,
                    key: ws.clone(),
                },
            );
        }
        Api {
            client: Arc::new(Client::from_configuration(configuration)),
            workspace_id,
            database_id,
        }
    }

    /// Test-only constructor: build an [`Api`] against a mock server with a
    /// static bearer (no config load, no token provider). The SDK's
    /// `resolve_bearer_token` falls back to `bearer_access_token` when no
    /// provider is installed, so requests carry `Authorization: Bearer <jwt>`.
    #[cfg(test)]
    pub(crate) fn test_new(api_url: &str, bearer: &str, workspace_id: Option<&str>) -> Self {
        let mut configuration = Configuration {
            base_path: sdk_base_path(api_url),
            // The production client, so tests see its default headers.
            client: sdk_http_client(),
            bearer_access_token: Some(bearer.to_string()),
            ..Configuration::default()
        };
        let workspace_id = workspace_id.map(String::from);
        if let Some(ref ws) = workspace_id {
            configuration.api_keys.insert(
                hotdata::client::WORKSPACE_ID_HEADER.to_string(),
                ApiKey {
                    prefix: None,
                    key: ws.clone(),
                },
            );
        }
        Api {
            client: Arc::new(Client::from_configuration(configuration)),
            workspace_id,
            database_id: None,
        }
    }

    /// Test-only constructor that also scopes the client to a database, so tests
    /// can assert the `X-Database-Id` header reaches the wire.
    #[cfg(test)]
    pub(crate) fn test_new_scoped(
        api_url: &str,
        bearer: &str,
        workspace_id: Option<&str>,
        database_id: Option<&str>,
    ) -> Self {
        let mut configuration = Configuration {
            base_path: sdk_base_path(api_url),
            bearer_access_token: Some(bearer.to_string()),
            ..Configuration::default()
        };
        if let Some(ws) = workspace_id {
            configuration.api_keys.insert(
                hotdata::client::WORKSPACE_ID_HEADER.to_string(),
                ApiKey {
                    prefix: None,
                    key: ws.to_string(),
                },
            );
        }
        Api {
            client: Arc::new(Client::from_configuration(configuration)),
            workspace_id: workspace_id.map(String::from),
            database_id: database_id.map(String::from),
        }
    }

    pub fn workspace_id(&self) -> Option<&str> {
        self.workspace_id.as_deref()
    }

    pub fn database_id(&self) -> Option<&str> {
        self.database_id.as_deref()
    }

    /// Scope this `Api` to `database` when `Some`, overriding any database
    /// resolved at construction (`HOTDATA_DATABASE` / current database); a
    /// `None` leaves the resolved scope untouched. Used by commands whose
    /// `--database` flag scopes a single invocation without switching the
    /// persisted active database — `Api::new(..).scoped_to_database_opt(flag)`.
    pub fn scoped_to_database_opt(mut self, database: Option<&str>) -> Self {
        if let Some(db) = database {
            self.database_id = Some(db.to_string());
        }
        self
    }

    /// The active database scope, or exit with actionable guidance when none is
    /// set.
    ///
    /// Results and query runs are scoped to an instant database (the required
    /// `X-Database-Id` header). Commands that hit those endpoints call this to
    /// resolve the scope — set via `--database`, `HOTDATA_DATABASE`, or
    /// `databases set` — and to fail with a hint rather than surfacing the raw
    /// server "X-Database-Id header is required" error.
    pub fn require_database(&self) -> &str {
        self.database_id.as_deref().unwrap_or_else(|| {
            use crossterm::style::Stylize;
            eprintln!("{}", "error: no current database.".red());
            eprintln!(
                "{}",
                "Results and query runs are scoped to an instant database. Set one with \
                 `hotdata databases use <id>`, or pass `--database <id>`."
                    .dark_grey()
            );
            std::process::exit(1);
        })
    }

    /// Best-effort probe of the scoped workspace's runtimedb scale state, via
    /// the control-plane `GET /v1/workspaces/{id}/runtime/status` endpoint.
    ///
    /// Returns [`RuntimeState::Unknown`] on any failure (no workspace scope,
    /// transport error, non-2xx, or unparseable body) so callers degrade to
    /// their latency heuristic rather than surfacing an error.
    ///
    /// Deliberately omits the `X-Workspace-Id` header: that header is what the
    /// gateway matches to route `/v1` traffic to the KEDA interceptor, and
    /// routing this probe there would wake the very worker we're asking about.
    /// Without it the request lands on the always-warm control plane, which
    /// answers from Kubernetes state.
    async fn probe_runtime_status(&self) -> RuntimeState {
        let Some(ws) = self.workspace_id.as_deref() else {
            return RuntimeState::Unknown;
        };
        let cfg = self.client.configuration();
        // `base_path` has no `/v1` suffix (see `sdk_base_path`); add the one
        // the control-plane route expects.
        let url = format!(
            "{}/v1/workspaces/{}/runtime/status",
            cfg.base_path.trim_end_matches('/'),
            ws
        );
        let mut req = cfg.client.get(&url);
        if let Some(ref user_agent) = cfg.user_agent {
            req = req.header(reqwest::header::USER_AGENT, user_agent.clone());
        }
        if let Some(token) = cfg.resolve_bearer_token().await {
            req = req.bearer_auth(token);
        }
        let Ok(resp) = req.send().await else {
            return RuntimeState::Unknown;
        };
        if !resp.status().is_success() {
            return RuntimeState::Unknown;
        }
        match resp.json::<serde_json::Value>().await {
            Ok(body) => body
                .get("state")
                .and_then(|s| s.as_str())
                .map(RuntimeState::from_state_str)
                .unwrap_or(RuntimeState::Unknown),
            Err(_) => RuntimeState::Unknown,
        }
    }

    /// Borrow the underlying SDK client (for command modules calling resource
    /// handles directly through [`block`]).
    pub fn client(&self) -> &Client {
        &self.client
    }

    /// Upload a local data file directly to object storage via the SDK's
    /// presigned-upload flow ([`Client::upload_file`]), returning the upload id.
    ///
    /// The flow is `POST /v1/uploads` (open a session) → direct `PUT`(s) to
    /// object storage → `POST /v1/uploads/{id}/finalize`; the bytes never proxy
    /// back through the API. There is **no** legacy `/v1/files` fallback — a
    /// `501 PRESIGN_UNSUPPORTED` surfaces as an [`ApiError::Status`] with the
    /// server's message (see [`from_upload_error`](ApiError::from_upload_error)).
    ///
    /// Driven from the CLI's synchronous call site on a **dedicated no-timeout
    /// client**: a 10 GB+ parquet far outlives the shared client's 300s request
    /// timeout, and the storage `PUT`s reuse `configuration.client`, so a
    /// wall-clock cap would abort a healthy-but-slow transfer. We clone the
    /// configured `Configuration` (same base_path, token_provider, scope
    /// api_keys, user-agent) and swap only the reqwest client, so the
    /// session/finalize calls carry the identical auth + headers.
    ///
    /// `progress` is the SDK [`UploadProgress`] callback, invoked with
    /// cumulative `(bytes_done, total)` as bytes flow; the caller drives a
    /// progress bar from it.
    ///
    /// `content_type` is recorded with the upload and is what the managed-table
    /// load resolves the file's format from, so it must describe the bytes —
    /// see [`content_type_for_path`], which callers use to derive it from the
    /// name the user gave (not from `path`, which may be a staged temp file).
    pub fn upload(
        &self,
        path: &Path,
        content_type: &str,
        progress: UploadProgress,
    ) -> Result<String, ApiError> {
        let mut cfg = self.client.configuration().clone();
        cfg.client = upload_reqwest_client();
        let upload_client = Client::from_configuration(cfg);

        let opts = UploadOptions {
            content_type: Some(content_type.to_string()),
            progress: Some(progress),
            max_concurrency: Some(upload_concurrency()),
            ..UploadOptions::default()
        };
        let resp = rt()
            .block_on(upload_client.upload_file(path, opts))
            .map_err(ApiError::from_upload_error)?;
        Ok(resp.upload_id)
    }

    /// Issue an authenticated `GET {base}/v1{path}` through the SDK
    /// `Configuration` and deserialize the JSON body into a CLI-owned type.
    ///
    /// Used where the generated SDK model is lossy (drops fields the CLI
    /// displays) so the seam still owns auth/transport — same reqwest client,
    /// bearer via the `token_provider`, and `X-Workspace-Id` header as every
    /// other SDK call — while the CLI keeps its own typed deserialization. The
    /// `connections_new`-style "keep untyped parsing when the SDK model omits
    /// fields" escape hatch, applied here for `GET /results`.
    ///
    /// `query` is appended verbatim as `(name, value)` pairs (already filtered
    /// to present values by the caller).
    pub fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<T, ApiError> {
        let cfg = self.client.configuration();
        let url = format!("{}/v1{path}", cfg.base_path);
        let database_id = self.database_id.clone();
        rt().block_on(async move {
            let mut req = cfg.client.request(reqwest::Method::GET, &url);
            if !query.is_empty() {
                req = req.query(query);
            }
            req = apply_seam_headers(req, cfg, database_id.as_deref()).await;

            let resp = req
                .send()
                .await
                .map_err(|e| ApiError::Transport(format!("error connecting to API: {e}")))?;
            let status = resp.status();
            let body = resp
                .text()
                .await
                .map_err(|e| ApiError::Transport(format!("error connecting to API: {e}")))?;
            if !status.is_success() {
                return Err(ApiError::Status { status, body });
            }
            serde_json::from_str(&body)
                .map_err(|e| ApiError::Transport(format!("error parsing response: {e}")))
        })
    }

    /// Issue an authenticated `POST {base}/v1{path}` with a JSON body through
    /// the SDK `Configuration`, returning the raw status + body text.
    ///
    /// The seam's POST counterpart to [`get_json`](Self::get_json): used where
    /// the generated SDK response model is an untagged enum whose variant
    /// selection could differ from the CLI's hand-rolled field-probing
    /// (`/refresh`), so the CLI keeps parsing the raw JSON itself while the seam
    /// still owns auth/transport (same reqwest client, bearer, `X-Workspace-Id`).
    pub fn post_raw(
        &self,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<(reqwest::StatusCode, String), ApiError> {
        self.post_raw_with_headers(path, body)
            .map(|(status, _, body)| (status, body))
    }

    /// [`post_raw`](Self::post_raw) that also returns the response headers.
    ///
    /// For callers that act on a header as well as the status — the load
    /// endpoint's `Retry-After` on a `RESOURCE_LOCKED` 409 is the one in use.
    pub fn post_raw_with_headers(
        &self,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<(reqwest::StatusCode, reqwest::header::HeaderMap, String), ApiError> {
        let cfg = self.client.configuration();
        let url = format!("{}/v1{path}", cfg.base_path);
        let database_id = self.database_id.clone();
        rt().block_on(async move {
            let mut req = cfg.client.request(reqwest::Method::POST, &url).json(body);
            req = apply_seam_headers(req, cfg, database_id.as_deref()).await;

            let resp = req
                .send()
                .await
                .map_err(|e| ApiError::Transport(format!("error connecting to API: {e}")))?;
            let status = resp.status();
            let headers = resp.headers().clone();
            let body = resp
                .text()
                .await
                .map_err(|e| ApiError::Transport(format!("error connecting to API: {e}")))?;
            Ok((status, headers, body))
        })
    }

    /// Issue an authenticated `DELETE {base}/v1{path}` through the SDK
    /// `Configuration`, returning the raw status + body text.
    ///
    /// The seam's DELETE counterpart to [`post_raw`](Self::post_raw): used by
    /// `databases.rs`, where a delete's response body feeds the same CLI-side
    /// `(status, body)` control flow the raw calls used, so non-success is
    /// returned as `Ok((status, body))` rather than an error and the caller
    /// renders the server's own message.
    pub fn delete_raw(&self, path: &str) -> Result<(reqwest::StatusCode, String), ApiError> {
        let cfg = self.client.configuration();
        let url = format!("{}/v1{path}", cfg.base_path);
        let database_id = self.database_id.clone();
        rt().block_on(async move {
            let mut req = cfg.client.request(reqwest::Method::DELETE, &url);
            req = apply_seam_headers(req, cfg, database_id.as_deref()).await;

            let resp = req
                .send()
                .await
                .map_err(|e| ApiError::Transport(format!("error connecting to API: {e}")))?;
            let status = resp.status();
            let body = resp
                .text()
                .await
                .map_err(|e| ApiError::Transport(format!("error connecting to API: {e}")))?;
            Ok((status, body))
        })
    }

    /// Issue an authenticated request to `{base}/v1{path}` through the SDK
    /// `Configuration`, returning the raw status, headers and body text.
    ///
    /// The seam's general form, for callers that read the body as untyped JSON
    /// on every method (so a status or field a newer server adds is shown
    /// rather than failing a closed SDK enum) and that act on a header as well
    /// as the status. Non-success is returned as `Ok`, so the caller decides
    /// what each status means. `timeout` bounds this one request below the
    /// client's own; `None` keeps the client's.
    pub fn send_raw(
        &self,
        method: reqwest::Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<&serde_json::Value>,
        timeout: Option<std::time::Duration>,
    ) -> Result<(reqwest::StatusCode, reqwest::header::HeaderMap, String), ApiError> {
        let cfg = self.client.configuration();
        let url = format!("{}/v1{path}", cfg.base_path);
        let database_id = self.database_id.clone();
        rt().block_on(async move {
            let mut req = cfg.client.request(method, &url);
            if !query.is_empty() {
                req = req.query(query);
            }
            if let Some(body) = body {
                req = req.json(body);
            }
            if let Some(timeout) = timeout {
                req = req.timeout(timeout);
            }
            req = apply_seam_headers(req, cfg, database_id.as_deref()).await;

            let resp = req
                .send()
                .await
                .map_err(|e| ApiError::Transport(format!("error connecting to API: {e}")))?;
            let status = resp.status();
            let headers = resp.headers().clone();
            let body = resp
                .text()
                .await
                .map_err(|e| ApiError::Transport(format!("error connecting to API: {e}")))?;
            Ok((status, headers, body))
        })
    }

    /// Open a persisted result once it is ready, waiting if it is still being
    /// written.
    ///
    /// A result becomes fetchable only after the server finishes draining the
    /// query to storage, so a large result is routinely still `processing` when
    /// the response that named it arrives. Fetching once and giving up would
    /// hand back the bounded preview and call it a day, which is data loss
    /// wearing an exit code — so this polls, honouring the server's
    /// `Retry-After` where it sends one.
    ///
    /// `ArrowError::NotReady` is matched as a typed variant here rather than
    /// after [`ApiError::from_arrow`] has collapsed it into a message, so the
    /// retry decision never depends on error text.
    ///
    /// Returns the last not-ready state as an error once `deadline` passes; the
    /// caller decides whether it has something to fall back on.
    pub fn open_result_arrow_when_ready(
        &self,
        id: &str,
        limit: Option<i64>,
        deadline: std::time::Duration,
    ) -> Result<hotdata::ArrowResultStream, ApiError> {
        let database_id = self.require_database();
        let start = std::time::Instant::now();
        let mut waiting: Option<indicatif::ProgressBar> = None;

        let outcome = loop {
            match rt().block_on(self.client.open_result_arrow(id, database_id, None, limit)) {
                Ok(stream) => break Ok(stream),
                Err(hotdata::ArrowError::NotReady { retry_after, .. }) => {
                    let elapsed = start.elapsed();
                    if elapsed >= deadline {
                        break Err(ApiError::Transport(format!(
                            "result {id} was still being written after {}s; \
                             retrieve it later with `hotdata databases results get {id}`",
                            deadline.as_secs()
                        )));
                    }
                    // The wait is visible: a large result can take a while to
                    // finish writing, and a silent pause reads as a hang.
                    if waiting.is_none() {
                        waiting = Some(crate::util::spinner("waiting for the full result..."));
                    }
                    // Honour the server's hint, but keep the poll responsive:
                    // a generous `Retry-After` should not outlast the deadline.
                    let hint = retry_after
                        .map(std::time::Duration::from_secs)
                        .unwrap_or(RESULT_POLL_INTERVAL)
                        .clamp(RESULT_POLL_INTERVAL, RESULT_POLL_MAX_INTERVAL);
                    std::thread::sleep(hint.min(deadline - elapsed));
                }
                Err(e) => break Err(ApiError::from_arrow(e)),
            }
        };

        if let Some(pb) = waiting {
            pb.finish_and_clear();
        }
        outcome
    }

    /// Pull the next batch from a stream opened by
    /// [`open_result_arrow`](Self::open_result_arrow).
    ///
    /// Kept on `Api` rather than exposed as a raw async call so the renderer
    /// stays synchronous and every `block_on` in the CLI goes through one seam.
    pub fn next_result_batch(
        &self,
        stream: &mut hotdata::ArrowResultStream,
    ) -> Result<Option<arrow::array::RecordBatch>, ApiError> {
        rt().block_on(stream.next_batch())
            .map_err(ApiError::from_arrow)
    }

    /// Drain a result stream on the runtime, handing batches back through a
    /// bounded queue.
    ///
    /// Rendering a batch takes far longer than reading one, so a caller that
    /// decodes and reads on the same thread leaves the socket idle for most of
    /// the transfer. Over a WAN link that is a slow consumer: throughput
    /// collapses against the receive window, and a connection held open for
    /// minutes is one an intermediary is entitled to drop — measured at 20M
    /// rows as a 7x slowdown ending in `error decoding response body`.
    ///
    /// Reading on the runtime while the caller renders keeps the socket drained
    /// at full speed. `QUEUE_DEPTH` is what keeps that from being the buffering
    /// this all exists to avoid: the reader waits once the queue is full, so
    /// resident batches are bounded by the queue rather than by the result.
    ///
    /// The stream ends with an explicit [`BatchMessage::Done`]. A closed queue
    /// without one means the reader stopped without finishing — a panic inside
    /// decoding, which `spawn` swallows into a dropped `JoinHandle` — and the
    /// consumer reports that rather than reading it as the end of the result.
    pub fn stream_result_batches(
        &self,
        mut stream: hotdata::ArrowResultStream,
    ) -> tokio::sync::mpsc::Receiver<BatchMessage> {
        /// Batches held between the reader and the renderer. Enough to cover a
        /// render while the next reads, small enough that peak memory stays a
        /// handful of batches.
        const QUEUE_DEPTH: usize = 4;

        // A tokio channel, not `std::sync::mpsc`: the reader is async and its
        // send must yield when the queue is full, not block a runtime worker.
        let (tx, rx) = tokio::sync::mpsc::channel(QUEUE_DEPTH);
        rt().spawn(async move {
            loop {
                match stream.next_batch().await {
                    Ok(Some(batch)) => {
                        // A send error means the renderer is gone — it failed,
                        // or stopped early. Stop reading rather than draining
                        // the rest of the result into a dropped queue.
                        if tx.send(BatchMessage::Batch(batch)).await.is_err() {
                            return;
                        }
                    }
                    // Say so, rather than letting the dropped sender say it: a
                    // closed queue alone cannot be told apart from this task
                    // dying mid-decode.
                    Ok(None) => {
                        let _ = tx.send(BatchMessage::Done).await;
                        return;
                    }
                    Err(e) => {
                        let _ = tx.send(BatchMessage::Failed(ApiError::from_arrow(e))).await;
                        return;
                    }
                }
            }
        });
        rx
    }

    // --- Sample migrated call (workspace.rs uses this) -----------------------

    /// List workspaces visible to the authenticated principal.
    pub fn list_workspaces(
        &self,
        organization_public_id: Option<&str>,
    ) -> Result<hotdata::models::ListWorkspacesResponse, ApiError> {
        block(self.client.workspaces().list(organization_public_id))
    }
}

/// The workspace this process's scoped [`Api`] targets, recorded by
/// [`Api::new`] so [`ApiError::print`] — which has no `Api` in hand — can name
/// it when explaining a gateway-level 404.
static SCOPED_WORKSPACE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn record_scoped_workspace(ws: &str) {
    if let Ok(mut slot) = SCOPED_WORKSPACE.lock() {
        *slot = Some(ws.to_string());
    }
}

fn scoped_workspace() -> Option<String> {
    SCOPED_WORKSPACE.lock().ok().and_then(|s| s.clone())
}

/// True for the KEDA HTTP interceptor's "no route" response: a 404 whose body
/// is exactly the plain-text `Not Found` (`http.StatusText(404)`). RuntimeDB
/// and the control plane always answer with a JSON envelope, so this shape
/// means the request never reached a workspace backend — typically because the
/// workspace's route has not been created yet (still provisioning).
pub(crate) fn is_route_not_found(status: reqwest::StatusCode, body: &str) -> bool {
    status == reqwest::StatusCode::NOT_FOUND && body.trim() == "Not Found"
}

/// Look up `workspace_id`'s `provision_status` on the control plane (which is
/// never cold and is not routed through the interceptor). `None` on any
/// failure — the caller falls back to a generic explanation.
fn probe_provision_status(workspace_id: &str) -> Option<String> {
    // `block` drives the shared runtime; never nest it inside a running one.
    if tokio::runtime::Handle::try_current().is_ok() {
        return None;
    }
    let api = Api::new(None);
    let resp = api.list_workspaces(None).ok()?;
    resp.workspaces
        .iter()
        .find(|w| w.public_id == workspace_id)
        .map(|w| w.provision_status.clone())
}

/// The message for a gateway "no route" 404 on `workspace_id`, given its
/// control-plane `provision_status` (`None` when it couldn't be determined).
/// Pure so the wording is unit-testable.
pub(crate) fn route_not_found_message(
    workspace_id: &str,
    provision_status: Option<&str>,
) -> String {
    match provision_status {
        Some("failed") => format!(
            "workspace {workspace_id} failed to provision (provision_status: failed); \
             it cannot serve requests. Check 'hotdata workspaces list' or contact support."
        ),
        Some(s) if s != "success" => format!(
            "workspace {workspace_id} is still provisioning (provision_status: {s}); \
             try again in a minute — check progress with 'hotdata workspaces list'."
        ),
        _ => format!(
            "Not Found (the gateway has no route for workspace {workspace_id}; if it was \
             just created it may still be starting — check 'hotdata workspaces list')"
        ),
    }
}

/// What the server said, as one line a person can read.
///
/// An error envelope (`{"error":{"message":…}}`, and the other shapes
/// `util::api_error` knows) renders as the sentence inside it; a bodyless
/// response says so instead of printing a blank. This is the one place that
/// unwrapping lives — both `ApiError::message` (inline) and
/// `format_fail_message` (fatal) build on it.
fn server_explanation(status: reqwest::StatusCode, body: &str) -> String {
    if body.trim().is_empty() {
        format!("HTTP {status} (empty response body)")
    } else {
        util::api_error(body.to_string())
    }
}

/// Decide what error text to print for a failed response. Pure function so the
/// re-auth-hint heuristic is unit-testable without HTTP or `exit`.
///
/// The server's own explanation is never discarded: hints (token-scope, re-auth)
/// are *appended* to it. The re-auth hint fires only on 401/403 — the statuses
/// where a broken credential is a plausible cause. It used to fire on any 4xx
/// and *replace* the body, which masked real errors: a 400 planning error
/// ("Invalid function 'st_quadkey'") printed as "API key is invalid" whenever
/// the stored-profile probe failed — even though the request itself (e.g. via
/// `--api-key`) had authenticated fine and reached the engine.
pub fn format_fail_message(
    status: reqwest::StatusCode,
    body: &str,
    auth_status: Option<&credentials::AuthStatus>,
) -> String {
    // Base: the server's own explanation, or the status line when there is
    // none. Shared with `ApiError::message` so the inline and the fatal
    // rendering of one response never drift apart.
    let mut msg = server_explanation(status, body);
    if body.trim().is_empty() {
        msg = format!("error: {msg}");
    }
    // A 403 ACCESS_DENIED is the allow-list guard rejecting an operation the
    // credential can't perform — typically a database API token (which is
    // limited to create/query/upload) hitting a workspace-level endpoint. Keep
    // the server's explanation and add an actionable hint about token scope.
    if status == reqwest::StatusCode::FORBIDDEN && util::is_access_denied(body) {
        msg = format!(
            "{msg}\nIf you're using a database API token, it can only create databases, run \
             queries, and upload data — other operations need a standard API key (run \
             'hotdata auth login')."
        );
    }
    // Auth-plausible statuses only: when the credential probe says the stored
    // credential is broken, append the re-auth hint after the server's message.
    if matches!(
        status,
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
    ) && matches!(auth_status, Some(credentials::AuthStatus::Invalid(_)))
    {
        msg = format!("{msg}\nAPI key is invalid - run 'hotdata auth login' to re-authenticate.");
    }
    msg
}

#[cfg(test)]
mod tests {
    use super::*;
    use credentials::AuthStatus;

    /// An inline warning is read by a person, so the envelope must be gone.
    /// `create --attach` used to print `409 Conflict: {"error":{"message":…}}`.
    #[test]
    fn api_error_message_unwraps_the_error_envelope() {
        let err = ApiError::Status {
            status: reqwest::StatusCode::CONFLICT,
            body: r#"{"error":{"message":"this catalog is scoped to another database and cannot be attached here","code":"CONFLICT"}}"#.to_string(),
        };
        assert_eq!(
            err.message(),
            "409 Conflict: this catalog is scoped to another database and cannot be attached here"
        );
    }

    /// A bodyless response names the status instead of printing a blank, and
    /// says the same thing the fatal path says (minus its `error:` prefix).
    #[test]
    fn api_error_message_and_fail_message_agree_on_an_empty_body() {
        let status = reqwest::StatusCode::BAD_GATEWAY;
        let err = ApiError::Status {
            status,
            body: String::new(),
        };
        assert_eq!(
            err.message(),
            "502 Bad Gateway: HTTP 502 Bad Gateway (empty response body)"
        );
        assert_eq!(
            format_fail_message(status, "", None),
            "error: HTTP 502 Bad Gateway (empty response body)"
        );
    }

    #[test]
    fn api_error_message_formats_status_and_transport() {
        let status = ApiError::Status {
            status: reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            body: "boom".to_string(),
        };
        let m = status.message();
        assert!(m.contains("500"), "{m}");
        assert!(m.contains("boom"), "{m}");

        let transport = ApiError::Transport("error connecting to API: refused".to_string());
        assert_eq!(transport.message(), "error connecting to API: refused");
    }

    // --- format_fail_message: ported verbatim from api.rs (9 cases) ----------

    // --- support#26: gateway "no route" 404 while a workspace provisions ----

    #[test]
    fn route_not_found_detects_only_the_interceptor_plain_text_404() {
        let nf = reqwest::StatusCode::NOT_FOUND;
        assert!(is_route_not_found(nf, "Not Found"));
        assert!(is_route_not_found(nf, "Not Found\n"));
        // A JSON 404 from runtimedb/control plane is a real "not found".
        assert!(!is_route_not_found(
            nf,
            r#"{"error":"workspace_not_found"}"#
        ));
        assert!(!is_route_not_found(nf, ""));
        assert!(!is_route_not_found(
            reqwest::StatusCode::BAD_GATEWAY,
            "Not Found"
        ));
    }

    #[test]
    fn route_not_found_message_says_still_provisioning() {
        let msg = route_not_found_message("ws_new", Some("running"));
        assert!(msg.contains("ws_new"), "{msg}");
        assert!(msg.contains("still provisioning"), "{msg}");
        assert!(msg.contains("running"), "{msg}");
        assert!(msg.contains("hotdata workspaces list"), "{msg}");
        let pending = route_not_found_message("ws_new", Some("pending"));
        assert!(pending.contains("still provisioning"), "{pending}");
    }

    #[test]
    fn route_not_found_message_reports_failed_provisioning() {
        let msg = route_not_found_message("ws_bad", Some("failed"));
        assert!(msg.contains("failed to provision"), "{msg}");
        assert!(!msg.contains("still provisioning"), "{msg}");
    }

    #[test]
    fn route_not_found_message_never_bare_when_ready_or_unknown() {
        for status in [Some("success"), None] {
            let msg = route_not_found_message("ws_ok", status);
            assert_ne!(msg.trim(), "Not Found");
            assert!(msg.contains("no route for workspace ws_ok"), "{msg}");
            assert!(!msg.contains("still provisioning"), "{msg}");
        }
    }

    #[test]
    fn format_fail_message_401_with_invalid_key_shows_reauth_hint() {
        let msg = format_fail_message(
            reqwest::StatusCode::UNAUTHORIZED,
            "",
            Some(&AuthStatus::Invalid(401)),
        );
        assert!(msg.contains("API key is invalid"));
        assert!(msg.contains("hotdata auth login"));
    }

    #[test]
    fn format_fail_message_404_never_gets_reauth_hint() {
        // A 404 means the request *authenticated* and the resource wasn't
        // found — a stale stored-profile probe must not repaint it as an auth
        // problem. (Formerly asserted the opposite; that behavior masked real
        // errors.)
        let msg = format_fail_message(
            reqwest::StatusCode::NOT_FOUND,
            "",
            Some(&AuthStatus::Invalid(401)),
        );
        assert!(!msg.contains("API key is invalid"), "got: {msg}");
        assert!(msg.contains("404"), "got: {msg}");
    }

    #[test]
    fn format_fail_message_400_planning_error_not_masked_by_stale_probe() {
        // Regression: 2026-08-22 prod incident. A query using a valid
        // `--api-key` reached the engine and got a 400 planning error, but the
        // stored-profile probe (checking a *different*, expired credential)
        // returned Invalid — and the CLI printed "API key is invalid" instead
        // of the server's message, for every unknown-function query.
        let body =
            r#"{"error":{"message":"Error during planning: Invalid function 'st_quadkey'."}}"#;
        let msg = format_fail_message(
            reqwest::StatusCode::BAD_REQUEST,
            body,
            Some(&AuthStatus::Invalid(401)),
        );
        assert!(msg.contains("Invalid function 'st_quadkey'"), "got: {msg}");
        assert!(!msg.contains("API key is invalid"), "got: {msg}");
    }

    #[test]
    fn format_fail_message_404_with_valid_key_shows_real_error() {
        let body = r#"{"error":{"message":"Query run 'qrun_notreal' not found"}}"#;
        let msg = format_fail_message(
            reqwest::StatusCode::NOT_FOUND,
            body,
            Some(&AuthStatus::Authenticated),
        );
        assert!(!msg.contains("API key is invalid"));
        assert!(msg.contains("Query run 'qrun_notreal' not found"));
    }

    #[test]
    fn format_fail_message_400_with_valid_key_shows_real_error() {
        let body = r#"{"error":{"message":"invalid_sql"}}"#;
        let msg = format_fail_message(
            reqwest::StatusCode::BAD_REQUEST,
            body,
            Some(&AuthStatus::Authenticated),
        );
        assert_eq!(msg, "invalid_sql");
    }

    #[test]
    fn format_fail_message_5xx_never_shows_reauth_hint() {
        let msg = format_fail_message(
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            "server exploded",
            None,
        );
        assert!(!msg.contains("API key is invalid"));
        assert_eq!(msg, "server exploded");
    }

    #[test]
    fn format_fail_message_empty_body_surfaces_status() {
        // An empty response body used to fall through to a blank message
        // (an error line that was only ANSI color codes). The HTTP status is
        // the only signal available, so it must appear.
        let msg = format_fail_message(reqwest::StatusCode::BAD_GATEWAY, "", None);
        assert_eq!(msg, "error: HTTP 502 Bad Gateway (empty response body)");

        let msg = format_fail_message(reqwest::StatusCode::SERVICE_UNAVAILABLE, " \n", None);
        assert!(msg.contains("503"), "got: {msg}");
    }

    #[test]
    fn format_fail_message_4xx_connection_error_on_probe_falls_through() {
        let body = r#"{"error":{"message":"forbidden"}}"#;
        let msg = format_fail_message(
            reqwest::StatusCode::FORBIDDEN,
            body,
            Some(&AuthStatus::ConnectionError("tcp reset".to_string())),
        );
        assert!(!msg.contains("API key is invalid"));
        assert_eq!(msg, "forbidden");
    }

    #[test]
    fn format_fail_message_403_access_denied_adds_database_token_hint() {
        // The runtimedb allow-list guard returns this for a database API token
        // calling a non-allowed endpoint.
        let body = r#"{"error":{"code":"ACCESS_DENIED","message":"This credential is limited to creating databases, querying, uploading data, and creating schemas/tables"}}"#;
        let msg = format_fail_message(
            reqwest::StatusCode::FORBIDDEN,
            body,
            Some(&AuthStatus::Authenticated),
        );
        // Keeps the server's explanation...
        assert!(msg.contains("This credential is limited"), "got: {msg}");
        // ...and adds an actionable CLI hint.
        assert!(
            msg.to_lowercase().contains("database api token"),
            "got: {msg}"
        );
        assert!(msg.contains("hotdata auth login"), "got: {msg}");
    }

    #[test]
    fn format_fail_message_403_non_access_denied_has_no_db_token_hint() {
        let body = r#"{"error":{"message":"forbidden for another reason"}}"#;
        let msg = format_fail_message(
            reqwest::StatusCode::FORBIDDEN,
            body,
            Some(&AuthStatus::Authenticated),
        );
        assert!(
            !msg.to_lowercase().contains("database api token"),
            "got: {msg}"
        );
        assert_eq!(msg, "forbidden for another reason");
    }

    #[test]
    fn format_fail_message_403_access_denied_invalid_key_appends_reauth() {
        // A genuinely broken credential still gets the re-auth hint — appended
        // after the server's explanation, which is never discarded.
        let body = r#"{"error":{"code":"ACCESS_DENIED","message":"x"}}"#;
        let msg = format_fail_message(
            reqwest::StatusCode::FORBIDDEN,
            body,
            Some(&AuthStatus::Invalid(403)),
        );
        assert!(msg.contains("API key is invalid"), "got: {msg}");
        assert!(msg.contains('x'), "server message must be kept: {msg}");
    }

    #[test]
    fn format_fail_message_4xx_no_probe_result_falls_through() {
        let body = "plain body";
        let msg = format_fail_message(reqwest::StatusCode::NOT_FOUND, body, None);
        assert!(!msg.contains("API key is invalid"));
        assert_eq!(msg, "plain body");
    }

    #[test]
    fn format_fail_message_4xx_authenticated_probe_shows_server_message() {
        let body = r#"{"error":{"message":"workspace_not_found"}}"#;
        let msg = format_fail_message(
            reqwest::StatusCode::NOT_FOUND,
            body,
            Some(&AuthStatus::Authenticated),
        );
        assert_eq!(msg, "workspace_not_found");
    }

    #[test]
    fn format_fail_message_403_with_valid_key_shows_real_error() {
        let body = r#"{"error":"connection_not_found"}"#;
        let msg = format_fail_message(
            reqwest::StatusCode::FORBIDDEN,
            body,
            Some(&AuthStatus::Authenticated),
        );
        assert!(!msg.contains("API key is invalid"));
    }

    // --- error mapping -------------------------------------------------------

    #[test]
    fn from_sdk_maps_response_error_to_status() {
        let err: Error<()> = Error::ResponseError(ResponseContent {
            status: reqwest::StatusCode::NOT_FOUND,
            content: "missing".to_string(),
            entity: None,
        });
        match ApiError::from_sdk(err) {
            ApiError::Status { status, body } => {
                assert_eq!(status, reqwest::StatusCode::NOT_FOUND);
                assert_eq!(body, "missing");
            }
            other => panic!("expected Status, got {other:?}"),
        }
    }

    #[test]
    fn none_if_404_swallows_404_only() {
        let v404: Result<i32, ApiError> = Err(ApiError::Status {
            status: reqwest::StatusCode::NOT_FOUND,
            body: String::new(),
        });
        assert_eq!(none_if_404(v404).unwrap(), None);

        let ok: Result<i32, ApiError> = Ok(7);
        assert_eq!(none_if_404(ok).unwrap(), Some(7));

        let v500: Result<i32, ApiError> = Err(ApiError::Status {
            status: reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            body: "boom".into(),
        });
        assert!(none_if_404(v500).is_err());
    }

    // --- runtime sanity ------------------------------------------------------

    #[test]
    fn shared_runtime_runs_a_future() {
        let n = rt().block_on(async { 21 + 21 });
        assert_eq!(n, 42);
    }

    // --- wrapper: workspace-id header + concurrent block_on ------------------

    const WS_BODY: &str = r#"{"ok":true,"workspaces":[]}"#;

    #[test]
    fn list_workspaces_succeeds_with_bearer() {
        let mut server = mockito::Server::new();
        let m = server
            .mock("GET", "/v1/workspaces")
            .match_header("Authorization", "Bearer test-jwt")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(WS_BODY)
            .create();

        let api = Api::test_new(&server.url(), "test-jwt", None);
        let resp = api.list_workspaces(None).expect("list should succeed");
        assert!(resp.ok);
        m.assert();
    }

    #[test]
    fn workspace_id_header_is_installed_on_scoped_calls() {
        // Regression for the old api.rs:598 header assertion. A workspace-scoped
        // generated-client call (here `jobs().list`) carries the X-Workspace-Id
        // api_key; assert it reaches the wire. The mock matches on the header, so
        // `m.assert()` failing means the header never left the client.
        let mut server = mockito::Server::new();
        let m = server
            .mock("GET", "/v1/jobs")
            .match_header("Authorization", "Bearer test-jwt")
            .match_header("X-Workspace-Id", "ws-1")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"jobs":[]}"#)
            .create();

        let api = Api::test_new(&server.url(), "test-jwt", Some("ws-1"));
        let _ = block(api.client.jobs().list(None, None, None, None));
        m.assert();
    }

    #[test]
    fn error_response_maps_to_status() {
        let mut server = mockito::Server::new();
        let _m = server
            .mock("GET", "/v1/workspaces")
            .with_status(500)
            .with_body("boom")
            .create();

        let api = Api::test_new(&server.url(), "test-jwt", None);
        match api.list_workspaces(None).unwrap_err() {
            ApiError::Status { status, body } => {
                assert_eq!(status, reqwest::StatusCode::INTERNAL_SERVER_ERROR);
                assert!(body.contains("boom"));
            }
            other => panic!("expected Status, got {other:?}"),
        }
    }

    #[test]
    fn traceparent_is_valid_w3c_and_carries_the_trace_id() {
        let tp = traceparent();
        let parts: Vec<&str> = tp.split('-').collect();
        assert_eq!(parts.len(), 4);
        assert_eq!(parts[0], "00");
        assert_eq!(parts[1], trace_id());
        assert_eq!(parts[1].len(), 32);
        assert_eq!(parts[2].len(), 16);
        assert!(
            parts[1..3]
                .iter()
                .all(|p| p.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')))
        );
        assert_eq!(parts[3], "01");
    }

    #[test]
    fn trace_hint_is_for_5xx_only() {
        let hint = server_error_trace_hint(reqwest::StatusCode::INTERNAL_SERVER_ERROR)
            .expect("a 5xx gets a trace hint");
        assert!(hint.contains(trace_id()));
        assert!(server_error_trace_hint(reqwest::StatusCode::BAD_REQUEST).is_none());
        assert!(server_error_trace_hint(reqwest::StatusCode::NOT_FOUND).is_none());
    }

    /// The header must be on the wire for generated SDK ops, which the seam's
    /// own header helper never touches.
    #[test]
    fn sdk_ops_send_the_traceparent_header() {
        let mut server = mockito::Server::new();
        let m = server
            .mock("GET", "/v1/workspaces")
            .match_header(
                "traceparent",
                mockito::Matcher::Regex(format!("^00-{}-[0-9a-f]{{16}}-01$", trace_id())),
            )
            .with_status(500)
            .with_body("boom")
            .create();

        let api = Api::test_new(&server.url(), "test-jwt", None);
        let _ = api.list_workspaces(None);
        m.assert();
    }

    #[test]
    fn concurrent_block_on_from_rayon_workers() {
        use rayon::prelude::*;

        // Mirror indexes.rs: clone the Send+Sync+Clone Api into a rayon
        // par_iter and call a wrapper method from many worker threads. The
        // shared multi-thread runtime must tolerate concurrent block_on with
        // no panic ("cannot start a runtime within a runtime") or deadlock.
        let mut server = mockito::Server::new();
        let _m = server
            .mock("GET", "/v1/workspaces")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(WS_BODY)
            .expect_at_least(8)
            .create();

        let api = Api::test_new(&server.url(), "test-jwt", None);
        let results: Vec<bool> = (0..8)
            .into_par_iter()
            .map(|_| {
                let api = api.clone();
                api.list_workspaces(None).map(|r| r.ok).unwrap_or(false)
            })
            .collect();

        assert_eq!(results.len(), 8);
        assert!(results.iter().all(|ok| *ok), "every worker must succeed");
    }

    #[test]
    fn get_json_sends_bearer_workspace_and_query_then_deserializes() {
        // The seam's untyped escape hatch (used by results.rs): carry the
        // bearer + X-Workspace-Id like every SDK call, append query pairs, hit
        // /v1<path>, and deserialize into a caller-owned type that keeps fields
        // the generated SDK model would drop.
        #[derive(serde::Deserialize)]
        struct Probe {
            value: u32,
        }

        let mut server = mockito::Server::new();
        let m = server
            .mock("GET", "/v1/results")
            .match_header("Authorization", "Bearer test-jwt")
            .match_header("X-Workspace-Id", "ws-1")
            .match_query(mockito::Matcher::AllOf(vec![
                mockito::Matcher::UrlEncoded("limit".into(), "10".into()),
                mockito::Matcher::UrlEncoded("offset".into(), "5".into()),
            ]))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"value":42}"#)
            .create();

        let api = Api::test_new(&server.url(), "test-jwt", Some("ws-1"));
        let probe: Probe = api
            .get_json(
                "/results",
                &[("limit", "10".to_string()), ("offset", "5".to_string())],
            )
            .expect("get_json should succeed");
        assert_eq!(probe.value, 42);
        m.assert();
    }

    #[test]
    fn get_json_maps_error_status() {
        #[derive(serde::Deserialize, Debug)]
        struct Probe {
            #[allow(dead_code)]
            value: u32,
        }
        let mut server = mockito::Server::new();
        let _m = server
            .mock("GET", "/v1/results")
            .with_status(404)
            .with_body("missing")
            .create();

        let api = Api::test_new(&server.url(), "test-jwt", None);
        match api.get_json::<Probe>("/results", &[]).unwrap_err() {
            ApiError::Status { status, body } => {
                assert_eq!(status, reqwest::StatusCode::NOT_FOUND);
                assert!(body.contains("missing"));
            }
            other => panic!("expected Status, got {other:?}"),
        }
    }

    #[test]
    fn post_raw_sends_bearer_workspace_and_body_then_returns_status() {
        // The seam's POST escape hatch (used by connections.rs refresh/create):
        // carry the bearer + X-Workspace-Id like every SDK call, send the JSON
        // body, and return the raw status + body for caller-side parsing.
        let mut server = mockito::Server::new();
        let m = server
            .mock("POST", "/v1/refresh")
            .match_header("Authorization", "Bearer test-jwt")
            .match_header("X-Workspace-Id", "ws-1")
            .match_body(mockito::Matcher::PartialJsonString(
                r#"{"connection_id":"conn_1","data":true}"#.into(),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"rows_synced":7}"#)
            .create();

        let api = Api::test_new(&server.url(), "test-jwt", Some("ws-1"));
        let body = serde_json::json!({"connection_id": "conn_1", "data": true});
        let (status, text) = api
            .post_raw("/refresh", &body)
            .expect("post_raw should succeed");
        assert_eq!(status, reqwest::StatusCode::OK);
        assert!(text.contains("rows_synced"));
        m.assert();
    }

    #[test]
    fn post_raw_returns_error_status_without_mapping_to_err() {
        // Non-success is returned as Ok((status, body)) so the caller reproduces
        // the old `(status, body)` raw-post control flow verbatim.
        let mut server = mockito::Server::new();
        let _m = server
            .mock("POST", "/v1/refresh")
            .with_status(400)
            .with_body("bad request")
            .create();

        let api = Api::test_new(&server.url(), "test-jwt", None);
        let (status, text) = api
            .post_raw("/refresh", &serde_json::json!({}))
            .expect("post_raw returns Ok even on non-2xx");
        assert_eq!(status, reqwest::StatusCode::BAD_REQUEST);
        assert_eq!(text, "bad request");
    }

    #[test]
    fn open_result_arrow_decodes_and_forwards_headers() {
        use arrow::array::{Int64Array, RecordBatch, StringArray};
        use arrow::datatypes::{DataType, Field, Schema};
        use arrow::ipc::writer::StreamWriter;

        // Build a small Arrow IPC stream the mock server can hand back.
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("name", DataType::Utf8, false),
        ]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Int64Array::from(vec![1, 2, 3])),
                Arc::new(StringArray::from(vec!["a", "b", "c"])),
            ],
        )
        .unwrap();
        let mut ipc: Vec<u8> = Vec::new();
        {
            let mut writer = StreamWriter::try_new(&mut ipc, &schema).unwrap();
            writer.write(&batch).unwrap();
            writer.finish().unwrap();
        }

        // The streaming opener carries the bearer + X-Workspace-Id like every
        // SDK call and negotiates Arrow via ?format=arrow + Accept, the same as
        // the buffered fetch it replaced.
        let mut server = mockito::Server::new();
        let m = server
            .mock("GET", "/v1/results/res_1")
            .match_query(mockito::Matcher::UrlEncoded(
                "format".into(),
                "arrow".into(),
            ))
            .match_header("Authorization", "Bearer test-jwt")
            .match_header("X-Workspace-Id", "ws-1")
            .match_header("X-Database-Id", "db-1")
            .match_header("Accept", "application/vnd.apache.arrow.stream")
            .with_status(200)
            .with_header("content-type", "application/vnd.apache.arrow.stream")
            .with_body(ipc)
            .create();

        let api = Api::test_new_scoped(&server.url(), "test-jwt", Some("ws-1"), Some("db-1"));
        let mut stream = api
            .open_result_arrow_when_ready("res_1", None, Duration::from_secs(30))
            .expect("open_result_arrow should succeed");

        // The schema is known before any batch is pulled.
        let schema = stream.schema();
        assert_eq!(schema.fields().len(), 2);
        assert_eq!(schema.field(0).name(), "id");
        assert_eq!(schema.field(1).name(), "name");

        let mut rows = 0;
        while let Some(batch) = api
            .next_result_batch(&mut stream)
            .expect("batch decode should succeed")
        {
            rows += batch.num_rows();
        }
        assert_eq!(rows, 3);
        m.assert();
    }

    use std::time::Duration;

    /// A result the server is still writing must be waited for, not abandoned.
    ///
    /// Fetching once and giving up is what made a bounded preview look like the
    /// whole answer: the caller got the preview rows and a non-zero exit while
    /// the real result finished writing a moment later.
    #[test]
    fn open_result_arrow_waits_while_a_result_is_still_processing() {
        let mut server = mockito::Server::new();
        let m = server
            .mock("GET", "/v1/results/pending")
            .match_query(mockito::Matcher::Any)
            .with_status(202)
            .with_header("content-type", "application/json")
            .with_body(r#"{"status":"processing","result_id":"pending"}"#)
            .expect_at_least(2)
            .create();

        let api = Api::test_new_scoped(&server.url(), "test-jwt", None, Some("db-1"));
        let started = std::time::Instant::now();
        let err = api
            .open_result_arrow_when_ready("pending", None, Duration::from_millis(300))
            .expect_err("a result that never becomes ready must not hang forever");

        // It polled rather than returning on the first 202 ...
        m.assert();
        // ... and it respected the deadline instead of waiting indefinitely.
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "gave up far later than the deadline: {:?}",
            started.elapsed()
        );
        let msg = err.message();
        assert!(
            msg.contains("still being written"),
            "the error should say the result was not finished, got {msg:?}"
        );
        assert!(
            msg.contains("results get"),
            "the error should name the command that retrieves it later, got {msg:?}"
        );
    }

    /// A result that is already ready is returned on the first call, with no
    /// poll delay.
    #[test]
    fn open_result_arrow_when_ready_returns_a_ready_result_immediately() {
        use arrow::array::{Int64Array, RecordBatch};
        use arrow::datatypes::{DataType, Field, Schema};
        use arrow::ipc::writer::StreamWriter;

        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![Arc::new(Int64Array::from(vec![1, 2, 3]))],
        )
        .unwrap();
        let mut ipc: Vec<u8> = Vec::new();
        {
            let mut writer = StreamWriter::try_new(&mut ipc, &schema).unwrap();
            writer.write(&batch).unwrap();
            writer.finish().unwrap();
        }

        let mut server = mockito::Server::new();
        let _m = server
            .mock("GET", "/v1/results/ready")
            .match_query(mockito::Matcher::Any)
            .with_status(200)
            .with_header("content-type", "application/vnd.apache.arrow.stream")
            .with_body(ipc)
            .expect(1)
            .create();

        let api = Api::test_new_scoped(&server.url(), "test-jwt", None, Some("db-1"));
        let started = std::time::Instant::now();
        let stream = api
            .open_result_arrow_when_ready("ready", None, Duration::from_secs(300))
            .expect("a ready result opens on the first try");
        assert_eq!(stream.schema().fields().len(), 1);
        assert!(
            started.elapsed() < Duration::from_millis(400),
            "a ready result must not pay a poll interval; took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn open_result_arrow_maps_not_found_to_status() {
        // A 404 surfaces as ApiError::Status so the CLI's 4xx re-auth hint path
        // still fires.
        let mut server = mockito::Server::new();
        let _m = server
            .mock("GET", "/v1/results/missing")
            .match_query(mockito::Matcher::Any)
            .with_status(404)
            .with_body("not found")
            .create();

        let api = Api::test_new_scoped(&server.url(), "test-jwt", None, Some("db-1"));
        match api
            .open_result_arrow_when_ready("missing", None, Duration::from_secs(30))
            .unwrap_err()
        {
            ApiError::Status { status, .. } => {
                assert_eq!(status, reqwest::StatusCode::NOT_FOUND);
            }
            other => panic!("expected ApiError::Status, got {other:?}"),
        }
    }

    #[test]
    fn open_result_arrow_preserves_generic_http_status() {
        // Statuses outside the SDK's explicitly-mapped set (404/400/409/202)
        // come back as ArrowError::Http; from_arrow must preserve them so a
        // 401/403 still reaches the CLI's 4xx re-auth hint. 403 stands in for
        // that family.
        let mut server = mockito::Server::new();
        let _m = server
            .mock("GET", "/v1/results/forbidden")
            .match_query(mockito::Matcher::Any)
            .with_status(403)
            .with_body("forbidden")
            .create();

        let api = Api::test_new_scoped(&server.url(), "test-jwt", None, Some("db-1"));
        match api
            .open_result_arrow_when_ready("forbidden", None, Duration::from_secs(30))
            .unwrap_err()
        {
            ApiError::Status { status, body } => {
                assert_eq!(status, reqwest::StatusCode::FORBIDDEN);
                assert_eq!(body, "forbidden");
            }
            other => panic!("expected ApiError::Status, got {other:?}"),
        }
    }

    #[test]
    fn clones_share_one_client_arc() {
        let api = Api::test_new("http://127.0.0.1:1", "jwt", None);
        let clone = api.clone();
        // Cheap clone: both share the same underlying Arc<Client>.
        assert!(Arc::ptr_eq(&api.client, &clone.client));
    }

    // --- base path: no double /v1 -------------------------------------------

    #[test]
    fn sdk_base_path_strips_one_trailing_v1() {
        // The configured api_url carries /v1; base_path must not, so a single
        // /v1 is appended downstream.
        assert_eq!(
            sdk_base_path("https://api.hotdata.dev/v1"),
            "https://api.hotdata.dev"
        );
        assert_eq!(
            sdk_base_path("https://api.hotdata.dev/v1/"),
            "https://api.hotdata.dev"
        );
        // A host without /v1 is left alone.
        assert_eq!(
            sdk_base_path("http://127.0.0.1:1234"),
            "http://127.0.0.1:1234"
        );
        // Only ONE trailing /v1 is stripped.
        assert_eq!(sdk_base_path("https://h/v1/v1"), "https://h/v1");
    }

    #[test]
    fn calls_hit_single_v1_when_api_url_has_v1_suffix() {
        // Regression for the production-breaking double-/v1 bug: DEFAULT_API_URL
        // ends in /v1 and the SDK appends its own /v1, so an Api built from a
        // /v1-suffixed url must still land on a single /v1 (not /v1/v1/...).
        let mut server = mockito::Server::new();
        let m = server
            .mock("GET", "/v1/workspaces")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(WS_BODY)
            .create();

        // api_url WITH the /v1 suffix the real profile uses.
        let api = Api::test_new(&format!("{}/v1", server.url()), "test-jwt", None);
        api.list_workspaces(None)
            .expect("call must resolve to a single /v1");
        m.assert(); // before the fix this 404s at /v1/v1/workspaces
    }

    // --- database scope header ----------------------------------------------

    #[test]
    fn database_scope_sends_x_database_id_on_raw_calls() {
        // Regression: `hotdata query --database X` must scope the request. The
        // old ApiClient sent X-Database-Id on every request; the seam must too,
        // and the raw /query submit path is where the scope is applied.
        let mut server = mockito::Server::new();
        let m = server
            .mock("POST", "/v1/query")
            .match_header("Authorization", "Bearer test-jwt")
            .match_header("X-Workspace-Id", "ws-1")
            .match_header("X-Database-Id", "db-1")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"ok":true}"#)
            .create();

        let api = Api::test_new_scoped(&server.url(), "test-jwt", Some("ws-1"), Some("db-1"));
        let (status, _body) = api
            .post_raw("/query", &serde_json::json!({"sql": "select 1"}))
            .expect("post_raw should succeed");
        assert_eq!(status, reqwest::StatusCode::OK);
        m.assert();
    }

    #[test]
    fn content_type_follows_the_extension_in_any_case() {
        assert_eq!(content_type_for_path("a.parquet"), PARQUET_CONTENT_TYPE);
        assert_eq!(content_type_for_path("A.PARQUET"), PARQUET_CONTENT_TYPE);
        assert_eq!(content_type_for_path("a.csv"), CSV_CONTENT_TYPE);
        assert_eq!(content_type_for_path("a.CSV"), CSV_CONTENT_TYPE);
        for name in ["a.json", "a.jsonl", "a.ndjson"] {
            assert_eq!(content_type_for_path(name), JSON_CONTENT_TYPE, "{name}");
        }
    }

    #[test]
    fn an_unknown_extension_announces_nothing_specific() {
        // The load sniffs an octet-stream, so this is the permissive answer —
        // announcing parquet here is what made a csv fail with "Corrupt footer".
        for name in ["a.txt", "a", "archive.tar.zst", ""] {
            assert_eq!(content_type_for_path(name), UNKNOWN_CONTENT_TYPE, "{name}");
        }
    }

    #[test]
    fn extension_of_reads_past_a_query_and_fragment() {
        assert_eq!(extension_of("https://h/b/f.parquet?sig=a.b.c"), "parquet");
        assert_eq!(extension_of("https://h/f.csv#frag"), "csv");
        assert_eq!(extension_of("/local/f.csv"), "csv");
        // No extension on the last segment, despite dots earlier in the path.
        assert_eq!(extension_of("https://h/v1.2/export"), "");
        assert_eq!(extension_of("/data.d/export"), "");
        assert_eq!(extension_of("plain"), "");
    }

    // --- presigned direct-to-storage upload ---------------------------------

    /// A deterministic ASCII payload of `len` bytes written to a temp parquet
    /// file, returned alongside its `tempfile::NamedTempFile` guard (kept alive
    /// for the duration of the test so the path stays valid).
    fn upload_temp_file(len: usize) -> (tempfile::NamedTempFile, usize) {
        use std::io::Write;
        let bytes: Vec<u8> = (0..len).map(|i| b'a' + (i % 26) as u8).collect();
        let mut tf = tempfile::Builder::new()
            .suffix(".parquet")
            .tempfile()
            .expect("temp file should create");
        tf.write_all(&bytes).expect("temp write should succeed");
        tf.flush().expect("temp flush should succeed");
        (tf, len)
    }

    fn noop_progress() -> UploadProgress {
        Arc::new(|_done, _total| {})
    }

    /// The full presigned flow against a single mock server: the seam opens a
    /// session (`POST /v1/uploads`, single mode) whose `url` points back at the
    /// same server's storage path, `PUT`s the bytes there, then finalizes
    /// (`POST /v1/uploads/{id}/finalize`). The returned id is the finalize
    /// response's `upload_id` — proving the seam went through the direct path,
    /// never `POST /v1/files`.
    #[test]
    fn upload_runs_presigned_single_put_flow() {
        let (tf, len) = upload_temp_file(4096);

        let mut server = mockito::Server::new();
        let put_url = format!("{}/storage/upload_test", server.url());

        let create = server
            .mock("POST", "/v1/uploads")
            .match_header("Authorization", "Bearer test-jwt")
            .match_header("X-Workspace-Id", "ws-1")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(format!(
                r#"{{"finalize_token":"ft_1","headers":{{}},"mode":"single","upload_id":"upload_test","url":"{put_url}"}}"#
            ))
            .create();
        let put = server
            .mock("PUT", "/storage/upload_test")
            .with_status(200)
            .with_header("ETag", "\"etag-1\"")
            .create();
        let finalize = server
            .mock("POST", "/v1/uploads/upload_test/finalize")
            .match_header("X-Upload-Finalize-Token", "ft_1")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(format!(
                r#"{{"upload_id":"upload_test","status":"ready","size_bytes":{len},"created_at":"2026-06-05T00:00:00Z"}}"#
            ))
            .create();

        let api = Api::test_new(&server.url(), "test-jwt", Some("ws-1"));
        let id = api
            .upload(tf.path(), "application/vnd.apache.parquet", noop_progress())
            .expect("presigned upload should succeed");

        assert_eq!(id, "upload_test");
        create.assert();
        put.assert();
        finalize.assert();
    }

    /// A `501 PRESIGN_UNSUPPORTED` on create-session surfaces as an
    /// `ApiError::Status` carrying the server's message — never a silent
    /// fallback to a legacy path — so the CLI prints an actionable error.
    #[test]
    fn upload_maps_501_presign_unsupported_to_status() {
        let (tf, _len) = upload_temp_file(64);

        let mut server = mockito::Server::new();
        let create = server
            .mock("POST", "/v1/uploads")
            .with_status(501)
            .with_header("content-type", "application/json")
            .with_body(r#"{"error":{"code":"PRESIGN_UNSUPPORTED","message":"presigned uploads are not enabled"}}"#)
            .create();

        let api = Api::test_new(&server.url(), "test-jwt", Some("ws-1"));
        let err = api
            .upload(tf.path(), "application/vnd.apache.parquet", noop_progress())
            .expect_err("a 501 must map to an error, not a fallback");

        match err {
            ApiError::Status { status, body } => {
                assert_eq!(status, reqwest::StatusCode::NOT_IMPLEMENTED);
                assert!(body.contains("PRESIGN_UNSUPPORTED"), "{body}");
            }
            other => panic!("expected Status error, got {other:?}"),
        }
        create.assert();
    }

    /// A non-2xx from the storage `PUT` surfaces as an `ApiError::Status`
    /// carrying the storage status + body, so the user sees why the transfer
    /// was rejected.
    #[test]
    fn upload_maps_storage_put_failure_to_status() {
        let (tf, _len) = upload_temp_file(64);

        let mut server = mockito::Server::new();
        let put_url = format!("{}/storage/upload_fail", server.url());
        let _create = server
            .mock("POST", "/v1/uploads")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(format!(
                r#"{{"finalize_token":"ft_1","headers":{{}},"mode":"single","upload_id":"upload_fail","url":"{put_url}"}}"#
            ))
            .create();
        let _put = server
            .mock("PUT", "/storage/upload_fail")
            .with_status(403)
            .with_body("SignatureDoesNotMatch")
            .create();

        let api = Api::test_new(&server.url(), "test-jwt", Some("ws-1"));
        let err = api
            .upload(tf.path(), "application/vnd.apache.parquet", noop_progress())
            .expect_err("a storage 403 must map to an error");

        match err {
            ApiError::Status { status, body } => {
                assert_eq!(status, reqwest::StatusCode::FORBIDDEN);
                assert!(body.contains("SignatureDoesNotMatch"), "{body}");
            }
            other => panic!("expected Status error, got {other:?}"),
        }
    }

    // --- Per-request bearer resolution (end-to-end through the wrapper) ------
    //
    // `jwt.rs` covers `CliTokenProvider::bearer_value` in isolation. These
    // assert the wrapper installs it on every path a command uses, *and* that
    // the SDK consults it once per request rather than resolving once and
    // caching — the property that makes a credential survive longer than its
    // own TTL, and the actual fix for #120.
    //
    // Each test therefore rotates the cached credential mid-test and asserts a
    // *different* bearer per request. Asserting one constant bearer would pass
    // just as happily against a resolve-once client, so it would prove only
    // that the provider is installed.

    /// The token the cached session serves before any rotation.
    const SESSION_JWT: &str = "session-jwt-1";
    /// What it's rotated to partway through a test.
    const ROTATED_JWT: &str = "session-jwt-2";

    /// Overwrite the cached session so the provider's next resolve serves
    /// `token`. `ttl` under the 30 s refresh leeway forces `ensure_access_token`
    /// onto its `/o/token/` refresh path instead of the cache.
    fn write_session(token: &str, ttl: u64) {
        use std::time::{SystemTime, UNIX_EPOCH};
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        crate::client::jwt::save_session(&crate::client::jwt::Session {
            access_token: token.to_string(),
            access_expires_at: now + ttl,
            refresh_token: "refresh-1".to_string(),
            refresh_expires_at: now + 7 * 24 * 3600,
            source: "pkce".to_string(),
        })
        .unwrap();
    }

    /// Build an `Api` backed by a genuine cached PKCE session, wired the same
    /// way `Api::new` wires a real one. Requires a `with_temp_config_dir` guard.
    fn session_backed_api(api_url: &str, workspace_id: Option<&str>) -> Api {
        write_session(SESSION_JWT, 300);

        let profile = config::ProfileConfig {
            api_key_source: config::ApiKeySource::Config,
            api_url: config::ApiUrl(Some(api_url.to_string())),
            // The refresh path posts to `<app_url>/o/token/`.
            app_url: config::AppUrl(Some(api_url.to_string())),
            ..Default::default()
        };
        Api::from_configuration(
            api_url,
            workspace_id.map(String::from),
            None,
            CliTokenProvider::new(AuthMode {
                profile,
                api_key_fallback: None,
            }),
        )
    }

    /// Issue #120: a large `tables load` 401'd with "Invalid api key" because
    /// the upload outlived the credential it started with. `upload_file` clones
    /// the `Configuration` for its dedicated no-timeout client, so the clone
    /// must carry the provider — otherwise create-session, the part `PUT`s, and
    /// finalize all replay one bearer stamped when the transfer began.
    ///
    /// Reproduces that shape without waiting out a real TTL: the cached session
    /// is parked *inside* the 30 s refresh leeway, so every resolve takes the
    /// `/o/token/` path, and the two queued mints hand back different tokens.
    /// Create-session must therefore carry the first and finalize the second —
    /// the exact 401-at-finalize the issue reported, had the bearer been pinned.
    ///
    /// The storage `PUT` must *not* be authenticated: it targets a presigned
    /// URL on object storage, which rejects a request carrying an unexpected
    /// `Authorization` header. Asserted so a future "stamp the bearer
    /// everywhere" change can't pass.
    #[test]
    fn upload_resolves_bearer_per_request() {
        let (_tmp, _guard) = config::test_helpers::with_temp_config_dir();
        let (tf, len) = upload_temp_file(4096);

        let mut server = mockito::Server::new();
        // Each mint is good for 5 s — under the leeway, so the next resolve
        // refreshes again rather than reusing it.
        //
        // The first mint rotates the refresh token, and each mock matches on
        // the one it expects to be presented. Without that the two requests
        // are byte-identical (`refresh()` re-sends the stored token, and a
        // response omitting one leaves it unchanged), so which mock answered
        // which refresh would rest on mockito's same-route ordering — and a
        // flip would surface as an unmatched-bearer 501 on `POST /v1/uploads`,
        // reading like the provider broke rather than the harness. Matching on
        // the token also proves the two legs ran against *successive*
        // sessions, not just two canned responses.
        let mint_first = server
            .mock("POST", "/o/token/")
            .match_body(mockito::Matcher::UrlEncoded(
                "refresh_token".into(),
                "refresh-1".into(),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"access_token":"upload-jwt-1","expires_in":5,"refresh_token":"refresh-2"}"#,
            )
            .expect(1)
            .create();
        let mint_second = server
            .mock("POST", "/o/token/")
            .match_body(mockito::Matcher::UrlEncoded(
                "refresh_token".into(),
                "refresh-2".into(),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"access_token":"upload-jwt-2","expires_in":5}"#)
            .expect(1)
            .create();

        let put_url = format!("{}/storage/upload_fresh", server.url());
        let create = server
            .mock("POST", "/v1/uploads")
            .match_header("Authorization", "Bearer upload-jwt-1")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(format!(
                r#"{{"finalize_token":"ft_1","headers":{{}},"mode":"single","upload_id":"upload_fresh","url":"{put_url}"}}"#
            ))
            .expect(1)
            .create();
        let put = server
            .mock("PUT", "/storage/upload_fresh")
            .match_header("Authorization", mockito::Matcher::Missing)
            .with_status(200)
            .with_header("ETag", "\"etag-1\"")
            .expect(1)
            .create();
        let finalize = server
            .mock("POST", "/v1/uploads/upload_fresh/finalize")
            .match_header("Authorization", "Bearer upload-jwt-2")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(format!(
                r#"{{"upload_id":"upload_fresh","status":"ready","size_bytes":{len},"created_at":"2026-06-05T00:00:00Z"}}"#
            ))
            .expect(1)
            .create();

        let api = session_backed_api(&server.url(), Some("ws-1"));
        // Park the session inside the leeway so every resolve mints anew.
        write_session(SESSION_JWT, 5);

        let id = api
            .upload(tf.path(), "application/vnd.apache.parquet", noop_progress())
            .expect("upload must succeed when every leg resolves its own bearer");

        assert_eq!(id, "upload_fresh");
        mint_first.assert();
        mint_second.assert();
        create.assert();
        put.assert();
        finalize.assert();
    }

    /// Generated SDK ops go through the shared `Arc<Client>` — what the command
    /// modules use for almost everything, including the parallel `indexes.rs`
    /// rayon batch and a long-lived `databases run` child.
    #[test]
    fn generated_ops_resolve_bearer_per_request() {
        let (_tmp, _guard) = config::test_helpers::with_temp_config_dir();

        let mut server = mockito::Server::new();
        // Two mocks on the same route, distinguished only by bearer. Each
        // expects exactly one call, so serving both proves the client asked
        // again after the credential changed underneath it.
        let first = server
            .mock("GET", "/v1/workspaces")
            .match_header("Authorization", format!("Bearer {SESSION_JWT}").as_str())
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(WS_BODY)
            .expect(1)
            .create();
        let second = server
            .mock("GET", "/v1/workspaces")
            .match_header("Authorization", format!("Bearer {ROTATED_JWT}").as_str())
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(WS_BODY)
            .expect(1)
            .create();

        let api = session_backed_api(&server.url(), None);
        api.list_workspaces(None)
            .expect("first call must carry the original session token");

        // Rotate the credential behind the client's back, exactly as a
        // concurrent refresh (or another CLI process) would.
        write_session(ROTATED_JWT, 300);

        api.list_workspaces(None)
            .expect("second call must re-resolve and carry the rotated token");

        first.assert();
        second.assert();
    }

    /// The CLI-owned seam helpers build their own `RequestBuilder`, bypassing
    /// the generated client, so `apply_seam_headers` has to ask the
    /// `Configuration` itself rather than read a baked-in field.
    #[test]
    fn seam_helpers_resolve_bearer_per_request() {
        #[derive(serde::Deserialize)]
        struct Probe {
            value: u32,
        }

        let (_tmp, _guard) = config::test_helpers::with_temp_config_dir();

        let mut server = mockito::Server::new();
        // `get_json` runs against the original token; `post_raw`/`delete_raw`
        // run after a rotation, so each verb is pinned to the credential that
        // was current when it fired.
        let get = server
            .mock("GET", "/v1/results")
            .match_header("Authorization", format!("Bearer {SESSION_JWT}").as_str())
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"value":42}"#)
            .expect(1)
            .create();
        let post = server
            .mock("POST", "/v1/refresh")
            .match_header("Authorization", format!("Bearer {ROTATED_JWT}").as_str())
            .with_status(200)
            .with_body("{}")
            .expect(1)
            .create();
        let delete = server
            .mock("DELETE", "/v1/things/t_1")
            .match_header("Authorization", format!("Bearer {ROTATED_JWT}").as_str())
            .with_status(204)
            .expect(1)
            .create();

        let api = session_backed_api(&server.url(), Some("ws-1"));
        let probe: Probe = api
            .get_json("/results", &[])
            .expect("get_json must succeed");
        assert_eq!(probe.value, 42);

        write_session(ROTATED_JWT, 300);

        api.post_raw("/refresh", &serde_json::json!({}))
            .expect("post_raw must re-resolve and carry the rotated token");
        api.delete_raw("/things/t_1")
            .expect("delete_raw must re-resolve and carry the rotated token");

        get.assert();
        post.assert();
        delete.assert();
    }

    #[test]
    fn upload_concurrency_honors_env_else_defaults() {
        // Default when unset.
        unsafe {
            std::env::remove_var("HOTDATA_UPLOAD_CONCURRENCY");
        }
        assert_eq!(upload_concurrency(), UPLOAD_CONCURRENCY);

        // A valid non-zero override wins.
        unsafe {
            std::env::set_var("HOTDATA_UPLOAD_CONCURRENCY", "20");
        }
        assert_eq!(upload_concurrency(), 20);

        // Garbage and zero fall back to the default (tuning hint, not hard input).
        unsafe {
            std::env::set_var("HOTDATA_UPLOAD_CONCURRENCY", "nope");
        }
        assert_eq!(upload_concurrency(), UPLOAD_CONCURRENCY);
        unsafe {
            std::env::set_var("HOTDATA_UPLOAD_CONCURRENCY", "0");
        }
        assert_eq!(upload_concurrency(), UPLOAD_CONCURRENCY);

        unsafe {
            std::env::remove_var("HOTDATA_UPLOAD_CONCURRENCY");
        }
    }

    #[test]
    fn runtime_state_parsing_and_coldness() {
        assert_eq!(RuntimeState::from_state_str("ready"), RuntimeState::Ready);
        assert_eq!(RuntimeState::from_state_str("waking"), RuntimeState::Waking);
        assert_eq!(RuntimeState::from_state_str("asleep"), RuntimeState::Asleep);
        assert_eq!(
            RuntimeState::from_state_str("garbage"),
            RuntimeState::Unknown
        );
        // Only the not-yet-serving states count as cold.
        assert!(RuntimeState::Asleep.is_cold());
        assert!(RuntimeState::Waking.is_cold());
        assert!(!RuntimeState::Ready.is_cold());
        assert!(!RuntimeState::Unknown.is_cold());
    }

    #[test]
    fn probe_runtime_status_reads_state_without_workspace_header() {
        let mut server = mockito::Server::new();
        // The probe must hit the control-plane route *without* X-Workspace-Id,
        // or the gateway would send it to the KEDA interceptor and wake the
        // worker we're only trying to inspect.
        let m = server
            .mock("GET", "/v1/workspaces/work-1/runtime/status")
            .match_header("x-workspace-id", mockito::Matcher::Missing)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"ok":true,"state":"asleep","estimated_wake_seconds":20}"#)
            .create();

        let api = Api::test_new(&server.url(), "test-jwt", Some("work-1"));
        let state = rt().block_on(api.probe_runtime_status());
        assert_eq!(state, RuntimeState::Asleep);
        m.assert();
    }

    #[test]
    fn probe_runtime_status_non_2xx_is_unknown() {
        let mut server = mockito::Server::new();
        let _m = server
            .mock("GET", "/v1/workspaces/work-1/runtime/status")
            .with_status(500)
            .with_body("boom")
            .create();

        let api = Api::test_new(&server.url(), "test-jwt", Some("work-1"));
        assert_eq!(
            rt().block_on(api.probe_runtime_status()),
            RuntimeState::Unknown
        );
    }

    #[test]
    fn probe_runtime_status_unscoped_is_unknown_without_request() {
        // No workspace scope -> nothing to probe; must not make a request.
        let mut server = mockito::Server::new();
        let m = server.mock("GET", mockito::Matcher::Any).expect(0).create();

        let api = Api::test_new(&server.url(), "test-jwt", None);
        assert_eq!(
            rt().block_on(api.probe_runtime_status()),
            RuntimeState::Unknown
        );
        m.assert();
    }
}
