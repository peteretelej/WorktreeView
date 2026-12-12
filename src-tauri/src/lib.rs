mod agents;
mod cache;
mod commands;
mod deep_link;
mod dispatch;
mod events;
mod git;
mod home;
mod identity;
mod mcp;
mod overview;
mod portal;
mod requests;
mod retrospection;
mod review;
mod reviews;
pub mod server;
mod skill_targets;
mod store;
#[cfg(test)]
mod testutil;
mod transport;
mod updates;

use commands::{
    add_server_project, create_agent_token, create_comment, create_review_request,
    delete_agent_token, delete_comment, delete_server_connection, describe_commit, edit_comment,
    fetch_project, fetch_review_objects, get_autostart_enabled, get_branch_inventory,
    get_mcp_status, get_portal_thread, get_settings, install_skill_target, list_agent_tokens,
    list_attention, list_canvas_docs, list_comments, list_commits, list_portal_activity,
    list_portal_reviews, list_portal_threads, list_refs, list_repos, list_requests,
    list_review_changes, list_server_connections, list_skill_targets, list_submissions,
    list_surfaces, list_worktree_status, list_worktrees, mark_activity_seen,
    match_comment_anchors, open_log_dir, open_remote_repo, open_repo, open_review_file,
    open_url, read_review_file, read_review_file_bytes, read_review_patch, remove_repo,
    remove_server_project, reply_comment, resolve_deep_link, restart_mcp, save_server_connection,
    search_portal, set_autostart_enabled, set_comment_resolved, set_repo_default_base,
    set_repo_pinned, set_server_project_pinned, set_settings, set_skill_prompt,
    set_surface_pinned, take_pending_deep_link, update_review_request,
};
use serde::Serialize;
use sqlx::{sqlite::SqliteConnectOptions, SqlitePool};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{Emitter, Manager};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use updates::{check_for_updates, get_update_status, install_update, restart_app};

struct AppState {
    pool: SqlitePool,
}

// The tray's status item is the one place outside Settings that mirrors the
// live listener; boot and the restart command refresh its text.
pub(crate) struct TrayStatusItem(pub(crate) MenuItem<tauri::Wry>);

#[derive(Debug, Serialize)]
pub struct CommandError {
    code: String,
    message: String,
}

impl CommandError {
    fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: sanitize(&message.into()),
        }
    }
}

impl From<sqlx::Error> for CommandError {
    fn from(error: sqlx::Error) -> Self {
        Self::new("persistence", format!("Repository storage failed: {error}"))
    }
}

fn sanitize(value: &str) -> String {
    value
        .chars()
        .map(|character| if character.is_control() { ' ' } else { character })
        .take(512)
        .collect()
}

// std::fs::canonicalize returns Windows verbatim paths (\\?\C:\... and
// \\?\UNC\server\share for network shares). Plain paths work everywhere we
// hand them, but keep verbatim when the plain form would exceed the 260
// character limit legacy Win32 paths accept.
pub(crate) fn plain_path(path: &Path) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path.to_path_buf();
    };
    let plain = if let Some(share) = text.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{share}")
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        return path.to_path_buf();
    };
    if plain.chars().count() <= 260 {
        PathBuf::from(plain)
    } else {
        path.to_path_buf()
    }
}

fn canonical_path(path: &str) -> Result<PathBuf, CommandError> {
    if path.trim().is_empty() {
        return Err(CommandError::new(
            "invalid_path",
            "Select a non-empty folder.",
        ));
    }
    let path = Path::new(path);
    if !path.is_dir() {
        return Err(CommandError::new(
            "invalid_path",
            "The selected folder does not exist.",
        ));
    }
    let canonical = plain_path(&path.canonicalize().map_err(|_| {
        CommandError::new("invalid_path", "The selected folder could not be resolved.")
    })?);
    if canonical.file_name().is_none() || canonical.to_str().is_none() {
        return Err(CommandError::new(
            "invalid_path",
            "The selected path is not valid UTF-8.",
        ));
    }
    Ok(canonical)
}

// A store recorded by a newer binary contains schema this build cannot
// read; rebuilding over it would destroy that data, so opening refuses
// and the caller decides between updating the app and setting it aside.
#[derive(Debug)]
enum StoreOpenError {
    NewerStore,
    Other(String),
}

async fn connect_store_pool(
    db_path: &Path,
    options: &SqliteConnectOptions,
) -> Result<SqlitePool, StoreOpenError> {
    let pool = sqlx::SqlitePool::connect_with(options.clone())
        .await
        .map_err(|error| {
            StoreOpenError::Other(format!("Could not connect to repository storage: {error}"))
        })?;
    let error = match sqlx::migrate!().run(&pool).await {
        Ok(()) => return Ok(pool),
        Err(error) => error,
    };
    pool.close().await;
    if matches!(error, sqlx::migrate::MigrateError::VersionMissing(_)) {
        return Err(StoreOpenError::NewerStore);
    }
    // A checksum mismatch means the embedded migration set diverged from the
    // one that wrote the store, e.g. after a migration squash. The store
    // holds saved repos, pins, settings, comments, and submissions plus
    // regenerable caches; set-aside keeps all of it in one fixed backup and
    // rebuilds rather than blocking startup.
    if !matches!(error, sqlx::migrate::MigrateError::VersionMismatch(_)) {
        return Err(StoreOpenError::Other(format!(
            "Could not migrate repository storage: {error}"
        )));
    }
    set_aside_store(db_path).map_err(|error| {
        StoreOpenError::Other(format!(
            "Could not set aside incompatible repository storage at {}: {error}",
            db_path.display()
        ))
    })?;
    let pool = sqlx::SqlitePool::connect_with(options.clone())
        .await
        .map_err(|error| {
            StoreOpenError::Other(format!("Could not connect to repository storage: {error}"))
        })?;
    sqlx::migrate!()
        .run(&pool)
        .await
        .map_err(|error| {
            StoreOpenError::Other(format!("Could not migrate repository storage: {error}"))
        })?;
    Ok(pool)
}

// The user never touches the store file: a newer-version store ends in an
// explicit choice, and Start fresh reuses the set-aside so the newer
// version can pick the data back up from the backup.
async fn newer_store_resolution(
    app: &tauri::App,
    db_path: &Path,
    options: &SqliteConnectOptions,
) -> Result<SqlitePool, String> {
    let start_fresh = app
        .dialog()
        .message(format!(
            "Repository storage {} was written by a newer version of WorktreeView. \
             Update the app to keep using it, or start fresh: the current store is \
             kept as {}.bak and a new one is created.",
            db_path.display(),
            db_path.display()
        ))
        .title("WorktreeView")
        .kind(MessageDialogKind::Warning)
        .buttons(MessageDialogButtons::OkCancelCustom(
            "Start fresh".to_string(),
            "Quit".to_string(),
        ))
        .blocking_show();
    if !start_fresh {
        // Nothing has been initialized yet, so quitting directly avoids a
        // second dialog from the setup error path.
        std::process::exit(0);
    }
    set_aside_store(db_path).map_err(|error| {
        format!(
            "Could not set aside incompatible repository storage at {}: {error}",
            db_path.display()
        )
    })?;
    match connect_store_pool(db_path, options).await {
        Ok(pool) => Ok(pool),
        Err(StoreOpenError::Other(message)) => Err(message),
        Err(StoreOpenError::NewerStore) => Err(format!(
            "Repository storage {} still reports a newer version after being \
             set aside",
            db_path.display()
        )),
    }
}

// At most one backup set exists at a time; a later reset overwrites the
// previous backup instead of accumulating files. Sidecars rename first so
// an interrupted set-aside never leaves a stale WAL beside a fresh store.
fn set_aside_store(db_path: &Path) -> std::io::Result<()> {
    for suffix in ["-wal", "-shm", ""] {
        let source = PathBuf::from(format!("{}{suffix}", db_path.display()));
        let backup = PathBuf::from(format!("{}{suffix}.bak", db_path.display()));
        if let Err(error) = std::fs::remove_file(&backup) {
            if error.kind() != std::io::ErrorKind::NotFound {
                return Err(error);
            }
        }
        if let Err(error) = std::fs::rename(&source, &backup) {
            if error.kind() != std::io::ErrorKind::NotFound {
                return Err(error);
            }
        }
    }
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let app = tauri::Builder::default()
        .manage(deep_link::PendingDeepLink::default())
        .plugin(
            // Registered first: a second launch hands itself over to the
            // running process here (Windows keys the handover mutex on the
            // app identifier), which is what keeps the endpoint owner to
            // exactly one process.
            tauri_plugin_single_instance::init(|app, args, _cwd| {
                show_main_window(app);
                if let Some(url) =
                    deep_link::deep_link_arg_from(args.into_iter().map(std::ffi::OsString::from))
                {
                    deep_link::deliver_warm_url(app, url);
                }
            }),
        )
        .plugin(tauri_plugin_deep_link::init())
        .plugin(
            // The file log is the support artifact: capped rolling files in
            // the app log dir, info level, never token secrets, note or
            // comment bodies, or Authorization headers.
            tauri_plugin_log::Builder::new()
                .targets([
                    tauri_plugin_log::Target::new(tauri_plugin_log::TargetKind::Stdout),
                    tauri_plugin_log::Target::new(tauri_plugin_log::TargetKind::LogDir { file_name: None }),
                ])
                .level(log::LevelFilter::Info)
                .max_file_size(1_000_000)
                .rotation_strategy(tauri_plugin_log::RotationStrategy::KeepSome(3))
                .build(),
        )
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(|app| {
            initialize(app).map_err(|error| {
                // Setup errors surface only as a stderr panic, which a
                // Windows release build has no console to show; without
                // this dialog an aborting startup looks like a silent
                // crash.
                app.dialog()
                    .message(error.clone())
                    .title("WorktreeView")
                    .blocking_show();
                error
            })?;
            // The tray is a convenience surface; a tray-less environment
            // (headless test session, stripped desktop) still runs and
            // serves the endpoint, and Quit stays reachable there only by
            // stopping the process (on macOS the default app menu offers
            // it regardless).
            if let Err(error) = build_tray(app) {
                log::warn!("tray unavailable, the app keeps running without it: {error}");
            }
            log::info!("worktreeview {} started", app.package_info().version);
            Ok(())
        })
        .on_window_event(|window, event| {
            // Every close path hides instead of exiting: the loopback
            // endpoint must outlive the last window. Exit goes through the
            // tray menu's Quit (or the macOS app menu).
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                hide_main_window(window);
            }
        })
        .invoke_handler(tauri::generate_handler![
            open_repo,
            open_remote_repo,
            list_repos,
            list_worktrees,
            list_worktree_status,
            remove_repo,
            get_branch_inventory,
            fetch_project,
            fetch_review_objects,
            set_repo_pinned,
            set_repo_default_base,
            set_surface_pinned,
            list_refs,
            list_commits,
            describe_commit,
            list_review_changes,
            list_surfaces,
            list_attention,
            list_portal_reviews,
            list_portal_threads,
            get_portal_thread,
            search_portal,
            list_portal_activity,
            mark_activity_seen,
            list_requests,
            create_review_request,
            update_review_request,
            read_review_patch,
            read_review_file, read_review_file_bytes,
            open_review_file,
            open_url,
            take_pending_deep_link,
            resolve_deep_link,
            open_log_dir,
            get_settings,
            set_settings,
            get_autostart_enabled,
            set_autostart_enabled,
            get_update_status,
            check_for_updates,
            install_update,
            restart_app,
            list_server_connections,
            save_server_connection,
            delete_server_connection,
            add_server_project,
            remove_server_project,
            set_server_project_pinned,
            list_agent_tokens,
            create_agent_token,
            delete_agent_token,
            get_mcp_status,
            restart_mcp,
            list_skill_targets,
            install_skill_target,
            set_skill_prompt,
            create_comment,
            list_comments,
            list_canvas_docs,
            list_submissions,
            reply_comment,
            set_comment_resolved,
            edit_comment,
            delete_comment,
            match_comment_anchors
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application");
    app.run(|app_handle, event| {
        // A Dock click on the running app sends reopen, not a second launch.
        // It is answered whether or not a window counts as visible: inside
        // the fullscreen exit span the window is on screen but transparent,
        // and the click must still cancel the pending hide.
        #[cfg(target_os = "macos")]
        if let tauri::RunEvent::Reopen { .. } = event {
            show_main_window(app_handle);
        }
        if let tauri::RunEvent::Exit = event {
            // Best-effort: stop the loopback listener so the server task
            // removes the config file; nothing joins the task. A
            // restart holding the owner lock is skipped rather than
            // waited on: the exiting process takes the listener down
            // regardless.
            if let Some(owner) = app_handle.try_state::<transport::ListenerOwner>() {
                if let Ok(mut owned) = owner.0.try_lock() {
                    if let Some(endpoint) = owned.take() {
                        endpoint.shutdown();
                    }
                }
            }
        }
    });
}

// Every show bumps this counter, and a delayed hide acts only while no show
// happened since it was scheduled: a reopen inside the fullscreen exit span
// stays open. A fullscreen-exit close bumps too, superseding any earlier
// close's callback, so a close after that reopen still ends hidden once the
// exit animation finishes.
static SHOW_GENERATION: AtomicU64 = AtomicU64::new(0);

// True from a fullscreen-exit close until its callback runs. AppKit ignores
// hide() during the exit animation (is_fullscreen() is already false by
// then), so a second close in that span must take the delayed path instead
// of the immediate one a plain visible window takes.
#[cfg(target_os = "macos")]
static FULLSCREEN_EXIT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(target_os = "macos")]
fn fullscreen_exit_pending() -> bool {
    FULLSCREEN_EXIT.load(Ordering::Relaxed)
}

#[cfg(not(target_os = "macos"))]
fn fullscreen_exit_pending() -> bool {
    false
}

// On macOS a fullscreen window hidden in place leaves its Space behind as an
// empty black screen, and show() cannot bring it back. Leave fullscreen first
// and hide after the exit animation: is_fullscreen() turns false at once and a
// hide during the animation is ignored, so the wait is a fixed span. The
// window stays transparent meanwhile; show_main_window restores it.
fn hide_main_window(window: &tauri::Window) {
    if !window.is_fullscreen().unwrap_or(false) && !fullscreen_exit_pending() {
        let _ = window.hide();
        return;
    }
    #[cfg(target_os = "macos")]
    {
        set_window_alpha(window.ns_window().ok(), 0.0);
        FULLSCREEN_EXIT.store(true, Ordering::Relaxed);
    }
    let _ = window.set_fullscreen(false);
    let scheduled_at = SHOW_GENERATION.fetch_add(1, Ordering::Relaxed) + 1;
    let window = window.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(1200));
        let target = window.clone();
        let _ = window.run_on_main_thread(move || {
            if SHOW_GENERATION.load(Ordering::Relaxed) == scheduled_at {
                let _ = target.hide();
                // A superseded callback clears nothing: the close that took
                // over the schedule clears the flag when it hides.
                #[cfg(target_os = "macos")]
                FULLSCREEN_EXIT.store(false, Ordering::Relaxed);
            }
        });
    });
}

#[cfg(target_os = "macos")]
fn set_window_alpha(ns_window: Option<*mut std::ffi::c_void>, alpha: f64) {
    let Some(ptr) = ns_window.filter(|ptr| !ptr.is_null()) else {
        return;
    };
    // SAFETY: Tauri hands out the live NSWindow of this window, and every
    // caller runs on the main thread.
    let ns_window = unsafe { &*ptr.cast::<objc2_app_kit::NSWindow>() };
    ns_window.setAlphaValue(alpha);
}

// Reveal and raise the main window; shared by the tray click, the tray
// menu's Open item, second-launch forwarding and the macOS reopen event.
fn show_main_window(app: &tauri::AppHandle) {
    SHOW_GENERATION.fetch_add(1, Ordering::Relaxed);
    if let Some(window) = app.get_webview_window("main") {
        #[cfg(target_os = "macos")]
        {
            let target = window.clone();
            let _ = window.run_on_main_thread(move || {
                set_window_alpha(target.ns_window().ok(), 1.0);
            });
        }
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

// The window starts hidden (tauri.conf.json) so the native frame never
// paints the static config color: the persisted theme resolves against the
// OS scheme first, the frame takes its surface color, then the window
// shows. The webview's own boot style keeps covering the html until the
// frontend applies the theme.
fn apply_boot_theme(app: &tauri::App, theme: store::Theme) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    let resolved = match theme {
        store::Theme::Light => tauri::Theme::Light,
        store::Theme::Dark => tauri::Theme::Dark,
        store::Theme::System => window.theme().unwrap_or(tauri::Theme::Dark),
    };
    let (red, green, blue) = match resolved {
        tauri::Theme::Light => (238, 240, 244),
        _ => (21, 25, 33),
    };
    let _ = window.set_background_color(Some(tauri::window::Color(red, green, blue, 255)));
    let _ = window.show();
}

// The tray is the resident-mode control surface: Open reveals the hidden
// window, the disabled status item mirrors the live listener, and Quit is
// the tray's exit (alongside the macOS app menu). Built after initialize
// so the status handle exists; a failure only costs the surface, never the
// endpoint.
fn build_tray(app: &tauri::App) -> Result<(), tauri::Error> {
    let status = app.state::<transport::McpStatusHandle>();
    let open = MenuItem::with_id(app, "open", "Open WorktreeView", true, None::<&str>)?;
    let status_item = MenuItem::with_id(
        app,
        "agent-api-status",
        transport::tray_status_line(&status.lock_status()),
        false,
        None::<&str>,
    )?;
    let check_updates = MenuItem::with_id(app, "check-updates", "Check for updates", true, None::<&str>)?;
    let separator = PredefinedMenuItem::separator(app)?;
    let quit = MenuItem::with_id(app, "quit", "Quit WorktreeView", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&open, &status_item, &separator, &check_updates, &quit])?;
    TrayIconBuilder::with_id("main")
        .icon(app.default_window_icon().expect("bundled window icon").clone())
        .tooltip("WorktreeView")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "open" => show_main_window(app),
            "check-updates" => updates::check_from_tray(app.clone()),
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main_window(tray.app_handle());
            }
        })
        .build(app)?;
    app.manage(TrayStatusItem(status_item));
    Ok(())
}

// Dev builds run from their own checkout's target directory, so the binary's
// folder identifies the checkout. The derived key must be stable across runs
// and toolchain updates, which rules out DefaultHasher; FNV-1a is the same
// deterministic hash the comment anchor uses.
fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn checkout_store_key(exe_dir: &Path) -> String {
    format!("{:016x}", fnv1a64(exe_dir.to_string_lossy().to_ascii_lowercase().as_bytes()))
}

// A readable checkout label when the binary sits in the standard
// `<checkout>/src-tauri/target/debug` layout; the hash stays the uniqueness
// guarantee for every other layout.
fn checkout_label(exe_dir: &Path) -> Option<String> {
    fn named(path: &Path, expected: &str) -> bool {
        path.file_name().and_then(|name| name.to_str()) == Some(expected)
    }
    let mut ancestors = exe_dir.ancestors();
    if !named(ancestors.next()?, "debug")
        || !named(ancestors.next()?, "target")
        || !named(ancestors.next()?, "src-tauri")
    {
        return None;
    }
    let label: String = ancestors
        .next()?
        .file_name()?
        .to_str()?
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') { c } else { '-' })
        .collect();
    Some(label)
}

fn initialize(app: &tauri::App) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    if deep_link::should_register_runtime(
        true,
        cfg!(debug_assertions),
        std::env::var_os("APPIMAGE").is_some(),
        updates::store_managed(),
    ) {
        use tauri_plugin_deep_link::DeepLinkExt;
        if let Err(error) = app.deep_link().register_all() {
            log::warn!("deep-link runtime registration skipped: {error}");
        }
    }
    {
        use tauri_plugin_deep_link::DeepLinkExt;
        let cold_url = app
            .deep_link()
            .get_current()
            .ok()
            .flatten()
            .and_then(|urls| {
                urls.into_iter()
                    .map(|url| url.to_string())
                    .filter(|url| deep_link::has_scheme_prefix(url))
                    .last()
            })
            .or_else(|| deep_link::deep_link_arg_from(std::env::args_os()));
        if let Some(url) = cold_url {
            app.state::<deep_link::PendingDeepLink>().record_cold(url);
        }
        let handle = app.handle().clone();
        app.deep_link().on_open_url(move |event| {
            let url = event
                .urls()
                .into_iter()
                .map(|url| url.to_string())
                .filter(|url| deep_link::has_scheme_prefix(url))
                .last();
            if let Some(url) = url {
                show_main_window(&handle);
                deep_link::deliver_warm_url(&handle, url);
            }
        });
    }
    let home_root = app
        .path()
        .home_dir()
        .map_err(|error| format!("Could not resolve the user home directory: {error}"))?;
    let data_dir = home::resolve_home(
        home::home_arg_from(std::env::args_os()).as_deref(),
        std::env::var(home::HOME_ENV_VAR).ok().as_deref(),
        &home_root,
        cfg!(debug_assertions),
    );
    std::fs::create_dir_all(&data_dir)
        .map_err(|error| format!("Could not create application home directory: {error}"))?;
    // Every parallel dev checkout gets its own store: the binary runs from
    // that checkout's target directory, so a per-checkout name keeps two
    // worktrees (which may carry different schema versions) from trading
    // migration skew through one shared dev store.
    let db_name = if cfg!(debug_assertions) {
        let exe = std::env::current_exe()
            .map_err(|error| format!("Could not locate the running binary: {error}"))?;
        let exe_dir = exe.parent().unwrap_or_else(|| exe.as_path());
        let key = checkout_store_key(exe_dir);
        match checkout_label(exe_dir) {
            Some(label) if !label.is_empty() => format!("worktreeview-dev-{label}-{key}.sqlite3"),
            _ => format!("worktreeview-dev-{key}.sqlite3"),
        }
    } else {
        "worktreeview.sqlite3".to_string()
    };
    // Upgrades from pre-home releases find their store in the old per-OS
    // app data directory and move it in once; the old directory stays as a
    // backup. Nothing to migrate is the normal case for fresh installs.
    if let Ok(legacy_dir) = app.path().app_data_dir() {
        home::migrate_legacy_store(&legacy_dir, &data_dir, &db_name);
    }
    home::publish_skill_bundle(&data_dir)
        .map_err(|error| format!("Could not publish the agent skill into the home: {error}"))?;
    let db_path = data_dir.join(db_name);
    let options = SqliteConnectOptions::new()
        .filename(&db_path)
        .create_if_missing(true);
    let pool = tauri::async_runtime::block_on(async {
        let pool = match connect_store_pool(&db_path, &options).await {
            Ok(pool) => pool,
            Err(StoreOpenError::NewerStore) => {
                newer_store_resolution(app, &db_path, &options).await?
            }
            Err(StoreOpenError::Other(message)) => return Err(message),
        };
        store::normalize_stored_paths(&pool).await.map_err(|error| {
            format!("Could not normalize stored repository paths: {error}")
        })?;
        Ok::<_, String>(pool)
    })?;
    let settings = tauri::async_runtime::block_on(store::get_settings_in_pool(&pool))
        .map_err(|error| format!("Could not read settings: {}", error.message))?;
    apply_boot_theme(app, settings.theme.clone());
    app.manage(AppState { pool: pool.clone() });
    let app_handle = app.handle().clone();
    let arrivals: transport::ArrivalSink = Arc::new(move |arrival| {
        let _ = app_handle.emit("submission-received", arrival);
    });
    let refresh_app_handle = app.handle().clone();
    let refreshes: transport::RefreshSink = Arc::new(move |repo_path| {
        let _ = refresh_app_handle.emit(
            "project-refreshed",
            serde_json::json!({ "repo_path": repo_path }),
        );
    });
    let comment_app_handle = app.handle().clone();
    let comment_changes: transport::CommentSink = Arc::new(move |change| {
        let _ = comment_app_handle.emit("comment-changed", change);
    });
    // The request engine fires this sink centrally after every mutation
    // (the MCP tools and the human IPC commands): the open app's review
    // header and attention surfaces follow without polling.
    let request_app_handle = app.handle().clone();
    let request_changes: transport::RequestChangeSink = Arc::new(move |change| {
        let _ = request_app_handle.emit("review-request-changed", change);
    });
    let config = transport::ListenerConfig {
        enabled: settings.mcp_enabled,
        address: settings.mcp_listen_address.clone(),
        port: settings.mcp_port,
    };
    // One status handle and one set of surroundings serve every listener
    // start, boot or restart: get_mcp_status readers never hold a stale
    // object, and the restart command rebuilds the listener with the same
    // sinks and data directory.
    let status = transport::McpStatusHandle::for_config(&config);
    status.set_paths(&data_dir);
    let deps = transport::TransportDeps {
        data_dir,
        arrivals,
        refreshes: Arc::clone(&refreshes),
        comment_changes,
        request_changes,
    };
    // A failed bind is a normal, user-visible condition (a configured port
    // collision): the app starts and the Settings MCP section shows the
    // error instead of startup failing.
    let endpoint = tauri::async_runtime::block_on(transport::start(
        pool.clone(),
        deps.clone(),
        config,
        status.clone(),
    ))
    .map_err(|error| format!("Could not start the agent endpoint: {error}"))?;
    app.manage(refreshes);
    app.manage(deps);
    app.manage(status);
    app.manage(transport::ListenerOwner(tokio::sync::Mutex::new(endpoint)));
    app.manage(updates::UpdateState(std::sync::Mutex::new(
        updates::UpdateStatus::new("idle"),
    )));
    app.manage(updates::PendingUpdate(std::sync::Mutex::new(None)));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::plain_path;
    use super::{
        checkout_label, checkout_store_key, connect_store_pool, set_aside_store, StoreOpenError,
        SqliteConnectOptions,
    };
    use std::path::{Path, PathBuf};

    fn layout_path(parts: &[&str]) -> PathBuf {
        parts.iter().collect::<PathBuf>()
    }

    #[test]
    fn checkout_store_key_is_stable_and_case_insensitive() {
        let dir = layout_path(&["base", "X", "src-tauri", "target", "debug"]);
        assert_eq!(checkout_store_key(&dir), checkout_store_key(&dir));
        let upper = layout_path(&["BASE", "X", "SRC-TAURI", "TARGET", "DEBUG"]);
        assert_eq!(checkout_store_key(&dir), checkout_store_key(&upper));
        let other = layout_path(&["base", "worktree-ai", "src-tauri", "target", "debug"]);
        assert_ne!(checkout_store_key(&dir), checkout_store_key(&other));
    }

    #[test]
    fn checkout_label_reads_the_standard_dev_layout() {
        let dir = layout_path(&["base", "X", "src-tauri", "target", "debug"]);
        assert_eq!(checkout_label(&dir).as_deref(), Some("X"));
        // Non-standard layouts fall back to the hash-only name.
        let plain = layout_path(&["base", "debug"]);
        assert_eq!(checkout_label(&plain), None);
        let no_crate = layout_path(&["base", "X", "target", "debug"]);
        assert_eq!(checkout_label(&no_crate), None);
    }

    #[test]
    fn verbatim_prefixes_are_stripped() {
        assert_eq!(
            plain_path(Path::new(r"\\?\C:\repos\demo")),
            PathBuf::from(r"C:\repos\demo")
        );
        assert_eq!(
            plain_path(Path::new(r"\\?\UNC\server\share\demo")),
            PathBuf::from(r"\\server\share\demo")
        );
        assert_eq!(plain_path(Path::new("/tmp/demo")), PathBuf::from("/tmp/demo"));
    }

    #[test]
    fn overlong_unc_paths_stay_verbatim() {
        let deep = format!(r"\\?\UNC\server\share\{}", "a/".repeat(200));
        assert_eq!(plain_path(Path::new(&deep)), PathBuf::from(&deep));
    }

    // A store from the pre-squash migration set: version 1 recorded
    // under a description and checksum the embedded baseline cannot
    // match, with tables the current schema does not define.
    async fn seed_presquash_store(options: &SqliteConnectOptions) {
        let old = sqlx::SqlitePool::connect_with(options.clone()).await.unwrap();
        sqlx::query("CREATE TABLE repos (id INTEGER PRIMARY KEY)")
            .execute(&old)
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE _sqlx_migrations (version BIGINT PRIMARY KEY, \
             description TEXT NOT NULL, installed_on TIMESTAMP NOT NULL \
             DEFAULT CURRENT_TIMESTAMP, success BOOLEAN NOT NULL, \
             checksum BLOB NOT NULL, execution_time BIGINT NOT NULL)",
        )
        .execute(&old)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO _sqlx_migrations \
             (version, description, success, checksum, execution_time) \
             VALUES (1, 'repos', 1, X'00', 0)",
        )
        .execute(&old)
        .await
        .unwrap();
        old.close().await;
    }

    #[tokio::test]
    async fn mismatched_store_is_backed_up_and_rebuilt() {
        let dir = crate::testutil::test_path("store-reset");
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("worktreeview.sqlite3");
        let options = SqliteConnectOptions::new()
            .filename(&db_path)
            .create_if_missing(true);
        seed_presquash_store(&options).await;

        let pool = connect_store_pool(&db_path, &options).await.unwrap();
        let versions: Vec<(i64,)> =
            sqlx::query_as("SELECT version FROM _sqlx_migrations ORDER BY version")
                .fetch_all(&pool)
                .await
                .unwrap();
        // The embedded set: the consolidated baseline plus 0002 through 0010.
        assert_eq!(versions.len(), 10);
        sqlx::query("SELECT path, name, last_opened_at, created_at FROM repos LIMIT 1")
            .fetch_all(&pool)
            .await
            .unwrap();
        pool.close().await;

        let backup = SqliteConnectOptions::new()
            .filename(dir.join("worktreeview.sqlite3.bak"));
        let preserved: Vec<(i64,)> =
            sqlx::query_as("SELECT version FROM _sqlx_migrations ORDER BY version")
                .fetch_all(&sqlx::SqlitePool::connect_with(backup).await.unwrap())
                .await
                .unwrap();
        assert_eq!(preserved, vec![(1,)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn repeated_mismatch_overwrites_the_backup() {
        let dir = crate::testutil::test_path("store-reset-overwrite");
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("worktreeview.sqlite3");
        let options = SqliteConnectOptions::new()
            .filename(&db_path)
            .create_if_missing(true);
        seed_presquash_store(&options).await;

        connect_store_pool(&db_path, &options)
            .await
            .unwrap()
            .close()
            .await;

        // Corrupt the live store's recorded checksum to force a second
        // mismatch through the same path.
        let live = sqlx::SqlitePool::connect_with(options.clone()).await.unwrap();
        sqlx::query("UPDATE _sqlx_migrations SET checksum = X'7f' WHERE version = 1")
            .execute(&live)
            .await
            .unwrap();
        live.close().await;

        let pool = connect_store_pool(&db_path, &options).await.unwrap();
        pool.close().await;

        let backups: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_str().unwrap().to_string())
            .filter(|name| name.contains(".bak"))
            .collect();
        assert_eq!(backups, vec!["worktreeview.sqlite3.bak"]);
        let backup = SqliteConnectOptions::new()
            .filename(dir.join("worktreeview.sqlite3.bak"));
        let preserved: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM _sqlx_migrations")
                .fetch_one(&sqlx::SqlitePool::connect_with(backup).await.unwrap())
                .await
                .unwrap();
        // The overwritten backup held the first rebuilt store: the full
        // embedded migration set.
        assert_eq!(preserved.0, 10);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // A store recorded by a version this build predates: a migration
    // version beyond the embedded set, with its own marker table.
    async fn seed_future_store(options: &SqliteConnectOptions) {
        let future = sqlx::SqlitePool::connect_with(options.clone()).await.unwrap();
        sqlx::query(
            "CREATE TABLE _sqlx_migrations (version BIGINT PRIMARY KEY, \
             description TEXT NOT NULL, installed_on TIMESTAMP NOT NULL \
             DEFAULT CURRENT_TIMESTAMP, success BOOLEAN NOT NULL, \
             checksum BLOB NOT NULL, execution_time BIGINT NOT NULL)",
        )
        .execute(&future)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO _sqlx_migrations \
             (version, description, success, checksum, execution_time) \
             VALUES (99, 'from-the-future', 1, X'00', 0)",
        )
        .execute(&future)
        .await
        .unwrap();
        future.close().await;
    }

    #[tokio::test]
    async fn store_from_newer_version_refuses_untouched() {
        let dir = crate::testutil::test_path("store-reset-refusal");
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("worktreeview.sqlite3");
        let options = SqliteConnectOptions::new()
            .filename(&db_path)
            .create_if_missing(true);
        seed_future_store(&options).await;

        let error = connect_store_pool(&db_path, &options).await.unwrap_err();
        assert!(matches!(error, StoreOpenError::NewerStore));
        assert!(!dir.join("worktreeview.sqlite3.bak").exists());

        let untouched: Vec<(i64,)> =
            sqlx::query_as("SELECT version FROM _sqlx_migrations ORDER BY version")
                .fetch_all(&sqlx::SqlitePool::connect_with(options).await.unwrap())
                .await
                .unwrap();
        assert_eq!(untouched, vec![(99,)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Start fresh consents to the same set-aside the checksum path uses,
    // so this build rebuilds while the newer version keeps its data.
    #[tokio::test]
    async fn newer_store_is_set_aside_and_rebuilt_after_consent() {
        let dir = crate::testutil::test_path("store-reset-newer");
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("worktreeview.sqlite3");
        let options = SqliteConnectOptions::new()
            .filename(&db_path)
            .create_if_missing(true);
        seed_future_store(&options).await;

        let error = connect_store_pool(&db_path, &options).await.unwrap_err();
        assert!(matches!(error, StoreOpenError::NewerStore));

        set_aside_store(&db_path).unwrap();

        let pool = connect_store_pool(&db_path, &options).await.unwrap();
        let versions: Vec<(i64,)> =
            sqlx::query_as("SELECT version FROM _sqlx_migrations ORDER BY version")
                .fetch_all(&pool)
                .await
                .unwrap();
        // The rebuilt store carries the full embedded migration set.
        assert_eq!(versions.len(), 10);
        sqlx::query("SELECT path, name, last_opened_at, created_at FROM repos LIMIT 1")
            .fetch_all(&pool)
            .await
            .unwrap();
        pool.close().await;

        let backup = SqliteConnectOptions::new()
            .filename(dir.join("worktreeview.sqlite3.bak"));
        let preserved: Vec<(i64,)> =
            sqlx::query_as("SELECT version FROM _sqlx_migrations ORDER BY version")
                .fetch_all(&sqlx::SqlitePool::connect_with(backup).await.unwrap())
                .await
                .unwrap();
        assert_eq!(preserved, vec![(99,)]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
