use std::path::Path;
use std::time::Duration;

use tokio_postgres::Client;

use crate::common::dir::remove_dir_if_present;
use crate::config;
use crate::database::postgresql::PostgresDatabase;

/// Validates that a token is strictly 32 lowercase hex characters (128-bit random ID).
pub fn is_valid_token(token: &str) -> bool {
    token.len() == 32
        && token
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub async fn insert_link(
    client: &Client,
    token: &str,
    user_id: i64,
    filename: &str,
    file_path: &str,
    size_bytes: i64,
    created_at: i64,
    expires_at: i64,
) -> Result<(), tokio_postgres::Error> {
    client
        .execute(
            "INSERT INTO cdn_links (token, user_id, filename, file_path, size_bytes, created_at, expires_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
            &[
                &token,
                &user_id,
                &filename,
                &file_path,
                &size_bytes,
                &created_at,
                &expires_at,
            ],
        )
        .await?;
    Ok(())
}

/// Deletes expired rows from `cdn_links` and returns `(token, file_path)` pairs for disk cleanup.
pub async fn sweep_expired_rows(
    client: &Client,
    now_epoch: i64,
) -> Result<Vec<(String, String)>, tokio_postgres::Error> {
    let rows = client
        .query(
            "DELETE FROM cdn_links WHERE expires_at <= $1 RETURNING token, file_path",
            &[&now_epoch],
        )
        .await?;
    Ok(rows
        .into_iter()
        .map(|r| (r.get::<_, String>(0), r.get::<_, String>(1)))
        .collect())
}

/// Removes expired token directories on disk while verifying path containment under `storage_dir`.
pub fn cleanup_expired_paths(rows: &[(String, String)], storage_dir: &str) -> usize {
    let mut removed = 0usize;
    let base = Path::new(storage_dir);
    for (token, file_path) in rows {
        if !is_valid_token(token) {
            continue;
        }
        let expected_dir = base.join(token);
        let parent = Path::new(file_path).parent();
        if parent != Some(expected_dir.as_path()) {
            crate::log_ev!("cdn", 0, "sweep_skip_unsafe_path", "token" => crate::log::trunc(token));
            continue;
        }
        match remove_dir_if_present(&expected_dir) {
            Ok(()) => removed += 1,
            Err(e) => {
                crate::log_ev!("cdn", 0, "sweep_rmdir_failed", "token" => crate::log::trunc(token), "err" => e);
            }
        }
    }
    removed
}

fn now_epoch() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Periodic cleanup of expired temporary CDN files and DB rows. Runs every 60s.
pub fn spawn_expiry_sweeper(database: PostgresDatabase) {
    tokio::spawn(async move {
        loop {
            let expired = match database.get().await {
                Ok(client) => match sweep_expired_rows(&client, now_epoch()).await {
                    Ok(rows) => rows,
                    Err(e) => {
                        crate::log_ev!("cdn", 0, "sweep_query_failed", "err" => e);
                        crate::stats::record_error_global("cdn_sweeper", &e.to_string()).await;
                        Vec::new()
                    }
                },
                Err(e) => {
                    crate::log_ev!("cdn", 0, "sweeper_checkout_failed", "err" => e);
                    crate::stats::record_error_global(
                        "cdn_sweeper",
                        &format!("checkout failed: {e}"),
                    )
                    .await;
                    Vec::new()
                }
            };

            if !expired.is_empty() {
                let storage_dir = config::cdn_storage_dir();
                let removed = tokio::task::spawn_blocking(move || {
                    cleanup_expired_paths(&expired, &storage_dir)
                })
                .await
                .unwrap_or(0);
                if removed > 0 {
                    crate::log_ev!("cdn", 0, "sweep_done", "removed" => removed);
                }
            }

            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_valid_token() {
        assert!(is_valid_token("0123456789abcdef0123456789abcdef"));
        assert!(!is_valid_token("0123456789abcdef")); // too short
        assert!(!is_valid_token("../etc/passwd0123456789abcdef01"));
        assert!(!is_valid_token("0123456789ABCDEF0123456789ABCDEF")); // uppercase rejected
    }

    #[test]
    fn test_cleanup_expired_paths_rejects_traversal_and_deletes_valid() {
        let base = std::env::temp_dir().join(format!("test_cdn_sweep_{}", std::process::id()));
        let token = "0123456789abcdef0123456789abcdef";
        let token_dir = base.join(token);
        std::fs::create_dir_all(&token_dir).unwrap();
        let file_path = token_dir.join("sample.bin");
        std::fs::write(&file_path, b"hello").unwrap();

        let outside_dir = base.join("keep_me");
        std::fs::create_dir_all(&outside_dir).unwrap();
        let outside_file = outside_dir.join("secret.txt");
        std::fs::write(&outside_file, b"keep").unwrap();

        let rows = vec![
            (token.to_string(), file_path.to_string_lossy().into_owned()),
            (
                "abcdefabcdefabcdefabcdefabcdefab".to_string(),
                outside_file.to_string_lossy().into_owned(),
            ),
        ];

        let removed = cleanup_expired_paths(&rows, &base.to_string_lossy());
        assert_eq!(removed, 1);
        assert!(!token_dir.exists());
        assert!(outside_file.exists());

        let _ = std::fs::remove_dir_all(&base);
    }
}
