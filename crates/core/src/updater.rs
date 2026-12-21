//! Cross-platform self-updater backed by GitHub Releases.
//!
//! - Checks `https://api.github.com/repos/hvnxdr/taildrop/releases/latest`
//! - Streams downloads with live progress
//! - On Android: stages the APK into `TAILDROP_CONFIG_DIR/taildrop-update.apk` and signals
//!   `TaildropActivity` (`.install-apk`) to commit Android's `PackageInstaller` session
//! - On Linux: extracts the release tarball, atomically replaces `taildrop` and `taildrop-app`
//!   in the install directory, and either returns (CLI) or relaunches the app.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use tokio::io::AsyncWriteExt;

/// Set on the app an in-app update relaunches, so it waits for the old process to exit.
pub const RELAUNCH_ENV: &str = "TAILDROP_RELAUNCHED";

/// Whether this process was relaunched by an in-app update (`TAILDROP_RELAUNCHED=1`).
pub fn is_relaunched() -> bool {
    is_relaunched_value(std::env::var_os(RELAUNCH_ENV).as_deref())
}

fn is_relaunched_value(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|v| v == "1")
}

const RELEASES_LATEST_URL: &str = "https://api.github.com/repos/hvnxdr/taildrop/releases/latest";
const RELEASES_TAG_URL: &str = "https://api.github.com/repos/hvnxdr/taildrop/releases/tags";

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AvailableUpdate {
    pub version: String,
    pub download_url: String,
    pub size_bytes: Option<u64>,
    pub notes: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallMode {
    /// Replace binaries in place and return without relaunching (for CLI `taildrop update`).
    CliInPlace,
    /// Replace binaries in place and relaunch the current executable (for `taildrop-app`).
    AppAndRelaunch,
}

pub fn platform_target_label() -> &'static str {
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
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "android", target_arch = "aarch64"),
        all(target_os = "android", target_arch = "x86_64"),
    )))]
    {
        "desktop"
    }
}

pub fn expected_asset_name() -> Option<&'static str> {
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
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "android", target_arch = "aarch64"),
        all(target_os = "android", target_arch = "x86_64"),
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

/// Normalize a release tag to its canonical `vX.Y.Z` form.
fn normalize_tag(tag: &str) -> Result<String> {
    let trimmed = tag.trim();
    if trimmed.is_empty() {
        bail!("release tag is empty");
    }
    if trimmed
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '/' | '\\' | '?' | '#'))
    {
        bail!("invalid release tag `{trimmed}`");
    }
    let version = trimmed.trim_start_matches(['v', 'V']);
    if version.is_empty() {
        bail!("release tag `{trimmed}` has no version");
    }
    Ok(format!("v{version}"))
}

fn release_update_from_json(
    json: &serde_json::Value,
    version: &str,
    expected_asset: &str,
) -> Result<Option<AvailableUpdate>> {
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

pub async fn check_latest_release(current_version: &str) -> Result<Option<AvailableUpdate>> {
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
    if version.is_empty()
        || compare_versions(version, current_version) != std::cmp::Ordering::Greater
    {
        return Ok(None);
    }

    release_update_from_json(&json, version, expected_asset)
}

pub async fn check_release_by_tag(current_version: &str, tag: &str) -> Result<AvailableUpdate> {
    let expected_asset =
        expected_asset_name().context("self-updates are not supported on this platform")?;
    let tag = normalize_tag(tag)?;
    let client = build_client(current_version)?;
    let resp = client
        .get(format!("{RELEASES_TAG_URL}/{tag}"))
        .header("Accept", "application/vnd.github+json")
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .context("GitHub Releases request failed")?;

    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        bail!("release {tag} was not found on GitHub");
    }
    if !resp.status().is_success() {
        bail!("GitHub Releases returned HTTP {}", resp.status());
    }

    let json: serde_json::Value = resp.json().await.context("invalid GitHub Releases JSON")?;
    let version = json
        .get("tag_name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .map(|t| t.trim_start_matches(['v', 'V']))
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| tag.trim_start_matches(['v', 'V']));

    release_update_from_json(&json, version, expected_asset)?
        .with_context(|| format!("release {tag} does not include asset `{expected_asset}`"))
}

pub async fn download_and_install<F>(
    current_version: &str,
    update: &AvailableUpdate,
    mode: InstallMode,
    on_progress: F,
) -> Result<String>
where
    F: FnMut(u64, u64) + Send,
{
    let final_path = download_update(current_version, update, on_progress).await?;
    install_downloaded_update(final_path, mode, &update.version).await
}

/// Download an update archive to disk while reporting progress, without installing it yet.
pub async fn download_update<F>(
    current_version: &str,
    update: &AvailableUpdate,
    mut on_progress: F,
) -> Result<PathBuf>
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
        let bytes = match chunk.context("error while downloading update") {
            Ok(b) => b,
            Err(err) => {
                drop(file);
                let _ = tokio::fs::remove_file(&part_path).await;
                return Err(err);
            }
        };
        if let Err(err) = file.write_all(&bytes).await {
            drop(file);
            let _ = tokio::fs::remove_file(&part_path).await;
            return Err(err.into());
        }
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
    Ok(final_path)
}

/// Apply an update archive previously fetched with [`download_update`].
pub async fn install_downloaded_update(
    archive_path: PathBuf,
    mode: InstallMode,
    version: &str,
) -> Result<String> {
    apply_downloaded_update(archive_path, mode, version).await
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
async fn apply_downloaded_update(
    _apk_path: PathBuf,
    _mode: InstallMode,
    _version: &str,
) -> Result<String> {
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
async fn apply_downloaded_update(
    archive_path: PathBuf,
    mode: InstallMode,
    version: &str,
) -> Result<String> {
    let version = version.to_string();
    tokio::task::spawn_blocking(move || apply_linux_tarball(&archive_path, mode, &version))
        .await
        .context("update installer task panicked")?
}

#[cfg(all(unix, not(target_os = "android")))]
fn apply_linux_tarball(
    archive_path: &std::path::Path,
    mode: InstallMode,
    version: &str,
) -> Result<String> {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    let extract_dir = archive_path
        .parent()
        .unwrap_or_else(|| std::path::Path::new("/tmp"))
        .join("extracted");
    let _ = std::fs::remove_dir_all(&extract_dir);
    std::fs::create_dir_all(&extract_dir)?;

    struct Cleanup<'a> {
        extract_dir: &'a std::path::Path,
        archive_path: &'a std::path::Path,
    }
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.extract_dir);
            let _ = std::fs::remove_file(self.archive_path);
        }
    }
    let _cleanup = Cleanup {
        extract_dir: &extract_dir,
        archive_path,
    };

    let output = Command::new("tar")
        .arg("-xzf")
        .arg(archive_path)
        .arg("-C")
        .arg(&extract_dir)
        .output()
        .context("failed to run `tar` to extract update")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("`tar -xzf` failed ({}): {}", output.status, stderr.trim());
    }

    let new_cli = extract_dir.join("taildrop");
    let new_app = extract_dir.join("taildrop-app");

    let current_exe = std::env::current_exe().context("failed to resolve current executable")?;
    let install_dir = current_exe
        .parent()
        .context("current executable has no parent directory")?;
    let cli_dest = install_dir.join("taildrop");
    let app_dest = install_dir.join("taildrop-app");

    let (update_cli, update_app) = match mode {
        InstallMode::CliInPlace => {
            if !new_cli.is_file() {
                let _ = std::fs::remove_dir_all(&extract_dir);
                let _ = std::fs::remove_file(archive_path);
                bail!("downloaded archive does not contain `taildrop`");
            }
            (true, new_app.is_file())
        }
        InstallMode::AppAndRelaunch => {
            if !new_app.is_file() {
                let _ = std::fs::remove_dir_all(&extract_dir);
                let _ = std::fs::remove_file(archive_path);
                bail!("downloaded archive does not contain `taildrop-app`");
            }
            (new_cli.is_file(), true)
        }
    };

    let stage = |source: &std::path::Path, dest: &std::path::Path| -> Result<PathBuf> {
        let name = dest
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("binary");
        let staged = install_dir.join(format!(".{name}.new"));
        std::fs::copy(source, &staged).with_context(|| {
            format!(
                "cannot write update to {} (install to ~/.local/bin with scripts/install-linux.sh)",
                install_dir.display()
            )
        })?;
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))?;
        Ok(staged)
    };

    let mut staged_binaries: Vec<(PathBuf, PathBuf)> = Vec::new();
    if update_cli {
        match stage(&new_cli, &cli_dest) {
            Ok(staged) => staged_binaries.push((staged, cli_dest.clone())),
            Err(err) => {
                let _ = std::fs::remove_dir_all(&extract_dir);
                let _ = std::fs::remove_file(archive_path);
                return Err(err);
            }
        }
    }
    if update_app {
        match stage(&new_app, &app_dest) {
            Ok(staged) => staged_binaries.push((staged, app_dest.clone())),
            Err(err) => {
                for (staged, _) in &staged_binaries {
                    let _ = std::fs::remove_file(staged);
                }
                let _ = std::fs::remove_dir_all(&extract_dir);
                let _ = std::fs::remove_file(archive_path);
                return Err(err);
            }
        }
    }

    for (staged, dest) in &staged_binaries {
        if let Err(err) = std::fs::rename(staged, dest) {
            for (remaining, _) in &staged_binaries {
                let _ = std::fs::remove_file(remaining);
            }
            let _ = std::fs::remove_dir_all(&extract_dir);
            let _ = std::fs::remove_file(archive_path);
            return Err(err).with_context(|| format!("failed to replace {}", dest.display()));
        }
    }

    let _ = std::fs::remove_dir_all(&extract_dir);
    let _ = std::fs::remove_file(archive_path);

    match mode {
        InstallMode::CliInPlace => Ok(format!("Updated to v{version}")),
        InstallMode::AppAndRelaunch => {
            let args: Vec<String> = std::env::args().skip(1).collect();
            Command::new(&current_exe)
                .args(&args)
                .env(RELAUNCH_ENV, "1")
                .spawn()
                .context("updated binary, but failed to relaunch")?;

            std::process::exit(0);
        }
    }
}

#[cfg(not(unix))]
async fn apply_downloaded_update(
    _archive_path: PathBuf,
    _mode: InstallMode,
    _version: &str,
) -> Result<String> {
    bail!("in-app install is not yet supported on this platform")
}

pub fn clean_release_notes(raw: &str) -> String {
    let trimmed = raw
        .lines()
        .map(str::trim)
        .filter(|l| {
            !l.is_empty()
                && !l.starts_with("## What's Changed")
                && !l.starts_with("**Full Changelog**")
        })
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

pub fn compare_versions(a: &str, b: &str) -> std::cmp::Ordering {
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
    core.split('.')
        .map(|s| s.parse::<u32>().unwrap_or(0))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cmp::Ordering;

    #[test]
    fn compare_versions_orders_numeric_parts() {
        assert_eq!(compare_versions("0.1.0", "0.1.0"), Ordering::Equal);
        assert_eq!(compare_versions("v0.1.0", "0.1.0"), Ordering::Equal);
        assert_eq!(compare_versions("0.1.1", "0.1.0"), Ordering::Greater);
        assert_eq!(compare_versions("0.2", "0.1.9"), Ordering::Greater);
        assert_eq!(compare_versions("1.0.0", "0.99.99"), Ordering::Greater);
        assert_eq!(compare_versions("0.1.0", "0.1.0.1"), Ordering::Less);
        assert_eq!(compare_versions("0.1.0-rc1", "0.1.0"), Ordering::Equal);
        assert_eq!(compare_versions("0.1.0+build.5", "0.1.0"), Ordering::Equal);
        assert_eq!(compare_versions("", "0.0.1"), Ordering::Less);
    }

    #[test]
    fn clean_release_notes_drops_boilerplate_and_truncates() {
        let raw = "## What's Changed\n* Add CLI\n\n* Fix updater\n**Full Changelog**: a...b\n* Third\n* Fourth";
        assert_eq!(
            clean_release_notes(raw),
            "* Add CLI\n* Fix updater\n* Third"
        );

        let long = "x".repeat(300);
        let cleaned = clean_release_notes(&long);
        assert_eq!(cleaned.chars().count(), 220);
        assert!(cleaned.ends_with('…'));

        assert_eq!(clean_release_notes("  \n\n "), "");
    }

    #[test]
    fn tag_normalization_adds_single_v_prefix() {
        assert_eq!(normalize_tag("1.2.3").unwrap(), "v1.2.3");
        assert_eq!(normalize_tag("v1.2.3").unwrap(), "v1.2.3");
        assert_eq!(normalize_tag("V1.2.3").unwrap(), "v1.2.3");
        assert_eq!(normalize_tag("  0.4.0 ").unwrap(), "v0.4.0");
        assert!(normalize_tag("").is_err());
        assert!(normalize_tag("   ").is_err());
        assert!(normalize_tag("v").is_err());
    }

    #[test]
    fn relaunch_marker_requires_exact_one() {
        use std::ffi::OsStr;

        assert!(is_relaunched_value(Some(OsStr::new("1"))));
        assert!(!is_relaunched_value(None));
        assert!(!is_relaunched_value(Some(OsStr::new(""))));
        assert!(!is_relaunched_value(Some(OsStr::new("0"))));
        assert!(!is_relaunched_value(Some(OsStr::new("true"))));
        assert!(!is_relaunched_value(Some(OsStr::new(" 1 "))));
    }
}
