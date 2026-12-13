use crate::events;
use crate::git::{ensure_work_tree, RemoteTarget, Worktree};
use crate::{canonical_path, plain_path, CommandError};
use serde::{Deserialize, Serialize};
use sqlx::{Row, SqlitePool};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct Repo {
    path: String,
    name: String,
    worktrees: Vec<Worktree>,
    pinned_at: Option<i64>,
}

impl Repo {
    // The canonical path as stored, for announce payloads keyed on it.
    pub(crate) fn path(&self) -> &str {
        &self.path
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    System,
    Light,
    Dark,
}

impl Theme {
    fn as_value(&self) -> &'static str {
        match self {
            Theme::System => "system",
            Theme::Light => "light",
            Theme::Dark => "dark",
        }
    }

    fn from_value(value: &str) -> Option<Self> {
        match value {
            "system" => Some(Theme::System),
            "light" => Some(Theme::Light),
            "dark" => Some(Theme::Dark),
            _ => None,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum DiffLayout {
    Unified,
    Split,
}

impl DiffLayout {
    fn as_value(&self) -> &'static str {
        match self {
            DiffLayout::Unified => "unified",
            DiffLayout::Split => "split",
        }
    }

    fn from_value(value: &str) -> Option<Self> {
        match value {
            "unified" => Some(DiffLayout::Unified),
            "split" => Some(DiffLayout::Split),
            _ => None,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum ChangedFilesView {
    Tree,
    List,
    Details,
}

impl ChangedFilesView {
    fn as_value(&self) -> &'static str {
        match self {
            ChangedFilesView::Tree => "tree",
            ChangedFilesView::List => "list",
            ChangedFilesView::Details => "details",
        }
    }

    fn from_value(value: &str) -> Option<Self> {
        match value {
            "tree" => Some(ChangedFilesView::Tree),
            "list" => Some(ChangedFilesView::List),
            "details" => Some(ChangedFilesView::Details),
            _ => None,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub struct Settings {
    pub theme: Theme,
    pub diff_layout: DiffLayout,
    pub whitespace_visible: bool,
    pub line_wrap: bool,
    pub syntax_visible: bool,
    pub inline_comments_visible: bool,
    pub files_pane_visible: bool,
    pub comments_pane_visible: bool,
    pub comments_pane_width: u32,
    pub canvas_pane_width: u32,
    pub files_pane_width: u32,
    pub changed_files_view: ChangedFilesView,
    pub zoom: f64,
    // Reading-text scales: the global text size and the reading-pane
    // bumper (A-/A+ in the pane header). Both multiply the stylesheet's
    // base text sizes and are clamped like zoom.
    pub text_scale: f64,
    pub reading_pane_scale: f64,
    pub mcp_enabled: bool,
    // Master gate for arrival notifications: the webview's arrival handler
    // suppresses both the cue and OS toasts while it is off.
    pub notifications_enabled: bool,
    pub mcp_listen_address: String,
    pub mcp_port: u16,
    // The user's Activity seen cursor (an events.id). Deliberately absent
    // from set_settings_in_pool's write set: only mark_activity_seen
    // advances it, so an unrelated settings save cannot round-trip a stale
    // value and re-fire the Recent bucket after a mark.
    pub activity_seen_id: i64,
    // The dismissed state of the skill-install prompt: the detected
    // targets' path:status key at dismiss time. Deliberately absent from
    // the bulk save's write set too: only set_skill_prompt writes it, so
    // a prompt stays dismissed until the target state actually changes.
    pub skill_prompt_key: String,
}

// Bounds cover the zoom level set (src/zoom.ts), the text-scale level set
// (src/textScale.ts), and the pane width drag handles; stored values
// outside them are clamped on both read and write.
const MIN_ZOOM: f64 = 0.5;
const MAX_ZOOM: f64 = 2.0;

fn clamp_zoom(zoom: f64) -> f64 {
    if zoom.is_finite() { zoom.clamp(MIN_ZOOM, MAX_ZOOM) } else { Settings::default().zoom }
}

const MIN_TEXT_SCALE: f64 = 0.75;
const MAX_TEXT_SCALE: f64 = 2.0;

fn clamp_text_scale(scale: f64) -> f64 {
    if scale.is_finite() { scale.clamp(MIN_TEXT_SCALE, MAX_TEXT_SCALE) } else { Settings::default().text_scale }
}

const MIN_PANE_WIDTH: u32 = 240;
const MAX_PANE_WIDTH: u32 = 2000;

fn clamp_pane_width(width: u32) -> u32 {
    width.clamp(MIN_PANE_WIDTH, MAX_PANE_WIDTH)
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: Theme::System,
            diff_layout: DiffLayout::Unified,
            whitespace_visible: false,
            line_wrap: false,
            syntax_visible: true,
            inline_comments_visible: true,
            files_pane_visible: true,
            comments_pane_visible: true,
            comments_pane_width: 300,
            canvas_pane_width: 560,
            files_pane_width: 300,
            changed_files_view: ChangedFilesView::Tree,
            zoom: 1.0,
            text_scale: 1.0,
            reading_pane_scale: 1.0,
            mcp_enabled: true,
            notifications_enabled: true,
            mcp_listen_address: "127.0.0.1".into(),
            mcp_port: 9888,
            activity_seen_id: 0,
            skill_prompt_key: String::new(),
        }
    }
}

fn settings_bool_value(flag: bool) -> &'static str {
    if flag { "true" } else { "false" }
}

fn settings_bool_from_value(value: &str) -> Option<bool> {
    match value {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

pub(crate) fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

async fn upsert_repo<'e, E>(
    executor: E,
    path: &str,
    name: &str,
    clock: i64,
) -> Result<(), sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    sqlx::query("INSERT INTO repos (path, name, last_opened_at, created_at) VALUES (?, ?, MAX(?, COALESCE((SELECT MAX(last_opened_at) + 1 FROM repos), ?)), ?) ON CONFLICT(path) DO UPDATE SET name = excluded.name, last_opened_at = excluded.last_opened_at").bind(path).bind(name).bind(clock).bind(clock).bind(clock).execute(executor).await?;
    Ok(())
}

// The remote twin of upsert_repo: the row is marked remote so every layer
// classifies it without re-parsing the identity string.
async fn upsert_remote_repo<'e, E>(
    executor: E,
    path: &str,
    name: &str,
    clock: i64,
) -> Result<(), sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    sqlx::query("INSERT INTO repos (path, name, remote, last_opened_at, created_at) VALUES (?, ?, 1, MAX(?, COALESCE((SELECT MAX(last_opened_at) + 1 FROM repos), ?)), ?) ON CONFLICT(path) DO UPDATE SET name = excluded.name, last_opened_at = excluded.last_opened_at, remote = 1").bind(path).bind(name).bind(clock).bind(clock).bind(clock).execute(executor).await?;
    Ok(())
}

pub(crate) async fn load_repos(pool: &SqlitePool) -> Result<Vec<Repo>, CommandError> {
    let rows = sqlx::query(
        "SELECT path, name, pinned_at FROM repos ORDER BY last_opened_at DESC, created_at DESC, path ASC",
    )
    .fetch_all(pool)
    .await?;
    rows.into_iter()
        .map(|row| {
            Ok(Repo {
                path: row.try_get("path")?,
                name: row.try_get("name")?,
                worktrees: Vec::new(),
                pinned_at: row.try_get("pinned_at")?,
            })
        })
        .collect::<Result<_, sqlx::Error>>()
        .map_err(Into::into)
}

// The MCP face's repo rows: the full stored row (path, name, timestamps,
// pin), not the UI's Repo shape.
#[derive(Debug, Serialize)]
pub struct RepoRow {
    pub path: String,
    pub name: String,
    pub created_at: i64,
    pub last_opened_at: i64,
    pub pinned_at: Option<i64>,
}

pub(crate) async fn list_repo_rows_in_pool(pool: &SqlitePool) -> Result<Vec<RepoRow>, CommandError> {
    let rows = sqlx::query(
        "SELECT path, name, created_at, last_opened_at, pinned_at FROM repos \
         ORDER BY last_opened_at DESC, created_at DESC, path ASC",
    )
    .fetch_all(pool)
    .await?;
    rows.into_iter()
        .map(|row| {
            Ok(RepoRow {
                path: row.try_get("path")?,
                name: row.try_get("name")?,
                created_at: row.try_get("created_at")?,
                last_opened_at: row.try_get("last_opened_at")?,
                pinned_at: row.try_get("pinned_at")?,
            })
        })
        .collect::<Result<_, sqlx::Error>>()
        .map_err(Into::into)
}

// Atomically carry one repository row and every repo-scoped table from
// `old_path` onto `new_path`, preserving any existing pin and re-parenting
// colliding review comments/submissions before removing `old_path`.
// `normalize_local_worktrees` strips Windows verbatim `\\?\` prefixes on
// local worktree keys; remote rows pass `false` so POSIX strings stay exact.
async fn rekey_review_row(
    conn: &mut sqlx::SqliteConnection,
    review_id: i64,
    new_repo_path: &str,
    base_sha: &str,
    new_target_key: &str,
    target_kind: &str,
) -> Result<(), sqlx::Error> {
    let existing_id: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM reviews \
         WHERE repo_path = ?1 AND base_sha = ?2 AND target_key = ?3 AND target_kind = ?4",
    )
    .bind(new_repo_path)
    .bind(base_sha)
    .bind(new_target_key)
    .bind(target_kind)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(existing_id) = existing_id.filter(|id| *id != review_id) {
        sqlx::query("UPDATE submissions SET review_id = ?1 WHERE review_id = ?2")
            .bind(existing_id)
            .bind(review_id)
            .execute(&mut *conn)
            .await?;
        sqlx::query("UPDATE comments SET review_id = ?1 WHERE review_id = ?2")
            .bind(existing_id)
            .bind(review_id)
            .execute(&mut *conn)
            .await?;
        sqlx::query("DELETE FROM reviews WHERE id = ?")
            .bind(review_id)
            .execute(&mut *conn)
            .await?;
    } else {
        sqlx::query("UPDATE reviews SET repo_path = ?1, target_key = ?2 WHERE id = ?3")
            .bind(new_repo_path)
            .bind(new_target_key)
            .bind(review_id)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

async fn carry_repo_row(
    conn: &mut sqlx::SqliteConnection,
    old_path: &str,
    new_path: &str,
    normalize_local_worktrees: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT OR IGNORE INTO repos (path, name, remote, last_opened_at, created_at, pinned_at) \
         SELECT ?1, name, remote, last_opened_at, created_at, pinned_at FROM repos WHERE path = ?2",
    )
    .bind(new_path)
    .bind(old_path)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE repos \
         SET pinned_at = COALESCE(pinned_at, (SELECT pinned_at FROM repos WHERE path = ?2)) \
         WHERE path = ?1",
    )
    .bind(new_path)
    .bind(old_path)
    .execute(&mut *conn)
    .await?;
    crate::cache::carry_repo_path(&mut *conn, old_path, new_path).await?;
    crate::retrospection::carry_repo_path(
        &mut *conn,
        old_path,
        new_path,
        normalize_local_worktrees,
    )
    .await?;

    let reviews: Vec<(i64, String, String, String)> = sqlx::query_as(
        "SELECT id, base_sha, target_key, target_kind FROM reviews WHERE repo_path = ?",
    )
    .bind(old_path)
    .fetch_all(&mut *conn)
    .await?;
    for (review_id, base_sha, target_key, target_kind) in reviews {
        let new_target_key = if normalize_local_worktrees && target_kind == "worktree" {
            plain_path(Path::new(&target_key))
                .to_string_lossy()
                .into_owned()
        } else {
            target_key
        };
        rekey_review_row(
            &mut *conn,
            review_id,
            new_path,
            &base_sha,
            &new_target_key,
            &target_kind,
        )
        .await?;
    }

    let requests: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT id, target_key, target_kind FROM review_requests WHERE repo_path = ?",
    )
    .bind(old_path)
    .fetch_all(&mut *conn)
    .await?;
    for (request_id, target_key, target_kind) in requests {
        let new_target_key = if normalize_local_worktrees && target_kind == "worktree" {
            plain_path(Path::new(&target_key))
                .to_string_lossy()
                .into_owned()
        } else {
            target_key
        };
        sqlx::query("UPDATE review_requests SET repo_path = ?1, target_key = ?2 WHERE id = ?3")
            .bind(new_path)
            .bind(&new_target_key)
            .bind(request_id)
            .execute(&mut *conn)
            .await?;
    }

    sqlx::query(
        "INSERT OR IGNORE INTO repo_default_base (repo_path, branch) \
         SELECT ?1, branch FROM repo_default_base WHERE repo_path = ?2",
    )
    .bind(new_path)
    .bind(old_path)
    .execute(&mut *conn)
    .await?;
    sqlx::query("DELETE FROM repo_default_base WHERE repo_path = ?")
        .bind(old_path)
        .execute(&mut *conn)
        .await?;

    let events: Vec<(i64, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT id, target_key, target_kind FROM events WHERE repo_path = ?",
    )
    .bind(old_path)
    .fetch_all(&mut *conn)
    .await?;
    for (event_id, target_key, target_kind) in events {
        let new_target_key = if normalize_local_worktrees {
            match (target_kind.as_deref(), target_key) {
                (Some("worktree"), Some(key)) => {
                    Some(plain_path(Path::new(&key)).to_string_lossy().into_owned())
                }
                (_, other) => other,
            }
        } else {
            target_key
        };
        sqlx::query("UPDATE events SET repo_path = ?1, target_key = ?2 WHERE id = ?3")
            .bind(new_path)
            .bind(new_target_key)
            .bind(event_id)
            .execute(&mut *conn)
            .await?;
    }

    sqlx::query("DELETE FROM repos WHERE path = ?")
        .bind(old_path)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

// Older versions stored Windows verbatim paths (\\?\C:\...) on open; move
// them to plain paths atomically so every repo-scoped table survives and
// the UI shows what the user selected. A plain-path row wins if both forms
// already exist, with colliding review submissions and comments re-parented
// onto it. Remote rows are never touched: their POSIX identity strings must
// survive byte-for-byte.
pub(crate) async fn normalize_stored_paths(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let paths: Vec<String> = sqlx::query_scalar("SELECT path FROM repos WHERE remote = 0")
        .fetch_all(&mut *tx)
        .await?;
    for path in paths {
        let simplified = plain_path(Path::new(&path));
        let Some(simplified) = simplified.to_str() else {
            continue;
        };
        if simplified == path {
            continue;
        }
        carry_repo_row(&mut tx, &path, simplified, true).await?;
    }
    crate::retrospection::normalize_worktree_keys(&mut tx).await?;
    let verbatim_requests: Vec<(i64, String)> = sqlx::query_as(
        r"SELECT id, target_key FROM review_requests
          WHERE target_kind = 'worktree'
            AND repo_path IN (SELECT path FROM repos WHERE remote = 0)
            AND target_key LIKE '\\?\%'",
    )
    .fetch_all(&mut *tx)
    .await?;
    for (request_id, target_key) in verbatim_requests {
        let normalized = plain_path(Path::new(&target_key))
            .to_string_lossy()
            .into_owned();
        if normalized != target_key {
            sqlx::query("UPDATE review_requests SET target_key = ?1 WHERE id = ?2")
                .bind(&normalized)
                .bind(request_id)
                .execute(&mut *tx)
                .await?;
        }
    }
    let verbatim_reviews: Vec<(i64, String, String, String)> = sqlx::query_as(
        r"SELECT id, repo_path, base_sha, target_key FROM reviews
          WHERE target_kind = 'worktree'
            AND repo_path IN (SELECT path FROM repos WHERE remote = 0)
            AND target_key LIKE '\\?\%'",
    )
    .fetch_all(&mut *tx)
    .await?;
    for (review_id, repo_path, base_sha, target_key) in verbatim_reviews {
        let normalized = plain_path(Path::new(&target_key))
            .to_string_lossy()
            .into_owned();
        if normalized != target_key {
            rekey_review_row(&mut tx, review_id, &repo_path, &base_sha, &normalized, "worktree")
                .await?;
        }
    }
    let verbatim_events: Vec<(i64, String)> = sqlx::query_as(
        r"SELECT id, target_key FROM events
          WHERE target_kind = 'worktree'
            AND repo_path IN (SELECT path FROM repos WHERE remote = 0)
            AND target_key LIKE '\\?\%'",
    )
    .fetch_all(&mut *tx)
    .await?;
    for (event_id, target_key) in verbatim_events {
        let normalized = plain_path(Path::new(&target_key))
            .to_string_lossy()
            .into_owned();
        if normalized != target_key {
            sqlx::query("UPDATE events SET target_key = ?1 WHERE id = ?2")
                .bind(&normalized)
                .bind(event_id)
                .execute(&mut *tx)
                .await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

// Registry-only removal: the row delete cascades to repo-scoped cache and
// retrospection tables; nothing on disk is touched. Unknown paths are
// already gone, so removal is idempotent.
pub(crate) async fn remove_repo_in_pool(pool: &SqlitePool, path: &str) -> Result<(), CommandError> {
    sqlx::query("DELETE FROM repos WHERE path = ?")
        .bind(path)
        .execute(pool)
        .await?;
    Ok(())
}

pub(crate) async fn open_repo_path_as(
    path: &str,
    pool: &SqlitePool,
    actor_kind: &'static str,
    actor_name: &str,
) -> Result<Repo, CommandError> {
    let canonical = canonical_path(path)?;
    ensure_work_tree(&canonical).await?;
    let path = canonical.to_str().ok_or_else(|| {
        CommandError::new("invalid_path", "The selected path is not valid UTF-8.")
    })?;
    let name = canonical
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| {
            CommandError::new("invalid_path", "The selected folder has no valid name.")
        })?;
    // Only a genuinely new registry row narrates: re-opening an existing
    // repository refreshes it in place, and no add happened. BEGIN IMMEDIATE
    // keeps the existence check, upsert, and REPO_ADDED event atomic.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let existing: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM repos WHERE path = ?")
        .bind(path)
        .fetch_one(&mut *tx)
        .await?;
    upsert_repo(&mut *tx, path, name, now_millis()).await?;
    if existing == 0 {
        events::record_event(
            &mut *tx,
            events::NewEvent {
                repo_path: path.to_string(),
                kind: events::REPO_ADDED,
                base_sha: None,
                target_key: None,
                target_kind: None,
                request_id: None,
                comment_id: None,
                actor_kind,
                actor_name: actor_name.to_string(),
                summary: "repo added".to_string(),
            },
        )
        .await?;
    }
    let pinned_at =
        sqlx::query_scalar::<_, Option<i64>>("SELECT pinned_at FROM repos WHERE path = ?")
            .bind(path)
            .fetch_one(&mut *tx)
            .await?;
    tx.commit().await?;
    Ok(Repo {
        path: path.into(),
        name: name.into(),
        worktrees: Vec::new(),
        pinned_at,
    })
}

#[cfg(test)]
pub(crate) async fn open_repo_path(path: &str, pool: &SqlitePool) -> Result<Repo, CommandError> {
    open_repo_path_as(path, pool, events::ACTOR_HUMAN, "you").await
}

// The remote open: identity normalization and host-side work-tree resolution
// replace the local canonicalize-and-probe. The resolved canonical identity
// string is stored as the path (POSIX, never canonicalized locally) with the
// remote marker set; narration and pin handling mirror the local open exactly.
pub(crate) async fn open_remote_repo_path(
    pool: &SqlitePool,
    target: &RemoteTarget,
    actor_kind: &'static str,
    actor_name: &str,
) -> Result<Repo, CommandError> {
    open_remote_repo_path_with(
        &crate::git::process_spawner(),
        pool,
        target,
        actor_kind,
        actor_name,
    )
    .await
}

pub(crate) async fn open_remote_repo_path_with(
    spawner: &crate::git::Spawner,
    pool: &SqlitePool,
    target: &RemoteTarget,
    actor_kind: &'static str,
    actor_name: &str,
) -> Result<Repo, CommandError> {
    let requested_identity = target.identity();
    let resolved_path = crate::git::resolve_work_tree_with(spawner, target).await?;
    let mut canonical = target.clone();
    canonical.path = resolved_path;
    let identity = canonical.identity();
    let name = canonical.name();
    // Only a genuinely new registry row narrates: re-opening an existing
    // repository (or carrying a legacy relative/symlinked identity) refreshes
    // it in place, and no add happened.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let existing: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM repos WHERE path = ?")
        .bind(&identity)
        .fetch_one(&mut *tx)
        .await?;
    let carried_legacy = if requested_identity != identity {
        let legacy_exists: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM repos WHERE path = ?")
            .bind(&requested_identity)
            .fetch_one(&mut *tx)
            .await?;
        if legacy_exists > 0 {
            carry_repo_row(&mut tx, &requested_identity, &identity, false).await?;
            true
        } else {
            false
        }
    } else {
        false
    };
    upsert_remote_repo(&mut *tx, &identity, name, now_millis()).await?;
    if existing == 0 && !carried_legacy {
        events::record_event(
            &mut *tx,
            events::NewEvent {
                repo_path: identity.clone(),
                kind: events::REPO_ADDED,
                base_sha: None,
                target_key: None,
                target_kind: None,
                request_id: None,
                comment_id: None,
                actor_kind,
                actor_name: actor_name.to_string(),
                summary: "repo added".to_string(),
            },
        )
        .await?;
    }
    let pinned_at =
        sqlx::query_scalar::<_, Option<i64>>("SELECT pinned_at FROM repos WHERE path = ?")
            .bind(&identity)
            .fetch_one(&mut *tx)
            .await?;
    tx.commit().await?;
    Ok(Repo {
        path: identity,
        name: name.into(),
        worktrees: Vec::new(),
        pinned_at,
    })
}

// Read failures fall back to the built-in order rather than failing the view.
pub(crate) async fn repo_default_base_in_pool(pool: &SqlitePool, path: &str) -> Option<String> {
    sqlx::query_scalar::<_, String>("SELECT branch FROM repo_default_base WHERE repo_path = ?")
        .bind(path)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
}

fn base_branch_ref(branch: &str) -> Result<String, CommandError> {
    if let Some(remote_branch) = branch.strip_prefix("refs/remotes/") {
        return match remote_branch.split_once('/') {
            Some((remote, name)) if !remote.is_empty() && !name.is_empty() && name != "HEAD" => {
                // The remote name is a slash-separated component, not the
                // whole ref, so validating the complete ref applies the
                // component rules to every segment while the terminal-dot
                // rule stays scoped to the ref as a whole (git accepts
                // `refs/remotes/origin./main`).
                crate::git::validate_branch_name(branch, "base branch")?;
                Ok(branch.to_string())
            }
            _ => Err(CommandError::new(
                "invalid_path",
                "A remote base must name a remote and a branch.",
            )),
        };
    }
    let name = branch.strip_prefix("refs/heads/").unwrap_or(branch);
    crate::git::validate_branch_name(name, "base branch")?;
    Ok(format!("refs/heads/{name}"))
}

pub(crate) async fn set_repo_default_base_in_pool(
    pool: &SqlitePool,
    path: &str,
    branch: Option<&str>,
) -> Result<(), CommandError> {
    match branch.map(str::trim).filter(|value| !value.is_empty()) {
        None => {
            sqlx::query("DELETE FROM repo_default_base WHERE repo_path = ?")
                .bind(path)
                .execute(pool)
                .await?;
        }
        Some(branch) => {
            let full = base_branch_ref(branch)?;
            let known: Option<i64> = sqlx::query_scalar("SELECT 1 FROM repos WHERE path = ?")
                .bind(path)
                .fetch_optional(pool)
                .await?;
            if known.is_none() {
                return Err(CommandError::new(
                    "persistence",
                    "The repository is not stored, so its base branch cannot be saved.",
                ));
            }
            sqlx::query("INSERT INTO repo_default_base (repo_path, branch) VALUES (?, ?) ON CONFLICT(repo_path) DO UPDATE SET branch = excluded.branch")
                .bind(path)
                .bind(full)
                .execute(pool)
                .await?;
        }
    }
    Ok(())
}

pub(crate) async fn set_repo_pinned_in_pool(
    pool: &SqlitePool,
    path: &str,
    pinned: bool,
) -> Result<Option<i64>, CommandError> {
    let pinned_at = pinned.then(now_millis);
    let result = sqlx::query("UPDATE repos SET pinned_at = ? WHERE path = ?")
        .bind(pinned_at)
        .bind(path)
        .execute(pool)
        .await?;
    if result.rows_affected() == 0 {
        return Err(CommandError::new(
            "persistence",
            "The repository is not stored and cannot be pinned.",
        ));
    }
    Ok(pinned_at)
}

// Missing or unparseable rows fall back to defaults; partial or corrupt
// storage never fails the read.
pub(crate) async fn get_settings_in_pool(pool: &SqlitePool) -> Result<Settings, CommandError> {
    let rows = sqlx::query("SELECT key, value FROM settings")
        .fetch_all(pool)
        .await?;
    let mut settings = Settings::default();
    for row in rows {
        let key: String = row.try_get("key")?;
        let value: String = row.try_get("value")?;
        match key.as_str() {
            "theme" => {
                if let Some(theme) = Theme::from_value(&value) {
                    settings.theme = theme;
                }
            }
            "diff_layout" => {
                if let Some(diff_layout) = DiffLayout::from_value(&value) {
                    settings.diff_layout = diff_layout;
                }
            }
            "whitespace_visible" => {
                if let Some(flag) = settings_bool_from_value(&value) {
                    settings.whitespace_visible = flag;
                }
            }
            "line_wrap" => {
                if let Some(flag) = settings_bool_from_value(&value) {
                    settings.line_wrap = flag;
                }
            }
            "syntax_visible" => {
                if let Some(flag) = settings_bool_from_value(&value) {
                    settings.syntax_visible = flag;
                }
            }
            "inline_comments_visible" => {
                if let Some(flag) = settings_bool_from_value(&value) {
                    settings.inline_comments_visible = flag;
                }
            }
            "files_pane_visible" => {
                if let Some(flag) = settings_bool_from_value(&value) {
                    settings.files_pane_visible = flag;
                }
            }
            "comments_pane_visible" => {
                if let Some(flag) = settings_bool_from_value(&value) {
                    settings.comments_pane_visible = flag;
                }
            }
            "comments_pane_width" => {
                if let Ok(width) = value.parse::<u32>() {
                    settings.comments_pane_width = clamp_pane_width(width);
                }
            }
            "canvas_pane_width" => {
                if let Ok(width) = value.parse::<u32>() {
                    settings.canvas_pane_width = clamp_pane_width(width);
                }
            }
            "files_pane_width" => {
                if let Ok(width) = value.parse::<u32>() {
                    settings.files_pane_width = clamp_pane_width(width);
                }
            }
            "changed_files_view" => {
                if let Some(view) = ChangedFilesView::from_value(&value) {
                    settings.changed_files_view = view;
                }
            }
            "zoom" => {
                if let Ok(zoom) = value.parse::<f64>() {
                    settings.zoom = clamp_zoom(zoom);
                }
            }
            "text_scale" => {
                if let Ok(scale) = value.parse::<f64>() {
                    settings.text_scale = clamp_text_scale(scale);
                }
            }
            "reading_pane_scale" => {
                if let Ok(scale) = value.parse::<f64>() {
                    settings.reading_pane_scale = clamp_text_scale(scale);
                }
            }
            "mcp_enabled" => {
                if let Some(flag) = settings_bool_from_value(&value) {
                    settings.mcp_enabled = flag;
                }
            }
            "notifications_enabled" => {
                if let Some(flag) = settings_bool_from_value(&value) {
                    settings.notifications_enabled = flag;
                }
            }
            "mcp_listen_address" => {
                if !value.trim().is_empty() {
                    settings.mcp_listen_address = value;
                }
            }
            "mcp_port" => {
                if let Ok(port) = value.parse::<u16>() {
                    settings.mcp_port = port;
                }
            }
            "activity_seen_id" => {
                if let Ok(seen) = value.parse::<i64>() {
                    settings.activity_seen_id = seen.max(0);
                }
            }
            "skill_prompt_key" => {
                settings.skill_prompt_key = value;
            }
            _ => {}
        }
    }
    Ok(settings)
}

pub(crate) async fn set_settings_in_pool(
    pool: &SqlitePool,
    settings: &Settings,
) -> Result<Settings, CommandError> {
    let zoom = clamp_zoom(settings.zoom);
    let text_scale = clamp_text_scale(settings.text_scale);
    let reading_pane_scale = clamp_text_scale(settings.reading_pane_scale);
    let values = [
        ("theme", settings.theme.as_value().to_string()),
        ("diff_layout", settings.diff_layout.as_value().to_string()),
        (
            "whitespace_visible",
            settings_bool_value(settings.whitespace_visible).to_string(),
        ),
        ("line_wrap", settings_bool_value(settings.line_wrap).to_string()),
        (
            "syntax_visible",
            settings_bool_value(settings.syntax_visible).to_string(),
        ),
        (
            "inline_comments_visible",
            settings_bool_value(settings.inline_comments_visible).to_string(),
        ),
        (
            "files_pane_visible",
            settings_bool_value(settings.files_pane_visible).to_string(),
        ),
        (
            "comments_pane_visible",
            settings_bool_value(settings.comments_pane_visible).to_string(),
        ),
        ("comments_pane_width", settings.comments_pane_width.to_string()),
        ("canvas_pane_width", settings.canvas_pane_width.to_string()),
        ("files_pane_width", settings.files_pane_width.to_string()),
        (
            "changed_files_view",
            settings.changed_files_view.as_value().to_string(),
        ),
        ("zoom", zoom.to_string()),
        ("text_scale", text_scale.to_string()),
        ("reading_pane_scale", reading_pane_scale.to_string()),
        (
            "mcp_enabled",
            settings_bool_value(settings.mcp_enabled).to_string(),
        ),
        (
            "notifications_enabled",
            settings_bool_value(settings.notifications_enabled).to_string(),
        ),
        ("mcp_listen_address", settings.mcp_listen_address.clone()),
        ("mcp_port", settings.mcp_port.to_string()),
        // activity_seen_id is intentionally absent: the bulk save's payload
        // may carry a stale watermark, and only mark_activity_seen writes it.
        // skill_prompt_key is absent for the same reason; set_skill_prompt
        // is its sole writer.
    ];
    let mut transaction = pool.begin().await?;
    for (key, value) in values {
        sqlx::query(
            "INSERT INTO settings (key, value) VALUES (?, ?) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(key)
        .bind(value)
        .execute(&mut *transaction)
        .await?;
    }
    transaction.commit().await?;
    let mut persisted = settings.clone();
    persisted.zoom = zoom;
    persisted.text_scale = text_scale;
    persisted.reading_pane_scale = reading_pane_scale;
    Ok(persisted)
}

// Advances the Activity watermark to the current event cursor in one
// settings write and returns it (0 when the log is empty). The sole write
// path for activity_seen_id, so Mark all seen can never be clobbered by an
// unrelated settings save.
pub(crate) async fn mark_activity_seen_in_pool(pool: &SqlitePool) -> Result<i64, CommandError> {
    let max_id: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) FROM events")
        .fetch_one(pool)
        .await?;
    sqlx::query(
        "INSERT INTO settings (key, value) VALUES ('activity_seen_id', ?) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(max_id.to_string())
    .execute(pool)
    .await?;
    Ok(max_id)
}

// Records the dismissed state of the skill-install prompt (the detected
// targets' path:status key at dismiss time) in one settings write. The
// sole write path for skill_prompt_key, so an unrelated settings save can
// never resurrect a dismissed prompt or clobber a fresh one.
pub(crate) async fn set_skill_prompt_key_in_pool(
    pool: &SqlitePool,
    key: &str,
) -> Result<(), CommandError> {
    sqlx::query(
        "INSERT INTO settings (key, value) VALUES ('skill_prompt_key', ?) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(key)
    .execute(pool)
    .await?;
    Ok(())
}

// Desktop-client rows for the server tier: one row per configured server
// connection (URL plus the account's bearer token, stored as sent under
// the same local trust model as the rest of the store) and one row per
// project added from that server by its host path. Server-backed review
// state stays server-side; these rows only record what the webview needs
// to reach the server and group the project tree.
#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct ServerConnection {
    pub id: i64,
    pub url: String,
    pub label: Option<String>,
    pub token: String,
    pub created_at: i64,
    pub projects: Vec<ServerProject>,
}

#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct ServerProject {
    pub id: i64,
    pub connection_id: i64,
    pub repo_path: String,
    pub pinned: bool,
    pub created_at: i64,
}

// The webview fetches `<url>/api/<command>`, so the stored value must name
// a scheme and host up front; anything else is refused, and trailing
// slashes are stripped so the joined path stays a single `/api/` segment.
fn normalized_connection_url(url: &str) -> Result<String, CommandError> {
    let invalid = || {
        CommandError::new(
            "invalid_connection",
            "Enter an http:// or https:// URL with a host name.",
        )
    };
    let trimmed = url.trim();
    let (scheme, rest) = trimmed.split_once("://").ok_or_else(invalid)?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err(invalid());
    }
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    if host.is_empty() {
        return Err(invalid());
    }
    Ok(trimmed.trim_end_matches('/').to_string())
}

fn server_project_from_row(row: &sqlx::sqlite::SqliteRow) -> Result<ServerProject, sqlx::Error> {
    Ok(ServerProject {
        id: row.try_get("id")?,
        connection_id: row.try_get("connection_id")?,
        repo_path: row.try_get("repo_path")?,
        pinned: row.try_get::<i64, _>("pinned")? != 0,
        created_at: row.try_get("created_at")?,
    })
}

async fn connection_projects(
    pool: &SqlitePool,
    connection_id: i64,
) -> Result<Vec<ServerProject>, CommandError> {
    let rows = sqlx::query(
        "SELECT id, connection_id, repo_path, pinned, created_at FROM server_projects \
         WHERE connection_id = ? ORDER BY created_at ASC, id ASC",
    )
    .bind(connection_id)
    .fetch_all(pool)
    .await?;
    rows.iter()
        .map(server_project_from_row)
        .collect::<Result<_, _>>()
        .map_err(Into::into)
}

pub(crate) async fn list_server_connections_in_pool(
    pool: &SqlitePool,
) -> Result<Vec<ServerConnection>, CommandError> {
    let rows = sqlx::query(
        "SELECT id, url, label, token, created_at FROM server_connections \
         ORDER BY created_at ASC, id ASC",
    )
    .fetch_all(pool)
    .await?;
    let mut connections = Vec::with_capacity(rows.len());
    for row in rows.iter() {
        let id: i64 = row.try_get("id")?;
        connections.push(ServerConnection {
            id,
            url: row.try_get("url")?,
            label: row.try_get("label")?,
            token: row.try_get("token")?,
            created_at: row.try_get("created_at")?,
            projects: connection_projects(pool, id).await?,
        });
    }
    Ok(connections)
}

// Insert for a fresh connection, full row update for an existing one: an
// edited URL or rotated token keeps the row (and its projects) in place.
pub(crate) async fn save_server_connection_in_pool(
    pool: &SqlitePool,
    id: Option<i64>,
    url: &str,
    label: Option<&str>,
    token: &str,
) -> Result<ServerConnection, CommandError> {
    let url = normalized_connection_url(url)?;
    let token = token.trim();
    if token.is_empty() {
        return Err(CommandError::new(
            "invalid_connection",
            "Paste the token the server issued for your account.",
        ));
    }
    let label = label.map(str::trim).filter(|value| !value.is_empty());
    let saved = match id {
        Some(id) => {
            let result =
                sqlx::query("UPDATE server_connections SET url = ?, label = ?, token = ? WHERE id = ?")
                    .bind(&url)
                    .bind(label)
                    .bind(token)
                    .bind(id)
                    .execute(pool)
                    .await?;
            if result.rows_affected() == 0 {
                return Err(CommandError::new(
                    "persistence",
                    "That connection no longer exists.",
                ));
            }
            id
        }
        None => sqlx::query(
            "INSERT INTO server_connections (url, label, token, created_at) VALUES (?, ?, ?, ?)",
        )
        .bind(&url)
        .bind(label)
        .bind(token)
        .bind(now_millis())
        .execute(pool)
        .await?
        .last_insert_rowid(),
    };
    let row = sqlx::query("SELECT id, url, label, token, created_at FROM server_connections WHERE id = ?")
        .bind(saved)
        .fetch_one(pool)
        .await?;
    Ok(ServerConnection {
        id: row.try_get("id")?,
        url: row.try_get("url")?,
        label: row.try_get("label")?,
        token: row.try_get("token")?,
        created_at: row.try_get("created_at")?,
        projects: connection_projects(pool, saved).await?,
    })
}

// Registry-only removal: the row delete cascades the connection's project
// references; the server's own store is never touched. Unknown ids are
// already gone, so removal is idempotent.
pub(crate) async fn delete_server_connection_in_pool(
    pool: &SqlitePool,
    id: i64,
) -> Result<(), CommandError> {
    sqlx::query("DELETE FROM server_connections WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

pub(crate) async fn add_server_project_in_pool(
    pool: &SqlitePool,
    connection_id: i64,
    repo_path: &str,
) -> Result<ServerProject, CommandError> {
    let repo_path = repo_path.trim();
    if repo_path.is_empty() {
        return Err(CommandError::new(
            "invalid_project",
            "Enter the project's path on the server host.",
        ));
    }
    let known: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM server_connections WHERE id = ?")
            .bind(connection_id)
            .fetch_one(pool)
            .await?;
    if known == 0 {
        return Err(CommandError::new(
            "invalid_project",
            "That connection no longer exists.",
        ));
    }
    let duplicate: Option<i64> =
        sqlx::query_scalar("SELECT id FROM server_projects WHERE connection_id = ? AND repo_path = ?")
            .bind(connection_id)
            .bind(repo_path)
            .fetch_optional(pool)
            .await?;
    if duplicate.is_some() {
        return Err(CommandError::new(
            "project_exists",
            "That project is already in this server group.",
        ));
    }
    let created_at = now_millis();
    let id = sqlx::query(
        "INSERT INTO server_projects (connection_id, repo_path, pinned, created_at) VALUES (?, ?, 0, ?)",
    )
    .bind(connection_id)
    .bind(repo_path)
    .bind(created_at)
    .execute(pool)
    .await?
    .last_insert_rowid();
    Ok(ServerProject {
        id,
        connection_id,
        repo_path: repo_path.to_string(),
        pinned: false,
        created_at,
    })
}

pub(crate) async fn remove_server_project_in_pool(
    pool: &SqlitePool,
    id: i64,
) -> Result<(), CommandError> {
    sqlx::query("DELETE FROM server_projects WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

pub(crate) async fn set_server_project_pinned_in_pool(
    pool: &SqlitePool,
    id: i64,
    pinned: bool,
) -> Result<(), CommandError> {
    let result = sqlx::query("UPDATE server_projects SET pinned = ? WHERE id = ?")
        .bind(pinned)
        .bind(id)
        .execute(pool)
        .await?;
    if result.rows_affected() == 0 {
        return Err(CommandError::new(
            "persistence",
            "The project is not stored and cannot be pinned.",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{test_path, test_pool, test_repo};

    #[tokio::test]
    async fn upsert_is_monotonic_and_preserves_creation() {
        let pool = test_pool().await;
        upsert_repo(&pool, "/a", "a", 100).await.unwrap();
        upsert_repo(&pool, "/b", "b", 99).await.unwrap();
        let created: i64 = sqlx::query_scalar("SELECT created_at FROM repos WHERE path = '/a'")
            .fetch_one(&pool)
            .await
            .unwrap();
        upsert_repo(&pool, "/a", "new", 1).await.unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM repos WHERE path = '/a'")
                .fetch_one(&pool)
                .await
                .unwrap(),
            1
        );
        let row =
            sqlx::query("SELECT name, last_opened_at, created_at FROM repos WHERE path = '/a'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row.get::<String, _>("name"), "new");
        assert_eq!(row.get::<i64, _>("last_opened_at"), 102);
        assert_eq!(row.get::<i64, _>("created_at"), created);

        sqlx::query("INSERT INTO repos (path, name, last_opened_at, created_at) VALUES ('/d', 'd', 50, 40), ('/c', 'c', 50, 40), ('/e', 'e', 50, 41)")
            .execute(&pool)
            .await
            .unwrap();
        let paths: Vec<_> = load_repos(&pool)
            .await
            .unwrap()
            .into_iter()
            .map(|repo| repo.path)
            .collect();
        assert_eq!(paths, ["/a", "/b", "/e", "/c", "/d"]);
    }

    #[tokio::test]
    async fn invalid_repositories_are_not_persisted() {
        let pool = test_pool().await;
        let non_git = test_path("non-git");
        std::fs::create_dir(&non_git).unwrap();
        let missing = test_path("missing");

        let non_git_error = open_repo_path(non_git.to_str().unwrap(), &pool)
            .await
            .unwrap_err();
        let missing_error = open_repo_path(missing.to_str().unwrap(), &pool)
            .await
            .unwrap_err();

        assert_eq!(non_git_error.code, "not_git_repository");
        assert_eq!(missing_error.code, "invalid_path");
        assert!(load_repos(&pool).await.unwrap().is_empty());
        std::fs::remove_dir(non_git).unwrap();
    }

    #[tokio::test]
    async fn repo_pins_set_clear_and_load() {
        let pool = test_pool().await;
        upsert_repo(&pool, "/pinned", "pinned", 100).await.unwrap();
        let pinned = set_repo_pinned_in_pool(&pool, "/pinned", true).await.unwrap();
        assert!(pinned.is_some());
        assert_eq!(load_repos(&pool).await.unwrap()[0].pinned_at, pinned);
        assert_eq!(set_repo_pinned_in_pool(&pool, "/pinned", false).await.unwrap(), None);
        assert_eq!(load_repos(&pool).await.unwrap()[0].pinned_at, None);
    }

    #[tokio::test]
    async fn repo_default_base_set_replace_and_clear() {
        let pool = test_pool().await;
        upsert_repo(&pool, "/based", "based", 100).await.unwrap();
        assert_eq!(repo_default_base_in_pool(&pool, "/based").await, None);
        set_repo_default_base_in_pool(&pool, "/based", Some("develop")).await.unwrap();
        let stored = repo_default_base_in_pool(&pool, "/based").await;
        assert_eq!(stored.as_deref(), Some("refs/heads/develop"));
        for branch in ["refs/heads/release/4.1", "refs/remotes/origin/release/4.1"] {
            set_repo_default_base_in_pool(&pool, "/based", Some(branch)).await.unwrap();
            let stored = repo_default_base_in_pool(&pool, "/based").await;
            assert_eq!(stored.as_deref(), Some(branch));
        }
        set_repo_default_base_in_pool(&pool, "/based", Some("  ")).await.unwrap();
        assert_eq!(repo_default_base_in_pool(&pool, "/based").await, None);
        set_repo_default_base_in_pool(&pool, "/based", Some("develop")).await.unwrap();
        set_repo_default_base_in_pool(&pool, "/based", None).await.unwrap();
        assert_eq!(repo_default_base_in_pool(&pool, "/based").await, None);
    }

    #[test]
    fn base_branch_ref_scopes_the_terminal_dot_to_the_whole_ref() {
        // A remote whose name carries a trailing dot names a git-legal ref:
        // the terminal-dot rule binds the ref as a whole, not a component.
        assert_eq!(
            base_branch_ref("refs/remotes/origin./main").unwrap(),
            "refs/remotes/origin./main"
        );
        assert_eq!(
            base_branch_ref("refs/remotes/team/origin/main").unwrap(),
            "refs/remotes/team/origin/main"
        );
        // The dash guard only covers option-shaped positionals, so a
        // dash-leading remote component inside a full ref stays legal.
        assert!(base_branch_ref("refs/remotes/-origin/develop").is_ok());
        assert!(base_branch_ref("refs/heads/foo.").is_err());
        assert!(base_branch_ref("refs/remotes/origin/HEAD").is_err());
        assert!(base_branch_ref("refs/remotes//main").is_err());
    }

    #[tokio::test]
    async fn repo_default_base_rejects_unknown_repos_and_bad_refs() {
        let pool = test_pool().await;
        let missing = set_repo_default_base_in_pool(&pool, "/missing", Some("develop"))
            .await
            .unwrap_err();
        assert_eq!(missing.code, "persistence");
        upsert_repo(&pool, "/based", "based", 100).await.unwrap();
        for good in ["release/4.1", "v1.2", "feature+flag", "a@b"] {
            set_repo_default_base_in_pool(&pool, "/based", Some(good)).await.unwrap();
        }
        set_repo_default_base_in_pool(&pool, "/based", None).await.unwrap();
        for bad in [
            "-bad",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin",
            "refs/remotes/origin/release/v1.lock",
            "refs/remotes/orig~in/develop",
            "main..develop",
            "main^{",
            "release/.hidden",
            "release/v1.lock",
            "develop.",
            "main@{1}",
            "release//4.1",
            "a b",
        ] {
            assert!(set_repo_default_base_in_pool(&pool, "/based", Some(bad)).await.is_err(), "{bad}");
        }
        assert_eq!(repo_default_base_in_pool(&pool, "/based").await, None);
    }

    #[tokio::test]
    async fn removing_a_repo_drops_its_default_base() {
        let pool = test_pool().await;
        upsert_repo(&pool, "/based", "based", 100).await.unwrap();
        set_repo_default_base_in_pool(&pool, "/based", Some("develop")).await.unwrap();
        remove_repo_in_pool(&pool, "/based").await.unwrap();
        upsert_repo(&pool, "/based", "based", 200).await.unwrap();
        assert_eq!(repo_default_base_in_pool(&pool, "/based").await, None);
    }

    #[tokio::test]
    async fn pinning_unknown_repo_returns_persistence_error() {
        let pool = test_pool().await;
        let error = set_repo_pinned_in_pool(&pool, "/missing", true).await.unwrap_err();
        assert_eq!(error.code, "persistence");
    }

    #[tokio::test]
    async fn settings_default_when_table_is_empty() {
        let pool = test_pool().await;
        assert_eq!(
            get_settings_in_pool(&pool).await.unwrap(),
            Settings::default()
        );
    }

    #[tokio::test]
    async fn settings_round_trip_persists_all_fields() {
        let pool = test_pool().await;
        let settings = Settings {
            theme: Theme::Dark,
            diff_layout: DiffLayout::Split,
            whitespace_visible: true,
            line_wrap: true,
            syntax_visible: true,
            inline_comments_visible: false,
            files_pane_visible: false,
            comments_pane_visible: false,
            comments_pane_width: 420,
            canvas_pane_width: 700,
            files_pane_width: 310,
            changed_files_view: ChangedFilesView::List,
            zoom: 1.25,
            text_scale: 1.1,
            reading_pane_scale: 1.25,
            mcp_enabled: false,
            notifications_enabled: false,
            mcp_listen_address: "0.0.0.0".into(),
            mcp_port: 9899,
            ..Settings::default()
        };
        let persisted = set_settings_in_pool(&pool, &settings).await.unwrap();
        assert_eq!(persisted, settings);
        assert_eq!(get_settings_in_pool(&pool).await.unwrap(), settings);
    }

    #[tokio::test]
    async fn mark_activity_seen_survives_unrelated_settings_saves() {
        let pool = test_pool().await;
        // The watermark starts at the epoch (0): first-run activity reads as
        // new by design.
        assert_eq!(get_settings_in_pool(&pool).await.unwrap().activity_seen_id, 0);
        assert_eq!(mark_activity_seen_in_pool(&pool).await.unwrap(), 0);

        for _ in 0..3 {
            crate::events::record_event(
                &pool,
                crate::events::NewEvent {
                    repo_path: "/demo".into(),
                    kind: crate::events::COMMENT_POSTED,
                    base_sha: None,
                    target_key: None,
                    target_kind: None,
                    request_id: None,
                    comment_id: None,
                    actor_kind: crate::events::ACTOR_AGENT,
                    actor_name: "codex".into(),
                    summary: "s".into(),
                },
            )
            .await
            .unwrap();
        }
        // Three comment events seeded above (ids 1-3).
        let marked = mark_activity_seen_in_pool(&pool).await.unwrap();
        assert_eq!(marked, 3);
        assert_eq!(get_settings_in_pool(&pool).await.unwrap().activity_seen_id, 3);

        // A bulk settings save carrying a stale watermark payload must not
        // move the stored cursor: only mark_activity_seen writes it.
        let stale = Settings { activity_seen_id: 1, ..Settings::default() };
        set_settings_in_pool(&pool, &stale).await.unwrap();
        assert_eq!(get_settings_in_pool(&pool).await.unwrap().activity_seen_id, 3);

        // Marking again is idempotent while nothing new lands.
        assert_eq!(mark_activity_seen_in_pool(&pool).await.unwrap(), 3);
    }

    #[tokio::test]
    async fn out_of_range_zoom_is_clamped_on_write() {
        let pool = test_pool().await;
        let settings = Settings {
            zoom: 9.0,
            ..Settings::default()
        };
        let persisted = set_settings_in_pool(&pool, &settings).await.unwrap();
        assert_eq!(persisted.zoom, MAX_ZOOM);
        assert_eq!(get_settings_in_pool(&pool).await.unwrap().zoom, MAX_ZOOM);
    }

    #[tokio::test]
    async fn out_of_range_text_scales_are_clamped_on_write() {
        let pool = test_pool().await;
        let settings = Settings {
            text_scale: 9.0,
            reading_pane_scale: -3.0,
            ..Settings::default()
        };
        let persisted = set_settings_in_pool(&pool, &settings).await.unwrap();
        assert_eq!(persisted.text_scale, MAX_TEXT_SCALE);
        assert_eq!(persisted.reading_pane_scale, MIN_TEXT_SCALE);
        let loaded = get_settings_in_pool(&pool).await.unwrap();
        assert_eq!(loaded.text_scale, MAX_TEXT_SCALE);
        assert_eq!(loaded.reading_pane_scale, MIN_TEXT_SCALE);
    }

    #[tokio::test]
    async fn corrupt_settings_rows_fall_back_to_defaults() {
        let pool = test_pool().await;
        sqlx::query(
            "INSERT INTO settings (key, value) VALUES ('theme', 'neon'), ('diff_layout', 'fancy'), ('whitespace_visible', 'maybe'), ('line_wrap', 'sometimes'), ('changed_files_view', 'columns'), ('zoom', 'huge'), ('text_scale', 'huge'), ('reading_pane_scale', 'huge'), ('mcp_enabled', 'perhaps'), ('notifications_enabled', 'perhaps'), ('mcp_listen_address', ''), ('mcp_port', 'not-a-port')",
        )
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(
            get_settings_in_pool(&pool).await.unwrap(),
            Settings::default()
        );
    }

    #[tokio::test]
    async fn verbatim_repo_paths_are_rewritten_to_plain_paths() {
        let pool = test_pool().await;
        sqlx::query("INSERT INTO repos (path, name, last_opened_at, created_at, pinned_at) VALUES (?, 'demo', 50, 40, 7)")
            .bind(r"\\?\C:\repos\demo")
            .execute(&pool)
            .await
            .unwrap();
        normalize_stored_paths(&pool).await.unwrap();
        let row = sqlx::query("SELECT path, name, pinned_at FROM repos")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(row.get::<String, _>("path"), r"C:\repos\demo");
        assert_eq!(row.get::<String, _>("name"), "demo");
        assert_eq!(row.get::<Option<i64>, _>("pinned_at"), Some(7));
    }

    #[tokio::test]
    async fn unc_verbatim_repo_paths_keep_the_share_prefix() {
        let pool = test_pool().await;
        sqlx::query("INSERT INTO repos (path, name, last_opened_at, created_at, pinned_at) VALUES (?, 'share', 50, 40, NULL)")
            .bind(r"\\?\UNC\server\share\demo")
            .execute(&pool)
            .await
            .unwrap();
        normalize_stored_paths(&pool).await.unwrap();
        let path: String = sqlx::query_scalar("SELECT path FROM repos")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(path, r"\\server\share\demo");
    }

    #[tokio::test]
    async fn plain_rows_win_over_verbatim_duplicates() {
        let pool = test_pool().await;
        sqlx::query("INSERT INTO repos (path, name, last_opened_at, created_at) VALUES (?, 'demo', 51, 40)")
            .bind(r"C:\repos\demo")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO repos (path, name, last_opened_at, created_at) VALUES (?, 'demo', 50, 40)")
            .bind(r"\\?\C:\repos\demo")
            .execute(&pool)
            .await
            .unwrap();
        normalize_stored_paths(&pool).await.unwrap();
        let rows = load_repos(&pool).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].path, r"C:\repos\demo");
    }

    #[tokio::test]
    async fn remote_rows_are_marked_and_never_normalized() {
        let pool = test_pool().await;
        let target = crate::git::RemoteTarget::from_parts(
            Some("dev"),
            "host.example",
            Some(2200),
            "/srv/re po",
        )
        .unwrap();
        let identity = target.identity();
        upsert_remote_repo(&pool, &identity, target.name(), 50).await.unwrap();
        // Re-opening refreshes in place and stays remote.
        upsert_remote_repo(&pool, &identity, "renamed", 51).await.unwrap();

        normalize_stored_paths(&pool).await.unwrap();

        let row =
            sqlx::query("SELECT path, name, remote FROM repos WHERE path = ?")
                .bind(&identity)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row.get::<String, _>("name"), "renamed");
        assert_eq!(row.get::<i64, _>("remote"), 1);
        // Local rows keep the local marker.
        upsert_repo(&pool, r"\\?\C:\repos\demo", "demo", 40).await.unwrap();
        normalize_stored_paths(&pool).await.unwrap();
        let local: i64 =
            sqlx::query_scalar("SELECT remote FROM repos WHERE path = ?")
                .bind(r"C:\repos\demo")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(local, 0);
    }

    #[tokio::test]
    async fn normalization_carries_cached_pages_to_the_plain_path() {
        let pool = test_pool().await;
        let verbatim = r"\\?\C:\repos\demo";
        let plain = r"C:\repos\demo";
        sqlx::query("INSERT INTO repos (path, name, last_opened_at, created_at, pinned_at) VALUES (?, 'demo', 50, 40, 7)")
            .bind(verbatim)
            .execute(&pool)
            .await
            .unwrap();
        let start_sha = "a".repeat(40);
        let commits = [crate::git::CommitInfo {
            sha: start_sha.clone(),
            subject: "carried".into(),
            author: "A U Thor".into(),
            date: "2026-01-02T03:04:05+00:00".into(),
            refs: vec!["refs/heads/main".into(), "tag: refs/tags/v1".into()],
            parents: Vec::new(),
            default_base_ancestor: false,
        }];
        crate::cache::store_log_page(&pool, verbatim, &start_sha, "", 0, 1, &commits, false).await;

        normalize_stored_paths(&pool).await.unwrap();

        let cached = crate::cache::lookup_log_page(&pool, plain, &start_sha, "", 0, 1)
            .await
            .unwrap();
        assert!(!cached.has_more);
        assert!(cached.has_refs);
        assert_eq!(cached.commits[0].subject, "carried");
        assert_eq!(
            cached.commits[0].refs,
            ["refs/heads/main", "tag: refs/tags/v1"]
        );
        assert!(
            crate::cache::lookup_log_page(&pool, verbatim, &start_sha, "", 0, 1)
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn normalization_carries_retrospected_surfaces_to_the_plain_path() {
        let pool = test_pool().await;
        let verbatim = r"\\?\C:\repos\demo";
        let plain = r"C:\repos\demo";
        sqlx::query("INSERT INTO repos (path, name, last_opened_at, created_at, pinned_at) VALUES (?, 'demo', 50, 40, 7)")
            .bind(verbatim)
            .execute(&pool)
            .await
            .unwrap();
        crate::retrospection::record_surface_open(
            &pool,
            verbatim,
            "branch",
            "refs/heads/feature",
            "feature",
            "refs/heads/feature",
            &"a".repeat(40),
        )
        .await;
        sqlx::query(
            "UPDATE retrospected_surfaces SET pinned_at = 7, origin = 'pin' \
             WHERE repo_path = ? AND identity_key = 'refs/heads/feature'",
        )
        .bind(verbatim)
        .execute(&pool)
        .await
        .unwrap();

        normalize_stored_paths(&pool).await.unwrap();

        let rows: Vec<(String, Option<i64>, String)> =
            sqlx::query_as("SELECT repo_path, pinned_at, origin FROM retrospected_surfaces")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(rows, [(plain.to_string(), Some(7), "pin".to_string())]);
    }

    #[tokio::test]
    async fn normalization_carries_all_repo_scoped_tables_and_preserves_posix_backslashes() {
        let pool = test_pool().await;
        let verbatim = r"\\?\C:\demo";
        let plain = r"C:\demo";
        let posix_backslash = r"/tmp/a\b";

        sqlx::query(
            "INSERT INTO repos (path, name, last_opened_at, created_at, pinned_at) \
             VALUES (?, 'demo', 50, 40, 7), (?, 'demo', 60, 30, NULL), (?, 'posix', 70, 20, NULL)",
        )
        .bind(verbatim)
        .bind(plain)
        .bind(posix_backslash)
        .execute(&pool)
        .await
        .unwrap();

        let sha_unique = "a".repeat(40);
        let sha_collide = "b".repeat(40);
        let commits = [crate::git::CommitInfo {
            sha: sha_unique.clone(),
            subject: "carried".into(),
            author: "A U Thor".into(),
            date: "2026-01-02T03:04:05+00:00".into(),
            refs: Vec::new(),
            parents: Vec::new(),
            default_base_ancestor: false,
        }];
        crate::cache::store_log_page(&pool, verbatim, &sha_unique, "", 0, 1, &commits, false).await;
        crate::retrospection::record_surface_open(
            &pool,
            verbatim,
            "branch",
            "refs/heads/main",
            "main",
            "refs/heads/main",
            &sha_unique,
        )
        .await;

        // Unique verbatim review (worktree target_key) and colliding review
        // (already present under the plain path).
        let unique_review_id: i64 = sqlx::query_scalar(
            "INSERT INTO reviews (repo_path, base_sha, target_key, target_kind, created_at) \
             VALUES (?, ?, ?, 'worktree', 10) RETURNING id",
        )
        .bind(verbatim)
        .bind(&sha_unique)
        .bind(verbatim)
        .fetch_one(&pool)
        .await
        .unwrap();
        let colliding_verbatim_review_id: i64 = sqlx::query_scalar(
            "INSERT INTO reviews (repo_path, base_sha, target_key, target_kind, created_at) \
             VALUES (?, ?, ?, 'worktree', 11) RETURNING id",
        )
        .bind(verbatim)
        .bind(&sha_collide)
        .bind(verbatim)
        .fetch_one(&pool)
        .await
        .unwrap();
        let colliding_plain_review_id: i64 = sqlx::query_scalar(
            "INSERT INTO reviews (repo_path, base_sha, target_key, target_kind, created_at) \
             VALUES (?, ?, ?, 'worktree', 12) RETURNING id",
        )
        .bind(plain)
        .bind(&sha_collide)
        .bind(plain)
        .fetch_one(&pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO submissions (review_id, agent_name, agent_model, sections_json, created_at) \
             VALUES (?, 'a1', 'm1', '{}', 1), (?, 'a2', 'm2', '{}', 2), (?, 'a3', 'm3', '{}', 3)",
        )
        .bind(unique_review_id)
        .bind(colliding_verbatim_review_id)
        .bind(colliding_plain_review_id)
        .execute(&pool)
        .await
        .unwrap();
        let comment_unique: i64 = sqlx::query_scalar(
            "INSERT INTO comments (review_id, author_kind, author_name, body, created_at) \
             VALUES (?, 'human', 'you', 'unique note', 1) RETURNING id",
        )
        .bind(unique_review_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        let comment_colliding: i64 = sqlx::query_scalar(
            "INSERT INTO comments (review_id, author_kind, author_name, body, created_at) \
             VALUES (?, 'human', 'you', 'colliding verbatim note', 2) RETURNING id",
        )
        .bind(colliding_verbatim_review_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO comments (review_id, author_kind, author_name, body, created_at) \
             VALUES (?, 'human', 'you', 'colliding plain note', 3)",
        )
        .bind(colliding_plain_review_id)
        .execute(&pool)
        .await
        .unwrap();

        let request_id: i64 = sqlx::query_scalar(
            "INSERT INTO review_requests \
             (repo_path, base_sha, target_key, target_kind, status, note, lenses, reviewers, max_rounds, round, created_at, updated_at) \
             VALUES (?, ?, ?, 'worktree', 'requested', 'n', '[]', '[]', 2, 0, 1, 1) RETURNING id",
        )
        .bind(verbatim)
        .bind(&sha_unique)
        .bind(verbatim)
        .fetch_one(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO repo_default_base (repo_path, branch) VALUES (?, 'refs/heads/develop')")
            .bind(verbatim)
            .execute(&pool)
            .await
            .unwrap();
        let event_id = crate::events::record_event(
            &pool,
            crate::events::NewEvent {
                repo_path: verbatim.into(),
                kind: crate::events::REQUEST_CREATED,
                base_sha: Some(sha_unique.clone()),
                target_key: Some(verbatim.into()),
                target_kind: Some("worktree".into()),
                request_id: Some(request_id),
                comment_id: Some(comment_unique),
                actor_kind: crate::events::ACTOR_HUMAN,
                actor_name: "you".into(),
                summary: "requested".into(),
            },
        )
        .await
        .unwrap();

        // Run twice to verify idempotency.
        normalize_stored_paths(&pool).await.unwrap();
        normalize_stored_paths(&pool).await.unwrap();

        let repos: Vec<String> = sqlx::query_scalar("SELECT path FROM repos ORDER BY path")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(repos, [posix_backslash, plain]);

        assert!(
            crate::cache::lookup_log_page(&pool, plain, &sha_unique, "", 0, 1)
                .await
                .is_some()
        );
        let surfaces: Vec<String> =
            sqlx::query_scalar("SELECT repo_path FROM retrospected_surfaces")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(surfaces, [plain]);

        let review_rows: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT repo_path, base_sha, target_key FROM reviews ORDER BY base_sha",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            review_rows,
            [
                (plain.into(), sha_unique.clone(), plain.into()),
                (plain.into(), sha_collide.clone(), plain.into()),
            ]
        );

        let submission_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM submissions")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(submission_count, 3);
        let colliding_comment_review: i64 =
            sqlx::query_scalar("SELECT review_id FROM comments WHERE id = ?")
                .bind(comment_colliding)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(colliding_comment_review, colliding_plain_review_id);
        let comment_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM comments")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(comment_count, 3);

        let req: (String, String) = sqlx::query_as(
            "SELECT repo_path, target_key FROM review_requests WHERE id = ?",
        )
        .bind(request_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(req, (plain.into(), plain.into()));

        assert_eq!(
            repo_default_base_in_pool(&pool, plain).await.as_deref(),
            Some("refs/heads/develop")
        );

        let ev: (String, Option<String>, Option<i64>, Option<i64>) = sqlx::query_as(
            "SELECT repo_path, target_key, request_id, comment_id FROM events WHERE id = ?",
        )
        .bind(event_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            ev,
            (plain.into(), Some(plain.into()), Some(request_id), Some(comment_unique))
        );
    }

    #[tokio::test]
    async fn normalization_strips_verbatim_worktree_keys_on_carry_and_migrated_stores() {
        let pool = test_pool().await;
        let sha = "a".repeat(40);
        let verbatim_repo = r"\\?\C:\repo";
        let plain_repo = r"C:\repo";
        let migrated_repo = r"C:\migrated";
        let remote_repo = "dev@host.example:/srv/repo";

        sqlx::query(
            "INSERT INTO repos (path, name, remote, last_opened_at, created_at) \
             VALUES (?, 'repo', 0, 50, 40), (?, 'migrated', 0, 60, 41), (?, 'remote', 1, 70, 42)",
        )
        .bind(verbatim_repo)
        .bind(migrated_repo)
        .bind(remote_repo)
        .execute(&pool)
        .await
        .unwrap();

        // 1. Carry case: verbatim repo rewrites to plain repo and strips \\?\ on worktrees
        //    (main, linked, UNC), keeps branch rows, and keeps plain row on lowercase collision.
        for (kind, key, label, detail, pinned_at, origin) in [
            ("worktree", verbatim_repo, "main-wt", verbatim_repo, Some(1), "review"),
            ("worktree", r"\\?\C:\repo-wt", "linked-wt", r"\\?\C:\repo-wt", Some(2), "pin"),
            (
                "worktree",
                r"\\?\UNC\server\share\wt",
                "unc-wt",
                r"\\?\UNC\server\share\wt",
                None,
                "review",
            ),
            ("branch", "refs/heads/main", "main", "refs/heads/main", Some(3), "review"),
            // Lowercase drive letter sorts AFTER `\\?\` in ASCII ('\\' = 92 < 'a' = 97);
            // plain row must still win deterministically.
            ("worktree", r"\\?\a:\repo-wt", "verbatim-loses", r"\\?\a:\repo-wt", Some(22), "pin"),
            ("worktree", r"a:\repo-wt", "plain-wins", r"a:\repo-wt", Some(11), "review"),
        ] {
            sqlx::query(
                "INSERT INTO retrospected_surfaces \
                 (repo_path, kind, identity_key, label, detail, head_sha, last_seen_at, pinned_at, origin) \
                 VALUES (?, ?, ?, ?, ?, ?, 100, ?, ?)",
            )
            .bind(verbatim_repo)
            .bind(kind)
            .bind(key)
            .bind(label)
            .bind(detail)
            .bind(&sha)
            .bind(pinned_at)
            .bind(origin)
            .execute(&pool)
            .await
            .unwrap();
        }

        // 2. Already-migrated local repo (repos.path is already plain): startup sweep
        //    normalizes leftover verbatim worktree rows, detail-only verbatim rows, plain-wins
        //    collisions, 260-char paths, and leaves 261-char paths verbatim per plain_path.
        let plain_260 = format!(r"C:\{}", "x".repeat(257));
        assert_eq!(plain_260.chars().count(), 260);
        let verbatim_260 = format!(r"\\?\{plain_260}");

        let plain_261 = format!(r"C:\{}", "y".repeat(258));
        assert_eq!(plain_261.chars().count(), 261);
        let verbatim_261 = format!(r"\\?\{plain_261}");

        for (kind, key, label, detail, pinned_at, origin) in [
            (
                "worktree",
                r"\\?\C:\migrated-wt",
                "migrated-wt",
                r"\\?\C:\migrated-wt",
                Some(4),
                "review",
            ),
            (
                "worktree",
                r"C:\migrated-detail",
                "detail-only",
                r"\\?\C:\migrated-detail",
                None,
                "review",
            ),
            (
                "worktree",
                r"\\?\a:\migrated-hit",
                "verbatim-migrated",
                r"\\?\a:\migrated-hit",
                Some(33),
                "pin",
            ),
            (
                "worktree",
                r"a:\migrated-hit",
                "plain-migrated",
                r"a:\migrated-hit",
                Some(44),
                "review",
            ),
            (
                "worktree",
                verbatim_260.as_str(),
                "len-260",
                verbatim_260.as_str(),
                None,
                "review",
            ),
            (
                "worktree",
                verbatim_261.as_str(),
                "len-261",
                verbatim_261.as_str(),
                None,
                "review",
            ),
            (
                "branch",
                "refs/heads/develop",
                "develop",
                "refs/heads/develop",
                None,
                "review",
            ),
        ] {
            sqlx::query(
                "INSERT INTO retrospected_surfaces \
                 (repo_path, kind, identity_key, label, detail, head_sha, last_seen_at, pinned_at, origin) \
                 VALUES (?, ?, ?, ?, ?, ?, 100, ?, ?)",
            )
            .bind(migrated_repo)
            .bind(kind)
            .bind(key)
            .bind(label)
            .bind(detail)
            .bind(&sha)
            .bind(pinned_at)
            .bind(origin)
            .execute(&pool)
            .await
            .unwrap();
        }

        // 3. Remote repo: rows must never be touched even if a path looks Windows-verbatim.
        for (key, detail) in [
            ("/srv/repo-wt", "/srv/repo-wt"),
            (r"\\?\C:\remote-untouched", r"\\?\C:\remote-untouched"),
        ] {
            sqlx::query(
                "INSERT INTO retrospected_surfaces \
                 (repo_path, kind, identity_key, label, detail, head_sha, last_seen_at, pinned_at, origin) \
                 VALUES (?, 'worktree', ?, 'remote-wt', ?, ?, 100, NULL, 'review')",
            )
            .bind(remote_repo)
            .bind(key)
            .bind(detail)
            .bind(&sha)
            .execute(&pool)
            .await
            .unwrap();
        }

        normalize_stored_paths(&pool).await.unwrap();
        let after_first: Vec<(String, String, String, String, String, Option<i64>, String)> =
            sqlx::query_as(
                "SELECT repo_path, kind, identity_key, label, detail, pinned_at, origin \
                 FROM retrospected_surfaces \
                 ORDER BY repo_path, kind, identity_key",
            )
            .fetch_all(&pool)
            .await
            .unwrap();

        // Second run must be completely idempotent.
        normalize_stored_paths(&pool).await.unwrap();
        let after_second: Vec<(String, String, String, String, String, Option<i64>, String)> =
            sqlx::query_as(
                "SELECT repo_path, kind, identity_key, label, detail, pinned_at, origin \
                 FROM retrospected_surfaces \
                 ORDER BY repo_path, kind, identity_key",
            )
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(after_first, after_second);

        let expected: Vec<(String, String, String, String, String, Option<i64>, String)> = vec![
            (
                migrated_repo.into(),
                "branch".into(),
                "refs/heads/develop".into(),
                "develop".into(),
                "refs/heads/develop".into(),
                None,
                "review".into(),
            ),
            (
                migrated_repo.into(),
                "worktree".into(),
                r"C:\migrated-detail".into(),
                "detail-only".into(),
                r"C:\migrated-detail".into(),
                None,
                "review".into(),
            ),
            (
                migrated_repo.into(),
                "worktree".into(),
                r"C:\migrated-wt".into(),
                "migrated-wt".into(),
                r"C:\migrated-wt".into(),
                Some(4),
                "review".into(),
            ),
            (
                migrated_repo.into(),
                "worktree".into(),
                plain_260.clone(),
                "len-260".into(),
                plain_260,
                None,
                "review".into(),
            ),
            (
                migrated_repo.into(),
                "worktree".into(),
                verbatim_261.clone(),
                "len-261".into(),
                verbatim_261,
                None,
                "review".into(),
            ),
            (
                migrated_repo.into(),
                "worktree".into(),
                r"a:\migrated-hit".into(),
                "plain-migrated".into(),
                r"a:\migrated-hit".into(),
                Some(44),
                "review".into(),
            ),
            (
                plain_repo.into(),
                "branch".into(),
                "refs/heads/main".into(),
                "main".into(),
                "refs/heads/main".into(),
                Some(3),
                "review".into(),
            ),
            (
                plain_repo.into(),
                "worktree".into(),
                plain_repo.into(),
                "main-wt".into(),
                plain_repo.into(),
                Some(1),
                "review".into(),
            ),
            (
                plain_repo.into(),
                "worktree".into(),
                r"C:\repo-wt".into(),
                "linked-wt".into(),
                r"C:\repo-wt".into(),
                Some(2),
                "pin".into(),
            ),
            (
                plain_repo.into(),
                "worktree".into(),
                r"\\server\share\wt".into(),
                "unc-wt".into(),
                r"\\server\share\wt".into(),
                None,
                "review".into(),
            ),
            (
                plain_repo.into(),
                "worktree".into(),
                r"a:\repo-wt".into(),
                "plain-wins".into(),
                r"a:\repo-wt".into(),
                Some(11),
                "review".into(),
            ),
            (
                remote_repo.into(),
                "worktree".into(),
                "/srv/repo-wt".into(),
                "remote-wt".into(),
                "/srv/repo-wt".into(),
                None,
                "review".into(),
            ),
            (
                remote_repo.into(),
                "worktree".into(),
                r"\\?\C:\remote-untouched".into(),
                "remote-wt".into(),
                r"\\?\C:\remote-untouched".into(),
                None,
                "review".into(),
            ),
        ];
        assert_eq!(after_first, expected);
    }

    #[tokio::test]
    async fn remove_repo_deletes_the_row_and_cascades() {
        let pool = test_pool().await;
        upsert_repo(&pool, "/kept", "kept", 1).await.unwrap();
        upsert_repo(&pool, "/dropped", "dropped", 2).await.unwrap();
        let commits = [crate::git::CommitInfo {
            sha: "a".repeat(40),
            subject: "cached".into(),
            author: "A U Thor".into(),
            date: "2026-01-02T03:04:05+00:00".into(),
            refs: Vec::new(),
            parents: Vec::new(),
            default_base_ancestor: false,
        }];
        crate::cache::store_log_page(
            &pool,
            "/dropped",
            &"a".repeat(40),
            "",
            0,
            1,
            &commits,
            false,
        )
        .await;
        crate::retrospection::record_surface_open(
            &pool,
            "/dropped",
            "branch",
            "refs/heads/dropped",
            "dropped",
            "refs/heads/dropped",
            &"a".repeat(40),
        )
        .await;

        remove_repo_in_pool(&pool, "/dropped").await.unwrap();
        // Unknown paths are already gone: removal is idempotent.
        remove_repo_in_pool(&pool, "/dropped").await.unwrap();

        assert_eq!(load_repos(&pool).await.unwrap()[0].path, "/kept");
        let pages: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM log_pages WHERE repo_path = '/dropped'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(pages, 0);
        let surfaces: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM retrospected_surfaces WHERE repo_path = '/dropped'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(surfaces, 0);
    }

    #[tokio::test]
    async fn deleting_a_repo_cascades_to_its_cached_rows() {
        let pool = test_pool().await;
        upsert_repo(&pool, "/kept", "kept", 1).await.unwrap();
        upsert_repo(&pool, "/dropped", "dropped", 2).await.unwrap();
        let commits = [crate::git::CommitInfo {
            sha: "a".repeat(40),
            subject: "shared".into(),
            author: "A U Thor".into(),
            date: "2026-01-02T03:04:05+00:00".into(),
            refs: Vec::new(),
            parents: Vec::new(),
            default_base_ancestor: false,
        }];
        crate::cache::store_log_page(&pool, "/kept", &"a".repeat(40), "", 0, 1, &commits, false)
            .await;
        crate::cache::store_log_page(
            &pool,
            "/dropped",
            &"a".repeat(40),
            "",
            0,
            1,
            &commits,
            false,
        )
        .await;
        crate::retrospection::record_surface_open(
            &pool,
            "/kept",
            "branch",
            "refs/heads/kept",
            "kept",
            "refs/heads/kept",
            &"a".repeat(40),
        )
        .await;
        crate::retrospection::record_surface_open(
            &pool,
            "/dropped",
            "branch",
            "refs/heads/dropped",
            "dropped",
            "refs/heads/dropped",
            &"a".repeat(40),
        )
        .await;

        sqlx::query("DELETE FROM repos WHERE path = '/dropped'")
            .execute(&pool)
            .await
            .unwrap();

        // Repo-scoped rows cascade away with the repos row; shared content
        // rows keyed by SHA survive.
        let page_repos: Vec<String> =
            sqlx::query_scalar("SELECT repo_path FROM log_pages ORDER BY repo_path")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(page_repos, ["/kept"]);
        let surface_repos: Vec<String> =
            sqlx::query_scalar("SELECT repo_path FROM retrospected_surfaces ORDER BY repo_path")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(surface_repos, ["/kept"]);
        let commit_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM commits")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(commit_count, 1);
    }

    // The consolidated baseline is create-only: the exact file the migration
    // runner embeds must build every table, with repo-scoped cascades, in
    // one step.
    #[tokio::test]
    async fn the_consolidated_baseline_cascades_repo_scoped_rows() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(sqlx::sqlite::SqliteConnectOptions::new())
            .await
            .unwrap();
        sqlx::raw_sql(include_str!("../migrations/0001_init.sql"))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO repos (path, name, last_opened_at, created_at) \
             VALUES ('/kept', 'kept', 1, 1), ('/dropped', 'dropped', 2, 2)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let shared_sha = "a".repeat(40);
        for repo_path in ["/kept", "/dropped"] {
            sqlx::query(
                "INSERT INTO log_pages (repo_path, start_sha, against_sha, skip, limit_value, commit_shas, has_more) \
                 VALUES (?, ?, '', 0, 1, ?, 0)",
            )
            .bind(repo_path)
            .bind(&shared_sha)
            .bind(format!("[\"{shared_sha}\"]"))
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO retrospected_surfaces (repo_path, kind, identity_key, label, detail, head_sha, last_seen_at) \
                 VALUES (?, 'branch', 'refs/heads/live', 'live', 'refs/heads/live', ?, 5)",
            )
            .bind(repo_path)
            .bind(&shared_sha)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO reviews (repo_path, base_sha, target_key, target_kind, created_at) \
                 VALUES (?, ?, ?, 'worktree', 3)",
            )
            .bind(repo_path)
            .bind(&shared_sha)
            .bind(repo_path)
            .execute(&pool)
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO commits (sha, subject, author, date, refs, parents) \
             VALUES (?, 's', 'a', 'd', '[]', '[]')",
        )
        .bind(&shared_sha)
        .execute(&pool)
        .await
        .unwrap();
        let dropped_reviews: Vec<i64> =
            sqlx::query_scalar("SELECT id FROM reviews WHERE repo_path = '/dropped'")
                .fetch_all(&pool)
                .await
                .unwrap();
        let dropped_review = dropped_reviews[0];
        sqlx::query(
            "INSERT INTO submissions (review_id, agent_name, agent_model, sections_json, created_at) \
             VALUES (?, 'agent', 'model', '{}', 4)",
        )
        .bind(dropped_review)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO comments (review_id, author_kind, author_name, body, created_at) \
             VALUES (?, 'human', 'you', 'note', 5)",
        )
        .bind(dropped_review)
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query("DELETE FROM repos WHERE path = '/dropped'")
            .execute(&pool)
            .await
            .unwrap();

        // Repo-scoped rows cascade away with the repos row; shared content
        // rows keyed by SHA survive.
        let page_repos: Vec<String> =
            sqlx::query_scalar("SELECT repo_path FROM log_pages ORDER BY repo_path")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(page_repos, ["/kept"]);
        let surface_repos: Vec<String> =
            sqlx::query_scalar("SELECT repo_path FROM retrospected_surfaces ORDER BY repo_path")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(surface_repos, ["/kept"]);
        let review_repos: Vec<String> =
            sqlx::query_scalar("SELECT repo_path FROM reviews ORDER BY repo_path")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(review_repos, ["/kept"]);
        let submission_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM submissions").fetch_one(&pool).await.unwrap();
        assert_eq!(submission_count, 0);
        let comment_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM comments").fetch_one(&pool).await.unwrap();
        assert_eq!(comment_count, 0);
        let commit_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM commits").fetch_one(&pool).await.unwrap();
        assert_eq!(commit_count, 1);
    }

    #[tokio::test]
    async fn open_narrates_repo_added_only_for_genuinely_new_rows() {
        let pool = test_pool().await;
        let repo = test_repo("events-repo-added");
        let canonical = plain_path(&repo.canonicalize().unwrap());
        let path = canonical.to_str().unwrap();

        // Re-opening refreshes in place and narrates nothing; removal plus
        // re-open is a genuine add again (events survive the removal by
        // design, since repo_path carries no foreign key).
        open_repo_path(path, &pool).await.unwrap();
        open_repo_path(path, &pool).await.unwrap();
        remove_repo_in_pool(&pool, path).await.unwrap();
        open_repo_path(path, &pool).await.unwrap();

        let rows = crate::events::list_events_in_pool(
            &pool,
            &crate::events::EventQuery {
                since_id: 0,
                repo_path: None,
                limit: 100,
                ascending: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.kind == crate::events::REPO_ADDED
            && row.repo_path == path
            && row.base_sha.is_none()
            && row.target_key.is_none()
            && row.actor_kind == crate::events::ACTOR_HUMAN));
        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn concurrent_open_repo_emits_one_event_with_actor() {
        let temp = crate::testutil::TempPool::new("store-concurrent-open", 4).await;
        let pool = &temp.pool;
        let repo = test_repo("events-concurrent-open");
        let canonical = plain_path(&repo.canonicalize().unwrap());
        let path = canonical.to_str().unwrap();

        let (r1, r2, r3, r4) = tokio::join!(
            open_repo_path_as(path, pool, events::ACTOR_HUMAN, "you"),
            open_repo_path_as(path, pool, events::ACTOR_HUMAN, "you"),
            open_repo_path_as(path, pool, events::ACTOR_HUMAN, "you"),
            open_repo_path_as(path, pool, events::ACTOR_HUMAN, "you"),
        );
        r1.unwrap();
        r2.unwrap();
        r3.unwrap();
        r4.unwrap();

        let rows = crate::events::list_events_in_pool(
            pool,
            &crate::events::EventQuery {
                since_id: 0,
                repo_path: Some(path.into()),
                limit: 100,
                ascending: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].kind, events::REPO_ADDED);
        assert_eq!(rows[0].actor_kind, events::ACTOR_HUMAN);
        assert_eq!(rows[0].actor_name, "you");

        temp.close().await;
        std::fs::remove_dir_all(repo).unwrap();
    }

    async fn seeded_connection(pool: &SqlitePool) -> ServerConnection {
        save_server_connection_in_pool(pool, None, "http://10.0.0.8:9887", Some("lab"), "tok-1")
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn connections_save_list_update_and_cascade_on_delete() {
        let pool = test_pool().await;
        let created = seeded_connection(&pool).await;
        let project = add_server_project_in_pool(&pool, created.id, "/srv/demo").await.unwrap();
        assert_eq!(project.connection_id, created.id);
        assert!(!project.pinned);

        let listed = list_server_connections_in_pool(&pool).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].url, "http://10.0.0.8:9887");
        assert_eq!(listed[0].label.as_deref(), Some("lab"));
        assert_eq!(listed[0].token, "tok-1");
        assert_eq!(listed[0].projects, [project.clone()]);

        // An update rewrites URL, label, and token in place and keeps the
        // project references.
        let updated =
            save_server_connection_in_pool(&pool, Some(created.id), "https://lab.example.com/", None, "tok-2")
                .await
                .unwrap();
        assert_eq!(updated.id, created.id);
        assert_eq!(updated.url, "https://lab.example.com");
        assert_eq!(updated.label, None);
        assert_eq!(updated.token, "tok-2");
        assert_eq!(updated.projects, [project]);
        assert_eq!(list_server_connections_in_pool(&pool).await.unwrap(), [updated]);

        // Deleting the connection cascades its project rows.
        delete_server_connection_in_pool(&pool, created.id).await.unwrap();
        delete_server_connection_in_pool(&pool, created.id).await.unwrap();
        assert!(list_server_connections_in_pool(&pool).await.unwrap().is_empty());
        let projects: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM server_projects").fetch_one(&pool).await.unwrap();
        assert_eq!(projects, 0);
    }

    // The webview joins `<url>/api/<command>`, so a trailing slash would
    // double the separator and miss the command route; rows store the base.
    #[tokio::test]
    async fn connection_urls_persist_without_trailing_slashes() {
        let pool = test_pool().await;
        let created =
            save_server_connection_in_pool(&pool, None, " http://10.0.0.8:9887/ ", None, "tok-1")
                .await
                .unwrap();
        assert_eq!(created.url, "http://10.0.0.8:9887");
        let updated =
            save_server_connection_in_pool(&pool, Some(created.id), "https://lab.example.com///", None, "tok-2")
                .await
                .unwrap();
        assert_eq!(updated.url, "https://lab.example.com");
    }

    #[tokio::test]
    async fn server_projects_refuse_duplicates_and_remove_is_idempotent() {
        let pool = test_pool().await;
        let created = seeded_connection(&pool).await;
        add_server_project_in_pool(&pool, created.id, "/srv/demo").await.unwrap();
        let duplicate = add_server_project_in_pool(&pool, created.id, " /srv/demo ").await.unwrap_err();
        assert_eq!(duplicate.code, "project_exists");
        let unknown_connection = add_server_project_in_pool(&pool, 999, "/srv/x").await.unwrap_err();
        assert_eq!(unknown_connection.code, "invalid_project");
        let empty = add_server_project_in_pool(&pool, created.id, "   ").await.unwrap_err();
        assert_eq!(empty.code, "invalid_project");

        let listed = list_server_connections_in_pool(&pool).await.unwrap();
        let row = listed[0].projects[0].clone();
        remove_server_project_in_pool(&pool, row.id).await.unwrap();
        remove_server_project_in_pool(&pool, row.id).await.unwrap();
        assert!(list_server_connections_in_pool(&pool).await.unwrap()[0].projects.is_empty());
    }

    #[tokio::test]
    async fn server_project_pins_set_and_refuse_unknown_rows() {
        let pool = test_pool().await;
        let created = seeded_connection(&pool).await;
        let project = add_server_project_in_pool(&pool, created.id, "/srv/demo").await.unwrap();
        set_server_project_pinned_in_pool(&pool, project.id, true).await.unwrap();
        assert!(list_server_connections_in_pool(&pool).await.unwrap()[0].projects[0].pinned);
        set_server_project_pinned_in_pool(&pool, project.id, false).await.unwrap();
        assert!(!list_server_connections_in_pool(&pool).await.unwrap()[0].projects[0].pinned);
        let missing = set_server_project_pinned_in_pool(&pool, 424242, true).await.unwrap_err();
        assert_eq!(missing.code, "persistence");
    }

    #[tokio::test]
    async fn invalid_connection_input_is_refused_without_a_row() {
        let pool = test_pool().await;
        for (url, token) in [
            ("ftp://host:9887", "tok"),
            ("http://", "tok"),
            ("host:9887", "tok"),
            ("http://host:9887", "   "),
        ] {
            let error = save_server_connection_in_pool(&pool, None, url, None, token).await.unwrap_err();
            assert_eq!(error.code, "invalid_connection");
        }
        let update = save_server_connection_in_pool(&pool, Some(7), "http://host:9887", None, "tok").await.unwrap_err();
        assert_eq!(update.code, "persistence");
        assert!(list_server_connections_in_pool(&pool).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn open_remote_repo_path_canonicalizes_resolved_identity_in_sqlite() {
        let pool = test_pool().await;

        let tilde_target =
            RemoteTarget::parse_identity("dev@host.example:~/repos/demo").unwrap();
        let (spawner, scripts) = crate::git::batch_fake_spawner(vec![vec![(
            0,
            b"true\n/home/dev/repos/demo\n".to_vec(),
        )]]);
        let opened = open_remote_repo_path_with(
            &spawner,
            &pool,
            &tilde_target,
            events::ACTOR_HUMAN,
            "you",
        )
        .await
        .unwrap();
        assert_eq!(opened.path, "dev@host.example:/home/dev/repos/demo");
        assert_eq!(opened.name, "demo");
        assert!(scripts.lock().unwrap()[0].contains("\"${HOME:?}\"/'repos/demo'"));

        let stored: (String, String, i64) =
            sqlx::query_as("SELECT path, name, remote FROM repos WHERE path = ?")
                .bind("dev@host.example:/home/dev/repos/demo")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(stored, ("dev@host.example:/home/dev/repos/demo".into(), "demo".into(), 1));

        let event_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM events WHERE repo_path = ? AND kind = ?",
        )
        .bind("dev@host.example:/home/dev/repos/demo")
        .bind(events::REPO_ADDED)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(event_count, 1);

        // Non-default port tilde target canonicalizes to ssh://...:<port>/abs/path
        // and preserves trailing spaces through parse_identity and read_target.
        let port_target =
            RemoteTarget::parse_identity("ssh://dev@host.example:2200/~/repos/my repo ").unwrap();
        assert_eq!(port_target.path, "~/repos/my repo ");
        let (port_spawner, port_scripts) = crate::git::batch_fake_spawner(vec![vec![(
            0,
            b"true\n/home/dev/repos/my repo \n".to_vec(),
        )]]);
        let opened_port = open_remote_repo_path_with(
            &port_spawner,
            &pool,
            &port_target,
            events::ACTOR_HUMAN,
            "you",
        )
        .await
        .unwrap();
        assert!(port_scripts.lock().unwrap()[0].contains("\"${HOME:?}\"/'repos/my repo '"));
        assert_eq!(
            opened_port.path,
            "ssh://dev@host.example:2200/home/dev/repos/my repo "
        );
        assert_eq!(opened_port.name, "my repo ");

        let reparsed = RemoteTarget::parse_identity(&opened_port.path).unwrap();
        assert_eq!(reparsed.path, "/home/dev/repos/my repo ");
        assert_eq!(reparsed.identity(), opened_port.path);

        match crate::git::read_target(&pool, &opened_port.path).await.unwrap() {
            crate::git::ReadTarget::Remote(target) => {
                assert_eq!(target.path, "/home/dev/repos/my repo ");
                assert_eq!(target.identity(), opened_port.path);
            }
            crate::git::ReadTarget::Local(other) => {
                panic!("expected remote read target, got local {other:?}");
            }
        }
        match crate::git::read_worktree_target(&pool, &opened_port.path, &opened_port.path)
            .await
            .unwrap()
        {
            crate::git::ReadTarget::Remote(target) => {
                assert_eq!(target.path, "/home/dev/repos/my repo ");
                assert_eq!(target.identity(), opened_port.path);
            }
            crate::git::ReadTarget::Local(other) => {
                panic!("expected remote worktree target, got local {other:?}");
            }
        }
    }

    #[tokio::test]
    async fn normalization_sweeps_verbatim_review_request_targets_and_retains_removed_worktree_status()
    {
        let pool = test_pool().await;
        let plain_repo = r"C:\migrated-req";
        let remote_repo = "dev@host.example:/srv/repo";
        let gone_verbatim = r"\\?\C:\gone-wt";
        let gone_plain = r"C:\gone-wt";
        let remote_verbatim = r"\\?\C:\remote-wt";
        let base_sha = "1".repeat(40);
        let reviewed_sha = "2".repeat(40);
        let moved_sha = "3".repeat(40);

        sqlx::query(
            "INSERT INTO repos (path, name, remote, last_opened_at, created_at) \
             VALUES (?, 'migrated-req', 0, 50, 40), (?, 'remote', 1, 60, 41)",
        )
        .bind(plain_repo)
        .bind(remote_repo)
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO retrospected_surfaces \
             (repo_path, kind, identity_key, label, detail, head_sha, last_seen_at, pinned_at, origin) \
             VALUES (?, 'worktree', ?, 'feature/gone', ?, ?, 100, NULL, 'review')",
        )
        .bind(plain_repo)
        .bind(gone_verbatim)
        .bind(gone_verbatim)
        .bind(&moved_sha)
        .execute(&pool)
        .await
        .unwrap();

        let local_req_id: i64 = sqlx::query_scalar(
            "INSERT INTO review_requests \
             (repo_path, base_sha, target_key, target_kind, status, note, lenses, reviewers, max_rounds, round, head_sha, created_at, updated_at) \
             VALUES (?, ?, ?, 'worktree', 'requested', 'n', '[]', '[]', 2, 0, ?, 1, 1) RETURNING id",
        )
        .bind(plain_repo)
        .bind(&base_sha)
        .bind(gone_verbatim)
        .bind(&reviewed_sha)
        .fetch_one(&pool)
        .await
        .unwrap();

        let remote_req_id: i64 = sqlx::query_scalar(
            "INSERT INTO review_requests \
             (repo_path, base_sha, target_key, target_kind, status, note, lenses, reviewers, max_rounds, round, head_sha, created_at, updated_at) \
             VALUES (?, ?, ?, 'worktree', 'requested', 'n', '[]', '[]', 2, 0, ?, 1, 1) RETURNING id",
        )
        .bind(remote_repo)
        .bind(&base_sha)
        .bind(remote_verbatim)
        .bind(&reviewed_sha)
        .fetch_one(&pool)
        .await
        .unwrap();

        let local_review_id: i64 = sqlx::query_scalar(
            "INSERT INTO reviews (repo_path, base_sha, target_key, target_kind, created_at) \
             VALUES (?, ?, ?, 'worktree', 10) RETURNING id",
        )
        .bind(plain_repo)
        .bind(&base_sha)
        .bind(gone_verbatim)
        .fetch_one(&pool)
        .await
        .unwrap();
        let colliding_plain_base = "9".repeat(40);
        let colliding_plain_review_id: i64 = sqlx::query_scalar(
            "INSERT INTO reviews (repo_path, base_sha, target_key, target_kind, created_at) \
             VALUES (?, ?, ?, 'worktree', 10) RETURNING id",
        )
        .bind(plain_repo)
        .bind(&colliding_plain_base)
        .bind(gone_plain)
        .fetch_one(&pool)
        .await
        .unwrap();
        let colliding_verbatim_review_id: i64 = sqlx::query_scalar(
            "INSERT INTO reviews (repo_path, base_sha, target_key, target_kind, created_at) \
             VALUES (?, ?, ?, 'worktree', 11) RETURNING id",
        )
        .bind(plain_repo)
        .bind(&colliding_plain_base)
        .bind(gone_verbatim)
        .fetch_one(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO submissions (review_id, agent_name, agent_model, sections_json, created_at) \
             VALUES (?, 'bot', 'm1', '{}', 12)",
        )
        .bind(colliding_verbatim_review_id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO comments (review_id, author_kind, author_name, body, created_at) \
             VALUES (?, 'agent', 'bot', 'finding', 12)",
        )
        .bind(colliding_verbatim_review_id)
        .execute(&pool)
        .await
        .unwrap();
        let local_event_id: i64 = sqlx::query_scalar(
            "INSERT INTO events (repo_path, kind, target_key, target_kind, actor_kind, actor_name, summary, created_at) \
             VALUES (?, 'request_created', ?, 'worktree', 'human', 'you', 'requested', 13) RETURNING id",
        )
        .bind(plain_repo)
        .bind(gone_verbatim)
        .fetch_one(&pool)
        .await
        .unwrap();

        let remote_review_id: i64 = sqlx::query_scalar(
            "INSERT INTO reviews (repo_path, base_sha, target_key, target_kind, created_at) \
             VALUES (?, ?, ?, 'worktree', 10) RETURNING id",
        )
        .bind(remote_repo)
        .bind(&base_sha)
        .bind(remote_verbatim)
        .fetch_one(&pool)
        .await
        .unwrap();
        let remote_event_id: i64 = sqlx::query_scalar(
            "INSERT INTO events (repo_path, kind, target_key, target_kind, actor_kind, actor_name, summary, created_at) \
             VALUES (?, 'request_created', ?, 'worktree', 'human', 'you', 'requested', 13) RETURNING id",
        )
        .bind(remote_repo)
        .bind(remote_verbatim)
        .fetch_one(&pool)
        .await
        .unwrap();

        normalize_stored_paths(&pool).await.unwrap();
        normalize_stored_paths(&pool).await.unwrap();

        let local_target: String =
            sqlx::query_scalar("SELECT target_key FROM review_requests WHERE id = ?")
                .bind(local_req_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(local_target, gone_plain);

        let local_review_target: String =
            sqlx::query_scalar("SELECT target_key FROM reviews WHERE id = ?")
                .bind(local_review_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(local_review_target, gone_plain);
        let merged_subs: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM submissions WHERE review_id = ?")
                .bind(colliding_plain_review_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        let merged_comments: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM comments WHERE review_id = ?")
                .bind(colliding_plain_review_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        let leftover_verbatim_review: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM reviews WHERE id = ?")
                .bind(colliding_verbatim_review_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!((merged_subs, merged_comments, leftover_verbatim_review), (1, 1, 0));
        let local_event_target: String =
            sqlx::query_scalar("SELECT target_key FROM events WHERE id = ?")
                .bind(local_event_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(local_event_target, gone_plain);

        let remote_target: String =
            sqlx::query_scalar("SELECT target_key FROM review_requests WHERE id = ?")
                .bind(remote_req_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(remote_target, remote_verbatim);
        let remote_review_target: String =
            sqlx::query_scalar("SELECT target_key FROM reviews WHERE id = ?")
                .bind(remote_review_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(remote_review_target, remote_verbatim);
        let remote_event_target: String =
            sqlx::query_scalar("SELECT target_key FROM events WHERE id = ?")
                .bind(remote_event_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(remote_event_target, remote_verbatim);

        let heads = crate::retrospection::recorded_surface_heads_in_pool(&pool)
            .await
            .unwrap();
        for lookup_key in [local_target.as_str(), gone_verbatim] {
            let head = crate::retrospection::recorded_worktree_head(&heads, plain_repo, lookup_key)
                .expect("removed worktree head must resolve");
            assert_eq!(head.head_sha, moved_sha);
            assert_eq!(
                crate::requests::identity_change_label("worktree", lookup_key, Some(head)),
                "feature/gone"
            );
            assert!(crate::requests::surface_head_moved(
                Some(head),
                Some(&reviewed_sha)
            ));
        }
    }

    #[tokio::test]
    async fn open_remote_repo_path_migrates_and_merges_legacy_remote_identities() {
        let pool = test_pool().await;
        let legacy_identity = "dev@host.example:repos/demo";
        let canonical_identity = "dev@host.example:/home/dev/repos/demo";
        let base_sha = "a".repeat(40);
        let head_sha = "b".repeat(40);

        // (a) Reopening a legacy relative remote repo migrates pinned_at, reviews/comments,
        //     review_requests, retrospected_surfaces, cache, default base, and events onto the
        //     canonical row with 1 repos row and no duplicate REPO_ADDED event.
        sqlx::query(
            "INSERT INTO repos (path, name, remote, last_opened_at, created_at, pinned_at) \
             VALUES (?, 'demo', 1, 50, 40, 77)",
        )
        .bind(legacy_identity)
        .execute(&pool)
        .await
        .unwrap();
        let legacy_review_id: i64 = sqlx::query_scalar(
            "INSERT INTO reviews (repo_path, base_sha, target_key, target_kind, created_at) \
             VALUES (?, ?, '/home/dev/repos/demo', 'worktree', 10) RETURNING id",
        )
        .bind(legacy_identity)
        .bind(&base_sha)
        .fetch_one(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO comments (review_id, author_kind, author_name, body, created_at) \
             VALUES (?, 'human', 'you', 'legacy comment', 11)",
        )
        .bind(legacy_review_id)
        .execute(&pool)
        .await
        .unwrap();
        let req_id: i64 = sqlx::query_scalar(
            "INSERT INTO review_requests \
             (repo_path, base_sha, target_key, target_kind, status, note, lenses, reviewers, max_rounds, round, created_at, updated_at) \
             VALUES (?, ?, '/home/dev/repos/demo', 'worktree', 'requested', 'check', '[]', '[]', 2, 0, 12, 12) RETURNING id",
        )
        .bind(legacy_identity)
        .bind(&base_sha)
        .fetch_one(&pool)
        .await
        .unwrap();
        crate::retrospection::record_surface_open(
            &pool,
            legacy_identity,
            "worktree",
            r"\\?\C:\remote-verbatim-like",
            "main",
            r"\\?\C:\remote-verbatim-like",
            &head_sha,
        )
        .await;
        sqlx::query("INSERT INTO repo_default_base (repo_path, branch) VALUES (?, 'refs/heads/main')")
            .bind(legacy_identity)
            .execute(&pool)
            .await
            .unwrap();
        events::record_event(
            &pool,
            events::NewEvent {
                repo_path: legacy_identity.into(),
                kind: events::REPO_ADDED,
                base_sha: None,
                target_key: None,
                target_kind: None,
                request_id: None,
                comment_id: None,
                actor_kind: events::ACTOR_HUMAN,
                actor_name: "you".into(),
                summary: "repo added".into(),
            },
        )
        .await
        .unwrap();

        let rel_target = RemoteTarget::parse_identity(legacy_identity).unwrap();
        let (spawner, _) = crate::git::batch_fake_spawner(vec![vec![(
            0,
            b"true\n/home/dev/repos/demo\n".to_vec(),
        )]]);
        let opened = open_remote_repo_path_with(
            &spawner,
            &pool,
            &rel_target,
            events::ACTOR_HUMAN,
            "you",
        )
        .await
        .unwrap();
        assert_eq!(opened.path, canonical_identity);
        assert_eq!(opened.pinned_at, Some(77));

        let repo_paths: Vec<String> = sqlx::query_scalar("SELECT path FROM repos")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(repo_paths, [canonical_identity]);

        let added_events: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM events WHERE repo_path = ? AND kind = ?",
        )
        .bind(canonical_identity)
        .bind(events::REPO_ADDED)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(added_events, 1);

        let comment_bodies: Vec<String> = sqlx::query_scalar(
            "SELECT c.body FROM comments c JOIN reviews r ON r.id = c.review_id WHERE r.repo_path = ?",
        )
        .bind(canonical_identity)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(comment_bodies, ["legacy comment"]);

        let req_repo: String =
            sqlx::query_scalar("SELECT repo_path FROM review_requests WHERE id = ?")
                .bind(req_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(req_repo, canonical_identity);

        // Remote worktree identity_key/detail must never be passed through Windows plain_path.
        let surface_keys: Vec<(String, String)> = sqlx::query_as(
            "SELECT identity_key, detail FROM retrospected_surfaces WHERE repo_path = ?",
        )
        .bind(canonical_identity)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            surface_keys,
            [(
                r"\\?\C:\remote-verbatim-like".into(),
                r"\\?\C:\remote-verbatim-like".into()
            )]
        );
        assert_eq!(
            repo_default_base_in_pool(&pool, canonical_identity)
                .await
                .as_deref(),
            Some("refs/heads/main")
        );

        // (b) Reopening when both legacy and canonical rows already exist merges colliding
        //     reviews/comments and preserves a non-null pin from the legacy row.
        let symlink_identity = "dev@host.example:/srv/link-demo";
        sqlx::query("UPDATE repos SET pinned_at = NULL WHERE path = ?")
            .bind(canonical_identity)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO repos (path, name, remote, last_opened_at, created_at, pinned_at) \
             VALUES (?, 'link-demo', 1, 55, 45, 99)",
        )
        .bind(symlink_identity)
        .execute(&pool)
        .await
        .unwrap();
        let colliding_review_id: i64 = sqlx::query_scalar(
            "INSERT INTO reviews (repo_path, base_sha, target_key, target_kind, created_at) \
             VALUES (?, ?, '/home/dev/repos/demo', 'worktree', 20) RETURNING id",
        )
        .bind(symlink_identity)
        .bind(&base_sha)
        .fetch_one(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO comments (review_id, author_kind, author_name, body, created_at) \
             VALUES (?, 'human', 'you', 'symlink comment', 21)",
        )
        .bind(colliding_review_id)
        .execute(&pool)
        .await
        .unwrap();

        let symlink_target = RemoteTarget::parse_identity(symlink_identity).unwrap();
        let (merge_spawner, _) = crate::git::batch_fake_spawner(vec![vec![(
            0,
            b"true\n/home/dev/repos/demo\n".to_vec(),
        )]]);
        let merged = open_remote_repo_path_with(
            &merge_spawner,
            &pool,
            &symlink_target,
            events::ACTOR_HUMAN,
            "you",
        )
        .await
        .unwrap();
        assert_eq!(merged.path, canonical_identity);
        assert_eq!(merged.pinned_at, Some(99));

        let repo_paths: Vec<String> = sqlx::query_scalar("SELECT path FROM repos")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(repo_paths, [canonical_identity]);

        let merged_comments: Vec<String> = sqlx::query_scalar(
            "SELECT c.body FROM comments c JOIN reviews r ON r.id = c.review_id \
             WHERE r.repo_path = ? ORDER BY c.created_at ASC",
        )
        .bind(canonical_identity)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(merged_comments, ["legacy comment", "symlink comment"]);

        let added_events: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM events WHERE repo_path = ? AND kind = ?",
        )
        .bind(canonical_identity)
        .bind(events::REPO_ADDED)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(added_events, 1);
    }
}
