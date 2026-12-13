use crate::git::CommitInfo;
use sqlx::{Row, SqlitePool};
use std::collections::HashMap;

// History cache keyed by resolved SHAs: a branch move changes the resolved
// start SHA, so the key changes and freshness needs no TTLs or invalidation.
// Reads and writes are optimizations: any failure degrades to a cache miss
// or a dropped write, never an error surfaced to the caller. Only
// `carry_repo_path` propagates, because it runs inside startup
// normalization, which owns the error contract.

pub(crate) struct CachedLogPage {
    pub(crate) commits: Vec<CommitInfo>,
    pub(crate) has_more: bool,
    pub(crate) has_refs: bool,
}

pub(crate) async fn lookup_log_page(
    pool: &SqlitePool,
    repo_path: &str,
    start_sha: &str,
    against_sha: &str,
    skip: u32,
    limit: usize,
) -> Option<CachedLogPage> {
    let Some(Some(row)) = sqlx::query(
        "SELECT commit_shas, commit_refs, has_more FROM log_pages \
         WHERE repo_path = ? AND start_sha = ? AND against_sha = ? AND skip = ? AND limit_value = ?",
    )
    .bind(repo_path)
    .bind(start_sha)
    .bind(against_sha)
    .bind(skip)
    .bind(limit as i64)
    .fetch_optional(pool)
    .await
    .ok() else {
        return None;
    };
    let has_more = row.try_get::<i64, _>("has_more").ok()? != 0;
    let commit_shas: String = row.try_get("commit_shas").ok()?;
    let commit_refs_json: String = row.try_get("commit_refs").ok()?;
    let shas: Vec<String> = serde_json::from_str(&commit_shas).ok()?;
    let has_refs = !commit_refs_json.is_empty();
    let commit_refs: HashMap<String, Vec<String>> = if has_refs {
        serde_json::from_str(&commit_refs_json).ok()?
    } else {
        HashMap::new()
    };
    let mut commits = Vec::with_capacity(shas.len());
    for sha in &shas {
        let Some(Some(row)) =
            sqlx::query("SELECT subject, author, date, parents FROM commits WHERE sha = ?")
                .bind(sha)
                .fetch_optional(pool)
                .await
                .ok()
        else {
            return None;
        };
        let parents: String = row.try_get("parents").ok()?;
        commits.push(CommitInfo {
            sha: sha.clone(),
            subject: row.try_get("subject").ok()?,
            author: row.try_get("author").ok()?,
            date: row.try_get("date").ok()?,
            refs: commit_refs.get(sha).cloned().unwrap_or_default(),
            parents: serde_json::from_str(&parents).ok()?,
            default_base_ancestor: false,
        });
    }
    Some(CachedLogPage {
        commits,
        has_more,
        has_refs,
    })
}

pub(crate) async fn store_log_page(
    pool: &SqlitePool,
    repo_path: &str,
    start_sha: &str,
    against_sha: &str,
    skip: u32,
    limit: usize,
    commits: &[CommitInfo],
    has_more: bool,
) {
    let Ok(commit_shas) = serde_json::to_string(
        &commits
            .iter()
            .map(|commit| commit.sha.as_str())
            .collect::<Vec<_>>(),
    ) else {
        return;
    };
    let commit_refs_map: HashMap<&str, &[String]> = commits
        .iter()
        .filter(|commit| !commit.refs.is_empty())
        .map(|commit| (commit.sha.as_str(), commit.refs.as_slice()))
        .collect();
    let Ok(commit_refs) = serde_json::to_string(&commit_refs_map) else {
        return;
    };
    let mut parents_json = Vec::with_capacity(commits.len());
    for commit in commits {
        let Ok(parents) = serde_json::to_string(&commit.parents) else {
            return;
        };
        parents_json.push(parents);
    }
    let Ok(mut tx) = pool.begin().await else {
        return;
    };
    let result: Result<(), sqlx::Error> = async {
        for (commit, parents) in commits.iter().zip(parents_json.iter()) {
            // Commit rows hold only immutable content-addressed fields;
            // repo-scoped decorations live on `log_pages.commit_refs`.
            sqlx::query(
                "INSERT INTO commits (sha, subject, author, date, refs, parents) \
                 VALUES (?, ?, ?, ?, '[]', ?) \
                 ON CONFLICT(sha) DO NOTHING",
            )
            .bind(&commit.sha)
            .bind(&commit.subject)
            .bind(&commit.author)
            .bind(&commit.date)
            .bind(parents)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query(
            "INSERT INTO log_pages \
             (repo_path, start_sha, against_sha, skip, limit_value, commit_shas, commit_refs, has_more) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(repo_path, start_sha, against_sha, skip, limit_value) DO UPDATE SET \
             commit_shas = excluded.commit_shas, \
             commit_refs = excluded.commit_refs, \
             has_more = excluded.has_more",
        )
        .bind(repo_path)
        .bind(start_sha)
        .bind(against_sha)
        .bind(skip)
        .bind(limit as i64)
        .bind(commit_shas)
        .bind(commit_refs)
        .bind(i64::from(has_more))
        .execute(&mut *tx)
        .await?;
        Ok(())
    }
    .await;
    if result.is_ok() {
        let _ = tx.commit().await;
    } else {
        let _ = tx.rollback().await;
    }
}

pub(crate) async fn lookup_marks(
    pool: &SqlitePool,
    shas: &[String],
    against_sha: &str,
) -> Option<Vec<bool>> {
    let mut flags = Vec::with_capacity(shas.len());
    for sha in shas {
        let Some(Some(non_ancestor)) = sqlx::query_scalar::<_, i64>(
            "SELECT non_ancestor FROM ancestry_marks WHERE commit_sha = ? AND against_sha = ?",
        )
        .bind(sha)
        .bind(against_sha)
        .fetch_optional(pool)
        .await
        .ok() else {
            return None;
        };
        flags.push(non_ancestor != 0);
    }
    Some(flags)
}

pub(crate) async fn store_marks(
    pool: &SqlitePool,
    shas: &[String],
    against_sha: &str,
    non_ancestors: &[bool],
) {
    if shas.is_empty() || non_ancestors.is_empty() {
        return;
    }
    let Ok(mut tx) = pool.begin().await else {
        return;
    };
    let result: Result<(), sqlx::Error> = async {
        for (sha, non_ancestor) in shas.iter().zip(non_ancestors) {
            sqlx::query(
                "INSERT INTO ancestry_marks (commit_sha, against_sha, non_ancestor) \
                 VALUES (?, ?, ?) \
                 ON CONFLICT(commit_sha, against_sha) DO UPDATE SET \
                 non_ancestor = excluded.non_ancestor",
            )
            .bind(sha)
            .bind(against_sha)
            .bind(i64::from(*non_ancestor))
            .execute(&mut *tx)
            .await?;
        }
        Ok(())
    }
    .await;
    if result.is_ok() {
        let _ = tx.commit().await;
    } else {
        let _ = tx.rollback().await;
    }
}

// Re-key repo-scoped cache rows when normalize_stored_paths rewrites a
// verbatim path. Plain-path rows win if both forms exist, matching that
// function's repos-table precedent.
pub(crate) async fn carry_repo_path(
    conn: &mut sqlx::SqliteConnection,
    old_path: &str,
    new_path: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT OR IGNORE INTO log_pages \
         (repo_path, start_sha, against_sha, skip, limit_value, commit_shas, commit_refs, has_more) \
         SELECT ?, start_sha, against_sha, skip, limit_value, commit_shas, commit_refs, has_more \
         FROM log_pages WHERE repo_path = ?",
    )
    .bind(new_path)
    .bind(old_path)
    .execute(&mut *conn)
    .await?;
    sqlx::query("DELETE FROM log_pages WHERE repo_path = ?")
        .bind(old_path)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{seed_repo, test_pool};

    fn commit(sha: &str, subject: &str) -> CommitInfo {
        CommitInfo {
            sha: sha.into(),
            subject: subject.into(),
            author: "A U Thor".into(),
            date: "2026-01-02T03:04:05+00:00".into(),
            refs: if subject == "decorated" {
                vec!["refs/heads/main".into()]
            } else {
                Vec::new()
            },
            parents: Vec::new(),
            default_base_ancestor: false,
        }
    }

    #[tokio::test]
    async fn log_pages_round_trip_with_marks() {
        let pool = test_pool().await;
        seed_repo(&pool, "/repo").await;
        seed_repo(&pool, "/other").await;
        let commits = [
            commit(&"a".repeat(40), "decorated"),
            commit(&"b".repeat(40), "plain"),
        ];
        assert!(lookup_log_page(&pool, "/repo", &"a".repeat(40), "", 0, 2)
            .await
            .is_none());

        store_log_page(&pool, "/repo", &"a".repeat(40), "", 0, 2, &commits, true).await;
        let non_ancestors = [false, true];
        store_marks(
            &pool,
            &[commits[0].sha.clone(), commits[1].sha.clone()],
            &"c".repeat(40),
            &non_ancestors,
        )
        .await;

        let cached = lookup_log_page(&pool, "/repo", &"a".repeat(40), "", 0, 2)
            .await
            .unwrap();
        assert!(cached.has_more);
        assert!(cached.has_refs);
        assert_eq!(cached.commits.len(), 2);
        assert_eq!(cached.commits[0].sha, commits[0].sha);
        assert_eq!(cached.commits[0].refs, ["refs/heads/main"]);
        assert_eq!(cached.commits[1].subject, "plain");

        let marks = lookup_marks(
            &pool,
            &[commits[0].sha.clone(), commits[1].sha.clone()],
            &"c".repeat(40),
        )
        .await
        .unwrap();
        assert_eq!(marks, [false, true]);

        // A different key misses, and missing mark rows read as incomplete.
        assert!(lookup_log_page(&pool, "/other", &"a".repeat(40), "", 0, 2)
            .await
            .is_none());
        assert!(
            lookup_marks(&pool, &[commits[0].sha.clone()], &"d".repeat(40))
                .await
                .is_none()
        );
        assert_eq!(
            lookup_marks(&pool, &[], &"c".repeat(40)).await,
            Some(Vec::new())
        );

        // Pages store payloads, not marks: an identical cached page without
        // `against` carries no ancestry flags.
        assert!(cached
            .commits
            .iter()
            .all(|commit| !commit.default_base_ancestor));
    }

    #[tokio::test]
    async fn stored_page_upsert_replaces_page_rows_and_ignores_commit_duplicates() {
        let pool = test_pool().await;
        seed_repo(&pool, "/repo").await;
        let sha = "a".repeat(40);
        let first = [commit(&sha, "original")];
        store_log_page(&pool, "/repo", &sha, "", 0, 1, &first, false).await;
        let reworded = [commit(&sha, "original")];
        store_log_page(&pool, "/repo", &sha, "", 0, 1, &reworded, true).await;

        let cached = lookup_log_page(&pool, "/repo", &sha, "", 0, 1)
            .await
            .unwrap();
        assert!(cached.has_more);
        assert!(cached.has_refs);
        assert_eq!(cached.commits[0].subject, "original");
    }

    #[tokio::test]
    async fn multi_repo_commit_decorations_stay_isolated_and_commits_refs_stays_empty() {
        let pool = test_pool().await;
        seed_repo(&pool, "/repo-a").await;
        seed_repo(&pool, "/repo-b").await;
        let sha = "a".repeat(40);
        let mut commit_a = commit(&sha, "shared");
        commit_a.refs = vec!["refs/heads/main".into(), "tag: refs/tags/v1".into()];
        let mut commit_b = commit(&sha, "shared");
        commit_b.refs = vec!["refs/heads/release".into()];

        store_log_page(&pool, "/repo-a", &sha, "", 0, 1, &[commit_a], false).await;
        store_log_page(&pool, "/repo-b", &sha, "", 0, 1, &[commit_b], false).await;

        let cached_a = lookup_log_page(&pool, "/repo-a", &sha, "", 0, 1)
            .await
            .unwrap();
        let cached_b = lookup_log_page(&pool, "/repo-b", &sha, "", 0, 1)
            .await
            .unwrap();
        assert!(cached_a.has_refs);
        assert!(cached_b.has_refs);
        assert_eq!(
            cached_a.commits[0].refs,
            ["refs/heads/main", "tag: refs/tags/v1"]
        );
        assert_eq!(cached_b.commits[0].refs, ["refs/heads/release"]);

        let stored_commit_refs: String =
            sqlx::query_scalar("SELECT refs FROM commits WHERE sha = ?")
                .bind(&sha)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(stored_commit_refs, "[]");
    }

    #[tokio::test]
    async fn store_log_page_rolls_back_atomically_on_foreign_key_error() {
        let pool = test_pool().await;
        let sha = "f".repeat(40);
        let commits = [commit(&sha, "decorated")];

        // `/missing-repo` is not registered in `repos`, so the `log_pages`
        // insert violates the foreign key; the `commits` insert must roll back
        // with it so no orphan rows remain.
        store_log_page(&pool, "/missing-repo", &sha, "", 0, 1, &commits, false).await;

        let commit_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM commits WHERE sha = ?")
            .bind(&sha)
            .fetch_one(&pool)
            .await
            .unwrap();
        let page_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM log_pages WHERE repo_path = '/missing-repo'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(commit_count, 0);
        assert_eq!(page_count, 0);
    }

    #[tokio::test]
    async fn migration_0012_clears_legacy_commit_refs_and_defaults_log_page_refs() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(sqlx::sqlite::SqliteConnectOptions::new())
            .await
            .unwrap();
        sqlx::raw_sql(include_str!("../migrations/0001_init.sql"))
            .execute(&pool)
            .await
            .unwrap();
        let sha = "e".repeat(40);
        sqlx::query(
            "INSERT INTO repos (path, name, last_opened_at, created_at) VALUES ('/repo', 'repo', 1, 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO commits (sha, subject, author, date, refs, parents) \
             VALUES (?, 'legacy', 'A', '2026-01-01T00:00:00Z', '[\"HEAD -> refs/heads/main\"]', '[]')",
        )
        .bind(&sha)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO log_pages (repo_path, start_sha, against_sha, skip, limit_value, commit_shas, has_more) \
             VALUES ('/repo', ?, '', 0, 1, ?, 0)",
        )
        .bind(&sha)
        .bind(format!("[\"{sha}\"]"))
        .execute(&pool)
        .await
        .unwrap();

        sqlx::raw_sql(include_str!("../migrations/0012_log_page_refs.sql"))
            .execute(&pool)
            .await
            .unwrap();

        let stored_refs: String = sqlx::query_scalar("SELECT refs FROM commits WHERE sha = ?")
            .bind(&sha)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stored_refs, "[]");
        let stored_page_refs: String =
            sqlx::query_scalar("SELECT commit_refs FROM log_pages WHERE repo_path = '/repo'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(stored_page_refs, "");
        let cached = lookup_log_page(&pool, "/repo", &sha, "", 0, 1)
            .await
            .unwrap();
        assert!(!cached.has_refs);
        assert!(cached.commits[0].refs.is_empty());
    }
}
