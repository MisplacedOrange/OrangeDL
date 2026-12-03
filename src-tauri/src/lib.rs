// SPDX-FileCopyrightText: 2025 MisplacedOrange
// SPDX-License-Identifier: GPL-3.0-only

mod commands;
mod database;
mod downloader;
mod executor;
mod media_extractor;
mod models;
mod tray;

use downloader::DownloadManager;
use executor::DownloadExecutor;
use std::sync::Arc;
use tauri::Manager;

pub struct AppState {
    pub manager: Arc<DownloadManager>,
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.unminimize();
                let _ = window.show();
                let _ = window.set_focus();
            }
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_deep_link::init())
        .setup(|app| {
            let app_handle = app.handle().clone();
            let pool = tauri::async_runtime::block_on(database::connect(&app_handle))?;
            let proxy_url = tauri::async_runtime::block_on(database::get_proxy_url(&pool))
                .ok()
                .flatten();
            let manager = Arc::new(DownloadManager::new(
                app_handle.clone(),
                pool.clone(),
                proxy_url.as_deref(),
            ));
            let notify = manager.notify();
            let init_manager = Arc::clone(&manager);

            app.manage(AppState {
                manager: Arc::clone(&manager),
            });

            tauri::async_runtime::spawn(async move {
                if let Err(error) = init_manager.initialize().await {
                    eprintln!("OrangeDL startup cleanup failed: {error}");
                }
            });

            let update_manager = Arc::clone(&manager);
            let update_pool = pool.clone();
            let update_app = app_handle.clone();
            tauri::async_runtime::spawn(async move {
                use tauri_plugin_notification::NotificationExt;

                loop {
                    let enabled = update_manager
                        .app_settings()
                        .await
                        .map(|settings| {
                            settings.background_update_notifications
                                && settings.notifications_enabled
                        })
                        .unwrap_or(false);

                    if enabled {
                        if let Ok(result) = update_manager.check_for_updates().await {
                            if result.update_available {
                                if let Some(latest) = result.latest_version.as_deref() {
                                    let already_notified =
                                        database::get_notified_update_version(&update_pool)
                                            .await
                                            .ok()
                                            .flatten()
                                            .as_deref()
                                            == Some(latest);
                                    if !already_notified {
                                        let _ = update_app
                                            .notification()
                                            .builder()
                                            .title("OrangeDL update available")
                                            .body(format!(
                                                "Version {latest} is available (current {}).",
                                                result.current_version
                                            ))
                                            .show();
                                        let _ = database::set_notified_update_version(
                                            &update_pool,
                                            latest,
                                        )
                                        .await;
                                    }
                                }
                            }
                        }
                    }

                    tokio::time::sleep(std::time::Duration::from_secs(24 * 60 * 60)).await;
                }
            });

            let executor = DownloadExecutor::new(app_handle.clone(), pool, manager, notify);
            executor.start();

            // Handle orangedl:// deep links
            use tauri_plugin_deep_link::DeepLinkExt;
            let deep_link_app = app_handle.clone();
            app.deep_link().on_open_url(move |event| {
                use tauri::Emitter;
                for url in event.urls() {
                    let _ = deep_link_app.emit("deep-link-url", url.to_string());
                }
                if let Some(window) = deep_link_app.get_webview_window("main") {
                    let _ = window.unminimize();
                    let _ = window.show();
                    let _ = window.set_focus();
                }
            });

            if let Some(window) = app.get_webview_window("main") {
                let _ = window.show();
                let _ = window.set_focus();
            }

            if let Err(error) = tray::create_tray(app.handle()) {
                eprintln!("OrangeDL tray unavailable: {error}");
            }

            Ok(())
        })
        .on_window_event(|window, event| {
            if window.label() != "main" {
                return;
            }

            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let close_to_tray = window
                    .try_state::<AppState>()
                    .and_then(|state| {
                        tauri::async_runtime::block_on(state.manager.app_settings()).ok()
                    })
                    .map(|settings| settings.close_to_tray)
                    .unwrap_or(true);

                api.prevent_close();
                if close_to_tray {
                    let _ = window.hide();
                } else if let Some(state) = window.try_state::<AppState>() {
                    let app = window.app_handle().clone();
                    let manager = Arc::clone(&state.manager);
                    tauri::async_runtime::spawn(async move {
                        manager.graceful_shutdown().await;
                        app.exit(0);
                    });
                } else {
                    window.app_handle().exit(0);
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::start_download,
            commands::start_downloads,
            commands::pause_download,
            commands::pause_downloads,
            commands::resume_download,
            commands::resume_downloads,
            commands::prioritize_download,
            commands::cancel_download,
            commands::cancel_downloads,
            commands::list_downloads,
            commands::delete_download,
            commands::delete_downloads,
            commands::get_settings,
            commands::update_settings,
            commands::pause_all_downloads,
            commands::resume_all_downloads,
            commands::retry_failed_downloads,
            commands::clear_completed_downloads,
            commands::clear_cancelled_downloads,
            commands::clear_failed_downloads,
            commands::update_download_options,
            commands::preflight_check,
            commands::open_file,
            commands::reveal_in_explorer,
            commands::verify_download_checksum,
            commands::move_download,
            commands::rename_download,
            commands::check_for_updates,
            commands::cleanup_history,
            commands::pick_directory,
            commands::check_ytdlp,
            commands::fetch_video_info,
            commands::start_video_download,
            commands::download_ytdlp,
        ])
        .run(tauri::generate_context!())
        .expect("error while running OrangeDL");
}
