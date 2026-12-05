// SPDX-FileCopyrightText: 2025 MisplacedOrange
// SPDX-License-Identifier: GPL-3.0-only

use crate::downloader::{DownloadError, Result};
use crate::models::{
    non_negative_u64, AppSettings, Download, DownloadProgress, DownloadRow, DownloadStatus,
    ExecutorSummary,
};
use sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteRow, SqliteSynchronous,
};
use sqlx::{Row, SqlitePool};
use std::path::PathBuf;
use tauri::{AppHandle, Manager};

const KEY_DEFAULT_DOWNLOAD_DIRECTORY: &str = "default_download_directory";
const KEY_DEFAULT_SPEED_LIMIT_BPS: &str = "default_speed_limit_bps";
const KEY_GLOBAL_SPEED_LIMIT_BPS: &str = "global_speed_limit_bps";
const KEY_PROXY_URL: &str = "proxy_url";
const KEY_MAX_CONCURRENT_DOWNLOADS: &str = "max_concurrent_downloads";
const KEY_SEGMENT_CONNECTIONS: &str = "segment_connections";
const KEY_DEFAULT_MAX_RETRIES: &str = "default_max_retries";
const KEY_AUTO_RESUME_INTERRUPTED: &str = "auto_resume_interrupted_downloads";
const KEY_DOWNLOAD_SCHEDULE_ENABLED: &str = "download_schedule_enabled";
const KEY_DOWNLOAD_SCHEDULE_START: &str = "download_schedule_start_minute";
const KEY_DOWNLOAD_SCHEDULE_END: &str = "download_schedule_end_minute";
const KEY_CLOSE_TO_TRAY: &str = "close_to_tray";
const KEY_NOTIFICATIONS_ENABLED: &str = "notifications_enabled";
const KEY_NOTIFICATION_SOUND: &str = "notification_sound";
const KEY_BACKGROUND_UPDATE_NOTIFICATIONS: &str = "background_update_notifications";
const KEY_NOTIFIED_UPDATE_VERSION: &str = "notified_update_version";
const KEY_AUTO_OPEN_FOLDER_ON_COMPLETION: &str = "auto_open_folder_on_completion";
const KEY_CATEGORIZE_DOWNLOADS_BY_TYPE: &str = "categorize_downloads_by_type";
const KEY_HISTORY_RETENTION_DAYS: &str = "history_retention_days";
const KEY_HISTORY_MAX_ROWS: &str = "history_max_rows";
const KEY_FIRST_RUN_COMPLETED: &str = "first_run_completed";
const KEY_THEME: &str = "theme";
const KEY_DEFAULT_VIDEO_QUALITY: &str = "default_video_quality";

pub const DEFAULT_THEME: &str = "creamsicle";

pub async fn connect(app: &AppHandle) -> Result<SqlitePool> {
    let data_dir = app
        .path()
        .app_data_dir()
        .map_err(|error| DownloadError::Config(error.to_string()))?;

    tokio::fs::create_dir_all(&data_dir).await?;

    let db_path = data_dir.join("orangedl.sqlite");
    let options = SqliteConnectOptions::new()
        .filename(&db_path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal);

    let pool = SqlitePoolOptions::new()
        .max_connections(2)
        .connect_with(options)
        .await?;

    migrate(&pool).await?;
    Ok(pool)
}

pub async fn migrate(pool: &SqlitePool) -> Result<()> {
    let mut transaction = pool.begin().await?;

    sqlx::raw_sql(
        r#"
        CREATE TABLE IF NOT EXISTS schema_migrations (version INTEGER PRIMARY KEY NOT NULL, applied_at TEXT NOT NULL);

        CREATE TABLE IF NOT EXISTS downloads (
            id TEXT PRIMARY KEY NOT NULL,
            url TEXT NOT NULL,
            file_name TEXT NOT NULL,
            destination TEXT NOT NULL,
            temp_path TEXT NOT NULL,
            total_bytes INTEGER,
            downloaded_bytes INTEGER NOT NULL DEFAULT 0,
            status TEXT NOT NULL,
            speed_bps REAL NOT NULL DEFAULT 0,
            error TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            speed_limit_bps INTEGER
        );

        CREATE INDEX IF NOT EXISTS idx_downloads_status ON downloads(status);

        CREATE TABLE IF NOT EXISTS settings (
            key TEXT PRIMARY KEY NOT NULL,
            value TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
        "#,
    )
    .execute(&mut *transaction)
    .await?;

    let applied_version =
        sqlx::query_scalar::<_, i64>("SELECT COALESCE(MAX(version), 0) FROM schema_migrations")
            .fetch_one(&mut *transaction)
            .await?;

    if applied_version < 2 {
        // v2: add executor columns
        let executor_columns = [
            "ALTER TABLE downloads ADD COLUMN queued_at TEXT",
            "ALTER TABLE downloads ADD COLUMN started_at TEXT",
            "ALTER TABLE downloads ADD COLUMN completed_at TEXT",
            "ALTER TABLE downloads ADD COLUMN retry_count INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE downloads ADD COLUMN max_retries INTEGER NOT NULL DEFAULT 3",
            "ALTER TABLE downloads ADD COLUMN next_retry_at TEXT",
            "ALTER TABLE downloads ADD COLUMN last_error_kind TEXT",
            "ALTER TABLE downloads ADD COLUMN source_host TEXT",
            "ALTER TABLE downloads ADD COLUMN etag TEXT",
            "ALTER TABLE downloads ADD COLUMN last_modified TEXT",
            "ALTER TABLE downloads ADD COLUMN checksum_sha256 TEXT",
        ];

        for sql in &executor_columns {
            add_column_if_missing(&mut *transaction, sql).await?;
        }

        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_downloads_queue ON downloads(status, created_at ASC)",
        )
        .execute(&mut *transaction)
        .await?;

        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_downloads_retry ON downloads(next_retry_at) WHERE next_retry_at IS NOT NULL",
        )
        .execute(&mut *transaction)
        .await?;

        sqlx::query("INSERT INTO schema_migrations (version, applied_at) VALUES (2, ?)")
            .bind(now())
            .execute(&mut *transaction)
            .await?;
    }

    if applied_version < 3 {
        // v3: media/video download support
        add_column_if_missing(
            &mut *transaction,
            "ALTER TABLE downloads ADD COLUMN media_format TEXT",
        )
        .await?;

        sqlx::query("INSERT INTO schema_migrations (version, applied_at) VALUES (3, ?)")
            .bind(now())
            .execute(&mut *transaction)
            .await?;
    }

    if applied_version < 4 {
        // v4: support the descending history scan used by the initial queue load.
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_downloads_created_at_desc ON downloads(created_at DESC)",
        )
        .execute(&mut *transaction)
        .await?;

        sqlx::query("INSERT INTO schema_migrations (version, applied_at) VALUES (4, ?)")
            .bind(now())
            .execute(&mut *transaction)
            .await?;
    }

    if applied_version < 5 {
        // v5: queue order uses queued_at when present so prioritization is durable.
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_downloads_queue_order ON downloads(status, COALESCE(queued_at, created_at) ASC)",
        )
        .execute(&mut *transaction)
        .await?;

        sqlx::query("INSERT INTO schema_migrations (version, applied_at) VALUES (5, ?)")
            .bind(now())
            .execute(&mut *transaction)
            .await?;
    }

    if applied_version < 6 {
        // v6: preserve whether the user explicitly chose a file name.
        add_column_if_missing(
            &mut *transaction,
            "ALTER TABLE downloads ADD COLUMN custom_file_name INTEGER NOT NULL DEFAULT 0",
        )
        .await?;

        sqlx::query("INSERT INTO schema_migrations (version, applied_at) VALUES (6, ?)")
            .bind(now())
            .execute(&mut *transaction)
            .await?;
    }

    transaction.commit().await?;
    Ok(())
}

async fn add_column_if_missing<'e, E>(executor: E, sql: &'static str) -> Result<()>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    match sqlx::query(sql).execute(executor).await {
        Ok(_) => Ok(()),
        Err(sqlx::Error::Database(e)) if e.message().contains("duplicate column") => Ok(()),
        Err(e) => Err(e.into()),
    }
}

pub async fn reset_interrupted(
    pool: &SqlitePool,
    auto_resume: bool,
    pause_queued: bool,
) -> Result<()> {
    let statement = if auto_resume {
        "UPDATE downloads SET status = 'queued', speed_bps = 0, updated_at = ? WHERE status = 'downloading'"
    } else if pause_queued {
        "UPDATE downloads SET status = 'paused', speed_bps = 0, updated_at = ? WHERE status IN ('downloading', 'queued')"
    } else {
        "UPDATE downloads SET status = 'paused', speed_bps = 0, updated_at = ? WHERE status = 'downloading'"
    };

    sqlx::query(statement).bind(now()).execute(pool).await?;

    Ok(())
}

pub async fn insert_download(pool: &SqlitePool, download: &Download) -> Result<()> {
    sqlx::query(
        r#"
        INSERT INTO downloads (
            id, url, file_name, destination, temp_path, total_bytes,
            downloaded_bytes, status, speed_bps, error, created_at, updated_at,
            speed_limit_bps, retry_count, max_retries,
            queued_at, checksum_sha256, custom_file_name
        )
        VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
        "#,
    )
    .bind(&download.id)
    .bind(&download.url)
    .bind(&download.file_name)
    .bind(&download.destination)
    .bind(&download.temp_path)
    .bind(download.total_bytes.map(to_i64))
    .bind(to_i64(download.downloaded_bytes))
    .bind(download.status.as_str())
    .bind(download.speed_bps)
    .bind(&download.error)
    .bind(&download.created_at)
    .bind(&download.updated_at)
    .bind(download.speed_limit_bps.map(to_i64))
    .bind(download.retry_count as i64)
    .bind(download.max_retries as i64)
    .bind(&download.created_at)
    .bind(download.checksum_sha256.as_deref())
    .bind(download.custom_file_name)
    .execute(pool)
    .await?;

    Ok(())
}

pub async fn list_downloads(pool: &SqlitePool) -> Result<Vec<Download>> {
    let rows = sqlx::query(
        r#"
        SELECT id, url, file_name, destination, temp_path, total_bytes, downloaded_bytes,
               status, speed_bps, error, created_at, updated_at, queued_at, next_retry_at, speed_limit_bps,
               COALESCE(retry_count, 0) as retry_count,
               COALESCE(max_retries, 3) as max_retries,
               checksum_sha256, custom_file_name, completed_at
        FROM downloads
        "#,
    )
    .try_map(download_from_row)
    .fetch_all(pool)
    .await?;

    Ok(rows)
}

pub async fn find_active_download_by_url(pool: &SqlitePool, url: &str) -> Result<Option<Download>> {
    let row = sqlx::query(
        r#"
        SELECT id, url, file_name, destination, temp_path, total_bytes, downloaded_bytes,
               status, speed_bps, error, created_at, updated_at, queued_at, next_retry_at, speed_limit_bps,
               COALESCE(retry_count, 0) as retry_count,
               COALESCE(max_retries, 3) as max_retries,
               checksum_sha256, custom_file_name, completed_at
        FROM downloads
        WHERE url = ? AND status IN ('queued', 'downloading', 'paused')
        ORDER BY created_at DESC
        LIMIT 1
        "#,
    )
    .bind(url)
    .try_map(download_from_row)
    .fetch_optional(pool)
    .await?;

    Ok(row)
}

pub async fn get_download(pool: &SqlitePool, id: &str) -> Result<Option<Download>> {
    let row = sqlx::query(
        r#"
        SELECT id, url, file_name, destination, temp_path, total_bytes, downloaded_bytes,
               status, speed_bps, error, created_at, updated_at, queued_at, next_retry_at, speed_limit_bps,
               COALESCE(retry_count, 0) as retry_count,
               COALESCE(max_retries, 3) as max_retries,
               checksum_sha256, custom_file_name, completed_at
        FROM downloads
        WHERE id = ?
        "#,
    )
    .bind(id)
    .try_map(download_from_row)
    .fetch_optional(pool)
    .await?;

    Ok(row)
}

pub async fn get_downloading_urls(pool: &SqlitePool) -> Result<Vec<String>> {
    let rows: Vec<(String,)> =
        sqlx::query_as("SELECT url FROM downloads WHERE status = 'downloading'")
            .fetch_all(pool)
            .await?;
    Ok(rows.into_iter().map(|(url,)| url).collect())
}

#[allow(dead_code)]
pub async fn get_next_queued(pool: &SqlitePool, limit: u32) -> Result<Vec<Download>> {
    let rows = sqlx::query(
        r#"
        SELECT id, url, file_name, destination, temp_path, total_bytes, downloaded_bytes,
               status, speed_bps, error, created_at, updated_at, queued_at, next_retry_at, speed_limit_bps,
               COALESCE(retry_count, 0) as retry_count,
               COALESCE(max_retries, 3) as max_retries,
               checksum_sha256, custom_file_name, completed_at
        FROM downloads
        WHERE status = 'queued'
          AND (next_retry_at IS NULL OR next_retry_at <= ?)
        ORDER BY COALESCE(queued_at, created_at) ASC
        LIMIT ?
        "#,
    )
    .bind(now())
    .bind(limit)
    .fetch_all(pool)
    .await?;

    rows.into_iter()
        .map(download_from_row)
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}

pub async fn get_executor_summary(pool: &SqlitePool) -> Result<ExecutorSummary> {
    let row = sqlx::query(
        r#"
        SELECT
            COALESCE(SUM(status = 'downloading'), 0) AS active,
            COALESCE(SUM(status = 'queued'), 0) AS queued,
            COALESCE(SUM(status = 'paused'), 0) AS paused,
            COALESCE(SUM(status = 'completed'), 0) AS completed,
            COALESCE(SUM(status = 'failed'), 0) AS failed,
            COALESCE(SUM(status = 'cancelled'), 0) AS cancelled,
            CAST(COALESCE(SUM(CASE WHEN status = 'downloading' THEN speed_bps ELSE 0 END), 0) AS REAL) AS total_speed_bps,
            (SELECT value FROM settings WHERE key = ?) AS max_concurrent_value
        FROM downloads
        "#,
    )
    .bind(KEY_MAX_CONCURRENT_DOWNLOADS)
    .fetch_one(pool)
    .await?;

    let max_concurrent = row
        .try_get::<Option<String>, _>("max_concurrent_value")?
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(3);

    Ok(ExecutorSummary {
        active: row.try_get("active")?,
        queued: row.try_get("queued")?,
        paused: row.try_get("paused")?,
        completed: row.try_get("completed")?,
        failed: row.try_get("failed")?,
        cancelled: row.try_get("cancelled")?,
        max_concurrent,
        total_speed_bps: row.try_get::<f64, _>("total_speed_bps")?.max(0.0),
    })
}

pub(crate) fn estimate_eta(
    total_bytes: Option<u64>,
    downloaded_bytes: u64,
    speed_bps: f64,
) -> Option<u64> {
    let total = total_bytes?;
    if speed_bps <= 1.0 || downloaded_bytes >= total {
        return None;
    }
    Some(((total - downloaded_bytes) as f64 / speed_bps).ceil() as u64)
}

pub async fn update_progress(
    pool: &SqlitePool,
    id: &str,
    downloaded_bytes: u64,
    total_bytes: Option<u64>,
    speed_bps: f64,
) -> Result<Option<DownloadProgress>> {
    let row = sqlx::query(
        r#"
        UPDATE downloads
        SET downloaded_bytes = ?,
            total_bytes = COALESCE(?, total_bytes),
            speed_bps = ?,
            updated_at = ?
        WHERE id = ? AND status = 'downloading'
        RETURNING id, total_bytes, downloaded_bytes, status, speed_bps, updated_at
        "#,
    )
    .bind(to_i64(downloaded_bytes))
    .bind(total_bytes.map(to_i64))
    .bind(speed_bps.max(0.0))
    .bind(now())
    .bind(id)
    .try_map(|row: SqliteRow| {
        let status_text: String = row.try_get("status")?;
        let status = status_text.parse().map_err(|_| {
            sqlx::Error::Decode(format!("invalid download status: {status_text}").into())
        })?;
        let total_bytes = row
            .try_get::<Option<i64>, _>("total_bytes")?
            .and_then(non_negative_u64);
        let downloaded_bytes = non_negative_u64(row.try_get("downloaded_bytes")?).unwrap_or(0);
        let speed_bps = row.try_get("speed_bps")?;
        let eta_seconds = estimate_eta(total_bytes, downloaded_bytes, speed_bps);

        Ok(DownloadProgress::new(
            row.try_get("id")?,
            total_bytes,
            downloaded_bytes,
            speed_bps,
            eta_seconds,
            status,
            row.try_get("updated_at")?,
        ))
    })
    .fetch_optional(pool)
    .await?;

    Ok(row)
}

pub async fn prioritize_download(pool: &SqlitePool, id: &str) -> Result<Option<Download>> {
    let earliest = sqlx::query_scalar::<_, String>(
        "SELECT COALESCE(queued_at, created_at) FROM downloads WHERE status = 'queued' ORDER BY COALESCE(queued_at, created_at) ASC LIMIT 1",
    )
    .fetch_optional(pool)
    .await?;

    let priority_timestamp = earliest
        .and_then(|value| chrono::DateTime::parse_from_rfc3339(&value).ok())
        .map(|value| (value - chrono::Duration::seconds(1)).to_rfc3339())
        .unwrap_or_else(now);

    sqlx::query(
        r#"
        UPDATE downloads
        SET status = 'queued', queued_at = ?, updated_at = ?, error = NULL, next_retry_at = NULL,
            retry_count = CASE WHEN status = 'failed' THEN 0 ELSE retry_count END
        WHERE id = ? AND status IN ('queued', 'paused', 'failed')
        "#,
    )
    .bind(priority_timestamp)
    .bind(now())
    .bind(id)
    .execute(pool)
    .await?;

    get_download(pool, id).await
}

pub async fn set_status(
    pool: &SqlitePool,
    id: &str,
    status: DownloadStatus,
    error: Option<&str>,
) -> Result<Option<Download>> {
    let completed_at = if status == DownloadStatus::Completed {
        Some(now())
    } else {
        None
    };

    sqlx::query(
        r#"
        UPDATE downloads
        SET status = ?,
            speed_bps = CASE WHEN ? IN ('paused', 'completed', 'failed', 'cancelled') THEN 0 ELSE speed_bps END,
            error = ?,
            completed_at = COALESCE(?, completed_at),
            queued_at = CASE WHEN ? = 'queued' THEN ? ELSE queued_at END,
            updated_at = ?
        WHERE id = ?
        RETURNING id, url, file_name, destination, temp_path, total_bytes, downloaded_bytes,
                  status, speed_bps, error, created_at, updated_at, queued_at, next_retry_at, speed_limit_bps,
                  COALESCE(retry_count, 0) as retry_count,
                  COALESCE(max_retries, 3) as max_retries,
                  checksum_sha256, custom_file_name, completed_at
        "#,
    )
    .bind(status.as_str())
    .bind(status.as_str())
    .bind(error)
    .bind(completed_at)
    .bind(status.as_str())
    .bind(now())
    .bind(now())
    .bind(id)
    .try_map(download_from_row)
    .fetch_optional(pool)
    .await
    .map_err(Into::into)
}

#[allow(dead_code)]
pub async fn update_transfer_metadata(
    pool: &SqlitePool,
    id: &str,
    total_bytes: Option<u64>,
    file_name: Option<&str>,
    etag: Option<&str>,
    last_modified: Option<&str>,
) -> Result<()> {
    sqlx::query(
        r#"
        UPDATE downloads
        SET total_bytes = COALESCE(?, total_bytes),
            file_name = COALESCE(?, file_name),
            etag = COALESCE(?, etag),
            last_modified = COALESCE(?, last_modified),
            updated_at = ?
        WHERE id = ?
        "#,
    )
    .bind(total_bytes.map(to_i64))
    .bind(file_name)
    .bind(etag)
    .bind(last_modified)
    .bind(now())
    .bind(id)
    .execute(pool)
    .await?;

    Ok(())
}

#[allow(dead_code)]
pub async fn increment_retry_count(pool: &SqlitePool, id: &str) -> Result<u32> {
    let count: i64 = sqlx::query_scalar(
        r#"
        UPDATE downloads
        SET retry_count = retry_count + 1,
            updated_at = ?
        WHERE id = ?
        RETURNING COALESCE(retry_count, 0)
        "#,
    )
    .bind(now())
    .bind(id)
    .fetch_one(pool)
    .await?;

    Ok(count.max(0) as u32)
}

pub async fn cancel_download(pool: &SqlitePool, id: &str) -> Result<Option<Download>> {
    sqlx::query(
        r#"
        UPDATE downloads
        SET status = 'cancelled',
            speed_bps = 0,
            error = NULL,
            updated_at = ?
        WHERE id = ?
        RETURNING id, url, file_name, destination, temp_path, total_bytes, downloaded_bytes,
                  status, speed_bps, error, created_at, updated_at, queued_at, next_retry_at, speed_limit_bps,
                  COALESCE(retry_count, 0) as retry_count,
                  COALESCE(max_retries, 3) as max_retries,
                  checksum_sha256, custom_file_name, completed_at
        "#,
    )
    .bind(now())
    .bind(id)
    .try_map(download_from_row)
    .fetch_optional(pool)
    .await
    .map_err(Into::into)
}

pub async fn get_temp_path(pool: &SqlitePool, id: &str) -> Result<Option<String>> {
    sqlx::query_scalar("SELECT temp_path FROM downloads WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(Into::into)
}

#[allow(dead_code)]
pub async fn delete_download(pool: &SqlitePool, id: &str) -> Result<()> {
    sqlx::query("DELETE FROM downloads WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;

    Ok(())
}

pub async fn set_all_downloading_and_queued_to_paused(pool: &SqlitePool) -> Result<Vec<Download>> {
    let rows = sqlx::query(
        "UPDATE downloads SET status = 'paused', speed_bps = 0, updated_at = ? WHERE status IN ('downloading', 'queued') RETURNING *",
    )
    .bind(now())
    .fetch_all(pool)
    .await?;
    rows.into_iter()
        .map(download_from_row)
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}

pub async fn set_all_downloading_to_paused(pool: &SqlitePool) -> Result<Vec<String>> {
    let ids: Vec<String> =
        sqlx::query_scalar("SELECT id FROM downloads WHERE status = 'downloading'")
            .fetch_all(pool)
            .await?;

    if !ids.is_empty() {
        sqlx::query(
            "UPDATE downloads SET status = 'paused', speed_bps = 0, updated_at = ? WHERE status = 'downloading'",
        )
        .bind(now())
        .execute(pool)
        .await?;
    }

    Ok(ids)
}

pub async fn set_all_paused_to_queued(pool: &SqlitePool) -> Result<Vec<Download>> {
    let rows = sqlx::query(
        "UPDATE downloads SET status = 'queued', error = NULL, next_retry_at = NULL, updated_at = ? WHERE status = 'paused' RETURNING *",
    )
    .bind(now())
    .fetch_all(pool)
    .await?;
    rows.into_iter()
        .map(download_from_row)
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}

pub async fn set_all_failed_to_queued(pool: &SqlitePool) -> Result<Vec<Download>> {
    let rows = sqlx::query(
        "UPDATE downloads SET status = 'queued', error = NULL, retry_count = 0, next_retry_at = NULL, updated_at = ? WHERE status = 'failed' RETURNING *",
    )
    .bind(now())
    .fetch_all(pool)
    .await?;
    rows.into_iter()
        .map(download_from_row)
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}

pub async fn delete_downloads_by_status(
    pool: &SqlitePool,
    status: DownloadStatus,
) -> Result<Vec<(String, String)>> {
    let rows = sqlx::query("DELETE FROM downloads WHERE status = ? RETURNING id, temp_path")
        .bind(status.as_str())
        .fetch_all(pool)
        .await?;

    rows.into_iter()
        .map(|row| {
            Ok((
                row.try_get::<String, _>("id")?,
                row.try_get::<String, _>("temp_path")?,
            ))
        })
        .collect::<std::result::Result<Vec<_>, sqlx::Error>>()
        .map_err(Into::into)
}

pub async fn get_file_command_context(
    pool: &SqlitePool,
    id: &str,
) -> Result<Option<(String, Option<String>, DownloadStatus)>> {
    sqlx::query("SELECT destination, checksum_sha256, status FROM downloads WHERE id = ?")
        .bind(id)
        .try_map(|row: SqliteRow| {
            let status_text: String = row.try_get("status")?;
            let status = status_text.parse().map_err(|_| {
                sqlx::Error::Decode(format!("invalid download status: {status_text}").into())
            })?;
            Ok((
                row.try_get("destination")?,
                row.try_get("checksum_sha256")?,
                status,
            ))
        })
        .fetch_optional(pool)
        .await
        .map_err(Into::into)
}

pub async fn update_download_speed_limit(
    pool: &SqlitePool,
    id: &str,
    speed_limit_bps: Option<u64>,
) -> Result<Option<Download>> {
    sqlx::query(
        r#"
        UPDATE downloads
        SET speed_limit_bps = ?,
            updated_at = ?
        WHERE id = ?
        RETURNING id, url, file_name, destination, temp_path, total_bytes, downloaded_bytes,
                  status, speed_bps, error, created_at, updated_at, queued_at, next_retry_at, speed_limit_bps,
                  COALESCE(retry_count, 0) as retry_count,
                  COALESCE(max_retries, 3) as max_retries,
                  checksum_sha256, custom_file_name, completed_at
        "#,
    )
    .bind(speed_limit_bps.map(to_i64))
    .bind(now())
    .bind(id)
    .try_map(download_from_row)
    .fetch_optional(pool)
    .await
    .map_err(Into::into)
}

pub async fn get_app_settings(pool: &SqlitePool, app: &AppHandle) -> Result<AppSettings> {
    let rows: Vec<(String, String)> = sqlx::query_as("SELECT key, value FROM settings")
        .fetch_all(pool)
        .await?;

    let mut default_download_directory = None;
    let mut default_speed_limit_bps = None;
    let mut global_speed_limit_bps = None;
    let mut proxy_url = None;
    let mut max_concurrent_downloads = None;
    let mut segment_connections = None;
    let mut default_max_retries = None;
    let mut auto_resume_interrupted_downloads = false;
    let mut download_schedule_enabled = false;
    let mut download_schedule_start_minute = None;
    let mut download_schedule_end_minute = None;
    let mut close_to_tray = true;
    let mut notifications_enabled = true;
    let mut notification_sound = false;
    let mut background_update_notifications = false;
    let mut auto_open_folder_on_completion = false;
    let mut categorize_downloads_by_type = false;
    let mut history_retention_days = None;
    let mut history_max_rows = None;
    let mut first_run_completed = false;
    let mut theme = None;
    let mut default_video_quality = None;

    for (key, value) in rows {
        match key.as_str() {
            KEY_DEFAULT_DOWNLOAD_DIRECTORY => default_download_directory = Some(value),
            KEY_DEFAULT_SPEED_LIMIT_BPS => {
                default_speed_limit_bps = value.parse::<u64>().ok().filter(|value| *value > 0)
            }
            KEY_GLOBAL_SPEED_LIMIT_BPS => {
                global_speed_limit_bps = value.parse::<u64>().ok().filter(|value| *value > 0)
            }
            KEY_PROXY_URL => proxy_url = Some(value),
            KEY_MAX_CONCURRENT_DOWNLOADS => {
                max_concurrent_downloads = value.parse::<u32>().ok().filter(|value| *value > 0)
            }
            KEY_SEGMENT_CONNECTIONS => {
                segment_connections = value.parse::<u32>().ok().filter(|value| *value > 0)
            }
            KEY_DEFAULT_MAX_RETRIES => {
                default_max_retries = value.parse::<u32>().ok().filter(|value| *value > 0)
            }
            KEY_AUTO_RESUME_INTERRUPTED => {
                auto_resume_interrupted_downloads = value.parse::<bool>().unwrap_or(false)
            }
            KEY_DOWNLOAD_SCHEDULE_ENABLED => {
                download_schedule_enabled = value.parse::<bool>().unwrap_or(false)
            }
            KEY_DOWNLOAD_SCHEDULE_START => {
                download_schedule_start_minute =
                    value.parse::<u32>().ok().filter(|value| *value < 1440)
            }
            KEY_DOWNLOAD_SCHEDULE_END => {
                download_schedule_end_minute =
                    value.parse::<u32>().ok().filter(|value| *value < 1440)
            }
            KEY_CLOSE_TO_TRAY => close_to_tray = value.parse::<bool>().unwrap_or(true),
            KEY_NOTIFICATIONS_ENABLED => {
                notifications_enabled = value.parse::<bool>().unwrap_or(true)
            }
            KEY_NOTIFICATION_SOUND => notification_sound = value.parse::<bool>().unwrap_or(false),
            KEY_BACKGROUND_UPDATE_NOTIFICATIONS => {
                background_update_notifications = value.parse::<bool>().unwrap_or(false)
            }
            KEY_AUTO_OPEN_FOLDER_ON_COMPLETION => {
                auto_open_folder_on_completion = value.parse::<bool>().unwrap_or(false)
            }
            KEY_CATEGORIZE_DOWNLOADS_BY_TYPE => {
                categorize_downloads_by_type = value.parse::<bool>().unwrap_or(false)
            }
            KEY_HISTORY_RETENTION_DAYS => {
                history_retention_days = value.parse::<u32>().ok().filter(|value| *value > 0)
            }
            KEY_HISTORY_MAX_ROWS => {
                history_max_rows = value.parse::<u32>().ok().filter(|value| *value > 0)
            }
            KEY_FIRST_RUN_COMPLETED => first_run_completed = value.parse::<bool>().unwrap_or(false),
            KEY_THEME => theme = Some(value),
            KEY_DEFAULT_VIDEO_QUALITY => default_video_quality = Some(value),
            _ => {}
        }
    }

    let default_download_directory = match default_download_directory {
        Some(value) if !value.trim().is_empty() => value,
        _ => system_download_dir(app)?.to_string_lossy().to_string(),
    };

    Ok(AppSettings {
        default_download_directory,
        default_speed_limit_bps,
        global_speed_limit_bps,
        proxy_url: proxy_url
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty()),
        max_concurrent_downloads: max_concurrent_downloads.unwrap_or(3),
        segment_connections: segment_connections.unwrap_or(32).clamp(1, 64),
        default_max_retries: default_max_retries.unwrap_or(3).clamp(1, 20),
        auto_resume_interrupted_downloads,
        download_schedule_enabled,
        download_schedule_start_minute,
        download_schedule_end_minute,
        close_to_tray,
        notifications_enabled,
        notification_sound,
        background_update_notifications,
        auto_open_folder_on_completion,
        categorize_downloads_by_type,
        history_retention_days,
        history_max_rows,
        first_run_completed,
        theme: theme
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| DEFAULT_THEME.to_owned()),
        default_video_quality: default_video_quality
            .map(|value| value.trim().to_owned())
            .filter(|value| {
                matches!(
                    value.as_str(),
                    "best" | "1080p" | "720p" | "480p" | "360p" | "audio"
                )
            })
            .unwrap_or_else(|| "best".to_owned()),
    })
}

#[allow(dead_code)]
pub async fn get_download_defaults(
    pool: &SqlitePool,
    app: &AppHandle,
) -> Result<(String, Option<u64>, bool)> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT key, value FROM settings WHERE key IN (?, ?, ?)")
            .bind(KEY_DEFAULT_DOWNLOAD_DIRECTORY)
            .bind(KEY_DEFAULT_SPEED_LIMIT_BPS)
            .bind(KEY_CATEGORIZE_DOWNLOADS_BY_TYPE)
            .fetch_all(pool)
            .await?;
    let mut directory = None;
    let mut default_speed_limit = None;
    let mut categorize = false;
    for (key, value) in rows {
        if key == KEY_DEFAULT_DOWNLOAD_DIRECTORY && !value.trim().is_empty() {
            directory = Some(value);
        } else if key == KEY_DEFAULT_SPEED_LIMIT_BPS {
            default_speed_limit = value.parse::<u64>().ok().filter(|value| *value > 0);
        } else if key == KEY_CATEGORIZE_DOWNLOADS_BY_TYPE {
            categorize = value.parse::<bool>().unwrap_or(false);
        }
    }
    let directory = match directory {
        Some(value) => value,
        None => system_download_dir(app)?.to_string_lossy().to_string(),
    };
    Ok((directory, default_speed_limit, categorize))
}

pub async fn pause_download_if_active(pool: &SqlitePool, id: &str) -> Result<Option<Download>> {
    sqlx::query(
        "UPDATE downloads SET status = 'paused', speed_bps = 0, updated_at = ? WHERE id = ? AND status IN ('queued', 'downloading', 'paused') RETURNING *",
    )
    .bind(now())
    .bind(id)
    .try_map(download_from_row)
    .fetch_optional(pool)
    .await
    .map_err(Into::into)
}

pub async fn get_download_status(pool: &SqlitePool, id: &str) -> Result<Option<DownloadStatus>> {
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM downloads WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(status.and_then(|value| value.parse().ok()))
}

pub async fn queue_download_if_resumable(pool: &SqlitePool, id: &str) -> Result<Option<Download>> {
    sqlx::query(
        "UPDATE downloads SET status = 'queued', error = NULL, next_retry_at = NULL, retry_count = CASE WHEN status = 'failed' THEN 0 ELSE retry_count END, updated_at = ? WHERE id = ? AND status IN ('paused', 'failed') RETURNING *",
    )
    .bind(now())
    .bind(id)
    .try_map(download_from_row)
    .fetch_optional(pool)
    .await
    .map_err(Into::into)
}

pub async fn delete_terminal_download(
    pool: &SqlitePool,
    id: &str,
) -> Result<Option<(String, DownloadStatus)>> {
    sqlx::query(
        "DELETE FROM downloads WHERE id = ? AND status IN ('completed', 'failed', 'cancelled') RETURNING temp_path, status",
    )
    .bind(id)
    .try_map(|row: SqliteRow| {
        let status_text: String = row.try_get("status")?;
        let status = status_text.parse().map_err(|_| {
            sqlx::Error::Decode(format!("invalid download status: {status_text}").into())
        })?;
        Ok((row.try_get("temp_path")?, status))
    })
    .fetch_optional(pool)
    .await
    .map_err(Into::into)
}

pub async fn complete_download(
    pool: &SqlitePool,
    id: &str,
    final_size: u64,
    destination: Option<&str>,
    file_name: Option<&str>,
) -> Result<Option<Download>> {
    sqlx::query(
        "UPDATE downloads SET destination = COALESCE(?, destination), file_name = COALESCE(?, file_name), total_bytes = ?, downloaded_bytes = ?, speed_bps = 0, status = 'completed', error = NULL, completed_at = COALESCE(completed_at, ?), updated_at = ? WHERE id = ? RETURNING *",
    )
    .bind(destination)
    .bind(file_name)
    .bind(to_i64(final_size))
    .bind(to_i64(final_size))
    .bind(now())
    .bind(now())
    .bind(id)
    .try_map(download_from_row)
    .fetch_optional(pool)
    .await
    .map_err(Into::into)
}

pub async fn schedule_download_retry(
    pool: &SqlitePool,
    id: &str,
    retry_at: &str,
    message: &str,
) -> Result<Option<Download>> {
    sqlx::query(
        "UPDATE downloads SET retry_count = COALESCE(retry_count, 0) + 1, next_retry_at = ?, status = 'queued', error = ?, updated_at = ? WHERE id = ? RETURNING *",
    )
    .bind(retry_at)
    .bind(message)
    .bind(now())
    .bind(id)
    .try_map(download_from_row)
    .fetch_optional(pool)
    .await
    .map_err(Into::into)
}

pub async fn update_download_filename(pool: &SqlitePool, id: &str, file_name: &str) -> Result<()> {
    sqlx::query("UPDATE downloads SET file_name = ?, updated_at = ? WHERE id = ?")
        .bind(file_name)
        .bind(now())
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn get_transfer_location(
    pool: &SqlitePool,
    id: &str,
) -> Result<Option<(String, String, DownloadStatus)>> {
    sqlx::query("SELECT destination, file_name, status FROM downloads WHERE id = ?")
        .bind(id)
        .try_map(|row: SqliteRow| {
            let status_text: String = row.try_get("status")?;
            let status = status_text.parse().map_err(|_| {
                sqlx::Error::Decode(format!("invalid download status: {status_text}").into())
            })?;
            Ok((
                row.try_get("destination")?,
                row.try_get("file_name")?,
                status,
            ))
        })
        .fetch_optional(pool)
        .await
        .map_err(Into::into)
}

pub async fn get_next_queued_id_urls(
    pool: &SqlitePool,
    limit: u32,
) -> Result<Vec<(String, String)>> {
    sqlx::query_as(
        "SELECT id, url FROM downloads WHERE status = 'queued' AND (next_retry_at IS NULL OR next_retry_at <= ?) ORDER BY COALESCE(queued_at, created_at) ASC LIMIT ?",
    )
    .bind(now())
    .bind(limit)
    .fetch_all(pool)
    .await
    .map_err(Into::into)
}

pub async fn get_notifications_enabled(pool: &SqlitePool) -> Result<bool> {
    get_bool_setting(pool, KEY_NOTIFICATIONS_ENABLED, true).await
}

pub async fn get_completion_preferences(pool: &SqlitePool) -> Result<(bool, bool)> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT key, value FROM settings WHERE key IN (?, ?)")
            .bind(KEY_NOTIFICATIONS_ENABLED)
            .bind(KEY_AUTO_OPEN_FOLDER_ON_COMPLETION)
            .fetch_all(pool)
            .await?;

    let mut notifications_enabled = true;
    let mut auto_open_folder = false;
    for (key, value) in rows {
        if key == KEY_NOTIFICATIONS_ENABLED {
            notifications_enabled = value.parse::<bool>().unwrap_or(true);
        } else if key == KEY_AUTO_OPEN_FOLDER_ON_COMPLETION {
            auto_open_folder = value.parse::<bool>().unwrap_or(false);
        }
    }

    Ok((notifications_enabled, auto_open_folder))
}

pub async fn get_segment_connections(pool: &SqlitePool) -> Result<u32> {
    let value = get_setting(pool, KEY_SEGMENT_CONNECTIONS)
        .await?
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(32);

    Ok(value.clamp(1, 64))
}

pub async fn get_notified_update_version(pool: &SqlitePool) -> Result<Option<String>> {
    get_setting(pool, KEY_NOTIFIED_UPDATE_VERSION).await
}

pub async fn set_notified_update_version(pool: &SqlitePool, value: &str) -> Result<()> {
    set_setting(pool, KEY_NOTIFIED_UPDATE_VERSION, value).await
}

pub async fn download_schedule_window(pool: &SqlitePool) -> Result<Option<(u32, u32)>> {
    let enabled = get_setting(pool, KEY_DOWNLOAD_SCHEDULE_ENABLED)
        .await?
        .as_deref()
        == Some("true");
    if !enabled {
        return Ok(None);
    }
    let start = get_setting(pool, KEY_DOWNLOAD_SCHEDULE_START)
        .await?
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|value| *value < 1440);
    let end = get_setting(pool, KEY_DOWNLOAD_SCHEDULE_END)
        .await?
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|value| *value < 1440);
    Ok(start.zip(end))
}

pub async fn get_global_speed_limit(pool: &SqlitePool) -> Result<Option<u64>> {
    Ok(get_setting(pool, KEY_GLOBAL_SPEED_LIMIT_BPS)
        .await?
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value > 0))
}

pub async fn save_app_settings(pool: &SqlitePool, settings: &AppSettings) -> Result<()> {
    let mut tx = pool.begin().await?;
    let bool_value = |value: bool| if value { "true" } else { "false" }.to_owned();
    let entries: Vec<(&str, Option<String>)> = vec![
        (
            KEY_DEFAULT_DOWNLOAD_DIRECTORY,
            Some(settings.default_download_directory.clone()),
        ),
        (
            KEY_DEFAULT_SPEED_LIMIT_BPS,
            settings
                .default_speed_limit_bps
                .filter(|value| *value > 0)
                .map(|value| value.to_string()),
        ),
        (
            KEY_GLOBAL_SPEED_LIMIT_BPS,
            settings
                .global_speed_limit_bps
                .filter(|value| *value > 0)
                .map(|value| value.to_string()),
        ),
        (
            KEY_MAX_CONCURRENT_DOWNLOADS,
            Some(settings.max_concurrent_downloads.max(1).to_string()),
        ),
        (
            KEY_SEGMENT_CONNECTIONS,
            Some(settings.segment_connections.clamp(1, 64).to_string()),
        ),
        (
            KEY_DEFAULT_MAX_RETRIES,
            Some(settings.default_max_retries.clamp(1, 20).to_string()),
        ),
        (
            KEY_DOWNLOAD_SCHEDULE_ENABLED,
            Some(bool_value(settings.download_schedule_enabled)),
        ),
        (
            KEY_DOWNLOAD_SCHEDULE_START,
            settings
                .download_schedule_start_minute
                .filter(|value| *value < 1440)
                .map(|value| value.to_string()),
        ),
        (
            KEY_DOWNLOAD_SCHEDULE_END,
            settings
                .download_schedule_end_minute
                .filter(|value| *value < 1440)
                .map(|value| value.to_string()),
        ),
        (
            KEY_AUTO_RESUME_INTERRUPTED,
            Some(bool_value(settings.auto_resume_interrupted_downloads)),
        ),
        (KEY_CLOSE_TO_TRAY, Some(bool_value(settings.close_to_tray))),
        (
            KEY_NOTIFICATIONS_ENABLED,
            Some(bool_value(settings.notifications_enabled)),
        ),
        (
            KEY_NOTIFICATION_SOUND,
            Some(bool_value(settings.notification_sound)),
        ),
        (
            KEY_BACKGROUND_UPDATE_NOTIFICATIONS,
            Some(bool_value(settings.background_update_notifications)),
        ),
        (
            KEY_PROXY_URL,
            settings
                .proxy_url
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned),
        ),
        (
            KEY_AUTO_OPEN_FOLDER_ON_COMPLETION,
            Some(bool_value(settings.auto_open_folder_on_completion)),
        ),
        (
            KEY_HISTORY_RETENTION_DAYS,
            settings
                .history_retention_days
                .filter(|value| *value > 0)
                .map(|value| value.to_string()),
        ),
        (
            KEY_HISTORY_MAX_ROWS,
            settings
                .history_max_rows
                .filter(|value| *value > 0)
                .map(|value| value.to_string()),
        ),
        (
            KEY_FIRST_RUN_COMPLETED,
            Some(bool_value(settings.first_run_completed)),
        ),
        (
            KEY_CATEGORIZE_DOWNLOADS_BY_TYPE,
            Some(bool_value(settings.categorize_downloads_by_type)),
        ),
        (KEY_THEME, Some(settings.theme.clone())),
        (
            KEY_DEFAULT_VIDEO_QUALITY,
            Some(settings.default_video_quality.clone()),
        ),
    ];

    for (key, value) in entries {
        match value {
            Some(value) => {
                sqlx::query(
                    r#"
                    INSERT INTO settings (key, value, updated_at)
                    VALUES (?, ?, ?)
                    ON CONFLICT(key) DO UPDATE SET
                        value = excluded.value,
                        updated_at = excluded.updated_at
                    "#,
                )
                .bind(key)
                .bind(value)
                .bind(now())
                .execute(&mut *tx)
                .await?;
            }
            None => {
                sqlx::query("DELETE FROM settings WHERE key = ?")
                    .bind(key)
                    .execute(&mut *tx)
                    .await?;
            }
        }
    }

    tx.commit().await?;
    Ok(())
}

pub async fn get_proxy_url(pool: &SqlitePool) -> Result<Option<String>> {
    Ok(get_setting(pool, KEY_PROXY_URL)
        .await?
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty()))
}

pub async fn update_download_max_retries(
    pool: &SqlitePool,
    id: &str,
    max_retries: u32,
) -> Result<()> {
    sqlx::query("UPDATE downloads SET max_retries = ?, updated_at = ? WHERE id = ?")
        .bind(max_retries as i64)
        .bind(now())
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn get_download_validators(
    pool: &SqlitePool,
    id: &str,
) -> Result<(Option<String>, Option<String>)> {
    let row = sqlx::query("SELECT etag, last_modified FROM downloads WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await?;

    Ok(match row {
        Some(r) => (
            r.try_get("etag").ok().flatten(),
            r.try_get("last_modified").ok().flatten(),
        ),
        None => (None, None),
    })
}

pub async fn clear_validators(pool: &SqlitePool, id: &str) -> Result<()> {
    sqlx::query(
        "UPDATE downloads SET etag = NULL, last_modified = NULL, updated_at = ? WHERE id = ?",
    )
    .bind(now())
    .bind(id)
    .execute(pool)
    .await?;

    Ok(())
}

pub async fn update_download_destination(
    pool: &SqlitePool,
    id: &str,
    destination: &str,
    file_name: &str,
) -> Result<Option<Download>> {
    sqlx::query(
        r#"
        UPDATE downloads
        SET destination = ?, file_name = ?, updated_at = ?
        WHERE id = ?
        RETURNING id, url, file_name, destination, temp_path, total_bytes, downloaded_bytes,
                  status, speed_bps, error, created_at, updated_at, queued_at, next_retry_at, speed_limit_bps,
                  COALESCE(retry_count, 0) as retry_count,
                  COALESCE(max_retries, 3) as max_retries,
                  checksum_sha256, custom_file_name, completed_at
        "#,
    )
    .bind(destination)
    .bind(file_name)
    .bind(now())
    .bind(id)
    .try_map(download_from_row)
    .fetch_optional(pool)
    .await
    .map_err(Into::into)
}

pub async fn update_download_paths(
    pool: &SqlitePool,
    id: &str,
    destination: &str,
    temp_path: &str,
    file_name: &str,
) -> Result<()> {
    sqlx::query(
        "UPDATE downloads SET destination = ?, temp_path = ?, file_name = ?, updated_at = ? WHERE id = ?",
    )
    .bind(destination)
    .bind(temp_path)
    .bind(file_name)
    .bind(now())
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn clear_next_retry_at(pool: &SqlitePool, id: &str) -> Result<()> {
    sqlx::query("UPDATE downloads SET next_retry_at = NULL WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

#[allow(dead_code)]
pub async fn set_next_retry_at(pool: &SqlitePool, id: &str, retry_at: &str) -> Result<()> {
    sqlx::query("UPDATE downloads SET next_retry_at = ?, updated_at = ? WHERE id = ?")
        .bind(retry_at)
        .bind(now())
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn set_download_checksum(
    pool: &SqlitePool,
    id: &str,
    checksum_sha256: Option<&str>,
) -> Result<Option<Download>> {
    sqlx::query("UPDATE downloads SET checksum_sha256 = ?, updated_at = ? WHERE id = ?")
        .bind(checksum_sha256)
        .bind(now())
        .bind(id)
        .execute(pool)
        .await?;

    get_download(pool, id).await
}

pub async fn get_history_cleanup_options(pool: &SqlitePool) -> Result<(Option<u32>, Option<u32>)> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT key, value FROM settings WHERE key IN (?, ?)")
            .bind(KEY_HISTORY_RETENTION_DAYS)
            .bind(KEY_HISTORY_MAX_ROWS)
            .fetch_all(pool)
            .await?;

    let mut retention_days = None;
    let mut max_rows = None;
    for (key, value) in rows {
        let parsed = value.parse::<u32>().ok().filter(|value| *value > 0);
        if key == KEY_HISTORY_RETENTION_DAYS {
            retention_days = parsed;
        } else if key == KEY_HISTORY_MAX_ROWS {
            max_rows = parsed;
        }
    }

    Ok((retention_days, max_rows))
}

pub async fn cleanup_history(
    pool: &SqlitePool,
    retention_days: Option<u32>,
    max_rows: Option<u32>,
) -> Result<Vec<String>> {
    let mut removed = Vec::new();

    if let Some(days) = retention_days.filter(|value| *value > 0) {
        let cutoff = chrono::Utc::now() - chrono::Duration::days(i64::from(days));
        let cutoff = cutoff.to_rfc3339();
        let ids: Vec<String> = sqlx::query_scalar(
            "DELETE FROM downloads WHERE status IN ('completed', 'failed', 'cancelled') AND updated_at < ? RETURNING id",
        )
        .bind(cutoff)
        .fetch_all(pool)
        .await?;
        removed.extend(ids);
    }

    if let Some(limit) = max_rows.filter(|value| *value > 0) {
        let ids: Vec<String> = sqlx::query_scalar(
            r#"
            DELETE FROM downloads
            WHERE id IN (
                SELECT id
                FROM downloads
                WHERE status IN ('completed', 'failed', 'cancelled')
                ORDER BY updated_at DESC
                LIMIT -1 OFFSET ?
            )
            RETURNING id
            "#,
        )
        .bind(limit as i64)
        .fetch_all(pool)
        .await?;
        removed.extend(ids);
    }

    // The retention delete removes rows before the row-count delete runs, so
    // the second query cannot return ids already present in `removed`.
    Ok(removed)
}

pub fn system_download_dir(app: &AppHandle) -> Result<PathBuf> {
    match app.path().download_dir() {
        Ok(path) => Ok(path),
        Err(_) => app
            .path()
            .app_data_dir()
            .map(|path| path.join("downloads"))
            .map_err(|error| DownloadError::Config(error.to_string())),
    }
}

async fn get_setting(pool: &SqlitePool, key: &str) -> Result<Option<String>> {
    let row = sqlx::query_scalar::<_, String>("SELECT value FROM settings WHERE key = ?")
        .bind(key)
        .fetch_optional(pool)
        .await?;

    Ok(row)
}

async fn get_bool_setting(pool: &SqlitePool, key: &str, fallback: bool) -> Result<bool> {
    Ok(get_setting(pool, key)
        .await?
        .and_then(|value| value.parse::<bool>().ok())
        .unwrap_or(fallback))
}

#[cfg(test)]
async fn get_u32_setting(pool: &SqlitePool, key: &str) -> Result<Option<u32>> {
    Ok(get_setting(pool, key)
        .await?
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|value| *value > 0))
}

async fn set_setting(pool: &SqlitePool, key: &str, value: &str) -> Result<()> {
    sqlx::query(
        r#"
        INSERT INTO settings (key, value, updated_at)
        VALUES (?, ?, ?)
        ON CONFLICT(key) DO UPDATE SET
            value = excluded.value,
            updated_at = excluded.updated_at
        "#,
    )
    .bind(key)
    .bind(value)
    .bind(now())
    .execute(pool)
    .await?;

    Ok(())
}

pub(crate) fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

fn to_i64(value: u64) -> i64 {
    value.min(i64::MAX as u64) as i64
}

fn download_from_row(row: SqliteRow) -> std::result::Result<Download, sqlx::Error> {
    Ok(Download::from(DownloadRow {
        id: row.try_get("id")?,
        url: row.try_get("url")?,
        file_name: row.try_get("file_name")?,
        destination: row.try_get("destination")?,
        temp_path: row.try_get("temp_path")?,
        total_bytes: row.try_get("total_bytes")?,
        downloaded_bytes: row.try_get("downloaded_bytes")?,
        status: row.try_get("status")?,
        speed_bps: row.try_get("speed_bps")?,
        error: row.try_get("error")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
        speed_limit_bps: row.try_get("speed_limit_bps")?,
        retry_count: row.try_get("retry_count")?,
        max_retries: row.try_get("max_retries")?,
        queued_at: row.try_get("queued_at")?,
        next_retry_at: row.try_get("next_retry_at")?,
        checksum_sha256: row.try_get("checksum_sha256")?,
        custom_file_name: row.try_get::<i64, _>("custom_file_name")? != 0,
        completed_at: row.try_get("completed_at")?,
    }))
}

pub async fn get_spawn_context(
    pool: &SqlitePool,
    id: &str,
) -> Result<Option<(Option<String>, String, String, String)>> {
    sqlx::query("SELECT media_format, url, temp_path, destination FROM downloads WHERE id = ?")
        .bind(id)
        .try_map(|row: SqliteRow| {
            Ok((
                row.try_get("media_format")?,
                row.try_get("url")?,
                row.try_get("temp_path")?,
                row.try_get("destination")?,
            ))
        })
        .fetch_optional(pool)
        .await
        .map_err(Into::into)
}

pub async fn insert_video_download(
    pool: &SqlitePool,
    download: &Download,
    media_format: &str,
) -> Result<()> {
    sqlx::query(
        r#"
        INSERT INTO downloads (
            id, url, file_name, destination, temp_path, total_bytes,
            downloaded_bytes, status, speed_bps, error, created_at, updated_at,
            speed_limit_bps, retry_count, max_retries,
            queued_at, checksum_sha256, custom_file_name, media_format
        )
        VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
        "#,
    )
    .bind(&download.id)
    .bind(&download.url)
    .bind(&download.file_name)
    .bind(&download.destination)
    .bind(&download.temp_path)
    .bind(download.total_bytes.map(to_i64))
    .bind(to_i64(download.downloaded_bytes))
    .bind(download.status.as_str())
    .bind(download.speed_bps)
    .bind(&download.error)
    .bind(&download.created_at)
    .bind(&download.updated_at)
    .bind(download.speed_limit_bps.map(to_i64))
    .bind(download.retry_count as i64)
    .bind(download.max_retries as i64)
    .bind(now())
    .bind(download.checksum_sha256.as_deref())
    .bind(download.custom_file_name)
    .bind(media_format)
    .execute(pool)
    .await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn in_memory_pool() -> SqlitePool {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("in-memory SQLite");
        migrate(&pool).await.expect("migration");
        pool
    }

    #[tokio::test]
    #[ignore = "manual empirical benchmark; run with --ignored --nocapture"]
    async fn benchmark_repeated_migration() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        migrate(&pool).await.unwrap();

        let started = std::time::Instant::now();
        for _ in 0..100 {
            migrate(&pool).await.unwrap();
        }
        println!(
            "repeated migration: {:.3} ms/run",
            started.elapsed().as_secs_f64() * 10.0
        );
    }

    #[tokio::test]
    async fn migration_is_idempotent() {
        let pool = in_memory_pool().await;
        // Running migration twice must not error
        migrate(&pool).await.expect("second migration run");
    }

    #[tokio::test]
    async fn insert_and_retrieve_download() {
        let pool = in_memory_pool().await;

        let mut dl = crate::models::Download::new(
            "test-id-1".to_string(),
            "https://example.com/file.zip".to_string(),
            "file.zip".to_string(),
            "/tmp/file.zip".to_string(),
            "/tmp/file.zip.part".to_string(),
            None,
        );
        dl.custom_file_name = true;

        insert_download(&pool, &dl).await.expect("insert");
        let result = get_download(&pool, "test-id-1").await.expect("get");
        assert!(result.is_some());
        let fetched = result.unwrap();
        assert_eq!(fetched.id, "test-id-1");
        assert_eq!(fetched.status, crate::models::DownloadStatus::Queued);
        assert!(fetched.custom_file_name);
    }

    #[tokio::test]
    async fn insert_video_download_preserves_recovery_fields() {
        let pool = in_memory_pool().await;
        let mut dl = crate::models::Download::new(
            "video-id".to_string(),
            "https://example.com/video".to_string(),
            "video.mp4".to_string(),
            "/tmp/video.mp4".to_string(),
            "/tmp/video.part".to_string(),
            None,
        );
        dl.custom_file_name = true;

        insert_video_download(&pool, &dl, "best")
            .await
            .expect("insert video");
        let fetched = get_download(&pool, "video-id")
            .await
            .expect("get")
            .expect("download exists");

        assert!(fetched.custom_file_name);
        assert_eq!(fetched.status, crate::models::DownloadStatus::Queued);
    }

    #[tokio::test]
    async fn set_status_changes_download_status() {
        let pool = in_memory_pool().await;

        let dl = crate::models::Download::new(
            "test-id-2".to_string(),
            "https://example.com/file.zip".to_string(),
            "file.zip".to_string(),
            "/tmp/file.zip".to_string(),
            "/tmp/file.zip.part".to_string(),
            None,
        );
        insert_download(&pool, &dl).await.expect("insert");

        let updated = set_status(
            &pool,
            "test-id-2",
            crate::models::DownloadStatus::Downloading,
            None,
        )
        .await
        .expect("set_status");
        assert_eq!(
            updated.unwrap().status,
            crate::models::DownloadStatus::Downloading
        );
    }

    #[tokio::test]
    async fn get_next_queued_respects_fifo_order() {
        let pool = in_memory_pool().await;

        for (index, id) in ["first", "second", "third"].into_iter().enumerate() {
            let mut dl = crate::models::Download::new(
                id.to_string(),
                format!("https://example.com/{id}.zip"),
                format!("{id}.zip"),
                format!("/tmp/{id}.zip"),
                format!("/tmp/{id}.zip.part"),
                None,
            );
            dl.created_at = format!("2025-01-01T00:00:0{index}Z");
            dl.updated_at = dl.created_at.clone();
            insert_download(&pool, &dl).await.expect("insert");
        }

        let queued = get_next_queued_id_urls(&pool, 10)
            .await
            .expect("get_next_queued_ids");
        assert_eq!(
            queued.into_iter().map(|(id, _)| id).collect::<Vec<_>>(),
            ["first", "second", "third"]
        );
    }

    #[tokio::test]
    async fn prioritize_download_moves_item_to_front_of_executor_queue() {
        let pool = in_memory_pool().await;

        for id in ["first", "second", "third"] {
            let dl = crate::models::Download::new(
                id.to_string(),
                format!("https://example.com/{id}.zip"),
                format!("{id}.zip"),
                format!("/tmp/{id}.zip"),
                format!("/tmp/{id}.zip.part"),
                None,
            );
            insert_download(&pool, &dl).await.expect("insert");
        }

        prioritize_download(&pool, "third")
            .await
            .expect("prioritize")
            .expect("download exists");
        let queued = get_next_queued_id_urls(&pool, 10)
            .await
            .expect("get_next_queued_ids");

        assert_eq!(queued.first().map(|(id, _)| id.as_str()), Some("third"));
    }

    #[tokio::test]
    async fn scheduled_retry_is_queued_but_hidden_until_due() {
        let pool = in_memory_pool().await;
        let dl = crate::models::Download::new(
            "retry".to_string(),
            "https://example.com/retry.zip".to_string(),
            "retry.zip".to_string(),
            "/tmp/retry.zip".to_string(),
            "/tmp/retry.zip.part".to_string(),
            None,
        );
        insert_download(&pool, &dl).await.expect("insert");

        let retry = schedule_download_retry(&pool, "retry", "2999-01-01T00:00:00Z", "retry later")
            .await
            .expect("schedule")
            .expect("download exists");
        assert_eq!(retry.status, crate::models::DownloadStatus::Queued);
        assert!(get_next_queued_id_urls(&pool, 10)
            .await
            .expect("queued scan")
            .is_empty());

        schedule_download_retry(&pool, "retry", "2000-01-01T00:00:00Z", "retry due")
            .await
            .expect("schedule");
        assert_eq!(
            get_next_queued_id_urls(&pool, 10)
                .await
                .expect("queued scan")
                .first()
                .map(|(id, _)| id.as_str()),
            Some("retry")
        );
    }

    #[tokio::test]
    async fn restart_without_auto_resume_pauses_interrupted_and_queued_rows() {
        let pool = in_memory_pool().await;
        for (id, status) in [("interrupted", "downloading"), ("waiting", "queued")] {
            let mut dl = crate::models::Download::new(
                id.to_string(),
                format!("https://example.com/{id}.zip"),
                format!("{id}.zip"),
                format!("/tmp/{id}.zip"),
                format!("/tmp/{id}.zip.part"),
                None,
            );
            dl.status = status.parse().unwrap();
            insert_download(&pool, &dl).await.expect("insert");
        }

        reset_interrupted(&pool, false, true).await.expect("reset");

        for id in ["interrupted", "waiting"] {
            assert_eq!(
                get_download_status(&pool, id).await.expect("status"),
                Some(crate::models::DownloadStatus::Paused)
            );
        }
    }

    #[tokio::test]
    async fn restart_without_auto_resume_keeps_scheduled_queue_rows_waiting() {
        let pool = in_memory_pool().await;
        for (id, status) in [("interrupted", "downloading"), ("waiting", "queued")] {
            let mut dl = crate::models::Download::new(
                id.to_string(),
                format!("https://example.com/{id}.zip"),
                format!("{id}.zip"),
                format!("/tmp/{id}.zip"),
                format!("/tmp/{id}.zip.part"),
                None,
            );
            dl.status = status.parse().unwrap();
            insert_download(&pool, &dl).await.expect("insert");
        }

        reset_interrupted(&pool, false, false).await.expect("reset");

        assert_eq!(
            get_download_status(&pool, "interrupted")
                .await
                .expect("status"),
            Some(crate::models::DownloadStatus::Paused)
        );
        assert_eq!(
            get_download_status(&pool, "waiting").await.expect("status"),
            Some(crate::models::DownloadStatus::Queued)
        );
    }

    #[tokio::test]
    async fn manual_retry_clears_backoff_and_resets_failed_retry_count() {
        let pool = in_memory_pool().await;
        let dl = crate::models::Download::new(
            "manual".to_string(),
            "https://example.com/manual.zip".to_string(),
            "manual.zip".to_string(),
            "/tmp/manual.zip".to_string(),
            "/tmp/manual.zip.part".to_string(),
            None,
        );
        insert_download(&pool, &dl).await.expect("insert");
        set_status(
            &pool,
            "manual",
            crate::models::DownloadStatus::Failed,
            Some("server error"),
        )
        .await
        .expect("mark failed");
        schedule_download_retry(&pool, "manual", "2999-01-01T00:00:00Z", "retry later")
            .await
            .expect("schedule");
        set_status(
            &pool,
            "manual",
            crate::models::DownloadStatus::Failed,
            Some("server error"),
        )
        .await
        .expect("mark failed again");

        let manual = queue_download_if_resumable(&pool, "manual")
            .await
            .expect("manual retry")
            .expect("download exists");

        assert_eq!(manual.status, crate::models::DownloadStatus::Queued);
        assert_eq!(manual.retry_count, 0);
        assert_eq!(manual.error, None);
        assert_eq!(manual.next_retry_at, None);
        assert_eq!(
            get_next_queued_id_urls(&pool, 10)
                .await
                .expect("queued scan")
                .first()
                .map(|(id, _)| id.as_str()),
            Some("manual")
        );
    }

    #[tokio::test]
    async fn resume_all_overrides_scheduled_retry_backoff() {
        let pool = in_memory_pool().await;
        let dl = crate::models::Download::new(
            "bulk".to_string(),
            "https://example.com/bulk.zip".to_string(),
            "bulk.zip".to_string(),
            "/tmp/bulk.zip".to_string(),
            "/tmp/bulk.zip.part".to_string(),
            None,
        );
        insert_download(&pool, &dl).await.expect("insert");
        schedule_download_retry(&pool, "bulk", "2999-01-01T00:00:00Z", "retry later")
            .await
            .expect("schedule");
        reset_interrupted(&pool, false, true)
            .await
            .expect("pause queued retry");

        let rows = set_all_paused_to_queued(&pool).await.expect("resume all");

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].next_retry_at, None);
        assert_eq!(
            get_next_queued_id_urls(&pool, 10)
                .await
                .expect("queued scan")
                .first()
                .map(|(id, _)| id.as_str()),
            Some("bulk")
        );
    }

    #[tokio::test]
    async fn prioritize_overrides_scheduled_retry_backoff() {
        let pool = in_memory_pool().await;
        let dl = crate::models::Download::new(
            "priority".to_string(),
            "https://example.com/priority.zip".to_string(),
            "priority.zip".to_string(),
            "/tmp/priority.zip".to_string(),
            "/tmp/priority.zip.part".to_string(),
            None,
        );
        insert_download(&pool, &dl).await.expect("insert");
        schedule_download_retry(&pool, "priority", "2999-01-01T00:00:00Z", "retry later")
            .await
            .expect("schedule");

        let priority = prioritize_download(&pool, "priority")
            .await
            .expect("prioritize")
            .expect("download exists");

        assert_eq!(priority.next_retry_at, None);
        assert_eq!(
            get_next_queued_id_urls(&pool, 10)
                .await
                .expect("queued scan")
                .first()
                .map(|(id, _)| id.as_str()),
            Some("priority")
        );
    }

    #[tokio::test]
    async fn bulk_pause_returns_affected_ids() {
        let pool = in_memory_pool().await;

        for id in ["q1", "q2", "d1"] {
            let status = if id.starts_with('q') {
                "queued"
            } else {
                "downloading"
            };
            let dl = crate::models::Download::new(
                id.to_string(),
                format!("https://example.com/{id}.zip"),
                format!("{id}.zip"),
                format!("/tmp/{id}.zip"),
                format!("/tmp/{id}.zip.part"),
                None,
            );
            insert_download(&pool, &dl).await.expect("insert");
            if status != "queued" {
                set_status(&pool, id, crate::models::DownloadStatus::Downloading, None)
                    .await
                    .expect("set status");
            }
        }

        let paused = set_all_downloading_and_queued_to_paused(&pool)
            .await
            .expect("pause all");
        assert_eq!(paused.len(), 3);
    }

    #[tokio::test]
    async fn settings_round_trip() {
        let pool = in_memory_pool().await;

        set_setting(&pool, KEY_MAX_CONCURRENT_DOWNLOADS, "5")
            .await
            .expect("set");
        let summary = get_executor_summary(&pool).await.expect("summary");
        assert_eq!(summary.max_concurrent, 5);
    }

    #[tokio::test]
    async fn executor_summary_counts_statuses_and_speed() {
        let pool = in_memory_pool().await;

        for (id, status) in [
            ("active", crate::models::DownloadStatus::Downloading),
            ("queued", crate::models::DownloadStatus::Queued),
            ("paused", crate::models::DownloadStatus::Paused),
            ("completed", crate::models::DownloadStatus::Completed),
            ("failed", crate::models::DownloadStatus::Failed),
            ("cancelled", crate::models::DownloadStatus::Cancelled),
        ] {
            let dl = crate::models::Download::new(
                id.to_string(),
                format!("https://example.com/{id}.zip"),
                format!("{id}.zip"),
                format!("/tmp/{id}.zip"),
                format!("/tmp/{id}.zip.part"),
                None,
            );
            insert_download(&pool, &dl).await.expect("insert");
            set_status(&pool, id, status, None)
                .await
                .expect("set status");
        }
        sqlx::query("UPDATE downloads SET speed_bps = 1024.0 WHERE id = 'active'")
            .execute(&pool)
            .await
            .expect("set speed");

        let summary = get_executor_summary(&pool).await.expect("summary");
        assert_eq!(summary.active, 1);
        assert_eq!(summary.queued, 1);
        assert_eq!(summary.paused, 1);
        assert_eq!(summary.completed, 1);
        assert_eq!(summary.failed, 1);
        assert_eq!(summary.cancelled, 1);
        assert_eq!(summary.total_speed_bps, 1024.0);
    }

    #[tokio::test]
    async fn executor_summary_decodes_zero_speed_as_real() {
        let pool = in_memory_pool().await;
        let dl = crate::models::Download::new(
            "zero-speed".to_string(),
            "https://example.com/zero.zip".to_string(),
            "zero.zip".to_string(),
            "/tmp/zero.zip".to_string(),
            "/tmp/zero.zip.part".to_string(),
            None,
        );
        insert_download(&pool, &dl).await.expect("insert");
        set_status(
            &pool,
            "zero-speed",
            crate::models::DownloadStatus::Downloading,
            None,
        )
        .await
        .expect("set status");

        let summary = get_executor_summary(&pool).await.expect("summary");

        assert_eq!(summary.active, 1);
        assert_eq!(summary.total_speed_bps, 0.0);
    }

    #[tokio::test]
    async fn extended_settings_parse_round_trip() {
        let pool = in_memory_pool().await;

        set_setting(&pool, KEY_GLOBAL_SPEED_LIMIT_BPS, "2000000")
            .await
            .expect("global limit");
        set_setting(&pool, KEY_NOTIFICATIONS_ENABLED, "false")
            .await
            .expect("notifications");
        set_setting(&pool, KEY_HISTORY_RETENTION_DAYS, "14")
            .await
            .expect("retention");
        set_setting(&pool, KEY_HISTORY_MAX_ROWS, "500")
            .await
            .expect("rows");

        assert_eq!(
            get_global_speed_limit(&pool).await.expect("get global"),
            Some(2_000_000),
        );
        assert_eq!(
            get_u32_setting(&pool, KEY_HISTORY_RETENTION_DAYS)
                .await
                .expect("get retention"),
            Some(14),
        );
        assert_eq!(
            get_u32_setting(&pool, KEY_HISTORY_MAX_ROWS)
                .await
                .expect("get rows"),
            Some(500),
        );
        assert!(!get_bool_setting(&pool, KEY_NOTIFICATIONS_ENABLED, true)
            .await
            .expect("get notifications"));
    }

    #[tokio::test]
    #[ignore = "manual empirical benchmark; run with --ignored --nocapture"]
    async fn benchmark_update_progress() {
        let pool = in_memory_pool().await;
        let dl = crate::models::Download::new(
            "bench-progress".to_string(),
            "https://example.com/bench.bin".to_string(),
            "bench.bin".to_string(),
            "/tmp/bench.bin".to_string(),
            "/tmp/bench.bin.part".to_string(),
            None,
        );
        insert_download(&pool, &dl).await.expect("insert");
        set_status(
            &pool,
            "bench-progress",
            crate::models::DownloadStatus::Downloading,
            None,
        )
        .await
        .expect("downloading status");

        const ITERATIONS: u64 = 2_000;
        let started = std::time::Instant::now();
        for index in 0..ITERATIONS {
            update_progress(
                &pool,
                "bench-progress",
                index,
                Some(ITERATIONS),
                1_000_000.0,
            )
            .await
            .expect("update progress");
        }
        let elapsed = started.elapsed();
        println!(
            "update_progress: {ITERATIONS} iterations in {:.3}s ({:.1} µs/update)",
            elapsed.as_secs_f64(),
            elapsed.as_secs_f64() * 1_000_000.0 / ITERATIONS as f64
        );
    }
}
