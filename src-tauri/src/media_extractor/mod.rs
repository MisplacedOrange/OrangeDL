// SPDX-FileCopyrightText: 2025 MisplacedOrange
// SPDX-License-Identifier: GPL-3.0-only

use futures_util::StreamExt;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;
use tauri::{AppHandle, Manager};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufWriter};
use tokio_util::sync::CancellationToken;

pub type Result<T> = std::result::Result<T, MediaError>;

#[derive(Debug, thiserror::Error)]
pub enum MediaError {
    #[error("yt-dlp failed: {0}")]
    Process(String),
    #[error("could not parse video info: {0}")]
    Parse(String),
    #[error("network error: {0}")]
    Network(#[from] reqwest::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    App(String),
    #[error("cancelled")]
    Cancelled,
}

impl serde::Serialize for MediaError {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct YtDlpStatus {
    pub found: bool,
    pub path: Option<String>,
    pub version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoInfo {
    pub title: String,
    pub thumbnail_url: Option<String>,
    pub duration_secs: Option<u64>,
    pub uploader: Option<String>,
    pub webpage_url: String,
    pub extractor: String,
}

#[derive(Clone, Copy)]
pub struct YtDlpProgress {
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub speed_bps: f64,
}

fn ytdlp_exe() -> &'static str {
    if cfg!(windows) {
        "yt-dlp.exe"
    } else {
        "yt-dlp"
    }
}

pub fn find_ytdlp(app: &AppHandle) -> Option<PathBuf> {
    if let Ok(data_dir) = app.path().app_data_dir() {
        let candidate = data_dir.join("ytdlp").join(ytdlp_exe());
        if candidate.exists() {
            return Some(candidate);
        }
    }
    find_in_path(ytdlp_exe())
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.exists() {
            return Some(candidate);
        }
    }
    None
}

type VersionCacheKey = (Option<SystemTime>, u64);

fn ytdlp_version_cache() -> &'static Mutex<HashMap<PathBuf, (VersionCacheKey, String)>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, (VersionCacheKey, String)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub async fn check_ytdlp(app: &AppHandle) -> YtDlpStatus {
    let Some(exe) = find_ytdlp(app) else {
        return YtDlpStatus {
            found: false,
            path: None,
            version: None,
        };
    };

    let metadata = tokio::fs::metadata(&exe).await.ok();
    let cache_key = metadata.as_ref().map_or((None, 0), |metadata| {
        (metadata.modified().ok(), metadata.len())
    });

    let cached = ytdlp_version_cache()
        .lock()
        .ok()
        .and_then(|cache| cache.get(&exe).cloned())
        .and_then(|(key, version)| (key == cache_key).then_some(version));

    let version = match cached {
        Some(version) => Some(version),
        None => {
            let probed = tokio::process::Command::new(&exe)
                .arg("--version")
                .output()
                .await
                .ok()
                .and_then(|output| String::from_utf8(output.stdout).ok())
                .map(|version| version.trim().to_owned());

            if let Some(version) = &probed {
                if let Ok(mut cache) = ytdlp_version_cache().lock() {
                    cache.insert(exe.clone(), (cache_key, version.clone()));
                }
            }
            probed
        }
    };

    YtDlpStatus {
        found: true,
        path: Some(exe.to_string_lossy().to_string()),
        version,
    }
}

pub async fn fetch_video_info(url: &str, ytdlp_path: &Path) -> Result<VideoInfo> {
    // `--print` still performs the same extraction as `--dump-json`, but it
    // serializes only the fields the UI displays instead of every format,
    // thumbnail variant, subtitle track, and internal extractor value. Keeping
    // each JSON-encoded value on one line also makes embedded newlines safe.
    let output = tokio::process::Command::new(ytdlp_path)
        .args([
            "--no-playlist",
            "--no-warnings",
            "--print",
            "%(title)j",
            "--print",
            "%(thumbnail)j",
            "--print",
            "%(duration)s",
            "--print",
            "%(uploader)j",
            "--print",
            "%(channel)j",
            "--print",
            "%(creator)j",
            "--print",
            "%(webpage_url)j",
            "--print",
            "%(extractor_key)j",
            "--",
            url,
        ])
        .output()
        .await
        .map_err(|e| MediaError::Process(e.to_string()))?;

    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        let msg = err
            .lines()
            .rfind(|l| !l.trim().is_empty())
            .unwrap_or("yt-dlp failed")
            .to_owned();
        return Err(MediaError::Process(msg));
    }

    parse_printed_video_info(&String::from_utf8_lossy(&output.stdout), url)
}

fn parse_printed_video_info(output: &str, original_url: &str) -> Result<VideoInfo> {
    let mut lines = output.lines().filter(|line| !line.trim().is_empty());
    let mut next_line = || lines.next();
    let values: Vec<&str> = (0..8).filter_map(|_| next_line()).collect();
    if values.len() < 8 {
        return Err(MediaError::Parse("incomplete video metadata output".into()));
    }

    let json_string = |line: &str| serde_json::from_str::<String>(line).ok();
    let title = json_string(values[0]).unwrap_or_else(|| "Video".to_owned());
    let thumbnail_url = json_string(values[1]);
    let duration_secs = values[2]
        .parse::<f64>()
        .ok()
        .map(|duration| duration as u64);
    let uploader = json_string(values[3])
        .or_else(|| json_string(values[4]))
        .or_else(|| json_string(values[5]));
    let webpage_url = json_string(values[6]).unwrap_or_else(|| original_url.to_owned());
    let extractor = json_string(values[7]).unwrap_or_else(|| "unknown".to_owned());

    Ok(VideoInfo {
        title,
        thumbnail_url,
        duration_secs,
        uploader,
        webpage_url,
        extractor,
    })
}

pub async fn download_ytdlp_binary(app: &AppHandle, client: &Client) -> Result<PathBuf> {
    let data_dir = app
        .path()
        .app_data_dir()
        .map_err(|e| MediaError::App(e.to_string()))?;
    let ytdlp_dir = data_dir.join("ytdlp");
    tokio::fs::create_dir_all(&ytdlp_dir).await?;

    let exe_path = ytdlp_dir.join(ytdlp_exe());

    let asset_name = if cfg!(windows) {
        "yt-dlp.exe"
    } else if cfg!(target_os = "macos") {
        "yt-dlp_macos"
    } else {
        "yt-dlp"
    };
    let url = format!("https://github.com/yt-dlp/yt-dlp/releases/latest/download/{asset_name}");

    let checksum_request = fetch_expected_sha256(client, asset_name);
    let installer_request = client
        .get(&url)
        .header("User-Agent", "OrangeDL yt-dlp-installer")
        .send();
    let (expected, response) = tokio::join!(checksum_request, installer_request);

    let expected = expected.ok_or_else(|| {
        MediaError::App(
            "could not verify yt-dlp checksum — SHA2-256SUMS file unavailable".to_owned(),
        )
    })?;
    let response = response?.error_for_status()?;

    // Write to a temp path and rename so an interrupted download can never
    // leave a truncated binary at the final location. Stream and hash in one
    // pass rather than buffering the whole installer in memory.
    let temp_path = ytdlp_dir.join(format!("{asset_name}.download"));
    let actual_result: Result<String> = async {
        let file = tokio::fs::File::create(&temp_path).await?;
        let mut file = BufWriter::with_capacity(256 * 1024, file);
        let mut hasher = Sha256::new();
        let mut stream = response.bytes_stream();

        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            hasher.update(&chunk);
            file.write_all(&chunk).await?;
        }
        file.flush().await?;

        Ok::<String, MediaError>(hex::encode(hasher.finalize()))
    }
    .await;

    let actual = match actual_result {
        Ok(actual) => actual,
        Err(error) => {
            let _ = tokio::fs::remove_file(&temp_path).await;
            return Err(error);
        }
    };

    if actual != expected {
        let _ = tokio::fs::remove_file(&temp_path).await;
        return Err(MediaError::App(format!(
            "yt-dlp download failed checksum verification (expected {expected}, got {actual})"
        )));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = tokio::fs::metadata(&temp_path).await?;
        let mut perms = meta.permissions();
        perms.set_mode(0o755);
        tokio::fs::set_permissions(&temp_path, perms).await?;
    }

    tokio::fs::rename(&temp_path, &exe_path).await?;

    Ok(exe_path)
}

/// Look up the asset's hash in the SHA2-256SUMS file yt-dlp publishes with
/// each release. `None` when the sums file can't be fetched or parsed; a
/// fetched file that lacks the asset still yields `None`.
async fn fetch_expected_sha256(client: &Client, asset_name: &str) -> Option<String> {
    let sums = client
        .get("https://github.com/yt-dlp/yt-dlp/releases/latest/download/SHA2-256SUMS")
        .header("User-Agent", "OrangeDL yt-dlp-installer")
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .text()
        .await
        .ok()?;

    parse_sha256_sums(&sums, asset_name)
}

fn parse_sha256_sums(sums: &str, asset_name: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let hash = parts.next()?;
        let name = parts.next()?;
        (name == asset_name
            && hash.len() == 64
            && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| hash.to_ascii_lowercase())
    })
}

/// Map a quality label to a yt-dlp format selector string.
pub fn format_selector(quality: &str) -> &'static str {
    match quality {
        "4k" => "bestvideo[height<=2160]+bestaudio/best[height<=2160]/best",
        "1080p" => "bestvideo[height<=1080]+bestaudio/best[height<=1080]/best",
        "720p" => "bestvideo[height<=720]+bestaudio/best[height<=720]/best",
        "480p" => "bestvideo[height<=480]+bestaudio/best[height<=480]/best",
        "360p" => "bestvideo[height<=360]+bestaudio/best[height<=360]/best",
        "audio" => "bestaudio[ext=m4a]/bestaudio[ext=opus]/bestaudio",
        _ => "bestvideo[height<=1080]+bestaudio/best[height<=1080]/best",
    }
}

fn parse_progress(line: &str) -> Option<YtDlpProgress> {
    // Lines from our custom progress template:
    // "ODLPROG:<downloaded>:<total>:<speed>"
    let rest = line.strip_prefix("ODLPROG:")?;
    let mut parts = rest.splitn(4, ':');
    let dl_str = parts.next()?;
    let tot_str = parts.next()?;
    let spd_str = parts.next().unwrap_or("0");

    let downloaded_bytes = dl_str.parse::<u64>().ok()?;
    let total_bytes = tot_str.parse::<u64>().ok().filter(|&v| v > 0);
    let speed_bps = spd_str.parse::<f64>().unwrap_or(0.0).max(0.0);

    Some(YtDlpProgress {
        downloaded_bytes,
        total_bytes,
        speed_bps,
    })
}

/// Run yt-dlp for the given URL and quality, writing output into `temp_dir`.
/// Returns the path of the completed output file, or an error string.
#[allow(clippy::too_many_arguments)]
pub async fn run_ytdlp(
    url: &str,
    quality: &str,
    temp_dir: &Path,
    ytdlp_path: &Path,
    token: &CancellationToken,
    limit_bps: Option<u64>,
    concurrent_fragments: usize,
    mut on_progress: impl FnMut(YtDlpProgress) + Send,
) -> Result<PathBuf> {
    tokio::fs::create_dir_all(temp_dir).await?;

    let selector = format_selector(quality);
    let output_template = temp_dir
        .join("%(title)s.%(ext)s")
        .to_string_lossy()
        .to_string();
    let progress_template =
        "ODLPROG:%(progress.downloaded_bytes)s:%(progress.total_bytes)s:%(progress.speed)s";
    let concurrent_fragments = concurrent_fragments.clamp(1, 64).to_string();

    let mut args = vec![
        "-f".to_owned(),
        selector.to_owned(),
        "-o".to_owned(),
        output_template,
        "--no-playlist".to_owned(),
        "--no-warnings".to_owned(),
        "--newline".to_owned(),
        "--concurrent-fragments".to_owned(),
        concurrent_fragments,
        "--progress-template".to_owned(),
        progress_template.to_owned(),
        "--continue".to_owned(),
    ];
    if let Some(limit) = limit_bps.filter(|value| *value > 0) {
        args.push("--limit-rate".to_owned());
        args.push(limit.to_string());
    }
    args.push("--".to_owned());
    args.push(url.to_owned());

    let mut child = tokio::process::Command::new(ytdlp_path)
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| MediaError::Process(e.to_string()))?;

    let stderr = child.stderr.take().unwrap();
    let mut lines = tokio::io::BufReader::new(stderr).lines();
    let mut last_error = String::new();

    loop {
        tokio::select! {
            _ = token.cancelled() => {
                let _ = child.kill().await;
                return Err(MediaError::Cancelled);
            }
            line = lines.next_line() => {
                match line {
                    Ok(Some(l)) => {
                        if let Some(prog) = parse_progress(&l) {
                            on_progress(prog);
                        } else if !l.trim().is_empty() && !l.starts_with("[download]") {
                            last_error = l;
                        }
                    }
                    Ok(None) => break,
                    Err(_) => break,
                }
            }
        }
    }

    let exit = child
        .wait()
        .await
        .map_err(|e| MediaError::Process(e.to_string()))?;

    if !exit.success() {
        let msg = if last_error.is_empty() {
            "yt-dlp exited with an error".to_owned()
        } else {
            last_error
        };
        return Err(MediaError::Process(msg));
    }

    // Find the output file in temp_dir
    let mut read_dir = tokio::fs::read_dir(temp_dir).await?;
    let mut output_file: Option<PathBuf> = None;
    while let Ok(Some(entry)) = read_dir.next_entry().await {
        let path = entry.path();
        if path.is_file() {
            output_file = Some(path);
            break;
        }
    }

    output_file.ok_or_else(|| MediaError::Process("yt-dlp produced no output file".into()))
}

/// Find a unique path in `dir` for a file named `file_name`, appending " (N)" as needed.
pub async fn unique_in_dir(dir: &Path, file_name: &str) -> std::io::Result<PathBuf> {
    let first = dir.join(file_name);
    if !tokio::fs::try_exists(&first).await? {
        return Ok(first);
    }

    let (stem, ext) = match file_name.rfind('.') {
        Some(i) if i > 0 => (&file_name[..i], &file_name[i..]),
        _ => (file_name, ""),
    };

    for n in 1..10_000 {
        let candidate = dir.join(format!("{stem} ({n}){ext}"));
        if !tokio::fs::try_exists(&candidate).await? {
            return Ok(candidate);
        }
    }

    Ok(dir.join(file_name)) // fallback: overwrite
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "9f2b7c1d8a3e5f60912b7c1d8a3e5f60912b7c1d8a3e5f60912b7c1d8a3e5f60";

    #[test]
    fn sha256_sums_finds_matching_asset() {
        let sums = format!("{}  yt-dlp\n{HASH}  yt-dlp.exe\n", "0".repeat(64));
        assert_eq!(
            parse_sha256_sums(&sums, "yt-dlp.exe"),
            Some(HASH.to_owned())
        );
    }

    #[test]
    fn sha256_sums_lowercases_hash() {
        let sums = format!("{}  yt-dlp.exe", HASH.to_ascii_uppercase());
        assert_eq!(
            parse_sha256_sums(&sums, "yt-dlp.exe"),
            Some(HASH.to_owned())
        );
    }

    #[test]
    fn sha256_sums_rejects_missing_or_malformed_entries() {
        assert_eq!(parse_sha256_sums("", "yt-dlp.exe"), None);
        let sums = format!("{HASH}  yt-dlp_macos");
        assert_eq!(parse_sha256_sums(&sums, "yt-dlp.exe"), None);
        assert_eq!(parse_sha256_sums("abc123  yt-dlp.exe", "yt-dlp.exe"), None);
        let not_hex = format!("{}  yt-dlp.exe", "z".repeat(64));
        assert_eq!(parse_sha256_sums(&not_hex, "yt-dlp.exe"), None);
    }

    #[test]
    fn printed_video_info_parses_json_encoded_lines() {
        let output = concat!(
            "\"A title with \\\"quotes\\\" and \\n a newline\"\n",
            "\"https://example.com/thumb.jpg\"\n",
            "89.5\n",
            "NA\n",
            "\"Channel Name\"\n",
            "NA\n",
            "\"https://example.com/watch\"\n",
            "\"ExampleExtractor\"\n",
        );
        let info = parse_printed_video_info(output, "https://fallback.example/").expect("metadata");
        assert_eq!(info.title, "A title with \"quotes\" and \n a newline");
        assert_eq!(
            info.thumbnail_url.as_deref(),
            Some("https://example.com/thumb.jpg")
        );
        assert_eq!(info.duration_secs, Some(89));
        assert_eq!(info.uploader.as_deref(), Some("Channel Name"));
        assert_eq!(info.webpage_url, "https://example.com/watch");
        assert_eq!(info.extractor, "ExampleExtractor");
    }

    #[test]
    fn printed_video_info_uses_fallbacks_for_missing_values() {
        let output = "NA\nNA\nNA\nNA\nNA\nNA\nNA\nNA\n";
        let info = parse_printed_video_info(output, "https://fallback.example/").expect("metadata");
        assert_eq!(info.title, "Video");
        assert_eq!(info.thumbnail_url, None);
        assert_eq!(info.duration_secs, None);
        assert_eq!(info.uploader, None);
        assert_eq!(info.webpage_url, "https://fallback.example/");
        assert_eq!(info.extractor, "unknown");
    }

    #[test]
    fn progress_line_parses_template_output() {
        let prog = parse_progress("ODLPROG:1024:4096:512.5").expect("should parse");
        assert_eq!(prog.downloaded_bytes, 1024);
        assert_eq!(prog.total_bytes, Some(4096));
        assert_eq!(prog.speed_bps, 512.5);
    }

    #[test]
    fn progress_line_ignores_other_output() {
        assert!(parse_progress("[download] 42% of ~10MB").is_none());
    }
}
