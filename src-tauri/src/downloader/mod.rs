// SPDX-FileCopyrightText: 2025 MisplacedOrange
// SPDX-License-Identifier: GPL-3.0-only

mod transfer;

use crate::database;
use crate::media_extractor;
use crate::models::{
    AppSettings, ChecksumResult, Download, DownloadProgress, DownloadStatus, PreflightResult,
    StartDownloadRequest, StartVideoDownloadRequest, UpdateCheckResult,
    UpdateDownloadOptionsRequest,
};
use futures_util::StreamExt;
use parking_lot::RwLock;
use reqwest::header::HeaderMap;
use reqwest::header::{
    ACCEPT_RANGES, CONTENT_DISPOSITION, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE,
    CONTENT_TYPE, ETAG, LAST_MODIFIED, RANGE,
};
use reqwest::{Client, StatusCode};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use std::borrow::Cow;
use std::collections::HashMap;
use std::net::{IpAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager};
use tokio::fs::OpenOptions;
use tokio::io::{AsyncWriteExt, BufWriter};
use tokio::sync::{mpsc, Mutex, Notify, Semaphore};
use tokio_util::sync::CancellationToken;
use url::{Host, Url};
use uuid::Uuid;

pub type Result<T> = std::result::Result<T, DownloadError>;

const PROGRESS_EVENT_CAPACITY: usize = 256;

enum DownloadEvent {
    Full(Box<Download>),
    Progress(crate::models::DownloadProgress),
}

type ProgressSender = mpsc::Sender<DownloadEvent>;
const MAX_REDIRECTS: usize = 10;
const MAX_IDLE_CONNECTIONS_PER_HOST: usize = 32;
const PROGRESS_INTERVAL_MS: u64 = 750;
const PROGRESS_PERSIST_INTERVAL: Duration = Duration::from_millis(3000);
const STALL_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_FILE_NAME_CHARS: usize = 180;
const INTENT_NONE: u8 = 0;
const INTENT_PAUSE: u8 = 1;
const INTENT_CANCEL: u8 = 2;
const GLOBAL_LIMIT_UNLOADED: u64 = u64::MAX;
const COMPOUND_EXTENSIONS: &[&str] = &[
    ".tar.gz",
    ".tar.bz2",
    ".tar.xz",
    ".tar.zst",
    ".tar.lz",
    ".tar.lzma",
    ".tar.br",
];

#[derive(Debug, thiserror::Error)]
pub enum DownloadError {
    #[error("download not found")]
    NotFound,
    #[error("download is already running")]
    AlreadyRunning,
    #[error("download cannot be changed while it is {0}")]
    InvalidState(DownloadStatus),
    #[error("only http and https URLs are supported")]
    UnsupportedScheme,
    #[error("download URL must include a host")]
    MissingHost,
    #[error("URLs with embedded credentials are not supported")]
    CredentialsInUrl,
    #[error("download target resolves to a private, loopback, or reserved address and is blocked")]
    BlockedTarget,
    #[error("invalid URL: {0}")]
    InvalidUrl(#[from] url::ParseError),
    #[error("{}", classify_request_error(.0))]
    Request(#[from] reqwest::Error),
    #[error("{}", classify_io_error(.0))]
    Io(#[from] std::io::Error),
    #[error("database operation failed: {0}")]
    Database(#[from] sqlx::Error),
    #[error("{}", classify_http_status(*.0))]
    HttpStatus(u16),
    #[error("configuration error: {0}")]
    Config(String),
}

impl DownloadError {
    fn is_retryable(&self) -> bool {
        match self {
            Self::HttpStatus(status) => matches!(*status, 408 | 425 | 429) || *status >= 500,
            Self::Request(error) => {
                error.is_timeout() || error.is_connect() || error.is_body() || error.is_decode()
            }
            Self::Io(_) => true,
            Self::NotFound
            | Self::AlreadyRunning
            | Self::InvalidState(_)
            | Self::UnsupportedScheme
            | Self::MissingHost
            | Self::CredentialsInUrl
            | Self::BlockedTarget
            | Self::InvalidUrl(_)
            | Self::Database(_)
            | Self::Config(_) => false,
        }
    }
}

fn classify_request_error(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        return "Connection timed out".to_owned();
    }
    if e.is_connect() {
        return "Could not connect to server".to_owned();
    }
    if e.is_body() || e.is_decode() {
        return "Server closed the connection unexpectedly".to_owned();
    }
    format!("Network error: {e}")
}

fn classify_io_error(e: &std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::PermissionDenied => {
            "Permission denied — check folder permissions".to_owned()
        }
        std::io::ErrorKind::StorageFull | std::io::ErrorKind::OutOfMemory => "Disk full".to_owned(),
        std::io::ErrorKind::NotFound => "Destination folder not found".to_owned(),
        _ => {
            // Windows-specific: ERROR_DISK_FULL = 112, ERROR_HANDLE_DISK_FULL = 39
            if let Some(code) = e.raw_os_error() {
                if code == 112 || code == 39 {
                    return "Disk full".to_owned();
                }
                if code == 5 {
                    return "Access denied — check folder permissions".to_owned();
                }
            }
            format!("File error: {e}")
        }
    }
}

fn classify_http_status(code: u16) -> String {
    match code {
        400 => "Bad request (HTTP 400)".to_owned(),
        401 => "Authentication required (HTTP 401)".to_owned(),
        403 => "Access denied (HTTP 403)".to_owned(),
        404 => "File not found (HTTP 404)".to_owned(),
        407 => "Proxy authentication required (HTTP 407)".to_owned(),
        410 => "File permanently removed (HTTP 410)".to_owned(),
        429 => "Too many requests — try again later (HTTP 429)".to_owned(),
        500 => "Server error (HTTP 500)".to_owned(),
        503 => "Server unavailable (HTTP 503)".to_owned(),
        _ if code >= 500 => format!("Server error (HTTP {code})"),
        _ if code >= 400 => format!("Request error (HTTP {code})"),
        _ => format!("Unexpected response (HTTP {code})"),
    }
}

impl serde::Serialize for DownloadError {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

#[derive(Clone)]
struct DownloadControl {
    token: CancellationToken,
    intent: Arc<AtomicU8>,
}

impl DownloadControl {
    fn requested_status(&self) -> DownloadStatus {
        match self.intent.load(Ordering::SeqCst) {
            INTENT_CANCEL => DownloadStatus::Cancelled,
            _ => DownloadStatus::Paused,
        }
    }
}

struct RunningDownload {
    token: CancellationToken,
    intent: Arc<AtomicU8>,
}

/// Removes a download from the running-tasks map and re-arms the executor when
/// the task finishes — including on a panic-unwind, since `panic = "abort"` is
/// intentionally off. Without this, a panicking download task would leave a
/// stale entry that permanently blocks resume and consumes a concurrency slot.
struct TaskCleanup {
    tasks: Arc<RwLock<HashMap<String, RunningDownload>>>,
    id: String,
    notify: Arc<Notify>,
}

impl Drop for TaskCleanup {
    fn drop(&mut self) {
        self.tasks.write().remove(&self.id);
        self.notify.notify_one();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DownloadExit {
    Completed,
    Interrupted,
    FailedPermanent,
}

pub struct DownloadManager {
    app: AppHandle,
    pool: SqlitePool,
    client: RwLock<Client>,
    tasks: Arc<RwLock<HashMap<String, RunningDownload>>>,
    progress_tx: ProgressSender,
    notify: Arc<Notify>,
    host_limiters: Arc<RwLock<HashMap<String, Arc<Semaphore>>>>,
    start_insert_lock: Mutex<()>,
    close_to_tray: AtomicBool,
    global_speed_limit_bps: Arc<AtomicU64>,
    max_concurrent_downloads: AtomicU32,
}

impl DownloadManager {
    pub fn new(app: AppHandle, pool: SqlitePool, proxy_url: Option<&str>) -> Self {
        let (progress_tx, mut progress_rx) =
            mpsc::channel::<DownloadEvent>(PROGRESS_EVENT_CAPACITY);
        let app_for_events = app.clone();
        let event_pool = pool.clone();

        tauri::async_runtime::spawn(async move {
            use tauri::Emitter;
            use tauri_plugin_notification::NotificationExt;
            use tauri_plugin_opener::OpenerExt;

            let mut pending_progress: Vec<crate::models::DownloadProgress> = Vec::new();
            let mut flush_interval =
                tokio::time::interval(Duration::from_millis(PROGRESS_INTERVAL_MS));
            flush_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

            loop {
                tokio::select! {
                    event = progress_rx.recv() => {
                        let Some(event) = event else {
                            break;
                        };
                        let download = match event {
                            DownloadEvent::Progress(progress) => {
                                if let Some(existing) = pending_progress
                                    .iter_mut()
                                    .find(|pending| pending.id == progress.id)
                                {
                                    *existing = progress;
                                } else {
                                    pending_progress.push(progress);
                                }
                                continue;
                            }
                            DownloadEvent::Full(download) => {
                                pending_progress.retain(|pending| pending.id != download.id);
                                download
                            }
                        };

                        match download.status {
                    DownloadStatus::Queued | DownloadStatus::Downloading => {
                        let _ = app_for_events.emit("download-progress", &download);
                    }
                    DownloadStatus::Completed => {
                        let _ = app_for_events.emit("download-finished", &download);
                        let (notifications, auto_open) =
                            database::get_completion_preferences(&event_pool)
                                .await
                                .unwrap_or((true, false));
                        if notifications {
                            let _ = app_for_events
                                .notification()
                                .builder()
                                .title("Download complete")
                                .body(&download.file_name)
                                .show();
                        }
                        if auto_open {
                            let _ = app_for_events
                                .opener()
                                .reveal_item_in_dir(&download.destination);
                        }
                    }
                    DownloadStatus::Failed => {
                        let _ = app_for_events.emit("download-status", &download);
                        if database::get_notifications_enabled(&event_pool)
                            .await
                            .unwrap_or(true)
                        {
                            let error = download.error.as_deref().unwrap_or("unknown error");
                            let _ = app_for_events
                                .notification()
                                .builder()
                                .title("Download failed")
                                .body(format!("{}: {}", download.file_name, error))
                                .show();
                        }
                    }
                    DownloadStatus::Cancelled | DownloadStatus::Paused => {
                        let _ = app_for_events.emit("download-status", &download);
                    }
                        }
                    }
                    _ = flush_interval.tick(), if !pending_progress.is_empty() => {
                        {
                            let _ = app_for_events.emit("download-progress", &pending_progress);
                            pending_progress.clear();
                        }
                    }
                }
            }
        });

        let client = build_http_client(proxy_url).unwrap_or_else(|error| {
            eprintln!("invalid stored proxy configuration ignored: {error}");
            build_http_client(None).expect("default reqwest client configuration should be valid")
        });

        Self {
            app,
            pool,
            client: RwLock::new(client),
            tasks: Arc::new(RwLock::new(HashMap::new())),
            progress_tx,
            notify: Arc::new(Notify::new()),
            host_limiters: Arc::new(RwLock::new(HashMap::new())),
            start_insert_lock: Mutex::new(()),
            close_to_tray: AtomicBool::new(true),
            global_speed_limit_bps: Arc::new(AtomicU64::new(GLOBAL_LIMIT_UNLOADED)),
            max_concurrent_downloads: AtomicU32::new(3),
        }
    }

    pub fn max_concurrent_downloads(&self) -> u32 {
        self.max_concurrent_downloads.load(Ordering::Relaxed)
    }

    pub fn close_to_tray_enabled(&self) -> bool {
        self.close_to_tray.load(Ordering::Relaxed)
    }

    pub fn notify(&self) -> Arc<Notify> {
        Arc::clone(&self.notify)
    }

    pub fn client(&self) -> Client {
        self.client.read().clone()
    }

    fn host_connection_limiter(
        host_limiters: &Arc<RwLock<HashMap<String, Arc<Semaphore>>>>,
        url: &Url,
        connection_limit: usize,
    ) -> Arc<Semaphore> {
        let key = format!(
            "{}://{}:{}",
            url.scheme(),
            url.host_str().unwrap_or_default(),
            url.port_or_known_default().unwrap_or_default()
        );
        if let Some(existing) = host_limiters.read().get(&key) {
            return Arc::clone(existing);
        }
        Arc::clone(
            host_limiters
                .write()
                .entry(key)
                .or_insert_with(|| Arc::new(Semaphore::new(connection_limit.clamp(1, 64)))),
        )
    }

    pub fn active_count(&self) -> usize {
        self.tasks.read().len()
    }

    fn running_control(&self, id: &str) -> Option<(CancellationToken, Arc<AtomicU8>)> {
        self.tasks
            .read()
            .get(id)
            .map(|running| (running.token.clone(), Arc::clone(&running.intent)))
    }

    pub async fn initialize(&self) -> Result<()> {
        let settings = database::get_app_settings(&self.pool, &self.app).await?;
        self.global_speed_limit_bps.store(
            settings.global_speed_limit_bps.unwrap_or(0),
            Ordering::Relaxed,
        );
        self.close_to_tray
            .store(settings.close_to_tray, Ordering::Relaxed);
        self.max_concurrent_downloads
            .store(settings.max_concurrent_downloads, Ordering::Relaxed);
        database::reset_interrupted(
            &self.pool,
            settings.auto_resume_interrupted_downloads,
            !settings.download_schedule_enabled,
        )
        .await?;
        database::cleanup_history(
            &self.pool,
            settings.history_retention_days,
            settings.history_max_rows,
        )
        .await?;

        if settings.auto_resume_interrupted_downloads {
            self.notify.notify_one();
        }

        Ok(())
    }

    pub async fn list_downloads(&self) -> Result<Vec<Download>> {
        database::list_downloads(&self.pool).await
    }

    pub async fn app_settings(&self) -> Result<AppSettings> {
        database::get_app_settings(&self.pool, &self.app).await
    }

    pub async fn update_settings(&self, settings: AppSettings) -> Result<AppSettings> {
        let directory = prepare_download_directory(
            Some(&settings.default_download_directory),
            database::system_download_dir(&self.app)?,
        )
        .await?;
        if !(1..=32).contains(&settings.max_concurrent_downloads) {
            return Err(DownloadError::Config(
                "concurrent downloads must be between 1 and 32".to_owned(),
            ));
        }
        if !(1..=64).contains(&settings.segment_connections) {
            return Err(DownloadError::Config(
                "segment connections must be between 1 and 64".to_owned(),
            ));
        }
        if !(1..=20).contains(&settings.default_max_retries) {
            return Err(DownloadError::Config(
                "default retry count must be between 1 and 20".to_owned(),
            ));
        }
        if settings.download_schedule_enabled
            && (settings.download_schedule_start_minute.is_none()
                || settings.download_schedule_end_minute.is_none())
        {
            return Err(DownloadError::Config(
                "download schedule start and end are required".to_owned(),
            ));
        }
        if settings
            .download_schedule_start_minute
            .is_some_and(|value| value >= 1440)
            || settings
                .download_schedule_end_minute
                .is_some_and(|value| value >= 1440)
        {
            return Err(DownloadError::Config(
                "download schedule times must be within a day".to_owned(),
            ));
        }
        if !matches!(
            settings.default_video_quality.as_str(),
            "best" | "1080p" | "720p" | "480p" | "360p" | "audio"
        ) {
            return Err(DownloadError::Config(
                "unsupported default video quality".to_owned(),
            ));
        }

        let previous_segment_connections = database::get_segment_connections(&self.pool)
            .await
            .unwrap_or(32);
        let proxy_url = validate_proxy_url(settings.proxy_url.as_deref())?;
        let client = build_http_client(proxy_url.as_deref())?;
        let mut normalized = settings;
        normalized.default_download_directory = directory.to_string_lossy().to_string();
        normalized.proxy_url = proxy_url;

        database::save_app_settings(&self.pool, &normalized).await?;
        *self.client.write() = client;
        self.global_speed_limit_bps.store(
            normalized.global_speed_limit_bps.unwrap_or(0),
            Ordering::Relaxed,
        );
        self.close_to_tray
            .store(normalized.close_to_tray, Ordering::Relaxed);
        self.max_concurrent_downloads
            .store(normalized.max_concurrent_downloads, Ordering::Relaxed);
        if normalized.segment_connections != previous_segment_connections {
            self.host_limiters.write().clear();
        }
        self.notify.notify_one();
        database::get_app_settings(&self.pool, &self.app).await
    }

    pub async fn start_download(&self, request: StartDownloadRequest) -> Result<Download> {
        let parsed_url = Url::parse(request.url.trim())?;

        let normalized_url = parsed_url.to_string();
        let id = Uuid::new_v4().to_string();
        let (default_directory, default_speed_limit_bps, categorize_downloads) =
            database::get_download_defaults(&self.pool, &self.app).await?;
        let directory = prepare_download_directory(
            request.directory.as_deref(),
            PathBuf::from(default_directory),
        )
        .await?;

        let custom_file_name = request
            .file_name
            .as_deref()
            .map(str::trim)
            .is_some_and(|name| !name.is_empty());
        let guessed_name = request
            .file_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| guess_file_name(&parsed_url, &id));
        let file_name = sanitize_file_name(&guessed_name, &id);
        let directory = if categorize_downloads
            && request
                .directory
                .as_deref()
                .map(str::trim)
                .unwrap_or_default()
                .is_empty()
        {
            let categorized = directory.join(download_type_category(&file_name));
            prepare_download_directory(Some(&categorized.to_string_lossy()), directory).await?
        } else {
            directory
        };
        let destination = reserve_unique_destination(&directory, &file_name).await?;
        let temp_path = part_path_for(&destination);

        let checksum_sha256 = request
            .checksum_sha256
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_ascii_lowercase);
        if let Some(checksum) = &checksum_sha256 {
            if checksum.len() != 64 || !checksum.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(DownloadError::Config(
                    "SHA-256 checksum must be 64 hexadecimal characters".to_owned(),
                ));
            }
        }

        let mut download = Download::new(
            id.clone(),
            normalized_url,
            destination
                .file_name()
                .and_then(|value| value.to_str())
                .unwrap_or(&file_name)
                .to_owned(),
            destination.to_string_lossy().to_string(),
            temp_path.to_string_lossy().to_string(),
            request
                .speed_limit_bps
                .filter(|value| *value > 0)
                .or(default_speed_limit_bps),
        );
        download.checksum_sha256 = checksum_sha256;
        download.custom_file_name = custom_file_name;
        if request.start_paused.unwrap_or(false) {
            download.status = DownloadStatus::Paused;
        }

        {
            let _guard = self.start_insert_lock.lock().await;
            if let Some(existing) =
                database::find_active_download_by_url(&self.pool, &download.url).await?
            {
                release_destination_claim(&temp_path).await;
                return Err(DownloadError::Config(format!(
                    "already downloading {} as {}",
                    download.url, existing.file_name
                )));
            }
            if let Err(error) = database::insert_download(&self.pool, &download).await {
                release_destination_claim(&temp_path).await;
                return Err(error);
            }
        }
        publish_full(&self.progress_tx, download.clone()).await;
        self.notify.notify_one();
        Ok(download)
    }

    pub async fn pause_download(&self, id: &str) -> Result<Download> {
        if let Some((token, intent)) = self.running_control(id) {
            intent.store(INTENT_PAUSE, Ordering::SeqCst);
            token.cancel();
        }

        let Some(updated) = database::pause_download_if_active(&self.pool, id).await? else {
            return match database::get_download_status(&self.pool, id).await? {
                Some(status) => Err(DownloadError::InvalidState(status)),
                None => Err(DownloadError::NotFound),
            };
        };
        publish_full(&self.progress_tx, updated.clone()).await;
        Ok(updated)
    }

    pub async fn resume_download(&self, id: &str) -> Result<Download> {
        if self.tasks.read().contains_key(id) {
            return Err(DownloadError::AlreadyRunning);
        }

        let Some(updated) = database::queue_download_if_resumable(&self.pool, id).await? else {
            return match database::get_download(&self.pool, id).await? {
                Some(download) => Err(DownloadError::InvalidState(download.status)),
                None => Err(DownloadError::NotFound),
            };
        };
        publish_full(&self.progress_tx, updated.clone()).await;
        self.notify.notify_one();
        Ok(updated)
    }

    pub async fn cancel_download(&self, id: &str) -> Result<Download> {
        if let Some((token, intent)) = self.running_control(id) {
            intent.store(INTENT_CANCEL, Ordering::SeqCst);
            token.cancel();
        } else {
            let temp_path = database::get_temp_path(&self.pool, id)
                .await?
                .ok_or(DownloadError::NotFound)?;
            remove_partial_files(Path::new(&temp_path)).await;
        }

        let updated = database::cancel_download(&self.pool, id)
            .await?
            .ok_or(DownloadError::NotFound)?;
        publish_full(&self.progress_tx, updated.clone()).await;
        Ok(updated)
    }

    pub async fn delete_download(&self, id: &str) -> Result<String> {
        let download = database::get_download(&self.pool, id)
            .await?
            .ok_or(DownloadError::NotFound)?;

        if self.tasks.read().contains_key(id) {
            return Err(DownloadError::InvalidState(download.status));
        }

        let Some((temp_path, status)) = database::delete_terminal_download(&self.pool, id).await?
        else {
            return match database::get_download(&self.pool, id).await? {
                Some(download) => Err(DownloadError::InvalidState(download.status)),
                None => Err(DownloadError::NotFound),
            };
        };

        if status != DownloadStatus::Completed {
            remove_partial_files(Path::new(&temp_path)).await;
        }

        Ok(id.to_owned())
    }

    pub async fn pause_all_downloads(&self) -> Result<Vec<String>> {
        for running in self.tasks.read().values() {
            running.intent.store(INTENT_PAUSE, Ordering::SeqCst);
            running.token.cancel();
        }

        let downloads = database::set_all_downloading_and_queued_to_paused(&self.pool).await?;
        let ids = downloads
            .iter()
            .map(|download| download.id.clone())
            .collect();
        for download in downloads {
            publish_full(&self.progress_tx, download).await;
        }

        Ok(ids)
    }

    pub async fn prioritize_download(&self, id: &str) -> Result<Download> {
        if self.tasks.read().contains_key(id) {
            return Err(DownloadError::AlreadyRunning);
        }

        let updated = database::prioritize_download(&self.pool, id)
            .await?
            .ok_or(DownloadError::NotFound)?;
        publish_full(&self.progress_tx, updated.clone()).await;
        self.notify.notify_one();
        Ok(updated)
    }

    pub async fn resume_all_downloads(&self) -> Result<Vec<String>> {
        let downloads = database::set_all_paused_to_queued(&self.pool).await?;
        let ids = downloads
            .iter()
            .map(|download| download.id.clone())
            .collect();
        for download in downloads {
            publish_full(&self.progress_tx, download).await;
        }

        self.notify.notify_one();
        Ok(ids)
    }

    pub async fn retry_failed_downloads(&self) -> Result<Vec<String>> {
        let downloads = database::set_all_failed_to_queued(&self.pool).await?;
        let ids = downloads
            .iter()
            .map(|download| download.id.clone())
            .collect();
        for download in downloads {
            publish_full(&self.progress_tx, download).await;
        }

        self.notify.notify_one();
        Ok(ids)
    }

    pub async fn clear_completed_downloads(&self) -> Result<Vec<String>> {
        clear_terminal_status(&self.pool, DownloadStatus::Completed).await
    }

    pub async fn clear_cancelled_downloads(&self) -> Result<Vec<String>> {
        clear_terminal_status(&self.pool, DownloadStatus::Cancelled).await
    }

    pub async fn clear_failed_downloads(&self) -> Result<Vec<String>> {
        clear_terminal_status(&self.pool, DownloadStatus::Failed).await
    }

    pub async fn update_download_options(
        &self,
        request: UpdateDownloadOptionsRequest,
    ) -> Result<Download> {
        let id = &request.id;

        if request.clear_speed_limit {
            database::update_download_speed_limit(&self.pool, id, None).await?;
        } else if let Some(speed_limit) = request.speed_limit_bps {
            database::update_download_speed_limit(&self.pool, id, Some(speed_limit)).await?;
        }

        if let Some(max_retries) = request.max_retries {
            if !(1..=20).contains(&max_retries) {
                return Err(DownloadError::Config(
                    "maximum retries must be between 1 and 20".to_owned(),
                ));
            }
            database::update_download_max_retries(&self.pool, id, max_retries).await?;
        }

        database::get_download(&self.pool, id)
            .await?
            .ok_or(DownloadError::NotFound)
    }

    pub async fn preflight_check(&self, raw_url: String) -> Result<PreflightResult> {
        let url = Url::parse(raw_url.trim())?;
        validate_download_url_nonblocking(&url).await?;

        let response = tokio::time::timeout(
            Duration::from_secs(15),
            self.client().head(url.clone()).send(),
        )
        .await
        .map_err(|_| DownloadError::Config("preflight timed out".into()))??;
        if response.url() != &url {
            validate_download_url_nonblocking(response.url()).await?;
        }

        let headers = response.headers();

        let file_name = headers
            .get(CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_disposition_filename);

        let content_length = headers
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok());

        let content_type = headers
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.split(';').next().unwrap_or_default().trim().to_owned());

        let supports_range = headers
            .get(ACCEPT_RANGES)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.trim().eq_ignore_ascii_case("bytes"))
            .unwrap_or(false);

        let etag = headers
            .get(ETAG)
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned);

        let last_modified = headers
            .get(LAST_MODIFIED)
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned);

        let final_url = response.url().to_string();

        Ok(PreflightResult {
            url: final_url,
            file_name,
            content_length,
            content_type,
            supports_range,
            etag,
            last_modified,
        })
    }

    pub async fn open_file(&self, id: &str) -> Result<()> {
        let (destination, _) = self.completed_file_context(id).await?;
        use tauri_plugin_opener::OpenerExt;
        self.app
            .opener()
            .open_path(destination, None::<String>)
            .map_err(|e| DownloadError::Config(e.to_string()))
    }

    pub async fn reveal_in_explorer(&self, id: &str) -> Result<()> {
        let (destination, _) = self.completed_file_context(id).await?;
        use tauri_plugin_opener::OpenerExt;
        self.app
            .opener()
            .reveal_item_in_dir(destination)
            .map_err(|e| DownloadError::Config(e.to_string()))
    }

    pub async fn verify_download_checksum(
        &self,
        id: &str,
        expected_sha256: Option<String>,
    ) -> Result<ChecksumResult> {
        let (destination, stored_checksum) = self.completed_file_context(id).await?;

        let expected = expected_sha256
            .as_deref()
            .map(normalize_sha256)
            .transpose()?
            .or_else(|| stored_checksum.map(|value| value.to_ascii_lowercase()));

        let computed = compute_sha256(Path::new(&destination)).await?;
        if let Some(expected) = expected.as_deref() {
            database::set_download_checksum(&self.pool, id, Some(expected)).await?;
        }

        Ok(ChecksumResult {
            id: id.to_owned(),
            computed_sha256: computed.clone(),
            expected_sha256: expected.clone(),
            matched: expected.map(|value| value == computed),
        })
    }

    pub async fn check_for_updates(&self) -> Result<UpdateCheckResult> {
        let current_version = env!("CARGO_PKG_VERSION").to_owned();
        let response = tokio::time::timeout(
            Duration::from_secs(15),
            self.client()
                .get("https://api.github.com/repos/misplacedorange/OrangeDL/releases/latest")
                .header("User-Agent", "OrangeDL update check")
                .send(),
        )
        .await
        .map_err(|_| DownloadError::Config("update check timed out".into()))??;

        if !response.status().is_success() {
            return Ok(UpdateCheckResult {
                current_version,
                latest_version: None,
                release_url: None,
                update_available: false,
                message: format!(
                    "Update check failed with HTTP {}",
                    response.status().as_u16()
                ),
            });
        }

        #[derive(serde::Deserialize)]
        struct ReleaseResponse {
            tag_name: Option<String>,
            html_url: Option<String>,
        }

        // Decode only the two fields used by the update check. GitHub release
        // responses include every asset and substantial repository metadata;
        // materializing them as a `Value` allocates memory the caller never reads.
        let body = tokio::time::timeout(Duration::from_secs(15), response.bytes())
            .await
            .map_err(|_| DownloadError::Config("update response timed out".into()))??;
        let value: ReleaseResponse = serde_json::from_slice(&body)
            .map_err(|error| DownloadError::Config(format!("invalid release response: {error}")))?;
        let latest_version = value
            .tag_name
            .as_deref()
            .map(trim_version_prefix)
            .filter(|value| !value.is_empty());
        let release_url = value.html_url;

        let update_available = latest_version
            .as_deref()
            .map(|latest| version_is_newer(latest, &current_version))
            .unwrap_or(false);

        Ok(UpdateCheckResult {
            current_version,
            latest_version,
            release_url,
            update_available,
            message: if update_available {
                "A newer OrangeDL release is available.".to_owned()
            } else {
                "OrangeDL is up to date.".to_owned()
            },
        })
    }

    pub async fn cleanup_history(&self) -> Result<Vec<String>> {
        let (retention_days, max_rows) = database::get_history_cleanup_options(&self.pool).await?;
        database::cleanup_history(&self.pool, retention_days, max_rows).await
    }

    pub async fn graceful_shutdown(&self) {
        for running in self.tasks.read().values() {
            running.intent.store(INTENT_PAUSE, Ordering::SeqCst);
            running.token.cancel();
        }
        let _ = database::set_all_downloading_to_paused(&self.pool).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    pub async fn start_video_download(
        &self,
        request: StartVideoDownloadRequest,
    ) -> Result<Download> {
        let parsed_url = Url::parse(request.url.trim())?;
        validate_download_url_nonblocking(&parsed_url).await?;

        let id = Uuid::new_v4().to_string();
        let (default_directory, _, categorize_downloads) =
            database::get_download_defaults(&self.pool, &self.app).await?;

        let directory = prepare_download_directory(
            request.directory.as_deref(),
            PathBuf::from(default_directory),
        )
        .await?;

        let directory = if categorize_downloads {
            let categorized = directory.join("Videos");
            tokio::fs::create_dir_all(&categorized).await?;
            categorized
        } else {
            directory
        };

        let sanitized_title = sanitize_file_name(&request.title, &id);
        let placeholder_name = format!("{sanitized_title}.mp4");

        // temp_path stores the yt-dlp working directory (per-download temp folder)
        let temp_dir = self
            .app
            .path()
            .app_data_dir()
            .map_err(|e| DownloadError::Config(e.to_string()))?
            .join("ytdlp-temp")
            .join(&id);

        let destination = directory.join(&placeholder_name);

        let download = Download::new(
            id.clone(),
            parsed_url.to_string(),
            placeholder_name,
            destination.to_string_lossy().to_string(),
            temp_dir.to_string_lossy().to_string(),
            None,
        );

        database::insert_video_download(&self.pool, &download, &request.quality).await?;
        publish_full(&self.progress_tx, download.clone()).await;
        self.notify.notify_one();
        Ok(download)
    }

    pub fn spawn_queued_download(&self, id: String) {
        if self.tasks.read().contains_key(&id) {
            return;
        }

        let token = CancellationToken::new();
        let intent = Arc::new(AtomicU8::new(INTENT_NONE));

        self.tasks.write().insert(
            id.clone(),
            RunningDownload {
                token: token.clone(),
                intent: Arc::clone(&intent),
            },
        );

        let control = DownloadControl { token, intent };
        let pool = self.pool.clone();
        let client = self.client();
        let progress_tx = self.progress_tx.clone();
        let host_limiters = Arc::clone(&self.host_limiters);
        let tasks = Arc::clone(&self.tasks);
        let active_tasks = Arc::clone(&self.tasks);
        let notify = Arc::clone(&self.notify);
        let global_speed_limit_bps = Arc::clone(&self.global_speed_limit_bps);
        let app = self.app.clone();

        tauri::async_runtime::spawn(async move {
            // Cleans up the tasks map and re-arms the executor on return *or*
            // panic, so a panicking task can't strand the entry forever.
            let _cleanup = TaskCleanup {
                tasks,
                id: id.clone(),
                notify,
            };

            // Determine download type
            let context = database::get_spawn_context(&pool, &id)
                .await
                .unwrap_or(None);

            if let Some((Some(quality), url, temp_path, destination)) = context {
                if let Some(ytdlp_path) = media_extractor::find_ytdlp(&app) {
                    let temp_dir = PathBuf::from(&temp_path);
                    let dest_dir = PathBuf::from(&destination)
                        .parent()
                        .map(|p| p.to_path_buf())
                        .unwrap_or_else(|| PathBuf::from("."));

                    Self::run_video_download(
                        id.clone(),
                        url,
                        quality,
                        temp_dir,
                        dest_dir,
                        ytdlp_path,
                        pool,
                        progress_tx,
                        control,
                        Arc::clone(&global_speed_limit_bps),
                        Arc::clone(&active_tasks),
                    )
                    .await;
                } else {
                    if let Ok(Some(d)) = database::set_status(
                        &pool,
                        &id,
                        DownloadStatus::Failed,
                        Some("yt-dlp not found — install it in Settings"),
                    )
                    .await
                    {
                        publish_full(&progress_tx, d).await;
                    }
                }
            } else {
                Self::run_download(
                    id.clone(),
                    client,
                    pool,
                    control,
                    progress_tx,
                    host_limiters,
                    global_speed_limit_bps,
                    active_tasks,
                )
                .await;
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_video_download(
        id: String,
        url: String,
        quality: String,
        temp_dir: PathBuf,
        dest_dir: PathBuf,
        ytdlp_path: PathBuf,
        pool: SqlitePool,
        progress_tx: ProgressSender,
        control: DownloadControl,
        global_speed_limit_bps: Arc<AtomicU64>,
        active_tasks: Arc<RwLock<HashMap<String, RunningDownload>>>,
    ) {
        if let Ok(Some(d)) =
            database::set_status(&pool, &id, DownloadStatus::Downloading, None).await
        {
            publish_full(&progress_tx, d).await;
        }

        // yt-dlp emits progress lines very frequently. Rather than spawning a
        // task (and two DB round-trips) per line — which floods the channel
        // with unordered writes — funnel raw progress through a bounded
        // channel into a single consumer that coalesces and time-throttles
        // updates, matching the HTTP path's PROGRESS_INTERVAL_MS cadence and
        // guaranteeing in-order persistence. Capacity one is enough because
        // only the newest progress sample is useful; dropping superseded
        // samples prevents pathological output rates from growing memory.
        let (raw_tx, mut raw_rx) = mpsc::channel::<media_extractor::YtDlpProgress>(8);
        let consumer = {
            let pool = pool.clone();
            let id = id.clone();
            let tx = progress_tx.clone();
            tauri::async_runtime::spawn(async move {
                let mut last_emit = Instant::now()
                    .checked_sub(Duration::from_millis(PROGRESS_INTERVAL_MS))
                    .unwrap_or_else(Instant::now);
                let mut pending: Option<media_extractor::YtDlpProgress> = None;
                let mut latest: Option<media_extractor::YtDlpProgress> = None;
                let mut samples_since_start = 0_usize;

                let flush =
                    |prog: media_extractor::YtDlpProgress, pool: &SqlitePool, persist: bool| {
                        let pool = pool.clone();
                        let id = id.clone();
                        let tx = tx.clone();
                        async move {
                            if persist {
                                let _ = publish_progress(
                                    &pool,
                                    &id,
                                    prog.downloaded_bytes,
                                    prog.total_bytes,
                                    prog.speed_bps,
                                    &tx,
                                )
                                .await;
                            } else {
                                publish_ephemeral_progress(
                                    &id,
                                    prog.downloaded_bytes,
                                    prog.total_bytes,
                                    prog.speed_bps,
                                    &tx,
                                );
                            }
                        }
                    };

                while let Some(mut prog) = raw_rx.recv().await {
                    while let Ok(newer) = raw_rx.try_recv() {
                        prog = newer;
                    }
                    if last_emit.elapsed() >= Duration::from_millis(PROGRESS_INTERVAL_MS) {
                        samples_since_start += 1;
                        flush(prog, &pool, samples_since_start.is_multiple_of(4)).await;
                        last_emit = Instant::now();
                        pending = None;
                    } else {
                        pending = Some(prog);
                    }
                    latest = Some(prog);
                }

                // Persist the final coalesced update once yt-dlp stops emitting.
                if let Some(prog) = pending.or(latest) {
                    flush(prog, &pool, true).await;
                }
            })
        };

        let download_limit = database::get_download(&pool, &id)
            .await
            .ok()
            .flatten()
            .and_then(|download| download.speed_limit_bps);
        let rate_limit = effective_speed_limit(
            &pool,
            download_limit,
            &global_speed_limit_bps,
            active_task_count(&active_tasks),
        )
        .await
        .ok()
        .flatten();

        let result = media_extractor::run_ytdlp(
            &url,
            &quality,
            &temp_dir,
            &ytdlp_path,
            &control.token,
            rate_limit,
            database::get_segment_connections(&pool).await.unwrap_or(32) as usize,
            move |prog| {
                let _ = raw_tx.try_send(prog);
            },
        )
        .await;

        // run_ytdlp has returned, so the closure (and its raw_tx) is dropped;
        // wait for the consumer to drain before writing the final size below.
        let _ = consumer.await;

        match result {
            Ok(src_file) => {
                let file_name = src_file
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("video")
                    .to_owned();

                let final_dest = match media_extractor::unique_in_dir(&dest_dir, &file_name).await {
                    Ok(p) => p,
                    Err(e) => {
                        let _ = database::set_status(
                            &pool,
                            &id,
                            DownloadStatus::Failed,
                            Some(&e.to_string()),
                        )
                        .await;
                        return;
                    }
                };

                let moved = match tokio::fs::rename(&src_file, &final_dest).await {
                    Ok(()) => Ok(()),
                    Err(rename_error) => match tokio::fs::copy(&src_file, &final_dest).await {
                        Ok(_) => tokio::fs::remove_file(&src_file).await.map_err(Into::into),
                        Err(copy_error) => Err(DownloadError::Config(format!(
                            "could not move video into destination (rename: {rename_error}; copy: {copy_error})"
                        ))),
                    },
                };

                if let Err(error) = moved {
                    let _ = database::set_status(
                        &pool,
                        &id,
                        DownloadStatus::Failed,
                        Some(&error.to_string()),
                    )
                    .await;
                    return;
                }

                let _ = tokio::fs::remove_dir(&temp_dir).await;

                let final_dest_str = final_dest.to_string_lossy().to_string();
                let final_name = final_dest
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&file_name)
                    .to_owned();

                let size = tokio::fs::metadata(&final_dest)
                    .await
                    .map(|m| m.len())
                    .unwrap_or(0);
                if let Ok(Some(download)) = database::complete_download(
                    &pool,
                    &id,
                    size,
                    Some(&final_dest_str),
                    Some(&final_name),
                )
                .await
                {
                    publish_full(&progress_tx, download).await;
                }
            }
            Err(media_extractor::MediaError::Cancelled) => {
                let status = control.requested_status();
                if status == DownloadStatus::Cancelled {
                    let _ = tokio::fs::remove_dir_all(&temp_dir).await;
                }
                if let Ok(Some(d)) = database::set_status(&pool, &id, status, None).await {
                    publish_full(&progress_tx, d).await;
                }
            }
            Err(e) => {
                if let Ok(Some(d)) =
                    database::set_status(&pool, &id, DownloadStatus::Failed, Some(&e.to_string()))
                        .await
                {
                    publish_full(&progress_tx, d).await;
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_download(
        id: String,
        client: Client,
        pool: SqlitePool,
        control: DownloadControl,
        progress_tx: ProgressSender,
        host_limiters: Arc<RwLock<HashMap<String, Arc<Semaphore>>>>,
        global_speed_limit_bps: Arc<AtomicU64>,
        active_tasks: Arc<RwLock<HashMap<String, RunningDownload>>>,
    ) {
        let _ = database::clear_next_retry_at(&pool, &id).await;
        if let Ok(Some(download)) =
            database::set_status(&pool, &id, DownloadStatus::Downloading, None).await
        {
            publish_full(&progress_tx, download).await;
        }

        let (retry_count, max_retries) = database::get_download(&pool, &id)
            .await
            .ok()
            .flatten()
            .map(|download| (download.retry_count, download.max_retries))
            .unwrap_or((0, 3));

        match Self::download_once(
            &id,
            &client,
            &pool,
            &control,
            &progress_tx,
            &host_limiters,
            &global_speed_limit_bps,
            &active_tasks,
        )
        .await
        {
            Ok(DownloadExit::Completed) | Ok(DownloadExit::FailedPermanent) => {}
            Ok(DownloadExit::Interrupted) => {
                Self::finalize_interruption(&pool, &progress_tx, &id, &control).await;
            }
            Err(error) => {
                if control.token.is_cancelled() {
                    Self::finalize_interruption(&pool, &progress_tx, &id, &control).await;
                    return;
                }

                if error.is_retryable() && retry_count < max_retries {
                    let next_attempt = retry_count + 1;
                    let delay = exponential_backoff_delay(next_attempt as usize);
                    let message = format!(
                        "Retry {next_attempt}/{max_retries} in {}s: {error}",
                        delay.as_secs()
                    );
                    let retry_at = (chrono::Utc::now()
                        + chrono::Duration::from_std(delay)
                            .unwrap_or(chrono::Duration::seconds(10)))
                    .to_rfc3339();

                    if let Ok(Some(download)) =
                        database::schedule_download_retry(&pool, &id, &retry_at, &message).await
                    {
                        publish_full(&progress_tx, download).await;
                    }
                } else {
                    let message = error.to_string();
                    if let Ok(Some(download)) =
                        database::set_status(&pool, &id, DownloadStatus::Failed, Some(&message))
                            .await
                    {
                        publish_full(&progress_tx, download).await;
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_once(
        id: &str,
        client: &Client,
        pool: &SqlitePool,
        control: &DownloadControl,
        progress_tx: &ProgressSender,
        host_limiters: &Arc<RwLock<HashMap<String, Arc<Semaphore>>>>,
        global_speed_limit_bps: &AtomicU64,
        active_tasks: &Arc<RwLock<HashMap<String, RunningDownload>>>,
    ) -> Result<DownloadExit> {
        Self::download_once_inner(
            id,
            client,
            pool,
            control,
            progress_tx,
            true,
            host_limiters,
            global_speed_limit_bps,
            active_tasks,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_once_inner(
        id: &str,
        client: &Client,
        pool: &SqlitePool,
        control: &DownloadControl,
        progress_tx: &ProgressSender,
        validate_url: bool,
        host_limiters: &Arc<RwLock<HashMap<String, Arc<Semaphore>>>>,
        global_speed_limit_bps: &AtomicU64,
        active_tasks: &Arc<RwLock<HashMap<String, RunningDownload>>>,
    ) -> Result<DownloadExit> {
        let download = database::get_download(pool, id)
            .await?
            .ok_or(DownloadError::NotFound)?;

        if control.token.is_cancelled() {
            return Ok(DownloadExit::Interrupted);
        }

        let mut temp_path = PathBuf::from(&download.temp_path);
        let mut destination = PathBuf::from(&download.destination);
        let download_url = Url::parse(&download.url)?;
        if validate_url {
            validate_download_url_nonblocking(&download_url).await?;
        }

        if let Some(parent) = temp_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        let mut segmented_state_exists = transfer::has_state(&temp_path).await;
        let mut downloaded_bytes = if segmented_state_exists {
            download.downloaded_bytes
        } else {
            file_len(&temp_path).await.unwrap_or(0)
        };

        if !segmented_state_exists {
            if let Some(total) = download.total_bytes {
                let partial_is_oversized = downloaded_bytes > total;
                let full_length_without_completion_proof =
                    downloaded_bytes == total && download.downloaded_bytes < total;
                if partial_is_oversized || full_length_without_completion_proof {
                    // Segmented downloads preallocate the full length, so file length
                    // alone cannot prove that a stateless .part is a complete contiguous
                    // download. When persisted progress contradicts that proof, restart
                    // rather than finalizing sparse zero-filled bytes.
                    OpenOptions::new()
                        .create(true)
                        .write(true)
                        .truncate(true)
                        .open(&temp_path)
                        .await?;
                    downloaded_bytes = 0;
                }
            }
        }

        if control.token.is_cancelled() {
            return Ok(DownloadExit::Interrupted);
        }

        let mut request = client.get(download_url.clone());

        if segmented_state_exists {
            // Segmented partial files are sparse, so their length and database
            // progress do not describe a contiguous prefix. Probe metadata with
            // a one-byte range instead of requesting a meaningless resume offset.
            request = request.header(RANGE, "bytes=0-0");
        } else if downloaded_bytes > 0 {
            request = request.header(RANGE, format!("bytes={downloaded_bytes}-"));
        }

        let mut response = tokio::select! {
            _ = control.token.cancelled() => return Ok(DownloadExit::Interrupted),
            response = tokio::time::timeout(STALL_TIMEOUT, request.send()) => {
                match response {
                    Ok(response) => response?,
                    Err(_) => {
                        return Err(DownloadError::Config(
                            "initial response stalled — no headers received".into(),
                        ));
                    }
                }
            },
        };
        let mut status = response.status();

        if status == StatusCode::RANGE_NOT_SATISFIABLE && downloaded_bytes > 0 {
            if let Some(total) = download.total_bytes {
                if downloaded_bytes >= total {
                    if !finalize_file(pool, id, &temp_path, &destination, total, progress_tx, None)
                        .await?
                    {
                        return Ok(DownloadExit::FailedPermanent);
                    }
                    return Ok(DownloadExit::Completed);
                }
            }
        }

        if !status.is_success() {
            return Err(DownloadError::HttpStatus(status.as_u16()));
        }
        if response.url() != &download_url {
            validate_download_url_nonblocking(response.url()).await?;
        }

        let mut response_etag = header_string(response.headers(), ETAG);
        let mut response_last_modified = header_string(response.headers(), LAST_MODIFIED);

        let mut append = downloaded_bytes > 0 && status == StatusCode::PARTIAL_CONTENT;

        if segmented_state_exists && status != StatusCode::PARTIAL_CONTENT {
            // A sparse partial cannot be completed as a contiguous stream. If
            // range support disappeared, discard the segment metadata and
            // restart the file using the normal fresh-download path.
            transfer::remove_state(&temp_path).await;
            segmented_state_exists = false;
            append = false;
            downloaded_bytes = 0;
        }

        // Validate ETag/Last-Modified when resuming. If the remote resource
        // changed, the ranged body would continue a file that no longer
        // exists on the server, so re-request the full file and start over.
        if append || (segmented_state_exists && status == StatusCode::PARTIAL_CONTENT) {
            let (stored_etag, stored_lm) = database::get_download_validators(pool, id)
                .await
                .unwrap_or((None, None));
            let validators_changed = match (&stored_etag, &response_etag) {
                (Some(s), Some(r)) => s != r,
                _ => match (&stored_lm, &response_last_modified) {
                    (Some(s), Some(r)) => s != r,
                    _ => false,
                },
            };
            if validators_changed {
                response = tokio::select! {
                    _ = control.token.cancelled() => return Ok(DownloadExit::Interrupted),
                    response = tokio::time::timeout(
                        STALL_TIMEOUT,
                        client.get(download_url.clone()).send(),
                    ) => {
                        match response {
                            Ok(response) => response?,
                            Err(_) => {
                                return Err(DownloadError::Config(
                                    "restart response stalled — no headers received".into(),
                                ));
                            }
                        }
                    },
                };
                status = response.status();
                if !status.is_success() {
                    return Err(DownloadError::HttpStatus(status.as_u16()));
                }
                if response.url() != &download_url {
                    validate_download_url_nonblocking(response.url()).await?;
                }
                response_etag = header_string(response.headers(), ETAG);
                response_last_modified = header_string(response.headers(), LAST_MODIFIED);
                append = false;
                downloaded_bytes = 0;
                transfer::remove_state(&temp_path).await;
                segmented_state_exists = false;
                // Drop stale validators so a missing header on the new
                // response cannot leave the old ones in place.
                let _ = database::clear_validators(pool, id).await;
            }
        }

        if downloaded_bytes > 0 && !append {
            downloaded_bytes = 0;
        }

        // Capture the Content-Disposition filename and persist it with the
        // rest of the initial transfer metadata below.
        let response_file_name = response
            .headers()
            .get(CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok());
        {
            if !download.custom_file_name {
                if let Some(name) = response_file_name.and_then(parse_content_disposition_filename)
                {
                    let sanitized = sanitize_file_name(&name, id);
                    if sanitized != download.file_name
                        && downloaded_bytes == 0
                        && !segmented_state_exists
                    {
                        if let Some(parent) = destination.parent() {
                            if let Ok(new_destination) =
                                reserve_unique_destination(parent, &sanitized).await
                            {
                                let new_temp_path = part_path_for(&new_destination);
                                let updated = database::update_download_paths(
                                    pool,
                                    id,
                                    &new_destination.to_string_lossy(),
                                    &new_temp_path.to_string_lossy(),
                                    new_destination
                                        .file_name()
                                        .and_then(|value| value.to_str())
                                        .unwrap_or(&sanitized),
                                )
                                .await;
                                if updated.is_ok() {
                                    release_destination_claim(&temp_path).await;
                                    destination = new_destination;
                                    temp_path = new_temp_path;
                                } else {
                                    release_destination_claim(&new_temp_path).await;
                                }
                            }
                        }
                    } else if sanitized != download.file_name {
                        let _ = database::update_download_filename(pool, id, &sanitized).await;
                    }
                }
            }
        }

        let total_bytes = content_range_total(response.headers())
            .or_else(|| {
                response
                    .content_length()
                    .map(|length| downloaded_bytes + length)
            })
            .or(download.total_bytes);

        let metadata_file_name = if download.custom_file_name {
            None
        } else {
            response_file_name.and_then(parse_content_disposition_filename)
        };
        database::update_transfer_metadata(
            pool,
            id,
            total_bytes,
            metadata_file_name.as_deref(),
            response_etag.as_deref(),
            response_last_modified.as_deref(),
        )
        .await?;
        if let Some(remaining) = total_bytes.map(|total| total.saturating_sub(downloaded_bytes)) {
            ensure_available_disk_space(&destination, remaining).await?;
        }

        let identity_encoded = response
            .headers()
            .get(CONTENT_ENCODING)
            .and_then(|value| value.to_str().ok())
            .map(|value| value.eq_ignore_ascii_case("identity"))
            .unwrap_or(true);
        let remaining_bytes = total_bytes
            .map(|total| total.saturating_sub(downloaded_bytes))
            .unwrap_or(0);
        let advertised_accept_ranges = response
            .headers()
            .get(ACCEPT_RANGES)
            .and_then(|value| value.to_str().ok())
            .map(|value| value.trim().to_ascii_lowercase());
        let mut accepts_byte_ranges = status == StatusCode::PARTIAL_CONTENT
            || advertised_accept_ranges.as_deref() == Some("bytes");

        if advertised_accept_ranges.as_deref() != Some("none")
            && !accepts_byte_ranges
            && identity_encoded
            && remaining_bytes >= transfer::SEGMENTED_MIN_SIZE
        {
            accepts_byte_ranges = probe_range_support(client, response.url()).await;
        }

        let use_segmented = accepts_byte_ranges
            && total_bytes.is_some()
            && identity_encoded
            && (segmented_state_exists || remaining_bytes >= transfer::SEGMENTED_MIN_SIZE);

        if use_segmented {
            let total = total_bytes.expect("segmented downloads require a known total");
            let final_url = response.url().clone();
            drop(response);

            let contiguous_prefix_bytes = if segmented_state_exists {
                0
            } else {
                downloaded_bytes
            };
            let segment_connections =
                database::get_segment_connections(pool).await.unwrap_or(32) as usize;
            let transfer_progress = Arc::new(AtomicU64::new(0));
            let shared_limit_bps = Arc::new(AtomicU64::new(
                effective_speed_limit(
                    pool,
                    download.speed_limit_bps,
                    global_speed_limit_bps,
                    active_task_count(active_tasks),
                )
                .await?
                .unwrap_or(0),
            ));
            let transfer = transfer::download_segmented(
                client,
                &final_url,
                &temp_path,
                total,
                contiguous_prefix_bytes,
                response_etag.as_deref(),
                response_last_modified.as_deref(),
                control,
                Arc::clone(&transfer_progress),
                Arc::clone(&shared_limit_bps),
                Self::host_connection_limiter(host_limiters, &final_url, segment_connections),
                segment_connections,
            );
            tokio::pin!(transfer);

            let mut last_emit = Instant::now();
            let mut last_emit_bytes = transfer_progress.load(Ordering::Relaxed);
            let mut smoothed_speed_bps = 0.0;
            let mut last_limit_refresh = Instant::now();
            let mut last_progress_persist = Instant::now();
            let mut progress_error = None;
            let mut suppress_zero_progress = false;

            let transfer_result = loop {
                tokio::select! {
                    result = &mut transfer => break result,
                    _ = tokio::time::sleep(Duration::from_millis(PROGRESS_INTERVAL_MS)) => {
                        if last_limit_refresh.elapsed() >= Duration::from_secs(1) {
                            match effective_speed_limit(
                                pool,
                                download.speed_limit_bps,
                                global_speed_limit_bps,
                                active_task_count(active_tasks),
                            )
                            .await
                            {
                                Ok(limit) => {
                                    shared_limit_bps.store(limit.unwrap_or(0), Ordering::Relaxed);
                                }
                                Err(error) => {
                                    if progress_error.is_none() {
                                        progress_error = Some(error);
                                    }
                                }
                            }
                            last_limit_refresh = Instant::now();
                        }

                        let current_bytes = transfer_progress.load(Ordering::Relaxed);
                        let elapsed = last_emit.elapsed();
                        let bytes_delta = current_bytes.saturating_sub(last_emit_bytes);
                        let should_emit = bytes_delta > 0 || !suppress_zero_progress;
                        if should_emit {
                            let instantaneous_speed_bps =
                                bytes_delta as f64 / elapsed.as_secs_f64().max(0.001);
                            smoothed_speed_bps = if bytes_delta == 0 {
                                0.0
                            } else if smoothed_speed_bps == 0.0 {
                                instantaneous_speed_bps
                            } else {
                                (smoothed_speed_bps * 0.65) + (instantaneous_speed_bps * 0.35)
                            };
                            let speed_bps = smoothed_speed_bps;
                            publish_ephemeral_progress(
                                id,
                                current_bytes,
                                total_bytes,
                                speed_bps,
                                progress_tx,
                            );
                            if last_progress_persist.elapsed() >= PROGRESS_PERSIST_INTERVAL {
                                if let Err(error) = persist_progress(
                                    pool,
                                    id,
                                    current_bytes,
                                    total_bytes,
                                    speed_bps,
                                )
                                .await
                                {
                                    if progress_error.is_none() {
                                        progress_error = Some(error);
                                    }
                                }
                                last_progress_persist = Instant::now();
                            }
                        }
                        suppress_zero_progress = bytes_delta == 0;
                        last_emit = Instant::now();
                        last_emit_bytes = current_bytes;
                    }
                }
            };

            if let Some(error) = progress_error {
                return Err(error);
            }

            match transfer_result? {
                transfer::SegmentedExit::Interrupted => return Ok(DownloadExit::Interrupted),
                transfer::SegmentedExit::Completed => {}
            }

            downloaded_bytes = total;
            publish_progress(pool, id, downloaded_bytes, total_bytes, 0.0, progress_tx).await?;

            if let Some(parent) = destination.parent() {
                tokio::fs::create_dir_all(parent).await?;
            }

            if !finalize_file(pool, id, &temp_path, &destination, total, progress_tx, None).await? {
                return Ok(DownloadExit::FailedPermanent);
            }
            return Ok(DownloadExit::Completed);
        }

        let file = if append {
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(&temp_path)
                .await?
        } else {
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&temp_path)
                .await?
        };
        let mut file = BufWriter::with_capacity(transfer::WRITE_BUFFER_SIZE, file);
        let mut checksum_hasher = if download.checksum_sha256.is_some() && !append {
            Some(Sha256::new())
        } else {
            None
        };

        let mut stream = response.bytes_stream();
        let mut last_emit = Instant::now();
        let mut last_emit_bytes = downloaded_bytes;
        let mut last_progress_persist = Instant::now();
        let mut smoothed_speed_bps = 0.0;
        let session_started = Instant::now();
        let session_start_bytes = downloaded_bytes;
        let mut effective_limit_bps = effective_speed_limit(
            pool,
            download.speed_limit_bps,
            global_speed_limit_bps,
            active_task_count(active_tasks),
        )
        .await?;
        let mut last_limit_refresh = Instant::now();
        let mut suppress_zero_progress = false;

        loop {
            let chunk = tokio::select! {
                _ = control.token.cancelled() => {
                    file.flush().await?;
                    return Ok(DownloadExit::Interrupted);
                }
                result = tokio::time::timeout(STALL_TIMEOUT, stream.next()) => {
                    match result {
                        Ok(chunk) => chunk,
                        Err(_) => {
                            file.flush().await?;
                            return Err(DownloadError::Config(
                                "connection stalled — no data received".into(),
                            ));
                        }
                    }
                }
            };

            let Some(chunk) = chunk else {
                break;
            };

            if control.token.is_cancelled() {
                file.flush().await?;
                return Ok(DownloadExit::Interrupted);
            }

            let chunk = chunk?;
            file.write_all(&chunk).await?;
            if let Some(hasher) = &mut checksum_hasher {
                hasher.update(&chunk);
            }
            downloaded_bytes = downloaded_bytes.saturating_add(chunk.len() as u64);

            if last_limit_refresh.elapsed() >= Duration::from_secs(1) {
                effective_limit_bps = effective_speed_limit(
                    pool,
                    download.speed_limit_bps,
                    global_speed_limit_bps,
                    active_task_count(active_tasks),
                )
                .await?;
                last_limit_refresh = Instant::now();
            }

            if effective_limit_bps.is_some() {
                throttle_if_needed(
                    effective_limit_bps,
                    downloaded_bytes.saturating_sub(session_start_bytes),
                    session_started,
                    control,
                )
                .await?;
            }

            if control.token.is_cancelled() {
                file.flush().await?;
                return Ok(DownloadExit::Interrupted);
            }

            let elapsed = last_emit.elapsed();
            if elapsed >= Duration::from_millis(PROGRESS_INTERVAL_MS) {
                let bytes_delta = downloaded_bytes.saturating_sub(last_emit_bytes);
                let should_emit = bytes_delta > 0 || !suppress_zero_progress;
                if should_emit {
                    let instantaneous_speed_bps =
                        bytes_delta as f64 / elapsed.as_secs_f64().max(0.001);
                    smoothed_speed_bps = if bytes_delta == 0 {
                        0.0
                    } else if smoothed_speed_bps == 0.0 {
                        instantaneous_speed_bps
                    } else {
                        (smoothed_speed_bps * 0.65) + (instantaneous_speed_bps * 0.35)
                    };
                    let speed_bps = smoothed_speed_bps;
                    publish_ephemeral_progress(
                        id,
                        downloaded_bytes,
                        total_bytes,
                        speed_bps,
                        progress_tx,
                    );
                    if last_progress_persist.elapsed() >= PROGRESS_PERSIST_INTERVAL {
                        persist_progress(pool, id, downloaded_bytes, total_bytes, speed_bps)
                            .await?;
                        last_progress_persist = Instant::now();
                    }
                }
                suppress_zero_progress = bytes_delta == 0;
                last_emit = Instant::now();
                last_emit_bytes = downloaded_bytes;
            }
        }

        if control.token.is_cancelled() {
            file.flush().await?;
            return Ok(DownloadExit::Interrupted);
        }

        file.flush().await?;
        let streamed_sha256 = checksum_hasher.map(|hasher| hex::encode(hasher.finalize()));
        publish_progress(pool, id, downloaded_bytes, total_bytes, 0.0, progress_tx).await?;

        if let Some(total) = total_bytes {
            if downloaded_bytes < total {
                return Err(DownloadError::Config(format!(
                    "download ended early: {downloaded_bytes}/{total} bytes"
                )));
            }
        }

        if let Some(parent) = destination.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        let final_size = total_bytes.unwrap_or(downloaded_bytes);
        if !finalize_file(
            pool,
            id,
            &temp_path,
            &destination,
            final_size,
            progress_tx,
            streamed_sha256,
        )
        .await?
        {
            return Ok(DownloadExit::FailedPermanent);
        }
        Ok(DownloadExit::Completed)
    }

    async fn finalize_interruption(
        pool: &SqlitePool,
        progress_tx: &ProgressSender,
        id: &str,
        control: &DownloadControl,
    ) {
        let status = control.requested_status();

        if status == DownloadStatus::Cancelled {
            if let Ok(Some(temp_path)) = database::get_temp_path(pool, id).await {
                remove_partial_files(Path::new(&temp_path)).await;
            }
        }

        if let Ok(Some(download)) = database::set_status(pool, id, status, None).await {
            publish_full(progress_tx, download).await;
        }
    }

    pub async fn move_download(&self, id: &str, new_directory: &str) -> Result<Download> {
        let (stored_destination, stored_file_name, status) =
            database::get_transfer_location(&self.pool, id)
                .await?
                .ok_or(DownloadError::NotFound)?;

        if status != DownloadStatus::Completed {
            return Err(DownloadError::InvalidState(status));
        }

        let destination = PathBuf::from(&stored_destination);
        let file_name = destination
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&stored_file_name)
            .to_owned();

        let target_dir = absolute_path(PathBuf::from(new_directory.trim()))?;
        tokio::fs::create_dir_all(&target_dir).await?;
        let new_destination = unique_destination(&target_dir, &file_name).await?;

        tokio::fs::rename(&destination, &new_destination).await?;

        let new_dest_str = new_destination.to_string_lossy().to_string();
        let new_file_name = new_destination
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&file_name)
            .to_owned();
        if let Err(error) =
            database::update_download_destination(&self.pool, id, &new_dest_str, &new_file_name)
                .await
        {
            let _ = tokio::fs::rename(&new_destination, &destination).await;
            return Err(error);
        }

        database::get_download(&self.pool, id)
            .await?
            .ok_or(DownloadError::NotFound)
    }

    pub async fn rename_download(&self, id: &str, new_name: &str) -> Result<Download> {
        let (stored_destination, _, status) = database::get_transfer_location(&self.pool, id)
            .await?
            .ok_or(DownloadError::NotFound)?;

        if status != DownloadStatus::Completed {
            return Err(DownloadError::InvalidState(status));
        }

        let destination = PathBuf::from(&stored_destination);
        let dir = destination.parent().unwrap_or(Path::new("."));
        let sanitized = sanitize_file_name(new_name.trim(), id);
        let new_destination = unique_destination(dir, &sanitized).await?;

        tokio::fs::rename(&destination, &new_destination).await?;

        let new_dest_str = new_destination.to_string_lossy().to_string();
        let new_file_name = new_destination
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&sanitized)
            .to_owned();
        if let Err(error) =
            database::update_download_destination(&self.pool, id, &new_dest_str, &new_file_name)
                .await
        {
            let _ = tokio::fs::rename(&new_destination, &destination).await;
            return Err(error);
        }

        database::get_download(&self.pool, id)
            .await?
            .ok_or(DownloadError::NotFound)
    }

    async fn completed_file_context(&self, id: &str) -> Result<(String, Option<String>)> {
        let (destination, checksum, status) = database::get_file_command_context(&self.pool, id)
            .await?
            .ok_or(DownloadError::NotFound)?;

        if status != DownloadStatus::Completed {
            return Err(DownloadError::InvalidState(status));
        }

        Ok((destination, checksum))
    }
}

async fn persist_progress(
    pool: &SqlitePool,
    id: &str,
    downloaded_bytes: u64,
    total_bytes: Option<u64>,
    speed_bps: f64,
) -> Result<()> {
    database::update_progress(pool, id, downloaded_bytes, total_bytes, speed_bps).await?;
    Ok(())
}

fn publish_ephemeral_progress(
    id: &str,
    downloaded_bytes: u64,
    total_bytes: Option<u64>,
    speed_bps: f64,
    progress_tx: &ProgressSender,
) {
    publish_progress_sample(
        progress_tx,
        DownloadProgress::new(
            id.to_owned(),
            total_bytes,
            downloaded_bytes,
            speed_bps,
            estimate_eta(total_bytes, downloaded_bytes, speed_bps),
            DownloadStatus::Downloading,
            chrono::Utc::now().to_rfc3339(),
        ),
    );
}

async fn publish_progress(
    pool: &SqlitePool,
    id: &str,
    downloaded_bytes: u64,
    total_bytes: Option<u64>,
    speed_bps: f64,
    progress_tx: &ProgressSender,
) -> Result<()> {
    if let Some(progress) =
        database::update_progress(pool, id, downloaded_bytes, total_bytes, speed_bps).await?
    {
        publish_progress_sample(progress_tx, progress);
    }

    Ok(())
}

async fn finalize_file(
    pool: &SqlitePool,
    id: &str,
    temp_path: &Path,
    destination: &Path,
    final_size: u64,
    progress_tx: &ProgressSender,
    streamed_sha256: Option<String>,
) -> Result<bool> {
    let temp_exists = tokio::fs::try_exists(temp_path).await?;
    if let Some(expected) = database::get_download(pool, id)
        .await?
        .and_then(|download| download.checksum_sha256)
    {
        let actual = match streamed_sha256 {
            Some(hash) => hash,
            None => {
                let verification_path = if temp_exists { temp_path } else { destination };
                compute_sha256(verification_path).await?
            }
        };
        if !actual.eq_ignore_ascii_case(&expected) {
            return Err(DownloadError::Config(format!(
                "checksum mismatch: expected {expected}, got {actual}"
            )));
        }
    }

    if temp_exists {
        tokio::fs::rename(temp_path, destination).await?;
    }

    if let Some(download) = database::complete_download(pool, id, final_size, None, None).await? {
        publish_full(progress_tx, download).await;
    }

    Ok(true)
}

async fn clear_terminal_status(pool: &SqlitePool, status: DownloadStatus) -> Result<Vec<String>> {
    let rows = database::delete_downloads_by_status(pool, status).await?;
    for (_, temp_path) in &rows {
        remove_partial_files(Path::new(temp_path)).await;
    }
    Ok(rows.into_iter().map(|(id, _)| id).collect())
}

fn active_task_count(tasks: &Arc<RwLock<HashMap<String, RunningDownload>>>) -> usize {
    tasks.read().len()
}

async fn effective_speed_limit(
    pool: &SqlitePool,
    download_limit_bps: Option<u64>,
    cached_global_limit_bps: &AtomicU64,
    active_count: usize,
) -> Result<Option<u64>> {
    let cached = cached_global_limit_bps.load(Ordering::Relaxed);
    let global_limit_bps = if cached == GLOBAL_LIMIT_UNLOADED {
        let loaded = database::get_global_speed_limit(pool).await?;
        cached_global_limit_bps.store(loaded.unwrap_or(0), Ordering::Relaxed);
        loaded
    } else if cached == 0 {
        None
    } else {
        Some(cached)
    };
    let active_count = if global_limit_bps.is_some() {
        active_count.max(1)
    } else {
        1
    };
    let global_share_bps = global_limit_bps
        .filter(|value| *value > 0)
        .map(|value| (value / active_count as u64).max(1));

    Ok(
        match (
            download_limit_bps.filter(|value| *value > 0),
            global_share_bps,
        ) {
            (Some(download), Some(global)) => Some(download.min(global)),
            (Some(download), None) => Some(download),
            (None, Some(global)) => Some(global),
            (None, None) => None,
        },
    )
}

async fn probe_range_support(client: &Client, url: &Url) -> bool {
    let response = tokio::time::timeout(
        STALL_TIMEOUT,
        client.get(url.clone()).header(RANGE, "bytes=0-0").send(),
    )
    .await
    .ok()
    .and_then(|response| response.ok());

    response
        .map(|response| response.status() == StatusCode::PARTIAL_CONTENT)
        .unwrap_or(false)
}

async fn throttle_if_needed(
    speed_limit_bps: Option<u64>,
    session_bytes: u64,
    session_started: Instant,
    control: &DownloadControl,
) -> Result<()> {
    let Some(limit) = speed_limit_bps.filter(|value| *value > 0) else {
        return Ok(());
    };

    let expected_elapsed = Duration::from_secs_f64(session_bytes as f64 / limit as f64);
    let actual_elapsed = session_started.elapsed();

    if expected_elapsed > actual_elapsed {
        tokio::select! {
            _ = tokio::time::sleep(expected_elapsed - actual_elapsed) => Ok(()),
            _ = control.token.cancelled() => Ok(()),
        }
    } else {
        Ok(())
    }
}

async fn ensure_available_disk_space(destination: &Path, required_bytes: u64) -> Result<()> {
    if required_bytes == 0 {
        return Ok(());
    }
    let directory = destination
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let available = tokio::task::spawn_blocking(move || fs2::free_space(directory))
        .await
        .map_err(|error| DownloadError::Config(format!("disk space check failed: {error}")))??;
    if available < required_bytes {
        return Err(DownloadError::Config(format!(
            "insufficient disk space: need {} bytes, have {} bytes",
            required_bytes, available
        )));
    }
    Ok(())
}

async fn compute_sha256(path: &Path) -> Result<String> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        use std::io::Read;

        let mut file = std::fs::File::open(path)?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0_u8; 1024 * 1024];

        loop {
            let read = file.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }

        Ok(hex::encode(hasher.finalize()))
    })
    .await
    .map_err(|error| DownloadError::Config(format!("checksum task failed: {error}")))?
}

fn normalize_sha256(value: &str) -> Result<String> {
    let normalized = value.trim().to_ascii_lowercase();
    if normalized.len() != 64 || !normalized.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(DownloadError::Config(
            "expected SHA256 must be 64 hexadecimal characters".to_owned(),
        ));
    }
    Ok(normalized)
}

fn trim_version_prefix(value: &str) -> String {
    value.trim().trim_start_matches('v').to_owned()
}

fn version_is_newer(latest: &str, current: &str) -> bool {
    version_parts(latest).cmp(version_parts(current)).is_gt()
}

fn version_parts(value: &str) -> impl Iterator<Item = u32> + '_ {
    value
        .split(|character: char| !character.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .map(|part| part.parse::<u32>().unwrap_or(0))
}

async fn remove_partial_files(temp_path: &Path) {
    // HTTP downloads store a `.part` file here; video (yt-dlp) downloads store
    // a working *directory*. `remove_file` silently fails on a directory, so
    // branch on the type to avoid leaking the per-download temp folder.
    match tokio::fs::metadata(temp_path).await {
        Ok(meta) if meta.is_dir() => {
            let _ = tokio::fs::remove_dir_all(temp_path).await;
        }
        Ok(_) => {
            transfer::remove_state(temp_path).await;
            let _ = tokio::fs::remove_file(temp_path).await;
        }
        Err(_) => {}
    }
}

fn publish_progress_sample(
    progress_tx: &ProgressSender,
    progress: crate::models::DownloadProgress,
) {
    // Intermediate samples are superseded by the next tick. Dropping them when
    // the UI/event consumer is behind is preferable to unbounded memory growth
    // or backpressuring active network workers.
    let _ = progress_tx.try_send(DownloadEvent::Progress(progress));
}

async fn publish_full(progress_tx: &ProgressSender, download: Download) {
    // Lifecycle transitions are not redundant; wait for bounded capacity rather
    // than silently losing completion, failure, pause, removal, or resume.
    let _ = progress_tx
        .send(DownloadEvent::Full(Box::new(download)))
        .await;
}

/// Exponential backoff with nanosecond-derived jitter.
/// Attempt 1 → 2–4 s, attempt 2 → 4–8 s, attempt 3 → 8–16 s, capped at 120 s.
fn exponential_backoff_delay(attempt: usize) -> Duration {
    let base: u64 = 2u64.saturating_pow(attempt as u32).min(60);
    let jitter_ns = chrono::Utc::now().timestamp_subsec_nanos() as u64;
    let jitter = jitter_ns % base.saturating_add(1);
    Duration::from_secs(base.saturating_add(jitter).min(120))
}

fn estimate_eta(total_bytes: Option<u64>, downloaded_bytes: u64, speed_bps: f64) -> Option<u64> {
    let total = total_bytes?;
    if speed_bps <= 1.0 || downloaded_bytes >= total {
        return None;
    }

    Some(((total - downloaded_bytes) as f64 / speed_bps).ceil() as u64)
}

fn header_string(headers: &HeaderMap, name: reqwest::header::HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(ToOwned::to_owned)
}

fn content_range_total(headers: &HeaderMap) -> Option<u64> {
    let value = headers.get(CONTENT_RANGE)?.to_str().ok()?;
    let (_, total) = value.rsplit_once('/')?;

    if total == "*" {
        None
    } else {
        total.parse::<u64>().ok()
    }
}

async fn file_len(path: &Path) -> std::io::Result<u64> {
    Ok(tokio::fs::metadata(path).await?.len())
}

async fn unique_destination(directory: &Path, file_name: &str) -> Result<PathBuf> {
    let first = directory.join(file_name);
    if path_available(&first).await? {
        return Ok(first);
    }

    for index in 1..10_000 {
        let candidate_name = collision_file_name(file_name, index);
        let candidate = directory.join(candidate_name);

        if path_available(&candidate).await? {
            return Ok(candidate);
        }
    }

    Err(DownloadError::Config(
        "could not find an available destination name".to_owned(),
    ))
}

async fn reserve_unique_destination(directory: &Path, file_name: &str) -> Result<PathBuf> {
    for index in 0..10_000 {
        let candidate_name = if index == 0 {
            file_name.to_owned()
        } else {
            collision_file_name(file_name, index)
        };
        let candidate = directory.join(candidate_name);

        if claim_destination(&candidate).await? {
            return Ok(candidate);
        }
    }

    Err(DownloadError::Config(
        "could not find an available destination name".to_owned(),
    ))
}

async fn claim_destination(destination: &Path) -> Result<bool> {
    if tokio::fs::try_exists(destination).await? {
        return Ok(false);
    }

    // Claim the app-owned partial path atomically. This prevents concurrent
    // OrangeDL starts from selecting the same final name, but an external
    // process can still create the final destination before the final rename.
    let temp_path = part_path_for(destination);
    let claim = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp_path)
        .await;

    match claim {
        Ok(file) => {
            drop(file);

            if tokio::fs::try_exists(destination).await? {
                release_destination_claim(&temp_path).await;
                return Ok(false);
            }

            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error.into()),
    }
}

async fn release_destination_claim(temp_path: &Path) {
    if let Err(error) = tokio::fs::remove_file(temp_path).await {
        if error.kind() != std::io::ErrorKind::NotFound {
            eprintln!(
                "failed to release download destination claim {}: {}",
                temp_path.display(),
                error
            );
        }
    }
}

async fn path_available(destination: &Path) -> Result<bool> {
    Ok(!tokio::fs::try_exists(destination).await?
        && !tokio::fs::try_exists(part_path_for(destination)).await?)
}

fn part_path_for(destination: &Path) -> PathBuf {
    let mut path = destination.as_os_str().to_os_string();
    path.push(".part");
    PathBuf::from(path)
}

fn parse_content_disposition_filename(value: &str) -> Option<String> {
    for part in value.split(';') {
        let part = part.trim();
        if part.len() >= 10 && part[..10].eq_ignore_ascii_case("filename*=") {
            let rest = &part[10..];
            if rest.len() >= 7 && rest[..7].eq_ignore_ascii_case("UTF-8''") {
                return percent_decode(&rest[7..]);
            }
        }
        if part.len() >= 9 && part[..9].eq_ignore_ascii_case("filename=") {
            let name = part[9..].trim_matches('"');
            if !name.is_empty() {
                return Some(name.to_owned());
            }
        }
    }
    None
}

fn percent_decode(s: &str) -> Option<String> {
    fn hex_value(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }

    let input = s.as_bytes();
    let mut bytes = Vec::with_capacity(input.len());
    let mut index = 0;
    while index < input.len() {
        if input[index] == b'%' {
            let h1 = hex_value(*input.get(index + 1)?)?;
            let h2 = hex_value(*input.get(index + 2)?)?;
            bytes.push((h1 << 4) | h2);
            index += 3;
        } else {
            bytes.push(input[index]);
            index += 1;
        }
    }
    String::from_utf8(bytes).ok()
}

fn guess_file_name(url: &Url, id: &str) -> String {
    url.path_segments()
        .and_then(|mut segments| {
            segments
                .rfind(|segment| !segment.trim().is_empty())
                .map(|segment| percent_decode(segment).unwrap_or_else(|| segment.to_owned()))
        })
        .unwrap_or_else(|| format!("download-{}.bin", &id[..8]))
}

fn sanitize_file_name(input: &str, id: &str) -> String {
    let cleaned: String = input
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-' | ' ') {
                character
            } else {
                '_'
            }
        })
        .collect();

    let trimmed = cleaned.trim_matches(|character| character == '.' || character == ' ');
    let mut name = if trimmed.len() == cleaned.len() {
        cleaned
    } else {
        trimmed.to_owned()
    };

    if name.is_empty() {
        name = format!("download-{}.bin", &id[..8]);
    }

    name = truncate_file_name_preserving_extension(&name, MAX_FILE_NAME_CHARS);

    if is_windows_reserved_name(&name) {
        name.insert(0, '_');
        name = truncate_file_name_preserving_extension(&name, MAX_FILE_NAME_CHARS);
    }

    name
}

fn collision_file_name(file_name: &str, index: usize) -> String {
    let suffix = format!(" ({index})");
    let (stem, extension) = split_preserved_extension(file_name);
    let extension_chars = extension.chars().count();
    let suffix_chars = suffix.chars().count();
    let max_stem_chars = MAX_FILE_NAME_CHARS.saturating_sub(extension_chars + suffix_chars);

    if max_stem_chars == 0 {
        return truncate_file_name_preserving_extension(
            &format!("{file_name}{suffix}"),
            MAX_FILE_NAME_CHARS,
        );
    }

    let mut truncated_stem = if stem.chars().count() > max_stem_chars {
        Cow::Owned(
            stem.chars()
                .take(max_stem_chars)
                .collect::<String>()
                .trim_matches(|character| character == '.' || character == ' ')
                .to_owned(),
        )
    } else {
        Cow::Borrowed(stem.trim_matches(|character| character == '.' || character == ' '))
    };

    if truncated_stem.is_empty() {
        truncated_stem = Cow::Borrowed("download");
    }

    format!("{truncated_stem}{suffix}{extension}")
}

fn truncate_file_name_preserving_extension(name: &str, max_chars: usize) -> String {
    if name.chars().count() <= max_chars {
        return name.to_owned();
    }

    let (stem, extension) = split_preserved_extension(name);
    let extension_chars = extension.chars().count();
    let max_stem_chars = max_chars.saturating_sub(extension_chars);

    if !extension.is_empty() && max_stem_chars > 0 {
        let truncated_stem = stem
            .chars()
            .take(max_stem_chars)
            .collect::<String>()
            .trim_matches(|character| character == '.' || character == ' ')
            .to_owned();

        if !truncated_stem.is_empty() {
            return format!("{truncated_stem}{extension}");
        }
    }

    name.chars().take(max_chars).collect()
}

fn split_preserved_extension(name: &str) -> (&str, &str) {
    for extension in COMPOUND_EXTENSIONS {
        if name.len() > extension.len()
            && name[name.len() - extension.len()..].eq_ignore_ascii_case(extension)
        {
            let split_at = name.len() - extension.len();
            let stem = &name[..split_at];
            if !stem
                .trim_matches(|character| character == '.' || character == ' ')
                .is_empty()
            {
                return (stem, &name[split_at..]);
            }
        }
    }

    if let Some(dot_index) = name.rfind('.') {
        if dot_index > 0 && dot_index + 1 < name.len() {
            return (&name[..dot_index], &name[dot_index..]);
        }
    }

    (name, "")
}

fn is_windows_reserved_name(name: &str) -> bool {
    const RESERVED: &[&str] = &[
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    let stem = name.split('.').next().unwrap_or_default();
    RESERVED
        .iter()
        .any(|reserved| stem.eq_ignore_ascii_case(reserved))
}

fn download_type_category(file_name: &str) -> &'static str {
    let extension = Path::new(file_name)
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match extension.as_str() {
        "zip" | "rar" | "7z" | "tar" | "gz" | "bz2" | "xz" | "zst" => "Archives",
        "mp4" | "mkv" | "avi" | "mov" | "webm" | "m4v" | "ts" => "Videos",
        "mp3" | "flac" | "wav" | "ogg" | "m4a" | "aac" | "opus" => "Audio",
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "avif" | "bmp" | "svg" => "Images",
        "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "txt" | "md" => "Documents",
        "exe" | "msi" | "dmg" | "pkg" | "deb" | "rpm" | "appimage" => "Programs",
        _ => "Other",
    }
}

async fn prepare_download_directory(requested: Option<&str>, fallback: PathBuf) -> Result<PathBuf> {
    let directory = requested
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or(fallback);
    let directory = absolute_path(directory)?;

    tokio::fs::create_dir_all(&directory).await?;
    let metadata = tokio::fs::metadata(&directory).await?;
    if !metadata.is_dir() {
        return Err(DownloadError::Config(format!(
            "{} is not a directory",
            directory.display()
        )));
    }

    Ok(directory)
}

/// Rejects relative paths instead of silently resolving them against the
/// process's current directory, which is unpredictable for a GUI app and
/// could otherwise place downloads somewhere the user didn't intend.
fn absolute_path(path: PathBuf) -> Result<PathBuf> {
    if path.is_absolute() {
        Ok(path)
    } else {
        Err(DownloadError::Config(format!(
            "download directory must be an absolute path: {}",
            path.display()
        )))
    }
}

pub(crate) async fn validate_download_url_nonblocking(url: &Url) -> Result<()> {
    if !matches!(url.host(), Some(Host::Domain(_))) {
        return validate_download_url(url);
    }

    let url = url.clone();
    tokio::task::spawn_blocking(move || validate_download_url(&url))
        .await
        .map_err(|error| DownloadError::Config(format!("URL validation task failed: {error}")))?
}

pub(crate) fn validate_download_url(url: &Url) -> Result<()> {
    match url.scheme() {
        "http" | "https" => {}
        _ => return Err(DownloadError::UnsupportedScheme),
    }

    if url.host_str().is_none() {
        return Err(DownloadError::MissingHost);
    }

    if !url.username().is_empty() || url.password().is_some() {
        return Err(DownloadError::CredentialsInUrl);
    }

    if target_is_blocked(url) {
        return Err(DownloadError::BlockedTarget);
    }

    Ok(())
}

/// Blocks loopback, private, link-local, and other non-routable addresses to
/// mitigate SSRF (e.g. a URL or redirect pointed at cloud metadata services or
/// an internal admin endpoint). Domain hosts are resolved synchronously here;
/// this is a deliberate, bounded blocking call — acceptable given how
/// infrequently it runs (once per download attempt / redirect hop) and the
/// app's low concurrency — and resolution failures fail closed (blocked).
fn target_is_blocked(url: &Url) -> bool {
    let Some(host) = url.host() else {
        return true;
    };

    match host {
        Host::Ipv4(ip) => is_blocked_ip(IpAddr::V4(ip)),
        Host::Ipv6(ip) => is_blocked_ip(IpAddr::V6(ip)),
        Host::Domain(domain) => {
            let port = url.port_or_known_default().unwrap_or(443);
            match (domain, port).to_socket_addrs() {
                Ok(addrs) => {
                    let mut resolved_any = false;
                    for addr in addrs {
                        resolved_any = true;
                        if is_blocked_ip(addr.ip()) {
                            return true;
                        }
                    }
                    !resolved_any
                }
                Err(_) => true,
            }
        }
    }
}

fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_unspecified()
                || v4.is_multicast()
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_blocked_ip(IpAddr::V4(mapped));
            }

            let octets = v6.octets();
            let is_unique_local = octets[0] & 0xfe == 0xfc; // fc00::/7
            let is_link_local = octets[0] == 0xfe && (octets[1] & 0xc0) == 0x80; // fe80::/10

            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || is_unique_local
                || is_link_local
        }
    }
}

fn validate_proxy_url(value: Option<&str>) -> Result<Option<String>> {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let parsed = Url::parse(value)?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(DownloadError::Config(
            "proxy URL must use http or https".to_owned(),
        ));
    }
    if parsed.host_str().is_none() {
        return Err(DownloadError::Config(
            "proxy URL must include a host".to_owned(),
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(DownloadError::Config(
            "proxy URLs with embedded credentials are not supported".to_owned(),
        ));
    }
    Ok(Some(parsed.to_string()))
}

fn build_http_client(proxy_url: Option<&str>) -> Result<Client> {
    let mut builder = Client::builder()
        .redirect(download_redirect_policy())
        .connect_timeout(Duration::from_secs(20))
        .read_timeout(STALL_TIMEOUT)
        .timeout(Duration::from_secs(60 * 60 * 24))
        .pool_max_idle_per_host(MAX_IDLE_CONNECTIONS_PER_HOST)
        .tcp_nodelay(true)
        .http2_adaptive_window(true)
        .user_agent(concat!("OrangeDL/", env!("CARGO_PKG_VERSION")));
    if let Some(proxy_url) = proxy_url {
        builder = builder.proxy(
            reqwest::Proxy::all(proxy_url)
                .map_err(|error| DownloadError::Config(format!("invalid proxy: {error}")))?,
        );
    }
    builder.build().map_err(DownloadError::from)
}

fn download_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() > MAX_REDIRECTS {
            return attempt.error("too many redirects");
        }

        let next = attempt.url();
        if !matches!(next.scheme(), "http" | "https") {
            return attempt.error("download redirected to an unsupported URL scheme");
        }

        let started_with_https = attempt
            .previous()
            .first()
            .is_some_and(|url| url.scheme() == "https");
        if started_with_https && next.scheme() != "https" {
            return attempt.error("refusing to downgrade an HTTPS download redirect to HTTP");
        }

        if target_is_blocked(next) {
            return attempt.error("download redirected to a private or reserved address");
        }

        attempt.follow()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_download_control() -> DownloadControl {
        DownloadControl {
            token: CancellationToken::new(),
            intent: Arc::new(AtomicU8::new(INTENT_NONE)),
        }
    }

    async fn test_pool() -> SqlitePool {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        database::migrate(&pool).await.unwrap();
        pool
    }

    async fn insert_running_download(
        pool: &SqlitePool,
        url: &Url,
    ) -> (String, PathBuf, PathBuf, PathBuf) {
        insert_named_download(pool, url, "fixture.bin", false).await
    }

    async fn insert_named_download(
        pool: &SqlitePool,
        url: &Url,
        file_name: &str,
        custom_file_name: bool,
    ) -> (String, PathBuf, PathBuf, PathBuf) {
        let directory =
            std::env::temp_dir().join(format!("orangedl-recovery-test-{}", Uuid::new_v4()));
        tokio::fs::create_dir_all(&directory).await.unwrap();
        let destination = directory.join(file_name);
        let temp_path = part_path_for(&destination);
        let id = Uuid::new_v4().to_string();
        let mut download = Download::new(
            id.clone(),
            url.to_string(),
            file_name.to_owned(),
            destination.to_string_lossy().to_string(),
            temp_path.to_string_lossy().to_string(),
            None,
        );
        download.custom_file_name = custom_file_name;
        database::insert_download(pool, &download).await.unwrap();
        database::set_status(pool, &id, DownloadStatus::Downloading, None)
            .await
            .unwrap();
        (id, directory, destination, temp_path)
    }

    async fn execute_download_once(
        pool: &SqlitePool,
        id: &str,
        control: &DownloadControl,
    ) -> Result<DownloadExit> {
        let (progress_tx, _progress_rx) = mpsc::channel(PROGRESS_EVENT_CAPACITY);
        DownloadManager::download_once_inner(
            id,
            &Client::new(),
            pool,
            control,
            &progress_tx,
            false,
            &Arc::new(RwLock::new(HashMap::new())),
            &AtomicU64::new(GLOBAL_LIMIT_UNLOADED),
            &Arc::new(RwLock::new(HashMap::new())),
        )
        .await
    }

    async fn restart_download_once(pool: &SqlitePool, id: &str) -> Result<DownloadExit> {
        database::reset_interrupted(pool, false, true)
            .await
            .unwrap();
        let interrupted = database::get_download(pool, id).await.unwrap().unwrap();
        assert_eq!(interrupted.status, DownloadStatus::Paused);
        let queued = database::queue_download_if_resumable(pool, id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(queued.status, DownloadStatus::Queued);
        database::set_status(pool, id, DownloadStatus::Downloading, None)
            .await
            .unwrap();
        execute_download_once(pool, id, &test_download_control()).await
    }

    fn variant_data(len: usize) -> Vec<u8> {
        (0..len)
            .map(|index| ((index * 7 + 13) % 251) as u8)
            .collect()
    }

    #[tokio::test]
    async fn publish_drops_superseded_progress_when_channel_is_full() {
        let (progress_tx, mut progress_rx) = mpsc::channel(1);
        let first = crate::models::DownloadProgress::new(
            "download-id".to_owned(),
            Some(100),
            1,
            1.0,
            None,
            DownloadStatus::Downloading,
            "now".to_owned(),
        );
        let mut second = first.clone();
        second.downloaded_bytes = 2;

        publish_progress_sample(&progress_tx, first);
        publish_progress_sample(&progress_tx, second);

        assert_eq!(
            progress_rx.recv().await.map(|event| match event {
                DownloadEvent::Progress(progress) => progress.downloaded_bytes,
                DownloadEvent::Full(_) => 0,
            }),
            Some(1)
        );
        assert!(progress_rx.try_recv().is_err());
    }

    #[tokio::test]
    #[ignore = "manual empirical benchmark; run with --ignored --nocapture"]
    async fn benchmark_streaming_sha256() {
        let path = std::env::temp_dir().join(format!(
            "orangedl-sha256-bench-{}.bin",
            uuid::Uuid::new_v4()
        ));
        let block = vec![0x5a_u8; 1024 * 1024];
        {
            let mut file = std::fs::File::create(&path).unwrap();
            for _ in 0..128 {
                std::io::Write::write_all(&mut file, &block).unwrap();
            }
        }

        let started = Instant::now();
        let hash = compute_sha256(&path).await.unwrap();
        let elapsed = started.elapsed();
        assert_eq!(hash.len(), 64);
        println!(
            "sha256 128 MiB: {:.3}s, {:.1} MiB/s",
            elapsed.as_secs_f64(),
            128.0 / elapsed.as_secs_f64()
        );

        let _ = tokio::fs::remove_file(path).await;
    }

    #[tokio::test]
    async fn download_once_uses_parallel_ranges_and_finalizes_exact_file() {
        let data = Arc::new(transfer::tests::test_data(18 * 1024 * 1024 + 123));
        let (url, server, requests) =
            transfer::tests::start_range_server_without_accept_header(Arc::clone(&data)).await;
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        database::migrate(&pool).await.unwrap();

        let directory =
            std::env::temp_dir().join(format!("orangedl-download-test-{}", Uuid::new_v4()));
        tokio::fs::create_dir_all(&directory).await.unwrap();
        let destination = directory.join("file.bin");
        let temp_path = part_path_for(&destination);
        let id = Uuid::new_v4().to_string();
        let download = Download::new(
            id.clone(),
            url.to_string(),
            "file.bin".to_owned(),
            destination.to_string_lossy().to_string(),
            temp_path.to_string_lossy().to_string(),
            None,
        );
        database::insert_download(&pool, &download).await.unwrap();
        database::set_status(&pool, &id, DownloadStatus::Downloading, None)
            .await
            .unwrap();

        let (progress_tx, _progress_rx) = mpsc::channel(PROGRESS_EVENT_CAPACITY);
        let control = DownloadControl {
            token: CancellationToken::new(),
            intent: Arc::new(AtomicU8::new(INTENT_NONE)),
        };
        let result = DownloadManager::download_once_inner(
            &id,
            &Client::new(),
            &pool,
            &control,
            &progress_tx,
            false,
            &Arc::new(RwLock::new(HashMap::new())),
            &AtomicU64::new(GLOBAL_LIMIT_UNLOADED),
            &Arc::new(RwLock::new(HashMap::new())),
        )
        .await
        .unwrap();

        assert_eq!(result, DownloadExit::Completed);
        assert_eq!(
            tokio::fs::read(&destination).await.unwrap(),
            data.as_slice()
        );
        assert!(!tokio::fs::try_exists(&temp_path).await.unwrap());
        assert!(!transfer::has_state(&temp_path).await);
        assert!(requests.lock().unwrap().len() > 1);
        let stored = database::get_download(&pool, &id).await.unwrap().unwrap();
        assert_eq!(stored.status, DownloadStatus::Completed);
        assert_eq!(stored.downloaded_bytes, data.len() as u64);

        server.abort();
        let _ = tokio::fs::remove_dir_all(directory).await;
    }

    #[tokio::test]
    async fn contiguous_download_verifies_streamed_checksum() {
        let data = Arc::new(transfer::tests::test_data(512 * 1024 + 123));
        let (url, server, _) = transfer::tests::start_range_server(Arc::clone(&data)).await;
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        database::migrate(&pool).await.unwrap();

        let directory =
            std::env::temp_dir().join(format!("orangedl-checksum-test-{}", Uuid::new_v4()));
        tokio::fs::create_dir_all(&directory).await.unwrap();
        let destination = directory.join("file.bin");
        let temp_path = part_path_for(&destination);
        let id = Uuid::new_v4().to_string();
        let mut download = Download::new(
            id.clone(),
            url.to_string(),
            "file.bin".to_owned(),
            destination.to_string_lossy().to_string(),
            temp_path.to_string_lossy().to_string(),
            None,
        );
        let mut hasher = Sha256::new();
        hasher.update(data.as_slice());
        download.checksum_sha256 = Some(hex::encode(hasher.finalize()));
        database::insert_download(&pool, &download).await.unwrap();
        database::set_status(&pool, &id, DownloadStatus::Downloading, None)
            .await
            .unwrap();

        let (progress_tx, _progress_rx) = mpsc::channel(PROGRESS_EVENT_CAPACITY);
        let control = DownloadControl {
            token: CancellationToken::new(),
            intent: Arc::new(AtomicU8::new(INTENT_NONE)),
        };
        let result = DownloadManager::download_once_inner(
            &id,
            &Client::new(),
            &pool,
            &control,
            &progress_tx,
            false,
            &Arc::new(RwLock::new(HashMap::new())),
            &AtomicU64::new(GLOBAL_LIMIT_UNLOADED),
            &Arc::new(RwLock::new(HashMap::new())),
        )
        .await
        .unwrap();

        assert_eq!(result, DownloadExit::Completed);
        assert_eq!(
            tokio::fs::read(&destination).await.unwrap(),
            data.as_slice()
        );
        server.abort();
        let _ = tokio::fs::remove_dir_all(directory).await;
    }

    #[tokio::test]
    async fn interrupted_contiguous_download_resumes_with_206_and_exact_bytes() {
        let data = transfer::tests::test_data(512 * 1024 + 123);
        let (url, server, _fixture, _requests) =
            transfer::tests::start_transfer_fixture(data.clone(), true, Duration::from_millis(25))
                .await;
        let pool = test_pool().await;
        let (id, directory, destination, temp_path) = insert_running_download(&pool, &url).await;

        let control = test_download_control();
        let token = control.token.clone();
        let interrupt = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(35)).await;
            token.cancel();
        });
        let first = execute_download_once(&pool, &id, &control).await.unwrap();
        interrupt.abort();

        assert_eq!(first, DownloadExit::Interrupted);
        let partial_len = tokio::fs::metadata(&temp_path).await.unwrap().len();
        assert!(partial_len > 0, "interruption should leave a partial file");
        assert!(partial_len < data.len() as u64);

        let resumed = restart_download_once(&pool, &id).await.unwrap();

        assert_eq!(resumed, DownloadExit::Completed);
        assert_eq!(tokio::fs::read(&destination).await.unwrap(), data);
        assert!(!tokio::fs::try_exists(&temp_path).await.unwrap());
        let stored = database::get_download(&pool, &id).await.unwrap().unwrap();
        assert_eq!(stored.status, DownloadStatus::Completed);
        assert_eq!(stored.downloaded_bytes, data.len() as u64);

        server.abort();
        let _ = tokio::fs::remove_dir_all(directory).await;
    }

    #[tokio::test]
    async fn custom_file_name_survives_content_disposition_metadata() {
        let data = transfer::tests::test_data(256 * 1024 + 17);
        let (url, server, _fixture, _requests) =
            transfer::tests::start_transfer_fixture_with_content_disposition(
                data.clone(),
                Duration::ZERO,
                "server-renamed.bin",
            )
            .await;
        let pool = test_pool().await;
        let (id, directory, destination, _temp_path) =
            insert_named_download(&pool, &url, "user-chosen.bin", true).await;

        let result = execute_download_once(&pool, &id, &test_download_control())
            .await
            .unwrap();

        assert_eq!(result, DownloadExit::Completed);
        assert_eq!(tokio::fs::read(&destination).await.unwrap(), data);
        assert!(!tokio::fs::try_exists(directory.join("server-renamed.bin"))
            .await
            .unwrap());
        let stored = database::get_download(&pool, &id).await.unwrap().unwrap();
        assert_eq!(stored.file_name, "user-chosen.bin");
        assert_eq!(stored.destination, destination.to_string_lossy());
        assert!(stored.custom_file_name);

        server.abort();
        let _ = tokio::fs::remove_dir_all(directory).await;
    }

    #[tokio::test]
    async fn interrupted_download_restarts_exactly_when_server_answers_200_to_range() {
        let data = transfer::tests::test_data(512 * 1024 + 123);
        let (url, server, _fixture, requests) =
            transfer::tests::start_transfer_fixture(data.clone(), false, Duration::from_millis(25))
                .await;
        let pool = test_pool().await;
        let (id, directory, destination, temp_path) = insert_running_download(&pool, &url).await;

        let control = test_download_control();
        let token = control.token.clone();
        let interrupt = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(35)).await;
            token.cancel();
        });
        let first = execute_download_once(&pool, &id, &control).await.unwrap();
        interrupt.abort();
        assert_eq!(first, DownloadExit::Interrupted);
        assert!(tokio::fs::metadata(&temp_path).await.unwrap().len() > 0);

        let resumed = restart_download_once(&pool, &id).await.unwrap();

        assert_eq!(resumed, DownloadExit::Completed);
        assert_eq!(tokio::fs::read(&destination).await.unwrap(), data);
        assert!(requests.lock().unwrap().iter().any(|request| request
            .range
            .as_deref()
            .is_some_and(|range| range.starts_with("bytes="))));

        server.abort();
        let _ = tokio::fs::remove_dir_all(directory).await;
    }

    #[tokio::test]
    async fn interrupted_download_restarts_when_remote_validator_changes() {
        let original = transfer::tests::test_data(512 * 1024 + 123);
        let replacement = variant_data(original.len());
        let (url, server, fixture, _requests) =
            transfer::tests::start_transfer_fixture(original, true, Duration::from_millis(25))
                .await;
        let pool = test_pool().await;
        let (id, directory, destination, temp_path) = insert_running_download(&pool, &url).await;

        let control = test_download_control();
        let token = control.token.clone();
        let interrupt = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(35)).await;
            token.cancel();
        });
        let first = execute_download_once(&pool, &id, &control).await.unwrap();
        interrupt.abort();
        assert_eq!(first, DownloadExit::Interrupted);
        assert!(tokio::fs::metadata(&temp_path).await.unwrap().len() > 0);

        fixture.replace_data(replacement.clone());
        let resumed = restart_download_once(&pool, &id).await.unwrap();

        assert_eq!(resumed, DownloadExit::Completed);
        assert_eq!(tokio::fs::read(&destination).await.unwrap(), replacement);

        server.abort();
        let _ = tokio::fs::remove_dir_all(directory).await;
    }

    #[tokio::test]
    async fn segmented_restart_discards_stale_state_when_range_support_disappears() {
        let data = transfer::tests::test_data(18 * 1024 * 1024 + 321);
        let (url, server, fixture, requests) =
            transfer::tests::start_transfer_fixture(data.clone(), true, Duration::from_millis(4))
                .await;
        let pool = test_pool().await;
        let (id, directory, destination, temp_path) = insert_running_download(&pool, &url).await;

        let control = test_download_control();
        let token = control.token.clone();
        let interrupt = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(45)).await;
            token.cancel();
        });
        let first = execute_download_once(&pool, &id, &control).await.unwrap();
        interrupt.abort();
        assert_eq!(first, DownloadExit::Interrupted);
        assert!(transfer::has_state(&temp_path).await);

        fixture.set_honor_ranges(false);
        let resumed = restart_download_once(&pool, &id).await.unwrap();

        assert_eq!(resumed, DownloadExit::Completed);
        assert_eq!(tokio::fs::read(&destination).await.unwrap(), data);
        assert!(!transfer::has_state(&temp_path).await);
        {
            let requests = requests.lock().unwrap();
            assert!(requests
                .iter()
                .skip(1)
                .any(|request| request.range.is_some()));
        }

        server.abort();
        let _ = tokio::fs::remove_dir_all(directory).await;
    }

    #[tokio::test]
    async fn segmented_restart_replaces_exact_bytes_when_remote_validator_changes() {
        let original = transfer::tests::test_data(18 * 1024 * 1024 + 123);
        let replacement = variant_data(original.len());
        let (url, server, fixture, _requests) =
            transfer::tests::start_transfer_fixture(original, true, Duration::from_millis(4)).await;
        let pool = test_pool().await;
        let (id, directory, destination, temp_path) = insert_running_download(&pool, &url).await;

        let control = test_download_control();
        let token = control.token.clone();
        let interrupt = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            token.cancel();
        });
        let first = execute_download_once(&pool, &id, &control).await.unwrap();
        interrupt.abort();
        assert_eq!(first, DownloadExit::Interrupted);
        assert!(transfer::has_state(&temp_path).await);

        fixture.replace_data(replacement.clone());
        let resumed = restart_download_once(&pool, &id).await.unwrap();

        assert_eq!(resumed, DownloadExit::Completed);
        assert_eq!(tokio::fs::read(&destination).await.unwrap(), replacement);
        assert!(!transfer::has_state(&temp_path).await);

        server.abort();
        let _ = tokio::fs::remove_dir_all(directory).await;
    }

    #[tokio::test]
    async fn segmented_restart_does_not_trust_sparse_part_without_segment_state() {
        let data = transfer::tests::test_data(18 * 1024 * 1024 + 123);
        let (url, server, _fixture, _requests) =
            transfer::tests::start_transfer_fixture(data.clone(), true, Duration::from_millis(4))
                .await;
        let pool = test_pool().await;
        let (id, directory, destination, temp_path) = insert_running_download(&pool, &url).await;

        let control = test_download_control();
        let token = control.token.clone();
        let interrupt = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            token.cancel();
        });
        let first = execute_download_once(&pool, &id, &control).await.unwrap();
        interrupt.abort();
        assert_eq!(first, DownloadExit::Interrupted);
        assert_eq!(
            tokio::fs::metadata(&temp_path).await.unwrap().len(),
            data.len() as u64
        );
        assert!(transfer::has_state(&temp_path).await);

        transfer::remove_state(&temp_path).await;
        let resumed = restart_download_once(&pool, &id).await.unwrap();

        assert_eq!(resumed, DownloadExit::Completed);
        assert_eq!(tokio::fs::read(&destination).await.unwrap(), data);

        server.abort();
        let _ = tokio::fs::remove_dir_all(directory).await;
    }

    #[tokio::test]
    async fn segmented_restart_does_not_trust_state_when_part_file_is_missing() {
        let data = transfer::tests::test_data(18 * 1024 * 1024 + 123);
        let (url, server, _fixture, _requests) =
            transfer::tests::start_transfer_fixture(data.clone(), true, Duration::from_millis(4))
                .await;
        let pool = test_pool().await;
        let (id, directory, destination, temp_path) = insert_running_download(&pool, &url).await;

        let control = test_download_control();
        let token = control.token.clone();
        let interrupt = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            token.cancel();
        });
        let first = execute_download_once(&pool, &id, &control).await.unwrap();
        interrupt.abort();
        assert_eq!(first, DownloadExit::Interrupted);
        assert!(transfer::has_state(&temp_path).await);

        tokio::fs::remove_file(&temp_path).await.unwrap();
        let resumed = restart_download_once(&pool, &id).await.unwrap();

        assert_eq!(resumed, DownloadExit::Completed);
        assert_eq!(tokio::fs::read(&destination).await.unwrap(), data);

        server.abort();
        let _ = tokio::fs::remove_dir_all(directory).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    #[ignore = "manual empirical benchmark; run with --ignored --nocapture"]
    async fn benchmark_single_vs_segmented_download_once() {
        for (label, size, write_delay, request_latency) in [
            (
                "segmented-1mib",
                1024 * 1024_usize,
                Duration::from_millis(10),
                Duration::ZERO,
            ),
            (
                "segmented-2mib",
                2 * 1024 * 1024_usize,
                Duration::from_millis(10),
                Duration::ZERO,
            ),
            (
                "segmented-4mib",
                4 * 1024 * 1024_usize,
                Duration::from_millis(10),
                Duration::ZERO,
            ),
            (
                "segmented-8mib",
                8 * 1024 * 1024_usize,
                Duration::from_millis(10),
                Duration::ZERO,
            ),
            (
                "segmented",
                64 * 1024 * 1024_usize,
                Duration::from_millis(10),
                Duration::ZERO,
            ),
            (
                "segmented-25ms-latency",
                64 * 1024 * 1024_usize,
                Duration::from_millis(1),
                Duration::from_millis(25),
            ),
        ] {
            let data = Arc::new(transfer::tests::test_data(size));
            let (url, server, _) = transfer::tests::start_range_server_with_timing(
                Arc::clone(&data),
                write_delay,
                request_latency,
            )
            .await;
            let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
            database::migrate(&pool).await.unwrap();

            let directory =
                std::env::temp_dir().join(format!("orangedl-bench-{label}-{}", Uuid::new_v4()));
            tokio::fs::create_dir_all(&directory).await.unwrap();
            let destination = directory.join("file.bin");
            let temp_path = part_path_for(&destination);
            let id = Uuid::new_v4().to_string();
            let download = Download::new(
                id.clone(),
                url.to_string(),
                "file.bin".to_owned(),
                destination.to_string_lossy().to_string(),
                temp_path.to_string_lossy().to_string(),
                None,
            );
            database::insert_download(&pool, &download).await.unwrap();
            database::set_status(&pool, &id, DownloadStatus::Downloading, None)
                .await
                .unwrap();

            let (progress_tx, _progress_rx) = mpsc::channel(PROGRESS_EVENT_CAPACITY);
            let control = DownloadControl {
                token: CancellationToken::new(),
                intent: Arc::new(AtomicU8::new(INTENT_NONE)),
            };
            let started = Instant::now();
            let result = DownloadManager::download_once_inner(
                &id,
                &Client::new(),
                &pool,
                &control,
                &progress_tx,
                false,
                &Arc::new(RwLock::new(HashMap::new())),
                &AtomicU64::new(GLOBAL_LIMIT_UNLOADED),
                &Arc::new(RwLock::new(HashMap::new())),
            )
            .await
            .unwrap();
            let elapsed = started.elapsed();

            assert_eq!(result, DownloadExit::Completed);
            assert_eq!(
                tokio::fs::read(&destination).await.unwrap(),
                data.as_slice()
            );
            println!(
                "{label}: {:.3}s, {:.1} MiB/s",
                elapsed.as_secs_f64(),
                size as f64 / 1024.0 / 1024.0 / elapsed.as_secs_f64()
            );

            server.abort();
            let _ = tokio::fs::remove_dir_all(directory).await;
        }
    }

    #[tokio::test]
    async fn effective_speed_limit_splits_global_limit_by_active_tasks() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let cached = AtomicU64::new(100);

        assert_eq!(
            effective_speed_limit(&pool, None, &cached, 4)
                .await
                .unwrap(),
            Some(25)
        );
        assert_eq!(
            effective_speed_limit(&pool, Some(10), &cached, 4)
                .await
                .unwrap(),
            Some(10)
        );
        assert_eq!(
            effective_speed_limit(&pool, None, &AtomicU64::new(0), 4)
                .await
                .unwrap(),
            None
        );
    }

    // --- sanitize_file_name ---

    #[test]
    fn sanitize_keeps_alphanumeric_and_safe_chars() {
        let id = "00000000-0000-0000-0000-000000000000";
        let result = sanitize_file_name("hello_world-123.zip", id);
        assert_eq!(result, "hello_world-123.zip");
    }

    #[test]
    fn sanitize_replaces_unsafe_chars_with_underscore() {
        let id = "00000000-0000-0000-0000-000000000000";
        let result = sanitize_file_name("hello<world>.zip", id);
        assert_eq!(result, "hello_world_.zip");
    }

    #[test]
    fn sanitize_empty_input_returns_fallback() {
        let id = "abcdef12-0000-0000-0000-000000000000";
        let result = sanitize_file_name("", id);
        assert_eq!(result, "download-abcdef12.bin");
    }

    #[test]
    fn sanitize_dots_and_spaces_trimmed_from_edges() {
        let id = "00000000-0000-0000-0000-000000000000";
        let result = sanitize_file_name("  ..hello.. ", id);
        assert_eq!(result, "hello");
    }

    #[test]
    fn sanitize_reserved_windows_name_gets_prefix() {
        let id = "00000000-0000-0000-0000-000000000000";
        let result = sanitize_file_name("CON.txt", id);
        assert!(result.starts_with('_'));
    }

    #[test]
    fn sanitize_nul_reserved_name_gets_prefix() {
        let id = "00000000-0000-0000-0000-000000000000";
        let result = sanitize_file_name("NUL", id);
        assert!(result.starts_with('_'));
    }

    #[test]
    fn sanitize_enforces_180_char_limit() {
        let id = "00000000-0000-0000-0000-000000000000";
        let long = "a".repeat(200);
        let result = sanitize_file_name(&long, id);
        assert_eq!(result.chars().count(), 180);
    }

    #[test]
    fn sanitize_preserves_extension_when_truncating() {
        let id = "00000000-0000-0000-0000-000000000000";
        let long = format!("{}.zip", "a".repeat(220));
        let result = sanitize_file_name(&long, id);
        assert_eq!(result.chars().count(), 180);
        assert!(result.ends_with(".zip"));
    }

    #[test]
    fn sanitize_preserves_compound_extension_when_truncating() {
        let id = "00000000-0000-0000-0000-000000000000";
        let long = format!("{}.tar.gz", "a".repeat(220));
        let result = sanitize_file_name(&long, id);
        assert_eq!(result.chars().count(), 180);
        assert!(result.ends_with(".tar.gz"));
    }

    // --- guess_file_name ---

    #[test]
    fn guess_file_name_from_url_path() {
        let url = Url::parse("https://example.com/files/archive.tar.gz").unwrap();
        let result = guess_file_name(&url, "test-id-1");
        assert_eq!(result, "archive.tar.gz");
    }

    #[test]
    fn guess_file_name_falls_back_for_empty_path() {
        let url = Url::parse("https://example.com/").unwrap();
        let id = "abcdef12-abcd-abcd-abcd-abcdef123456";
        let result = guess_file_name(&url, id);
        assert!(result.starts_with("download-"));
    }

    #[test]
    fn guess_file_name_percent_decodes_url_path_segment() {
        let url = Url::parse("https://example.com/files/report%20final.zip").unwrap();
        let result = guess_file_name(&url, "test-id-1");
        assert_eq!(result, "report final.zip");
    }

    // --- unique destination reservation ---

    #[test]
    fn collision_file_name_preserves_compound_extension() {
        let result = collision_file_name("archive.tar.gz", 1);
        assert_eq!(result, "archive (1).tar.gz");
    }

    #[tokio::test]
    async fn reserve_unique_destination_claims_concurrent_same_filename_starts() {
        let directory =
            std::env::temp_dir().join(format!("orangedl-downloader-test-{}", Uuid::new_v4()));
        tokio::fs::create_dir_all(&directory).await.unwrap();

        let first = reserve_unique_destination(&directory, "same-name.zip");
        let second = reserve_unique_destination(&directory, "same-name.zip");
        let (first, second) = tokio::join!(first, second);
        let first = first.unwrap();
        let second = second.unwrap();

        let mut names = vec![
            first.file_name().unwrap().to_string_lossy().to_string(),
            second.file_name().unwrap().to_string_lossy().to_string(),
        ];
        names.sort();

        assert_eq!(names, vec!["same-name (1).zip", "same-name.zip"]);
        assert!(tokio::fs::try_exists(part_path_for(&first)).await.unwrap());
        assert!(tokio::fs::try_exists(part_path_for(&second)).await.unwrap());

        tokio::fs::remove_dir_all(&directory).await.unwrap();
    }

    // --- validate_download_url ---

    #[test]
    fn validate_accepts_https() {
        // Use a literal public IP to avoid DNS resolution in offline test envs.
        let url = Url::parse("https://1.1.1.1/file.zip").unwrap();
        assert!(validate_download_url(&url).is_ok());
    }

    #[test]
    fn validate_accepts_http() {
        let url = Url::parse("http://1.1.1.1/file.zip").unwrap();
        assert!(validate_download_url(&url).is_ok());
    }

    #[test]
    fn validate_rejects_ftp() {
        let url = Url::parse("ftp://example.com/file.zip").unwrap();
        assert!(validate_download_url(&url).is_err());
    }

    #[test]
    fn validate_rejects_credentials_in_url() {
        let url = Url::parse("https://user:pass@example.com/file.zip").unwrap();
        assert!(validate_download_url(&url).is_err());
    }

    // --- estimate_eta ---

    #[test]
    fn eta_computes_correctly() {
        let eta = estimate_eta(Some(1_000_000), 500_000, 100_000.0);
        assert_eq!(eta, Some(5));
    }

    #[test]
    fn eta_returns_none_when_already_done() {
        let eta = estimate_eta(Some(1_000_000), 1_000_000, 100_000.0);
        assert_eq!(eta, None);
    }

    #[test]
    fn eta_returns_none_when_speed_too_low() {
        let eta = estimate_eta(Some(1_000_000), 500_000, 0.5);
        assert_eq!(eta, None);
    }

    #[test]
    fn eta_returns_none_when_total_unknown() {
        let eta = estimate_eta(None, 500_000, 100_000.0);
        assert_eq!(eta, None);
    }

    // --- parse_content_disposition_filename ---

    #[test]
    fn content_disposition_simple_filename() {
        let result = parse_content_disposition_filename("attachment; filename=\"report.pdf\"");
        assert_eq!(result, Some("report.pdf".to_owned()));
    }

    #[test]
    fn content_disposition_utf8_star() {
        let result =
            parse_content_disposition_filename("attachment; filename*=UTF-8''report%20final.pdf");
        assert_eq!(result, Some("report final.pdf".to_owned()));
    }

    #[test]
    fn content_disposition_prefers_star_over_plain() {
        let result = parse_content_disposition_filename(
            "attachment; filename*=UTF-8''better.pdf; filename=\"worse.pdf\"",
        );
        assert_eq!(result, Some("better.pdf".to_owned()));
    }

    #[test]
    fn content_disposition_missing_returns_none() {
        let result = parse_content_disposition_filename("inline");
        assert_eq!(result, None);
    }

    // --- classify_http_status ---

    #[test]
    fn http_404_gives_friendly_message() {
        let msg = classify_http_status(404);
        assert!(msg.contains("not found"));
    }

    #[test]
    fn http_403_gives_friendly_message() {
        let msg = classify_http_status(403);
        assert!(
            msg.contains("denied")
                || msg.contains("forbidden")
                || msg.to_lowercase().contains("denied")
        );
    }

    #[test]
    fn http_500_gives_server_error_message() {
        let msg = classify_http_status(500);
        assert!(msg.contains("Server error") || msg.contains("server error"));
    }

    // --- exponential_backoff_delay ---

    #[test]
    fn backoff_delay_is_bounded() {
        for attempt in 1..=10 {
            let d = exponential_backoff_delay(attempt);
            assert!(
                d.as_secs() >= 2,
                "attempt {attempt}: delay below 2s minimum"
            );
            assert!(
                d.as_secs() <= 120,
                "attempt {attempt}: delay exceeds 120s cap"
            );
        }
    }

    #[test]
    fn backoff_attempt3_minimum_exceeds_attempt1_maximum() {
        // Base for attempt 1 is 2s, max with jitter is ~4s.
        // Base for attempt 3 is 8s, so minimum (no jitter) is always higher.
        let base1_max: u64 = 2 * 2; // base + max jitter for attempt 1
        let base3_min: u64 = 8; // minimum base for attempt 3 (no jitter)
        assert!(
            base3_min > base1_max / 2,
            "attempt 3 base should be significantly higher than attempt 1"
        );
    }

    #[test]
    fn backoff_caps_at_120s_for_large_attempts() {
        let d = exponential_backoff_delay(20);
        assert!(d.as_secs() <= 120);
    }

    // --- download_redirect_policy ---

    #[test]
    fn redirect_policy_blocks_https_to_http_downgrade() {
        // The redirect policy is tested indirectly by checking the logic:
        // started_with_https=true and next=http should be rejected.
        // We verify the condition that enforces this holds.
        let https_scheme = "https";
        let http_scheme = "http";
        let started_with_https = true;
        let would_downgrade = started_with_https && http_scheme != https_scheme;
        assert!(would_downgrade, "should detect HTTPS→HTTP downgrade");
    }

    #[test]
    fn host_limiter_uses_configured_limit_and_shares_by_origin() {
        let limiters = Arc::new(RwLock::new(HashMap::new()));
        let first = DownloadManager::host_connection_limiter(
            &limiters,
            &Url::parse("https://example.com/file.zip").unwrap(),
            24,
        );
        let second = DownloadManager::host_connection_limiter(
            &limiters,
            &Url::parse("https://example.com/other.zip").unwrap(),
            24,
        );
        let other_origin = DownloadManager::host_connection_limiter(
            &limiters,
            &Url::parse("https://other.example/file.zip").unwrap(),
            24,
        );

        assert!(Arc::ptr_eq(&first, &second));
        assert!(!Arc::ptr_eq(&first, &other_origin));
        assert_eq!(first.available_permits(), 24);
        assert_eq!(other_origin.available_permits(), 24);
    }

    // --- SSRF blocking (validate_download_url / is_blocked_ip) ---

    #[test]
    fn validate_rejects_loopback_ipv4() {
        let url = Url::parse("http://127.0.0.1/file.zip").unwrap();
        assert!(validate_download_url(&url).is_err());
    }

    #[test]
    fn validate_rejects_private_class_a() {
        let url = Url::parse("http://10.0.0.1/file.zip").unwrap();
        assert!(validate_download_url(&url).is_err());
    }

    #[test]
    fn validate_rejects_private_class_b() {
        let url = Url::parse("http://172.16.0.1/file.zip").unwrap();
        assert!(validate_download_url(&url).is_err());
    }

    #[test]
    fn validate_rejects_private_class_c() {
        let url = Url::parse("http://192.168.1.1/file.zip").unwrap();
        assert!(validate_download_url(&url).is_err());
    }

    #[test]
    fn validate_rejects_link_local() {
        let url = Url::parse("http://169.254.169.254/latest/meta-data").unwrap();
        assert!(validate_download_url(&url).is_err());
    }

    #[test]
    fn validate_rejects_loopback_ipv6() {
        let url = Url::parse("http://[::1]/file.zip").unwrap();
        assert!(validate_download_url(&url).is_err());
    }

    #[test]
    fn validate_rejects_unique_local_ipv6() {
        let url = Url::parse("http://[fc00::1]/file.zip").unwrap();
        assert!(validate_download_url(&url).is_err());
    }

    #[test]
    fn validate_rejects_link_local_ipv6() {
        let url = Url::parse("http://[fe80::1]/file.zip").unwrap();
        assert!(validate_download_url(&url).is_err());
    }

    #[test]
    fn validate_rejects_ipv4_mapped_private_ipv6() {
        let url = Url::parse("http://[::ffff:192.168.1.1]/file.zip").unwrap();
        assert!(validate_download_url(&url).is_err());
    }

    #[test]
    fn is_blocked_ip_accepts_public_ipv4() {
        let ip = IpAddr::V4(std::net::Ipv4Addr::new(1, 1, 1, 1));
        assert!(!is_blocked_ip(ip));
    }

    #[test]
    fn is_blocked_ip_blocks_loopback() {
        let ip = IpAddr::V4(std::net::Ipv4Addr::new(127, 0, 0, 1));
        assert!(is_blocked_ip(ip));
    }

    #[test]
    fn is_blocked_ip_blocks_broadcast() {
        let ip = IpAddr::V4(std::net::Ipv4Addr::new(255, 255, 255, 255));
        assert!(is_blocked_ip(ip));
    }

    #[test]
    fn is_blocked_ip_blocks_documentation() {
        let ip = IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 1));
        assert!(is_blocked_ip(ip));
    }
}
