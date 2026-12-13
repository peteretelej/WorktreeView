use crate::store::now_millis;
use crate::CommandError;
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::{Row, SqlitePool};

const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";
const MAX_TOKEN_NAME_CHARS: usize = 200;
const DEFAULT_TOKEN_NAME: &str = "agent";
// Secrets carry this recognizable prefix so a pasted string can be
// identified as a WorktreeView token in agent configs; it is part of the
// secret and covered by the stored hash. Kept separator-free so a
// double-click selects the whole token in editors and terminals.
const TOKEN_PREFIX: &str = "wv";

// The authenticated caller resolved from a bearer secret: only the token row
// id and its display name leave this module, never the hash or secret.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AgentIdentity {
    pub(crate) token_id: i64,
    pub(crate) name: String,
}

#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct AgentToken {
    pub id: i64,
    pub name: String,
    pub is_default: bool,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
    pub revoked_at: Option<i64>,
}

// The secret exists only in this value: shown once at creation, never stored
// or logged; the store keeps only its SHA-256 hex hash. Debug redacts the
// secret wherever the creating face (Settings IPC or the admin API) logs;
// serialization keeps it so the creating client can show it once.
#[derive(Serialize)]
pub struct CreatedAgentToken {
    pub token: AgentToken,
    pub secret: String,
}

impl std::fmt::Debug for CreatedAgentToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CreatedAgentToken")
            .field("token", &self.token)
            .field("secret", &"[redacted]")
            .finish()
    }
}

pub(crate) fn generate_token() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|error| format!("Could not generate the endpoint token: {error}"))?;
    let mut token = String::with_capacity(TOKEN_PREFIX.len() + 64);
    token.push_str(TOKEN_PREFIX);
    for byte in bytes {
        token.push(HEX_DIGITS[usize::from(byte >> 4)] as char);
        token.push(HEX_DIGITS[usize::from(byte & 0x0f)] as char);
    }
    Ok(token)
}

pub(crate) fn hash_secret(secret: &str) -> String {
    let digest = Sha256::digest(secret.as_bytes());
    let mut hex = String::with_capacity(64);
    for byte in digest {
        hex.push(HEX_DIGITS[usize::from(byte >> 4)] as char);
        hex.push(HEX_DIGITS[usize::from(byte & 0x0f)] as char);
    }
    hex
}

fn agent_token_from_row(row: &sqlx::sqlite::SqliteRow) -> sqlx::Result<AgentToken> {
    Ok(AgentToken {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        is_default: row.try_get::<i64, _>("is_default")? != 0,
        created_at: row.try_get("created_at")?,
        last_used_at: row.try_get("last_used_at")?,
        revoked_at: row.try_get("revoked_at")?,
    })
}

pub(crate) async fn create_agent_token_in_pool(
    pool: &SqlitePool,
    name: &str,
) -> Result<CreatedAgentToken, CommandError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(CommandError::new(
            "invalid_agent_token",
            "A token needs a non-empty name.",
        ));
    }
    if name.chars().count() > MAX_TOKEN_NAME_CHARS {
        return Err(CommandError::new(
            "invalid_agent_token",
            format!("The token name exceeds {MAX_TOKEN_NAME_CHARS} characters."),
        ));
    }
    if name == DEFAULT_TOKEN_NAME {
        return Err(CommandError::new(
            "invalid_agent_token",
            "The name \"agent\" is reserved for the built-in default token.",
        ));
    }
    let secret = generate_token()
        .map_err(|error| CommandError::new("persistence", error))?;
    let hash = hash_secret(&secret);
    let created_at = now_millis();
    // Names are the review-request claim vocabulary, so live tokens stay
    // uniquely named via the partial unique index; revoked names may be reused.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let result = sqlx::query(
        "INSERT INTO agent_tokens (name, secret_hash, is_default, created_at) \
         VALUES (?, ?, 0, ?)",
    )
    .bind(name)
    .bind(hash)
    .bind(created_at)
    .execute(&mut *tx)
    .await
    .map_err(|error| match error {
        sqlx::Error::Database(db_err) if db_err.is_unique_violation() => CommandError::new(
            "invalid_agent_token",
            format!("A token named {name} already exists; token names must be unique."),
        ),
        other => CommandError::from(other),
    })?;
    tx.commit().await?;
    Ok(CreatedAgentToken {
        token: AgentToken {
            id: result.last_insert_rowid(),
            name: name.into(),
            is_default: false,
            created_at,
            last_used_at: None,
            revoked_at: None,
        },
        secret,
    })
}

pub(crate) async fn list_agent_tokens_in_pool(
    pool: &SqlitePool,
) -> Result<Vec<AgentToken>, CommandError> {
    let rows = sqlx::query(
        "SELECT id, name, is_default, created_at, last_used_at, revoked_at \
         FROM agent_tokens ORDER BY created_at, id",
    )
    .fetch_all(pool)
    .await?;
    rows.iter()
        .map(agent_token_from_row)
        .collect::<Result<Vec<_>, _>>()
        .map_err(Into::into)
}

// Deleting a token refuses it immediately: the row is gone, so the secret
// stops authenticating and the comments it authored stay as history with no
// owning agent (their author_token_id reference is set to null). There is no
// un-delete; mint a new token instead.
pub(crate) async fn delete_agent_token_in_pool(pool: &SqlitePool, id: i64) -> Result<(), CommandError> {
    let row: Option<bool> = sqlx::query_scalar("SELECT is_default FROM agent_tokens WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await?;
    match row {
        None => Err(CommandError::new(
            "invalid_agent_token",
            "The token does not exist.",
        )),
        Some(true) => Err(CommandError::new(
            "default_token_locked",
            "The built-in default token cannot be deleted; it renews at the next app start.",
        )),
        Some(false) => {
            sqlx::query("DELETE FROM agent_tokens WHERE id = ?")
                .bind(id)
                .execute(pool)
                .await?;
            Ok(())
        }
    }
}

// Hashes the presented secret and matches a non-revoked row; database
// failures fail closed. The presented secret never reaches storage.
pub(crate) async fn authenticate_token_in_pool(pool: &SqlitePool, secret: &str) -> Option<AgentIdentity> {
    let hash = hash_secret(secret);
    let (token_id, name): (i64, String) = sqlx::query_as(
        "SELECT id, name FROM agent_tokens WHERE secret_hash = ? AND revoked_at IS NULL",
    )
    .bind(hash)
    .fetch_optional(pool)
    .await
    .ok()??;
    // Activity recording is best-effort; the authentication already decided.
    let _ = sqlx::query("UPDATE agent_tokens SET last_used_at = ? WHERE id = ?")
        .bind(now_millis())
        .bind(token_id)
        .execute(pool)
        .await;
    Some(AgentIdentity { token_id, name })
}

// Read-only liveness check used after body receipt so a token revoked or
// deleted mid-request fails closed without recording a second last_used_at write.
pub(crate) async fn is_agent_token_live_in_pool(pool: &SqlitePool, token_id: i64) -> bool {
    sqlx::query_scalar::<_, i64>(
        "SELECT 1 FROM agent_tokens WHERE id = ? AND revoked_at IS NULL",
    )
    .bind(token_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
    .is_some()
}

// The listener's start provisioning: deletes the previous default (plus
// any revoked rows left by older builds) and inserts a fresh one in one
// transaction, so the table never accumulates dead defaults. The returned
// secret goes only into the config file written by the same startup path.
pub(crate) async fn provision_default_token_in_pool(pool: &SqlitePool) -> Result<String, CommandError> {
    let secret = generate_token()
        .map_err(|error| CommandError::new("persistence", error))?;
    let hash = hash_secret(&secret);
    let now = now_millis();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("DELETE FROM agent_tokens WHERE revoked_at IS NOT NULL")
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM agent_tokens WHERE is_default = 1")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO agent_tokens (name, secret_hash, is_default, created_at) \
         VALUES (?, ?, 1, ?)",
    )
    .bind(DEFAULT_TOKEN_NAME)
    .bind(hash)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(secret)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::test_pool;

    #[test]
    fn token_has_the_wv_prefix_lowercase_hex_body_and_is_unique_per_call() {
        let first = generate_token().unwrap();
        let second = generate_token().unwrap();
        assert!(first.starts_with(TOKEN_PREFIX));
        assert_eq!(first.len(), TOKEN_PREFIX.len() + 64);
        let body = &first[TOKEN_PREFIX.len()..];
        assert!(body.chars().all(|character| character.is_ascii_hexdigit() && !character.is_ascii_uppercase()));
        assert_ne!(first, second);
    }

    #[tokio::test]
    async fn created_tokens_list_without_their_secret_and_delete() {
        let pool = test_pool().await;
        let created = create_agent_token_in_pool(&pool, "codex").await.unwrap();
        assert!(!created.secret.is_empty());
        assert_ne!(created.secret, hash_secret(&created.secret));
        let listed = list_agent_tokens_in_pool(&pool).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, created.token.id);
        assert_eq!(listed[0].name, "codex");
        assert!(!listed[0].is_default);
        assert_eq!(listed[0].revoked_at, None);
        assert!(delete_agent_token_in_pool(&pool, listed[0].id).await.is_ok());
        assert!(list_agent_tokens_in_pool(&pool).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn token_names_are_validated() {
        let pool = test_pool().await;
        assert_eq!(
            create_agent_token_in_pool(&pool, "   ").await.unwrap_err().code,
            "invalid_agent_token"
        );
        let long = "x".repeat(MAX_TOKEN_NAME_CHARS + 1);
        assert_eq!(
            create_agent_token_in_pool(&pool, &long).await.unwrap_err().code,
            "invalid_agent_token"
        );
        assert!(list_agent_tokens_in_pool(&pool).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn authenticating_bumps_last_used_and_refuses_deleted_or_unknown() {
        let pool = test_pool().await;
        let created = create_agent_token_in_pool(&pool, "reviewer").await.unwrap();
        let identity = authenticate_token_in_pool(&pool, &created.secret).await.unwrap();
        assert_eq!(identity.token_id, created.token.id);
        assert_eq!(identity.name, "reviewer");
        let after_use: Option<i64> =
            sqlx::query_scalar("SELECT last_used_at FROM agent_tokens WHERE id = ?")
                .bind(created.token.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(after_use.is_some());

        assert!(authenticate_token_in_pool(&pool, "not-a-real-secret").await.is_none());
        delete_agent_token_in_pool(&pool, created.token.id).await.unwrap();
        assert!(authenticate_token_in_pool(&pool, &created.secret).await.is_none());
    }

    #[tokio::test]
    async fn provisioning_replaces_the_default_and_locks_it_against_deletion() {
        let pool = test_pool().await;
        let first = provision_default_token_in_pool(&pool).await.unwrap();
        let default_row = list_agent_tokens_in_pool(&pool).await.unwrap().remove(0);
        assert!(default_row.is_default);
        assert_eq!(default_row.name, DEFAULT_TOKEN_NAME);

        // A second boot deletes the previous default and inserts a fresh
        // one, so dead defaults never accumulate.
        let second = provision_default_token_in_pool(&pool).await.unwrap();
        assert_ne!(first, second);
        assert!(authenticate_token_in_pool(&pool, &first).await.is_none());
        assert!(authenticate_token_in_pool(&pool, &second).await.is_some());
        let rows = list_agent_tokens_in_pool(&pool).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].is_default);

        // The live default refuses deletion; a named token does not.
        assert_eq!(
            delete_agent_token_in_pool(&pool, rows[0].id).await.unwrap_err().code,
            "default_token_locked"
        );
        let named = create_agent_token_in_pool(&pool, "named").await.unwrap();
        assert!(delete_agent_token_in_pool(&pool, named.token.id).await.is_ok());
    }

    // Revoked rows left behind by older builds are dead credentials; the
    // first provisioning after an upgrade sweeps them.
    #[tokio::test]
    async fn provisioning_sweeps_legacy_revoked_rows() {
        let pool = test_pool().await;
        let named = create_agent_token_in_pool(&pool, "legacy").await.unwrap();
        sqlx::query("UPDATE agent_tokens SET revoked_at = 1 WHERE id = ?")
            .bind(named.token.id)
            .execute(&pool)
            .await
            .unwrap();
        provision_default_token_in_pool(&pool).await.unwrap();
        let rows = list_agent_tokens_in_pool(&pool).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].is_default);
    }

    // Named tokens persist across the default rotations on listener starts: a fresh
    // boot's provisioning never touches them, and their secrets keep working.
    #[tokio::test]
    async fn named_tokens_survive_boots() {
        let pool = test_pool().await;
        let named = create_agent_token_in_pool(&pool, "claude").await.unwrap();
        provision_default_token_in_pool(&pool).await.unwrap();
        provision_default_token_in_pool(&pool).await.unwrap();
        let identity = authenticate_token_in_pool(&pool, &named.secret).await.unwrap();
        assert_eq!(identity.token_id, named.token.id);
        let rows = list_agent_tokens_in_pool(&pool).await.unwrap();
        assert!(rows.iter().any(|token| token.id == named.token.id && token.revoked_at.is_none()));
    }

    #[tokio::test]
    async fn deleting_an_unknown_token_reports_it() {
        let pool = test_pool().await;
        assert_eq!(
            delete_agent_token_in_pool(&pool, 404).await.unwrap_err().code,
            "invalid_agent_token"
        );
    }

    #[tokio::test]
    async fn concurrent_create_agent_token_maps_unique_violation() {
        let temp = crate::testutil::TempPool::new("agents-concurrent-create", 4).await;
        let pool = &temp.pool;
        for round in 0..8 {
            let name = format!("codex-{round}");
            let (r1, r2, r3, r4) = tokio::join!(
                create_agent_token_in_pool(pool, &name),
                create_agent_token_in_pool(pool, &name),
                create_agent_token_in_pool(pool, &name),
                create_agent_token_in_pool(pool, &name),
            );
            let results = [r1, r2, r3, r4];
            let ok_count = results.iter().filter(|r| r.is_ok()).count();
            assert_eq!(ok_count, 1, "round {round}: expected exactly one success, got {results:?}");
            for err in results.iter().filter_map(|r| r.as_ref().err()) {
                assert_eq!(
                    err.code, "invalid_agent_token",
                    "round {round}: expected invalid_agent_token, got {err:?}"
                );
            }
        }
        temp.close().await;
    }

    #[tokio::test]
    async fn migration_0011_resolves_duplicate_names_and_reserves_default() {
        let path = crate::testutil::test_path("agents-m0011").with_extension("sqlite3");
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true);
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();

        // Apply pre-0011 schema (migrations 0001-0010).
        for sql in [
            include_str!("../migrations/0001_init.sql"),
            include_str!("../migrations/0002_agent_tokens.sql"),
            include_str!("../migrations/0003_review_requests.sql"),
            include_str!("../migrations/0004_events.sql"),
            include_str!("../migrations/0005_review_announced.sql"),
            include_str!("../migrations/0006_remote_projects.sql"),
            include_str!("../migrations/0007_users.sql"),
            include_str!("../migrations/0008_connections.sql"),
            include_str!("../migrations/0009_comment_kind.sql"),
            include_str!("../migrations/0010_repo_default_base.sql"),
        ] {
            sqlx::raw_sql(sql).execute(&pool).await.unwrap();
        }

        let sec_non_default_agent = generate_token().unwrap();
        let sec_default_agent = generate_token().unwrap();
        let sec_codex_1 = generate_token().unwrap();
        let sec_codex_2 = generate_token().unwrap();
        let sec_codex_revoked = generate_token().unwrap();
        let near_max = "x".repeat(MAX_TOKEN_NAME_CHARS);
        let sec_long_1 = generate_token().unwrap();
        let sec_long_2 = generate_token().unwrap();
        let sec_chain = generate_token().unwrap();

        for (name, secret, is_default, created_at, revoked_at) in [
            ("agent", sec_non_default_agent.as_str(), 0i64, 10i64, None::<i64>),
            ("agent", sec_default_agent.as_str(), 1, 20, None),
            ("codex", sec_codex_1.as_str(), 0, 30, None),
            ("codex", sec_codex_2.as_str(), 0, 40, None),
            ("codex", sec_codex_revoked.as_str(), 0, 50, Some(60)),
            (near_max.as_str(), sec_long_1.as_str(), 0, 70, None),
            (near_max.as_str(), sec_long_2.as_str(), 0, 80, None),
            // Pre-existing row matching the Step 2 rename target of sec_codex_2 (id=4)
            // exercises Step 3's secret_hash tie-breaker.
            ("codex-4", sec_chain.as_str(), 0, 90, None),
        ] {
            sqlx::query(
                "INSERT INTO agent_tokens (name, secret_hash, is_default, created_at, revoked_at) \
                 VALUES (?, ?, ?, ?, ?)",
            )
            .bind(name)
            .bind(hash_secret(secret))
            .bind(is_default)
            .bind(created_at)
            .bind(revoked_at)
            .execute(&pool)
            .await
            .unwrap();
        }

        // Apply migration 0011 directly onto the seeded legacy database.
        sqlx::raw_sql(include_str!("../migrations/0011_agent_token_unique_name.sql"))
            .execute(&pool)
            .await
            .unwrap();

        // All live secrets still authenticate and every live name is unique and <= 200 chars.
        let id_non_default = authenticate_token_in_pool(&pool, &sec_non_default_agent)
            .await
            .unwrap();
        assert_eq!(id_non_default.name, format!("agent-{}", id_non_default.token_id));
        let id_default = authenticate_token_in_pool(&pool, &sec_default_agent)
            .await
            .unwrap();
        assert_eq!(id_default.name, "agent");
        let id_codex_1 = authenticate_token_in_pool(&pool, &sec_codex_1).await.unwrap();
        assert_eq!(id_codex_1.name, "codex");
        let id_codex_2 = authenticate_token_in_pool(&pool, &sec_codex_2).await.unwrap();
        assert_eq!(id_codex_2.name, format!("codex-{}", id_codex_2.token_id));
        assert!(authenticate_token_in_pool(&pool, &sec_codex_revoked).await.is_none());
        let id_long_1 = authenticate_token_in_pool(&pool, &sec_long_1).await.unwrap();
        assert_eq!(id_long_1.name, near_max);
        let id_long_2 = authenticate_token_in_pool(&pool, &sec_long_2).await.unwrap();
        assert!(id_long_2.name.chars().count() <= MAX_TOKEN_NAME_CHARS);
        assert_ne!(id_long_2.name, near_max);
        assert!(id_long_2.name.ends_with(&format!("-{}", id_long_2.token_id)));
        let id_chain = authenticate_token_in_pool(&pool, &sec_chain).await.unwrap();
        assert!(id_chain.name.chars().count() <= MAX_TOKEN_NAME_CHARS);
        assert_ne!(id_chain.name, id_codex_2.name);

        // Provisioning a fresh default token succeeds and reserving "agent" is enforced.
        provision_default_token_in_pool(&pool).await.unwrap();
        assert_eq!(
            create_agent_token_in_pool(&pool, "agent").await.unwrap_err().code,
            "invalid_agent_token"
        );
        assert_eq!(
            create_agent_token_in_pool(&pool, "codex").await.unwrap_err().code,
            "invalid_agent_token"
        );

        pool.close().await;
        let _ = std::fs::remove_file(&path);
        for suffix in ["-wal", "-shm"] {
            let mut sidecar = path.as_os_str().to_os_string();
            sidecar.push(suffix);
            let _ = std::fs::remove_file(std::path::PathBuf::from(sidecar));
        }
    }
}
