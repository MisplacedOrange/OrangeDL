// SPDX-FileCopyrightText: 2025 MisplacedOrange
// SPDX-License-Identifier: GPL-3.0-only

use super::{DownloadControl, DownloadError, Result};
use futures_util::StreamExt;
use reqwest::header::{HeaderMap, HeaderValue, CONTENT_RANGE, IF_RANGE, RANGE};
use reqwest::{Client, StatusCode};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tokio::fs::OpenOptions;
use tokio::io::{AsyncSeekExt, AsyncWriteExt, BufWriter};
use tokio::sync::{Mutex, Semaphore};
use tokio_util::sync::CancellationToken;
use url::Url;

pub(super) const SEGMENTED_MIN_SIZE: u64 = 1024 * 1024;
pub(super) const WRITE_BUFFER_SIZE: usize = 256 * 1024;

const MIN_CHUNK_SIZE: u64 = 256 * 1024;
const MAX_CHUNK_SIZE: u64 = 8 * 1024 * 1024;
const TARGET_CHUNK_COUNT: u64 = 128;
const STATE_PERSIST_INTERVAL: usize = 4;
const TARGET_REQUEST_BYTES: u64 = 2 * 1024 * 1024;
const THROTTLE_BATCH_SIZE: u64 = 64 * 1024;
const STATE_MAGIC: &[u8; 8] = b"ODLSEG01";
const STATE_HEADER_LEN: usize = 8 + 8 + 8 + 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SegmentedExit {
    Completed,
    Interrupted,
}

#[derive(Clone, Copy)]
struct SegmentLayout {
    total_bytes: u64,
    chunk_size: u64,
    chunk_count: usize,
}

impl SegmentLayout {
    fn new(total_bytes: u64) -> Self {
        let unaligned = total_bytes
            .div_ceil(TARGET_CHUNK_COUNT)
            .clamp(MIN_CHUNK_SIZE, MAX_CHUNK_SIZE);
        let chunk_size = unaligned.div_ceil(256 * 1024) * (256 * 1024);
        let chunk_count = total_bytes.div_ceil(chunk_size) as usize;

        Self {
            total_bytes,
            chunk_size,
            chunk_count,
        }
    }

    fn chunk_range(&self, index: usize) -> (u64, u64) {
        let start = index as u64 * self.chunk_size;
        let end = (start + self.chunk_size - 1).min(self.total_bytes - 1);
        (start, end)
    }

    fn chunk_len(&self, index: usize) -> u64 {
        let (start, end) = self.chunk_range(index);
        end - start + 1
    }
}

struct SegmentState {
    layout: SegmentLayout,
    bitmap: Vec<u8>,
    completed_chunks: usize,
    completed_bytes: u64,
}

impl SegmentState {
    fn fresh(layout: SegmentLayout, contiguous_prefix_bytes: u64) -> Self {
        let mut state = Self {
            layout,
            bitmap: vec![0; layout.chunk_count.div_ceil(8)],
            completed_chunks: 0,
            completed_bytes: 0,
        };

        let complete_prefix_chunks =
            (contiguous_prefix_bytes / layout.chunk_size).min(layout.chunk_count as u64) as usize;
        for index in 0..complete_prefix_chunks {
            let len = layout.chunk_len(index);
            state.mark_completed(index, len);
        }

        state
    }

    fn is_completed(bitmap: &[u8], index: usize) -> bool {
        bitmap
            .get(index / 8)
            .map(|byte| byte & (1 << (index % 8)) != 0)
            .unwrap_or(false)
    }

    fn mark_completed(&mut self, index: usize, len: u64) {
        if Self::is_completed(&self.bitmap, index) {
            return;
        }
        self.bitmap[index / 8] |= 1 << (index % 8);
        self.completed_chunks += 1;
        self.completed_bytes = self.completed_bytes.saturating_add(len);
    }

    fn serialize(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(STATE_HEADER_LEN + self.bitmap.len());
        bytes.extend_from_slice(STATE_MAGIC);
        bytes.extend_from_slice(&self.layout.total_bytes.to_le_bytes());
        bytes.extend_from_slice(&self.layout.chunk_size.to_le_bytes());
        bytes.extend_from_slice(&(self.bitmap.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&self.bitmap);
        bytes
    }

    fn deserialize(bytes: &[u8], expected_total: u64) -> Option<Self> {
        if bytes.len() < STATE_HEADER_LEN || &bytes[..8] != STATE_MAGIC {
            return None;
        }

        let total_bytes = u64::from_le_bytes(bytes[8..16].try_into().ok()?);
        let chunk_size = u64::from_le_bytes(bytes[16..24].try_into().ok()?);
        let bitmap_len = u32::from_le_bytes(bytes[24..28].try_into().ok()?) as usize;

        if total_bytes != expected_total
            || chunk_size < MIN_CHUNK_SIZE
            || bytes.len() != STATE_HEADER_LEN + bitmap_len
        {
            return None;
        }

        let layout = SegmentLayout {
            total_bytes,
            chunk_size,
            chunk_count: total_bytes.div_ceil(chunk_size) as usize,
        };

        if bitmap_len != layout.chunk_count.div_ceil(8) {
            return None;
        }

        let bitmap = bytes[STATE_HEADER_LEN..].to_vec();
        let mut state = Self {
            layout,
            bitmap,
            completed_chunks: 0,
            completed_bytes: 0,
        };

        for index in 0..layout.chunk_count {
            if Self::is_completed(&state.bitmap, index) {
                state.completed_chunks += 1;
                state.completed_bytes = state
                    .completed_bytes
                    .saturating_add(layout.chunk_len(index));
            }
        }

        Some(state)
    }
}

struct SharedRateLimiter {
    limit_bps: Arc<AtomicU64>,
    state: Mutex<RateLimitState>,
}

struct RateLimitState {
    started: Instant,
    bytes: u64,
}

impl SharedRateLimiter {
    fn new(limit_bps: Arc<AtomicU64>) -> Self {
        Self {
            limit_bps,
            state: Mutex::new(RateLimitState {
                started: Instant::now(),
                bytes: 0,
            }),
        }
    }

    async fn throttle(&self, bytes: u64, token: &CancellationToken) {
        let limit = self.limit_bps.load(Ordering::Relaxed);
        if limit == 0 {
            return;
        }

        let wait = {
            let mut state = self.state.lock().await;
            state.bytes = state.bytes.saturating_add(bytes);
            let expected = std::time::Duration::from_secs_f64(state.bytes as f64 / limit as f64);
            let actual = state.started.elapsed();
            expected.checked_sub(actual)
        };

        if let Some(wait) = wait {
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = token.cancelled() => {}
            }
        }
    }
}

struct ProgressBatch {
    progress: Arc<AtomicU64>,
    pending: u64,
}

impl ProgressBatch {
    const FLUSH_SIZE: u64 = 64 * 1024;

    fn new(progress: Arc<AtomicU64>) -> Self {
        Self {
            progress,
            pending: 0,
        }
    }

    fn add(&mut self, bytes: u64) {
        self.pending += bytes;
        if self.pending >= Self::FLUSH_SIZE {
            self.flush();
        }
    }

    fn flush(&mut self) {
        if self.pending > 0 {
            self.progress.fetch_add(self.pending, Ordering::Relaxed);
            self.pending = 0;
        }
    }
}

impl Drop for ProgressBatch {
    fn drop(&mut self) {
        self.flush();
    }
}

fn request_chunk_count(layout: SegmentLayout, worker_count: usize) -> usize {
    let latency_batch = TARGET_REQUEST_BYTES.div_ceil(layout.chunk_size) as usize;
    let parallelism_batch = layout
        .chunk_count
        .div_ceil(worker_count.saturating_mul(2).max(1))
        .max(1);
    latency_batch.min(parallelism_batch).max(1)
}

struct WorkerShared {
    client: Client,
    url: Url,
    temp_path: PathBuf,
    state_path: PathBuf,
    layout: SegmentLayout,
    request_chunk_count: usize,
    initial_bitmap: Vec<u8>,
    next_chunk: AtomicUsize,
    progress: Arc<AtomicU64>,
    limiter: SharedRateLimiter,
    connection_limiter: Arc<Semaphore>,
    state: Mutex<SegmentState>,
    worker_token: CancellationToken,
    if_range: Option<HeaderValue>,
}

pub(super) fn state_path_for(temp_path: &Path) -> PathBuf {
    let mut path = temp_path.as_os_str().to_os_string();
    path.push(".segments");
    PathBuf::from(path)
}

pub(super) async fn has_state(temp_path: &Path) -> bool {
    tokio::fs::try_exists(state_path_for(temp_path))
        .await
        .unwrap_or(false)
}

pub(super) async fn remove_state(temp_path: &Path) {
    let _ = tokio::fs::remove_file(state_path_for(temp_path)).await;
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn download_segmented(
    client: &Client,
    url: &Url,
    temp_path: &Path,
    total_bytes: u64,
    contiguous_prefix_bytes: u64,
    etag: Option<&str>,
    last_modified: Option<&str>,
    control: &DownloadControl,
    progress: Arc<AtomicU64>,
    limit_bps: Arc<AtomicU64>,
    connection_limiter: Arc<Semaphore>,
    connection_count: usize,
) -> Result<SegmentedExit> {
    let layout = SegmentLayout::new(total_bytes);
    let state_path = state_path_for(temp_path);
    let part_len = tokio::fs::metadata(temp_path)
        .await
        .ok()
        .map(|metadata| metadata.len());
    let (state, state_is_current) = match tokio::fs::read(&state_path).await {
        Ok(bytes) => match SegmentState::deserialize(&bytes, total_bytes) {
            Some(state) if part_len == Some(total_bytes) => (state, true),
            Some(_) => (SegmentState::fresh(layout, 0), false),
            None => (SegmentState::fresh(layout, contiguous_prefix_bytes), false),
        },
        Err(_) => (SegmentState::fresh(layout, contiguous_prefix_bytes), false),
    };

    let initial_bitmap = state.bitmap.clone();
    progress.store(state.completed_bytes, Ordering::Relaxed);

    {
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(temp_path)
            .await?;
        if file.metadata().await?.len() != total_bytes {
            file.set_len(total_bytes).await?;
        }
    }

    if !state_is_current {
        persist_state(&state_path, &state).await?;
    }

    let if_range = etag
        .filter(|value| !value.starts_with("W/"))
        .or(last_modified)
        .and_then(|value| HeaderValue::from_str(value).ok());
    let worker_count = connection_count.clamp(1, 64).min(layout.chunk_count);
    let worker_token = control.token.child_token();
    let shared = Arc::new(WorkerShared {
        client: client.clone(),
        url: url.clone(),
        temp_path: temp_path.to_path_buf(),
        state_path,
        layout,
        request_chunk_count: request_chunk_count(layout, worker_count),
        initial_bitmap,
        next_chunk: AtomicUsize::new(0),
        progress,
        limiter: SharedRateLimiter::new(limit_bps),
        connection_limiter,
        state: Mutex::new(state),
        worker_token,
        if_range,
    });

    let mut handles = Vec::with_capacity(worker_count);
    for _ in 0..worker_count {
        let shared = Arc::clone(&shared);
        handles.push(tokio::spawn(async move { run_worker(shared).await }));
    }

    let mut first_error = None;
    let mut interrupted = false;

    for handle in handles {
        match handle.await {
            Ok(Ok(true)) => {}
            Ok(Ok(false)) => interrupted = true,
            Ok(Err(error)) => {
                shared.worker_token.cancel();
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
            Err(error) => {
                shared.worker_token.cancel();
                if first_error.is_none() {
                    first_error = Some(DownloadError::Config(format!(
                        "segment worker failed: {error}"
                    )));
                }
            }
        }
    }

    if interrupted || first_error.is_some() || control.token.is_cancelled() {
        let state = shared.state.lock().await;
        persist_state(&shared.state_path, &state).await?;
    }

    if let Some(error) = first_error {
        return Err(error);
    }

    if interrupted || control.token.is_cancelled() {
        return Ok(SegmentedExit::Interrupted);
    }

    let state = shared.state.lock().await;
    if state.completed_chunks != state.layout.chunk_count {
        return Err(DownloadError::Config(
            "segmented transfer ended before all chunks completed".to_owned(),
        ));
    }
    drop(state);

    {
        let file = OpenOptions::new().write(true).open(temp_path).await?;
        file.sync_all().await?;
    }

    tokio::fs::remove_file(state_path_for(temp_path)).await?;
    Ok(SegmentedExit::Completed)
}

async fn run_worker(shared: Arc<WorkerShared>) -> Result<bool> {
    let file = OpenOptions::new()
        .write(true)
        .open(&shared.temp_path)
        .await?;
    let mut file = BufWriter::with_capacity(WRITE_BUFFER_SIZE, file);

    loop {
        if shared.worker_token.is_cancelled() {
            return Ok(false);
        }

        let batch_start = shared
            .next_chunk
            .fetch_add(shared.request_chunk_count, Ordering::Relaxed);
        if batch_start >= shared.layout.chunk_count {
            return Ok(true);
        }
        let batch_end = (batch_start + shared.request_chunk_count).min(shared.layout.chunk_count);

        let mut index = batch_start;
        while index < batch_end {
            while index < batch_end && SegmentState::is_completed(&shared.initial_bitmap, index) {
                index += 1;
            }
            if index >= batch_end {
                break;
            }

            let extent_start = index;
            while index < batch_end && !SegmentState::is_completed(&shared.initial_bitmap, index) {
                index += 1;
            }

            match download_chunk_extent(Arc::clone(&shared), &mut file, extent_start, index).await {
                Ok(true) => {}
                Ok(false) => return Ok(false),
                Err(error) => {
                    shared.worker_token.cancel();
                    return Err(error);
                }
            }
        }
    }
}

async fn download_chunk_extent(
    shared: Arc<WorkerShared>,
    file: &mut BufWriter<tokio::fs::File>,
    first_index: usize,
    end_index: usize,
) -> Result<bool> {
    let (start, _) = shared.layout.chunk_range(first_index);
    let (_, end) = shared.layout.chunk_range(end_index - 1);
    let expected_len = end - start + 1;
    let _connection_permit = shared
        .connection_limiter
        .acquire()
        .await
        .map_err(|_| DownloadError::Config("host connection limiter closed".to_owned()))?;
    let mut request = shared
        .client
        .get(shared.url.clone())
        .header(RANGE, format!("bytes={start}-{end}"));

    if let Some(if_range) = &shared.if_range {
        request = request.header(IF_RANGE, if_range.clone());
    }

    let response = tokio::select! {
        _ = shared.worker_token.cancelled() => return Ok(false),
        response = tokio::time::timeout(super::STALL_TIMEOUT, request.send()) => {
            match response {
                Ok(response) => response?,
                Err(_) => {
                    return Err(DownloadError::Config(
                        "range response stalled — no headers received".into(),
                    ));
                }
            }
        },
    };

    if response.status() == StatusCode::OK && shared.if_range.is_some() {
        return Err(DownloadError::Config(
            "remote file changed during segmented download".to_owned(),
        ));
    }

    if response.status() != StatusCode::PARTIAL_CONTENT {
        return Err(DownloadError::HttpStatus(response.status().as_u16()));
    }

    validate_content_range(response.headers(), start, end, shared.layout.total_bytes)?;

    if let Some(content_length) = response.content_length() {
        if content_length != expected_len {
            return Err(DownloadError::Config(format!(
                "range response length mismatch: expected {expected_len}, got {content_length}"
            )));
        }
    }

    file.seek(std::io::SeekFrom::Start(start)).await?;

    let mut stream = response.bytes_stream();
    let mut progress_batch = ProgressBatch::new(Arc::clone(&shared.progress));
    let mut written = 0_u64;
    let mut pending_throttle = 0_u64;
    let mut position = start;
    let mut next_index = first_index;
    let mut next_boundary = shared.layout.chunk_range(next_index).1 + 1;

    loop {
        let chunk = tokio::select! {
            _ = shared.worker_token.cancelled() => {
                file.flush().await?;
                return Ok(false);
            }
            result = tokio::time::timeout(super::STALL_TIMEOUT, stream.next()) => {
                match result {
                    Ok(chunk) => chunk,
                    Err(_) => {
                        file.flush().await?;
                        return Err(DownloadError::Config(
                            "range connection stalled — no data received".into(),
                        ));
                    }
                }
            }
        };

        let Some(chunk) = chunk else {
            break;
        };
        let chunk = chunk?;
        let remaining = expected_len - written;
        if chunk.len() as u64 > remaining {
            return Err(DownloadError::Config(
                "range response exceeded its requested byte range".to_owned(),
            ));
        }

        file.write_all(&chunk).await?;
        written += chunk.len() as u64;
        position += chunk.len() as u64;
        progress_batch.add(chunk.len() as u64);
        pending_throttle += chunk.len() as u64;

        let mut completed = Vec::new();
        while position >= next_boundary && next_index < end_index {
            completed.push(next_index);
            next_index += 1;
            if next_index < end_index {
                next_boundary = shared.layout.chunk_range(next_index).1 + 1;
            }
        }
        if !completed.is_empty() {
            file.flush().await?;
            for index in completed {
                mark_chunk_completed(&shared, index, shared.layout.chunk_len(index)).await?;
            }
        }

        if pending_throttle >= THROTTLE_BATCH_SIZE {
            shared
                .limiter
                .throttle(pending_throttle, &shared.worker_token)
                .await;
            pending_throttle = 0;
        }
    }

    if pending_throttle > 0 {
        shared
            .limiter
            .throttle(pending_throttle, &shared.worker_token)
            .await;
    }

    file.flush().await?;

    if written != expected_len {
        return Err(DownloadError::Config(format!(
            "range response ended early: {written}/{expected_len} bytes"
        )));
    }
    if next_index != end_index {
        return Err(DownloadError::Config(
            "segmented transfer did not account for every chunk in a range".to_owned(),
        ));
    }

    Ok(true)
}

async fn mark_chunk_completed(shared: &Arc<WorkerShared>, index: usize, len: u64) -> Result<()> {
    let mut state = shared.state.lock().await;
    state.mark_completed(index, len);
    if state.completed_chunks % STATE_PERSIST_INTERVAL == 0
        || state.completed_chunks == state.layout.chunk_count
    {
        persist_state(&shared.state_path, &state).await?;
    }
    Ok(())
}

async fn persist_state(path: &Path, state: &SegmentState) -> Result<()> {
    persist_state_bytes(path, &state.serialize()).await
}

async fn persist_state_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut temporary_name = path.as_os_str().to_os_string();
    temporary_name.push(".tmp");
    let temporary_path = PathBuf::from(temporary_name);

    let write_result = async {
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&temporary_path)
            .await?;
        file.write_all(bytes).await?;
        file.flush().await?;
        tokio::fs::rename(&temporary_path, path).await?;
        Ok::<(), DownloadError>(())
    }
    .await;

    if write_result.is_err() {
        let _ = tokio::fs::remove_file(&temporary_path).await;
    }
    write_result
}

fn validate_content_range(
    headers: &HeaderMap,
    expected_start: u64,
    expected_end: u64,
    expected_total: u64,
) -> Result<()> {
    let Some(value) = headers.get(CONTENT_RANGE) else {
        return Ok(());
    };
    let Ok(value) = value.to_str() else {
        return Err(DownloadError::Config(
            "invalid content-range header in range response".to_owned(),
        ));
    };

    let Some(range) = value.strip_prefix("bytes ") else {
        return Ok(());
    };
    let Some((bounds, total)) = range.split_once('/') else {
        return Ok(());
    };
    let Some((start, end)) = bounds.split_once('-') else {
        return Ok(());
    };

    let start = start.parse::<u64>().ok();
    let end = end.parse::<u64>().ok();
    let total = total.parse::<u64>().ok();

    if start != Some(expected_start) || end != Some(expected_end) || total != Some(expected_total) {
        return Err(DownloadError::Config(
            "content-range header did not match the requested range".to_owned(),
        ));
    }

    Ok(())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    #[test]
    fn layout_bounds_chunks() {
        let layout = SegmentLayout::new(64 * 1024 * 1024);
        assert!(layout.chunk_size >= MIN_CHUNK_SIZE);
        assert!(layout.chunk_size <= MAX_CHUNK_SIZE);
        assert!(layout.chunk_count >= 32);
    }

    #[test]
    fn state_round_trip_preserves_completed_chunks() {
        let layout = SegmentLayout::new(10 * 1024 * 1024);
        let mut state = SegmentState::fresh(layout, 0);
        state.mark_completed(1, layout.chunk_len(1));
        state.mark_completed(3, layout.chunk_len(3));

        let serialized = state.serialize();
        let loaded = SegmentState::deserialize(&serialized, layout.total_bytes).unwrap();
        assert_eq!(loaded.completed_chunks, 2);
        assert_eq!(loaded.completed_bytes, state.completed_bytes);
        assert!(SegmentState::is_completed(&loaded.bitmap, 1));
        assert!(SegmentState::is_completed(&loaded.bitmap, 3));
    }

    #[test]
    fn fresh_state_marks_only_full_contiguous_prefix_chunks() {
        let layout = SegmentLayout::new(10 * 1024 * 1024);
        let state = SegmentState::fresh(layout, layout.chunk_size + 123);
        assert_eq!(state.completed_chunks, 1);
        assert_eq!(state.completed_bytes, layout.chunk_size);
    }

    use std::sync::atomic::AtomicU8;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, BufWriter};
    use tokio::net::TcpListener;

    fn test_control() -> DownloadControl {
        DownloadControl {
            token: CancellationToken::new(),
            intent: Arc::new(AtomicU8::new(crate::downloader::INTENT_NONE)),
        }
    }

    pub(crate) fn test_data(len: usize) -> Vec<u8> {
        (0..len).map(|index| (index % 251) as u8).collect()
    }

    pub(crate) async fn start_range_server(
        data: Arc<Vec<u8>>,
    ) -> (
        Url,
        tokio::task::JoinHandle<()>,
        Arc<std::sync::Mutex<Vec<(u64, u64)>>>,
    ) {
        start_range_server_with_timing(data, Duration::ZERO, Duration::ZERO).await
    }

    pub(crate) async fn start_range_server_with_delay(
        data: Arc<Vec<u8>>,
        write_delay: Duration,
    ) -> (
        Url,
        tokio::task::JoinHandle<()>,
        Arc<std::sync::Mutex<Vec<(u64, u64)>>>,
    ) {
        start_range_server_with_timing(data, write_delay, Duration::ZERO).await
    }

    pub(crate) async fn start_range_server_without_accept_header(
        data: Arc<Vec<u8>>,
    ) -> (
        Url,
        tokio::task::JoinHandle<()>,
        Arc<std::sync::Mutex<Vec<(u64, u64)>>>,
    ) {
        start_range_server_custom(data, Duration::ZERO, Duration::ZERO, false).await
    }

    pub(crate) async fn start_range_server_with_timing(
        data: Arc<Vec<u8>>,
        write_delay: Duration,
        request_latency: Duration,
    ) -> (
        Url,
        tokio::task::JoinHandle<()>,
        Arc<std::sync::Mutex<Vec<(u64, u64)>>>,
    ) {
        start_range_server_custom(data, write_delay, request_latency, true).await
    }

    #[derive(Clone)]
    pub(crate) struct FixtureControl {
        state: Arc<std::sync::Mutex<FixtureState>>,
    }

    impl FixtureControl {
        pub(crate) fn replace_data(&self, data: Vec<u8>) {
            let mut state = self.state.lock().unwrap();
            state.version += 1;
            state.data = Arc::new(data);
        }

        pub(crate) fn set_honor_ranges(&self, honor_ranges: bool) {
            self.state.lock().unwrap().honor_ranges = honor_ranges;
        }
    }

    struct FixtureState {
        data: Arc<Vec<u8>>,
        version: u64,
        honor_ranges: bool,
        write_delay: Duration,
        content_disposition: Option<String>,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct FixtureRequest {
        pub(crate) range: Option<String>,
        pub(crate) if_range: Option<String>,
    }

    pub(crate) async fn start_transfer_fixture(
        data: Vec<u8>,
        honor_ranges: bool,
        write_delay: Duration,
    ) -> (
        Url,
        tokio::task::JoinHandle<()>,
        FixtureControl,
        Arc<std::sync::Mutex<Vec<FixtureRequest>>>,
    ) {
        start_transfer_fixture_impl(data, honor_ranges, write_delay, None).await
    }

    pub(crate) async fn start_transfer_fixture_with_content_disposition(
        data: Vec<u8>,
        write_delay: Duration,
        file_name: &str,
    ) -> (
        Url,
        tokio::task::JoinHandle<()>,
        FixtureControl,
        Arc<std::sync::Mutex<Vec<FixtureRequest>>>,
    ) {
        start_transfer_fixture_impl(
            data,
            true,
            write_delay,
            Some(format!("attachment; filename=\"{file_name}\"")),
        )
        .await
    }

    async fn start_transfer_fixture_impl(
        data: Vec<u8>,
        honor_ranges: bool,
        write_delay: Duration,
        content_disposition: Option<String>,
    ) -> (
        Url,
        tokio::task::JoinHandle<()>,
        FixtureControl,
        Arc<std::sync::Mutex<Vec<FixtureRequest>>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(std::sync::Mutex::new(FixtureState {
            data: Arc::new(data),
            version: 1,
            honor_ranges,
            write_delay,
            content_disposition,
        }));
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let server_state = Arc::clone(&state);
        let server_requests = Arc::clone(&requests);

        let handle = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let state = Arc::clone(&server_state);
                let requests = Arc::clone(&server_requests);
                tokio::spawn(async move {
                    let mut request_bytes = Vec::new();
                    let mut buffer = [0_u8; 4096];
                    loop {
                        let read = socket.read(&mut buffer).await.unwrap();
                        if read == 0 {
                            return;
                        }
                        request_bytes.extend_from_slice(&buffer[..read]);
                        if request_bytes.windows(4).any(|window| window == b"\r\n\r\n") {
                            break;
                        }
                    }

                    let request = String::from_utf8_lossy(&request_bytes);
                    let header = |name: &str| {
                        request
                            .lines()
                            .find(|line| line.to_ascii_lowercase().starts_with(name))
                            .and_then(|line| line.split_once(':'))
                            .map(|(_, value)| value.trim().to_owned())
                    };
                    let range_header = header("range:");
                    let if_range_header = header("if-range:");
                    requests.lock().unwrap().push(FixtureRequest {
                        range: range_header.clone(),
                        if_range: if_range_header,
                    });

                    let (data, version, honor_ranges, write_delay, disposition) = {
                        let state = state.lock().unwrap();
                        (
                            Arc::clone(&state.data),
                            state.version,
                            state.honor_ranges,
                            state.write_delay,
                            state.content_disposition.clone(),
                        )
                    };
                    let len = data.len() as u64;
                    let parsed_range = range_header
                        .as_deref()
                        .and_then(|value| value.strip_prefix("bytes="))
                        .and_then(|value| value.split_once('-'))
                        .and_then(|(start, end)| {
                            let start = start.parse::<u64>().ok()?;
                            let end = if end.is_empty() {
                                len.saturating_sub(1)
                            } else {
                                end.parse::<u64>().ok()?.min(len.saturating_sub(1))
                            };
                            Some((start, end))
                        });

                    let (status, body_start, body_end, content_range) = if honor_ranges {
                        if let Some((start, end)) = parsed_range {
                            if start >= len || start > end {
                                (
                                    "416 Range Not Satisfiable",
                                    0,
                                    0,
                                    format!("content-range: bytes */{len}\r\n"),
                                )
                            } else {
                                (
                                    "206 Partial Content",
                                    start,
                                    end,
                                    format!("content-range: bytes {start}-{end}/{len}\r\n"),
                                )
                            }
                        } else {
                            ("200 OK", 0, len.saturating_sub(1), String::new())
                        }
                    } else {
                        ("200 OK", 0, len.saturating_sub(1), String::new())
                    };

                    let body_len = if status == "416 Range Not Satisfiable" {
                        0
                    } else {
                        body_end - body_start + 1
                    };
                    let accept_ranges = if honor_ranges {
                        "accept-ranges: bytes\r\n"
                    } else {
                        "accept-ranges: none\r\n"
                    };
                    let disposition = disposition
                        .map(|value| format!("content-disposition: {value}\r\n"))
                        .unwrap_or_default();
                    let headers = format!(
                        "HTTP/1.1 {status}\r\ncontent-length: {body_len}\r\netag: \"fixture-v{version}\"\r\nlast-modified: Wed, 01 Jan 2025 00:00:00 GMT\r\n{accept_ranges}{content_range}{disposition}connection: close\r\n\r\n"
                    );
                    if socket.write_all(headers.as_bytes()).await.is_err() {
                        return;
                    }
                    if status == "416 Range Not Satisfiable" {
                        return;
                    }
                    let body = &data[body_start as usize..=body_end as usize];
                    for chunk in body.chunks(64 * 1024) {
                        if socket.write_all(chunk).await.is_err() {
                            return;
                        }
                        if write_delay > Duration::ZERO {
                            tokio::time::sleep(write_delay).await;
                        }
                    }
                });
            }
        });

        (
            Url::parse(&format!("http://{addr}/fixture.bin")).unwrap(),
            handle,
            FixtureControl { state },
            requests,
        )
    }

    async fn start_range_server_custom(
        data: Arc<Vec<u8>>,
        write_delay: Duration,
        request_latency: Duration,
        advertise_ranges: bool,
    ) -> (
        Url,
        tokio::task::JoinHandle<()>,
        Arc<std::sync::Mutex<Vec<(u64, u64)>>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let server_requests = Arc::clone(&requests);

        let handle = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let data = Arc::clone(&data);
                let requests = Arc::clone(&server_requests);
                tokio::spawn(async move {
                    let mut request_bytes = Vec::new();
                    let mut buffer = [0_u8; 1024];
                    loop {
                        let read = socket.read(&mut buffer).await.unwrap();
                        if read == 0 {
                            return;
                        }
                        request_bytes.extend_from_slice(&buffer[..read]);
                        if request_bytes.windows(4).any(|window| window == b"\r\n\r\n") {
                            break;
                        }
                    }

                    let request = String::from_utf8_lossy(&request_bytes);
                    let range = request
                        .lines()
                        .find(|line| line.to_ascii_lowercase().starts_with("range:"))
                        .and_then(|line| line.split_once(':'))
                        .map(|(_, value)| value.trim())
                        .and_then(|value| value.strip_prefix("bytes="))
                        .and_then(|value| value.split_once('-'))
                        .map(|(start, end)| {
                            let start = start.parse::<u64>().unwrap();
                            let end = if end.is_empty() {
                                data.len() as u64 - 1
                            } else {
                                end.parse::<u64>().unwrap()
                            };
                            (start, end)
                        });

                    let (start, end, partial) = range
                        .map(|(start, end)| (start, end, true))
                        .unwrap_or((0, data.len() as u64 - 1, false));
                    if partial {
                        requests.lock().unwrap().push((start, end));
                    }

                    if request_latency > Duration::ZERO {
                        tokio::time::sleep(request_latency).await;
                    }

                    let body = &data[start as usize..=end as usize];
                    let status = if partial {
                        "206 Partial Content"
                    } else {
                        "200 OK"
                    };
                    let content_range = if partial {
                        format!("content-range: bytes {start}-{end}/{}\r\n", data.len())
                    } else {
                        String::new()
                    };
                    let accept_ranges = if advertise_ranges {
                        "accept-ranges: bytes\r\n"
                    } else {
                        ""
                    };
                    let headers = format!(
                        "HTTP/1.1 {status}\r\ncontent-length: {}\r\n{accept_ranges}{content_range}connection: close\r\n\r\n",
                        body.len()
                    );
                    if socket.write_all(headers.as_bytes()).await.is_err() {
                        return;
                    }
                    for chunk in body.chunks(64 * 1024) {
                        if socket.write_all(chunk).await.is_err() {
                            return;
                        }
                        if write_delay > Duration::ZERO {
                            tokio::time::sleep(write_delay).await;
                        }
                    }
                });
            }
        });

        (
            Url::parse(&format!("http://{addr}/file.bin")).unwrap(),
            handle,
            requests,
        )
    }

    fn temp_file_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("orangedl-{name}-{}.part", uuid::Uuid::new_v4()))
    }

    async fn run_test_download(
        url: Url,
        temp_path: &Path,
        total: u64,
        prefix: u64,
    ) -> (SegmentedExit, Arc<AtomicU64>) {
        let client = Client::new();
        let progress = Arc::new(AtomicU64::new(0));
        let limit = Arc::new(AtomicU64::new(0));
        let control = test_control();
        let result = download_segmented(
            &client,
            &url,
            temp_path,
            total,
            prefix,
            None,
            None,
            &control,
            Arc::clone(&progress),
            limit,
            Arc::new(Semaphore::new(4)),
            4,
        )
        .await
        .unwrap();
        (result, progress)
    }

    #[tokio::test]
    async fn segmented_download_reassembles_exact_bytes() {
        let data = Arc::new(test_data(18 * 1024 * 1024 + 123));
        let (url, server, requests) = start_range_server(Arc::clone(&data)).await;
        let temp_path = temp_file_path("complete");

        let (result, progress) = run_test_download(url, &temp_path, data.len() as u64, 0).await;

        assert_eq!(result, SegmentedExit::Completed);
        assert_eq!(progress.load(Ordering::Relaxed), data.len() as u64);
        assert_eq!(tokio::fs::read(&temp_path).await.unwrap(), data.as_slice());
        assert!(!has_state(&temp_path).await);
        let layout = SegmentLayout::new(data.len() as u64);
        assert!(requests
            .lock()
            .unwrap()
            .iter()
            .any(|(start, end)| end - start + 1 > layout.chunk_size));

        server.abort();
        let _ = tokio::fs::remove_file(temp_path).await;
    }

    #[tokio::test]
    async fn segmented_download_skips_chunks_completed_in_state() {
        let data = Arc::new(test_data(18 * 1024 * 1024 + 123));
        let (url, server, requests) = start_range_server(Arc::clone(&data)).await;
        let temp_path = temp_file_path("resume");
        let total = data.len() as u64;
        let layout = SegmentLayout::new(total);
        let completed_chunks = 5;
        let completed_bytes: u64 = (0..completed_chunks)
            .map(|index| layout.chunk_len(index))
            .sum();

        {
            let file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(false)
                .open(&temp_path)
                .await
                .unwrap();
            file.set_len(total).await.unwrap();
            let mut file = BufWriter::new(file);
            file.write_all(&data[..completed_bytes as usize])
                .await
                .unwrap();
            file.flush().await.unwrap();
        }

        let mut state = SegmentState::fresh(layout, 0);
        for index in 0..completed_chunks {
            state.mark_completed(index, layout.chunk_len(index));
        }
        persist_state(&state_path_for(&temp_path), &state)
            .await
            .unwrap();

        let (result, progress) = run_test_download(url, &temp_path, total, 0).await;

        assert_eq!(result, SegmentedExit::Completed);
        assert_eq!(progress.load(Ordering::Relaxed), total);
        assert_eq!(tokio::fs::read(&temp_path).await.unwrap(), data.as_slice());
        assert!(requests
            .lock()
            .unwrap()
            .iter()
            .all(|(start, _)| *start >= completed_bytes));

        server.abort();
        let _ = tokio::fs::remove_file(temp_path).await;
    }

    #[test]
    fn request_batching_balances_latency_and_parallelism() {
        let layout = SegmentLayout {
            total_bytes: 128 * 1024 * 1024,
            chunk_size: 1024 * 1024,
            chunk_count: 128,
        };
        assert_eq!(request_chunk_count(layout, 1), 2);
        assert_eq!(request_chunk_count(layout, 32), 2);

        let small = SegmentLayout::new(8 * 1024 * 1024);
        assert_eq!(small.chunk_size, 256 * 1024);
        assert_eq!(request_chunk_count(small, 4), 4);

        let large_chunks = SegmentLayout {
            total_bytes: 1024 * 1024 * 1024,
            chunk_size: 8 * 1024 * 1024,
            chunk_count: 128,
        };
        assert_eq!(request_chunk_count(large_chunks, 32), 1);
    }

    #[tokio::test]
    async fn segmented_download_handles_fragmented_resume_state() {
        let data = Arc::new(test_data(18 * 1024 * 1024 + 123));
        let (url, server, _) = start_range_server(Arc::clone(&data)).await;
        let temp_path = temp_file_path("fragmented-resume");
        let total = data.len() as u64;
        let layout = SegmentLayout::new(total);

        {
            let file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(false)
                .open(&temp_path)
                .await
                .unwrap();
            file.set_len(total).await.unwrap();
            let mut file = BufWriter::new(file);
            let mut state = SegmentState::fresh(layout, 0);
            for index in (0..layout.chunk_count).step_by(2) {
                let (start, end) = layout.chunk_range(index);
                file.seek(std::io::SeekFrom::Start(start)).await.unwrap();
                file.write_all(&data[start as usize..=end as usize])
                    .await
                    .unwrap();
                state.mark_completed(index, layout.chunk_len(index));
            }
            file.flush().await.unwrap();
            persist_state(&state_path_for(&temp_path), &state)
                .await
                .unwrap();
        }

        let (result, progress) = run_test_download(url, &temp_path, total, 0).await;

        assert_eq!(result, SegmentedExit::Completed);
        assert_eq!(progress.load(Ordering::Relaxed), total);
        assert_eq!(tokio::fs::read(&temp_path).await.unwrap(), data.as_slice());
        assert!(!has_state(&temp_path).await);

        server.abort();
        let _ = tokio::fs::remove_file(temp_path).await;
    }

    #[tokio::test]
    async fn interrupted_segmented_download_resumes_without_corruption() {
        let data = Arc::new(test_data(18 * 1024 * 1024 + 123));
        let (url, server, _) =
            start_range_server_with_delay(Arc::clone(&data), Duration::from_millis(10)).await;
        let temp_path = temp_file_path("interrupt");
        let total = data.len() as u64;
        let client = Client::new();

        let control = test_control();
        let cancel_token = control.token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            cancel_token.cancel();
        });

        let first_progress = Arc::new(AtomicU64::new(0));
        let first = download_segmented(
            &client,
            &url,
            &temp_path,
            total,
            0,
            None,
            None,
            &control,
            first_progress,
            Arc::new(AtomicU64::new(0)),
            Arc::new(Semaphore::new(4)),
            4,
        )
        .await
        .unwrap();

        assert_eq!(first, SegmentedExit::Interrupted);
        assert!(has_state(&temp_path).await);

        let resumed_control = test_control();
        let resumed_progress = Arc::new(AtomicU64::new(0));
        let resumed = download_segmented(
            &client,
            &url,
            &temp_path,
            total,
            0,
            None,
            None,
            &resumed_control,
            Arc::clone(&resumed_progress),
            Arc::new(AtomicU64::new(0)),
            Arc::new(Semaphore::new(4)),
            4,
        )
        .await
        .unwrap();

        assert_eq!(resumed, SegmentedExit::Completed);
        assert_eq!(resumed_progress.load(Ordering::Relaxed), total);
        assert_eq!(tokio::fs::read(&temp_path).await.unwrap(), data.as_slice());
        assert!(!has_state(&temp_path).await);

        server.abort();
        let _ = tokio::fs::remove_file(temp_path).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    #[ignore = "manual empirical benchmark; run with --ignored --nocapture"]
    async fn benchmark_segmented_local_throughput() {
        for (label, request_latency) in [
            ("local", Duration::ZERO),
            ("25ms-latency", Duration::from_millis(25)),
        ] {
            for (workers, permits) in [(1, 1), (4, 4), (8, 8), (16, 16), (32, 32)] {
                let data = Arc::new(test_data(128 * 1024 * 1024));
                let (url, server, _) = start_range_server_with_timing(
                    Arc::clone(&data),
                    Duration::ZERO,
                    request_latency,
                )
                .await;
                let temp_path = temp_file_path("bench-throughput");
                let client = Client::new();
                let progress = Arc::new(AtomicU64::new(0));
                let control = test_control();
                let started = Instant::now();
                let result = download_segmented(
                    &client,
                    &url,
                    &temp_path,
                    data.len() as u64,
                    0,
                    None,
                    None,
                    &control,
                    progress,
                    Arc::new(AtomicU64::new(0)),
                    Arc::new(Semaphore::new(permits)),
                    workers,
                )
                .await
                .unwrap();
                let elapsed = started.elapsed();
                assert_eq!(result, SegmentedExit::Completed);
                println!(
                    "{label} workers={workers}/permits={permits}: {:.3}s, {:.1} MiB/s",
                    elapsed.as_secs_f64(),
                    data.len() as f64 / 1024.0 / 1024.0 / elapsed.as_secs_f64()
                );
                server.abort();
                let _ = tokio::fs::remove_file(temp_path).await;
            }
        }
    }
}
