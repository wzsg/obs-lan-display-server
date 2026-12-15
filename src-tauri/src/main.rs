#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod server;
mod updater;

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

use mdns_sd::ServiceDaemon;
use serde::Serialize;
use tauri::{
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Manager, State, WindowEvent,
};
use tauri_plugin_autostart::ManagerExt as AutostartExt;
use tokio::sync::RwLock;

use crate::{
    server::{ServerInfoResponse, StreamingState, DEFAULT_PORT},
    updater::{AppUpdater, UpdateStatus},
};

struct ManagedBackend {
    streaming: RwLock<Option<Arc<StreamingState>>>,
    startup_error: RwLock<Option<String>>,
    _mdns_guard: RwLock<Option<ServiceDaemon>>,
    updater: Arc<AppUpdater>,
    close_to_tray: AtomicBool,
}

#[derive(Serialize)]
struct DashboardPayload {
    info: Option<ServerInfoResponse>,
    startup_error: Option<String>,
    update_status: UpdateStatus,
    autostart_enabled: bool,
    close_to_tray: bool,
}

#[tauri::command]
async fn get_dashboard_state(
    app: AppHandle,
    backend: State<'_, Arc<ManagedBackend>>,
) -> Result<DashboardPayload, String> {
    let streaming_opt = backend.streaming.read().await.clone();
    let info = match streaming_opt {
        Some(s) => Some(s.snapshot().await),
        None => None,
    };
    let startup_error = backend.startup_error.read().await.clone();
    let update_status = backend.updater.status().await;
    let autostart_enabled = app.autolaunch().is_enabled().unwrap_or(false);
    let close_to_tray = backend.close_to_tray.load(Ordering::Relaxed);

    Ok(DashboardPayload {
        info,
        startup_error,
        update_status,
        autostart_enabled,
        close_to_tray,
    })
}

#[tauri::command]
async fn set_autostart_enabled(app: AppHandle, enabled: bool) -> Result<bool, String> {
    let manager = app.autolaunch();
    if enabled {
        manager.enable().map_err(|e| e.to_string())?;
    } else {
        manager.disable().map_err(|e| e.to_string())?;
    }
    manager.is_enabled().map_err(|e| e.to_string())
}

#[tauri::command]
async fn set_close_to_tray(
    backend: State<'_, Arc<ManagedBackend>>,
    enabled: bool,
) -> Result<bool, String> {
    backend.close_to_tray.store(enabled, Ordering::Relaxed);
    Ok(enabled)
}

#[tauri::command]
async fn check_for_update(backend: State<'_, Arc<ManagedBackend>>) -> Result<(), String> {
    let updater = Arc::clone(&backend.updater);
    tauri::async_runtime::spawn(async move {
        let _ = updater.check_and_stage().await;
    });
    Ok(())
}

#[tauri::command]
async fn install_ready_update(backend: State<'_, Arc<ManagedBackend>>) -> Result<String, String> {
    backend
        .updater
        .apply_staged_update()
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn disconnect_viewer_session(
    backend: State<'_, Arc<ManagedBackend>>,
    id: String,
) -> Result<bool, String> {
    let streaming_opt = backend.streaming.read().await.clone();
    if let Some(s) = streaming_opt {
        Ok(s.disconnect_viewer(&id).await)
    } else {
        Ok(false)
    }
}

#[tauri::command]
fn open_browser_url(url: String) -> Result<(), String> {
    open::that(url).map_err(|e| e.to_string())
}

#[tauri::command]
fn hide_window_to_tray(app: AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.hide();
    }
}

#[tauri::command]
fn quit_application(app: AppHandle) {
    app.exit(0);
}

fn show_main_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

fn setup_system_tray(app: &AppHandle) -> tauri::Result<()> {
    let show_item = MenuItem::with_id(app, "show", "显示主控制台", true, None::<&str>)?;
    let preview_item = MenuItem::with_id(app, "preview", "浏览器打开本地预览", true, None::<&str>)?;
    let quit_item = MenuItem::with_id(app, "quit", "彻底退出服务", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show_item, &preview_item, &quit_item])?;

    let mut builder = TrayIconBuilder::new()
        .menu(&menu)
        .show_menu_on_left_click(false)
        .tooltip("OBS 局域网低延迟副屏服务端")
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show" => show_main_window(app),
            "preview" => {
                let _ = open::that(format!("http://127.0.0.1:{}/", DEFAULT_PORT));
            }
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main_window(tray.app_handle());
            }
        });

    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }

    builder.build(app)?;
    Ok(())
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "obs_lan_server=info".into()),
        )
        .init();

    let port: u16 = std::env::var("OBS_SERVER_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_PORT);

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_main_window(app);
        }))
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(move |app| {
            let handle = app.handle().clone();
            setup_system_tray(&handle)?;

            let updater = AppUpdater::new(handle.clone());
            updater.spawn_background_loop();

            let backend = Arc::new(ManagedBackend {
                streaming: RwLock::new(None),
                startup_error: RwLock::new(None),
                _mdns_guard: RwLock::new(None),
                updater: Arc::clone(&updater),
                close_to_tray: AtomicBool::new(true),
            });

            app.manage(Arc::clone(&backend));

            let backend_boot = Arc::clone(&backend);
            let updater_boot = Arc::clone(&updater);
            tauri::async_runtime::spawn(async move {
                match server::start_streaming_server(port, updater_boot).await {
                    Ok((streaming_state, mdns_guard)) => {
                        *backend_boot.streaming.write().await = Some(streaming_state);
                        *backend_boot._mdns_guard.write().await = mdns_guard;
                    }
                    Err(e) => {
                        *backend_boot.startup_error.write().await = Some(e.to_string());
                    }
                }
            });

            Ok(())
        })
        .on_window_event(|window, event| {
            if window.label() == "main" {
                if let WindowEvent::CloseRequested { api, .. } = event {
                    let backend = window.state::<Arc<ManagedBackend>>();
                    if backend.close_to_tray.load(Ordering::Relaxed) {
                        api.prevent_close();
                        let _ = window.hide();
                    }
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_dashboard_state,
            set_autostart_enabled,
            set_close_to_tray,
            check_for_update,
            install_ready_update,
            disconnect_viewer_session,
            open_browser_url,
            hide_window_to_tray,
            quit_application,
        ])
        .run(tauri::generate_context!())
        .expect("error while running OBS LAN Display Tauri application");
}
