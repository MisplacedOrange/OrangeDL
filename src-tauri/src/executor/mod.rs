// SPDX-FileCopyrightText: 2025 MisplacedOrange
// SPDX-License-Identifier: GPL-3.0-only

use crate::database;
use crate::downloader::DownloadManager;
use crate::models::ExecutorSummary;
use chrono::Timelike;
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::AppHandle;
use tokio::sync::Notify;

const MAX_DOWNLOADS_PER_HOST: usize = 2;

pub struct DownloadExecutor {
    app: AppHandle,
    pool: SqlitePool,
    manager: Arc<DownloadManager>,
    notify: Arc<Notify>,
    last_tooltip: Mutex<Option<String>>,
}

impl DownloadExecutor {
    pub fn new(
        app: AppHandle,
        pool: SqlitePool,
        manager: Arc<DownloadManager>,
        notify: Arc<Notify>,
    ) -> Self {
        Self {
            app,
            pool,
            manager,
            notify,
            last_tooltip: Mutex::new(None),
        }
    }

    pub fn start(self) {
        tauri::async_runtime::spawn(async move {
            self.run().await;
        });
    }

    async fn run(self) {
        loop {
            let busy = self.tick().await;

            if busy {
                tokio::select! {
                    _ = self.notify.notified() => {}
                    _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                }
            } else {
                self.notify.notified().await;
            }
        }
    }

    async fn tick(&self) -> bool {
        if let Ok(Some((start, end))) = database::download_schedule_window(&self.pool).await {
            let now = chrono::Local::now();
            let minute = now.hour() * 60 + now.minute();
            let inside = if start <= end {
                minute >= start && minute < end
            } else {
                minute >= start || minute < end
            };
            if !inside {
                return self.emit_summary().await;
            }
        }

        let max_concurrent = self.manager.max_concurrent_downloads() as usize;

        let active_count = self.manager.active_count();

        if active_count < max_concurrent {
            let slots = (max_concurrent - active_count) as u32;
            let scan_limit = (slots.saturating_mul(4)).clamp(slots, 128);
            match database::get_next_queued_id_urls(&self.pool, scan_limit).await {
                Ok(queued) => {
                    let active_urls = database::get_downloading_urls(&self.pool)
                        .await
                        .unwrap_or_default();
                    for id in select_spawnable(queued, &active_urls, slots as usize) {
                        self.manager.spawn_queued_download(id);
                    }
                }
                Err(e) => eprintln!("OrangeDL executor queue error: {e}"),
            }
        }

        self.emit_summary().await
    }

    async fn emit_summary(&self) -> bool {
        match database::get_executor_summary(&self.pool).await {
            Ok(summary) => {
                let busy = summary.active > 0 || summary.queued > 0;
                let tooltip = build_tray_tooltip(&summary);
                let tooltip_changed = self
                    .last_tooltip
                    .lock()
                    .map(|mut last| {
                        if last.as_deref() == Some(tooltip.as_str()) {
                            false
                        } else {
                            *last = Some(tooltip.clone());
                            true
                        }
                    })
                    .unwrap_or(true);
                if tooltip_changed {
                    if let Some(tray) = self.app.tray_by_id("main") {
                        let _ = tray.set_tooltip(Some(tooltip.as_str()));
                    }
                }
                busy
            }
            Err(e) => {
                eprintln!("OrangeDL executor summary error: {e}");
                true
            }
        }
    }
}

fn select_spawnable(
    queued: Vec<(String, String)>,
    active_urls: &[String],
    slots: usize,
) -> Vec<String> {
    let mut host_counts = HashMap::new();
    for url in active_urls {
        if let Some(host) = queue_host_key(url) {
            *host_counts.entry(host).or_insert(0_usize) += 1;
        }
    }

    let mut selected = Vec::new();
    for (id, url) in queued {
        if selected.len() >= slots {
            break;
        }
        let Some(host) = queue_host_key(&url) else {
            selected.push(id);
            continue;
        };
        let count = host_counts.entry(host).or_insert(0);
        if *count < MAX_DOWNLOADS_PER_HOST {
            *count += 1;
            selected.push(id);
        }
    }
    selected
}

fn queue_host_key(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    Some(format!(
        "{}://{}:{}",
        parsed.scheme(),
        parsed.host_str()?,
        parsed.port_or_known_default().unwrap_or_default()
    ))
}

fn build_tray_tooltip(summary: &ExecutorSummary) -> String {
    if summary.active == 0 && summary.queued == 0 {
        return "OrangeDL".to_string();
    }
    let speed = format_speed_bps(summary.total_speed_bps);
    let mut tooltip = String::with_capacity(64);
    tooltip.push_str("OrangeDL \u{2014} ");
    if summary.active > 0 {
        tooltip.push_str(&summary.active.to_string());
        tooltip.push_str(" active");
    }
    if summary.queued > 0 {
        if summary.active > 0 {
            tooltip.push_str(", ");
        }
        tooltip.push_str(&summary.queued.to_string());
        tooltip.push_str(" pending");
    }
    tooltip.push_str(" \u{2014} ");
    tooltip.push_str(&speed);
    tooltip
}

fn format_speed_bps(bps: f64) -> String {
    if bps < 1024.0 {
        format!("{:.0} B/s", bps)
    } else if bps < 1_048_576.0 {
        format!("{:.1} KB/s", bps / 1024.0)
    } else {
        format!("{:.1} MB/s", bps / 1_048_576.0)
    }
}

#[cfg(test)]
mod tests {
    use super::select_spawnable;

    #[test]
    fn spawn_selection_skips_saturated_hosts_without_losing_priority_order() {
        let queued = vec![
            ("a1".to_owned(), "https://a.example/1".to_owned()),
            ("a2".to_owned(), "https://a.example/2".to_owned()),
            ("a3".to_owned(), "https://a.example/3".to_owned()),
            ("b1".to_owned(), "https://b.example/1".to_owned()),
        ];

        assert_eq!(select_spawnable(queued, &[], 3), ["a1", "a2", "b1"]);
    }

    #[test]
    fn spawn_selection_counts_active_downloads_toward_host_cap() {
        let queued = vec![
            ("a1".to_owned(), "https://a.example/1".to_owned()),
            ("b1".to_owned(), "https://b.example/1".to_owned()),
        ];
        let active = vec![
            "https://a.example/active-1".to_owned(),
            "https://a.example/active-2".to_owned(),
        ];

        assert_eq!(select_spawnable(queued, &active, 2), ["b1"]);
    }
}
