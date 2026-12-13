//! The human command API: the typed command surface served over HTTP as
//! uniform `POST /api/<command>` routes, one dispatch table over the same
//! shared implementations the IPC adapters call. Request bodies are JSON
//! objects whose keys are the commands' argument names in the same
//! camelCase the webview IPC uses; responses are the command's result
//! serialized exactly as the IPC layer returns it, or a command error as
//! the IPC layer serializes it (`{"code", "message"}`) with HTTP status
//! 400. Transport-level refusals share that JSON shape: a failed bearer
//! evaluation or an agent token on these routes answers 401 `unauthorized`,
//! a non-admin on an admin-only route answers 403 `forbidden`, and a body
//! that does not parse into the command's arguments answers 400
//! `invalid_arguments`.
//!
//! Coverage mirrors the shipped 66-command IPC surface, classified once:
//!
//! 33 straight dispatch routes (the human review domain): `open_repo`,
//! `list_repos`, `list_worktrees`, `list_worktree_status`, `remove_repo`,
//! `get_branch_inventory`, `fetch_project`, `fetch_review_objects`,
//! `list_refs`, `list_commits`, `describe_commit`, `list_review_changes`,
//! `list_surfaces`, `list_attention`, `list_portal_reviews`,
//! `list_portal_threads`, `get_portal_thread`, `search_portal`,
//! `list_portal_activity`, `list_requests`, `create_review_request`,
//! `update_review_request`, `read_review_patch`, `read_review_file`,
//! `read_review_file_bytes`, `create_comment`, `list_comments`,
//! `list_submissions`, `reply_comment`, `set_comment_resolved`,
//! `edit_comment`, `delete_comment`, `match_comment_anchors`. These run
//! for any member. `remove_repo` is any-member and cascades shared review
//! state server-side; `fetch_project` and `fetch_review_objects` run the
//! server's existing bounded fetch paths (the only Git writes,
//! human-initiated); the review-request trio rides the existing
//! human-parity rules in `requests.rs`; `read_review_file_bytes` returns
//! raw bytes (`application/octet-stream`) exactly as the IPC command
//! returns them, not JSON.
//!
//! 3 agent-token routes, admin-only with human-actor attribution:
//! `list_agent_tokens`, `create_agent_token` (plaintext printed once,
//! never stored), `delete_agent_token`.
//!
//! 6 new management routes over the identity store, admin-only:
//! `list_users`, `create_user` (initial token printed once), `delete_user`
//! (refuses the last admin), and the user-token lifecycle `list_user_tokens`,
//! `create_user_token` (rotation; printed once), `delete_user_token`
//! (revoke a leaked token without deleting the account).
//!
//! 17 IPC commands are excluded from HTTP, each with the reason it has no
//! server meaning: `set_repo_pinned` and `set_surface_pinned`
//! (presentation prefs stay client-local), `set_repo_default_base` (the
//! viewer's base-branch choice for a desktop project; server projects read
//! their repositories locally, so they get the built-in default:
//! `origin/HEAD`, then main/master), `get_settings` and
//! `set_settings` (desktop-local settings; server bind config is
//! ops-level, documented in docs/server.md), `mark_activity_seen` (the
//! seen cursor would become one shared cross-user watermark),
//! `open_review_file` and `open_log_dir` (act on the server host's OS,
//! not the viewer's machine), `get_mcp_status` and `restart_mcp`
//! (endpoint lifecycle is ops-level via systemd/Docker, documented in
//! docs/server.md), `open_remote_repo` (a desktop-only SSH
//! affordance; the server reviews repositories on their own disks), and
//! `save_server_connection`, `list_server_connections`,
//! `delete_server_connection`, `add_server_project`,
//! `remove_server_project`, and `set_server_project_pinned` (desktop
//! connection and project-source management: which servers a desktop
//! app talks to is viewer-local state, and a server's own deployment
//! is configured on its host, not over its API).
//!
//! The other 13 commands stay off HTTP for two reasons. Twelve are desktop
//! app operations with no server meaning: `check_for_updates`,
//! `get_update_status`, `install_update` and `restart_app` (the in-app
//! updater acts on the desktop install), `get_autostart_enabled` and
//! `set_autostart_enabled` (start-at-login is an OS registration on the
//! desktop), `list_skill_targets`, `install_skill_target` and
//! `set_skill_prompt` (they detect and install the agent skill in the
//! viewer's own agent folders and record the viewer's dismissed install
//! prompt), `open_url` (it opens a link in the desktop browser), and
//! `take_pending_deep_link` and `resolve_deep_link` (they drain and resolve
//! OS `worktreeview://` protocol activations on the desktop). The
//! thirteenth, `list_canvas_docs`, is a store read served on the MCP face;
//! the command API has no route for it.

use crate::agents::{
    create_agent_token_in_pool, delete_agent_token_in_pool, list_agent_tokens_in_pool,
};
use crate::commands::{
    create_request_as_human, fetch_review_objects, list_worktree_status_in_pool,
    portal_activity_page, refresh_repo, update_request_in_pool, RequestAction,
};
use crate::identity::{
    create_user_in_pool, create_user_token_in_pool, delete_user_in_pool,
    delete_user_token_in_pool, list_user_tokens_in_pool, list_users_in_pool, User,
};
use crate::requests::{list_attention_in_pool, list_requests_in_pool};
use crate::reviews::{
    create_comment_in_pool, delete_comment_in_pool, edit_comment_in_pool, list_comments_in_pool,
    list_submissions_in_pool, match_comment_anchors_in_pool, reply_comment_in_pool,
    review_identity_of_comment, set_comment_resolved_in_pool, Actor, CommentDraft, PatchLine,
};
use crate::store::{load_repos, open_repo_path_as, remove_repo_in_pool};
use crate::transport::{CommentChange, TransportState};
use crate::CommandError;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(crate) fn unauthorized(message: &'static str) -> Response {
    error_response(StatusCode::UNAUTHORIZED, "unauthorized", message)
}

fn forbidden() -> Response {
    error_response(StatusCode::FORBIDDEN, "forbidden", "This command is admin-only.")
}

fn error_response(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    (status, Json(serde_json::json!({ "code": code, "message": message.into() }))).into_response()
}

// One dispatch entry's answer: the command's result serialized as IPC
// returns it, or the command error in the IPC error shape at status 400.
fn json_result<R: Serialize>(result: Result<R, CommandError>) -> Result<Response, Response> {
    match result {
        Ok(value) => Ok((StatusCode::OK, Json(value)).into_response()),
        Err(error) => Err(error_response(StatusCode::BAD_REQUEST, &error.code, error.message)),
    }
}

fn bytes_result(result: Result<Vec<u8>, CommandError>) -> Result<Response, Response> {
    match result {
        Ok(bytes) => Ok((StatusCode::OK, [(header::CONTENT_TYPE, "application/octet-stream")], bytes).into_response()),
        Err(error) => Err(error_response(StatusCode::BAD_REQUEST, &error.code, error.message)),
    }
}

fn parse_args<T: DeserializeOwned>(body: &[u8]) -> Result<T, Response> {
    let value: Value = serde_json::from_slice(body).map_err(|_| {
        error_response(
            StatusCode::BAD_REQUEST,
            "invalid_arguments",
            "The command body must be a JSON object of arguments.",
        )
    })?;
    serde_json::from_value(value).map_err(|error| {
        error_response(
            StatusCode::BAD_REQUEST,
            "invalid_arguments",
            format!("Invalid command arguments: {error}"),
        )
    })
}

// The server is the enforcement authority: management routes check the
// flag the bearer resolution produced, never a client claim.
fn require_admin(user: &User) -> Result<(), Response> {
    if user.is_admin {
        Ok(())
    } else {
        Err(forbidden())
    }
}

async fn announce_comment_change(
    state: &TransportState,
    comment_id: i64,
    action: &'static str,
    actor_name: &str,
) {
    if let Ok(Some(review)) = review_identity_of_comment(&state.pool, comment_id).await {
        (state.comment_changes)(CommentChange {
            repo_path: review.repo_path,
            base_sha: crate::git::canonical_base_sha(&review.base_sha).to_string(),
            target_key: review.target_key,
            target_kind: review.target_kind,
            comment_id,
            action,
            agent_name: actor_name.to_string(),
        });
    }
}

pub(crate) async fn serve(state: &TransportState, user: &User, command: &str, body: &[u8]) -> Response {
    match route(state, user, command, body).await {
        Ok(response) | Err(response) => response,
    }
}

async fn route(
    state: &TransportState,
    user: &User,
    command: &str,
    body: &[u8],
) -> Result<Response, Response> {
    match command {
        // Straight dispatch: the human review domain, any member.
        "open_repo" => {
            let args: PathArgs = parse_args(body)?;
            let result = open_repo_path_as(
                &args.path,
                &state.pool,
                crate::events::ACTOR_HUMAN,
                &user.name,
            )
            .await;
            if let Ok(repo) = &result {
                (state.refreshes)(repo.path());
            }
            json_result(result)
        }
        "list_repos" => {
            let _: NoArgs = parse_args(body)?;
            json_result(load_repos(&state.pool).await)
        }
        "list_worktrees" => {
            let args: PathArgs = parse_args(body)?;
            json_result(crate::commands::list_worktrees_in_pool(&state.pool, &args.path).await)
        }
        "list_worktree_status" => {
            let args: PathArgs = parse_args(body)?;
            json_result(list_worktree_status_in_pool(&state.pool, &args.path).await)
        }
        "remove_repo" => {
            let args: PathArgs = parse_args(body)?;
            json_result(remove_repo_in_pool(&state.pool, &args.path).await)
        }
        "get_branch_inventory" => {
            let args: PathArgs = parse_args(body)?;
            json_result(crate::overview::branch_inventory(&state.pool, args.path).await)
        }
        "fetch_project" => {
            let args: PathArgs = parse_args(body)?;
            json_result(refresh_repo(&state.pool, &args.path, &state.refreshes).await)
        }
        "fetch_review_objects" => {
            let args: RefFetchArgs = parse_args(body)?;
            json_result(fetch_review_objects(args.path, args.target_ref).await)
        }
        "list_refs" => {
            let args: RefsArgs = parse_args(body)?;
            json_result(
                crate::review::refs_inventory(&state.pool, args.path, args.worktree_branch, args.target_ref)
                    .await,
            )
        }
        "list_commits" => {
            let args: CommitsArgs = parse_args(body)?;
            json_result(
                crate::review::commit_page(
                    &state.pool,
                    &args.repo_path,
                    args.path,
                    args.start_ref,
                    args.against,
                    args.skip,
                    args.limit,
                )
                .await,
            )
        }
        "describe_commit" => {
            let args: RevArgs = parse_args(body)?;
            json_result(crate::review::commit_detail(&state.pool, args.path, args.rev).await)
        }
        "list_review_changes" => {
            let args: ReviewChangesArgs = parse_args(body)?;
            json_result(
                crate::review::review_changes(
                    &state.pool,
                    &args.repo_path,
                    args.path,
                    args.base,
                    args.head_ref,
                    args.committed_only,
                    args.reversed,
                )
                .await,
            )
        }
        "list_surfaces" => {
            let args: PathArgs = parse_args(body)?;
            json_result(crate::retrospection::list_surfaces_in_pool(&state.pool, &args.path).await)
        }
        "list_attention" => {
            let _: NoArgs = parse_args(body)?;
            json_result(list_attention_in_pool(&state.pool).await)
        }
        "list_portal_reviews" => {
            let args: ReviewsQueryArgs = parse_args(body)?;
            json_result(
                crate::portal::list_portal_reviews_in_pool(
                    &state.pool,
                    &crate::portal::PortalReviewQuery {
                        repo_path: args.repo_path,
                        state: args.state_filter,
                        search: args.search,
                    },
                )
                .await,
            )
        }
        "list_portal_threads" => {
            let args: ThreadsQueryArgs = parse_args(body)?;
            json_result(
                crate::portal::list_portal_threads_in_pool(
                    &state.pool,
                    &crate::portal::PortalThreadQuery {
                        repo_path: args.repo_path,
                        state: args.state_filter,
                        voice: args.voice,
                        text: args.text,
                        since: None,
                        participant: None,
                    },
                )
                .await,
            )
        }
        "get_portal_thread" => {
            let args: ThreadArgs = parse_args(body)?;
            json_result(crate::portal::get_portal_thread_in_pool(&state.pool, args.root_comment_id).await)
        }
        "search_portal" => {
            let args: SearchArgs = parse_args(body)?;
            json_result(crate::portal::search_portal_in_pool(&state.pool, &args.needle).await)
        }
        "list_portal_activity" => {
            let args: ActivityArgs = parse_args(body)?;
            json_result(portal_activity_page(&state.pool, args.repo_path, args.limit).await)
        }
        "list_requests" => {
            let args: ReviewIdentityArgs = parse_args(body)?;
            json_result(
                list_requests_in_pool(
                    &state.pool,
                    &args.repo_path,
                    &args.base_sha,
                    &args.target_key,
                    &args.target_kind,
                )
                .await,
            )
        }
        "create_review_request" => {
            let args: CreateRequestArgs = parse_args(body)?;
            json_result(
                create_request_as_human(
                    &state.pool,
                    &args.repo_path,
                    &args.base_sha,
                    &args.target_key,
                    &args.target_kind,
                    args.note,
                    args.lenses,
                    args.reviewers,
                    args.max_rounds,
                    args.head_sha,
                    &user.name,
                    &state.request_changes,
                )
                .await,
            )
        }
        "update_review_request" => {
            let args: UpdateRequestArgs = parse_args(body)?;
            json_result(
                update_request_in_pool(
                    &state.pool,
                    args.id,
                    args.action,
                    args.note,
                    args.head_sha,
                    &user.name,
                    &state.request_changes,
                )
                .await,
            )
        }
        "read_review_patch" => {
            let args: ReviewReadArgs = parse_args(body)?;
            json_result(
                crate::review::review_patch(
                    &state.pool,
                    args.path,
                    args.repo_path,
                    args.base,
                    args.head_ref,
                    args.committed_only,
                    args.reversed,
                    args.file,
                    args.untracked,
                )
                .await,
            )
        }
        "read_review_file" => {
            let args: ReviewReadArgs = parse_args(body)?;
            if let Err(error) = crate::commands::verify_registered_local_worktree(
                &state.pool,
                args.repo_path.as_deref(),
                &args.path,
            )
            .await
            {
                return json_result::<()>(Err(error));
            }
            json_result(
                crate::review::review_file_content(
                    &state.pool,
                    args.path,
                    args.repo_path,
                    args.base,
                    args.head_ref,
                    args.committed_only,
                    args.reversed,
                    args.file,
                    args.untracked,
                )
                .await,
            )
        }
        "read_review_file_bytes" => {
            let args: ReviewReadArgs = parse_args(body)?;
            if let Err(error) = crate::commands::verify_registered_local_worktree(
                &state.pool,
                args.repo_path.as_deref(),
                &args.path,
            )
            .await
            {
                return bytes_result(Err(error));
            }
            bytes_result(
                crate::review::review_file_bytes(
                    &state.pool,
                    args.path,
                    args.repo_path,
                    args.base,
                    args.head_ref,
                    args.committed_only,
                    args.reversed,
                    args.file,
                    args.untracked,
                )
                .await,
            )
        }
        "create_comment" => {
            let args: CreateCommentArgs = parse_args(body)?;
            let result = create_comment_in_pool(
                &state.pool,
                &args.repo_path,
                &args.base_sha,
                &args.target_key,
                &args.target_kind,
                &args.draft,
                &Actor::Human(user.name.clone()),
                None,
            )
            .await;
            if let Ok(comment) = &result {
                (state.comment_changes)(CommentChange {
                    repo_path: args.repo_path,
                    base_sha: crate::git::canonical_base_sha(&args.base_sha).to_string(),
                    target_key: args.target_key,
                    target_kind: args.target_kind,
                    comment_id: comment.id(),
                    action: "created",
                    agent_name: user.name.clone(),
                });
            }
            json_result(result)
        }
        "list_comments" => {
            let args: ReviewIdentityArgs = parse_args(body)?;
            json_result(
                list_comments_in_pool(
                    &state.pool,
                    &args.repo_path,
                    &args.base_sha,
                    &args.target_key,
                    &args.target_kind,
                )
                .await,
            )
        }
        "list_submissions" => {
            let args: ReviewIdentityArgs = parse_args(body)?;
            json_result(
                list_submissions_in_pool(
                    &state.pool,
                    &args.repo_path,
                    &args.base_sha,
                    &args.target_key,
                    &args.target_kind,
                )
                .await,
            )
        }
        "reply_comment" => {
            let args: ReplyArgs = parse_args(body)?;
            let result = reply_comment_in_pool(
                &state.pool,
                args.parent_id,
                &args.body,
                args.severity,
                &Actor::Human(user.name.clone()),
                None,
            )
            .await;
            if let Ok(comment) = &result {
                announce_comment_change(state, comment.id(), "replied", &user.name).await;
            }
            json_result(result)
        }
        "set_comment_resolved" => {
            let args: ResolveArgs = parse_args(body)?;
            let result = set_comment_resolved_in_pool(
                &state.pool,
                args.comment_id,
                args.resolved,
                &Actor::Human(user.name.clone()),
            )
            .await;
            if let Ok(comment) = &result {
                let action = if args.resolved { "resolved" } else { "unresolved" };
                announce_comment_change(state, comment.id(), action, &user.name).await;
            }
            json_result(result)
        }
        "edit_comment" => {
            let args: EditArgs = parse_args(body)?;
            let result = edit_comment_in_pool(
                &state.pool,
                args.comment_id,
                &args.body,
                &Actor::Human(user.name.clone()),
            )
            .await;
            if let Ok(comment) = &result {
                announce_comment_change(state, comment.id(), "edited", &user.name).await;
            }
            json_result(result)
        }
        "delete_comment" => {
            let args: CommentArgs = parse_args(body)?;
            // The row is gone after the delete, so capture its review identity first
            // and emit only when the delete succeeds.
            let review = review_identity_of_comment(&state.pool, args.comment_id)
                .await
                .ok()
                .flatten();
            let result = delete_comment_in_pool(
                &state.pool,
                args.comment_id,
                &Actor::Human(user.name.clone()),
            )
            .await;
            if result.is_ok() {
                if let Some(review) = review {
                    (state.comment_changes)(CommentChange {
                        repo_path: review.repo_path,
                        base_sha: crate::git::canonical_base_sha(&review.base_sha).to_string(),
                        target_key: review.target_key,
                        target_kind: review.target_kind,
                        comment_id: args.comment_id,
                        action: "deleted",
                        agent_name: user.name.clone(),
                    });
                }
            }
            json_result(result)
        }
        "match_comment_anchors" => {
            let args: AnchorsArgs = parse_args(body)?;
            json_result(
                match_comment_anchors_in_pool(
                    &state.pool,
                    &args.repo_path,
                    &args.base_sha,
                    &args.target_key,
                    &args.target_kind,
                    &args.file_path,
                    &args.lines,
                )
                .await,
            )
        }

        // Agent-token management: admin-only, human-attributed.
        "list_agent_tokens" => {
            require_admin(user)?;
            let _: NoArgs = parse_args(body)?;
            json_result(list_agent_tokens_in_pool(&state.pool).await)
        }
        "create_agent_token" => {
            require_admin(user)?;
            let args: NameArgs = parse_args(body)?;
            json_result(create_agent_token_in_pool(&state.pool, &args.name).await)
        }
        "delete_agent_token" => {
            require_admin(user)?;
            let args: IdArgs = parse_args(body)?;
            json_result(delete_agent_token_in_pool(&state.pool, args.id).await)
        }

        // Member and user-token management: admin-only over identity.rs.
        "list_users" => {
            require_admin(user)?;
            let _: NoArgs = parse_args(body)?;
            json_result(list_users_in_pool(&state.pool).await)
        }
        "create_user" => {
            require_admin(user)?;
            let args: NameArgs = parse_args(body)?;
            json_result(create_user_in_pool(&state.pool, &args.name).await)
        }
        "delete_user" => {
            require_admin(user)?;
            let args: IdArgs = parse_args(body)?;
            json_result(delete_user_in_pool(&state.pool, args.id).await)
        }
        "list_user_tokens" => {
            require_admin(user)?;
            let args: UserTokenListArgs = parse_args(body)?;
            json_result(list_user_tokens_in_pool(&state.pool, args.user_id).await)
        }
        "create_user_token" => {
            require_admin(user)?;
            let args: UserTokenCreateArgs = parse_args(body)?;
            json_result(create_user_token_in_pool(&state.pool, args.user_id).await)
        }
        "delete_user_token" => {
            require_admin(user)?;
            let args: IdArgs = parse_args(body)?;
            json_result(delete_user_token_in_pool(&state.pool, args.id).await)
        }

        _ => Err((
            StatusCode::NOT_FOUND,
            "Unknown command route; POST /api/<command> names a dispatched command.\n",
        )
            .into_response()),
    }
}

// Argument shapes mirror the IPC adapters; keys arrive in the webview's
// camelCase argument convention.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PathArgs {
    path: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RefFetchArgs {
    path: String,
    target_ref: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RefsArgs {
    path: String,
    worktree_branch: Option<String>,
    target_ref: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CommitsArgs {
    path: String,
    repo_path: String,
    start_ref: Option<String>,
    against: Option<String>,
    skip: Option<u32>,
    limit: Option<u16>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RevArgs {
    path: String,
    rev: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReviewChangesArgs {
    path: String,
    repo_path: String,
    base: String,
    head_ref: Option<String>,
    committed_only: bool,
    reversed: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReviewsQueryArgs {
    repo_path: Option<String>,
    state_filter: Option<String>,
    search: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadsQueryArgs {
    repo_path: Option<String>,
    state_filter: Option<String>,
    voice: Option<String>,
    text: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadArgs {
    root_comment_id: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchArgs {
    needle: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ActivityArgs {
    repo_path: Option<String>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReviewIdentityArgs {
    repo_path: String,
    base_sha: String,
    target_key: String,
    target_kind: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateRequestArgs {
    repo_path: String,
    base_sha: String,
    target_key: String,
    target_kind: String,
    note: String,
    lenses: Option<Vec<String>>,
    reviewers: Option<Vec<String>>,
    max_rounds: Option<i64>,
    head_sha: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateRequestArgs {
    id: i64,
    action: RequestAction,
    note: Option<String>,
    head_sha: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReviewReadArgs {
    path: String,
    // The review identity's owning project; a remote worktree target
    // resolves through it, exactly as the IPC command's argument does.
    repo_path: Option<String>,
    base: String,
    head_ref: Option<String>,
    committed_only: bool,
    reversed: bool,
    file: String,
    untracked: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateCommentArgs {
    repo_path: String,
    base_sha: String,
    target_key: String,
    target_kind: String,
    draft: CommentDraft,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReplyArgs {
    parent_id: i64,
    body: String,
    severity: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResolveArgs {
    comment_id: i64,
    resolved: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EditArgs {
    comment_id: i64,
    body: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CommentArgs {
    comment_id: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AnchorsArgs {
    repo_path: String,
    base_sha: String,
    target_key: String,
    target_kind: String,
    file_path: String,
    lines: Vec<PatchLine>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NameArgs {
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IdArgs {
    id: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UserTokenListArgs {
    user_id: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UserTokenCreateArgs {
    user_id: i64,
}

#[derive(Deserialize)]
struct NoArgs {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::{create_agent_token_in_pool, AgentIdentity};
    use crate::identity::{create_first_admin_in_pool, verify_user_token_in_pool};
    use crate::store::open_repo_path;
    use crate::testutil::{seed_repo, test_pool, test_repo};
    use crate::transport::{
        ArrivalSink, CommentChange, CommentSink, ListenerStatus, McpStatusHandle, RefreshSink,
        RequestChangeSink,
    };
    use std::sync::{Arc, Mutex};

    fn noop_arrivals() -> ArrivalSink {
        Arc::new(|_| {})
    }

    fn noop_refreshes() -> RefreshSink {
        Arc::new(|_| {})
    }

    fn noop_comment_changes() -> CommentSink {
        Arc::new(|_| {})
    }

    fn noop_request_changes() -> RequestChangeSink {
        Arc::new(|_| {})
    }

    fn status_handle() -> McpStatusHandle {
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

    async fn test_state(pool: sqlx::SqlitePool) -> TransportState {
        TransportState {
            pool,
            arrivals: noop_arrivals(),
            refreshes: noop_refreshes(),
            comment_changes: noop_comment_changes(),
            request_changes: noop_request_changes(),
            status: status_handle(),
            events: None,
            emit_deep_links: false,
        }
    }

    // Response body helpers: routes answer JSON, errors carry the IPC
    // error shape.
    async fn body(response: Response) -> (StatusCode, Value) {
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    async fn admin_and_member(pool: &sqlx::SqlitePool) -> (User, User) {
        let admin_created = create_first_admin_in_pool(pool, "ops").await.unwrap();
        let admin = verify_user_token_in_pool(pool, &admin_created.secret).await.unwrap();
        let member_created = create_user_in_pool(pool, "dana").await.unwrap();
        let member = verify_user_token_in_pool(pool, &member_created.secret).await.unwrap();
        (admin, member)
    }

    // A command route round-trips the shared implementation: the seeded
    // repo comes back exactly as the IPC command returns it.
    #[tokio::test]
    async fn command_route_returns_the_shared_implementation_result() {
        let pool = test_pool().await;
        seed_repo(&pool, "/demo").await;
        let state = test_state(pool.clone()).await;
        let (admin, _) = admin_and_member(&pool).await;

        let response = serve(&state, &admin, "list_repos", b"{}").await;
        let (status, payload) = body(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload[0]["path"], "/demo");
    }

    // A command error maps to the IPC error shape at status 400, and an
    // unparseable body is invalid_arguments, not a panic.
    #[tokio::test]
    async fn command_errors_map_to_the_ipc_error_shape() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let (admin, _) = admin_and_member(&pool).await;

        let response = serve(&state, &admin, "open_repo", br#"{"path": "/definitely/missing"}"#).await;
        let (status, payload) = body(response).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(payload["code"], "invalid_path");

        let response = serve(&state, &admin, "open_repo", b"not json").await;
        let (status, payload) = body(response).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(payload["code"], "invalid_arguments");

        let response = serve(&state, &admin, "no_such_command", b"{}").await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    // The human mutation attribution: a comment created through the route
    // records the authenticated user's name exactly as the desktop records
    // its own.
    #[tokio::test]
    async fn human_comment_mutation_attributes_the_authenticated_user() {
        let pool = test_pool().await;
        seed_repo(&pool, "/demo").await;
        let state = test_state(pool.clone()).await;
        let (admin, member) = admin_and_member(&pool).await;

        let args = serde_json::json!({
            "repoPath": "/demo",
            "baseSha": "base",
            "targetKey": "/demo",
            "targetKind": "worktree",
            "draft": { "body": "a human note", "lines": [] },
        });
        let response = serve(&state, &admin, "create_comment", args.to_string().as_bytes()).await;
        let (status, payload) = body(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload["author_kind"], "human");
        assert_eq!(payload["author_name"], "ops");

        // Any member may edit or delete any human-authored comment; the
        // team's all-equal ownership rule runs through one gate.
        let edit = serde_json::json!({ "commentId": payload["id"], "body": "edited by dana" });
        let response = serve(&state, &member, "edit_comment", edit.to_string().as_bytes()).await;
        let (status, payload) = body(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload["author_name"], "ops");
        assert_eq!(payload["body"], "edited by dana");
    }

    // The ownership gate through the command face: a human member may edit
    // and delete both human-authored and agent-authored comments.
    #[tokio::test]
    async fn comment_routes_allow_human_mutation_of_human_and_agent_comments() {
        let pool = test_pool().await;
        seed_repo(&pool, "/demo").await;
        let state = test_state(pool.clone()).await;
        let (admin, member) = admin_and_member(&pool).await;

        let created = create_agent_token_in_pool(&pool, "reviewer-bot").await.unwrap();
        let author = Actor::Agent(AgentIdentity { token_id: created.token.id, name: "reviewer-bot".into() });
        let draft: CommentDraft =
            serde_json::from_value(serde_json::json!({ "body": "agent finding", "lines": [] })).unwrap();
        let agent_comment = create_comment_in_pool(&pool, "/demo", "base", "/demo", "worktree", &draft, &author, None)
            .await
            .unwrap();

        let args = serde_json::json!({
            "repoPath": "/demo",
            "baseSha": "base",
            "targetKey": "/demo",
            "targetKind": "worktree",
            "draft": { "body": "a human note", "lines": [] },
        });
        let response = serve(&state, &admin, "create_comment", args.to_string().as_bytes()).await;
        let (status, human_comment) = body(response).await;
        assert_eq!(status, StatusCode::OK);

        // Both human-authored and agent-authored comments accept human edit and delete.
        let edit_human = serde_json::json!({ "commentId": human_comment["id"], "body": "edited by dana" });
        let response = serve(&state, &member, "edit_comment", edit_human.to_string().as_bytes()).await;
        assert_eq!(response.status(), StatusCode::OK);
        let delete_human = serde_json::json!({ "commentId": human_comment["id"] });
        let response = serve(&state, &member, "delete_comment", delete_human.to_string().as_bytes()).await;
        assert_eq!(response.status(), StatusCode::OK);

        let edit_agent = serde_json::json!({ "commentId": agent_comment.id(), "body": "edited by dana" });
        let response = serve(&state, &member, "edit_comment", edit_agent.to_string().as_bytes()).await;
        let (status, payload) = body(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload["body"], "edited by dana");

        let delete_agent = serde_json::json!({ "commentId": agent_comment.id() });
        let response = serve(&state, &member, "delete_comment", delete_agent.to_string().as_bytes()).await;
        assert_eq!(response.status(), StatusCode::OK);
    }

    // Admin enforcement: the agent-token and management routes refuse a
    // plain member with 403 forbidden and let an admin through; created
    // secrets ride the response exactly once (print-once).
    #[tokio::test]
    async fn admin_routes_refuse_members_and_serve_admins() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let (admin, member) = admin_and_member(&pool).await;

        for command in ["list_agent_tokens", "list_users"] {
            let response = serve(&state, &member, command, b"{}").await;
            let (status, payload) = body(response).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{command}");
            assert_eq!(payload["code"], "forbidden", "{command}");
        }

        let response = serve(&state, &member, "create_user", br#"{"name": "kim"}"#).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        let response = serve(&state, &admin, "create_agent_token", br#"{"name": "codex"}"#).await;
        let (status, payload) = body(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload["token"]["name"], "codex");
        assert!(!payload["secret"].as_str().unwrap().is_empty(), "print-once secret");

        let response = serve(&state, &admin, "create_user", br#"{"name": "kim"}"#).await;
        let (status, payload) = body(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload["user"]["name"], "kim");
        assert!(!payload["secret"].as_str().unwrap().is_empty());

        // The last-admin refusal surfaces through the route, while a
        // missing user keeps its own code.
        let kim_id = payload["user"]["id"].as_i64().unwrap();
        let missing = serde_json::json!({ "id": kim_id + 1000 });
        let response = serve(&state, &admin, "delete_user", missing.to_string().as_bytes()).await;
        let (_, payload) = body(response).await;
        assert_eq!(payload["code"], "invalid_user");
        let ops_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE name = 'ops'")
            .fetch_one(&pool)
            .await
            .unwrap();
        let delete_ops = serde_json::json!({ "id": ops_id });
        let response = serve(&state, &admin, "delete_user", delete_ops.to_string().as_bytes()).await;
        let (status, payload) = body(response).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(payload["code"], "last_admin");

        // User-token rotation and revocation through the routes.
        let rotation = serde_json::json!({ "userId": ops_id });
        let response = serve(&state, &admin, "create_user_token", rotation.to_string().as_bytes()).await;
        let (status, payload) = body(response).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!payload["secret"].as_str().unwrap().is_empty());
        let token_id = payload["token"]["id"].as_i64().unwrap();
        let listed = serve(&state, &admin, "list_user_tokens", rotation.to_string().as_bytes()).await;
        let (status, payload) = body(listed).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload.as_array().unwrap().len(), 2);
        let revoke = serde_json::json!({ "id": token_id });
        let response = serve(&state, &admin, "delete_user_token", revoke.to_string().as_bytes()).await;
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn read_review_file_routes_require_registered_local_worktree() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let (admin, _) = admin_and_member(&pool).await;

        let repo = crate::testutil::test_repo("dispatch-read-gate");
        std::fs::write(repo.join(".gitignore"), ".env\n").unwrap();
        std::fs::write(repo.join("tracked.txt"), "hello tracked").unwrap();
        crate::testutil::test_git(&repo, &["add", ".gitignore", "tracked.txt"]);
        crate::testutil::test_git(&repo, &["commit", "-m", "seed tracked and gitignore"]);
        std::fs::write(repo.join(".env"), "SECRET=1\n").unwrap();
        let base_sha = crate::testutil::test_rev_parse(&repo, "HEAD");

        let worktree = crate::testutil::test_path("dispatch-read-gate-wt");
        crate::testutil::test_git(
            &repo,
            &["worktree", "add", "-b", "wt-branch", worktree.to_str().unwrap()],
        );

        let args_for = |path: &std::path::Path, file: &str| {
            serde_json::json!({
                "path": path.to_str().unwrap(),
                "base": base_sha,
                "headRef": null,
                "committedOnly": false,
                "reversed": false,
                "file": file,
                "untracked": false,
            })
            .to_string()
        };

        // Unregistered repository is refused on both read routes.
        for route in ["read_review_file", "read_review_file_bytes"] {
            let response =
                serve(&state, &admin, route, args_for(&repo, "tracked.txt").as_bytes()).await;
            let (status, payload) = body(response).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{route}");
            assert_eq!(payload["code"], "invalid_path", "{route}");
        }

        // Register the repository, then verify main repo, linked worktree, and gitignored secret.
        open_repo_path(repo.to_str().unwrap(), &pool).await.unwrap();

        let response = serve(
            &state,
            &admin,
            "read_review_file",
            args_for(&repo, "tracked.txt").as_bytes(),
        )
        .await;
        let (status, payload) = body(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload["text"], "hello tracked");

        let response = serve(
            &state,
            &admin,
            "read_review_file_bytes",
            args_for(&repo, "tracked.txt").as_bytes(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let raw = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(raw.as_ref(), b"hello tracked");

        let response = serve(
            &state,
            &admin,
            "read_review_file",
            args_for(&worktree, "tracked.txt").as_bytes(),
        )
        .await;
        let (status, payload) = body(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload["text"], "hello tracked");

        let response = serve(
            &state,
            &admin,
            "read_review_file_bytes",
            args_for(&worktree, "tracked.txt").as_bytes(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let raw = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(raw.as_ref(), b"hello tracked");

        let response = serve(
            &state,
            &admin,
            "read_review_file",
            args_for(&repo, ".env").as_bytes(),
        )
        .await;
        let (status, payload) = body(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload["text"], "");

        let response = serve(
            &state,
            &admin,
            "read_review_file_bytes",
            args_for(&repo, ".env").as_bytes(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let raw = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(raw.is_empty());

        let _ = std::fs::remove_dir_all(&worktree);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[tokio::test]
    async fn open_repo_and_comment_routes_emit_sse_and_attribute_actor() {
        let pool = test_pool().await;
        let (admin, _) = admin_and_member(&pool).await;
        let refreshes: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let refreshes_sink = Arc::clone(&refreshes);
        let comment_changes: Arc<Mutex<Vec<CommentChange>>> = Arc::new(Mutex::new(Vec::new()));
        let comment_sink = Arc::clone(&comment_changes);
        let state = TransportState {
            pool: pool.clone(),
            arrivals: noop_arrivals(),
            refreshes: Arc::new(move |repo_path: &str| {
                refreshes_sink.lock().unwrap().push(repo_path.to_string());
            }),
            comment_changes: Arc::new(move |change| {
                comment_sink.lock().unwrap().push(change);
            }),
            request_changes: noop_request_changes(),
            status: status_handle(),
            events: None,
            emit_deep_links: false,
        };

        let repo_dir = test_repo("dispatch-sse-actor");
        let open_args = serde_json::json!({ "path": repo_dir.to_string_lossy() });
        let response = serve(&state, &admin, "open_repo", open_args.to_string().as_bytes()).await;
        let (status, opened) = body(response).await;
        assert_eq!(status, StatusCode::OK);
        let repo_path = opened["path"].as_str().unwrap().to_string();
        assert_eq!(*refreshes.lock().unwrap(), vec![repo_path.clone()]);

        let (actor_kind, actor_name): (String, String) = sqlx::query_as(
            "SELECT actor_kind, actor_name FROM events WHERE repo_path = ? AND kind = 'repo_added'",
        )
        .bind(&repo_path)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(actor_kind, "human");
        assert_eq!(actor_name, "ops");

        let empty_tree_sha = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
        let create_args = serde_json::json!({
            "repoPath": repo_path,
            "baseSha": empty_tree_sha,
            "targetKey": repo_path,
            "targetKind": "worktree",
            "draft": { "body": "initial note", "lines": [] },
        });
        let response = serve(&state, &admin, "create_comment", create_args.to_string().as_bytes()).await;
        let (status, created) = body(response).await;
        assert_eq!(status, StatusCode::OK);
        let root_id = created["id"].as_i64().unwrap();

        let reply_args = serde_json::json!({ "parentId": root_id, "body": "follow up" });
        let response = serve(&state, &admin, "reply_comment", reply_args.to_string().as_bytes()).await;
        let (status, replied) = body(response).await;
        assert_eq!(status, StatusCode::OK);
        let reply_id = replied["id"].as_i64().unwrap();

        let resolve_args = serde_json::json!({ "commentId": root_id, "resolved": true });
        let response = serve(&state, &admin, "set_comment_resolved", resolve_args.to_string().as_bytes()).await;
        assert_eq!(response.status(), StatusCode::OK);

        let unresolve_args = serde_json::json!({ "commentId": root_id, "resolved": false });
        let response = serve(&state, &admin, "set_comment_resolved", unresolve_args.to_string().as_bytes()).await;
        assert_eq!(response.status(), StatusCode::OK);

        let edit_args = serde_json::json!({ "commentId": root_id, "body": "edited note" });
        let response = serve(&state, &admin, "edit_comment", edit_args.to_string().as_bytes()).await;
        assert_eq!(response.status(), StatusCode::OK);

        let delete_args = serde_json::json!({ "commentId": root_id });
        let response = serve(&state, &admin, "delete_comment", delete_args.to_string().as_bytes()).await;
        assert_eq!(response.status(), StatusCode::OK);

        let recorded = comment_changes.lock().unwrap();
        let summary: Vec<(&str, i64, &str, &str)> = recorded
            .iter()
            .map(|c| (c.action, c.comment_id, c.base_sha.as_str(), c.agent_name.as_str()))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("created", root_id, "empty-tree", "ops"),
                ("replied", reply_id, "empty-tree", "ops"),
                ("resolved", root_id, "empty-tree", "ops"),
                ("unresolved", root_id, "empty-tree", "ops"),
                ("edited", root_id, "empty-tree", "ops"),
                ("deleted", root_id, "empty-tree", "ops"),
            ]
        );
        for change in recorded.iter() {
            assert_eq!(change.repo_path, repo_path);
            assert_eq!(change.target_key, repo_path);
            assert_eq!(change.target_kind, "worktree");
        }
        std::fs::remove_dir_all(repo_dir).unwrap();
    }
}
