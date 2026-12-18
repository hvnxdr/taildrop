//! Cross-platform in-app self-updater backed by GitHub Releases.
//!
//! - Checks `https://api.github.com/repos/hvnxdr/taildrop/releases/latest`
//! - Streams downloads with live progress directly into the monochrome Settings UI
//! - On Android: stages the APK into `TAILDROP_CONFIG_DIR/taildrop-update.apk` and signals
//!   `TaildropActivity` (`.install-apk`) to commit Android's `PackageInstaller` session
//! - On Linux: extracts the release tarball, atomically replaces the running executable,
//!   and relaunches in-place.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use tokio::io::AsyncWriteExt;

use crate::state::AvailableUpdate;

const RELEASES_LATEST_URL: &str = "https://api.github.com/repos/hvnxdr/taildrop/releases/latest";

pub(crate) fn platform_target_label() -> &'static str {
    #[cfg(all(target_os = "android", target_arch = "aarch64"))]
    {
        "arm64-v8a"
    }
    #[cfg(all(target_os = "android", target_arch = "x86_64"))]
    {
        "x86_64"
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        "linux-x86_64"
    }
    #[cfg(not(any(
        all(target_os = "android", target_arch = "aarch64"),
        all(target_os = "android", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "x86_64"),
    )))]
    {
        "desktop"
    }
}

fn expected_asset_name() -> Option<&'static str> {
    #[cfg(all(target_os = "android", target_arch = "aarch64"))]
    {
        Some("taildrop-arm64-v8a.apk")
    }
    #[cfg(all(target_os = "android", target_arch = "x86_64"))]
    {
        Some("taildrop-x86_64.apk")
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        Some("taildrop-linux-x86_64.tar.gz")
    }
    #[cfg(not(any(
        all(target_os = "android", target_arch = "aarch64"),
        all(target_os = "android", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "x86_64"),
    )))]
    {
        None
    }
}

fn build_client(current_version: &str) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .user_agent(format!(
            "Taildrop-{}/{current_version}",
            platform_target_label()
        ))
        .build()
        .context("failed to build HTTP client")
}

pub(crate) async fn check_latest_release(current_version: &str) -> Result<Option<AvailableUpdate>> {
    let Some(expected_asset) = expected_asset_name() else {
        return Ok(None);
    };
    let client = build_client(current_version)?;
    let resp = client
        .get(RELEASES_LATEST_URL)
        .header("Accept", "application/vnd.github+json")
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .context("GitHub Releases request failed")?;

    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !resp.status().is_success() {
        bail!("GitHub Releases returned HTTP {}", resp.status());
    }

    let json: serde_json::Value = resp.json().await.context("invalid GitHub Releases JSON")?;
    if json.get("draft").and_then(|v| v.as_bool()).unwrap_or(false) {
        return Ok(None);
    }

    let tag = json
        .get("tag_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let version = tag.trim_start_matches(['v', 'V']);
    if version.is_empty() || compare_versions(version, current_version) != std::cmp::Ordering::Greater {
        return Ok(None);
    }

    let assets = json
        .get("assets")
        .and_then(|v| v.as_array())
        .context("release has no assets")?;

    let asset = assets.iter().find(|a| {
        a.get("name")
            .and_then(|n| n.as_str())
            .is_some_and(|n| n.eq_ignore_ascii_case(expected_asset))
    });
    let Some(asset) = asset else {
        return Ok(None);
    };

    let download_url = asset
        .get("browser_download_url")
        .and_then(|v| v.as_str())
        .filter(|u| u.starts_with("https://"))
        .context("release asset missing HTTPS download URL")?
        .to_string();
    let size_bytes = asset
        .get("size")
        .and_then(|v| v.as_u64())
        .filter(|&n| n > 0);
    let notes = json
        .get("body")
        .and_then(|v| v.as_str())
        .map(clean_release_notes)
        .filter(|s| !s.is_empty());

    Ok(Some(AvailableUpdate {
        version: version.to_string(),
        download_url,
        size_bytes,
        notes,
    }))
}

pub(crate) async fn download_and_install<F>(
    current_version: &str,
    update: &AvailableUpdate,
    mut on_progress: F,
) -> Result<String>
where
    F: FnMut(u64, u64) + Send,
{
    let client = build_client(current_version)?;
    let resp = client
        .get(&update.download_url)
        .send()
        .await
        .context("failed to start update download")?;
    if !resp.status().is_success() {
        bail!("download failed (HTTP {})", resp.status());
    }

    let total = resp
        .content_length()
        .filter(|&n| n > 0)
        .or(update.size_bytes)
        .unwrap_or(0);

    let (part_path, final_path) = download_target_paths()?;
    if let Some(parent) = part_path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let _ = tokio::fs::remove_file(&part_path).await;

    let mut file = tokio::fs::File::create(&part_path)
        .await
        .with_context(|| format!("failed to create {}", part_path.display()))?;

    let mut stream = resp.bytes_stream();
    let mut downloaded: u64 = 0;
    let mut last_emit = Instant::now();
    on_progress(0, total);

    while let Some(chunk) = stream.next().await {
        let bytes = chunk.context("error while downloading update")?;
        file.write_all(&bytes).await?;
        downloaded += bytes.len() as u64;
        if last_emit.elapsed() >= Duration::from_millis(100) {
            on_progress(downloaded, total);
            last_emit = Instant::now();
        }
    }
    file.flush().await?;
    drop(file);
    on_progress(downloaded, total.max(downloaded));

    let _ = tokio::fs::remove_file(&final_path).await;
    tokio::fs::rename(&part_path, &final_path).await?;

    apply_downloaded_update(final_path).await
}

fn download_target_paths() -> Result<(PathBuf, PathBuf)> {
    #[cfg(target_os = "android")]
    {
        let dir = PathBuf::from(
            std::env::var_os("TAILDROP_CONFIG_DIR")
                .context("TAILDROP_CONFIG_DIR is not set on Android")?,
        );
        Ok((
            dir.join("taildrop-update.apk.part"),
            dir.join("taildrop-update.apk"),
        ))
    }
    #[cfg(not(target_os = "android"))]
    {
        let dir = std::env::temp_dir().join("taildrop-update");
        Ok((
            dir.join("taildrop-update.tar.gz.part"),
            dir.join("taildrop-update.tar.gz"),
        ))
    }
}

#[cfg(target_os = "android")]
async fn apply_downloaded_update(_apk_path: PathBuf) -> Result<String> {
    let dir = PathBuf::from(
        std::env::var_os("TAILDROP_CONFIG_DIR")
            .context("TAILDROP_CONFIG_DIR is not set on Android")?,
    );
    let signal = dir.join(".install-apk");
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    tokio::fs::write(&signal, stamp.to_string())
        .await
        .context("failed to trigger Android PackageInstaller")?;
    Ok("Installing update…".to_string())
}

#[cfg(all(unix, not(target_os = "android")))]
async fn apply_downloaded_update(archive_path: PathBuf) -> Result<String> {
    tokio::task::spawn_blocking(move || apply_linux_tarball(&archive_path))
        .await
        .context("update installer task panicked")?
}

#[cfg(all(unix, not(target_os = "android")))]
fn apply_linux_tarball(archive_path: &std::path::Path) -> Result<String> {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    let extract_dir = archive_path
        .parent()
        .unwrap_or_else(|| std::path::Path::new("/tmp"))
        .join("extracted");
    let _ = std::fs::remove_dir_all(&extract_dir);
    std::fs::create_dir_all(&extract_dir)?;

    let status = Command::new("tar")
        .arg("-xzf")
        .arg(archive_path)
        .arg("-C")
        .arg(&extract_dir)
        .status()
        .context("failed to run `tar` to extract update")?;
    if !status.success() {
        bail!("`tar -xzf` failed with status {status}");
    }

    let new_app = extract_dir.join("taildrop-app");
    if !new_app.is_file() {
        bail!("downloaded archive does not contain `taildrop-app`");
    }

    let current_exe = std::env::current_exe().context("failed to resolve current executable")?;
    let install_dir = current_exe
        .parent()
        .context("current executable has no parent directory")?;
    let staged_app = install_dir.join(".taildrop-app.new");
    std::fs::copy(&new_app, &staged_app).with_context(|| {
        format!(
            "cannot write update to {} (install to ~/.local/bin with scripts/install-linux.sh)",
            install_dir.display()
        )
    })?;
    std::fs::set_permissions(&staged_app, std::fs::Permissions::from_mode(0o755))?;
    std::fs::rename(&staged_app, &current_exe)?;

    let new_cli = extract_dir.join("taildrop");
    if new_cli.is_file() {
        let cli_dest = install_dir.join("taildrop");
        let staged_cli = install_dir.join(".taildrop.new");
        if std::fs::copy(&new_cli, &staged_cli).is_ok() {
            let _ = std::fs::set_permissions(&staged_cli, std::fs::Permissions::from_mode(0o755));
            let _ = std::fs::rename(&staged_cli, &cli_dest);
        }
    }

    let _ = std::fs::remove_dir_all(&extract_dir);
    let _ = std::fs::remove_file(archive_path);

    let args: Vec<String> = std::env::args().skip(1).collect();
    Command::new(&current_exe)
        .args(&args)
        .spawn()
        .context("updated binary, but failed to relaunch")?;

    std::process::exit(0);
}

#[cfg(not(unix))]
async fn apply_downloaded_update(_archive_path: PathBuf) -> Result<String> {
    bail!("in-app install is not yet supported on this platform")
}

pub(crate) fn clean_release_notes(raw: &str) -> String {
    let trimmed = raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("## What's Changed") && !l.starts_with("**Full Changelog**"))
        .take(3)
        .collect::<Vec<_>>()
        .join("\n");
    if trimmed.chars().count() > 220 {
        let mut s: String = trimmed.chars().take(219).collect();
        s.push('…');
        s
    } else {
        trimmed
    }
}

pub(crate) fn compare_versions(a: &str, b: &str) -> std::cmp::Ordering {
    let pa = parse_version_parts(a);
    let pb = parse_version_parts(b);
    let len = pa.len().max(pb.len());
    for i in 0..len {
        let va = pa.get(i).copied().unwrap_or(0);
        let vb = pb.get(i).copied().unwrap_or(0);
        match va.cmp(&vb) {
            std::cmp::Ordering::Equal => continue,
            ord => return ord,
        }
    }
    std::cmp::Ordering::Equal
}

fn parse_version_parts(raw: &str) -> Vec<u32> {
    let core = raw
        .trim()
        .trim_start_matches(['v', 'V'])
        .split(['-', '+'])
        .next()
        .unwrap_or("");
    if core.is_empty() {
        return vec![0];
    }
    core.split('.').map(|s| s.parse::<u32>().unwrap_or(0)).collect()
}
