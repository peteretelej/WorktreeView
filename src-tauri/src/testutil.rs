use sqlx::{sqlite::SqlitePoolOptions, SqlitePool};
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

pub(crate) async fn test_pool() -> SqlitePool {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::migrate!().run(&pool).await.unwrap();
    pool
}

// Temp-file-backed multi-connection pool for concurrency tests: test_pool()
// uses max_connections(1) on sqlite::memory:, which serializes queries in the
// pool and cannot trigger SQLite lock races.
pub(crate) struct TempPool {
    pub(crate) pool: SqlitePool,
    path: PathBuf,
}

impl TempPool {
    pub(crate) async fn new(label: &str, max_connections: u32) -> Self {
        let path = test_path(label).with_extension("sqlite3");
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(max_connections)
            .connect_with(options)
            .await
            .unwrap();
        sqlx::migrate!().run(&pool).await.unwrap();
        Self { pool, path }
    }

    pub(crate) async fn close(self) {
        self.pool.close().await;
    }
}

impl Drop for TempPool {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        for suffix in ["-wal", "-shm"] {
            let mut sidecar = self.path.as_os_str().to_os_string();
            sidecar.push(suffix);
            let _ = std::fs::remove_file(PathBuf::from(sidecar));
        }
    }
}

// The repo-scoped tables reference repos(path); production flows always
// have the parent row from open_repo, so tests persisting rows for a path
// seed it first.
pub(crate) async fn seed_repo(pool: &SqlitePool, path: &str) {
    sqlx::query(
        "INSERT OR IGNORE INTO repos (path, name, last_opened_at, created_at) \
         VALUES (?, 'test', 1, 1)",
    )
    .bind(path)
    .execute(pool)
    .await
    .unwrap();
}

pub(crate) fn test_path(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "worktreeview-{label}-{}-{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ))
}

const GIT_ENV_OVERRIDES: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
];

fn clean_git_command(path: &Path) -> StdCommand {
    let mut command = StdCommand::new("git");
    for key in GIT_ENV_OVERRIDES {
        command.env_remove(key);
    }
    command.arg("-C").arg(path);
    command
}

pub(crate) fn test_git(path: &Path, args: &[&str]) {
    let output = clean_git_command(path).args(args).output().unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

pub(crate) fn test_repo(label: &str) -> PathBuf {
    let path = test_path(label);
    std::fs::create_dir(&path).unwrap();
    test_git(&path, &["init", "--quiet"]);
    test_git(&path, &["config", "user.name", "WorktreeView Tests"]);
    test_git(&path, &["config", "user.email", "tests@example.com"]);
    std::fs::write(path.join("tracked.txt"), "original\n").unwrap();
    test_git(&path, &["add", "tracked.txt"]);
    test_git(&path, &["commit", "--quiet", "-m", "initial"]);
    path
}

pub(crate) fn test_rev_parse(path: &Path, revision: &str) -> String {
    let output = clean_git_command(path)
        .args(["rev-parse", revision])
        .output()
        .unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}
