use crate::agents::{
    authenticate_token_in_pool, is_agent_token_live_in_pool, provision_default_token_in_pool,
    AgentIdentity,
};
use crate::commands::refresh_repo;
use crate::identity::{self, is_user_token_live_in_pool, verify_user_token_in_pool};
use crate::requests::{announce_review_in_pool, Actor as RequestActor};
use crate::reviews::{ingest_submission_in_pool, Actor, SubmissionPayload};
use axum::body::to_bytes;
#[cfg(test)]
use axum::extract::{Request, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::SqlitePool;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::sync::{broadcast, Semaphore};

// Coarse pre-parse guard: the ingest's 2 MiB payload cap is the
// authoritative size rule; this only bounds what the transport reads, with
// 1 MiB of slack for JSON framing and identity fields so an ingest-legal
// submission is never size-rejected here.
const TRANSPORT_BODY_GUARD_BYTES: usize = 3 * 1024 * 1024;

// Per-phase socket I/O stall limit (head read, auth, body read, response
// write); real deliveries are single sub-3 MiB loopback requests.
const CONNECTION_STALL_LIMIT: Duration = Duration::from_secs(30);
// Safety ceiling for request handler execution: sits 60 s above the 360 s
// worst-case sequential remote refresh budget (60 s remote probe + 300 s
// remote fetch, and above the 330 s local probe + fetch budget) so
// legitimate refreshes do not trip the ceiling.
const HANDLER_TIMEOUT: Duration = Duration::from_secs(420);

// Bounded concurrency caps: SSE streams stay capped at half the connection
// budget so long-lived subscribers cannot starve RPC or command-API traffic.
const MAX_CONCURRENT_CONNECTIONS: usize = 128;
const MAX_SSE_CONNECTIONS: usize = 64;

// Idle poll period for the accept loop's exit check; a restart or app exit
// breaks the loop within this window.
const ACCEPT_POLL: Duration = Duration::from_millis(200);

// The agent faces answer small JSON or plain text; anything larger is a bug.
const RESPONSE_BODY_LIMIT: usize = 1024 * 1024;
// The command API is the human face over the same Git-backed reads local
// projects take through IPC without a cap, so its answers follow the Git
// layer's 16 MiB output ceiling (docs/performance.md), doubled to admit
// JSON escaping's worst case (every byte escaped).
const COMMAND_BODY_LIMIT: usize = 2 * crate::git::MAX_OUTPUT;
// A request head beyond this is refused before parsing continues.
const REQUEST_HEAD_LIMIT: usize = 64 * 1024;

// A stalled SSE subscriber whose socket write does not drain inside this
// window is cut so its connection and SSE permits return cleanly.
const SSE_IDLE_LIMIT: Duration = CONNECTION_STALL_LIMIT;
// Keepalive comments fire after this much silence and reset `last_write` on
// each completed write.
const SSE_KEEPALIVE_PERIOD: Duration = Duration::from_secs(15);

static CONFIG_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
const CONFIG_TMP_MAX_ATTEMPTS: usize = 32;

pub(crate) const PARSE_ERROR: i32 = -32700;
pub(crate) const INVALID_REQUEST: i32 = -32600;
pub(crate) const METHOD_NOT_FOUND: i32 = -32601;
pub(crate) const INVALID_PARAMS: i32 = -32602;
const INTERNAL_ERROR: i32 = -32603;
pub(crate) const UNAUTHORIZED: i32 = -32001;
const UNKNOWN_REVIEW_TARGET: i32 = -32002;
const REQUEST_TOO_LARGE: i32 = -32003;

// Webview notification pushed after a successful ingest.
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct SubmissionArrival {
    pub(crate) repo_path: String,
    pub(crate) base_sha: String,
    pub(crate) target_key: String,
    pub(crate) target_kind: String,
    pub(crate) submission_id: i64,
    pub(crate) agent_name: String,
}

// The webview notification is injected as a sink so the handler matrix is
// testable without a running app; production wires the Tauri emit.
pub(crate) type ArrivalSink = Arc<dyn Fn(SubmissionArrival) + Send + Sync>;

// Announces a completed refresh or, after `add_repo`, a newly registered
// repository (the `project-refreshed` event); injected
// like ArrivalSink so the refresh path is testable without an app.
pub(crate) type RefreshSink = Arc<dyn Fn(&str) + Send + Sync>;

// Webview notification pushed after a successful agent comment mutation on
// the MCP face. Human IPC mutations announce nothing: the invoking renderer
// owns its refetch, and a submission's arrival keeps announcing itself
// through `submission-received`.
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct CommentChange {
    pub(crate) repo_path: String,
    pub(crate) base_sha: String,
    pub(crate) target_key: String,
    pub(crate) target_kind: String,
    pub(crate) comment_id: i64,
    pub(crate) action: &'static str,
    pub(crate) agent_name: String,
}

// Announces a comment change (the `comment-changed` event); injected like
// ArrivalSink so the tool handlers are testable without an app.
pub(crate) type CommentSink = Arc<dyn Fn(CommentChange) + Send + Sync>;

// Webview notification pushed after a successful review-request mutation.
// The request engine fires it centrally, so every surface (the MCP tools
// and the human IPC commands) inherits emission without per-site wiring.
// The event names the log kind that narrates the mutation; it is None
// when the mutation updated in place without narrating.
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct RequestChange {
    // The webview payload names the row's key `request_id`.
    #[serde(rename = "request_id")]
    pub(crate) id: i64,
    pub(crate) repo_path: String,
    pub(crate) base_sha: String,
    pub(crate) target_key: String,
    pub(crate) target_kind: String,
    pub(crate) status: String,
    pub(crate) event: Option<String>,
}

// Announces a review-request change (the `review-request-changed` event);
// injected like CommentSink so the request engine is testable without an
// app.
pub(crate) type RequestChangeSink = Arc<dyn Fn(RequestChange) + Send + Sync>;

// One push on the SSE stream: the same event name and JSON payload the
// desktop bridge emits, fanned out through a broadcast channel on the
// server.
#[derive(Debug, Clone)]
pub(crate) struct PushEvent {
    pub(crate) kind: &'static str,
    pub(crate) payload: Value,
}

// Shared, live view of the listener for the Settings MCP section. The
// startup path writes it and the get_mcp_status command reads it.
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct ListenerStatus {
    pub(crate) enabled: bool,
    pub(crate) running: bool,
    pub(crate) address: String,
    pub(crate) port: u16,
    pub(crate) error: Option<String>,
    // Constant per process: where agents find the endpoint config file and
    // the published skill copy. Set once at startup, carried across
    // restarts.
    pub(crate) config_path: String,
    pub(crate) skill_dir: String,
}

#[derive(Clone)]
pub(crate) struct McpStatusHandle(pub(crate) Arc<Mutex<ListenerStatus>>);

impl McpStatusHandle {
    // One handle serves the listener's whole lifetime, including restarts:
    // startup and the restart command share it so get_mcp_status readers
    // never hold a stale object.
    pub(crate) fn for_config(config: &ListenerConfig) -> Self {
        let status = Self(Arc::new(Mutex::new(ListenerStatus {
            enabled: false,
            running: false,
            address: String::new(),
            port: 0,
            error: None,
            config_path: String::new(),
            skill_dir: String::new(),
        })));
        status.reset_from_config(config);
        status
    }

    // The paths never change for a running process, so startup sets them
    // once and every reset keeps them.
    pub(crate) fn set_paths(&self, data_dir: &Path) {
        let mut live = self.lock_status();
        live.config_path = endpoint_config_path(data_dir).display().to_string();
        live.skill_dir = crate::home::skill_dir(data_dir).display().to_string();
    }

    // Every listener start, boot or restart, resets the shared status
    // from the config it is given.
    pub(crate) fn reset_from_config(&self, config: &ListenerConfig) {
        let mut live = self.lock_status();
        live.enabled = config.enabled;
        live.address = config.address.clone();
        live.port = config.port;
        live.running = false;
        live.error = None;
    }

    pub(crate) fn lock_status(&self) -> std::sync::MutexGuard<'_, ListenerStatus> {
        self.0.lock().expect("listener status mutex poisoned")
    }

    fn set(&self, running: bool, error: Option<String>) {
        let mut status = self.lock_status();
        status.running = running;
        status.error = error;
    }
}

pub(crate) fn format_host_port(address: &str, port: u16) -> String {
    if address.contains(':') {
        format!("[{address}]:{port}")
    } else {
        format!("{address}:{port}")
    }
}

// One summary line for the tray menu, the one listener surface that cannot
// read the JSON status; boot and the restart command refresh it.
pub(crate) fn tray_status_line(status: &ListenerStatus) -> String {
    if !status.enabled {
        "Agent API is off".into()
    } else if status.running {
        format!("Agent API at {}", format_host_port(&status.address, status.port))
    } else {
        "Agent API not running".into()
    }
}

// What the listener needs to bind: everything comes from Settings.
#[derive(Debug, Clone)]
pub(crate) struct ListenerConfig {
    pub(crate) enabled: bool,
    pub(crate) address: String,
    pub(crate) port: u16,
}

// The fixed surroundings a listener start (boot or restart) needs beyond
// the config: captured once at app startup and managed so the restart
// command can rebuild the listener with the same sinks.
#[derive(Clone)]
pub(crate) struct TransportDeps {
    pub(crate) data_dir: PathBuf,
    pub(crate) arrivals: ArrivalSink,
    pub(crate) refreshes: RefreshSink,
    pub(crate) comment_changes: CommentSink,
    pub(crate) request_changes: RequestChangeSink,
}

#[derive(Clone)]
pub(crate) struct TransportState {
    // The MCP face shares the pool and the event sinks; auth has already
    // resolved the identity by the time it sees the state. All fields are
    // crate-visible so handler tests in sibling modules can build a state.
    pub(crate) pool: SqlitePool,
    pub(crate) arrivals: ArrivalSink,
    pub(crate) refreshes: RefreshSink,
    pub(crate) comment_changes: CommentSink,
    pub(crate) request_changes: RequestChangeSink,
    pub(crate) status: McpStatusHandle,
    // Fan-out for the push events on the server, wired where the desktop
    // wires its sinks to the webview; the SSE route subscribes to it. None
    // on the desktop, where GET /events keeps its generic answer.
    pub(crate) events: Option<broadcast::Sender<PushEvent>>,
    // True on desktop listeners so agent responses carry additive
    // `worktreeview://` links; false on headless `worktreeview-server`.
    pub(crate) emit_deep_links: bool,
}

#[derive(Deserialize)]
struct ReviewIdentityParams {
    repo_path: String,
    base_sha: String,
    target_key: String,
    target_kind: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RefreshRepoParams {
    repo_path: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AnnounceReviewParams {
    repo_path: String,
    base_sha: String,
    target_key: String,
    target_kind: String,
    head_sha: String,
    note: Option<String>,
}

#[derive(Deserialize)]
struct RpcRequest {
    jsonrpc: String,
    id: Value,
    method: String,
    #[serde(default)]
    params: Value,
}

pub(crate) fn rpc_error(id: &Value, status: StatusCode, code: i32, message: impl Into<String>) -> Response {
    (
        status,
        Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message.into() }
        })),
    )
        .into_response()
}

// The presented secret, extracted before any await: the request body's
// trait object is not Sync, and connection tasks are spawned, so no borrow
// of a request may cross an await.
#[cfg(test)]
fn bearer_secret(request: &Request) -> Option<String> {
    request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::to_string)
}

// Bearer authentication is evaluated only here, once per request: the
// presented secret is hashed and matched against the agent_tokens table
// first, then the user_tokens rows. The two secret spaces are disjoint
// (independent 256-bit draws), so a secret resolves to exactly one actor
// kind. Revoked, unknown, and missing secrets all answer identically so
// callers cannot probe which tokens exist.
async fn authenticate(state: &TransportState, secret: Option<&str>) -> Option<AuthenticatedActor> {
    let secret = secret?;
    if let Some(identity) = authenticate_token_in_pool(&state.pool, secret).await {
        return Some(AuthenticatedActor::Agent(identity));
    }
    verify_user_token_in_pool(&state.pool, secret)
        .await
        .map(AuthenticatedActor::Human)
}

// The caller a request's bearer resolved to. Each face accepts one kind:
// the agent JSON-RPC/MCP face runs on agent tokens only, the command API
// accepts human tokens, and SSE accepts both kinds.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum AuthenticatedActor {
    Agent(AgentIdentity),
    Human(identity::User),
}

// The one refusal shape for a failed bearer evaluation, shared by the
// request handlers and the SSE route.
fn unauthorized_response() -> Response {
    rpc_error(
        &Value::Null,
        StatusCode::UNAUTHORIZED,
        UNAUTHORIZED,
        "Missing, wrong, or deleted bearer token. Discovery clients: re-read the config file for the current boot.",
    )
}

// Single authoritative bearer authentication and face actor-kind gate shared
// by raw TCP connections (before body read) and axum unit-test dispatch.
async fn authorize_request(
    state: &TransportState,
    path: &str,
    secret: Option<&str>,
) -> Result<AuthenticatedActor, Response> {
    let Some(actor) = authenticate(state, secret).await else {
        // The presented secret is never logged, only the miss. Each
        // face refuses in its own shape; the resolution stays shared.
        log::warn!("endpoint rejected an unauthorized request to {}", path);
        if path.starts_with("/api/") {
            return Err(crate::dispatch::unauthorized(
                "Missing, wrong, or deleted bearer token.",
            ));
        }
        return Err(unauthorized_response());
    };
    // One listener, three faces: the MCP and raw faces require an agent
    // actor, the command API requires a human actor, and each face's
    // refusal keeps its own shape (the agent face's JSON-RPC error matrix
    // is unchanged).
    if path.starts_with("/api/") {
        if matches!(actor, AuthenticatedActor::Agent(_)) {
            log::warn!("command endpoint rejected an agent token calling {}", path);
            return Err(crate::dispatch::unauthorized(
                "An agent token cannot call the command API; authenticate with a human token.",
            ));
        }
    } else if matches!(actor, AuthenticatedActor::Human(_)) {
        log::warn!("agent endpoint rejected a human token calling {}", path);
        return Err(unauthorized_response());
    }
    Ok(actor)
}

// Re-checks token liveness after reading a request body without recording a
// second last_used_at write, closing the revocation TOCTOU window during
// slow body transmission.
async fn verify_actor_live(
    state: &TransportState,
    path: &str,
    actor: &AuthenticatedActor,
    secret: Option<&str>,
) -> Result<(), Box<Response>> {
    let live = match actor {
        AuthenticatedActor::Agent(identity) => {
            is_agent_token_live_in_pool(&state.pool, identity.token_id).await
        }
        AuthenticatedActor::Human(_) => match secret {
            Some(secret) => is_user_token_live_in_pool(&state.pool, secret).await,
            None => false,
        },
    };
    if live {
        return Ok(());
    }
    log::warn!("endpoint rejected a revoked or deleted token after body read on {}", path);
    if path.starts_with("/api/") {
        return Err(Box::new(crate::dispatch::unauthorized(
            "Missing, wrong, or deleted bearer token.",
        )));
    }
    Err(Box::new(unauthorized_response()))
}

fn too_large_response() -> Response {
    rpc_error(
        &Value::Null,
        StatusCode::PAYLOAD_TOO_LARGE,
        REQUEST_TOO_LARGE,
        format!("The request body exceeds the {TRANSPORT_BODY_GUARD_BYTES} byte guard."),
    )
}

async fn handle_authenticated(
    state: TransportState,
    path: &str,
    actor: AuthenticatedActor,
    bytes: &[u8],
) -> Response {
    if let Some(command) = path.strip_prefix("/api/") {
        return match actor {
            AuthenticatedActor::Human(user) => {
                crate::dispatch::serve(&state, &user, command, bytes).await
            }
            AuthenticatedActor::Agent(_) => crate::dispatch::unauthorized(
                "An agent token cannot call the command API; authenticate with a human token.",
            ),
        };
    }
    let identity = match actor {
        AuthenticatedActor::Agent(identity) => identity,
        AuthenticatedActor::Human(_) => return unauthorized_response(),
    };
    if path == "/mcp" {
        return crate::mcp::serve(&state, identity, bytes).await;
    }
    let RpcRequest { jsonrpc, id, method, params } = match serde_json::from_slice(bytes) {
        Ok(request) => request,
        Err(_) => {
            return rpc_error(
                &Value::Null,
                StatusCode::OK,
                PARSE_ERROR,
                "The request body is not valid JSON.",
            );
        }
    };
    if jsonrpc != "2.0" {
        return rpc_error(&id, StatusCode::OK, INVALID_REQUEST, "The request is not JSON-RPC 2.0.");
    }
    match method.as_str() {
        "post_review" => handle_post_review(state, id, params, identity).await,
        "announce_review" => handle_announce_review(state, id, params, identity).await,
        "refresh_repo" => handle_refresh_repo(state, id, params).await,
        _ => rpc_error(
            &id,
            StatusCode::OK,
            METHOD_NOT_FOUND,
            "Unknown method; the endpoint accepts post_review and refresh_repo, plus announce_review.",
        ),
    }
}

#[cfg(test)]
pub(crate) async fn handle(State(state): State<TransportState>, request: Request) -> Response {
    // The presented secret is extracted before any await: connection tasks
    // are spawned and the request body's trait object is not Sync, so no
    // borrow of a request may cross an await.
    let secret = bearer_secret(&request);
    let path = request.uri().path().to_string();
    let actor = match authorize_request(&state, &path, secret.as_deref()).await {
        Ok(actor) => actor,
        Err(response) => return response,
    };
    let bytes = match to_bytes(request.into_body(), TRANSPORT_BODY_GUARD_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return rpc_error(
                &Value::Null,
                StatusCode::PAYLOAD_TOO_LARGE,
                REQUEST_TOO_LARGE,
                format!("The request body exceeds the {TRANSPORT_BODY_GUARD_BYTES} byte guard."),
            );
        }
    };
    handle_authenticated(state, &path, actor, &bytes).await
}

async fn handle_post_review(
    state: TransportState,
    id: Value,
    params: Value,
    identity: AgentIdentity,
) -> Response {
    // serde flatten would silently absorb unknown keys, defeating the
    // payload's strict schema: validate the identity fields alone, strip
    // them, and let the payload's own deny_unknown_fields hold the line.
    let identity_fields: ReviewIdentityParams = match serde_json::from_value(params.clone()) {
        Ok(identity_fields) => identity_fields,
        Err(error) => {
            return rpc_error(&id, StatusCode::OK, INVALID_PARAMS, format!("Invalid post_review params: {error}"));
        }
    };
    if identity_fields.target_kind != "worktree" && identity_fields.target_kind != "head" {
        return rpc_error(
            &id,
            StatusCode::OK,
            INVALID_PARAMS,
            r#"target_kind must be "worktree" or "head"."#,
        );
    }
    let Value::Object(mut fields) = params else {
        return rpc_error(&id, StatusCode::OK, INVALID_PARAMS, "post_review params must be an object.");
    };
    for key in ["repo_path", "base_sha", "target_key", "target_kind"] {
        fields.remove(key);
    }
    let submission: SubmissionPayload = match serde_json::from_value(Value::Object(fields)) {
        Ok(submission) => submission,
        Err(error) => {
            return rpc_error(&id, StatusCode::OK, INVALID_PARAMS, format!("Invalid submission payload: {error}"));
        }
    };
    match ingest_submission_in_pool(
        &state.pool,
        &identity_fields.repo_path,
        &identity_fields.base_sha,
        &identity_fields.target_key,
        &identity_fields.target_kind,
        &submission,
        &Actor::Agent(identity),
        &state.request_changes,
    )
    .await
    {
        Ok(submission_id) => {
            let review_url = state.emit_deep_links.then(|| {
                crate::deep_link::build_review_url(
                    &identity_fields.repo_path,
                    &identity_fields.base_sha,
                    &identity_fields.target_key,
                    &identity_fields.target_kind,
                )
            });
            (state.arrivals)(SubmissionArrival {
                repo_path: identity_fields.repo_path,
                base_sha: crate::git::canonical_base_sha(&identity_fields.base_sha).to_string(),
                target_key: identity_fields.target_key,
                target_kind: identity_fields.target_kind,
                submission_id,
                agent_name: submission.agent_name().to_string(),
            });
            let mut result = json!({ "submission_id": submission_id });
            if let Some(url) = review_url {
                if let Some(fields) = result.as_object_mut() {
                    fields.insert("url".into(), json!(url));
                }
            }
            (
                StatusCode::OK,
                Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": result
                })),
            )
                .into_response()
        }
        Err(error) if error.code == "invalid_submission" => {
            rpc_error(&id, StatusCode::OK, INVALID_PARAMS, error.message)
        }
        Err(error) if error.code == "unknown_review_target" => {
            rpc_error(&id, StatusCode::OK, UNKNOWN_REVIEW_TARGET, error.message)
        }
        Err(error) => rpc_error(&id, StatusCode::OK, INTERNAL_ERROR, error.message),
    }
}

// The raw face's announce method: one strict params schema (identity
// fields and payload together), the shared unknown-repo gate, and the
// engine entry the MCP tool calls; refusals pass through like
// post_review's.
async fn handle_announce_review(
    state: TransportState,
    id: Value,
    params: Value,
    identity: AgentIdentity,
) -> Response {
    let params: AnnounceReviewParams = match serde_json::from_value(params) {
        Ok(params) => params,
        Err(error) => {
            return rpc_error(
                &id,
                StatusCode::OK,
                INVALID_PARAMS,
                format!("Invalid announce_review params: {error}"),
            );
        }
    };
    if params.target_kind != "worktree" && params.target_kind != "head" {
        return rpc_error(
            &id,
            StatusCode::OK,
            INVALID_PARAMS,
            r#"target_kind must be "worktree" or "head"."#,
        );
    }
    let known: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM repos WHERE path = ?")
        .bind(&params.repo_path)
        .fetch_one(&state.pool)
        .await
        .unwrap_or(0);
    if known == 0 {
        return rpc_error(
            &id,
            StatusCode::OK,
            UNKNOWN_REVIEW_TARGET,
            "No repository with that path is open in WorktreeView.",
        );
    }
    match announce_review_in_pool(
        &state.pool,
        &params.repo_path,
        &params.base_sha,
        &params.target_key,
        &params.target_kind,
        &params.head_sha,
        params.note.as_deref(),
        &RequestActor::Agent(identity.token_id),
        &state.request_changes,
    )
    .await
    {
        Ok(request) => {
            let mut request_value = match serde_json::to_value(&request) {
                Ok(value) => value,
                Err(error) => {
                    return rpc_error(
                        &id,
                        StatusCode::OK,
                        INTERNAL_ERROR,
                        format!("The review request could not be serialized: {error}"),
                    );
                }
            };
            if state.emit_deep_links {
                if let Some(fields) = request_value.as_object_mut() {
                    fields.insert(
                        "url".into(),
                        json!(crate::deep_link::build_request_url(request.id)),
                    );
                }
            }
            (
                StatusCode::OK,
                Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "request": request_value }
                })),
            )
                .into_response()
        }
        Err(error) if error.code == "invalid_request" => {
            rpc_error(&id, StatusCode::OK, INVALID_PARAMS, error.message)
        }
        Err(error) => rpc_error(&id, StatusCode::OK, INTERNAL_ERROR, error.message),
    }
}

async fn handle_refresh_repo(state: TransportState, id: Value, params: Value) -> Response {
    let params: RefreshRepoParams = match serde_json::from_value(params) {
        Ok(params) => params,
        Err(error) => {
            return rpc_error(&id, StatusCode::OK, INVALID_PARAMS, format!("Invalid refresh_repo params: {error}"));
        }
    };
    let known: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM repos WHERE path = ?")
        .bind(&params.repo_path)
        .fetch_one(&state.pool)
        .await
        .unwrap_or(0);
    if known == 0 {
        return rpc_error(
            &id,
            StatusCode::OK,
            UNKNOWN_REVIEW_TARGET,
            "No repository with that path is open in WorktreeView.",
        );
    }
    match refresh_repo(&state.pool, &params.repo_path, &state.refreshes).await {
        Ok(()) => (
            StatusCode::OK,
            Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "ok": true }
            })),
        )
            .into_response(),
        Err(error) => rpc_error(&id, StatusCode::OK, INTERNAL_ERROR, error.message),
    }
}

pub(crate) struct TransportHandle {
    shutdown: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<Result<(), String>>>,
}

impl TransportHandle {
    // Best-effort exit signal at app exit: the accept loop breaks within
    // one idle poll period.
    pub(crate) fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Relaxed);
    }

    // Full stop for restarts: signal, then wait for the thread so the
    // socket is released and config cleanup has run before a new
    // listener may rebind the same address. Bounded by one idle poll
    // period; connection tasks end with the runtime and an in-flight
    // request is cut at its next await rather than waited out.
    pub(crate) fn stop(mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }

    // Wait for the listener thread to exit and report its outcome so the
    // headless server can exit non-zero if the listener stops or fails.
    pub(crate) fn wait(mut self) -> Result<(), String> {
        let Some(thread) = self.thread.take() else {
            return Ok(());
        };
        match thread.join() {
            Ok(outcome) => outcome,
            Err(_) => Err("agent endpoint thread panicked".into()),
        }
    }
}

// The running listener's stop handle, held by the app so a restart can
// take the current listener out before binding a new one. The lock is
// async-aware and held across a whole restart so overlapping restart
// commands serialize instead of orphaning a listener outside the owner.
#[derive(Default)]
pub(crate) struct ListenerOwner(pub(crate) tokio::sync::Mutex<Option<TransportHandle>>);

#[derive(Debug, serde::Serialize, serde::Deserialize, PartialEq)]
struct EndpointDiscovery {
    port: u16,
    token: String,
}

// The endpoint payload is the whole config file today; later keys may join
// it. One name for every channel: with their default homes, debug and
// release builds do not share a directory, so they cannot read or delete
// each other's registration.
pub(crate) fn endpoint_config_path(data_dir: &Path) -> PathBuf {
    data_dir.join("config.json")
}

// A later-started instance may have overwritten the config file with its
// own registration; removing that would orphan its endpoint, so only delete
// a file that still describes this instance.
fn remove_endpoint_config_if_owned(path: &Path, port: u16, token: &str) {
    let Ok(payload) = std::fs::read(path) else {
        return;
    };
    if let Ok(discovery) = serde_json::from_slice::<EndpointDiscovery>(&payload) {
        if discovery.port == port && discovery.token == token {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn random_tmp_suffix() -> String {
    let mut bytes = [0u8; 8];
    if getrandom::fill(&mut bytes).is_ok() {
        let mut hex = String::with_capacity(16);
        for byte in bytes {
            use std::fmt::Write;
            let _ = write!(&mut hex, "{byte:02x}");
        }
        return hex;
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!("{nanos:x}")
}

fn open_unique_config_tmp(
    parent: &Path,
    mut make_name: impl FnMut() -> String,
) -> Result<(PathBuf, std::fs::File), String> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    for _ in 0..CONFIG_TMP_MAX_ATTEMPTS {
        let tmp_path = parent.join(make_name());
        match opts.open(&tmp_path) {
            Ok(file) => return Ok((tmp_path, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(format!("Could not write the endpoint config file: {error}"));
            }
        }
    }
    Err("Could not write the endpoint config file: too many temporary file collisions".into())
}

fn write_endpoint_config(path: &Path, port: u16, token: &str) -> Result<(), String> {
    use std::io::Write;
    let payload = serde_json::to_vec(&EndpointDiscovery { port, token: token.to_string() })
        .map_err(|error| format!("Could not serialize the endpoint config file: {error}"))?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let pid = std::process::id();
    let (tmp_path, mut file) = open_unique_config_tmp(parent, || {
        let seq = CONFIG_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nonce = random_tmp_suffix();
        format!("config.json.{pid}.{seq}.{nonce}.tmp")
    })?;
    if let Err(error) = file.write_all(&payload) {
        drop(file);
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("Could not write the endpoint config file: {error}"));
    }
    drop(file);
    if let Err(error) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("Could not write the endpoint config file: {error}"));
    }
    Ok(())
}

fn status_reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Content Too Large",
        417 => "Expectation Failed",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        _ => "",
    }
}

fn plain_error_response(status: StatusCode, message: &str) -> Response {
    (status, format!("{message}\n")).into_response()
}

// The only origins whose preflights the endpoint answers: the bundled
// webview's engine origins. Every webview fetch carries an Authorization
// header, so each one is preflighted, and without an answered preflight the
// engine refuses to send the request at all. Agents and other API clients
// send no Origin header and keep the header-free responses they see today.
const WEBVIEW_ORIGINS: [&str; 3] =
    ["tauri://localhost", "http://tauri.localhost", "https://tauri.localhost"];

// The reflected origin a response may carry for this request, or None when
// the caller is not an allow-listed webview on a webview-consumed face: the
// agent face and origin-less callers never get CORS headers.
fn webview_cors_origin<'a>(path: &str, origin: Option<&'a str>) -> Option<&'a str> {
    let origin = origin?;
    if !WEBVIEW_ORIGINS.contains(&origin) {
        return None;
    }
    if path == "/events" || path.starts_with("/api/") {
        return Some(origin);
    }
    None
}

// The preflight answer for a webview-consumed face: an empty 200 with the
// reflected origin, the one method the face needs, and the headers the
// webview's fetches send. The token stays the authentication boundary; this
// only lets the browser engine deliver the request at all.
fn preflight_response(origin: &str, face_method: &str) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin)
        .header(header::ACCESS_CONTROL_ALLOW_METHODS, face_method)
        .header(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            "Authorization, Content-Type",
        )
        .header(header::ACCESS_CONTROL_MAX_AGE, "600")
        .body(axum::body::Body::empty())
        .expect("static preflight response is representable")
}

// Attaches the reflected origin to a webview-consumed face's response: the
// engine checks the actual response too, not just the preflight.
fn with_webview_cors(response: Response, origin: Option<&str>) -> Response {
    let Some(origin) = origin else { return response };
    let (mut parts, body) = response.into_parts();
    parts.headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        header::HeaderValue::from_str(origin)
            .expect("an allow-listed origin is a valid header value"),
    );
    Response::from_parts(parts, body)
}

// Reads the socket until a complete HTTP/1.1 head is buffered; returns the
// head's length inside the buffer. The parse is httparse, hyper's own
// request parser: malformed heads and oversized heads are connection errors.
async fn read_request_head(
    stream: &mut tokio::net::TcpStream,
    buffer: &mut Vec<u8>,
) -> Result<usize, ()> {
    let mut chunk = [0u8; 4096];
    loop {
        let head_len = {
            let mut headers = [httparse::EMPTY_HEADER; 64];
            let mut parsed = httparse::Request::new(&mut headers);
            match parsed.parse(buffer) {
                Ok(httparse::Status::Complete(head_len)) => head_len,
                Ok(httparse::Status::Partial) => 0,
                Err(_) => return Err(()),
            }
        };
        if head_len > 0 {
            return Ok(head_len);
        }
        if buffer.len() > REQUEST_HEAD_LIMIT {
            return Err(());
        }
        let read = stream.read(&mut chunk).await.map_err(|_| ())?;
        if read == 0 {
            return Err(());
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BodyFraming {
    Empty,
    ContentLength(usize),
    Chunked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FramingError {
    BadRequest(&'static str),
    NotImplemented(&'static str),
}

enum BodyReadError {
    TooLarge,
    BadRequest(&'static str),
    Io,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExpectHeader {
    None,
    Continue,
    Unsupported,
}

fn parse_expect_header(version: Option<u8>, headers: &[httparse::Header<'_>]) -> ExpectHeader {
    if version != Some(1) {
        return ExpectHeader::None;
    }
    let mut saw_header = false;
    let mut saw_token = false;
    for header in headers {
        if !header.name.eq_ignore_ascii_case("expect") {
            continue;
        }
        saw_header = true;
        let Ok(value) = std::str::from_utf8(header.value) else {
            return ExpectHeader::Unsupported;
        };
        for token in value.split(',') {
            let trimmed = token.trim_ascii();
            if trimmed.is_empty() {
                continue;
            }
            saw_token = true;
            if !trimmed.eq_ignore_ascii_case("100-continue") {
                return ExpectHeader::Unsupported;
            }
        }
    }
    if !saw_header {
        ExpectHeader::None
    } else if saw_token {
        ExpectHeader::Continue
    } else {
        ExpectHeader::Unsupported
    }
}

fn parse_body_framing(
    version: Option<u8>,
    headers: &[httparse::Header<'_>],
) -> Result<BodyFraming, FramingError> {
    let mut transfer_encodings: Vec<&str> = Vec::new();
    let mut content_lengths: Vec<&str> = Vec::new();
    for header in headers {
        if header.name.eq_ignore_ascii_case("transfer-encoding") {
            let value = std::str::from_utf8(header.value)
                .map_err(|_| FramingError::BadRequest("Invalid framing header encoding."))?;
            transfer_encodings.push(value);
        } else if header.name.eq_ignore_ascii_case("content-length") {
            let value = std::str::from_utf8(header.value)
                .map_err(|_| FramingError::BadRequest("Invalid framing header encoding."))?;
            content_lengths.push(value);
        }
    }
    if !transfer_encodings.is_empty() && !content_lengths.is_empty() {
        return Err(FramingError::BadRequest(
            "Conflicting Transfer-Encoding and Content-Length headers.",
        ));
    }
    if !transfer_encodings.is_empty() {
        if version != Some(1) {
            return Err(FramingError::BadRequest("Transfer-Encoding requires HTTP/1.1."));
        }
        let mut codings: Vec<String> = Vec::new();
        for value in transfer_encodings {
            for item in value.split(',') {
                let trimmed = item.trim_ascii();
                if !trimmed.is_empty() {
                    codings.push(trimmed.to_ascii_lowercase());
                }
            }
        }
        if codings.is_empty() {
            return Err(FramingError::BadRequest("Malformed Transfer-Encoding header."));
        }
        if codings.iter().filter(|coding| coding.as_str() == "chunked").count() > 1 {
            return Err(FramingError::BadRequest("Duplicate chunked Transfer-Encoding."));
        }
        if codings.len() == 1 && codings[0] == "chunked" {
            return Ok(BodyFraming::Chunked);
        }
        return Err(FramingError::NotImplemented("Unsupported Transfer-Encoding."));
    }
    if !content_lengths.is_empty() {
        let mut parsed_len: Option<usize> = None;
        for value in content_lengths {
            for item in value.split(',') {
                let trimmed = item.trim_ascii();
                if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(FramingError::BadRequest(
                        "Malformed or conflicting Content-Length header.",
                    ));
                }
                let len = trimmed.parse::<usize>().map_err(|_| {
                    FramingError::BadRequest("Malformed or conflicting Content-Length header.")
                })?;
                if let Some(prev) = parsed_len {
                    if prev != len {
                        return Err(FramingError::BadRequest(
                            "Malformed or conflicting Content-Length header.",
                        ));
                    }
                } else {
                    parsed_len = Some(len);
                }
            }
        }
        return match parsed_len {
            Some(len) => Ok(BodyFraming::ContentLength(len)),
            None => Err(FramingError::BadRequest(
                "Malformed or conflicting Content-Length header.",
            )),
        };
    }
    Ok(BodyFraming::Empty)
}

// One connection's parsed head, kept so the request can be routed and
// authenticated before any body bytes are read.
struct RequestHead {
    buffer: Vec<u8>,
    head_len: usize,
    method: String,
    path: String,
    origin: Option<String>,
    bearer_secret: Option<String>,
    framing: Result<BodyFraming, FramingError>,
    expect: ExpectHeader,
}

// Reads the socket until a complete HTTP/1.1 head is buffered and parsed;
// malformed heads and oversized heads are connection errors.
async fn read_request_head_full(
    stream: &mut tokio::net::TcpStream,
) -> Result<RequestHead, ()> {
    let mut buffer: Vec<u8> = Vec::with_capacity(1024);
    let head_len = read_request_head(stream, &mut buffer).await.map_err(|_| ())?;
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut parsed = httparse::Request::new(&mut headers);
    let httparse::Status::Complete(_) = parsed
        .parse(&buffer)
        .map_err(|_| ())?
    else {
        return Err(());
    };
    let method = parsed.method.unwrap_or("").to_string();
    let path = parsed.path.unwrap_or("/").to_string();
    let origin = parsed
        .headers
        .iter()
        .find(|header| header.name.eq_ignore_ascii_case("origin"))
        .and_then(|header| std::str::from_utf8(header.value).ok())
        .map(str::to_string);
    let bearer_secret = parsed
        .headers
        .iter()
        .find(|header| header.name.eq_ignore_ascii_case("authorization"))
        .and_then(|header| std::str::from_utf8(header.value).ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::to_string);
    let framing = parse_body_framing(parsed.version, parsed.headers);
    let expect = parse_expect_header(parsed.version, parsed.headers);
    Ok(RequestHead { buffer, head_len, method, path, origin, bearer_secret, framing, expect })
}

async fn write_continue(stream: &mut tokio::net::TcpStream) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await?;
    stream.flush().await
}

async fn read_fixed_body(
    stream: &mut tokio::net::TcpStream,
    buffer: &mut Vec<u8>,
    head_len: usize,
    content_length: usize,
) -> Result<Vec<u8>, BodyReadError> {
    if content_length > TRANSPORT_BODY_GUARD_BYTES {
        return Err(BodyReadError::TooLarge);
    }
    buffer.drain(..head_len);
    let mut scratch = [0u8; 4096];
    while buffer.len() < content_length {
        let remaining = content_length - buffer.len();
        let to_read = remaining.min(scratch.len());
        let read = stream
            .read(&mut scratch[..to_read])
            .await
            .map_err(|_| BodyReadError::Io)?;
        if read == 0 {
            return Err(BodyReadError::Io);
        }
        buffer.extend_from_slice(&scratch[..read]);
    }
    buffer.truncate(content_length);
    Ok(std::mem::take(buffer))
}

async fn read_more_chunked(
    stream: &mut tokio::net::TcpStream,
    leftover: &mut Vec<u8>,
    scratch: &mut [u8],
) -> Result<(), BodyReadError> {
    let read = stream.read(scratch).await.map_err(|_| BodyReadError::Io)?;
    if read == 0 {
        return Err(BodyReadError::BadRequest("Unexpected EOF in chunked body."));
    }
    leftover.extend_from_slice(&scratch[..read]);
    Ok(())
}

async fn read_chunked_body(
    stream: &mut tokio::net::TcpStream,
    leftover: &mut Vec<u8>,
    limit: usize,
) -> Result<Vec<u8>, BodyReadError> {
    let mut decoded = Vec::new();
    let mut scratch = [0u8; 4096];
    loop {
        let (consumed, chunk_size) = loop {
            if leftover.is_empty() {
                read_more_chunked(stream, leftover, &mut scratch).await?;
                continue;
            }
            // httparse 1.10.1 accepts empty/extension-only lines as size 0,
            // so enforce RFC 9112's leading 1*HEXDIG before parsing.
            if !leftover[0].is_ascii_hexdigit() {
                return Err(BodyReadError::BadRequest("Malformed chunk size."));
            }
            match httparse::parse_chunk_size(leftover) {
                Ok(httparse::Status::Complete((consumed, size))) => {
                    if consumed > REQUEST_HEAD_LIMIT {
                        return Err(BodyReadError::BadRequest("Chunk header line too long."));
                    }
                    break (consumed, size);
                }
                Ok(httparse::Status::Partial) => {
                    if leftover.len() > REQUEST_HEAD_LIMIT {
                        return Err(BodyReadError::BadRequest("Chunk header line too long."));
                    }
                    read_more_chunked(stream, leftover, &mut scratch).await?;
                }
                Err(_) => return Err(BodyReadError::BadRequest("Malformed chunk size.")),
            }
        };
        leftover.drain(..consumed);

        if chunk_size == 0 {
            let mut trailer_bytes: usize = 0;
            loop {
                let line_end = loop {
                    if let Some(pos) = leftover.iter().position(|&b| b == b'\r' || b == b'\n') {
                        if leftover[pos] == b'\n' {
                            return Err(BodyReadError::BadRequest("Malformed chunk trailer."));
                        }
                        if pos + 1 >= leftover.len() {
                            if trailer_bytes.saturating_add(leftover.len()) > REQUEST_HEAD_LIMIT {
                                return Err(BodyReadError::BadRequest("Chunk trailers too large."));
                            }
                            read_more_chunked(stream, leftover, &mut scratch).await?;
                            continue;
                        }
                        if leftover[pos + 1] != b'\n' {
                            return Err(BodyReadError::BadRequest("Malformed chunk trailer."));
                        }
                        break pos;
                    }
                    if trailer_bytes.saturating_add(leftover.len()) > REQUEST_HEAD_LIMIT {
                        return Err(BodyReadError::BadRequest("Chunk trailers too large."));
                    }
                    read_more_chunked(stream, leftover, &mut scratch).await?;
                };
                let line_len = line_end + 2;
                trailer_bytes = trailer_bytes.saturating_add(line_len);
                if trailer_bytes > REQUEST_HEAD_LIMIT {
                    return Err(BodyReadError::BadRequest("Chunk trailers too large."));
                }
                leftover.drain(..line_len);
                if line_end == 0 {
                    return Ok(decoded);
                }
            }
        }

        if (decoded.len() as u64).saturating_add(chunk_size) > limit as u64 {
            return Err(BodyReadError::TooLarge);
        }
        let chunk_len = usize::try_from(chunk_size).map_err(|_| BodyReadError::TooLarge)?;
        let take_from_leftover = leftover.len().min(chunk_len);
        decoded.extend_from_slice(&leftover[..take_from_leftover]);
        leftover.drain(..take_from_leftover);
        let mut remaining = chunk_len - take_from_leftover;
        while remaining > 0 {
            let to_read = remaining.min(scratch.len());
            let read = stream
                .read(&mut scratch[..to_read])
                .await
                .map_err(|_| BodyReadError::Io)?;
            if read == 0 {
                return Err(BodyReadError::BadRequest("Unexpected EOF in chunked body."));
            }
            decoded.extend_from_slice(&scratch[..read]);
            remaining -= read;
        }
        while leftover.len() < 2 {
            read_more_chunked(stream, leftover, &mut scratch).await?;
        }
        if &leftover[..2] != b"\r\n" {
            return Err(BodyReadError::BadRequest("Missing CRLF after chunk data."));
        }
        leftover.drain(..2);
    }
}

// One connection: each I/O phase is bounded independently by the stall
// limit while handler execution gets the wider fetch-safe ceiling, and
// authentication runs before any request body bytes are read.
async fn serve_connection(
    mut stream: tokio::net::TcpStream,
    state: TransportState,
    sse_permits: Arc<Semaphore>,
) {
    let mut head =
        match tokio::time::timeout(CONNECTION_STALL_LIMIT, read_request_head_full(&mut stream)).await
        {
            Ok(Ok(head)) => head,
            _ => return,
        };
    let path = head.path.split('?').next().unwrap_or("/").to_string();
    let cors_origin = webview_cors_origin(&path, head.origin.as_deref());
    if head.method == "GET" && path == "/events" && state.events.is_some() {
        stream_events(&mut stream, &state, head.bearer_secret, cors_origin, &sse_permits).await;
        return;
    }
    if head.method == "OPTIONS" {
        // A preflight for a webview-consumed face is answered here so
        // the engine sends the real request; every other OPTIONS keeps
        // the plain answers below.
        if let Some(origin) = cors_origin {
            let face_method = if path == "/events" { "GET" } else { "POST" };
            let _ = tokio::time::timeout(
                CONNECTION_STALL_LIMIT,
                write_response(
                    &mut stream,
                    preflight_response(origin, face_method),
                    RESPONSE_BODY_LIMIT,
                ),
            )
            .await;
            return;
        }
    }
    if head.method != "POST" {
        let response = if path == "/" || path == "/mcp" || path.starts_with("/api/") {
            plain_error_response(
                StatusCode::METHOD_NOT_ALLOWED,
                "POST /, POST /mcp, and POST /api/<command> are the endpoints",
            )
        } else {
            plain_error_response(
                StatusCode::NOT_FOUND,
                "POST /, POST /mcp, and POST /api/<command> are the endpoints",
            )
        };
        let _ = tokio::time::timeout(
            CONNECTION_STALL_LIMIT,
            write_response(&mut stream, response, RESPONSE_BODY_LIMIT),
        )
        .await;
        return;
    }
    if path != "/" && path != "/mcp" && !path.starts_with("/api/") {
        let response = plain_error_response(
            StatusCode::NOT_FOUND,
            "POST /, POST /mcp, and POST /api/<command> are the endpoints",
        );
        let _ = tokio::time::timeout(
            CONNECTION_STALL_LIMIT,
            write_response(&mut stream, response, RESPONSE_BODY_LIMIT),
        )
        .await;
        return;
    }
    let framing = match head.framing {
        Ok(framing) => framing,
        Err(FramingError::BadRequest(msg)) => {
            let response = with_webview_cors(
                plain_error_response(StatusCode::BAD_REQUEST, msg),
                cors_origin,
            );
            let _ = tokio::time::timeout(
                CONNECTION_STALL_LIMIT,
                write_response(&mut stream, response, RESPONSE_BODY_LIMIT),
            )
            .await;
            return;
        }
        Err(FramingError::NotImplemented(msg)) => {
            let response = with_webview_cors(
                plain_error_response(StatusCode::NOT_IMPLEMENTED, msg),
                cors_origin,
            );
            let _ = tokio::time::timeout(
                CONNECTION_STALL_LIMIT,
                write_response(&mut stream, response, RESPONSE_BODY_LIMIT),
            )
            .await;
            return;
        }
    };
    let actor = match tokio::time::timeout(
        CONNECTION_STALL_LIMIT,
        authorize_request(&state, &path, head.bearer_secret.as_deref()),
    )
    .await
    {
        Ok(Ok(actor)) => actor,
        Ok(Err(response)) => {
            let _ = tokio::time::timeout(
                CONNECTION_STALL_LIMIT,
                write_response(
                    &mut stream,
                    with_webview_cors(response, cors_origin),
                    RESPONSE_BODY_LIMIT,
                ),
            )
            .await;
            return;
        }
        Err(_) => return,
    };
    if matches!(framing, BodyFraming::ContentLength(len) if len > TRANSPORT_BODY_GUARD_BYTES) {
        let response = with_webview_cors(too_large_response(), cors_origin);
        let _ = tokio::time::timeout(
            CONNECTION_STALL_LIMIT,
            write_response(&mut stream, response, RESPONSE_BODY_LIMIT),
        )
        .await;
        return;
    }
    match head.expect {
        ExpectHeader::Unsupported => {
            let response = with_webview_cors(
                plain_error_response(
                    StatusCode::EXPECTATION_FAILED,
                    "Unsupported Expect header.",
                ),
                cors_origin,
            );
            let _ = tokio::time::timeout(
                CONNECTION_STALL_LIMIT,
                write_response(&mut stream, response, RESPONSE_BODY_LIMIT),
            )
            .await;
            return;
        }
        ExpectHeader::Continue => {
            let needs_continue = match framing {
                BodyFraming::Empty => false,
                BodyFraming::ContentLength(len) => len > 0 && head.buffer.len() == head.head_len,
                BodyFraming::Chunked => head.buffer.len() == head.head_len,
            };
            if needs_continue
                && !matches!(
                    tokio::time::timeout(CONNECTION_STALL_LIMIT, write_continue(&mut stream)).await,
                    Ok(Ok(()))
                )
            {
                return;
            }
        }
        ExpectHeader::None => {}
    }
    let body = match tokio::time::timeout(CONNECTION_STALL_LIMIT, async {
        match framing {
            BodyFraming::Empty => Ok(Vec::new()),
            BodyFraming::ContentLength(len) => {
                read_fixed_body(&mut stream, &mut head.buffer, head.head_len, len).await
            }
            BodyFraming::Chunked => {
                head.buffer.drain(..head.head_len);
                read_chunked_body(&mut stream, &mut head.buffer, TRANSPORT_BODY_GUARD_BYTES).await
            }
        }
    })
    .await
    {
        Ok(Ok(body)) => body,
        Ok(Err(BodyReadError::TooLarge)) => {
            let response = with_webview_cors(too_large_response(), cors_origin);
            let _ = tokio::time::timeout(
                CONNECTION_STALL_LIMIT,
                write_response(&mut stream, response, RESPONSE_BODY_LIMIT),
            )
            .await;
            return;
        }
        Ok(Err(BodyReadError::BadRequest(msg))) => {
            let response = with_webview_cors(
                plain_error_response(StatusCode::BAD_REQUEST, msg),
                cors_origin,
            );
            let _ = tokio::time::timeout(
                CONNECTION_STALL_LIMIT,
                write_response(&mut stream, response, RESPONSE_BODY_LIMIT),
            )
            .await;
            return;
        }
        Ok(Err(BodyReadError::Io)) | Err(_) => return,
    };
    if framing != BodyFraming::Empty {
        match tokio::time::timeout(
            CONNECTION_STALL_LIMIT,
            verify_actor_live(&state, &path, &actor, head.bearer_secret.as_deref()),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(response)) => {
                let _ = tokio::time::timeout(
                    CONNECTION_STALL_LIMIT,
                    write_response(
                        &mut stream,
                        with_webview_cors(*response, cors_origin),
                        RESPONSE_BODY_LIMIT,
                    ),
                )
                .await;
                return;
            }
            Err(_) => return,
        }
    }
    let response = match tokio::time::timeout(
        HANDLER_TIMEOUT,
        handle_authenticated(state, &path, actor, &body),
    )
    .await
    {
        Ok(response) => response,
        Err(_) => {
            log::warn!("agent endpoint handler timed out on {}", path);
            return;
        }
    };
    let _ = tokio::time::timeout(
        CONNECTION_STALL_LIMIT,
        write_response(
            &mut stream,
            with_webview_cors(response, cors_origin),
            response_body_limit(&path),
        ),
    )
    .await;
}

// GET /events: the same bearer gate (strictly before SSE permit acquisition),
// then the push-event stream. Every write is bounded by SSE_IDLE_LIMIT so a
// stalled subscriber releases its connection and SSE permits cleanly.
async fn stream_events(
    stream: &mut tokio::net::TcpStream,
    state: &TransportState,
    bearer_secret: Option<String>,
    cors_origin: Option<&str>,
    sse_permits: &Arc<Semaphore>,
) {
    match tokio::time::timeout(
        CONNECTION_STALL_LIMIT,
        authenticate(state, bearer_secret.as_deref()),
    )
    .await
    {
        Ok(Some(_)) => {}
        Ok(None) => {
            // The presented secret is never logged, only the miss.
            log::warn!("agent endpoint rejected an unauthorized request to /events");
            let response = with_webview_cors(unauthorized_response(), cors_origin);
            let _ = tokio::time::timeout(
                SSE_IDLE_LIMIT,
                write_response(stream, response, RESPONSE_BODY_LIMIT),
            )
            .await;
            return;
        }
        Err(_) => return,
    }
    let Ok(_sse_permit) = sse_permits.clone().try_acquire_owned() else {
        log::warn!("agent endpoint SSE connection limit reached; rejecting /events");
        let response = with_webview_cors(
            plain_error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "Too many active event streams.",
            ),
            cors_origin,
        );
        let _ = tokio::time::timeout(
            SSE_IDLE_LIMIT,
            write_response(stream, response, RESPONSE_BODY_LIMIT),
        )
        .await;
        return;
    };
    let Some(events) = &state.events else { return };
    let mut receiver = events.subscribe();
    let head = event_stream_head_bytes(cors_origin);
    if write_sse_bytes_bounded(stream, head.as_bytes(), SSE_IDLE_LIMIT).await.is_err() {
        return;
    }
    let mut last_write = tokio::time::Instant::now();
    loop {
        tokio::select! {
            pushed = receiver.recv() => match pushed {
                Ok(event) => {
                    let Ok(frame) = format_push_event(&event) else {
                        return;
                    };
                    if write_sse_bytes_bounded(stream, frame.as_bytes(), SSE_IDLE_LIMIT)
                        .await
                        .is_err()
                    {
                        return;
                    }
                    last_write = tokio::time::Instant::now();
                }
                // A subscriber that fell behind by more than the channel
                // capacity, or a shut-down sender, ends the stream.
                Err(broadcast::error::RecvError::Lagged(_)) => return,
                Err(broadcast::error::RecvError::Closed) => return,
            },
            _ = tokio::time::sleep_until(last_write + SSE_KEEPALIVE_PERIOD) => {
                if write_sse_bytes_bounded(stream, b": keepalive\n\n", SSE_IDLE_LIMIT)
                    .await
                    .is_err()
                {
                    return;
                }
                last_write = tokio::time::Instant::now();
            }
        }
    }
}

// The SSE head is written once; the connection stays open while the
// subscriber keeps up. A webview's stream carries the reflected origin so
// the engine hands the stream to the fetch reader; origin-less callers keep
// the bare SSE head.
fn event_stream_head_bytes(cors_origin: Option<&str>) -> String {
    let cors = cors_origin
        .map(|origin| format!("access-control-allow-origin: {origin}\r\n"))
        .unwrap_or_default();
    format!("{}{cors}content-type: text/event-stream\r\n\r\n", status_line(StatusCode::OK))
}

fn format_push_event(event: &PushEvent) -> Result<String, ()> {
    let data = serde_json::to_string(&event.payload).map_err(|_| ())?;
    Ok(format!("event: {}\ndata: {}\n\n", event.kind, data))
}

async fn write_sse_bytes_bounded<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    bytes: &[u8],
    limit: Duration,
) -> Result<(), ()> {
    use tokio::io::AsyncWriteExt;
    tokio::time::timeout(limit, async {
        writer.write_all(bytes).await.map_err(|_| ())?;
        writer.flush().await.map_err(|_| ())
    })
    .await
    .map_err(|_| ())?
}

fn status_line(status: StatusCode) -> String {
    format!("HTTP/1.1 {} {}\r\n", status.as_u16(), status_reason(status.as_u16()))
}

// The body limit rides with the route: the command API serves Git-derived
// reads, the other faces small answers.
fn response_body_limit(path: &str) -> usize {
    if path.starts_with("/api/") {
        COMMAND_BODY_LIMIT
    } else {
        RESPONSE_BODY_LIMIT
    }
}

async fn write_response(
    stream: &mut tokio::net::TcpStream,
    response: Response,
    body_limit: usize,
) -> Result<(), ()> {
    use tokio::io::AsyncWriteExt;
    let (parts, body) = response.into_parts();
    let body = to_bytes(body, body_limit).await.map_err(|_| ())?;
    let mut head = status_line(parts.status);
    for (name, value) in &parts.headers {
        let name = name.as_str();
        if matches!(name, "content-length" | "transfer-encoding" | "connection") {
            continue;
        }
        let Ok(value) = value.to_str() else { continue };
        head.push_str(name);
        head.push_str(": ");
        head.push_str(value);
        head.push_str("\r\n");
    }
    head.push_str("connection: close\r\n");
    head.push_str(&format!("content-length: {}\r\n\r\n", body.len()));
    stream.write_all(head.as_bytes()).await.map_err(|_| ())?;
    stream.write_all(&body).await.map_err(|_| ())?;
    stream.flush().await.map_err(|_| ())
}

// One startup attempt for the agent endpoint, driven by the Settings MCP
// keys. Nothing except a broken runtime/thread environment fails app
// startup: a disabled listener serves nothing, and a failed bind is a
// normal user-visible condition that never writes a config file or
// provisions a default token, so nothing advertises a dead endpoint.
// On a successful bind the same startup path provisions the default
// token and writes the config file with its secret. The status
// handle is shared across restarts and reset from the config on every
// call.
pub(crate) async fn start(
    pool: SqlitePool,
    deps: TransportDeps,
    config: ListenerConfig,
    status: McpStatusHandle,
) -> Result<Option<TransportHandle>, String> {
    start_with_events(pool, deps, config, status, None).await
}

// The server binary's start: the same listener start path with the push
// events also fanned out to SSE subscribers through the given channel.
pub(crate) async fn start_with_events(
    pool: SqlitePool,
    deps: TransportDeps,
    config: ListenerConfig,
    status: McpStatusHandle,
    events: Option<broadcast::Sender<PushEvent>>,
) -> Result<Option<TransportHandle>, String> {
    status.reset_from_config(&config);
    let TransportDeps { data_dir, arrivals, refreshes, comment_changes, request_changes } = deps;
    let emit_deep_links = events.is_none();
    let state = TransportState {
        pool,
        arrivals,
        refreshes,
        comment_changes,
        request_changes,
        status: status.clone(),
        events,
        emit_deep_links,
    };
    if !config.enabled {
        return Ok(None);
    }
    let listener = match std::net::TcpListener::bind((config.address.as_str(), config.port)) {
        Ok(listener) => listener,
        Err(error) => {
            let host_port = format_host_port(&config.address, config.port);
            log::warn!("agent endpoint bind failed on {host_port}");
            status.set(
                false,
                Some(format!("Could not bind the agent endpoint to {host_port}: {error}")),
            );
            return Ok(None);
        }
    };
    // tokio::net::TcpListener::from_std leaves the socket mode to the
    // caller; without this, accept runs blocking inside the future's poll
    // and an idle listener sits in the kernel beyond the reach of timers,
    // the exit flag, and every restart join.
    listener
        .set_nonblocking(true)
        .map_err(|error| format!("Could not ready the agent endpoint socket: {error}"))?;
    let port = listener
        .local_addr()
        .map_err(|error| format!("Could not resolve the agent endpoint port: {error}"))?
        .port();
    status.lock_status().port = port;
    log::info!("agent endpoint listening on {}", format_host_port(&config.address, port));
    // Provisioning and discovery come after the bind and stay one unit: if
    // either fails, the bound listener shuts and the error surfaces in the
    // Settings MCP section without a config file advertising it.
    let default_secret = match provision_default_token_in_pool(&state.pool).await {
        Ok(secret) => secret,
        Err(error) => {
            status.set(
                false,
                Some(format!("Could not provision the default agent token: {}", error.message)),
            );
            return Ok(None);
        }
    };
    let config_path = endpoint_config_path(&data_dir);
    if let Err(error) = write_endpoint_config(&config_path, port, &default_secret) {
        status.set(false, Some(error));
        return Ok(None);
    }
    status.set(true, None);
    let shutdown = Arc::new(AtomicBool::new(false));
    let exit = Arc::clone(&shutdown);
    // The listener runs on its own single-thread runtime on a dedicated
    // thread and serves connections as spawned tasks: every handler is
    // IO-bound, so tasks interleave, and an open SSE stream never gates
    // accepts or other connections. Per-connection caps (head size, header
    // count, body guard, stall timeout) hold inside each task.
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            let message = format!("Could not start the agent endpoint runtime: {error}");
            remove_endpoint_config_if_owned(&config_path, port, &default_secret);
            status.set(false, Some(message.clone()));
            return Err(message);
        }
    };
    let failure_config = config_path.clone();
    let failure_secret = default_secret.clone();
    let failure_status = status.clone();
    let failure_port = port;
    let connection_permits = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNECTIONS));
    let sse_permits = Arc::new(Semaphore::new(MAX_SSE_CONNECTIONS));
    let thread = std::thread::Builder::new()
        .name("agent-endpoint".into())
        .spawn(move || -> Result<(), String> {
            runtime.block_on(async move {
                let Ok(listener) = tokio::net::TcpListener::from_std(listener) else {
                    let message = "Could not adopt the bound listener socket.".to_string();
                    remove_endpoint_config_if_owned(&config_path, port, &default_secret);
                    state.status.set(false, Some(message.clone()));
                    return Err(message);
                };
                // The exit flag is checked on an accept deadline rather
                // than across a dedicated wake: shutdown then costs at
                // most one poll period plus any in-flight request,
                // which restarts rely on before rebinding the port.
                loop {
                    if exit.load(Ordering::Relaxed) {
                        break;
                    }
                    match tokio::time::timeout(ACCEPT_POLL, listener.accept()).await {
                        Ok(Ok((stream, _))) => {
                            let Ok(permit) = connection_permits.clone().try_acquire_owned() else {
                                log::warn!("agent endpoint connection limit reached; dropping socket");
                                drop(stream);
                                continue;
                            };
                            // Each connection is its own task on this
                            // single-threaded runtime: IO-bound work
                            // interleaves, so one open SSE stream cannot
                            // stall accepts or other connections.
                            let state = state.clone();
                            let sse_permits = Arc::clone(&sse_permits);
                            tokio::spawn(async move {
                                let _permit = permit;
                                serve_connection(stream, state, sse_permits).await;
                            });
                        }
                        Ok(Err(error)) => {
                            log::warn!("agent endpoint accept error: {error}");
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                        Err(_) => continue,
                    }
                }
                remove_endpoint_config_if_owned(&config_path, port, &default_secret);
                state.status.set(false, None);
                Ok(())
            })
        })
        .map_err(|error| {
            // A dead thread must not leave a config file advertising the
            // bound endpoint or a status claiming it is running.
            remove_endpoint_config_if_owned(&failure_config, failure_port, &failure_secret);
            let message = format!("Could not start the agent endpoint thread: {error}");
            failure_status.set(false, Some(message.clone()));
            message
        })?;
    Ok(Some(TransportHandle { shutdown, thread: Some(thread) }))
}

// Stops the owned listener and starts a fresh one from the given config,
// reusing the same status handle. The old thread is joined before the new
// bind so a same-address restart cannot collide with its own predecessor;
// an in-flight request finishes first, bounded by the stall limit. The
// owner lock spans the whole sequence, so overlapping restart commands
// serialize instead of racing the take and the store.
pub(crate) async fn restart(
    pool: SqlitePool,
    deps: &TransportDeps,
    config: ListenerConfig,
    status: McpStatusHandle,
    owner: &ListenerOwner,
) -> Result<ListenerStatus, String> {
    let mut owned = owner.0.lock().await;
    if let Some(stopping) = owned.take() {
        // The join is a blocking wait on a dedicated thread so the async
        // caller never blocks the runtime.
        let _ = tokio::task::spawn_blocking(move || stopping.stop()).await;
    }
    let handle = start(pool, deps.clone(), config, status.clone()).await?;
    *owned = handle;
    drop(owned);
    Ok(status.lock_status().clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::create_agent_token_in_pool;
    use crate::testutil::{seed_repo, test_pool};
    use axum::body::Body;
    use std::sync::Mutex;

    fn noop_refreshes() -> RefreshSink {
        Arc::new(|_| {})
    }

    fn noop_comment_changes() -> CommentSink {
        Arc::new(|_| {})
    }

    fn noop_request_changes() -> RequestChangeSink {
        Arc::new(|_| {})
    }

    fn dummy_status() -> McpStatusHandle {
        McpStatusHandle(Arc::new(Mutex::new(ListenerStatus {
            enabled: true,
            running: true,
            address: "127.0.0.1".into(),
            port: 0,
            error: None,
            config_path: String::new(),
            skill_dir: String::new(),
        })))
    }

    fn test_config(port: u16) -> ListenerConfig {
        ListenerConfig { enabled: true, address: "127.0.0.1".into(), port }
    }

    fn test_deps(
        dir: &std::path::Path,
        arrivals: ArrivalSink,
        refreshes: RefreshSink,
        comment_changes: CommentSink,
    ) -> TransportDeps {
        TransportDeps {
            data_dir: dir.to_path_buf(),
            arrivals,
            refreshes,
            comment_changes,
            request_changes: noop_request_changes(),
        }
    }

    // A handler state authenticated by a real token row: the pool-backed
    // lookup replaces the old boot-token comparison, so tests hold the
    // secret of the token they created.
    async fn test_state(pool: SqlitePool, arrivals: ArrivalSink) -> (TransportState, String) {
        let secret = create_agent_token_in_pool(&pool, "test-agent").await.unwrap().secret;
        let state = TransportState {
            pool,
            arrivals,
            refreshes: noop_refreshes(),
            comment_changes: noop_comment_changes(),
            request_changes: noop_request_changes(),
            status: dummy_status(),
            events: None,
            emit_deep_links: true,
        };
        (state, secret)
    }

    fn recording_sink() -> (ArrivalSink, Arc<Mutex<Vec<SubmissionArrival>>>) {
        let received: Arc<Mutex<Vec<SubmissionArrival>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&received);
        (Arc::new(move |arrival| sink.lock().unwrap().push(arrival)), received)
    }

    // The emitted payload is the webview's contract: the row's key is
    // `request_id`, not the struct's internal `id` field name, and the
    // narrating event kind rides along (null when the mutation updated in
    // place without narrating).
    #[test]
    fn request_change_serializes_with_the_webview_payload_keys() {
        let change = RequestChange {
            id: 3,
            repo_path: "/demo".into(),
            base_sha: "base".into(),
            target_key: "/demo".into(),
            target_kind: "worktree".into(),
            status: "requested".into(),
            event: Some("request_created".into()),
        };
        assert_eq!(
            serde_json::to_value(&change).unwrap(),
            json!({
                "request_id": 3,
                "repo_path": "/demo",
                "base_sha": "base",
                "target_key": "/demo",
                "target_kind": "worktree",
                "status": "requested",
                "event": "request_created",
            })
        );
        let silent = RequestChange { event: None, ..change };
        assert_eq!(serde_json::to_value(&silent).unwrap()["event"], Value::Null);
    }

    fn recording_refreshes() -> (RefreshSink, Arc<Mutex<Vec<String>>>) {
        let received: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&received);
        (
            Arc::new(move |repo_path: &str| sink.lock().unwrap().push(repo_path.to_string())),
            received,
        )
    }

    async fn post(state: TransportState, token: Option<&str>, body: &str) -> (StatusCode, Value) {
        let mut builder = Request::builder().method("POST").uri("/");
        if let Some(token) = token {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        builder = builder.header(header::CONTENT_TYPE, "application/json");
        let request = builder.body(Body::from(body.to_string())).unwrap();
        let response = handle(State(state), request).await;
        let status = response.status();
        let payload = to_bytes(response.into_body(), RESPONSE_BODY_LIMIT).await.unwrap();
        (status, serde_json::from_slice(&payload).unwrap())
    }

    fn rpc_body(id: Value, method: &str, params: Value) -> String {
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }).to_string()
    }

    // POSTs to a command-API route through the same handler the socket
    // serves; auth lives in handle(), so no listener is needed here.
    async fn post_api(
        state: TransportState,
        token: Option<&str>,
        path: &str,
        body: &str,
    ) -> (StatusCode, Value) {
        let (status, raw) = post_api_raw(state, token, path, body).await;
        (status, serde_json::from_slice(raw.as_bytes()).unwrap())
    }

    async fn post_api_raw(
        state: TransportState,
        token: Option<&str>,
        path: &str,
        body: &str,
    ) -> (StatusCode, String) {
        let mut builder = Request::builder().method("POST").uri(path);
        if let Some(token) = token {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        builder = builder.header(header::CONTENT_TYPE, "application/json");
        let request = builder.body(Body::from(body.to_string())).unwrap();
        let response = handle(State(state), request).await;
        let status = response.status();
        let payload = to_bytes(response.into_body(), RESPONSE_BODY_LIMIT).await.unwrap();
        (status, String::from_utf8_lossy(&payload).into_owned())
    }

    // One admin and one plain member, with live bearer secrets.
    async fn admin_and_member(pool: &SqlitePool) -> (String, String) {
        let admin = crate::identity::create_first_admin_in_pool(pool, "ops").await.unwrap();
        let member = crate::identity::create_user_in_pool(pool, "dana").await.unwrap();
        (admin.secret, member.secret)
    }

    fn review_params(repo_path: &str) -> Value {
        json!({
            "repo_path": repo_path,
            "base_sha": "base",
            "target_key": "/demo",
            "target_kind": "worktree",
            "agent_name": "reviewer-bot",
            "agent_model": "test-model",
            "command_context": null,
            "sections": [{ "kind": "brief", "title": "Summary", "body": "All good." }],
            "findings": [
                { "title": "Note", "body": "body", "file": null, "start": null, "end": null, "priority": "P1" }
            ]
        })
    }

    #[test]
    fn config_file_round_trips_port_and_token() {
        let dir = crate::testutil::test_path("transport-discovery");
        std::fs::create_dir_all(&dir).unwrap();
        let path = endpoint_config_path(&dir);
        write_endpoint_config(&path, 45123, "abc123").unwrap();
        let parsed: EndpointDiscovery =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(parsed, EndpointDiscovery { port: 45123, token: "abc123".into() });
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "the config file must be owner-only");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Exit cleanup must not evict a registration another instance wrote;
    // a stale file is survivable (clients re-read on refusal), an orphaned
    // live endpoint is not.
    #[test]
    fn config_file_is_removed_only_when_owned() {
        let dir = crate::testutil::test_path("transport-discovery-owned");
        std::fs::create_dir_all(&dir).unwrap();
        let path = endpoint_config_path(&dir);
        write_endpoint_config(&path, 45123, "abc123").unwrap();

        remove_endpoint_config_if_owned(&path, 1, "other-token");
        assert!(path.exists(), "a foreign registration must survive");
        remove_endpoint_config_if_owned(&path, 45123, "abc123");
        assert!(!path.exists(), "an owned registration is removed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Auth is the listener's own gate: a missing, wrong, or deleted secret
    // answers the same 401/-32001 shape, a valid one authenticates, and its
    // use is recorded on the token row.
    #[tokio::test]
    async fn valid_secret_authenticates_and_missing_wrong_or_deleted_are_unauthorized() {
        let pool = test_pool().await;
        seed_repo(&pool, "/demo").await;
        let (state, secret) = test_state(pool.clone(), Arc::new(|_| {})).await;
        let body = rpc_body(json!(1), "post_review", review_params("/demo"));
        let (status, payload) = post(state.clone(), None, &body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(payload["error"]["code"], UNAUTHORIZED);
        let (status, payload) = post(state.clone(), Some("wrong-token"), &body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(payload["error"]["code"], UNAUTHORIZED);

        let (status, _) = post(state, Some(&secret), &body).await;
        assert_eq!(status, StatusCode::OK);
        let token_id: i64 = sqlx::query_scalar("SELECT id FROM agent_tokens WHERE name = 'test-agent'")
            .fetch_one(&pool)
            .await
            .unwrap();
        let last_used_at: Option<i64> =
            sqlx::query_scalar("SELECT last_used_at FROM agent_tokens WHERE id = ?")
                .bind(token_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(last_used_at.is_some());

        // A deleted secret keeps the same 401 shape.
        sqlx::query("DELETE FROM agent_tokens WHERE id = ?")
            .bind(token_id)
            .execute(&pool)
            .await
            .unwrap();
        let (state, _) = test_state(pool, Arc::new(|_| {})).await;
        let (status, payload) = post(state, Some(&secret), &body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(payload["error"]["code"], UNAUTHORIZED);
    }

    #[tokio::test]
    async fn malformed_json_is_a_parse_error() {
        let pool = test_pool().await;
        let (state, secret) = test_state(pool, Arc::new(|_| {})).await;
        let (status, payload) = post(state, Some(&secret), "{not json").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload["error"]["code"], PARSE_ERROR);
    }

    // The auth matrix across the faces: a human token is refused on the
    // agent face with the unchanged 401/-32001 shape, an agent token is
    // refused on the command API with the command face's own 401 shape,
    // and a human token runs a command route.
    #[tokio::test]
    async fn each_face_accepts_only_its_actor_kind() {
        let pool = test_pool().await;
        seed_repo(&pool, "/demo").await;
        let (state, agent_secret) = test_state(pool.clone(), Arc::new(|_| {})).await;
        let (admin_secret, member_secret) = admin_and_member(&pool).await;

        // Human tokens (admin or not) on the agent face: refused.
        let body = rpc_body(json!(1), "post_review", review_params("/demo"));
        let (status, payload) = post(state.clone(), Some(&admin_secret), &body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(payload["error"]["code"], UNAUTHORIZED);
        let (status, _) = post(state.clone(), Some(&member_secret), &body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // Agent tokens on the command API: refused with the command face's
        // shape, not the agent face's.
        let (status, payload) =
            post_api(state.clone(), Some(&agent_secret), "/api/list_repos", "{}").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(payload["code"], "unauthorized");

        // Missing tokens on the command API: the same refusal.
        let (status, payload) = post_api(state.clone(), None, "/api/list_repos", "{}").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(payload["code"], "unauthorized");

        // A human token runs the command route and gets the shared
        // implementation's result.
        let (status, payload) =
            post_api(state.clone(), Some(&admin_secret), "/api/list_repos", "{}").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload[0]["path"], "/demo");

        // Admin-only routes refuse a plain member and serve an admin.
        let (status, payload) =
            post_api(state.clone(), Some(&member_secret), "/api/list_users", "{}").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(payload["code"], "forbidden");
        let (status, _) =
            post_api(state.clone(), Some(&member_secret), "/api/create_user", r#"{"name":"kim"}"#)
                .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, payload) =
            post_api(state, Some(&admin_secret), "/api/create_user", r#"{"name":"kim"}"#).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload["user"]["name"], "kim");
        assert!(!payload["secret"].as_str().unwrap().is_empty());
    }

    // Unknown command routes answer 404 without touching any command.
    #[tokio::test]
    async fn unknown_command_route_is_not_found() {
        let pool = test_pool().await;
        let admin = crate::identity::create_first_admin_in_pool(&pool, "ops").await.unwrap();
        let state = TransportState {
            pool,
            arrivals: Arc::new(|_| {}),
            refreshes: noop_refreshes(),
            comment_changes: noop_comment_changes(),
            request_changes: noop_request_changes(),
            status: dummy_status(),
            events: None,
            emit_deep_links: false,
        };
        let (status, _) =
            post_api_raw(state, Some(&admin.secret), "/api/no_such_command", "{}").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn wrong_jsonrpc_version_is_an_invalid_request() {
        let pool = test_pool().await;
        let (state, secret) = test_state(pool, Arc::new(|_| {})).await;
        let body = json!({ "jsonrpc": "1.0", "id": 2, "method": "post_review", "params": review_params("/demo") })
            .to_string();
        let (status, payload) = post(state, Some(&secret), &body).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload["error"]["code"], INVALID_REQUEST);
        assert_eq!(payload["id"], 2);
    }

    #[tokio::test]
    async fn unknown_method_is_method_not_found() {
        let pool = test_pool().await;
        let (state, secret) = test_state(pool, Arc::new(|_| {})).await;
        let (status, payload) =
            post(state, Some(&secret), &rpc_body(json!(3), "list_reviews", json!({}))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload["error"]["code"], METHOD_NOT_FOUND);
        assert_eq!(payload["id"], 3);
    }

    #[tokio::test]
    async fn oversized_body_is_rejected_without_parsing() {
        let pool = test_pool().await;
        let (state, secret) = test_state(pool, Arc::new(|_| {})).await;
        let body = "x".repeat(TRANSPORT_BODY_GUARD_BYTES + 1);
        let (status, payload) = post(state, Some(&secret), &body).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(payload["error"]["code"], REQUEST_TOO_LARGE);
    }

    #[tokio::test]
    async fn valid_post_review_stores_through_the_real_pool_and_announces() {
        let pool = test_pool().await;
        seed_repo(&pool, "/demo").await;
        let (arrivals, received) = recording_sink();
        let (state, secret) = test_state(pool.clone(), arrivals).await;
        let (status, payload) =
            post(state, Some(&secret), &rpc_body(json!(7), "post_review", review_params("/demo"))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload["id"], 7);
        let submission_id = payload["result"]["submission_id"].as_i64().unwrap();
        assert!(submission_id > 0);
        let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM submissions WHERE id = ?")
            .bind(submission_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stored, 1);
        // Ingested findings are owned by the authenticated token.
        let owner: Option<i64> =
            sqlx::query_scalar("SELECT author_token_id FROM comments WHERE submission_id = ?")
                .bind(submission_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(owner, Some(1), "the test token is the pool's first agent row");
        let arrivals = received.lock().unwrap();
        assert_eq!(arrivals.len(), 1);
        assert_eq!(arrivals[0].submission_id, submission_id);
        assert_eq!(arrivals[0].agent_name, "reviewer-bot");
        assert_eq!(arrivals[0].repo_path, "/demo");
        assert_eq!(arrivals[0].target_kind, "worktree");
    }

    #[tokio::test]
    async fn unknown_repo_is_unknown_review_target() {
        let pool = test_pool().await;
        seed_repo(&pool, "/demo").await;
        let (arrivals, received) = recording_sink();
        let (state, secret) = test_state(pool, arrivals).await;
        let (status, payload) =
            post(state, Some(&secret), &rpc_body(json!(8), "post_review", review_params("/missing"))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload["error"]["code"], UNKNOWN_REVIEW_TARGET);
        assert_eq!(received.lock().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn submission_shape_violations_are_invalid_params() {
        let pool = test_pool().await;
        seed_repo(&pool, "/demo").await;
        let (state, secret) = test_state(pool, Arc::new(|_| {})).await;

        let mut bad_priority = review_params("/demo");
        bad_priority["findings"][0]["priority"] = json!("P9");
        let (_, payload) = post(state.clone(), Some(&secret), &rpc_body(json!(9), "post_review", bad_priority)).await;
        assert_eq!(payload["error"]["code"], INVALID_PARAMS);

        let mut unknown_field = review_params("/demo");
        unknown_field["surprise"] = json!(true);
        let (_, payload) =
            post(state.clone(), Some(&secret), &rpc_body(json!(10), "post_review", unknown_field)).await;
        assert_eq!(payload["error"]["code"], INVALID_PARAMS);

        let mut bad_target_kind = review_params("/demo");
        bad_target_kind["target_kind"] = json!("branch");
        let (_, payload) = post(state, Some(&secret), &rpc_body(json!(11), "post_review", bad_target_kind)).await;
        assert_eq!(payload["error"]["code"], INVALID_PARAMS);
    }

    // The refresh ping: an authenticated method over the shared refresh
    // implementation. A repo without remotes is a no-op success that still
    // announces through the injected sink; an unknown repo keeps the
    // unknown_review_target code.
    #[tokio::test]
    async fn refresh_repo_is_a_noop_success_without_remotes_and_announces() {
        let pool = test_pool().await;
        let repo = crate::testutil::test_repo("transport-refresh-no-remote");
        seed_repo(&pool, repo.to_str().unwrap()).await;
        let (refreshes, announced) = recording_refreshes();
        let (state, secret) = test_state(pool, Arc::new(|_| {})).await;
        let state = TransportState { refreshes, ..state };
        let params = json!({ "repo_path": repo.to_str().unwrap() });
        let (status, payload) =
            post(state.clone(), Some(&secret), &rpc_body(json!(4), "refresh_repo", params)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload["result"]["ok"], true);
        assert_eq!(
            announced.lock().unwrap().as_slice(),
            [repo.to_string_lossy().as_ref()]
        );

        let (status, payload) = post(
            state,
            Some(&secret),
            &rpc_body(json!(5), "refresh_repo", json!({ "repo_path": "/missing" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload["error"]["code"], UNKNOWN_REVIEW_TARGET);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[tokio::test]
    async fn refresh_repo_params_are_strict() {
        let pool = test_pool().await;
        let (state, secret) = test_state(pool, Arc::new(|_| {})).await;
        let (status, payload) = post(
            state,
            Some(&secret),
            &rpc_body(json!(6), "refresh_repo", json!({ "repo_path": "/demo", "surprise": true })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload["error"]["code"], INVALID_PARAMS);
    }

    fn announce_params(repo_path: &str) -> Value {
        json!({
            "repo_path": repo_path,
            "base_sha": "base",
            "target_key": "/demo",
            "target_kind": "worktree",
            "head_sha": "head-1",
        })
    }

    // The raw face's announce method: the stored request row comes back
    // with the announce's direct in_review entry, the engine's dedup
    // ladder holds behind the method, and refusals map like post_review's.
    #[tokio::test]
    async fn announce_review_stores_enters_and_dedups_through_the_real_pool() {
        let pool = test_pool().await;
        seed_repo(&pool, "/demo").await;
        let (state, secret) = test_state(pool.clone(), Arc::new(|_| {})).await;
        let (status, payload) = post(
            state.clone(),
            Some(&secret),
            &rpc_body(json!(20), "announce_review", announce_params("/demo")),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let request = payload["result"]["request"].clone();
        assert_eq!(request["status"], "in_review");
        assert_eq!(request["head_sha"], "head-1");
        assert_eq!(request["round"], 0);
        assert_eq!(request["requester_token_id"], 1, "the caller owns the row");
        let id = request["id"].as_i64().unwrap();
        let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM review_requests WHERE id = ?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stored, 1);

        // A second announce on the same head dedups in place: same row,
        // no second pickup.
        let (status, payload) = post(
            state.clone(),
            Some(&secret),
            &rpc_body(json!(21), "announce_review", announce_params("/demo")),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload["result"]["request"]["id"], json!(id));
        assert_eq!(payload["result"]["request"]["status"], "in_review");
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM review_requests")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 1);

        // Shape violations never execute.
        let mut unknown_field = announce_params("/demo");
        unknown_field["surprise"] = json!(true);
        let (_, payload) = post(
            state.clone(),
            Some(&secret),
            &rpc_body(json!(22), "announce_review", unknown_field),
        )
        .await;
        assert_eq!(payload["error"]["code"], INVALID_PARAMS);
        let mut bad_kind = announce_params("/demo");
        bad_kind["target_kind"] = json!("branch");
        let (_, payload) = post(
            state.clone(),
            Some(&secret),
            &rpc_body(json!(23), "announce_review", bad_kind),
        )
        .await;
        assert_eq!(payload["error"]["code"], INVALID_PARAMS);

        // The engine's refusal passes through as INVALID_PARAMS.
        sqlx::query("UPDATE review_requests SET status = 'changes_requested' WHERE id = ?")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        let (_, payload) = post(
            state,
            Some(&secret),
            &rpc_body(json!(24), "announce_review", announce_params("/demo")),
        )
        .await;
        assert_eq!(payload["error"]["code"], INVALID_PARAMS);
        assert!(payload["error"]["message"]
            .as_str()
            .unwrap()
            .contains("re-request the review with a new head"));
    }

    #[tokio::test]
    async fn announce_review_unknown_repo_is_unknown_review_target() {
        let pool = test_pool().await;
        seed_repo(&pool, "/demo").await;
        let (state, secret) = test_state(pool, Arc::new(|_| {})).await;
        let (_, payload) = post(
            state,
            Some(&secret),
            &rpc_body(json!(25), "announce_review", announce_params("/missing")),
        )
        .await;
        assert_eq!(payload["error"]["code"], UNKNOWN_REVIEW_TARGET);
    }

    fn free_port() -> u16 {
        std::net::TcpListener::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    // The listener binds the configured address and port, provisions the
    // default token, and writes the config file whose secret is the
    // only copy of that default.
    #[tokio::test(flavor = "multi_thread")]
    async fn start_uses_the_configured_port_and_provisions_the_default() {
        let pool = test_pool().await;
        let dir = crate::testutil::test_path("transport-start-configured");
        std::fs::create_dir_all(&dir).unwrap();
        let port = free_port();
        let config = test_config(port);
        let status = McpStatusHandle::for_config(&config);
        let handle = start(
            pool.clone(),
            test_deps(&dir, Arc::new(|_| {}), noop_refreshes(), noop_comment_changes()),
            config,
            status.clone(),
        )
        .await
        .unwrap()
        .unwrap();
        let status = status.lock_status().clone();
        assert!(status.running);
        assert_eq!(status.port, port);
        assert_eq!(status.error, None);

        let discovery: EndpointDiscovery =
            serde_json::from_slice(&std::fs::read(endpoint_config_path(&dir)).unwrap()).unwrap();
        assert_eq!(discovery.port, port);
        // The discovery secret authenticates: it is the provisioned default.
        let identity = crate::agents::authenticate_token_in_pool(&pool, &discovery.token).await;
        assert!(identity.is_some(), "the discovery secret is the live default token");
        let default_row: (String, bool) = sqlx::query_as(
            "SELECT name, is_default FROM agent_tokens WHERE is_default = 1",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(default_row, ("agent".into(), true));
        handle.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // A bind collision is a normal condition: the app keeps running, the
    // error surfaces in the status, and no config file or default token
    // is written for the failed listener.
    #[tokio::test]
    async fn bind_failure_is_not_fatal_and_writes_no_config() {
        let pool = test_pool().await;
        let dir = crate::testutil::test_path("transport-start-collision");
        std::fs::create_dir_all(&dir).unwrap();
        let occupier = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = occupier.local_addr().unwrap().port();
        let config = test_config(port);
        let status = McpStatusHandle::for_config(&config);
        let handle = start(
            pool.clone(),
            test_deps(&dir, Arc::new(|_| {}), noop_refreshes(), noop_comment_changes()),
            config,
            status.clone(),
        )
        .await
        .unwrap();
        assert!(handle.is_none());
        let status = status.lock_status().clone();
        assert!(!status.running);
        assert!(status.error.is_some());
        assert!(!endpoint_config_path(&dir).exists());
        let defaults: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM agent_tokens WHERE is_default = 1")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(defaults, 0, "no default token may be provisioned for a dead endpoint");
        drop(occupier);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn disabled_listener_starts_nothing_and_writes_no_config() {
        let pool = test_pool().await;
        let dir = crate::testutil::test_path("transport-start-disabled");
        std::fs::create_dir_all(&dir).unwrap();
        let config = ListenerConfig { enabled: false, address: "127.0.0.1".into(), port: free_port() };
        let status = McpStatusHandle::for_config(&config);
        let handle = start(
            pool,
            test_deps(&dir, Arc::new(|_| {}), noop_refreshes(), noop_comment_changes()),
            config,
            status.clone(),
        )
        .await
        .unwrap();
        assert!(handle.is_none());
        let status = status.lock_status().clone();
        assert!(!status.enabled && !status.running);
        assert!(status.error.is_none());
        assert!(!endpoint_config_path(&dir).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Sends one raw request over a real loopback socket and returns the raw
    // response; the blocking std client runs on its own thread so no async
    // runtime is involved.
    fn send_raw_over_socket(port: u16, request: String) -> std::thread::JoinHandle<String> {
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            use std::net::TcpStream;
            use std::time::{Duration, Instant};
            let deadline = Instant::now() + Duration::from_secs(15);
            let mut stream = loop {
                match TcpStream::connect(("127.0.0.1", port)) {
                    Ok(socket) => break socket,
                    Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
                    Err(error) => panic!("the endpoint never started listening: {error}"),
                }
            };
            stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            stream.write_all(request.as_bytes()).unwrap();
            let mut response = Vec::new();
            stream
                .read_to_end(&mut response)
                .expect("the endpoint did not answer within 10s");
            String::from_utf8(response).unwrap()
        })
    }

    // Sends one POST over a real loopback socket and returns the raw
    // response; the blocking std client runs on its own thread so no async
    // runtime is involved.
    fn send_over_socket(port: u16, bearer: &str, body: String) -> std::thread::JoinHandle<String> {
        let request = format!(
            "POST / HTTP/1.1\r\nhost: 127.0.0.1\r\nauthorization: Bearer {bearer}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len(),
        );
        send_raw_over_socket(port, request)
    }

    // End-to-end over a real loopback socket: start() binds, provisions the
    // default token, writes the config file with the bound port and its
    // secret, and the served handler answers an authorized POST. This is
    // the desktop e2e's transport path without a Tauri app. The test
    // runtime stays multi-thread so the pool's connection workers stay
    // alive while the handler runs on the endpoint's own dedicated runtime,
    // mirroring production (Tauri's runtime owns the pool; it never sleeps).
    #[tokio::test(flavor = "multi_thread")]
    async fn started_endpoint_serves_post_review_over_a_live_socket() {
        let pool = test_pool().await;
        seed_repo(&pool, "/demo").await;
        let (arrivals, received) = recording_sink();
        let dir = crate::testutil::test_path("transport-socket");
        std::fs::create_dir_all(&dir).unwrap();
        let handle = start(
            pool,
            test_deps(&dir, arrivals, noop_refreshes(), noop_comment_changes()),
            test_config(0),
            McpStatusHandle::for_config(&test_config(0)),
        )
        .await
        .unwrap()
        .unwrap();
        let discovery: EndpointDiscovery =
            serde_json::from_slice(&std::fs::read(endpoint_config_path(&dir)).unwrap()).unwrap();

        let body = rpc_body(json!(1), "post_review", review_params("/demo"));
        let response = send_over_socket(discovery.port, &discovery.token, body).join().unwrap();
        handle.stop();
        assert!(response.starts_with("HTTP/1.1 200 OK"), "unexpected response: {response}");
        let payload = response.split("\r\n\r\n").nth(1).unwrap();
        let parsed: Value = serde_json::from_str(payload).unwrap();
        assert!(parsed["result"]["submission_id"].as_i64().unwrap() > 0);
        assert_eq!(received.lock().unwrap().len(), 1);
        // Storage itself is asserted by valid_post_review above (same ingest
        // path) and by the desktop e2e's restart-persistence check; asserting
        // the pool cross-runtime here would only exercise sqlx, not the
        // transport.
        let _ = std::fs::remove_dir_all(&dir);
    }

    // The raw face's second method round-trips over the live socket: an
    // authorized refresh_repo against an open repo answers ok:true, and the
    // startup default from the config file authenticates it.
    #[tokio::test(flavor = "multi_thread")]
    async fn started_endpoint_serves_refresh_repo_over_a_live_socket() {
        let pool = test_pool().await;
        let repo = crate::testutil::test_repo("transport-socket-refresh");
        seed_repo(&pool, repo.to_str().unwrap()).await;
        let (refreshes, announced) = recording_refreshes();
        let dir = crate::testutil::test_path("transport-socket-refresh-dir");
        std::fs::create_dir_all(&dir).unwrap();
        let handle = start(
            pool,
            test_deps(&dir, Arc::new(|_| {}), refreshes, noop_comment_changes()),
            test_config(0),
            McpStatusHandle::for_config(&test_config(0)),
        )
        .await
        .unwrap()
        .unwrap();
        let discovery: EndpointDiscovery =
            serde_json::from_slice(&std::fs::read(endpoint_config_path(&dir)).unwrap()).unwrap();

        let body = rpc_body(
            json!(2),
            "refresh_repo",
            json!({ "repo_path": repo.to_str().unwrap() }),
        );
        let response = send_over_socket(discovery.port, &discovery.token, body).join().unwrap();
        handle.stop();
        assert!(response.starts_with("HTTP/1.1 200 OK"), "unexpected response: {response}");
        let payload = response.split("\r\n\r\n").nth(1).unwrap();
        let parsed: Value = serde_json::from_str(payload).unwrap();
        assert_eq!(parsed["result"]["ok"], true);
        assert_eq!(
            announced.lock().unwrap().as_slice(),
            [repo.to_string_lossy().as_ref()]
        );
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&repo);
    }

    // The command API carries Git-backed reads local projects render through
    // IPC without a cap: a read over the agent faces' small response limit
    // must reach the webview whole, not die in the writer and close the
    // socket, or server-backed projects would lose files local ones render.
    #[tokio::test(flavor = "multi_thread")]
    async fn command_api_serves_file_reads_beyond_the_small_response_cap() {
        let pool = test_pool().await;
        let repo = crate::testutil::test_repo("transport-large-read");
        crate::store::open_repo_path(repo.to_str().unwrap(), &pool)
            .await
            .unwrap();
        let base_sha = crate::testutil::test_rev_parse(&repo, "HEAD");
        // A working-changes read takes the tracked worktree file, so staging
        // it satisfies the index gate without needing a commit; the size sits
        // between the small cap and the 16 MiB read ceiling the command answers
        // follow.
        let payload = vec![b'x'; 1024 * 1024 + 4096];
        std::fs::write(repo.join("big.txt"), &payload).unwrap();
        crate::testutil::test_git(&repo, &["add", "big.txt"]);
        let dir = crate::testutil::test_path("transport-large-read-dir");
        std::fs::create_dir_all(&dir).unwrap();
        let handle = start(
            pool.clone(),
            test_deps(&dir, Arc::new(|_| {}), noop_refreshes(), noop_comment_changes()),
            test_config(0),
            McpStatusHandle::for_config(&test_config(0)),
        )
        .await
        .unwrap()
        .unwrap();
        let discovery: EndpointDiscovery =
            serde_json::from_slice(&std::fs::read(endpoint_config_path(&dir)).unwrap()).unwrap();
        let admin = crate::identity::create_first_admin_in_pool(&pool, "ops").await.unwrap();

        let args = json!({
            "path": repo.to_str().unwrap(),
            "base": base_sha,
            "headRef": null,
            "committedOnly": false,
            "reversed": false,
            "file": "big.txt",
            "untracked": false,
        })
        .to_string();
        let response = send_raw_over_socket(
            discovery.port,
            format!(
                "POST /api/read_review_file_bytes HTTP/1.1\r\nhost: 127.0.0.1\r\nauthorization: Bearer {}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{args}",
                admin.secret,
                args.len(),
            ),
        )
        .join()
        .unwrap();
        handle.stop();
        assert!(response.starts_with("HTTP/1.1 200 OK"), "unexpected response head");
        let body = response.split("\r\n\r\n").nth(1).unwrap();
        assert_eq!(body.as_bytes(), payload.as_slice(), "the read must arrive whole");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&repo);
    }

    // Reads the GET /events stream on its own blocking thread: signals
    // through `head_landed` once the response head has arrived (the server
    // has subscribed), keeps reading until `marker` appears or the read
    // times out, and returns everything received.
    fn read_events_stream(
        port: u16,
        bearer: Option<&str>,
        origin: Option<&str>,
        marker: &'static str,
        head_landed: std::sync::mpsc::Sender<()>,
    ) -> std::thread::JoinHandle<String> {
        let authorization = bearer
            .map(|secret| format!("authorization: Bearer {secret}\r\n"))
            .unwrap_or_default();
        let origin_header = origin
            .map(|value| format!("origin: {value}\r\n"))
            .unwrap_or_default();
        let request = format!(
            "GET /events HTTP/1.1\r\nhost: 127.0.0.1\r\naccept: text/event-stream\r\n{authorization}{origin_header}\r\n"
        );
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            use std::net::TcpStream;
            use std::time::{Duration, Instant};
            let deadline = Instant::now() + Duration::from_secs(15);
            let mut stream = loop {
                match TcpStream::connect(("127.0.0.1", port)) {
                    Ok(socket) => break socket,
                    Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
                    Err(error) => panic!("the endpoint never started listening: {error}"),
                }
            };
            stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            stream.write_all(request.as_bytes()).unwrap();
            let mut received = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut signaled = false;
            loop {
                if std::str::from_utf8(&received)
                    .map(|text| text.contains(marker))
                    .unwrap_or(false)
                {
                    break;
                }
                match stream.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(read) => {
                        received.extend_from_slice(&chunk[..read]);
                        if !signaled && received.windows(4).any(|window| window == b"\r\n\r\n") {
                            signaled = true;
                            let _ = head_landed.send(());
                        }
                    }
                    // Read timeout: return what the stream delivered so the
                    // assertion can name the miss.
                    Err(_) => break,
                }
            }
            String::from_utf8_lossy(&received).into_owned()
        })
    }

    // An open SSE connection coexists with a concurrent request/response
    // connection: the stream head lands (the server has subscribed), the
    // POST completes while the stream stays open, and the frame the sink
    // pushed arrives on the stream.
    #[tokio::test(flavor = "multi_thread")]
    async fn sse_stream_coexists_with_a_concurrent_request() {
        let pool = test_pool().await;
        seed_repo(&pool, "/demo").await;
        let dir = crate::testutil::test_path("transport-sse-coexist");
        std::fs::create_dir_all(&dir).unwrap();
        let (events, _receiver) = tokio::sync::broadcast::channel::<PushEvent>(16);
        let feed = events.clone();
        let arrivals: ArrivalSink = Arc::new(move |arrival| {
            let _ = feed.send(PushEvent {
                kind: "submission-received",
                payload: serde_json::to_value(&arrival).unwrap(),
            });
        });
        let handle = start_with_events(
            pool,
            test_deps(&dir, arrivals, noop_refreshes(), noop_comment_changes()),
            test_config(0),
            McpStatusHandle::for_config(&test_config(0)),
            Some(events),
        )
        .await
        .unwrap()
        .unwrap();
        let discovery: EndpointDiscovery =
            serde_json::from_slice(&std::fs::read(endpoint_config_path(&dir)).unwrap()).unwrap();

        let (head_landed, head_received) = std::sync::mpsc::channel();
        let streamed = read_events_stream(
            discovery.port,
            Some(&discovery.token),
            None,
            "event: submission-received",
            head_landed,
        );
        head_received
            .recv_timeout(std::time::Duration::from_secs(15))
            .expect("the stream head never landed");

        let body = rpc_body(json!(1), "post_review", review_params("/demo"));
        let response = send_over_socket(discovery.port, &discovery.token, body).join().unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK"), "unexpected response: {response}");

        let received = streamed.join().unwrap();
        assert!(
            received.contains("content-type: text/event-stream"),
            "unexpected stream head: {received}"
        );
        let payload_text = received
            .split("event: submission-received\ndata: ")
            .nth(1)
            .unwrap_or_else(|| panic!("no submission frame on the stream: {received}"))
            .split("\n\n")
            .next()
            .unwrap_or("");
        let payload: Value = serde_json::from_str(payload_text).unwrap();
        assert!(payload["submission_id"].as_i64().unwrap() > 0);
        assert_eq!(payload["agent_name"], "reviewer-bot");
        handle.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // The SSE route rides the same bearer evaluation: no token and a wrong
    // token get the shared 401 shape, and the listener's own default token
    // opens the stream.
    #[tokio::test(flavor = "multi_thread")]
    async fn sse_stream_refuses_missing_or_wrong_tokens_and_accepts_the_default() {
        let pool = test_pool().await;
        let dir = crate::testutil::test_path("transport-sse-auth");
        std::fs::create_dir_all(&dir).unwrap();
        let (events, _receiver) = tokio::sync::broadcast::channel::<PushEvent>(16);
        let handle = start_with_events(
            pool,
            test_deps(&dir, Arc::new(|_| {}), noop_refreshes(), noop_comment_changes()),
            test_config(0),
            McpStatusHandle::for_config(&test_config(0)),
            Some(events),
        )
        .await
        .unwrap()
        .unwrap();
        let discovery: EndpointDiscovery =
            serde_json::from_slice(&std::fs::read(endpoint_config_path(&dir)).unwrap()).unwrap();

        // The body marker keeps the reader waiting until the refusal's
        // body has landed, not just its head.
        let (missing_head, _) = std::sync::mpsc::channel();
        let missing = read_events_stream(discovery.port, None, None, "-32001", missing_head)
            .join()
            .unwrap();
        assert!(missing.contains("HTTP/1.1 401"), "unexpected response: {missing}");
        assert!(missing.contains("-32001"), "unexpected refusal: {missing}");

        let (wrong_head, _) = std::sync::mpsc::channel();
        let wrong = read_events_stream(discovery.port, Some("wrong-token"), None, "-32001", wrong_head)
            .join()
            .unwrap();
        assert!(wrong.contains("HTTP/1.1 401"), "unexpected response: {wrong}");

        let (opened_head, _) = std::sync::mpsc::channel();
        let opened = read_events_stream(
            discovery.port,
            Some(&discovery.token),
            None,
            "content-type: text/event-stream",
            opened_head,
        )
        .join()
        .unwrap();
        assert!(opened.contains("HTTP/1.1 200 OK"), "unexpected response: {opened}");
        assert!(
            opened.contains("content-type: text/event-stream"),
            "unexpected stream head: {opened}"
        );
        handle.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // SSE rides the shared bearer resolution, so a human token opens the
    // same stream: the admin's secret is accepted while a member's non-admin
    // status would change nothing about the stream.
    #[tokio::test(flavor = "multi_thread")]
    async fn sse_stream_accepts_a_human_token() {
        let pool = test_pool().await;
        let admin_secret = crate::identity::create_first_admin_in_pool(&pool, "ops")
            .await
            .unwrap()
            .secret;
        let dir = crate::testutil::test_path("transport-sse-human");
        std::fs::create_dir_all(&dir).unwrap();
        let (events, _receiver) = tokio::sync::broadcast::channel::<PushEvent>(16);
        let handle = start_with_events(
            pool,
            test_deps(&dir, Arc::new(|_| {}), noop_refreshes(), noop_comment_changes()),
            test_config(0),
            McpStatusHandle::for_config(&test_config(0)),
            Some(events),
        )
        .await
        .unwrap()
        .unwrap();
        let port = handle_local_port(&dir);

        let (head_landed, head_received) = std::sync::mpsc::channel();
        let opened = read_events_stream(
            port,
            Some(&admin_secret),
            None,
            "content-type: text/event-stream",
            head_landed,
        )
        .join()
        .unwrap();
        assert!(opened.contains("HTTP/1.1 200 OK"), "unexpected response: {opened}");
        assert!(
            opened.contains("content-type: text/event-stream"),
            "unexpected stream head: {opened}"
        );
        let _ = head_received.recv_timeout(std::time::Duration::from_secs(1));
        handle.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // The bound port for a start with port 0: the config file records it.
    fn handle_local_port(dir: &std::path::Path) -> u16 {
        let discovery: EndpointDiscovery =
            serde_json::from_slice(&std::fs::read(endpoint_config_path(dir)).unwrap()).unwrap();
        discovery.port
    }

    // The webview's CORS face: an allow-listed origin's preflight for a
    // consumed face is answered with the reflected origin and the face's
    // method, the actual command-API response carries the origin too, and
    // every other caller (foreign origin, no origin, the agent face) keeps
    // today's header-free answers.
    #[tokio::test(flavor = "multi_thread")]
    async fn webview_preflights_are_answered_and_other_callers_keep_the_plain_answers() {
        let pool = test_pool().await;
        seed_repo(&pool, "/demo").await;
        let dir = crate::testutil::test_path("transport-cors");
        std::fs::create_dir_all(&dir).unwrap();
        let (events, _receiver) = tokio::sync::broadcast::channel::<PushEvent>(16);
        let handle = start_with_events(
            pool.clone(),
            test_deps(&dir, Arc::new(|_| {}), noop_refreshes(), noop_comment_changes()),
            test_config(0),
            McpStatusHandle::for_config(&test_config(0)),
            Some(events),
        )
        .await
        .unwrap()
        .unwrap();
        let discovery: EndpointDiscovery =
            serde_json::from_slice(&std::fs::read(endpoint_config_path(&dir)).unwrap()).unwrap();
        let admin = crate::identity::create_first_admin_in_pool(&pool, "ops").await.unwrap();

        let preflight = |origin: Option<&str>, path: &str, method: &str| {
            let origin_header = origin
                .map(|value| format!("origin: {value}\r\n"))
                .unwrap_or_default();
            send_raw_over_socket(
                discovery.port,
                format!(
                    "OPTIONS {path} HTTP/1.1\r\nhost: 127.0.0.1\r\n{origin_header}access-control-request-method: {method}\r\naccess-control-request-headers: authorization, content-type\r\nconnection: close\r\n\r\n"
                ),
            )
            .join()
            .unwrap()
        };

        let answered = preflight(Some("tauri://localhost"), "/api/list_repos", "POST");
        assert!(answered.starts_with("HTTP/1.1 200 OK"), "unexpected response: {answered}");
        assert!(
            answered.contains("access-control-allow-origin: tauri://localhost"),
            "unexpected preflight: {answered}"
        );
        assert!(
            answered.contains("access-control-allow-methods: POST"),
            "unexpected preflight: {answered}"
        );
        assert!(
            answered.contains("access-control-allow-headers: Authorization, Content-Type"),
            "unexpected preflight: {answered}"
        );
        assert!(answered.contains("access-control-max-age: 600"), "unexpected preflight: {answered}");
        assert_eq!(answered.split("\r\n\r\n").nth(1), Some(""));

        let events_preflight = preflight(Some("http://tauri.localhost"), "/events", "GET");
        assert!(events_preflight.starts_with("HTTP/1.1 200 OK"), "unexpected response: {events_preflight}");
        assert!(
            events_preflight.contains("access-control-allow-origin: http://tauri.localhost"),
            "unexpected preflight: {events_preflight}"
        );
        assert!(
            events_preflight.contains("access-control-allow-methods: GET"),
            "unexpected preflight: {events_preflight}"
        );

        let foreign = preflight(Some("https://evil.example"), "/api/list_repos", "POST");
        assert!(foreign.starts_with("HTTP/1.1 405"), "unexpected response: {foreign}");
        assert!(!foreign.contains("access-control"), "unexpected CORS headers: {foreign}");

        let originless = preflight(None, "/api/list_repos", "POST");
        assert!(originless.starts_with("HTTP/1.1 405"), "unexpected response: {originless}");
        assert!(!originless.contains("access-control"), "unexpected CORS headers: {originless}");

        // The actual command-API response carries the reflected origin so
        // the engine hands the body to the reader.
        let request = format!(
            "POST /api/list_repos HTTP/1.1\r\nhost: 127.0.0.1\r\nauthorization: Bearer {}\r\norigin: tauri://localhost\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{{}}",
            admin.secret,
        );
        let served = send_raw_over_socket(discovery.port, request).join().unwrap();
        assert!(served.starts_with("HTTP/1.1 200 OK"), "unexpected response: {served}");
        assert!(
            served.contains("access-control-allow-origin: tauri://localhost"),
            "unexpected response: {served}"
        );

        // The agent face never gains CORS headers, webview origin included.
        let body = rpc_body(json!(1), "post_review", review_params("/demo"));
        let agent = send_raw_over_socket(
            discovery.port,
            format!(
                "POST / HTTP/1.1\r\nhost: 127.0.0.1\r\nauthorization: Bearer {}\r\norigin: tauri://localhost\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                discovery.token,
                body.len(),
            ),
        )
        .join()
        .unwrap();
        assert!(agent.starts_with("HTTP/1.1 200 OK"), "unexpected response: {agent}");
        assert!(!agent.contains("access-control"), "unexpected CORS headers: {agent}");
        handle.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // The SSE head carries the reflected origin only for an allow-listed
    // webview; a foreign origin keeps the bare head the endpoint has always
    // written.
    #[tokio::test(flavor = "multi_thread")]
    async fn sse_head_carries_the_origin_only_for_webview_callers() {
        let pool = test_pool().await;
        let dir = crate::testutil::test_path("transport-sse-cors");
        std::fs::create_dir_all(&dir).unwrap();
        let (events, _receiver) = tokio::sync::broadcast::channel::<PushEvent>(16);
        let handle = start_with_events(
            pool,
            test_deps(&dir, Arc::new(|_| {}), noop_refreshes(), noop_comment_changes()),
            test_config(0),
            McpStatusHandle::for_config(&test_config(0)),
            Some(events),
        )
        .await
        .unwrap()
        .unwrap();
        let discovery: EndpointDiscovery =
            serde_json::from_slice(&std::fs::read(endpoint_config_path(&dir)).unwrap()).unwrap();

        let (webview_head, _) = std::sync::mpsc::channel();
        let webview = read_events_stream(
            discovery.port,
            Some(&discovery.token),
            Some("https://tauri.localhost"),
            "content-type: text/event-stream",
            webview_head,
        )
        .join()
        .unwrap();
        assert!(webview.contains("HTTP/1.1 200 OK"), "unexpected response: {webview}");
        assert!(
            webview.contains("access-control-allow-origin: https://tauri.localhost"),
            "unexpected stream head: {webview}"
        );
        assert!(
            webview.contains("content-type: text/event-stream"),
            "unexpected stream head: {webview}"
        );

        let (bare_head, _) = std::sync::mpsc::channel();
        let bare = read_events_stream(
            discovery.port,
            Some(&discovery.token),
            Some("https://evil.example"),
            "content-type: text/event-stream",
            bare_head,
        )
        .join()
        .unwrap();
        assert!(bare.contains("HTTP/1.1 200 OK"), "unexpected response: {bare}");
        assert!(
            bare.contains("content-type: text/event-stream"),
            "unexpected stream head: {bare}"
        );
        assert!(!bare.contains("access-control"), "unexpected CORS headers: {bare}");
        handle.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // A restart stops the idle listener without any inbound connection,
    // rebinds the same port, renews the default (the old secret stops
    // authenticating), rewrites the config file, and reports through
    // the same status handle while the owner carries the new listener.
    #[tokio::test(flavor = "multi_thread")]
    async fn restart_rebinds_the_same_port_and_renews_the_default() {
        let pool = test_pool().await;
        let dir = crate::testutil::test_path("transport-restart");
        std::fs::create_dir_all(&dir).unwrap();
        let port = free_port();
        let config = test_config(port);
        let deps = test_deps(&dir, Arc::new(|_| {}), noop_refreshes(), noop_comment_changes());
        let status = McpStatusHandle::for_config(&config);
        let owner = ListenerOwner::default();
        let first = start(pool.clone(), deps.clone(), config.clone(), status.clone())
            .await
            .unwrap()
            .unwrap();
        owner.0.lock().await.replace(first);
        let first_discovery: EndpointDiscovery =
            serde_json::from_slice(&std::fs::read(endpoint_config_path(&dir)).unwrap()).unwrap();

        let status_after =
            restart(pool.clone(), &deps, config, status.clone(), &owner).await.unwrap();
        assert!(status_after.running);
        assert_eq!(status_after.port, port);
        assert_eq!(status_after.error, None);
        assert_eq!(status.lock_status().running, true, "the shared status handle follows the restart");
        let second_discovery: EndpointDiscovery =
            serde_json::from_slice(&std::fs::read(endpoint_config_path(&dir)).unwrap()).unwrap();
        assert_eq!(second_discovery.port, port);
        assert_ne!(second_discovery.token, first_discovery.token);
        assert!(
            crate::agents::authenticate_token_in_pool(&pool, &first_discovery.token).await.is_none(),
            "the previous default must stop authenticating after a restart"
        );
        assert!(owner.0.lock().await.is_some(), "the restarted listener is owned again");
        owner.0.lock().await.take().unwrap().stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn jsonrpc_post_review_and_announce_review_gate_url_by_emit_deep_links() {
        let pool = test_pool().await;
        seed_repo(&pool, "/demo").await;
        let (desktop_state, secret) = test_state(pool.clone(), Arc::new(|_| {})).await;
        let server_state = TransportState {
            emit_deep_links: false,
            ..desktop_state.clone()
        };

        let (_, desktop_post) = post(
            desktop_state.clone(),
            Some(&secret),
            &rpc_body(json!(1), "post_review", review_params("/demo")),
        )
        .await;
        assert_eq!(
            desktop_post["result"]["url"],
            "worktreeview://review?path=/demo&base=base"
        );

        let (_, server_post) = post(
            server_state.clone(),
            Some(&secret),
            &rpc_body(json!(2), "post_review", review_params("/demo")),
        )
        .await;
        assert!(server_post["result"].get("url").is_none());

        let announce_params = json!({
            "repo_path": "/demo",
            "base_sha": "base-sha",
            "target_key": "/demo",
            "target_kind": "worktree",
            "head_sha": "head-sha",
            "note": "ready",
        });
        let (_, desktop_announce) = post(
            desktop_state,
            Some(&secret),
            &rpc_body(json!(3), "announce_review", announce_params.clone()),
        )
        .await;
        let req_id = desktop_announce["result"]["request"]["id"].as_i64().unwrap();
        assert_eq!(
            desktop_announce["result"]["request"]["url"],
            format!("worktreeview://request/{req_id}")
        );

        let (_, server_announce) = post(
            server_state,
            Some(&secret),
            &rpc_body(json!(4), "announce_review", announce_params),
        )
        .await;
        assert!(server_announce["result"]["request"].get("url").is_none());
    }

    fn send_raw_bytes_over_socket(port: u16, request: Vec<u8>) -> std::thread::JoinHandle<String> {
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            use std::net::TcpStream;
            use std::time::{Duration, Instant};
            let deadline = Instant::now() + Duration::from_secs(15);
            let mut stream = loop {
                match TcpStream::connect(("127.0.0.1", port)) {
                    Ok(socket) => break socket,
                    Err(_) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(50))
                    }
                    Err(error) => panic!("the endpoint never started listening: {error}"),
                }
            };
            stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            stream.write_all(&request).unwrap();
            let mut response = Vec::new();
            stream
                .read_to_end(&mut response)
                .expect("the endpoint did not answer within 3s");
            String::from_utf8_lossy(&response).into_owned()
        })
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unauthenticated_post_with_large_content_length_rejects_before_body_read() {
        let pool = test_pool().await;
        let dir = crate::testutil::test_path("transport-prebody-auth");
        std::fs::create_dir_all(&dir).unwrap();
        let handle = start(
            pool,
            test_deps(&dir, Arc::new(|_| {}), noop_refreshes(), noop_comment_changes()),
            test_config(0),
            McpStatusHandle::for_config(&test_config(0)),
        )
        .await
        .unwrap()
        .unwrap();
        let port = handle_local_port(&dir);

        // Send only headers declaring a 1 MB body and keep the write half open;
        // pre-body auth must answer 401 immediately without waiting for body bytes.
        let request = "POST / HTTP/1.1\r\nhost: 127.0.0.1\r\ncontent-type: application/json\r\ncontent-length: 1000000\r\nconnection: close\r\n\r\n".to_string();
        let response = send_raw_bytes_over_socket(port, request.into_bytes())
            .join()
            .unwrap();
        handle.stop();
        assert!(
            response.starts_with("HTTP/1.1 401 Unauthorized"),
            "expected immediate 401 before body read, got: {response}"
        );
        assert!(response.contains("-32001"), "unexpected body: {response}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sse_semaphore_caps_streams_after_auth_without_starving_rpc() {
        use std::io::{Read, Write};
        use std::net::TcpStream;

        let pool = test_pool().await;
        seed_repo(&pool, "/demo").await;
        let dir = crate::testutil::test_path("transport-sse-cap");
        std::fs::create_dir_all(&dir).unwrap();
        let (events, _receiver) = tokio::sync::broadcast::channel::<PushEvent>(16);
        let handle = start_with_events(
            pool,
            test_deps(&dir, Arc::new(|_| {}), noop_refreshes(), noop_comment_changes()),
            test_config(0),
            McpStatusHandle::for_config(&test_config(0)),
            Some(events),
        )
        .await
        .unwrap()
        .unwrap();
        let discovery: EndpointDiscovery =
            serde_json::from_slice(&std::fs::read(endpoint_config_path(&dir)).unwrap()).unwrap();

        let open_sse_request = format!(
            "GET /events HTTP/1.1\r\nhost: 127.0.0.1\r\naccept: text/event-stream\r\nauthorization: Bearer {}\r\n\r\n",
            discovery.token
        );
        let mut held_streams = Vec::with_capacity(64);
        for i in 0..64 {
            let mut stream = TcpStream::connect(("127.0.0.1", discovery.port)).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            stream.write_all(open_sse_request.as_bytes()).unwrap();
            let mut head = Vec::new();
            let mut buf = [0u8; 512];
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = stream.read(&mut buf).unwrap();
                assert!(n > 0, "SSE stream {i} closed before head");
                head.extend_from_slice(&buf[..n]);
            }
            let head_str = String::from_utf8_lossy(&head);
            assert!(
                head_str.starts_with("HTTP/1.1 200 OK"),
                "SSE stream {i} did not open: {head_str}"
            );
            held_streams.push(stream);
        }

        // 65th authenticated SSE request gets 503 Service Unavailable with CORS.
        let overflow = send_raw_bytes_over_socket(
            discovery.port,
            format!(
                "GET /events HTTP/1.1\r\nhost: 127.0.0.1\r\norigin: https://tauri.localhost\r\nauthorization: Bearer {}\r\nconnection: close\r\n\r\n",
                discovery.token
            )
            .into_bytes(),
        )
        .join()
        .unwrap();
        assert!(
            overflow.starts_with("HTTP/1.1 503 Service Unavailable"),
            "expected 503 for 65th SSE stream, got: {overflow}"
        );
        assert!(
            overflow.contains("access-control-allow-origin: https://tauri.localhost"),
            "expected webview CORS on 503: {overflow}"
        );

        // 65th unauthenticated SSE request still gets 401 Unauthorized (auth before permit).
        let unauth = send_raw_bytes_over_socket(
            discovery.port,
            b"GET /events HTTP/1.1\r\nhost: 127.0.0.1\r\norigin: https://tauri.localhost\r\nconnection: close\r\n\r\n".to_vec(),
        )
        .join()
        .unwrap();
        assert!(
            unauth.starts_with("HTTP/1.1 401 Unauthorized"),
            "expected 401 for unauthenticated 65th SSE request, got: {unauth}"
        );
        assert!(
            unauth.contains("access-control-allow-origin: https://tauri.localhost"),
            "expected webview CORS on 401: {unauth}"
        );

        // Concurrent authenticated POST / still succeeds while all 64 SSE streams are open.
        let body = rpc_body(json!(1), "post_review", review_params("/demo"));
        let rpc = send_over_socket(discovery.port, &discovery.token, body)
            .join()
            .unwrap();
        assert!(
            rpc.starts_with("HTTP/1.1 200 OK"),
            "RPC should not be starved by 64 SSE streams: {rpc}"
        );
        let parsed: Value = serde_json::from_str(
            rpc.split("\r\n\r\n")
                .nth(1)
                .expect("RPC response should contain a JSON body"),
        )
        .unwrap();
        assert!(
            parsed.get("error").is_none(),
            "expected JSON-RPC success without error, got: {parsed}"
        );
        assert!(
            parsed["result"]["submission_id"].as_i64().unwrap_or(0) > 0,
            "expected positive submission_id, got: {parsed}"
        );

        drop(held_streams);
        handle.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn chunked_transfer_encoding_and_framing_validation() {
        use std::io::{Read, Write};
        use std::net::TcpStream;

        let pool = test_pool().await;
        seed_repo(&pool, "/demo").await;
        let admin = crate::identity::create_first_admin_in_pool(&pool, "ops")
            .await
            .unwrap();
        let dir = crate::testutil::test_path("transport-framing");
        std::fs::create_dir_all(&dir).unwrap();
        let handle = start(
            pool,
            test_deps(&dir, Arc::new(|_| {}), noop_refreshes(), noop_comment_changes()),
            test_config(0),
            McpStatusHandle::for_config(&test_config(0)),
        )
        .await
        .unwrap()
        .unwrap();
        let discovery: EndpointDiscovery =
            serde_json::from_slice(&std::fs::read(endpoint_config_path(&dir)).unwrap()).unwrap();

        // Valid multi-chunk request with chunk extension, trailer, and split terminator.
        let body = rpc_body(json!(42), "post_review", review_params("/demo"));
        let split_at = body.len() / 2;
        let (part1, part2) = body.split_at(split_at);
        let first_write = format!(
            "POST / HTTP/1.1\r\nhost: 127.0.0.1\r\nauthorization: Bearer {}\r\ncontent-type: application/json\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n{:x};ext=val\r\n{}\r\n{:x}\r\n{}\r\n0;final=1\r\nX-Trailer: ok\r\n\r",
            discovery.token,
            part1.len(),
            part1,
            part2.len(),
            part2,
        );
        let port = discovery.port;
        let chunked_response = std::thread::spawn(move || {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            stream.write_all(first_write.as_bytes()).unwrap();
            std::thread::sleep(Duration::from_millis(20));
            stream.write_all(b"\n").unwrap();
            let mut response = Vec::new();
            stream.read_to_end(&mut response).unwrap();
            String::from_utf8_lossy(&response).into_owned()
        })
        .join()
        .unwrap();
        assert!(
            chunked_response.starts_with("HTTP/1.1 200 OK"),
            "expected 200 OK for valid chunked POST, got: {chunked_response}"
        );
        let parsed: Value =
            serde_json::from_str(chunked_response.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert!(parsed["result"]["submission_id"].as_i64().unwrap() > 0);

        // Oversized chunked body (> 3 MiB) -> 413 Content Too Large.
        let too_large = send_raw_bytes_over_socket(
            discovery.port,
            format!(
                "POST / HTTP/1.1\r\nhost: 127.0.0.1\r\nauthorization: Bearer {}\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n300001\r\n",
                discovery.token
            )
            .into_bytes(),
        )
        .join()
        .unwrap();
        assert!(
            too_large.starts_with("HTTP/1.1 413 Content Too Large"),
            "expected 413 for oversized chunk, got: {too_large}"
        );
        assert!(too_large.contains("-32003"), "unexpected body: {too_large}");

        // Malformed Content-Length -> 400 Bad Request with webview CORS on /api/*.
        let bad_cl = send_raw_bytes_over_socket(
            discovery.port,
            format!(
                "POST /api/list_repos HTTP/1.1\r\nhost: 127.0.0.1\r\norigin: tauri://localhost\r\nauthorization: Bearer {}\r\ncontent-length: abc\r\nconnection: close\r\n\r\n",
                admin.secret
            )
            .into_bytes(),
        )
        .join()
        .unwrap();
        assert!(
            bad_cl.starts_with("HTTP/1.1 400 Bad Request"),
            "expected 400 for malformed Content-Length, got: {bad_cl}"
        );
        assert!(
            bad_cl.contains("access-control-allow-origin: tauri://localhost"),
            "expected CORS on 400 /api/*: {bad_cl}"
        );

        // Conflicting dual Content-Length -> 400 Bad Request.
        let dual_cl = send_raw_bytes_over_socket(
            discovery.port,
            format!(
                "POST / HTTP/1.1\r\nhost: 127.0.0.1\r\nauthorization: Bearer {}\r\ncontent-length: 5\r\ncontent-length: 10\r\nconnection: close\r\n\r\n",
                discovery.token
            )
            .into_bytes(),
        )
        .join()
        .unwrap();
        assert!(
            dual_cl.starts_with("HTTP/1.1 400 Bad Request"),
            "expected 400 for conflicting dual Content-Length, got: {dual_cl}"
        );

        // Non-UTF-8 Content-Length -> 400 Bad Request.
        let mut non_utf8 = format!(
            "POST / HTTP/1.1\r\nhost: 127.0.0.1\r\nauthorization: Bearer {}\r\ncontent-length: ",
            discovery.token
        )
        .into_bytes();
        non_utf8.extend_from_slice(&[0xff, 0xfe]);
        non_utf8.extend_from_slice(b"\r\nconnection: close\r\n\r\n");
        let non_utf8_resp = send_raw_bytes_over_socket(discovery.port, non_utf8)
            .join()
            .unwrap();
        assert!(
            non_utf8_resp.starts_with("HTTP/1.1 400 Bad Request"),
            "expected 400 for non-UTF-8 Content-Length, got: {non_utf8_resp}"
        );

        // Transfer-Encoding: chunked + Content-Length: 5 -> 400 Bad Request.
        let te_and_cl = send_raw_bytes_over_socket(
            discovery.port,
            format!(
                "POST / HTTP/1.1\r\nhost: 127.0.0.1\r\nauthorization: Bearer {}\r\ntransfer-encoding: chunked\r\ncontent-length: 5\r\nconnection: close\r\n\r\n",
                discovery.token
            )
            .into_bytes(),
        )
        .join()
        .unwrap();
        assert!(
            te_and_cl.starts_with("HTTP/1.1 400 Bad Request"),
            "expected 400 for TE + CL conflict, got: {te_and_cl}"
        );

        // Transfer-Encoding: gzip -> 501 Not Implemented with webview CORS on /api/*.
        let gzip = send_raw_bytes_over_socket(
            discovery.port,
            format!(
                "POST /api/list_repos HTTP/1.1\r\nhost: 127.0.0.1\r\norigin: tauri://localhost\r\nauthorization: Bearer {}\r\ntransfer-encoding: gzip\r\nconnection: close\r\n\r\n",
                admin.secret
            )
            .into_bytes(),
        )
        .join()
        .unwrap();
        assert!(
            gzip.starts_with("HTTP/1.1 501 Not Implemented"),
            "expected 501 for gzip Transfer-Encoding, got: {gzip}"
        );
        assert!(
            gzip.contains("access-control-allow-origin: tauri://localhost"),
            "expected CORS on 501 /api/*: {gzip}"
        );

        // Empty, extension-only, and malformed chunk-size lines -> 400 Bad Request.
        for bad_chunk in ["\r\n", ";ext\r\n", "zzzz\r\n"] {
            let resp = send_raw_bytes_over_socket(
                discovery.port,
                format!(
                    "POST / HTTP/1.1\r\nhost: 127.0.0.1\r\nauthorization: Bearer {}\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n{bad_chunk}",
                    discovery.token
                )
                .into_bytes(),
            )
            .join()
            .unwrap();
            assert!(
                resp.starts_with("HTTP/1.1 400 Bad Request"),
                "expected 400 for bad chunk line {bad_chunk:?}, got: {resp}"
            );
        }

        handle.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sse_unauthorized_includes_webview_cors_for_allowlisted_origin_only() {
        let pool = test_pool().await;
        let dir = crate::testutil::test_path("transport-sse-401-cors");
        std::fs::create_dir_all(&dir).unwrap();
        let (events, _receiver) = tokio::sync::broadcast::channel::<PushEvent>(16);
        let handle = start_with_events(
            pool,
            test_deps(&dir, Arc::new(|_| {}), noop_refreshes(), noop_comment_changes()),
            test_config(0),
            McpStatusHandle::for_config(&test_config(0)),
            Some(events),
        )
        .await
        .unwrap()
        .unwrap();
        let port = handle_local_port(&dir);

        let webview_401 = send_raw_bytes_over_socket(
            port,
            b"GET /events HTTP/1.1\r\nhost: 127.0.0.1\r\norigin: https://tauri.localhost\r\nauthorization: Bearer wrong\r\nconnection: close\r\n\r\n".to_vec(),
        )
        .join()
        .unwrap();
        assert!(
            webview_401.starts_with("HTTP/1.1 401 Unauthorized"),
            "expected 401 Unauthorized, got: {webview_401}"
        );
        assert!(
            webview_401.contains("access-control-allow-origin: https://tauri.localhost"),
            "expected webview CORS header on SSE 401, got: {webview_401}"
        );

        let evil_401 = send_raw_bytes_over_socket(
            port,
            b"GET /events HTTP/1.1\r\nhost: 127.0.0.1\r\norigin: https://evil.example\r\nauthorization: Bearer wrong\r\nconnection: close\r\n\r\n".to_vec(),
        )
        .join()
        .unwrap();
        assert!(
            evil_401.starts_with("HTTP/1.1 401 Unauthorized"),
            "expected 401 Unauthorized, got: {evil_401}"
        );
        assert!(
            !evil_401.contains("access-control"),
            "untrusted origin must not receive CORS header: {evil_401}"
        );

        handle.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn post_review_canonicalizes_empty_tree_sha_in_submission_arrival() {
        let pool = test_pool().await;
        seed_repo(&pool, "/demo").await;
        let (arrivals, received) = recording_sink();
        let (state, secret) = test_state(pool, arrivals).await;
        let mut params = review_params("/demo");
        params["base_sha"] = json!("4b825dc642cb6eb9a060e54bf8d69288fbee4904");
        let (status, _) =
            post(state, Some(&secret), &rpc_body(json!(7), "post_review", params)).await;
        assert_eq!(status, StatusCode::OK);
        let arrivals = received.lock().unwrap();
        assert_eq!(arrivals.len(), 1);
        assert_eq!(arrivals[0].base_sha, "empty-tree");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn authenticated_post_runs_single_pass_auth_and_succeeds() {
        let pool = test_pool().await;
        seed_repo(&pool, "/demo").await;
        sqlx::query("CREATE TABLE auth_updates (id INTEGER PRIMARY KEY)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "CREATE TRIGGER count_auth_updates AFTER UPDATE OF last_used_at ON agent_tokens \
             BEGIN INSERT INTO auth_updates (id) VALUES (NULL); END;",
        )
        .execute(&pool)
        .await
        .unwrap();
        let dir = crate::testutil::test_path("transport-single-pass-auth");
        std::fs::create_dir_all(&dir).unwrap();
        let handle = start(
            pool.clone(),
            test_deps(&dir, Arc::new(|_| {}), noop_refreshes(), noop_comment_changes()),
            test_config(0),
            McpStatusHandle::for_config(&test_config(0)),
        )
        .await
        .unwrap()
        .unwrap();
        let discovery: EndpointDiscovery =
            serde_json::from_slice(&std::fs::read(endpoint_config_path(&dir)).unwrap()).unwrap();

        let body = rpc_body(json!(1), "post_review", review_params("/demo"));
        let response = send_over_socket(discovery.port, &discovery.token, body)
            .join()
            .unwrap();
        handle.stop();
        assert!(
            response.starts_with("HTTP/1.1 200 OK"),
            "unexpected response: {response}"
        );
        let updates: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM auth_updates")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(updates, 1, "bearer auth must execute exactly once per request");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn handler_timeout_exceeds_fetch_timeout_and_stall_limit() {
        assert!(HANDLER_TIMEOUT > crate::git::GIT_TIMEOUT + crate::git::FETCH_TIMEOUT);
        assert!(HANDLER_TIMEOUT > crate::git::REMOTE_TIMEOUT + crate::git::REMOTE_FETCH_TIMEOUT);
        assert!(HANDLER_TIMEOUT > CONNECTION_STALL_LIMIT);
        assert_eq!(HANDLER_TIMEOUT, Duration::from_secs(420));
        assert_eq!(CONNECTION_STALL_LIMIT, Duration::from_secs(30));
    }

    #[tokio::test]
    async fn bounded_sse_write_times_out_on_stalled_writer() {
        // A 1-byte duplex channel with no reader stalls a 64-byte write until
        // the write timeout expires.
        let (mut writer, _stalled_reader) = tokio::io::duplex(1);
        let start = tokio::time::Instant::now();
        let result =
            write_sse_bytes_bounded(&mut writer, &[b'a'; 64], Duration::from_millis(50)).await;
        assert!(result.is_err(), "stalled SSE write must time out");
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "bounded SSE write should fail promptly"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn transport_handle_wait_returns_ok_after_shutdown() {
        let pool = test_pool().await;
        let dir = crate::testutil::test_path("transport-handle-wait");
        std::fs::create_dir_all(&dir).unwrap();
        let handle = start(
            pool,
            test_deps(&dir, Arc::new(|_| {}), noop_refreshes(), noop_comment_changes()),
            test_config(0),
            McpStatusHandle::for_config(&test_config(0)),
        )
        .await
        .unwrap()
        .unwrap();

        let shutdown_flag = Arc::clone(&handle.shutdown);
        let trigger = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            shutdown_flag.store(true, Ordering::Relaxed);
        });
        let outcome = tokio::task::spawn_blocking(move || handle.wait())
            .await
            .unwrap();
        trigger.join().unwrap();
        assert_eq!(outcome, Ok(()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_endpoint_config_overwrites_atomically_without_leaving_temp_files() {
        let dir = crate::testutil::test_path("transport-atomic-config");
        std::fs::create_dir_all(&dir).unwrap();
        let path = endpoint_config_path(&dir);

        write_endpoint_config(&path, 45123, "tok-1").unwrap();
        write_endpoint_config(&path, 45124, "tok-2").unwrap();

        let parsed: EndpointDiscovery =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(parsed, EndpointDiscovery { port: 45124, token: "tok-2".into() });

        let tmp_files: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(tmp_files.is_empty(), "leftover temp files found: {tmp_files:?}");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "the config file must be owner-only");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_host_port_brackets_ipv6_addresses() {
        assert_eq!(format_host_port("::1", 9890), "[::1]:9890");
        assert_eq!(format_host_port("127.0.0.1", 9890), "127.0.0.1:9890");
        let status = ListenerStatus {
            enabled: true,
            running: true,
            address: "::1".into(),
            port: 9890,
            error: None,
            config_path: String::new(),
            skill_dir: String::new(),
        };
        assert_eq!(tray_status_line(&status), "Agent API at [::1]:9890");
    }

    #[test]
    fn write_endpoint_config_handles_existing_tmp_and_retries_collisions() {
        let dir = crate::testutil::test_path("transport-config-tmp-collision");
        std::fs::create_dir_all(&dir).unwrap();
        let path = endpoint_config_path(&dir);
        let pid = std::process::id();
        let next_counter = CONFIG_TMP_COUNTER.load(Ordering::Relaxed);

        // Pre-create orphan temp files at counter 0 and at the current counter.
        let orphan_zero = dir.join(format!("config.json.{pid}.0.tmp"));
        let orphan_next = dir.join(format!("config.json.{pid}.{next_counter}.tmp"));
        std::fs::write(&orphan_zero, b"stale-0").unwrap();
        std::fs::write(&orphan_next, b"stale-next").unwrap();

        write_endpoint_config(&path, 45125, "tok-fresh").unwrap();
        let parsed: EndpointDiscovery =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(parsed, EndpointDiscovery { port: 45125, token: "tok-fresh".into() });
        assert_eq!(std::fs::read(&orphan_zero).unwrap(), b"stale-0");
        assert_eq!(std::fs::read(&orphan_next).unwrap(), b"stale-next");

        // Exercise AlreadyExists retry loop directly with deterministic colliding names.
        let c1 = dir.join("collide-1.tmp");
        let c2 = dir.join("collide-2.tmp");
        std::fs::write(&c1, b"preexisting-1").unwrap();
        std::fs::write(&c2, b"preexisting-2").unwrap();
        let mut attempt = 0usize;
        let (created_path, file) = open_unique_config_tmp(&dir, || {
            attempt += 1;
            format!("collide-{attempt}.tmp")
        })
        .unwrap();
        drop(file);
        assert_eq!(attempt, 3);
        assert_eq!(created_path, dir.join("collide-3.tmp"));
        assert_eq!(std::fs::read(&c1).unwrap(), b"preexisting-1");
        assert_eq!(std::fs::read(&c2).unwrap(), b"preexisting-2");

        // Exhausting all retry attempts returns an error instead of looping forever.
        let exhausted = open_unique_config_tmp(&dir, || "collide-1.tmp".to_string());
        assert!(exhausted.is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn http10_rejects_transfer_encoding_and_allows_content_length() {
        let pool = test_pool().await;
        seed_repo(&pool, "/demo").await;
        let dir = crate::testutil::test_path("transport-http10-framing");
        std::fs::create_dir_all(&dir).unwrap();
        let handle = start(
            pool,
            test_deps(&dir, Arc::new(|_| {}), noop_refreshes(), noop_comment_changes()),
            test_config(0),
            McpStatusHandle::for_config(&test_config(0)),
        )
        .await
        .unwrap()
        .unwrap();
        let discovery: EndpointDiscovery =
            serde_json::from_slice(&std::fs::read(endpoint_config_path(&dir)).unwrap()).unwrap();

        for te in ["chunked", "gzip"] {
            let resp = send_raw_bytes_over_socket(
                discovery.port,
                format!(
                    "POST / HTTP/1.0\r\nhost: 127.0.0.1\r\nauthorization: Bearer {}\r\ntransfer-encoding: {te}\r\n\r\n0\r\n\r\n",
                    discovery.token
                )
                .into_bytes(),
            )
            .join()
            .unwrap();
            assert!(
                resp.starts_with("HTTP/1.1 400 Bad Request"),
                "expected 400 for HTTP/1.0 Transfer-Encoding: {te}, got: {resp}"
            );
        }

        let body = rpc_body(json!(9), "post_review", review_params("/demo"));
        let ok = send_raw_bytes_over_socket(
            discovery.port,
            format!(
                "POST / HTTP/1.0\r\nhost: 127.0.0.1\r\nauthorization: Bearer {}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
                discovery.token,
                body.len(),
                body
            )
            .into_bytes(),
        )
        .join()
        .unwrap();
        assert!(
            ok.starts_with("HTTP/1.1 200 OK"),
            "expected 200 OK for HTTP/1.0 fixed-length POST, got: {ok}"
        );
        let parsed: Value =
            serde_json::from_str(ok.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert!(parsed["result"]["submission_id"].as_i64().unwrap() > 0);

        handle.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn expect_100_continue_handshake_and_refusals() {
        use std::io::{Read, Write};
        use std::net::TcpStream;

        let pool = test_pool().await;
        seed_repo(&pool, "/demo").await;
        let dir = crate::testutil::test_path("transport-expect-100");
        std::fs::create_dir_all(&dir).unwrap();
        let handle = start(
            pool,
            test_deps(&dir, Arc::new(|_| {}), noop_refreshes(), noop_comment_changes()),
            test_config(0),
            McpStatusHandle::for_config(&test_config(0)),
        )
        .await
        .unwrap()
        .unwrap();
        let discovery: EndpointDiscovery =
            serde_json::from_slice(&std::fs::read(endpoint_config_path(&dir)).unwrap()).unwrap();

        // Valid authenticated HTTP/1.1 Expect: 100-Continue receives interim 100 Continue,
        // then completes the POST after sending the body.
        let body = rpc_body(json!(11), "post_review", review_params("/demo"));
        let port = discovery.port;
        let token = discovery.token.clone();
        let body_clone = body.clone();
        let (interim, final_resp) = std::thread::spawn(move || {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let head = format!(
                "POST / HTTP/1.1\r\nhost: 127.0.0.1\r\nauthorization: Bearer {token}\r\ncontent-type: application/json\r\nexpect: 100-Continue\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body_clone.len()
            );
            stream.write_all(head.as_bytes()).unwrap();
            let mut interim = Vec::new();
            let mut buf = [0u8; 256];
            while !interim.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = stream.read(&mut buf).unwrap();
                assert!(n > 0, "socket closed before 100 Continue");
                interim.extend_from_slice(&buf[..n]);
            }
            stream.write_all(body_clone.as_bytes()).unwrap();
            let mut rest = Vec::new();
            stream.read_to_end(&mut rest).unwrap();
            (
                String::from_utf8_lossy(&interim).into_owned(),
                String::from_utf8_lossy(&rest).into_owned(),
            )
        })
        .join()
        .unwrap();
        assert_eq!(interim, "HTTP/1.1 100 Continue\r\n\r\n");
        assert!(
            final_resp.starts_with("HTTP/1.1 200 OK"),
            "expected 200 OK after 100 Continue, got: {final_resp}"
        );
        let parsed: Value =
            serde_json::from_str(final_resp.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert!(parsed["result"]["submission_id"].as_i64().unwrap() > 0);

        // Unauthenticated Expect: 100-continue gets 401 directly without 100 Continue.
        let unauth = send_raw_bytes_over_socket(
            discovery.port,
            b"POST / HTTP/1.1\r\nhost: 127.0.0.1\r\nexpect: 100-continue\r\ncontent-length: 100\r\nconnection: close\r\n\r\n".to_vec(),
        )
        .join()
        .unwrap();
        assert!(
            unauth.starts_with("HTTP/1.1 401 Unauthorized"),
            "expected 401 without 100 Continue, got: {unauth}"
        );
        assert!(!unauth.contains("100 Continue"), "must not send 100 Continue on 401: {unauth}");

        // Oversized Content-Length with Expect: 100-continue gets 413 without 100 Continue.
        let too_large = send_raw_bytes_over_socket(
            discovery.port,
            format!(
                "POST / HTTP/1.1\r\nhost: 127.0.0.1\r\nauthorization: Bearer {}\r\nexpect: 100-continue\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                discovery.token,
                TRANSPORT_BODY_GUARD_BYTES + 1
            )
            .into_bytes(),
        )
        .join()
        .unwrap();
        assert!(
            too_large.starts_with("HTTP/1.1 413 Content Too Large"),
            "expected 413 without 100 Continue, got: {too_large}"
        );
        assert!(
            !too_large.contains("100 Continue"),
            "must not send 100 Continue on 413: {too_large}"
        );

        // Unsupported Expect value returns 417 Expectation Failed.
        let unsupported = send_raw_bytes_over_socket(
            discovery.port,
            format!(
                "POST / HTTP/1.1\r\nhost: 127.0.0.1\r\nauthorization: Bearer {}\r\nexpect: unsupported-token\r\ncontent-length: 2\r\nconnection: close\r\n\r\n",
                discovery.token
            )
            .into_bytes(),
        )
        .join()
        .unwrap();
        assert!(
            unsupported.starts_with("HTTP/1.1 417 Expectation Failed"),
            "expected 417 for unsupported Expect, got: {unsupported}"
        );

        handle.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn token_revoked_or_deleted_mid_body_fails_closed_with_401() {
        use std::io::{Read, Write};
        use std::net::TcpStream;

        let pool = test_pool().await;
        seed_repo(&pool, "/demo").await;
        sqlx::query("CREATE TABLE auth_updates (id INTEGER PRIMARY KEY)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "CREATE TRIGGER count_auth_updates AFTER UPDATE OF last_used_at ON agent_tokens \
             BEGIN INSERT INTO auth_updates (id) VALUES (NULL); END;",
        )
        .execute(&pool)
        .await
        .unwrap();

        let agent = crate::agents::create_agent_token_in_pool(&pool, "ephemeral-agent")
            .await
            .unwrap();
        let admin = crate::identity::create_first_admin_in_pool(&pool, "ops")
            .await
            .unwrap();
        let second_human_token =
            crate::identity::create_user_token_in_pool(&pool, admin.user.id)
                .await
                .unwrap();

        let dir = crate::testutil::test_path("transport-mid-body-revoke");
        std::fs::create_dir_all(&dir).unwrap();
        let handle = start(
            pool.clone(),
            test_deps(&dir, Arc::new(|_| {}), noop_refreshes(), noop_comment_changes()),
            test_config(0),
            McpStatusHandle::for_config(&test_config(0)),
        )
        .await
        .unwrap()
        .unwrap();
        let port = handle_local_port(&dir);

        // 1. Agent token revoked mid-body on POST / must fail closed with 401,
        // commit no submission, and bump last_used_at only once.
        let body = rpc_body(json!(77), "post_review", review_params("/demo"));
        let (part1, part2) = body.split_at(body.len() / 2);
        let head_and_part1 = format!(
            "POST / HTTP/1.1\r\nhost: 127.0.0.1\r\nauthorization: Bearer {}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            agent.secret,
            body.len(),
            part1
        );
        let part2_bytes = part2.as_bytes().to_vec();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let agent_thread = std::thread::spawn(move || {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            stream.write_all(head_and_part1.as_bytes()).unwrap();
            release_rx.recv().unwrap();
            stream.write_all(&part2_bytes).unwrap();
            let mut response = Vec::new();
            stream.read_to_end(&mut response).unwrap();
            String::from_utf8_lossy(&response).into_owned()
        });

        // Wait until pre-body auth has run (last_used_at set on the fresh token).
        let mut saw_auth = false;
        for _ in 0..400 {
            let last_used: Option<i64> =
                sqlx::query_scalar("SELECT last_used_at FROM agent_tokens WHERE id = ?")
                    .bind(agent.token.id)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            if last_used.is_some() {
                saw_auth = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(saw_auth, "timed out waiting for pre-body agent auth");

        // Revoke the agent token while the server is blocked reading the body.
        sqlx::query("UPDATE agent_tokens SET revoked_at = 1 WHERE id = ?")
            .bind(agent.token.id)
            .execute(&pool)
            .await
            .unwrap();
        release_tx.send(()).unwrap();
        let agent_resp = agent_thread.join().unwrap();
        assert!(
            agent_resp.starts_with("HTTP/1.1 401 Unauthorized"),
            "expected 401 when agent token revoked mid-body, got: {agent_resp}"
        );
        assert!(agent_resp.contains("-32001"), "expected -32001 body: {agent_resp}");
        let submissions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM submissions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(submissions, 0, "revoked token must not commit submission");
        let updates: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM auth_updates")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(updates, 1, "post-body liveness check must not write last_used_at again");

        // 2. Human token deleted mid-body on POST /api/list_repos must fail closed
        // with 401 and webview CORS.
        let human_body = "{}";
        let head_and_part1 = format!(
            "POST /api/list_repos HTTP/1.1\r\nhost: 127.0.0.1\r\norigin: tauri://localhost\r\nauthorization: Bearer {}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{{",
            second_human_token.secret,
            human_body.len()
        );
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let human_thread = std::thread::spawn(move || {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            stream.write_all(head_and_part1.as_bytes()).unwrap();
            release_rx.recv().unwrap();
            stream.write_all(b"}").unwrap();
            let mut response = Vec::new();
            stream.read_to_end(&mut response).unwrap();
            String::from_utf8_lossy(&response).into_owned()
        });

        let mut saw_human_auth = false;
        for _ in 0..400 {
            let last_used: Option<i64> =
                sqlx::query_scalar("SELECT last_used_at FROM user_tokens WHERE id = ?")
                    .bind(second_human_token.token.id)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            if last_used.is_some() {
                saw_human_auth = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(saw_human_auth, "timed out waiting for pre-body human auth");

        crate::identity::delete_user_token_in_pool(&pool, second_human_token.token.id)
            .await
            .unwrap();
        release_tx.send(()).unwrap();
        let human_resp = human_thread.join().unwrap();
        assert!(
            human_resp.starts_with("HTTP/1.1 401 Unauthorized"),
            "expected 401 when human token deleted mid-body, got: {human_resp}"
        );
        assert!(
            human_resp.contains("access-control-allow-origin: tauri://localhost"),
            "expected webview CORS on mid-body 401: {human_resp}"
        );

        handle.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
