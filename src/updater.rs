use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{anyhow, bail, Context, Result};
use futures_util::StreamExt;
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::{
    io::AsyncWriteExt,
    sync::{Notify, RwLock},
};
use tracing::{info, warn};

pub const CURRENT_VERSION: &str = match option_env!("APP_VERSION") {
    Some(v) => v,
    None => env!("CARGO_PKG_VERSION"),
};

pub const PROTOCOL_VERSION: u32 = 1;

const MANIFEST_URL: &str =
    "https://github.com/wzsg/obs-lan-display-server/releases/latest/download/latest.json";

const CHECK_INTERVAL: Duration = Duration::from_secs(30 * 60);

#[derive(Debug, Clone, Deserialize)]
pub struct ReleaseManifest {
    pub version: String,
    #[serde(default)]
    pub notes: String,
    pub assets: HashMap<String, ReleaseAsset>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ReleaseAsset {
    pub url: String,
    pub sha256: String,
}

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
        #[serde(skip)]
        staged_path: PathBuf,
    },
    UpToDate,
    Applying {
        version: String,
    },
    Error {
        message: String,
    },
}

pub struct Updater {
    client: reqwest::Client,
    status: RwLock<UpdateStatus>,
    restart_notify: Arc<Notify>,
}

impl Updater {
    pub fn new(restart_notify: Arc<Notify>) -> Result<Arc<Self>> {
        cleanup_leftover_files();

        let client = reqwest::Client::builder()
            .user_agent(format!("obs-lan-server/{}", CURRENT_VERSION))
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(300))
            .build()?;

        Ok(Arc::new(Self {
            client,
            status: RwLock::new(UpdateStatus::Idle),
            restart_notify,
        }))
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
        tokio::spawn(async move {
            // Slight delay after startup so server binds & prints banner cleanly first
            tokio::time::sleep(Duration::from_secs(3)).await;
            loop {
                if let Err(e) = updater.check_and_stage().await {
                    warn!("Background update check skipped/failed: {}", e);
                }
                tokio::time::sleep(CHECK_INTERVAL).await;
            }
        });
    }

    pub async fn check_and_stage(&self) -> Result<()> {
        // Do not interrupt if an update is already staged & ready, or currently downloading/applying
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

        let Some(platform_key) = current_platform_key() else {
            return Ok(());
        };

        *self.status.write().await = UpdateStatus::Checking;

        let res = match self.client.get(MANIFEST_URL).send().await {
            Ok(r) => r,
            Err(e) => {
                *self.status.write().await = UpdateStatus::Idle;
                return Err(e.into());
            }
        };

        if res.status() == reqwest::StatusCode::NOT_FOUND {
            // No GitHub release published yet
            *self.status.write().await = UpdateStatus::UpToDate;
            return Ok(());
        }

        let manifest: ReleaseManifest = res
            .error_for_status()
            .context("Manifest HTTP status error")?
            .json()
            .await
            .context("Invalid latest.json format")?;

        if !is_newer_version(&manifest.version, CURRENT_VERSION) {
            *self.status.write().await = UpdateStatus::UpToDate;
            return Ok(());
        }

        let Some(asset) = manifest.assets.get(platform_key) else {
            *self.status.write().await = UpdateStatus::UpToDate;
            return Ok(());
        };

        let expected_sha = asset.sha256.trim().to_lowercase();
        let staged_path = staged_binary_path(&manifest.version)?;

        // Reuse already downloaded & verified binary if present on disk
        if staged_path.exists() {
            if let Ok(actual) = compute_file_sha256(&staged_path).await {
                if actual == expected_sha {
                    self.mark_ready(manifest.version, manifest.notes, staged_path)
                        .await;
                    return Ok(());
                }
            }
            let _ = tokio::fs::remove_file(&staged_path).await;
        }

        info!(
            "New desktop version v{} found (current v{}), starting silent download...",
            manifest.version, CURRENT_VERSION
        );

        let part_path = staged_path.with_extension("part");
        if let Err(e) = self
            .download_and_verify(&manifest.version, &asset.url, &expected_sha, &part_path)
            .await
        {
            let _ = tokio::fs::remove_file(&part_path).await;
            *self.status.write().await = UpdateStatus::Error {
                message: e.to_string(),
            };
            return Err(e);
        }

        tokio::fs::rename(&part_path, &staged_path)
            .await
            .context("Failed to finalize staged update file")?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(meta) = tokio::fs::metadata(&staged_path).await {
                let mut perms = meta.permissions();
                perms.set_mode(0o755);
                let _ = tokio::fs::set_permissions(&staged_path, perms).await;
            }
        }

        self.mark_ready(manifest.version, manifest.notes, staged_path)
            .await;
        Ok(())
    }

    async fn mark_ready(&self, version: String, notes: String, staged_path: PathBuf) {
        println!("==========================================================");
        println!("  [更新就绪] 新版本 v{} 已静默下载并校验通过！", version);
        println!("  -> 在本窗口输入 u 并按回车，或在网页/手机端点击“立即更新”即可重启升级");
        println!("==========================================================");
        *self.status.write().await = UpdateStatus::Ready {
            version,
            notes,
            staged_path,
        };
    }

    async fn download_and_verify(
        &self,
        version: &str,
        url: &str,
        expected_sha256: &str,
        dest: &Path,
    ) -> Result<()> {
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        let resp = self
            .client
            .get(url)
            .send()
            .await?
            .error_for_status()
            .context("Asset download HTTP error")?;

        let total_bytes = resp.content_length();
        let mut downloaded_bytes: u64 = 0;

        *self.status.write().await = UpdateStatus::Downloading {
            version: version.to_string(),
            downloaded_bytes: 0,
            total_bytes,
        };

        let mut file = tokio::fs::File::create(dest).await?;
        let mut hasher = Sha256::new();
        let mut stream = resp.bytes_stream();
        let mut last_progress_update = downloaded_bytes;

        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            hasher.update(&chunk);
            file.write_all(&chunk).await?;
            downloaded_bytes += chunk.len() as u64;

            if downloaded_bytes - last_progress_update >= 256 * 1024 {
                last_progress_update = downloaded_bytes;
                *self.status.write().await = UpdateStatus::Downloading {
                    version: version.to_string(),
                    downloaded_bytes,
                    total_bytes,
                };
            }
        }

        file.flush().await?;
        drop(file);

        let actual_sha = hex::encode(hasher.finalize());
        if !expected_sha256.is_empty() && actual_sha != expected_sha256 {
            bail!(
                "SHA256 mismatch: expected {}, got {}",
                expected_sha256,
                actual_sha
            );
        }

        Ok(())
    }

    /// Replaces the currently running executable with the staged binary and signals main()
    /// to release port 8080 and spawn the new executable cleanly.
    pub async fn apply_and_schedule_restart(&self) -> Result<String> {
        let (version, staged_path) = {
            let guard = self.status.read().await;
            match &*guard {
                UpdateStatus::Ready {
                    version,
                    staged_path,
                    ..
                } => (version.clone(), staged_path.clone()),
                _ => bail!("当前没有已下载就绪的更新包"),
            }
        };

        *self.status.write().await = UpdateStatus::Applying {
            version: version.clone(),
        };

        let path_for_replace = staged_path.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            self_replace::self_replace(&path_for_replace)
                .map_err(|e| anyhow!("可执行文件原地替换失败: {}", e))?;
            let _ = std::fs::remove_file(&path_for_replace);
            Ok(())
        })
        .await
        .context("Join error during self_replace")??;

        info!(
            "Binary replaced with v{}, signaling server graceful shutdown & restart...",
            version
        );
        self.restart_notify.notify_waiters();
        Ok(version)
    }
}

pub fn is_newer_version(remote: &str, current: &str) -> bool {
    let r = remote.trim().trim_start_matches('v');
    let c = current.trim().trim_start_matches('v');
    match (Version::parse(r), Version::parse(c)) {
        (Ok(rv), Ok(cv)) => rv > cv,
        _ => false,
    }
}

pub fn current_platform_key() -> Option<&'static str> {
    if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        Some("windows-x86_64")
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some("linux-x86_64")
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some("macos-arm64")
    } else {
        None
    }
}

fn staged_binary_path(version: &str) -> Result<PathBuf> {
    let exe = std::env::current_exe().context("Cannot determine current_exe path")?;
    let dir = exe
        .parent()
        .ok_or_else(|| anyhow!("current_exe has no parent directory"))?;
    let clean_ver: String = version
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let ext = if cfg!(windows) { ".exe" } else { "" };
    Ok(dir
        .join(".obs-lan-updates")
        .join(format!("obs-lan-server-{}{}", clean_ver, ext)))
}

async fn compute_file_sha256(path: &Path) -> Result<String> {
    let bytes = tokio::fs::read(path).await?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    Ok(hex::encode(hasher.finalize()))
}

fn cleanup_leftover_files() {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            // Remove any old staged binaries matching <= current version
            let updates_dir = dir.join(".obs-lan-updates");
            if let Ok(entries) = std::fs::read_dir(&updates_dir) {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    if name.ends_with(".part") || name.contains(CURRENT_VERSION) {
                        let _ = std::fs::remove_file(entry.path());
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_semver_comparison() {
        assert!(is_newer_version("0.2.0", "0.1.0"));
        assert!(is_newer_version("v0.1.1", "0.1.0"));
        assert!(!is_newer_version("0.1.0", "0.1.0"));
        assert!(!is_newer_version("0.0.9", "0.1.0"));
    }

    #[test]
    fn test_platform_key_present() {
        // Supported dev/CI hosts return a valid key
        if cfg!(any(
            all(target_os = "windows", target_arch = "x86_64"),
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "macos", target_arch = "aarch64")
        )) {
            assert!(current_platform_key().is_some());
        }
    }
}
