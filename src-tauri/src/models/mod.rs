// SPDX-FileCopyrightText: 2025 MisplacedOrange
// SPDX-License-Identifier: GPL-3.0-only

use serde::{Deserialize, Serialize};
use std::{fmt, str::FromStr};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum DownloadStatus {
    Queued,
    Downloading,
    Paused,
    Completed,
    Failed,
    Cancelled,
}

impl DownloadStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Downloading => "downloading",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Cancelled | Self::Failed)
    }
}

impl fmt::Display for DownloadStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for DownloadStatus {
    type Err = ();

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "queued" => Ok(Self::Queued),
            "downloading" => Ok(Self::Downloading),
            "paused" => Ok(Self::Paused),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            "cancelled" => Ok(Self::Cancelled),
            _ => Err(()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartDownloadRequest {
    pub url: String,
    #[serde(default)]
    pub file_name: Option<String>,
    #[serde(default)]
    pub directory: Option<String>,
    #[serde(default)]
    pub speed_limit_bps: Option<u64>,
    #[serde(default)]
    pub checksum_sha256: Option<String>,
    #[serde(default)]
    pub start_paused: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppSettings {
    pub default_download_directory: String,
    pub default_speed_limit_bps: Option<u64>,
    pub global_speed_limit_bps: Option<u64>,
    pub proxy_url: Option<String>,
    pub max_concurrent_downloads: u32,
    pub segment_connections: u32,
    pub default_max_retries: u32,
    pub auto_resume_interrupted_downloads: bool,
    pub download_schedule_enabled: bool,
    pub download_schedule_start_minute: Option<u32>,
    pub download_schedule_end_minute: Option<u32>,
    pub close_to_tray: bool,
    pub notifications_enabled: bool,
    pub notification_sound: bool,
    pub background_update_notifications: bool,
    pub auto_open_folder_on_completion: bool,
    pub categorize_downloads_by_type: bool,
    pub history_retention_days: Option<u32>,
    pub history_max_rows: Option<u32>,
    pub first_run_completed: bool,
    pub theme: String,
    pub default_video_quality: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchStartDownloadResult {
    pub url: String,
    pub download: Option<Download>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateDownloadOptionsRequest {
    pub id: String,
    #[serde(default)]
    pub speed_limit_bps: Option<u64>,
    #[serde(default)]
    pub clear_speed_limit: bool,
    #[serde(default)]
    pub max_retries: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutorSummary {
    pub active: i64,
    pub queued: i64,
    pub paused: i64,
    pub completed: i64,
    pub failed: i64,
    pub cancelled: i64,
    pub max_concurrent: u32,
    pub total_speed_bps: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadProgress {
    pub id: String,
    pub total_bytes: Option<u64>,
    pub downloaded_bytes: u64,
    pub progress: f64,
    pub speed_bps: f64,
    pub eta_seconds: Option<u64>,
    pub status: DownloadStatus,
    pub updated_at: String,
}

impl DownloadProgress {
    pub fn new(
        id: String,
        total_bytes: Option<u64>,
        downloaded_bytes: u64,
        speed_bps: f64,
        eta_seconds: Option<u64>,
        status: DownloadStatus,
        updated_at: String,
    ) -> Self {
        let progress = match total_bytes {
            Some(total) if total > 0 => {
                ((downloaded_bytes as f64 / total as f64) * 100.0).min(100.0)
            }
            Some(_) => 100.0,
            None => 0.0,
        };

        Self {
            id,
            total_bytes,
            downloaded_bytes,
            progress,
            speed_bps,
            eta_seconds,
            status,
            updated_at,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Download {
    pub id: String,
    pub url: String,
    pub file_name: String,
    pub destination: String,
    pub temp_path: String,
    pub total_bytes: Option<u64>,
    pub downloaded_bytes: u64,
    pub progress: f64,
    pub speed_bps: f64,
    pub eta_seconds: Option<u64>,
    pub status: DownloadStatus,
    pub error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub completed_at: Option<String>,
    pub queued_at: Option<String>,
    pub next_retry_at: Option<String>,
    pub speed_limit_bps: Option<u64>,
    pub retry_count: u32,
    pub max_retries: u32,
    pub checksum_sha256: Option<String>,
    pub custom_file_name: bool,
}

impl Download {
    pub fn new(
        id: String,
        url: String,
        file_name: String,
        destination: String,
        temp_path: String,
        speed_limit_bps: Option<u64>,
    ) -> Self {
        let now = chrono::Utc::now().to_rfc3339();

        Self {
            id,
            url,
            file_name,
            destination,
            temp_path,
            total_bytes: None,
            downloaded_bytes: 0,
            progress: 0.0,
            speed_bps: 0.0,
            eta_seconds: None,
            status: DownloadStatus::Queued,
            error: None,
            created_at: now.clone(),
            updated_at: now.clone(),
            completed_at: None,
            queued_at: Some(now),
            next_retry_at: None,
            speed_limit_bps,
            retry_count: 0,
            max_retries: 3,
            checksum_sha256: None,
            custom_file_name: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DownloadRow {
    pub id: String,
    pub url: String,
    pub file_name: String,
    pub destination: String,
    pub temp_path: String,
    pub total_bytes: Option<i64>,
    pub downloaded_bytes: i64,
    pub status: String,
    pub speed_bps: f64,
    pub error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub completed_at: Option<String>,
    pub queued_at: Option<String>,
    pub next_retry_at: Option<String>,
    pub speed_limit_bps: Option<i64>,
    pub retry_count: i64,
    pub max_retries: i64,
    pub checksum_sha256: Option<String>,
    pub custom_file_name: bool,
}

impl From<DownloadRow> for Download {
    fn from(row: DownloadRow) -> Self {
        let total_bytes = row.total_bytes.and_then(non_negative_u64);
        let downloaded_bytes = non_negative_u64(row.downloaded_bytes).unwrap_or(0);
        let progress = match total_bytes {
            Some(total) if total > 0 => {
                ((downloaded_bytes as f64 / total as f64) * 100.0).min(100.0)
            }
            Some(_) => 100.0,
            None => 0.0,
        };

        Self {
            id: row.id,
            url: row.url,
            file_name: row.file_name,
            destination: row.destination,
            temp_path: row.temp_path,
            total_bytes,
            downloaded_bytes,
            progress,
            speed_bps: row.speed_bps.max(0.0),
            eta_seconds: None,
            status: DownloadStatus::from_str(&row.status).unwrap_or(DownloadStatus::Failed),
            error: row.error,
            created_at: row.created_at,
            updated_at: row.updated_at,
            completed_at: row.completed_at,
            queued_at: row.queued_at,
            next_retry_at: row.next_retry_at,
            speed_limit_bps: row.speed_limit_bps.and_then(non_negative_u64),
            retry_count: row.retry_count.max(0) as u32,
            max_retries: row.max_retries.max(0) as u32,
            checksum_sha256: row.checksum_sha256,
            custom_file_name: row.custom_file_name,
        }
    }
}

pub(crate) fn non_negative_u64(value: i64) -> Option<u64> {
    if value < 0 {
        None
    } else {
        Some(value as u64)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreflightResult {
    pub url: String,
    pub file_name: Option<String>,
    pub content_length: Option<u64>,
    pub content_type: Option<String>,
    pub supports_range: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChecksumResult {
    pub id: String,
    pub computed_sha256: String,
    pub expected_sha256: Option<String>,
    /// `None` when no stored hash exists to compare against.
    pub matched: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCheckResult {
    pub current_version: String,
    pub latest_version: Option<String>,
    pub release_url: Option<String>,
    pub update_available: bool,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartVideoDownloadRequest {
    pub url: String,
    pub quality: String,
    pub title: String,
    #[serde(default)]
    pub directory: Option<String>,
}
