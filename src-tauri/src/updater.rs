use std::{sync::Arc, time::Duration};

use anyhow::{anyhow, bail, Result};
use serde::Serialize;
use tauri::AppHandle;
use tauri_plugin_updater::{Update, UpdaterExt};
use tokio::sync::{Mutex, RwLock};
use tracing::{info, warn};

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const PROTOCOL_VERSION: u32 = 1;

const CHECK_INTERVAL: Duration = Duration::from_secs(30 * 60);

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum UpdateStatus {
    Idle,
    Checking,
    Downloading {
        version: String,
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
    },
    Ready {
        version: String,
        notes: String,
    },
    UpToDate,
    Applying {
        version: String,
    },
    Error {
        message: String,
    },
}

struct StagedPayload {
    update: Update,
    bytes: Vec<u8>,
}

pub struct AppUpdater {
    app_handle: AppHandle,
    status: RwLock<UpdateStatus>,
    staged: Mutex<Option<StagedPayload>>,
}

impl AppUpdater {
    pub fn new(app_handle: AppHandle) -> Arc<Self> {
        Arc::new(Self {
            app_handle,
            status: RwLock::new(UpdateStatus::Idle),
            staged: Mutex::new(None),
        })
    }

    pub async fn status(&self) -> UpdateStatus {
        self.status.read().await.clone()
    }

    pub async fn ready_version(&self) -> Option<String> {
        match &*self.status.read().await {
            UpdateStatus::Ready { version, .. } => Some(version.clone()),
            _ => None,
        }
    }

    pub fn spawn_background_loop(self: &Arc<Self>) {
        let updater = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(Duration::from_secs(4)).await;
            loop {
                if let Err(e) = updater.check_and_stage().await {
                    warn!("Background Tauri update check skipped/failed: {}", e);
                }
                tokio::time::sleep(CHECK_INTERVAL).await;
            }
        });
    }

    pub async fn check_and_stage(self: &Arc<Self>) -> Result<()> {
        {
            let guard = self.status.read().await;
            if matches!(
                *guard,
                UpdateStatus::Downloading { .. }
                    | UpdateStatus::Ready { .. }
                    | UpdateStatus::Applying { .. }
            ) {
                return Ok(());
            }
        }

        *self.status.write().await = UpdateStatus::Checking;

        let tauri_updater = self
            .app_handle
            .updater()
            .map_err(|e| anyhow!("Updater init error: {}", e))?;

        let maybe_update = match tauri_updater.check().await {
            Ok(u) => u,
            Err(e) => {
                // e.g. offline or release without Tauri latest.json yet
                warn!("Updater check notice: {}", e);
                *self.status.write().await = UpdateStatus::UpToDate;
                return Ok(());
            }
        };

        let Some(update) = maybe_update else {
            *self.status.write().await = UpdateStatus::UpToDate;
            return Ok(());
        };

        let version = update.version.clone();
        let notes = update.body.clone().unwrap_or_default();
        info!(
            "Found new Tauri desktop release v{} (current v{}), downloading silently...",
            version, CURRENT_VERSION
        );

        *self.status.write().await = UpdateStatus::Downloading {
            version: version.clone(),
            downloaded_bytes: 0,
            total_bytes: None,
        };

        let self_for_cb = Arc::clone(self);
        let ver_for_cb = version.clone();
        let mut accumulated: u64 = 0;
        let mut last_reported: u64 = 0;

        let download_res = update
            .download(
                move |chunk_len, total_len| {
                    accumulated += chunk_len as u64;
                    if accumulated - last_reported >= 256 * 1024 {
                        last_reported = accumulated;
                        let st = UpdateStatus::Downloading {
                            version: ver_for_cb.clone(),
                            downloaded_bytes: accumulated,
                            total_bytes: total_len,
                        };
                        if let Ok(mut w) = self_for_cb.status.try_write() {
                            *w = st;
                        }
                    }
                },
                || {},
            )
            .await;

        let bytes = match download_res {
            Ok(b) => b,
            Err(e) => {
                let msg = format!("下载或签名校验失败: {}", e);
                *self.status.write().await = UpdateStatus::Error {
                    message: msg.clone(),
                };
                bail!(msg);
            }
        };

        *self.staged.lock().await = Some(StagedPayload { update, bytes });
        *self.status.write().await = UpdateStatus::Ready {
            version: version.clone(),
            notes,
        };
        info!(
            "Desktop update v{} silently downloaded and verified!",
            version
        );
        Ok(())
    }

    pub async fn apply_staged_update(&self) -> Result<String> {
        let Some(payload) = self.staged.lock().await.take() else {
            bail!("当前没有已下载就绪的更新包");
        };

        let version = payload.update.version.clone();
        *self.status.write().await = UpdateStatus::Applying {
            version: version.clone(),
        };

        let app_handle = self.app_handle.clone();
        // Run install slightly delayed on a blocking thread so HTTP/IPC callers receive their OK response first
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(250)).await;
            let install_res =
                tokio::task::spawn_blocking(move || payload.update.install(payload.bytes)).await;

            match install_res {
                Ok(Ok(())) => {
                    // On Windows NSIS, install() automatically exits & runs the installer;
                    // on macOS/Linux, restart the newly replaced bundle explicitly.
                    app_handle.restart();
                }
                Ok(Err(e)) => warn!("Failed to install update: {}", e),
                Err(e) => warn!("Join error installing update: {}", e),
            }
        });

        Ok(version)
    }
}
