//! Authoritative parser, validator, canonical URL builder, ingress buffer, and
//! read-only resolver for `worktreeview://` deep links.

use crate::git::{canonical_base_sha, resolve_ref, validate_file, validate_ref, RemoteTarget};
use crate::home::HOME_ARG;
use crate::{plain_path, sanitize, CommandError};
use serde::Serialize;
use sqlx::{Row, SqlitePool};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tauri::{Emitter, Manager};

pub(crate) const SCHEME: &str = "worktreeview";
pub(crate) const MAX_URL_BYTES: usize = 2048;
pub(crate) const EVENT_NAME: &str = "deep-link-received";

const WARM_DEDUP_WINDOW: Duration = Duration::from_millis(500);

const KNOWN_QUERY_KEYS: &[&str] = &[
    "path", "base", "ref", "commit", "file", "server", "line", "lines", "scope", "reversed",
    "view", "repo", "state",
];

// Runtime OS protocol registration runs only for release Linux AppImages,
// where no package manager installs a `.desktop` file.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn should_register_runtime(
    is_linux: bool,
    is_debug: bool,
    has_appimage: bool,
    store_managed: bool,
) -> bool {
    is_linux && !is_debug && has_appimage && !store_managed
}

pub(crate) fn has_scheme_prefix(raw: &str) -> bool {
    let trimmed = raw.trim_matches(|c: char| c.is_ascii_whitespace());
    let prefix_len = SCHEME.len();
    trimmed.len() >= prefix_len + 3
        && trimmed.as_bytes()[..prefix_len].eq_ignore_ascii_case(SCHEME.as_bytes())
        && &trimmed.as_bytes()[prefix_len..prefix_len + 3] == b"://"
}

// Bound untrusted CLI arguments before buffering or IPC while keeping
// oversized inputs > MAX_URL_BYTES and preserving raw control characters and
// padding so parse_deep_link validates the original input before trimming.
pub(crate) fn bound_ingress_url(raw: &str) -> String {
    if raw.len() <= MAX_URL_BYTES {
        return raw.to_string();
    }
    let mut end = MAX_URL_BYTES + 1;
    while end < raw.len() && !raw.is_char_boundary(end) {
        end += 1;
    }
    raw[..end].to_string()
}

// Extracts the last `worktreeview://` token from a launch argv while mirroring
// `home::home_arg_from`'s `--home` consumption rules so the two flags coexist.
pub(crate) fn deep_link_arg_from<I>(args: I) -> Option<String>
where
    I: IntoIterator<Item = OsString>,
{
    let mut args = args.into_iter().peekable();
    let _ = args.next();
    let home_prefix = format!("{HOME_ARG}=");
    let mut found = None;
    while let Some(arg) = args.next() {
        let Ok(arg) = arg.into_string() else {
            continue;
        };
        if arg.starts_with(&home_prefix) {
            continue;
        }
        if arg == HOME_ARG {
            if let Some(next) = args.peek() {
                if next.to_str().map_or(true, |value| !value.starts_with('-')) {
                    let _ = args.next();
                }
            }
            continue;
        }
        if has_scheme_prefix(&arg) {
            found = Some(bound_ingress_url(&arg));
        }
    }
    found
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct DeepLinkEvent {
    pub id: u64,
    pub url: String,
}

#[derive(Default)]
struct PendingState {
    next_id: u64,
    pending: Option<DeepLinkEvent>,
    drained: bool,
    last_delivered: Option<(String, Instant)>,
}

#[derive(Default)]
pub(crate) struct PendingDeepLink(Mutex<PendingState>);

impl PendingDeepLink {
    fn dedup_key(raw: &str) -> String {
        if let Ok(parsed) = parse_deep_link(raw) {
            return format!("{parsed:?}");
        }
        tauri::Url::parse(raw.trim())
            .map(|url| url.to_string())
            .unwrap_or_else(|_| raw.trim().to_string())
    }

    pub(crate) fn record_cold(&self, url: String) -> DeepLinkEvent {
        self.record_cold_at(url, Instant::now())
    }

    fn record_cold_at(&self, url: String, now: Instant) -> DeepLinkEvent {
        let url = bound_ingress_url(&url);
        let key = Self::dedup_key(&url);
        let mut state = self.0.lock().expect("pending deep link mutex poisoned");
        state.last_delivered = Some((key, now));
        state.next_id += 1;
        let event = DeepLinkEvent {
            id: state.next_id,
            url,
        };
        state.pending = Some(event.clone());
        event
    }

    pub(crate) fn take(&self) -> Option<DeepLinkEvent> {
        let mut state = self.0.lock().expect("pending deep link mutex poisoned");
        state.drained = true;
        state.pending.take()
    }

    pub(crate) fn record_warm(&self, url: String) -> Option<DeepLinkEvent> {
        self.record_warm_at(url, Instant::now())
    }

    fn record_warm_at(&self, url: String, now: Instant) -> Option<DeepLinkEvent> {
        let url = bound_ingress_url(&url);
        let key = Self::dedup_key(&url);
        let mut state = self.0.lock().expect("pending deep link mutex poisoned");
        if let Some((last_key, last_at)) = &state.last_delivered {
            if last_key == &key && now.saturating_duration_since(*last_at) < WARM_DEDUP_WINDOW {
                return None;
            }
        }
        state.last_delivered = Some((key, now));
        state.next_id += 1;
        let event = DeepLinkEvent {
            id: state.next_id,
            url,
        };
        if !state.drained {
            state.pending = Some(event.clone());
        }
        Some(event)
    }
}

pub(crate) fn deliver_warm_url(app: &tauri::AppHandle, raw: String) {
    let Some(pending) = app.try_state::<PendingDeepLink>() else {
        return;
    };
    if let Some(event) = pending.record_warm(raw) {
        let _ = app.emit(EVENT_NAME, event);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedDeepLink {
    pub server: Option<String>,
    pub route: ParsedRoute,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ParsedRoute {
    Review {
        path: String,
        base: Option<String>,
        target_ref: Option<String>,
        commit: Option<String>,
        scope: Option<String>,
        reversed: bool,
        file: Option<String>,
        line: Option<u32>,
        view: Option<String>,
    },
    Repo {
        path: String,
    },
    History {
        path: String,
        target_ref: Option<String>,
        commit: Option<String>,
        file: Option<String>,
    },
    Thread {
        comment_id: i64,
    },
    Canvas {
        comment_id: i64,
    },
    Request {
        request_id: i64,
    },
    Portal {
        tab: String,
        repo: Option<String>,
        state: Option<String>,
    },
}

fn invalid_deep_link(message: impl Into<String>) -> CommandError {
    CommandError::new("invalid_deep_link", message)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

// Strict percent-decoding: preserves '+' literally (Git refs and paths may
// carry '+'), rejects malformed escapes, invalid UTF-8, and decoded controls.
fn percent_decode(input: &str) -> Result<String, CommandError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return Err(invalid_deep_link(
                    "The deep link contains a malformed percent-escape.",
                ));
            }
            let Some(hi) = hex_nibble(bytes[index + 1]) else {
                return Err(invalid_deep_link(
                    "The deep link contains a malformed percent-escape.",
                ));
            };
            let Some(lo) = hex_nibble(bytes[index + 2]) else {
                return Err(invalid_deep_link(
                    "The deep link contains a malformed percent-escape.",
                ));
            };
            out.push((hi << 4) | lo);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    let decoded = String::from_utf8(out)
        .map_err(|_| invalid_deep_link("The deep link contains invalid UTF-8."))?;
    if decoded.chars().any(char::is_control) {
        return Err(invalid_deep_link(
            "The deep link contains invalid control characters.",
        ));
    }
    Ok(decoded)
}

fn parse_query_params(query: Option<&str>) -> Result<BTreeMap<String, String>, CommandError> {
    let mut params = BTreeMap::new();
    let Some(query) = query else {
        return Ok(params);
    };
    if query.is_empty() {
        return Ok(params);
    }
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (raw_key, raw_value) = match pair.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (pair, None),
        };
        let key = percent_decode(raw_key)?;
        let decoded_value = match raw_value {
            Some(v) => Some(percent_decode(v)?),
            None => None,
        };
        if KNOWN_QUERY_KEYS.contains(&key.as_str()) {
            let Some(value) = decoded_value else {
                return Err(invalid_deep_link(format!(
                    "The '{key}' parameter must have a value."
                )));
            };
            if value.is_empty() || value.trim().is_empty() {
                return Err(invalid_deep_link(format!(
                    "The '{key}' parameter must not be empty."
                )));
            }
            params.insert(key, value);
        }
    }
    Ok(params)
}

fn validate_deep_link_ref(value: &str, name: &str) -> Result<String, CommandError> {
    if value.is_empty() || value.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(invalid_deep_link(format!(
            "The '{name}' parameter contains invalid whitespace or control characters."
        )));
    }
    validate_ref(value, name).map_err(|err| invalid_deep_link(err.message))?;
    Ok(value.to_string())
}

fn validate_deep_link_file(value: &str) -> Result<String, CommandError> {
    let normalized = value.replace('\\', "/");
    let bytes = normalized.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(invalid_deep_link(
            "The 'file' parameter must be a relative path without a drive prefix.",
        ));
    }
    if normalized.starts_with('/') {
        return Err(invalid_deep_link(
            "The 'file' parameter must be a relative path.",
        ));
    }
    validate_file(&normalized).map_err(|err| invalid_deep_link(err.message))?;
    Ok(normalized)
}

fn parse_positive_i64(segment: &str, kind: &str) -> Result<i64, CommandError> {
    if segment.is_empty() || !segment.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid_deep_link(format!(
            "The {kind} link requires a positive numeric ID."
        )));
    }
    let id = segment
        .parse::<i64>()
        .map_err(|_| invalid_deep_link(format!("The {kind} ID is out of range.")))?;
    if id <= 0 {
        return Err(invalid_deep_link(format!(
            "The {kind} link requires a positive numeric ID."
        )));
    }
    Ok(id)
}

fn parse_positive_u32(value: &str, name: &str) -> Result<u32, CommandError> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid_deep_link(format!(
            "The '{name}' parameter must be a positive integer."
        )));
    }
    let parsed = value
        .parse::<u32>()
        .map_err(|_| invalid_deep_link(format!("The '{name}' parameter is out of range.")))?;
    if parsed == 0 {
        return Err(invalid_deep_link(format!(
            "The '{name}' parameter must be at least 1."
        )));
    }
    Ok(parsed)
}

fn parse_line_range(value: &str) -> Result<u32, CommandError> {
    let Some((start_str, end_str)) = value.split_once('-') else {
        return Err(invalid_deep_link(
            "The 'lines' parameter must use the form <start>-<end>.",
        ));
    };
    let start = parse_positive_u32(start_str, "lines")?;
    let end = parse_positive_u32(end_str, "lines")?;
    if start > end {
        return Err(invalid_deep_link(
            "The 'lines' range start must not exceed its end.",
        ));
    }
    Ok(start)
}

fn require_empty_path(path_part: Option<&str>, host: &str) -> Result<(), CommandError> {
    match path_part {
        None | Some("") => Ok(()),
        Some(_) => Err(invalid_deep_link(format!(
            "The '{host}' link does not accept extra path segments."
        ))),
    }
}

pub(crate) fn parse_deep_link(raw: &str) -> Result<ParsedDeepLink, CommandError> {
    if raw.is_empty() {
        return Err(invalid_deep_link("The deep link is empty."));
    }
    if raw.len() > MAX_URL_BYTES {
        return Err(invalid_deep_link(format!(
            "The deep link exceeds the {MAX_URL_BYTES}-byte limit."
        )));
    }
    if raw.chars().any(char::is_control) {
        return Err(invalid_deep_link(
            "The deep link contains invalid control characters.",
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(invalid_deep_link("The deep link is empty."));
    }
    let without_fragment = trimmed
        .split_once('#')
        .map_or(trimmed, |(before, _)| before);
    if !has_scheme_prefix(without_fragment) {
        return Err(invalid_deep_link(
            "Only worktreeview:// links are supported.",
        ));
    }
    let rest = &without_fragment[SCHEME.len() + 3..];
    let (authority_and_path, query_str) = match rest.split_once('?') {
        Some((ap, q)) => (ap, Some(q)),
        None => (rest, None),
    };
    let (host, path_part) = match authority_and_path.split_once('/') {
        Some((h, p)) => (h, Some(p)),
        None => (authority_and_path, None),
    };
    let params = parse_query_params(query_str)?;
    let server = params.get("server").map(|value| value.trim().to_string());

    let route = match host {
        "review" => {
            require_empty_path(path_part, "review")?;
            let path = params
                .get("path")
                .map(|value| value.trim_start().to_string())
                .ok_or_else(|| invalid_deep_link("A review link requires a 'path' parameter."))?;
            let base = params
                .get("base")
                .map(|value| validate_deep_link_ref(value, "base"))
                .transpose()?;
            let target_ref = params
                .get("ref")
                .map(|value| validate_deep_link_ref(value, "ref"))
                .transpose()?;
            let commit = params
                .get("commit")
                .map(|value| validate_deep_link_ref(value, "commit"))
                .transpose()?;
            if target_ref.is_some() && commit.is_some() {
                return Err(invalid_deep_link(
                    "A review link cannot specify both 'ref' and 'commit'.",
                ));
            }
            let scope = match params.get("scope").map(String::as_str) {
                None => None,
                Some(valid @ ("all" | "committed" | "working")) => Some(valid.to_string()),
                Some(_) => {
                    return Err(invalid_deep_link(
                        "The 'scope' parameter must be 'all', 'committed', or 'working'.",
                    ));
                }
            };
            if matches!(scope.as_deref(), Some("all" | "working")) {
                if target_ref.is_some() || commit.is_some() {
                    return Err(invalid_deep_link(
                        "All or working scope requires a worktree target without 'ref' or 'commit'.",
                    ));
                }
                if base.as_deref().map(canonical_base_sha) == Some("empty-tree") {
                    return Err(invalid_deep_link(
                        "The empty-tree base is only valid with committed scope.",
                    ));
                }
            }
            let reversed = match params.get("reversed").map(String::as_str) {
                None | Some("0") | Some("false") => false,
                Some("1") | Some("true") => true,
                Some(_) => {
                    return Err(invalid_deep_link(
                        "The 'reversed' parameter must be '1', '0', 'true', or 'false'.",
                    ));
                }
            };
            let file = params
                .get("file")
                .map(|value| validate_deep_link_file(value))
                .transpose()?;
            let explicit_line = params
                .get("line")
                .map(|value| parse_positive_u32(value, "line"))
                .transpose()?;
            let range_start = params
                .get("lines")
                .map(|value| parse_line_range(value))
                .transpose()?;
            let line = explicit_line.or(range_start);
            let view = match params.get("view").map(String::as_str) {
                None => None,
                Some(valid @ ("diff" | "file")) => Some(valid.to_string()),
                Some(_) => {
                    return Err(invalid_deep_link(
                        "The 'view' parameter must be 'diff' or 'file'.",
                    ));
                }
            };
            ParsedRoute::Review {
                path,
                base,
                target_ref,
                commit,
                scope,
                reversed,
                file,
                line,
                view,
            }
        }
        "repo" => {
            require_empty_path(path_part, "repo")?;
            let path = params
                .get("path")
                .map(|value| value.trim_start().to_string())
                .ok_or_else(|| invalid_deep_link("A repo link requires a 'path' parameter."))?;
            ParsedRoute::Repo { path }
        }
        "history" => {
            require_empty_path(path_part, "history")?;
            let path = params
                .get("path")
                .map(|value| value.trim_start().to_string())
                .ok_or_else(|| invalid_deep_link("A history link requires a 'path' parameter."))?;
            let target_ref = params
                .get("ref")
                .map(|value| validate_deep_link_ref(value, "ref"))
                .transpose()?;
            let commit = params
                .get("commit")
                .map(|value| validate_deep_link_ref(value, "commit"))
                .transpose()?;
            let file = params
                .get("file")
                .map(|value| validate_deep_link_file(value))
                .transpose()?;
            ParsedRoute::History {
                path,
                target_ref,
                commit,
                file,
            }
        }
        "thread" => {
            let segment = path_part.ok_or_else(|| {
                invalid_deep_link("The thread link requires a positive numeric ID.")
            })?;
            ParsedRoute::Thread {
                comment_id: parse_positive_i64(segment, "thread")?,
            }
        }
        "canvas" => {
            let segment = path_part.ok_or_else(|| {
                invalid_deep_link("The canvas link requires a positive numeric ID.")
            })?;
            ParsedRoute::Canvas {
                comment_id: parse_positive_i64(segment, "canvas")?,
            }
        }
        "request" => {
            let segment = path_part.ok_or_else(|| {
                invalid_deep_link("The request link requires a positive numeric ID.")
            })?;
            ParsedRoute::Request {
                request_id: parse_positive_i64(segment, "request")?,
            }
        }
        "portal" => {
            let tab = match path_part {
                None | Some("") => "inbox",
                Some(valid @ ("inbox" | "reviews" | "threads" | "activity")) => valid,
                Some(_) => {
                    return Err(invalid_deep_link(
                        "Unknown portal tab; expected inbox, reviews, threads, or activity.",
                    ));
                }
            };
            let repo = params
                .get("repo")
                .map(|value| value.trim_start().to_string());
            let state = match (tab, params.get("state").map(String::as_str)) {
                (_, None) | ("activity", Some(_)) => None,
                ("inbox", Some(valid @ ("waiting_on_you" | "in_flight" | "recent"))) => {
                    Some(valid.to_string())
                }
                ("reviews", Some(valid @ ("open" | "settled" | "stale" | "no_request" | "all"))) => {
                    Some(valid.to_string())
                }
                ("threads", Some(valid @ ("open" | "resolved" | "all"))) => Some(valid.to_string()),
                (tab, Some(value)) => {
                    return Err(invalid_deep_link(format!(
                        "Unknown state '{value}' for portal/{tab}."
                    )));
                }
            };
            ParsedRoute::Portal {
                tab: tab.to_string(),
                repo,
                state,
            }
        }
        _ => {
            return Err(invalid_deep_link(
                "Unknown deep-link target. Expected review, repo, history, thread, canvas, request, or portal.",
            ));
        }
    };

    Ok(ParsedDeepLink { server, route })
}

// Authoritative query-value percent-encoder mirrored in the webview.
// Leaves ASCII [A-Za-z0-9._~:/-] unencoded and percent-encodes all other UTF-8
// bytes as uppercase %XX.
pub(crate) fn encode_query_value(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        let unencoded = byte.is_ascii_alphanumeric()
            || matches!(byte, b'.' | b'_' | b'~' | b':' | b'/' | b'-');
        if unencoded {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[usize::from(byte >> 4)] as char);
            out.push(HEX[usize::from(byte & 0x0f)] as char);
        }
    }
    out
}

fn normalize_url_path(path: &str) -> String {
    let plain = plain_path(Path::new(path));
    let text = plain.to_str().unwrap_or(path);
    if is_windows_path(text) {
        text.replace('\\', "/")
    } else {
        text.to_string()
    }
}

fn is_windows_drive_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\')
}

fn is_windows_verbatim_drive_path(path: &str) -> bool {
    path.strip_prefix(r"\\?\")
        .is_some_and(is_windows_drive_path)
}

fn is_windows_path(path: &str) -> bool {
    is_windows_drive_path(path)
        || is_windows_verbatim_drive_path(path)
        || path.starts_with(r"\\")
}

fn is_unc_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    !is_windows_verbatim_drive_path(path)
        && bytes.len() >= 2
        && matches!(bytes[0], b'/' | b'\\')
        && matches!(bytes[1], b'/' | b'\\')
}

pub(crate) fn build_thread_url(root_comment_id: i64) -> String {
    format!("{SCHEME}://thread/{root_comment_id}")
}

pub(crate) fn build_canvas_url(comment_id: i64) -> String {
    format!("{SCHEME}://canvas/{comment_id}")
}

pub(crate) fn build_request_url(request_id: i64) -> String {
    format!("{SCHEME}://request/{request_id}")
}

pub(crate) fn build_review_url(
    repo_path: &str,
    base_sha: &str,
    target_key: &str,
    target_kind: &str,
) -> String {
    let base = canonical_base_sha(base_sha);
    if target_kind == "worktree" {
        let path = if !is_windows_drive_path(repo_path) {
            match RemoteTarget::parse_identity(repo_path) {
                Ok(mut remote) => {
                    if !is_windows_drive_path(target_key)
                        && RemoteTarget::parse_identity(target_key).is_ok()
                    {
                        target_key.to_string()
                    } else {
                        remote.path = target_key.to_string();
                        remote.identity()
                    }
                }
                Err(_) => target_key.to_string(),
            }
        } else {
            target_key.to_string()
        };
        let mut url = format!(
            "{SCHEME}://review?path={}&base={}",
            encode_query_value(&normalize_url_path(&path)),
            encode_query_value(base)
        );
        if base == "empty-tree" {
            url.push_str("&scope=committed");
        }
        url
    } else {
        format!(
            "{SCHEME}://review?path={}&base={}&commit={}",
            encode_query_value(&normalize_url_path(repo_path)),
            encode_query_value(base),
            encode_query_value(target_key)
        )
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct RecordedKeyPayload {
    pub target_key: String,
    pub target_kind: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum ResolvedDeepLink {
    OpenReview {
        repo_path: String,
        worktree_path: Option<String>,
        connection_id: Option<i64>,
        base: Option<String>,
        target_ref: Option<String>,
        commit: Option<String>,
        scope: Option<String>,
        reversed: bool,
        file: Option<String>,
        line: Option<u32>,
        view: Option<String>,
        pruned_recorded_key: Option<RecordedKeyPayload>,
    },
    OpenRepo {
        repo_path: String,
        connection_id: Option<i64>,
    },
    OpenHistory {
        repo_path: String,
        worktree_path: Option<String>,
        connection_id: Option<i64>,
        target_ref: Option<String>,
        commit: Option<String>,
        file: Option<String>,
    },
    OpenThread {
        comment_id: i64,
        connection_id: Option<i64>,
    },
    OpenCanvas {
        comment_id: i64,
        repo_path: Option<String>,
        base_sha: Option<String>,
        target_key: Option<String>,
        target_kind: Option<String>,
        connection_id: Option<i64>,
    },
    OpenRequest {
        request_id: i64,
        repo_path: Option<String>,
        base_sha: Option<String>,
        target_key: Option<String>,
        target_kind: Option<String>,
        head_sha: Option<String>,
        connection_id: Option<i64>,
    },
    OpenPortal {
        tab: String,
        repo: Option<String>,
        state: Option<String>,
        connection_id: Option<i64>,
    },
    NeedsRepoConfirmation {
        path: String,
        raw_url: String,
        target_summary: String,
    },
    NeedsFetch {
        repo_path: String,
        missing_ref: String,
        raw_url: String,
        target_summary: String,
    },
    Error {
        message: String,
    },
}

fn normalize_server_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let (scheme, rest) = trimmed.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    if rest.is_empty() || rest.starts_with(['/', '\\', '?', '#']) {
        return None;
    }
    let parsed = tauri::Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return None;
    }
    Some(parsed.as_str().trim_end_matches('/').to_string())
}

fn server_display_name(conn: &crate::store::ServerConnection) -> &str {
    conn.label
        .as_deref()
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .unwrap_or(&conn.url)
}

fn normalize_path_slashes(raw: &str) -> String {
    let plain = plain_path(Path::new(raw));
    let text = plain.to_str().unwrap_or(raw);
    let forward = if is_windows_path(text) {
        text.replace('\\', "/")
    } else {
        text.to_string()
    };
    if forward == "/" {
        return forward;
    }
    let trimmed = forward.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/".to_string();
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return format!("{trimmed}/");
    }
    trimmed.to_string()
}

fn local_paths_match(a: &str, b: &str) -> bool {
    let na = normalize_path_slashes(a);
    let nb = normalize_path_slashes(b);
    if cfg!(windows) || is_windows_drive_path(&na) || is_windows_drive_path(&nb) {
        na.eq_ignore_ascii_case(&nb)
    } else {
        na == nb
    }
}

fn remote_identities_match(candidate: &str, stored: &str) -> bool {
    if candidate == stored {
        return true;
    }
    if is_windows_drive_path(candidate) || is_windows_drive_path(stored) {
        return false;
    }
    match (
        RemoteTarget::parse_identity(candidate),
        RemoteTarget::parse_identity(stored),
    ) {
        (Ok(a), Ok(b)) => a.identity() == b.identity(),
        _ => false,
    }
}

fn is_remote_or_uri_path(path: &str) -> bool {
    if is_windows_drive_path(path) || is_windows_verbatim_drive_path(path) {
        return false;
    }
    let lower = path.to_ascii_lowercase();
    is_unc_path(path)
        || lower.starts_with("ssh://")
        || path.contains("://")
        || RemoteTarget::parse_identity(path).is_ok()
}

fn is_unavailable_local_repo_error(err: &CommandError) -> bool {
    matches!(err.code.as_str(), "project_missing" | "not_git_repository")
}

struct RegisteredRepo {
    path: String,
    remote: bool,
}

async fn load_registered_repos(pool: &SqlitePool) -> Result<Vec<RegisteredRepo>, CommandError> {
    let rows = sqlx::query(
        "SELECT path, remote FROM repos ORDER BY last_opened_at DESC, created_at DESC, path ASC",
    )
    .fetch_all(pool)
    .await?;
    rows.iter()
        .map(|row| {
            Ok(RegisteredRepo {
                path: row.try_get("path")?,
                remote: row.try_get::<i64, _>("remote")? != 0,
            })
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()
        .map_err(Into::into)
}

fn server_paths_match(candidate: &str, stored: &str) -> bool {
    let nc = normalize_path_slashes(candidate);
    let ns = normalize_path_slashes(stored);
    if is_windows_drive_path(&ns) {
        nc.eq_ignore_ascii_case(&ns)
    } else {
        nc == ns
    }
}

fn match_server_project<'a>(
    projects: &'a [crate::store::ServerProject],
    candidate: &str,
) -> Option<&'a str> {
    if let Some(exact) = projects.iter().find(|project| project.repo_path == candidate) {
        return Some(exact.repo_path.as_str());
    }
    projects
        .iter()
        .find(|project| server_paths_match(candidate, &project.repo_path))
        .map(|project| project.repo_path.as_str())
}

struct MatchedRepoTarget {
    repo_path: String,
    worktree_path: Option<String>,
    remote: bool,
    pruned_recorded_key: Option<RecordedKeyPayload>,
    pruned_head_sha: Option<String>,
}

enum LocalPathResolution {
    Matched(MatchedRepoTarget),
    Error(String),
    UnregisteredLocal,
}

fn trim_posix_trailing(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() && !path.is_empty() {
        "/"
    } else {
        trimmed
    }
}

fn posix_paths_match(a: &str, b: &str) -> bool {
    trim_posix_trailing(a) == trim_posix_trailing(b)
}

async fn resolve_local_path_target(
    pool: &SqlitePool,
    path: &str,
    remote_spawner: &crate::git::Spawner,
) -> Result<LocalPathResolution, CommandError> {
    let repos = load_registered_repos(pool).await?;
    for repo in &repos {
        let matched = if repo.remote {
            remote_identities_match(path, &repo.path)
        } else {
            local_paths_match(path, &repo.path)
        };
        if matched {
            return Ok(LocalPathResolution::Matched(MatchedRepoTarget {
                repo_path: repo.path.clone(),
                worktree_path: None,
                remote: repo.remote,
                pruned_recorded_key: None,
                pruned_head_sha: None,
            }));
        }
    }

    let mut local_probe_error: Option<CommandError> = None;

    if !is_remote_or_uri_path(path) {
        let local_repos: Vec<String> = repos
            .iter()
            .filter(|repo| !repo.remote)
            .map(|repo| repo.path.clone())
            .collect();
        if !local_repos.is_empty() {
            let mut probes = tokio::task::JoinSet::new();
            for (index, repo_path) in local_repos.into_iter().enumerate() {
                probes.spawn(async move {
                    let result = crate::commands::list_worktrees_local(Path::new(&repo_path)).await;
                    (index, repo_path, result)
                });
            }
            let mut best_match: Option<(usize, String, String)> = None;
            while let Some(joined) = probes.join_next().await {
                match joined {
                    Ok((index, repo_path, Ok(worktrees))) => {
                        if let Some(worktree) = worktrees
                            .into_iter()
                            .find(|wt| local_paths_match(path, &wt.path))
                        {
                            if best_match
                                .as_ref()
                                .is_none_or(|(best_idx, _, _)| index < *best_idx)
                            {
                                best_match = Some((index, repo_path, worktree.path));
                            }
                        }
                    }
                    Ok((_, _, Err(err))) => {
                        if !is_unavailable_local_repo_error(&err) && local_probe_error.is_none() {
                            local_probe_error = Some(err);
                        }
                    }
                    Err(join_err) => {
                        if local_probe_error.is_none() {
                            local_probe_error = Some(CommandError::new(
                                "internal_error",
                                format!("Failed to inspect registered repositories: {join_err}"),
                            ));
                        }
                    }
                }
            }
            if let Some((_, repo_path, worktree_path)) = best_match {
                return Ok(LocalPathResolution::Matched(MatchedRepoTarget {
                    repo_path,
                    worktree_path: Some(worktree_path),
                    remote: false,
                    pruned_recorded_key: None,
                    pruned_head_sha: None,
                }));
            }
        }
    } else if !is_windows_drive_path(path) {
        // Only enumerate live worktrees on already-registered SSH remote repos
        // with matching (user, host, port) so unregistered hosts never spawn ssh.
        if let Ok(candidate_remote) = RemoteTarget::parse_identity(path) {
            for repo in repos.iter().filter(|repo| repo.remote) {
                let Ok(repo_remote) = RemoteTarget::parse_identity(&repo.path) else {
                    continue;
                };
                if repo_remote.user != candidate_remote.user
                    || repo_remote.host != candidate_remote.host
                    || repo_remote.port != candidate_remote.port
                {
                    continue;
                }
                let Ok(worktrees) =
                    crate::commands::list_worktrees_remote_with(remote_spawner, &repo_remote).await
                else {
                    continue;
                };
                if let Some(worktree) = worktrees
                    .into_iter()
                    .find(|wt| posix_paths_match(&candidate_remote.path, &wt.path))
                {
                    return Ok(LocalPathResolution::Matched(MatchedRepoTarget {
                        repo_path: repo.path.clone(),
                        worktree_path: Some(worktree.path),
                        remote: true,
                        pruned_recorded_key: None,
                        pruned_head_sha: None,
                    }));
                }
            }
        }
    }

    let pruned_rows = sqlx::query(
        "SELECT rs.repo_path, rs.identity_key, rs.head_sha, r.remote \
         FROM retrospected_surfaces rs \
         JOIN repos r ON r.path = rs.repo_path \
         WHERE rs.kind = 'worktree' \
         ORDER BY rs.last_seen_at DESC",
    )
    .fetch_all(pool)
    .await?;
    for row in pruned_rows {
        let repo_path: String = row.try_get("repo_path")?;
        let identity_key: String = row.try_get("identity_key")?;
        let head_sha: String = row.try_get("head_sha")?;
        let remote = row.try_get::<i64, _>("remote")? != 0;
        let matched = if remote {
            let qualified = RemoteTarget::parse_identity(&repo_path).ok().map(|mut t| {
                t.path = identity_key.clone();
                t.identity()
            });
            qualified
                .as_deref()
                .is_some_and(|q| remote_identities_match(path, q))
        } else {
            local_paths_match(path, &identity_key)
        };
        if matched {
            if head_sha.trim().is_empty() {
                return Ok(LocalPathResolution::Error(
                    "This worktree was pruned and has no recorded commit to open.".into(),
                ));
            }
            return Ok(LocalPathResolution::Matched(MatchedRepoTarget {
                repo_path,
                worktree_path: None,
                remote,
                pruned_recorded_key: Some(RecordedKeyPayload {
                    target_key: identity_key,
                    target_kind: "worktree".into(),
                }),
                pruned_head_sha: Some(head_sha),
            }));
        }
    }

    if is_remote_or_uri_path(path) {
        return Ok(LocalPathResolution::Error(
            "Unregistered SSH, UNC, or remote URLs cannot be opened from a deep link. Add the remote project in WorktreeView first.".into(),
        ));
    }

    if let Some(err) = local_probe_error {
        return Ok(LocalPathResolution::Error(err.message));
    }

    Ok(LocalPathResolution::UnregisteredLocal)
}

fn summarize_target(kind: &str, path: &str, detail: Option<&str>) -> String {
    let summary = match detail {
        Some(detail) => format!("{kind} for {path} ({detail})"),
        None => format!("{kind} for {path}"),
    };
    sanitize(&summary)
}

async fn verify_local_refs(
    repo_path: &str,
    refs: &[&str],
) -> Result<Option<String>, CommandError> {
    let repo = Path::new(repo_path);
    for rev in refs {
        match resolve_ref(repo, rev).await {
            Ok(_) => {}
            Err(err) if err.code == "unresolvable_ref" => return Ok(Some((*rev).to_string())),
            Err(err) => return Err(err),
        }
    }
    Ok(None)
}

pub(crate) async fn resolve_deep_link_in_pool(
    pool: &SqlitePool,
    raw: &str,
) -> Result<ResolvedDeepLink, CommandError> {
    resolve_deep_link_in_pool_with_spawner(pool, raw, &crate::git::process_spawner()).await
}

async fn resolve_deep_link_in_pool_with_spawner(
    pool: &SqlitePool,
    raw: &str,
    remote_spawner: &crate::git::Spawner,
) -> Result<ResolvedDeepLink, CommandError> {
    let parsed = match parse_deep_link(raw) {
        Ok(parsed) => parsed,
        Err(err) => {
            return Ok(ResolvedDeepLink::Error {
                message: sanitize(&err.message),
            });
        }
    };
    let raw_url = raw.trim().to_string();

    let matched_connection = if let Some(server_spec) = parsed.server.as_deref() {
        let connections = crate::store::list_server_connections_in_pool(pool).await?;
        let spec_trimmed = server_spec.trim();
        let spec_url = normalize_server_url(spec_trimmed);
        let mut url_matches: Vec<_> = Vec::new();
        let mut label_matches: Vec<_> = Vec::new();
        for conn in connections {
            let url_match = spec_url.is_some() && normalize_server_url(&conn.url) == spec_url;
            let label_match = conn
                .label
                .as_deref()
                .map(str::trim)
                .is_some_and(|label| label.eq_ignore_ascii_case(spec_trimmed));
            if url_match {
                url_matches.push(conn);
            } else if label_match {
                label_matches.push(conn);
            }
        }
        let mut matches = if spec_url.is_some() {
            url_matches
        } else {
            label_matches
        };
        if matches.is_empty() {
            return Ok(ResolvedDeepLink::Error {
                message: sanitize(&format!(
                    "No configured server matches '{spec_trimmed}'."
                )),
            });
        }
        if matches.len() > 1 {
            return Ok(ResolvedDeepLink::Error {
                message: sanitize(&format!(
                    "More than one configured server matches '{spec_trimmed}'. Use the full server URL instead."
                )),
            });
        }
        Some(matches.remove(0))
    } else {
        None
    };

    if let Some(conn) = matched_connection {
        return Ok(match parsed.route {
            ParsedRoute::Thread { comment_id } => ResolvedDeepLink::OpenThread {
                comment_id,
                connection_id: Some(conn.id),
            },
            ParsedRoute::Canvas { comment_id } => ResolvedDeepLink::OpenCanvas {
                comment_id,
                repo_path: None,
                base_sha: None,
                target_key: None,
                target_kind: None,
                connection_id: Some(conn.id),
            },
            ParsedRoute::Request { request_id } => ResolvedDeepLink::OpenRequest {
                request_id,
                repo_path: None,
                base_sha: None,
                target_key: None,
                target_kind: None,
                head_sha: None,
                connection_id: Some(conn.id),
            },
            ParsedRoute::Portal { tab, repo, state } => {
                let canonical_repo = match repo {
                    Some(repo_arg) => match match_server_project(&conn.projects, &repo_arg) {
                        Some(found) => Some(found.to_string()),
                        None => {
                            return Ok(ResolvedDeepLink::Error {
                                message: sanitize(&format!(
                                    "That repository is not added under server {}.",
                                    server_display_name(&conn)
                                )),
                            });
                        }
                    },
                    None => None,
                };
                ResolvedDeepLink::OpenPortal {
                    tab,
                    repo: canonical_repo,
                    state,
                    connection_id: Some(conn.id),
                }
            }
            ParsedRoute::Repo { path } => match match_server_project(&conn.projects, &path) {
                Some(repo_path) => ResolvedDeepLink::OpenRepo {
                    repo_path: repo_path.to_string(),
                    connection_id: Some(conn.id),
                },
                None => ResolvedDeepLink::Error {
                    message: sanitize(&format!(
                        "That repository is not added under server {}.",
                        server_display_name(&conn)
                    )),
                },
            },
            ParsedRoute::History {
                path,
                target_ref,
                commit,
                file,
            } => match match_server_project(&conn.projects, &path) {
                Some(repo_path) => ResolvedDeepLink::OpenHistory {
                    repo_path: repo_path.to_string(),
                    worktree_path: None,
                    connection_id: Some(conn.id),
                    target_ref,
                    commit,
                    file,
                },
                None => ResolvedDeepLink::Error {
                    message: sanitize(&format!(
                        "That repository is not added under server {}.",
                        server_display_name(&conn)
                    )),
                },
            },
            ParsedRoute::Review {
                path,
                base,
                target_ref,
                commit,
                scope,
                reversed,
                file,
                line,
                view,
            } => match match_server_project(&conn.projects, &path) {
                Some(repo_path) => ResolvedDeepLink::OpenReview {
                    repo_path: repo_path.to_string(),
                    worktree_path: None,
                    connection_id: Some(conn.id),
                    base: base.map(|b| canonical_base_sha(&b).to_string()),
                    target_ref,
                    commit,
                    scope,
                    reversed,
                    file,
                    line,
                    view,
                    pruned_recorded_key: None,
                },
                None => ResolvedDeepLink::Error {
                    message: sanitize(&format!(
                        "That repository is not added under server {}.",
                        server_display_name(&conn)
                    )),
                },
            },
        });
    }

    match parsed.route {
        ParsedRoute::Portal { tab, repo, state } => {
            let canonical_repo = match repo {
                Some(repo_arg) => {
                    let repos = load_registered_repos(pool).await?;
                    let matched_local = repos.iter().find(|r| {
                        if r.remote {
                            remote_identities_match(&repo_arg, &r.path)
                        } else {
                            local_paths_match(&repo_arg, &r.path)
                        }
                    });
                    if let Some(found) = matched_local {
                        Some(found.path.clone())
                    } else {
                        let server_paths: Vec<String> = sqlx::query_scalar(
                            "SELECT repo_path FROM server_projects ORDER BY created_at ASC, id ASC",
                        )
                        .fetch_all(pool)
                        .await?;
                        match server_paths
                            .iter()
                            .find(|p| p.as_str() == repo_arg)
                            .or_else(|| {
                                server_paths
                                    .iter()
                                    .find(|p| server_paths_match(&repo_arg, p))
                            })
                        {
                            Some(found) => Some(found.clone()),
                            None => {
                                return Ok(ResolvedDeepLink::Error {
                                    message: sanitize(&format!(
                                        "No open repository matches '{repo_arg}'."
                                    )),
                                });
                            }
                        }
                    }
                }
                None => None,
            };
            Ok(ResolvedDeepLink::OpenPortal {
                tab,
                repo: canonical_repo,
                state,
                connection_id: None,
            })
        }
        ParsedRoute::Thread { comment_id } => {
            match crate::portal::get_portal_thread_in_pool(pool, comment_id).await {
                Ok(_) => Ok(ResolvedDeepLink::OpenThread {
                    comment_id,
                    connection_id: None,
                }),
                Err(err) if err.code == "invalid_comment" => Ok(ResolvedDeepLink::Error {
                    message: sanitize(&err.message),
                }),
                Err(err) => Err(err),
            }
        }
        ParsedRoute::Canvas { comment_id } => {
            let row = sqlx::query(
                "SELECT r.repo_path, r.base_sha, r.target_key, r.target_kind \
                 FROM comments c \
                 JOIN reviews r ON c.review_id = r.id \
                 WHERE c.id = ? AND c.kind IS NOT NULL AND c.parent_id IS NULL",
            )
            .bind(comment_id)
            .fetch_optional(pool)
            .await?;
            match row {
                Some(row) => Ok(ResolvedDeepLink::OpenCanvas {
                    comment_id,
                    repo_path: Some(row.try_get("repo_path")?),
                    base_sha: Some(row.try_get("base_sha")?),
                    target_key: Some(row.try_get("target_key")?),
                    target_kind: Some(row.try_get("target_kind")?),
                    connection_id: None,
                }),
                None => Ok(ResolvedDeepLink::Error {
                    message: "No canvas document with that ID exists.".into(),
                }),
            }
        }
        ParsedRoute::Request { request_id } => {
            match crate::requests::request_row_by_id(pool, request_id).await {
                Ok(row) => Ok(ResolvedDeepLink::OpenRequest {
                    request_id,
                    repo_path: Some(row.repo_path),
                    base_sha: Some(row.base_sha),
                    target_key: Some(row.target_key),
                    target_kind: Some(row.target_kind),
                    head_sha: row.head_sha,
                    connection_id: None,
                }),
                Err(err) if err.code == "unknown_request" => Ok(ResolvedDeepLink::Error {
                    message: sanitize(&err.message),
                }),
                Err(err) => Err(err),
            }
        }
        ParsedRoute::Repo { path } => match resolve_local_path_target(pool, &path, remote_spawner).await? {
            LocalPathResolution::Matched(target) => Ok(ResolvedDeepLink::OpenRepo {
                repo_path: target.repo_path,
                connection_id: None,
            }),
            LocalPathResolution::Error(message) => Ok(ResolvedDeepLink::Error {
                message: sanitize(&message),
            }),
            LocalPathResolution::UnregisteredLocal => {
                let display_path = normalize_path_slashes(&path);
                let target_summary = summarize_target("repository", &display_path, None);
                Ok(ResolvedDeepLink::NeedsRepoConfirmation {
                    path: display_path,
                    raw_url,
                    target_summary,
                })
            }
        },
        ParsedRoute::History {
            path,
            target_ref,
            commit,
            file,
        } => match resolve_local_path_target(pool, &path, remote_spawner).await? {
            LocalPathResolution::Matched(target) => {
                let effective_commit = commit.or_else(|| {
                    if target_ref.is_none() {
                        target.pruned_head_sha.clone()
                    } else {
                        None
                    }
                });
                if !target.remote {
                    let mut refs_to_check: Vec<&str> = Vec::new();
                    if let Some(rev) = target_ref.as_deref() {
                        refs_to_check.push(rev);
                    }
                    if let Some(rev) = effective_commit.as_deref() {
                        refs_to_check.push(rev);
                    }
                    let verify_path = target.worktree_path.as_deref().unwrap_or(&target.repo_path);
                    match verify_local_refs(verify_path, &refs_to_check).await {
                        Ok(Some(missing_ref)) => {
                            let target_summary =
                                summarize_target("history", &target.repo_path, Some(&missing_ref));
                            return Ok(ResolvedDeepLink::NeedsFetch {
                                repo_path: target.repo_path,
                                missing_ref,
                                raw_url,
                                target_summary,
                            });
                        }
                        Ok(None) => {}
                        Err(err) => {
                            return Ok(ResolvedDeepLink::Error {
                                message: sanitize(&err.message),
                            });
                        }
                    }
                }
                Ok(ResolvedDeepLink::OpenHistory {
                    repo_path: target.repo_path,
                    worktree_path: target.worktree_path,
                    connection_id: None,
                    target_ref,
                    commit: effective_commit,
                    file,
                })
            }
            LocalPathResolution::Error(message) => Ok(ResolvedDeepLink::Error {
                message: sanitize(&message),
            }),
            LocalPathResolution::UnregisteredLocal => {
                let display_path = normalize_path_slashes(&path);
                let detail = target_ref.as_deref().or(commit.as_deref()).or(file.as_deref());
                let target_summary = summarize_target("history", &display_path, detail);
                Ok(ResolvedDeepLink::NeedsRepoConfirmation {
                    path: display_path,
                    raw_url,
                    target_summary,
                })
            }
        },
        ParsedRoute::Review {
            path,
            base,
            target_ref,
            commit,
            scope,
            reversed,
            file,
            line,
            view,
        } => match resolve_local_path_target(pool, &path, remote_spawner).await? {
            LocalPathResolution::Matched(target) => {
                if target.pruned_recorded_key.is_some()
                    && matches!(scope.as_deref(), Some("working" | "all"))
                {
                    return Ok(ResolvedDeepLink::Error {
                        message: "Working or all changes scope is unavailable because this worktree was pruned.".into(),
                    });
                }
                let normalized_base = base.map(|b| canonical_base_sha(&b).to_string());
                let effective_commit = commit.or_else(|| {
                    if target_ref.is_none() {
                        target.pruned_head_sha.clone()
                    } else {
                        None
                    }
                });
                if !target.remote {
                    let mut refs_to_check: Vec<&str> = Vec::new();
                    if let Some(rev) = normalized_base.as_deref() {
                        if rev != "empty-tree" {
                            refs_to_check.push(rev);
                        }
                    }
                    if let Some(rev) = target_ref.as_deref() {
                        refs_to_check.push(rev);
                    }
                    if let Some(rev) = effective_commit.as_deref() {
                        refs_to_check.push(rev);
                    }
                    let verify_path = target.worktree_path.as_deref().unwrap_or(&target.repo_path);
                    match verify_local_refs(verify_path, &refs_to_check).await {
                        Ok(Some(missing_ref)) => {
                            let target_summary =
                                summarize_target("review", &target.repo_path, Some(&missing_ref));
                            return Ok(ResolvedDeepLink::NeedsFetch {
                                repo_path: target.repo_path,
                                missing_ref,
                                raw_url,
                                target_summary,
                            });
                        }
                        Ok(None) => {}
                        Err(err) => {
                            return Ok(ResolvedDeepLink::Error {
                                message: sanitize(&err.message),
                            });
                        }
                    }
                }
                Ok(ResolvedDeepLink::OpenReview {
                    repo_path: target.repo_path,
                    worktree_path: target.worktree_path,
                    connection_id: None,
                    base: normalized_base,
                    target_ref,
                    commit: effective_commit,
                    scope,
                    reversed,
                    file,
                    line,
                    view,
                    pruned_recorded_key: target.pruned_recorded_key,
                })
            }
            LocalPathResolution::Error(message) => Ok(ResolvedDeepLink::Error {
                message: sanitize(&message),
            }),
            LocalPathResolution::UnregisteredLocal => {
                let display_path = normalize_path_slashes(&path);
                let detail = file
                    .as_deref()
                    .or(target_ref.as_deref())
                    .or(commit.as_deref())
                    .or(base.as_deref());
                let target_summary = summarize_target("review", &display_path, detail);
                Ok(ResolvedDeepLink::NeedsRepoConfirmation {
                    path: display_path,
                    raw_url,
                    target_summary,
                })
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::home::home_arg_from;
    use crate::testutil::{seed_repo, test_git, test_path, test_pool, test_repo, test_rev_parse};

    fn os_args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn parses_all_seven_nouns_and_optional_params() {
        let review = parse_deep_link(
            "WORKTREEVIEW://review?path=/repos/demo&base=main&scope=working&reversed=1&file=src%2Fapp.rs&lines=12-20&view=file&utm_source=slack#ignored",
        )
        .unwrap();
        assert_eq!(review.server, None);
        assert_eq!(
            review.route,
            ParsedRoute::Review {
                path: "/repos/demo".into(),
                base: Some("main".into()),
                target_ref: None,
                commit: None,
                scope: Some("working".into()),
                reversed: true,
                file: Some("src/app.rs".into()),
                line: Some(12),
                view: Some("file".into()),
            }
        );

        // Explicit `line` wins over `lines`, while both are still validated.
        let both_lines =
            parse_deep_link("worktreeview://review?path=/repos/demo&lines=10-20&line=15").unwrap();
        match both_lines.route {
            ParsedRoute::Review { line, .. } => assert_eq!(line, Some(15)),
            other => panic!("unexpected route: {other:?}"),
        }
        assert!(parse_deep_link("worktreeview://review?path=/repos/demo&lines=20-10&line=15").is_err());

        let repo = parse_deep_link("worktreeview://repo/?path=/repos/demo").unwrap();
        assert_eq!(
            repo.route,
            ParsedRoute::Repo {
                path: "/repos/demo".into()
            }
        );

        let history = parse_deep_link(
            "worktreeview://history?path=/repos/demo&ref=feat/c%2B%2B&commit=abc123&file=src/lib.rs",
        )
        .unwrap();
        assert_eq!(
            history.route,
            ParsedRoute::History {
                path: "/repos/demo".into(),
                target_ref: Some("feat/c++".into()),
                commit: Some("abc123".into()),
                file: Some("src/lib.rs".into()),
            }
        );

        assert_eq!(
            parse_deep_link("worktreeview://thread/42?server=staging").unwrap(),
            ParsedDeepLink {
                server: Some("staging".into()),
                route: ParsedRoute::Thread { comment_id: 42 },
            }
        );
        assert_eq!(
            parse_deep_link("worktreeview://canvas/7").unwrap().route,
            ParsedRoute::Canvas { comment_id: 7 }
        );
        assert_eq!(
            parse_deep_link("worktreeview://request/99").unwrap().route,
            ParsedRoute::Request { request_id: 99 }
        );
        assert_eq!(
            parse_deep_link("worktreeview://portal").unwrap().route,
            ParsedRoute::Portal {
                tab: "inbox".into(),
                repo: None,
                state: None,
            }
        );
        assert_eq!(
            parse_deep_link("worktreeview://portal/inbox?state=in_flight&repo=/repos/demo")
                .unwrap()
                .route,
            ParsedRoute::Portal {
                tab: "inbox".into(),
                repo: Some("/repos/demo".into()),
                state: Some("in_flight".into()),
            }
        );
        assert_eq!(
            parse_deep_link("worktreeview://portal/reviews?state=no_request")
                .unwrap()
                .route,
            ParsedRoute::Portal {
                tab: "reviews".into(),
                repo: None,
                state: Some("no_request".into()),
            }
        );
        assert_eq!(
            parse_deep_link("worktreeview://portal/threads?state=resolved")
                .unwrap()
                .route,
            ParsedRoute::Portal {
                tab: "threads".into(),
                repo: None,
                state: Some("resolved".into()),
            }
        );
        // Activity ignores non-empty `state`.
        assert_eq!(
            parse_deep_link("worktreeview://portal/activity?state=anything")
                .unwrap()
                .route,
            ParsedRoute::Portal {
                tab: "activity".into(),
                repo: None,
                state: None,
            }
        );
    }

    #[test]
    fn preserves_literal_plus_and_normalizes_file_backslashes() {
        let parsed = parse_deep_link(
            "worktreeview://review?path=/repos/c++&ref=feat/c++&file=src%5Csub%5Cfile+1.rs",
        )
        .unwrap();
        match parsed.route {
            ParsedRoute::Review {
                path,
                target_ref,
                file,
                ..
            } => {
                assert_eq!(path, "/repos/c++");
                assert_eq!(target_ref.as_deref(), Some("feat/c++"));
                assert_eq!(file.as_deref(), Some("src/sub/file+1.rs"));
            }
            other => panic!("unexpected route: {other:?}"),
        }
    }

    #[test]
    fn rejects_invalid_and_hostile_urls() {
        let invalid_cases = [
            "",
            "   ",
            "https://example.com/review?path=/a",
            "worktreeview://Review?path=/a",
            "worktreeview://user@review?path=/a",
            "worktreeview://review:8080?path=/a",
            "worktreeview://unknown?path=/a",
            "worktreeview://review/extra?path=/a",
            "worktreeview://review?path=",
            "worktreeview://review?path=/a&base=",
            "worktreeview://review?path=/a&base=-main",
            "worktreeview://review?path=/a&ref=bad%20ref",
            "worktreeview://review?path=/a&commit=bad\tref",
            "worktreeview://review?path=/a&ref=main&commit=abc",
            "worktreeview://review?path=/a&ref=main&scope=working",
            "worktreeview://review?path=/a&commit=abc&scope=all",
            "worktreeview://review?path=/a&base=empty-tree&scope=all",
            "worktreeview://review?path=/a&base=4b825dc642cb6eb9a060e54bf8d69288fbee4904&scope=working",
            "worktreeview://review?path=/a&reversed=yes",
            "worktreeview://review?path=/a&view=raw",
            "worktreeview://review?path=/a&line=0",
            "worktreeview://review?path=/a&line=+5",
            "worktreeview://review?path=/a&lines=5",
            "worktreeview://review?path=/a&lines=0-5",
            "worktreeview://review?path=/a&file=../secret",
            "worktreeview://review?path=/a&file=a/../b",
            "worktreeview://review?path=/a&file=/etc/passwd",
            "worktreeview://review?path=/a&file=C:\\Windows\\win.ini",
            "worktreeview://review?path=/a&file=C:/Windows/win.ini",
            "worktreeview://review?path=/a&file=-flag",
            "worktreeview://review?path=/a%00b",
            "worktreeview://review?path=/a%0Ab",
            "worktreeview://review?path=/a\nb",
            "worktreeview://review?path=/a%ZZ",
            "worktreeview://review?path=/a%FF",
            "worktreeview://thread/0",
            "worktreeview://thread/-1",
            "worktreeview://thread/+1",
            "worktreeview://thread/1/extra",
            "worktreeview://canvas/",
            "worktreeview://request/abc",
            "worktreeview://portal/unknown",
            "worktreeview://portal/inbox?state=in_progress",
            "worktreeview://portal/inbox?state=all",
            "worktreeview://portal/reviews?state=unknown",
            "worktreeview://portal/threads?state=settled",
            "worktreeview://portal/activity?state=",
        ];
        for url in invalid_cases {
            assert!(parse_deep_link(url).is_err(), "expected rejection for {url:?}");
        }

        // > 2,048-byte limit and bound_ingress_url truncation.
        let oversized = format!("worktreeview://repo?path=/{}", "a".repeat(MAX_URL_BYTES));
        assert!(oversized.len() > MAX_URL_BYTES);
        assert!(parse_deep_link(&oversized).is_err());
        let bounded = bound_ingress_url(&oversized);
        assert!(bounded.len() > MAX_URL_BYTES);
        assert!(bounded.len() <= MAX_URL_BYTES + 4);
        assert!(parse_deep_link(&bounded).is_err());

        // Multi-byte UTF-8 boundary truncation never panics and stays within MAX_URL_BYTES + 4.
        let utf8_oversized = format!(
            "worktreeview://repo?path=/{}{}",
            "a".repeat(MAX_URL_BYTES - 27),
            "\u{1F680}".repeat(20)
        );
        let utf8_bounded = bound_ingress_url(&utf8_oversized);
        assert!(utf8_bounded.len() > MAX_URL_BYTES);
        assert!(utf8_bounded.len() <= MAX_URL_BYTES + 4);
        assert!(parse_deep_link(&utf8_bounded).is_err());
    }

    #[test]
    fn home_and_deep_link_argv_coexist() {
        let cases: &[(&[&str], Option<&str>, Option<&str>)] = &[
            (
                &["worktreeview", "--home", "/tmp/h", "worktreeview://portal"],
                Some("/tmp/h"),
                Some("worktreeview://portal"),
            ),
            (
                &["worktreeview", "worktreeview://portal", "--home", "/tmp/h"],
                Some("/tmp/h"),
                Some("worktreeview://portal"),
            ),
            (
                &["worktreeview", "--home=/tmp/h", "worktreeview://thread/5"],
                Some("/tmp/h"),
                Some("worktreeview://thread/5"),
            ),
            (
                &[
                    "worktreeview",
                    "--home",
                    "--other",
                    "worktreeview://request/9",
                ],
                None,
                Some("worktreeview://request/9"),
            ),
            (
                &[
                    "worktreeview",
                    "worktreeview://portal/inbox",
                    "worktreeview://portal/threads",
                ],
                None,
                Some("worktreeview://portal/threads"),
            ),
            (
                &["worktreeview", "--home", "worktreeview://not-a-link"],
                Some("worktreeview://not-a-link"),
                None,
            ),
        ];
        for (argv, expected_home, expected_link) in cases {
            assert_eq!(
                home_arg_from(os_args(argv)).as_deref(),
                *expected_home,
                "home mismatch for {argv:?}"
            );
            assert_eq!(
                deep_link_arg_from(os_args(argv)).as_deref(),
                *expected_link,
                "link mismatch for {argv:?}"
            );
        }
    }

    #[test]
    fn scheme_prefix_handles_multibyte_utf8_at_separator_boundary() {
        let boundary_inputs = [
            "worktreeview\u{1F680}",
            "worktreeview:\u{1F680}",
            "worktreeview:/\u{1F680}",
            "WORKTREEVIEW\u{00E9}\u{00E9}",
            "  worktreeview:\u{1F680}  ",
        ];
        for input in boundary_inputs {
            assert!(!has_scheme_prefix(input), "expected false for {input:?}");
            assert!(
                parse_deep_link(input).is_err(),
                "expected rejection for {input:?}"
            );
            assert_eq!(
                deep_link_arg_from(os_args(&["worktreeview", input])),
                None,
                "expected ignored argv for {input:?}"
            );
        }
        assert_eq!(
            deep_link_arg_from(os_args(&[
                "worktreeview",
                "worktreeview\u{1F680}",
                "worktreeview:\u{1F680}",
                "worktreeview://portal",
            ]))
            .as_deref(),
            Some("worktreeview://portal")
        );
    }

    #[test]
    fn runtime_registration_gate_allows_only_release_linux_appimages() {
        for is_linux in [false, true] {
            for is_debug in [false, true] {
                for has_appimage in [false, true] {
                    for store_managed in [false, true] {
                        let expected = is_linux && !is_debug && has_appimage && !store_managed;
                        assert_eq!(
                            should_register_runtime(
                                is_linux,
                                is_debug,
                                has_appimage,
                                store_managed
                            ),
                            expected
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn pending_buffer_coalesces_dedups_and_prevents_post_drain_replay() {
        let buffer = PendingDeepLink::default();
        let first = buffer.record_cold("worktreeview://thread/1".into());
        let second = buffer.record_cold("worktreeview://thread/2".into());
        assert_eq!(first.id, 1);
        assert_eq!(second.id, 2);
        assert_eq!(buffer.take(), Some(second));
        assert_eq!(buffer.take(), None);

        let t0 = Instant::now();
        let warm1 = buffer
            .record_warm_at("worktreeview://thread/3".into(), t0)
            .expect("first warm URL delivers");
        assert_eq!(warm1.id, 3);
        // Same URL within 500ms is deduplicated.
        assert_eq!(
            buffer.record_warm_at(
                "worktreeview://thread/3".into(),
                t0 + Duration::from_millis(200)
            ),
            None
        );
        // Different URL within 500ms still delivers.
        let warm2 = buffer
            .record_warm_at(
                "worktreeview://thread/4".into(),
                t0 + Duration::from_millis(250),
            )
            .expect("distinct warm URL delivers");
        assert_eq!(warm2.id, 4);
        // Same URL again after 500ms delivers.
        let warm3 = buffer
            .record_warm_at(
                "worktreeview://thread/4".into(),
                t0 + Duration::from_millis(800),
            )
            .expect("repeat after window delivers");
        assert_eq!(warm3.id, 5);
        // Post-drain warm URLs are NOT retained for replay on later webview reload.
        assert_eq!(buffer.take(), None);

        // Pre-drain warm URL IS retained until first take().
        let pre_drain = PendingDeepLink::default();
        let early = pre_drain
            .record_warm_at("worktreeview://portal".into(), t0)
            .unwrap();
        assert_eq!(pre_drain.take(), Some(early));
        assert_eq!(pre_drain.take(), None);
    }

    #[test]
    fn canonical_builders_and_shared_encoding_vectors_round_trip() {
        // Shared encoding vectors mirrored by Phase 2's src/deepLink.test.ts.
        assert_eq!(
            encode_query_value("C:/My Repos (v2)/app [1]|pipe"),
            "C:/My%20Repos%20%28v2%29/app%20%5B1%5D%7Cpipe"
        );
        assert_eq!(encode_query_value("feat/c++"), "feat/c%2B%2B");
        assert_eq!(encode_query_value("caf\u{00E9}"), "caf%C3%A9");

        let win_url = build_review_url(
            r"C:\My Repos (v2)\app [1]|pipe",
            "main",
            r"C:\My Repos (v2)\app [1]|pipe",
            "worktree",
        );
        assert_eq!(
            win_url,
            "worktreeview://review?path=C:/My%20Repos%20%28v2%29/app%20%5B1%5D%7Cpipe&base=main"
        );
        let parsed_win = parse_deep_link(&win_url).unwrap();
        assert_eq!(
            parsed_win.route,
            ParsedRoute::Review {
                path: "C:/My Repos (v2)/app [1]|pipe".into(),
                base: Some("main".into()),
                target_ref: None,
                commit: None,
                scope: None,
                reversed: false,
                file: None,
                line: None,
                view: None,
            }
        );

        let empty_tree_wt = build_review_url(
            "/repos/demo",
            "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
            "/repos/demo",
            "worktree",
        );
        assert_eq!(
            empty_tree_wt,
            "worktreeview://review?path=/repos/demo&base=empty-tree&scope=committed"
        );
        assert!(parse_deep_link(&empty_tree_wt).is_ok());

        let remote_wt = build_review_url(
            "dev@host.example:/srv/demo",
            "main",
            "/srv/demo-wt",
            "worktree",
        );
        assert_eq!(
            remote_wt,
            "worktreeview://review?path=dev%40host.example:/srv/demo-wt&base=main"
        );
        match parse_deep_link(&remote_wt).unwrap().route {
            ParsedRoute::Review { path, .. } => assert_eq!(path, "dev@host.example:/srv/demo-wt"),
            other => panic!("unexpected route: {other:?}"),
        }

        let trailing_space_wt = build_review_url(
            "ssh://dev@host.example:2200/home/dev/repos/my repo ",
            "main",
            "/home/dev/repos/my repo ",
            "worktree",
        );
        assert_eq!(
            trailing_space_wt,
            "worktreeview://review?path=ssh://dev%40host.example:2200/home/dev/repos/my%20repo%20&base=main"
        );
        match parse_deep_link(&trailing_space_wt).unwrap().route {
            ParsedRoute::Review { path, .. } => {
                assert_eq!(path, "ssh://dev@host.example:2200/home/dev/repos/my repo ");
            }
            other => panic!("unexpected route: {other:?}"),
        }
        assert!(remote_identities_match(
            "ssh://dev@host.example:2200/home/dev/repos/my repo ",
            "ssh://dev@host.example:2200/home/dev/repos/my repo "
        ));
        assert!(!remote_identities_match(
            "ssh://dev@host.example:2200/home/dev/repos/my repo",
            "ssh://dev@host.example:2200/home/dev/repos/my repo "
        ));

        let head_url = build_review_url("/repos/demo", "main", "deadbeef", "head");
        assert_eq!(
            head_url,
            "worktreeview://review?path=/repos/demo&base=main&commit=deadbeef"
        );
        assert!(parse_deep_link(&head_url).is_ok());

        assert_eq!(build_thread_url(12), "worktreeview://thread/12");
        assert_eq!(build_canvas_url(34), "worktreeview://canvas/34");
        assert_eq!(build_request_url(56), "worktreeview://request/56");
    }

    #[tokio::test]
    async fn resolves_local_repos_worktrees_pruned_refs_and_trust_boundaries() {
        let pool = test_pool().await;
        let repo = test_repo("dl-resolve");
        let repo_canon = plain_path(&repo.canonicalize().unwrap());
        let repo_str = repo_canon.to_str().unwrap().to_string();
        seed_repo(&pool, &repo_str).await;
        let head_sha = test_rev_parse(&repo, "HEAD");

        // Live linked worktree.
        let wt_dir = test_path("dl-linked-wt");
        test_git(
            &repo,
            &["worktree", "add", "-b", "wt-branch", wt_dir.to_str().unwrap()],
        );
        let wt_canon = plain_path(&wt_dir.canonicalize().unwrap());
        let wt_url_path = encode_query_value(&wt_canon.to_str().unwrap().replace('\\', "/"));

        // Registered repo root match (including Windows forward-slash / casing normalization).
        let repo_url_path = encode_query_value(&repo_str.replace('\\', "/"));
        let res = resolve_deep_link_in_pool(
            &pool,
            &format!("worktreeview://review?path={repo_url_path}&base={head_sha}"),
        )
        .await
        .unwrap();
        match res {
            ResolvedDeepLink::OpenReview {
                repo_path,
                worktree_path,
                base,
                ..
            } => {
                assert_eq!(repo_path, repo_str);
                assert_eq!(worktree_path, None);
                assert_eq!(base.as_deref(), Some(head_sha.as_str()));
            }
            other => panic!("expected OpenReview, got {other:?}"),
        }

        // SHA-1 empty-tree base does NOT trigger NeedsFetch.
        let empty_tree_res = resolve_deep_link_in_pool(
            &pool,
            &format!(
                "worktreeview://review?path={repo_url_path}&base=4b825dc642cb6eb9a060e54bf8d69288fbee4904&scope=committed"
            ),
        )
        .await
        .unwrap();
        match empty_tree_res {
            ResolvedDeepLink::OpenReview { base, .. } => {
                assert_eq!(base.as_deref(), Some("empty-tree"));
            }
            other => panic!("expected OpenReview for empty-tree, got {other:?}"),
        }

        // Missing ref on registered local repo returns NeedsFetch.
        let missing_ref = resolve_deep_link_in_pool(
            &pool,
            &format!("worktreeview://review?path={repo_url_path}&ref=no-such-branch"),
        )
        .await
        .unwrap();
        match missing_ref {
            ResolvedDeepLink::NeedsFetch {
                repo_path,
                missing_ref,
                ..
            } => {
                assert_eq!(repo_path, repo_str);
                assert_eq!(missing_ref, "no-such-branch");
            }
            other => panic!("expected NeedsFetch, got {other:?}"),
        }

        // Live linked worktree resolves to owning repo + worktree_path.
        let linked_res = resolve_deep_link_in_pool(
            &pool,
            &format!("worktreeview://review?path={wt_url_path}&base={head_sha}"),
        )
        .await
        .unwrap();
        match linked_res {
            ResolvedDeepLink::OpenReview {
                repo_path,
                worktree_path,
                ..
            } => {
                assert_eq!(repo_path, repo_str);
                assert!(worktree_path
                    .as_deref()
                    .is_some_and(|p| local_paths_match(p, wt_canon.to_str().unwrap())));
            }
            other => panic!("expected OpenReview for linked worktree, got {other:?}"),
        }

        // Pruned worktree recorded in retrospected_surfaces resolves with pruned_recorded_key.
        let pruned_path = repo_canon.join("pruned-wt").to_string_lossy().into_owned();
        sqlx::query(
            "INSERT INTO retrospected_surfaces (repo_path, kind, identity_key, label, detail, head_sha, last_seen_at) \
             VALUES (?, 'worktree', ?, 'old-wt', '', ?, 10)",
        )
        .bind(&repo_str)
        .bind(&pruned_path)
        .bind(&head_sha)
        .execute(&pool)
        .await
        .unwrap();
        let pruned_url = format!(
            "worktreeview://review?path={}",
            encode_query_value(&pruned_path.replace('\\', "/"))
        );
        match resolve_deep_link_in_pool(&pool, &pruned_url).await.unwrap() {
            ResolvedDeepLink::OpenReview {
                repo_path,
                commit,
                pruned_recorded_key,
                ..
            } => {
                assert_eq!(repo_path, repo_str);
                assert_eq!(commit.as_deref(), Some(head_sha.as_str()));
                assert_eq!(
                    pruned_recorded_key,
                    Some(RecordedKeyPayload {
                        target_key: pruned_path.clone(),
                        target_kind: "worktree".into(),
                    })
                );
            }
            other => panic!("expected OpenReview for pruned worktree, got {other:?}"),
        }

        // Pruned worktree with empty head_sha returns Error.
        let empty_head_wt = repo_canon.join("pruned-no-head").to_string_lossy().into_owned();
        sqlx::query(
            "INSERT INTO retrospected_surfaces (repo_path, kind, identity_key, label, detail, head_sha, last_seen_at) \
             VALUES (?, 'worktree', ?, 'empty-wt', '', '', 11)",
        )
        .bind(&repo_str)
        .bind(&empty_head_wt)
        .execute(&pool)
        .await
        .unwrap();
        let empty_head_url = format!(
            "worktreeview://review?path={}",
            encode_query_value(&empty_head_wt.replace('\\', "/"))
        );
        assert!(matches!(
            resolve_deep_link_in_pool(&pool, &empty_head_url).await.unwrap(),
            ResolvedDeepLink::Error { .. }
        ));

        // Unregistered non-existent local path returns NeedsRepoConfirmation without inspecting the unregistered path.
        let unreg = "worktreeview://review?path=/definitely/does/not/exist/anywhere/repo";
        match resolve_deep_link_in_pool(&pool, unreg).await.unwrap() {
            ResolvedDeepLink::NeedsRepoConfirmation { path, raw_url, .. } => {
                assert_eq!(path, "/definitely/does/not/exist/anywhere/repo");
                assert_eq!(raw_url, unreg);
            }
            other => panic!("expected NeedsRepoConfirmation, got {other:?}"),
        }

        // Unregistered SSH and URI paths are refused without spawning ssh or git.
        for hostile in [
            "worktreeview://review?path=user%40host:/srv/repo",
            "worktreeview://review?path=ssh://user%40host/srv/repo",
            "worktreeview://review?path=SSH://user%40host/srv/repo",
            "worktreeview://review?path=file:///etc/passwd",
        ] {
            assert!(
                matches!(
                    resolve_deep_link_in_pool(&pool, hostile).await.unwrap(),
                    ResolvedDeepLink::Error { .. }
                ),
                "expected refusal for {hostile}"
            );
        }

        // portal?repo= canonicalizes Windows-style forward-slash path to exact stored repo_path.
        let portal_res = resolve_deep_link_in_pool(
            &pool,
            &format!("worktreeview://portal/reviews?repo={repo_url_path}&state=open"),
        )
        .await
        .unwrap();
        assert_eq!(
            portal_res,
            ResolvedDeepLink::OpenPortal {
                tab: "reviews".into(),
                repo: Some(repo_str.clone()),
                state: Some("open".into()),
                connection_id: None,
            }
        );

        let _ = std::fs::remove_dir_all(&wt_dir);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[tokio::test]
    async fn resolves_store_ids_and_server_scoped_links() {
        let pool = test_pool().await;
        seed_repo(&pool, r"C:\Repos\Demo").await;

        // Seed review, plain comment, canvas doc, and request.
        let review_id: i64 = sqlx::query(
            "INSERT INTO reviews (repo_path, base_sha, target_key, target_kind, created_at) \
             VALUES (?, 'main', ?, 'worktree', 1)",
        )
        .bind(r"C:\Repos\Demo")
        .bind(r"C:\Repos\Demo")
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let thread_id: i64 = sqlx::query(
            "INSERT INTO comments (review_id, parent_id, author_kind, author_name, body, created_at) \
             VALUES (?, NULL, 'human', 'peter', 'Plain thread', 1)",
        )
        .bind(review_id)
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let canvas_id: i64 = sqlx::query(
            "INSERT INTO comments (review_id, parent_id, author_kind, author_name, body, kind, created_at) \
             VALUES (?, NULL, 'agent', 'bot', '# Walkthrough', 'walkthrough', 2)",
        )
        .bind(review_id)
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let request_id: i64 = sqlx::query(
            "INSERT INTO review_requests (repo_path, base_sha, target_key, target_kind, status, note, lenses, reviewers, max_rounds, round, head_sha, created_at, updated_at) \
             VALUES (?, 'main', ?, 'worktree', 'requested', 'Please review', '[]', '[]', 2, 1, 'deadbeef', 1, 1)",
        )
        .bind(r"C:\Repos\Demo")
        .bind(r"C:\Repos\Demo")
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        // Windows forward-slash & lowercase portal?repo= matches stored C:\Repos\Demo.
        assert_eq!(
            resolve_deep_link_in_pool(
                &pool,
                "worktreeview://portal/inbox?repo=c:/repos/demo&state=waiting_on_you"
            )
            .await
            .unwrap(),
            ResolvedDeepLink::OpenPortal {
                tab: "inbox".into(),
                repo: Some(r"C:\Repos\Demo".into()),
                state: Some("waiting_on_you".into()),
                connection_id: None,
            }
        );

        assert_eq!(
            resolve_deep_link_in_pool(&pool, &format!("worktreeview://thread/{thread_id}"))
                .await
                .unwrap(),
            ResolvedDeepLink::OpenThread {
                comment_id: thread_id,
                connection_id: None,
            }
        );
        assert!(matches!(
            resolve_deep_link_in_pool(&pool, "worktreeview://thread/99999")
                .await
                .unwrap(),
            ResolvedDeepLink::Error { .. }
        ));

        // Canvas resolves canvas_id and rejects plain thread_id.
        assert_eq!(
            resolve_deep_link_in_pool(&pool, &format!("worktreeview://canvas/{canvas_id}"))
                .await
                .unwrap(),
            ResolvedDeepLink::OpenCanvas {
                comment_id: canvas_id,
                repo_path: Some(r"C:\Repos\Demo".into()),
                base_sha: Some("main".into()),
                target_key: Some(r"C:\Repos\Demo".into()),
                target_kind: Some("worktree".into()),
                connection_id: None,
            }
        );
        assert!(matches!(
            resolve_deep_link_in_pool(&pool, &format!("worktreeview://canvas/{thread_id}"))
                .await
                .unwrap(),
            ResolvedDeepLink::Error { .. }
        ));

        assert_eq!(
            resolve_deep_link_in_pool(&pool, &format!("worktreeview://request/{request_id}"))
                .await
                .unwrap(),
            ResolvedDeepLink::OpenRequest {
                request_id,
                repo_path: Some(r"C:\Repos\Demo".into()),
                base_sha: Some("main".into()),
                target_key: Some(r"C:\Repos\Demo".into()),
                target_kind: Some("worktree".into()),
                head_sha: Some("deadbeef".into()),
                connection_id: None,
            }
        );
        assert!(matches!(
            resolve_deep_link_in_pool(&pool, "worktreeview://request/99999")
                .await
                .unwrap(),
            ResolvedDeepLink::Error { .. }
        ));

        // Server-scoped links match by label or normalized URL, bypass local store IDs,
        // and refuse unknown/ambiguous servers or unknown server projects.
        let conn1 = crate::store::save_server_connection_in_pool(
            &pool,
            None,
            "https://Review.Example.com:8443/",
            Some("Staging"),
            "tok-1",
        )
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO server_projects (connection_id, repo_path, pinned, created_at) \
             VALUES (?, '/srv/team/app', 0, 1)",
        )
        .bind(conn1.id)
        .execute(&pool)
        .await
        .unwrap();

        // Store IDs bypass local SQLite when server= is set.
        assert_eq!(
            resolve_deep_link_in_pool(&pool, "worktreeview://thread/99999?server=staging")
                .await
                .unwrap(),
            ResolvedDeepLink::OpenThread {
                comment_id: 99999,
                connection_id: Some(conn1.id),
            }
        );
        assert_eq!(
            resolve_deep_link_in_pool(
                &pool,
                "worktreeview://canvas/888?server=https://review.example.com:8443/"
            )
            .await
            .unwrap(),
            ResolvedDeepLink::OpenCanvas {
                comment_id: 888,
                repo_path: None,
                base_sha: None,
                target_key: None,
                target_kind: None,
                connection_id: Some(conn1.id),
            }
        );
        assert_eq!(
            resolve_deep_link_in_pool(
                &pool,
                "worktreeview://review?path=/srv/team/app&base=main&server=staging"
            )
            .await
            .unwrap(),
            ResolvedDeepLink::OpenReview {
                repo_path: "/srv/team/app".into(),
                worktree_path: None,
                connection_id: Some(conn1.id),
                base: Some("main".into()),
                target_ref: None,
                commit: None,
                scope: None,
                reversed: false,
                file: None,
                line: None,
                view: None,
                pruned_recorded_key: None,
            }
        );
        // Unregistered path on server returns Error (never NeedsRepoConfirmation).
        assert!(matches!(
            resolve_deep_link_in_pool(
                &pool,
                "worktreeview://review?path=/srv/other&server=staging"
            )
            .await
            .unwrap(),
            ResolvedDeepLink::Error { .. }
        ));
        // Unknown server returns Error.
        assert!(matches!(
            resolve_deep_link_in_pool(&pool, "worktreeview://portal?server=nope")
                .await
                .unwrap(),
            ResolvedDeepLink::Error { .. }
        ));
        // Ambiguous duplicate label returns Error.
        let _conn2 = crate::store::save_server_connection_in_pool(
            &pool,
            None,
            "https://review2.example.com",
            Some("staging"),
            "tok-2",
        )
        .await
        .unwrap();
        assert!(matches!(
            resolve_deep_link_in_pool(&pool, "worktreeview://portal?server=staging")
                .await
                .unwrap(),
            ResolvedDeepLink::Error { .. }
        ));
    }

    #[tokio::test]
    async fn resolves_registered_ssh_remote_linked_worktree_and_fails_closed_for_unregistered_hosts()
    {
        let pool = test_pool().await;
        let registered_repo = "dev@host.example:/srv/demo";
        sqlx::query(
            "INSERT INTO repos (path, name, remote, last_opened_at, created_at) \
             VALUES (?, 'demo', 1, 10, 10)",
        )
        .bind(registered_repo)
        .execute(&pool)
        .await
        .unwrap();

        let registered_port_repo = "ssh://dev@host.example:2222/srv/custom";
        sqlx::query(
            "INSERT INTO repos (path, name, remote, last_opened_at, created_at) \
             VALUES (?, 'custom', 1, 9, 9)",
        )
        .bind(registered_port_repo)
        .execute(&pool)
        .await
        .unwrap();

        // Seed a stale retrospected_surfaces row for /srv/demo-wt so we prove
        // live remote worktree lookup wins over stale pruned fallback.
        sqlx::query(
            "INSERT INTO retrospected_surfaces (repo_path, kind, identity_key, label, detail, head_sha, last_seen_at) \
             VALUES (?, 'worktree', '/srv/demo-wt', 'feat', '', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 5)",
        )
        .bind(registered_repo)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO retrospected_surfaces (repo_path, kind, identity_key, label, detail, head_sha, last_seen_at) \
             VALUES (?, 'worktree', '/srv/demo-pruned', 'old-wt', '', 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', 4)",
        )
        .bind(registered_repo)
        .execute(&pool)
        .await
        .unwrap();

        let porcelain = b"worktree /srv/demo\nHEAD 1111111111111111111111111111111111111111\nbranch refs/heads/main\n\nworktree /srv/demo-wt\nHEAD 2222222222222222222222222222222222222222\nbranch refs/heads/feat\n".to_vec();
        let port_porcelain = b"worktree /srv/custom\nHEAD 3333333333333333333333333333333333333333\nbranch refs/heads/main\n\nworktree /srv/custom-wt\nHEAD 4444444444444444444444444444444444444444\nbranch refs/heads/fix\n".to_vec();

        // (a) build_review_url round-trip resolves the live linked worktree of a registered SSH repo.
        let emitted = build_review_url(registered_repo, "main", "/srv/demo-wt", "worktree");
        let (spawner, scripts) =
            crate::git::batch_fake_spawner(vec![vec![(0, porcelain.clone())]]);
        let resolved = resolve_deep_link_in_pool_with_spawner(&pool, &emitted, &spawner)
            .await
            .unwrap();
        assert_eq!(scripts.lock().unwrap().len(), 1);
        assert_eq!(
            resolved,
            ResolvedDeepLink::OpenReview {
                repo_path: registered_repo.into(),
                worktree_path: Some("/srv/demo-wt".into()),
                connection_id: None,
                base: Some("main".into()),
                target_ref: None,
                commit: None,
                scope: None,
                reversed: false,
                file: None,
                line: None,
                view: None,
                pruned_recorded_key: None,
            }
        );

        // Non-default SSH port repo also round-trips cleanly.
        let emitted_port =
            build_review_url(registered_port_repo, "main", "/srv/custom-wt", "worktree");
        let (spawner, scripts) =
            crate::git::batch_fake_spawner(vec![vec![(0, port_porcelain)]]);
        let resolved_port =
            resolve_deep_link_in_pool_with_spawner(&pool, &emitted_port, &spawner)
                .await
                .unwrap();
        assert_eq!(scripts.lock().unwrap().len(), 1);
        match resolved_port {
            ResolvedDeepLink::OpenReview {
                repo_path,
                worktree_path,
                pruned_recorded_key,
                ..
            } => {
                assert_eq!(repo_path, registered_port_repo);
                assert_eq!(worktree_path.as_deref(), Some("/srv/custom-wt"));
                assert_eq!(pruned_recorded_key, None);
            }
            other => panic!("expected OpenReview for port remote worktree, got {other:?}"),
        }

        // (b) Unregistered hosts, mismatched users, mismatched ports, and non-SSH URIs
        // fail closed with ZERO SSH spawns.
        let (zero_spawner, zero_scripts) = crate::git::batch_fake_spawner(vec![]);
        for hostile in [
            "worktreeview://review?path=dev%40unregistered.example:/srv/demo-wt&base=main",
            "worktreeview://review?path=other%40host.example:/srv/demo-wt&base=main",
            "worktreeview://review?path=ssh://dev%40host.example:2299/srv/demo-wt&base=main",
            "worktreeview://review?path=file:///etc/passwd",
        ] {
            let res = resolve_deep_link_in_pool_with_spawner(&pool, hostile, &zero_spawner)
                .await
                .unwrap();
            assert!(
                matches!(res, ResolvedDeepLink::Error { .. }),
                "expected Error for {hostile}, got {res:?}"
            );
        }
        assert_eq!(
            zero_scripts.lock().unwrap().len(),
            0,
            "unregistered remote targets must never spawn ssh"
        );

        // (c1) When live lookup succeeds but misses (worktree was pruned), fall back cleanly to retrospected_surfaces.
        let pruned_url = build_review_url(registered_repo, "main", "/srv/demo-pruned", "worktree");
        let (spawner, scripts) =
            crate::git::batch_fake_spawner(vec![vec![(0, porcelain)]]);
        let pruned_res = resolve_deep_link_in_pool_with_spawner(&pool, &pruned_url, &spawner)
            .await
            .unwrap();
        assert_eq!(scripts.lock().unwrap().len(), 1);
        match pruned_res {
            ResolvedDeepLink::OpenReview {
                repo_path,
                worktree_path,
                commit,
                pruned_recorded_key,
                ..
            } => {
                assert_eq!(repo_path, registered_repo);
                assert_eq!(worktree_path, None);
                assert_eq!(
                    commit.as_deref(),
                    Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
                );
                assert_eq!(
                    pruned_recorded_key,
                    Some(RecordedKeyPayload {
                        target_key: "/srv/demo-pruned".into(),
                        target_kind: "worktree".into(),
                    })
                );
            }
            other => panic!("expected pruned fallback OpenReview, got {other:?}"),
        }

        // (c2) When live remote lookup fails (host unreachable/error), retrospected_surfaces fallback still works,
        // and an unknown path on the registered host returns Error.
        let (fail_spawner, fail_scripts) =
            crate::git::batch_fake_spawner(vec![vec![(128, Vec::new())], vec![(128, Vec::new())]]);
        let offline_pruned =
            resolve_deep_link_in_pool_with_spawner(&pool, &pruned_url, &fail_spawner)
                .await
                .unwrap();
        assert!(matches!(
            offline_pruned,
            ResolvedDeepLink::OpenReview {
                pruned_recorded_key: Some(_),
                ..
            }
        ));
        let unknown_on_host = build_review_url(registered_repo, "main", "/srv/unknown-wt", "worktree");
        let unknown_res =
            resolve_deep_link_in_pool_with_spawner(&pool, &unknown_on_host, &fail_spawner)
                .await
                .unwrap();
        assert!(matches!(unknown_res, ResolvedDeepLink::Error { .. }));
        assert_eq!(fail_scripts.lock().unwrap().len(), 2);

        // (d) Bare local path never matches a remote retrospected_surfaces row.
        let bare_local = "worktreeview://review?path=/srv/demo-pruned";
        let (zero_spawner2, zero_scripts2) = crate::git::batch_fake_spawner(vec![]);
        let bare_res = resolve_deep_link_in_pool_with_spawner(&pool, bare_local, &zero_spawner2)
            .await
            .unwrap();
        assert!(
            matches!(bare_res, ResolvedDeepLink::NeedsRepoConfirmation { .. }),
            "expected NeedsRepoConfirmation for bare local path, got {bare_res:?}"
        );
        assert_eq!(zero_scripts2.lock().unwrap().len(), 0);
    }

    #[test]
    fn bound_ingress_url_preserves_control_chars_and_padded_length() {
        let with_tab = "worktreeview://portal\t";
        assert_eq!(bound_ingress_url(with_tab), with_tab);
        assert!(parse_deep_link(&bound_ingress_url(with_tab)).is_err());

        let padded_oversized = format!("{}worktreeview://portal", " ".repeat(MAX_URL_BYTES));
        assert!(padded_oversized.len() > MAX_URL_BYTES);
        let bounded = bound_ingress_url(&padded_oversized);
        assert!(bounded.len() > MAX_URL_BYTES);
        assert!(parse_deep_link(&bounded).is_err());
    }

    #[test]
    fn match_server_project_respects_server_path_case_rules() {
        let projects = vec![
            crate::store::ServerProject {
                id: 1,
                connection_id: 1,
                repo_path: "/srv/Team".into(),
                pinned: false,
                created_at: 1,
            },
            crate::store::ServerProject {
                id: 2,
                connection_id: 1,
                repo_path: "/srv/team".into(),
                pinned: false,
                created_at: 2,
            },
            crate::store::ServerProject {
                id: 3,
                connection_id: 1,
                repo_path: "C:\\Work\\App".into(),
                pinned: false,
                created_at: 3,
            },
        ];
        assert_eq!(match_server_project(&projects, "/srv/team"), Some("/srv/team"));
        assert_eq!(match_server_project(&projects, "/srv/Team"), Some("/srv/Team"));
        assert_eq!(match_server_project(&projects, "/srv/team/"), Some("/srv/team"));
        assert_eq!(match_server_project(&projects, "/srv/TEAM"), None);
        assert_eq!(match_server_project(&projects, "c:/work/app"), Some("C:\\Work\\App"));
    }

    #[tokio::test]
    async fn server_url_disambiguates_label_collision() {
        let pool = test_pool().await;
        let conn_url = crate::store::save_server_connection_in_pool(
            &pool,
            None,
            "https://a.example",
            Some("primary"),
            "tok-1",
        )
        .await
        .unwrap();
        let _conn_label_collision = crate::store::save_server_connection_in_pool(
            &pool,
            None,
            "https://b.example",
            Some("https://a.example"),
            "tok-2",
        )
        .await
        .unwrap();

        let res = resolve_deep_link_in_pool(
            &pool,
            "worktreeview://thread/42?server=https%3A%2F%2Fa.example",
        )
        .await
        .unwrap();
        assert_eq!(
            res,
            ResolvedDeepLink::OpenThread {
                comment_id: 42,
                connection_id: Some(conn_url.id),
            }
        );

        // Removing server A must not fall back to server B whose label equals A's URL.
        sqlx::query("DELETE FROM server_connections WHERE id = ?")
            .bind(conn_url.id)
            .execute(&pool)
            .await
            .unwrap();
        let after_remove = resolve_deep_link_in_pool(
            &pool,
            "worktreeview://thread/42?server=https%3A%2F%2Fa.example",
        )
        .await
        .unwrap();
        assert!(
            matches!(after_remove, ResolvedDeepLink::Error { .. }),
            "expected Error after removing server A, got {after_remove:?}"
        );

        // A label starting with http:// that is not a valid URL still matches by label,
        // matching TS normalizeServerUrl (which also validates via WHATWG URL parsing).
        let conn_non_url_label = crate::store::save_server_connection_in_pool(
            &pool,
            None,
            "https://c.example",
            Some("http://lab (prod)"),
            "tok-3",
        )
        .await
        .unwrap();
        let non_url_res = resolve_deep_link_in_pool(
            &pool,
            &format!(
                "worktreeview://thread/42?server={}",
                encode_query_value("http://lab (prod)")
            ),
        )
        .await
        .unwrap();
        assert_eq!(
            non_url_res,
            ResolvedDeepLink::OpenThread {
                comment_id: 42,
                connection_id: Some(conn_non_url_label.id),
            }
        );
    }

    #[tokio::test]
    async fn unregistered_unc_paths_are_refused_without_confirmation() {
        let pool = test_pool().await;
        for raw_path in [
            r"\\attacker.example\share\repo",
            "//attacker.example/share/repo",
            r"/\attacker.example\share\repo",
            r"\/attacker.example/share/repo",
            r"\\?\UNC\attacker.example\share\repo",
            r"/\?\UNC\attacker.example\share\repo",
        ] {
            let encoded = encode_query_value(raw_path);
            let url = format!("worktreeview://repo?path={encoded}");
            let res = resolve_deep_link_in_pool(&pool, &url).await.unwrap();
            assert!(
                matches!(res, ResolvedDeepLink::Error { .. }),
                "expected Error for UNC path {raw_path}, got {res:?}"
            );
        }
    }

    #[test]
    fn posix_literal_backslashes_are_preserved_while_windows_paths_normalize() {
        let posix_backslash = r"/repos/team\demo";
        let posix_slash = "/repos/team/demo";
        assert_eq!(normalize_url_path(posix_backslash), posix_backslash);
        assert_eq!(normalize_path_slashes(posix_backslash), posix_backslash);
        assert!(!server_paths_match(posix_backslash, posix_slash));
        assert!(server_paths_match(posix_backslash, r"/repos/team\demo/"));
        let built = build_review_url(posix_backslash, "main", posix_backslash, "worktree");
        assert!(
            built.contains("path=/repos/team%5Cdemo"),
            "expected %5C in POSIX URL, got {built}"
        );

        assert_eq!(normalize_url_path(r"C:\Repos\Demo"), "C:/Repos/Demo");
        assert_eq!(normalize_path_slashes(r"C:\Repos\Demo\"), "C:/Repos/Demo");
        assert_eq!(normalize_path_slashes(r"\\?\C:\Repos\Demo"), "C:/Repos/Demo");
    }

    #[test]
    fn pending_deep_link_deduplicates_cold_echo_and_normalized_warm_urls() {
        let pending = PendingDeepLink::default();
        let t0 = Instant::now();
        let cold = pending.record_cold_at(
            "WORKTREEVIEW://review?path=C:\\My Repos\\demo&base=main".into(),
            t0,
        );
        assert_eq!(cold.id, 1);

        // Warm echo formatted by url::Url::to_string() within 500ms is suppressed.
        let echo = pending.record_warm_at(
            "worktreeview://review?path=C:%5CMy%20Repos%5Cdemo&base=main".into(),
            t0 + Duration::from_millis(100),
        );
        assert!(echo.is_none());

        // Same URL past the dedup window delivers again.
        let later = pending.record_warm_at(
            "worktreeview://review?path=C:%5CMy%20Repos%5Cdemo&base=main".into(),
            t0 + Duration::from_millis(600),
        );
        assert_eq!(later.map(|ev| ev.id), Some(2));

        // Raw non-ASCII vs percent-encoded warm duplicate within 500ms is suppressed.
        let utf8_a = pending.record_warm_at(
            "worktreeview://review?path=/repos/caf\u{00E9}".into(),
            t0 + Duration::from_millis(700),
        );
        assert_eq!(utf8_a.map(|ev| ev.id), Some(3));
        let utf8_b = pending.record_warm_at(
            "worktreeview://review?path=/repos/caf%C3%A9".into(),
            t0 + Duration::from_millis(800),
        );
        assert!(utf8_b.is_none());
    }

    #[tokio::test]
    async fn pruned_worktree_rejects_working_and_all_scopes() {
        let pool = test_pool().await;
        let repo = test_repo("deep-link-pruned-scope");
        let head_sha = test_rev_parse(&repo, "HEAD");
        let repo_canon = std::fs::canonicalize(&repo).unwrap();
        let repo_str = plain_path(&repo_canon).to_string_lossy().into_owned();
        seed_repo(&pool, &repo_str).await;
        let pruned_wt = repo_canon
            .join("pruned-wt")
            .to_string_lossy()
            .into_owned();
        sqlx::query(
            "INSERT INTO retrospected_surfaces (repo_path, kind, identity_key, label, detail, head_sha, last_seen_at) \
             VALUES (?, 'worktree', ?, 'feat/old', 'feat/old', ?, 10)",
        )
        .bind(&repo_str)
        .bind(&pruned_wt)
        .bind(&head_sha)
        .execute(&pool)
        .await
        .unwrap();

        let encoded = encode_query_value(&normalize_url_path(&pruned_wt));
        for scope in ["working", "all"] {
            let res = resolve_deep_link_in_pool(
                &pool,
                &format!("worktreeview://review?path={encoded}&scope={scope}"),
            )
            .await
            .unwrap();
            assert!(
                matches!(res, ResolvedDeepLink::Error { .. }),
                "expected Error for pruned worktree with scope={scope}, got {res:?}"
            );
        }

        let committed = resolve_deep_link_in_pool(
            &pool,
            &format!("worktreeview://review?path={encoded}&scope=committed"),
        )
        .await
        .unwrap();
        assert!(matches!(
            committed,
            ResolvedDeepLink::OpenReview {
                pruned_recorded_key: Some(_),
                ..
            }
        ));

        let _ = std::fs::remove_dir_all(&repo);
    }

    #[tokio::test]
    async fn local_worktree_probe_ignores_unavailable_repos_but_surfaces_git_errors() {
        let pool = test_pool().await;
        let missing_repo = test_path("deep-link-missing-registered");
        let non_git_dir = test_path("deep-link-non-git-registered");
        std::fs::create_dir_all(&non_git_dir).unwrap();
        seed_repo(&pool, missing_repo.to_str().unwrap()).await;
        seed_repo(&pool, non_git_dir.to_str().unwrap()).await;

        let unregistered = test_path("deep-link-unregistered-target");
        let encoded = encode_query_value(&normalize_url_path(unregistered.to_str().unwrap()));
        let res = resolve_deep_link_in_pool(&pool, &format!("worktreeview://repo?path={encoded}"))
            .await
            .unwrap();
        assert!(
            matches!(res, ResolvedDeepLink::NeedsRepoConfirmation { .. }),
            "expected NeedsRepoConfirmation despite stale/non-git registered repos, got {res:?}"
        );

        // Corrupt a registered repo's .git/config to trigger an unexpected git_execution failure.
        let broken_repo = test_repo("deep-link-corrupt-registered");
        std::fs::write(broken_repo.join(".git").join("config"), "[broken\n").unwrap();
        let broken_str = plain_path(&std::fs::canonicalize(&broken_repo).unwrap())
            .to_string_lossy()
            .into_owned();
        seed_repo(&pool, &broken_str).await;

        let err_res =
            resolve_deep_link_in_pool(&pool, &format!("worktreeview://repo?path={encoded}"))
                .await
                .unwrap();
        assert!(
            matches!(err_res, ResolvedDeepLink::Error { .. }),
            "expected Error when a registered repo fails with git_execution, got {err_res:?}"
        );

        let _ = std::fs::remove_dir_all(&non_git_dir);
        let _ = std::fs::remove_dir_all(&broken_repo);
    }

    #[tokio::test]
    async fn portal_repo_filter_preserves_case_on_posix_server_projects() {
        let pool = test_pool().await;
        let conn = crate::store::save_server_connection_in_pool(
            &pool,
            None,
            "https://srv.example",
            Some("srv"),
            "tok",
        )
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO server_projects (connection_id, repo_path, pinned, created_at) \
             VALUES (?, '/srv/myrepo', 0, 1), (?, '/srv/MyRepo', 0, 2), (?, 'C:\\Work\\WinApp', 0, 3)",
        )
        .bind(conn.id)
        .bind(conn.id)
        .bind(conn.id)
        .execute(&pool)
        .await
        .unwrap();

        let exact_upper =
            resolve_deep_link_in_pool(&pool, "worktreeview://portal/reviews?repo=/srv/MyRepo")
                .await
                .unwrap();
        assert_eq!(
            exact_upper,
            ResolvedDeepLink::OpenPortal {
                tab: "reviews".into(),
                repo: Some("/srv/MyRepo".into()),
                state: None,
                connection_id: None,
            }
        );

        let wrong_case =
            resolve_deep_link_in_pool(&pool, "worktreeview://portal/reviews?repo=/srv/MYREPO")
                .await
                .unwrap();
        assert!(
            matches!(wrong_case, ResolvedDeepLink::Error { .. }),
            "expected Error for wrong-case POSIX server repo, got {wrong_case:?}"
        );

        let win_case =
            resolve_deep_link_in_pool(&pool, "worktreeview://portal/reviews?repo=c:/work/winapp")
                .await
                .unwrap();
        assert_eq!(
            win_case,
            ResolvedDeepLink::OpenPortal {
                tab: "reviews".into(),
                repo: Some(r"C:\Work\WinApp".into()),
                state: None,
                connection_id: None,
            }
        );
    }

    #[tokio::test]
    async fn verify_local_refs_uses_linked_worktree_for_worktree_local_refs() {
        let pool = test_pool().await;
        let repo = test_repo("deep-link-wt-ref");
        let wt_dir = test_path("deep-link-wt-ref-wt");
        test_git(
            &repo,
            &["worktree", "add", "-b", "wt-branch", wt_dir.to_str().unwrap()],
        );
        // Create a worktree-local ref (refs/worktree/*) that exists only in the linked worktree.
        test_git(&wt_dir, &["update-ref", "refs/worktree/anchor", "HEAD"]);

        let repo_canon = std::fs::canonicalize(&repo).unwrap();
        let wt_canon = std::fs::canonicalize(&wt_dir).unwrap();
        let repo_str = plain_path(&repo_canon).to_string_lossy().into_owned();
        let wt_str = plain_path(&wt_canon).to_string_lossy().into_owned();
        seed_repo(&pool, &repo_str).await;

        let wt_url_path = encode_query_value(&wt_str.replace('\\', "/"));
        let review_url = format!("worktreeview://review?path={wt_url_path}&base=refs/worktree/anchor");
        let review_res = resolve_deep_link_in_pool(&pool, &review_url).await.unwrap();
        assert!(
            matches!(
                review_res,
                ResolvedDeepLink::OpenReview {
                    ref base,
                    worktree_path: Some(_),
                    ..
                } if base.as_deref() == Some("refs/worktree/anchor")
            ),
            "expected OpenReview using worktree-local ref, got {review_res:?}"
        );

        let history_url = format!("worktreeview://history?path={wt_url_path}&ref=refs/worktree/anchor");
        let history_res = resolve_deep_link_in_pool(&pool, &history_url).await.unwrap();
        assert!(
            matches!(
                history_res,
                ResolvedDeepLink::OpenHistory {
                    ref target_ref,
                    worktree_path: Some(_),
                    ..
                } if target_ref.as_deref() == Some("refs/worktree/anchor")
            ),
            "expected OpenHistory using worktree-local ref, got {history_res:?}"
        );

        let _ = std::fs::remove_dir_all(&wt_dir);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[tokio::test]
    async fn server_url_normalization_matches_default_ports_and_preserves_custom_ports() {
        assert_eq!(
            normalize_server_url("https://Example.COM:443/"),
            Some("https://example.com".into())
        );
        assert_eq!(
            normalize_server_url("http://HOST:80/Api/"),
            Some("http://host/Api".into())
        );
        assert_eq!(
            normalize_server_url("https://host:80/"),
            Some("https://host:80".into())
        );
        assert_eq!(
            normalize_server_url("http://host:443/"),
            Some("http://host:443".into())
        );
        assert_eq!(
            normalize_server_url("HTTPS://Lab.Example.COM:8443/Api/"),
            Some("https://lab.example.com:8443/Api".into())
        );
        assert_eq!(normalize_server_url("http:///host"), None);
        assert_eq!(normalize_server_url("http:host"), None);
        assert_eq!(normalize_server_url("ftp://host"), None);

        let pool = test_pool().await;
        let https_conn = crate::store::save_server_connection_in_pool(
            &pool,
            None,
            "https://default-port.example",
            Some("https-srv"),
            "tok-https",
        )
        .await
        .unwrap();
        let http_conn = crate::store::save_server_connection_in_pool(
            &pool,
            None,
            "http://plain-port.example:80",
            Some("http-srv"),
            "tok-http",
        )
        .await
        .unwrap();

        let https_match = resolve_deep_link_in_pool(
            &pool,
            "worktreeview://thread/7?server=HTTPS%3A%2F%2FDefault-Port.Example%3A443%2F",
        )
        .await
        .unwrap();
        assert_eq!(
            https_match,
            ResolvedDeepLink::OpenThread {
                comment_id: 7,
                connection_id: Some(https_conn.id),
            }
        );

        let http_match = resolve_deep_link_in_pool(
            &pool,
            "worktreeview://thread/8?server=http%3A%2F%2Fplain-port.example",
        )
        .await
        .unwrap();
        assert_eq!(
            http_match,
            ResolvedDeepLink::OpenThread {
                comment_id: 8,
                connection_id: Some(http_conn.id),
            }
        );

        let custom_port_miss = resolve_deep_link_in_pool(
            &pool,
            "worktreeview://thread/9?server=https%3A%2F%2Fdefault-port.example%3A8443",
        )
        .await
        .unwrap();
        assert!(
            matches!(custom_port_miss, ResolvedDeepLink::Error { .. }),
            "expected Error for mismatched non-default port, got {custom_port_miss:?}"
        );
    }
}
