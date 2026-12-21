//! Thin wrapper around `taildrop_core::updater` for the desktop app.

use anyhow::Result;

use taildrop_core::updater::DownloadedUpdate;
use taildrop_core::updater::InstallMode;
pub(crate) use taildrop_core::updater::{AvailableUpdate, platform_target_label};
#[cfg(test)]
pub(crate) use taildrop_core::updater::{clean_release_notes, compare_versions};

pub(crate) async fn check_latest_release(current_version: &str) -> Result<Option<AvailableUpdate>> {
    taildrop_core::updater::check_latest_release(current_version).await
}

pub(crate) async fn download_update<F>(
    current_version: &str,
    update: &AvailableUpdate,
    on_progress: F,
) -> Result<DownloadedUpdate>
where
    F: FnMut(u64, u64) + Send,
{
    taildrop_core::updater::download_update(current_version, update, on_progress).await
}

pub(crate) async fn install_downloaded_update(
    downloaded: DownloadedUpdate,
    version: &str,
) -> Result<String> {
    taildrop_core::updater::install_downloaded_update(
        downloaded,
        InstallMode::AppAndRelaunch,
        version,
    )
    .await
}
