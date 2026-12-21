//! Cross-platform self-updater backed by GitHub Releases.
//!
//! - Checks `https://api.github.com/repos/hvnxdr/taildrop/releases/latest`
//! - Streams downloads with live progress and verifies them against the release's `SHA256SUMS`
//! - On Android: stages the APK into `TAILDROP_CONFIG_DIR/taildrop-update.apk` and signals
//!   `TaildropActivity` (`.install-apk`) to commit Android's `PackageInstaller` session
//! - On Linux: extracts the release tarball, atomically replaces `taildrop` and `taildrop-app`
//!   in the install directory, and either returns (CLI) or relaunches the app.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use tempfile::TempDir;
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
const CHECKSUMS_ASSET: &str = "SHA256SUMS";
const MAX_CHECKSUMS_BYTES: usize = 64 * 1024;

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

/// A checksum-verified update waiting to be installed.
#[derive(Debug)]
pub struct DownloadedUpdate {
    path: PathBuf,
    /// Private directory holding `path`, removed on drop. `None` on Android, where the
    /// Kotlin host reads the APK from a fixed path after we return.
    _dir: Option<TempDir>,
}

impl DownloadedUpdate {
    /// Delete the download without installing it.
    pub fn discard(self) {
        let _ = std::fs::remove_file(&self.path);
    }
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
    let downloaded = download_update(current_version, update, on_progress).await?;
    install_downloaded_update(downloaded, mode, &update.version).await
}

/// Download an update to disk and verify it while reporting progress, without installing it yet.
pub async fn download_update<F>(
    current_version: &str,
    update: &AvailableUpdate,
    on_progress: F,
) -> Result<DownloadedUpdate>
where
    F: FnMut(u64, u64) + Send,
{
    download_update_in(&download_root()?, current_version, update, on_progress).await
}

async fn download_update_in<F>(
    root: &Path,
    current_version: &str,
    update: &AvailableUpdate,
    on_progress: F,
) -> Result<DownloadedUpdate>
where
    F: FnMut(u64, u64) + Send,
{
    let client = build_client(current_version)?;
    let expected = fetch_checksum(&client, &update.download_url).await?;

    let resp = client
        .get(&update.download_url)
        .send()
        .await
        .context("failed to start update download")?;
    if !resp.status().is_success() {
        bail!("download failed (HTTP {})", resp.status());
    }

    let (part_path, downloaded) = download_target(root)?;
    let result = async {
        let actual = stream_to_file(resp, &part_path, update.size_bytes, on_progress).await?;
        if actual != expected {
            bail!("checksum mismatch for the update (expected {expected}, got {actual})");
        }
        tokio::fs::rename(&part_path, &downloaded.path).await?;
        Ok(())
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&part_path).await;
    }
    result.map(|()| downloaded)
}

/// Fetch the SHA-256 that the release's `SHA256SUMS` lists for the asset at `download_url`.
async fn fetch_checksum(client: &reqwest::Client, download_url: &str) -> Result<String> {
    let (release_url, asset) = download_url
        .rsplit_once('/')
        .context("invalid update download URL")?;
    let resp = client
        .get(format!("{release_url}/{CHECKSUMS_ASSET}"))
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .with_context(|| format!("failed to download {CHECKSUMS_ASSET}"))?;
    if !resp.status().is_success() {
        bail!(
            "cannot verify update: {CHECKSUMS_ASSET} download failed (HTTP {})",
            resp.status()
        );
    }

    let mut body = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.with_context(|| format!("error while downloading {CHECKSUMS_ASSET}"))?;
        if body.len() + chunk.len() > MAX_CHECKSUMS_BYTES {
            bail!("cannot verify update: {CHECKSUMS_ASSET} is too large");
        }
        body.extend_from_slice(&chunk);
    }
    parse_checksum(&String::from_utf8_lossy(&body), asset)
}

fn parse_checksum(sums: &str, asset: &str) -> Result<String> {
    let mut found = None;
    for line in sums.lines() {
        let mut fields = line.split_whitespace();
        let (Some(hash), Some(name)) = (fields.next(), fields.next()) else {
            continue;
        };
        if name.strip_prefix('*').unwrap_or(name) != asset {
            continue;
        }
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("cannot verify update: malformed {CHECKSUMS_ASSET} entry for {asset}");
        }
        let hash = hash.to_ascii_lowercase();
        if found.as_ref().is_some_and(|previous| *previous != hash) {
            bail!("cannot verify update: conflicting {CHECKSUMS_ASSET} entries for {asset}");
        }
        found = Some(hash);
    }
    found.with_context(|| {
        format!("cannot verify update: {CHECKSUMS_ASSET} has no entry for {asset}")
    })
}

/// Write the response body to `path`, returning the SHA-256 of the bytes written.
async fn stream_to_file<F>(
    resp: reqwest::Response,
    path: &Path,
    size_bytes: Option<u64>,
    mut on_progress: F,
) -> Result<String>
where
    F: FnMut(u64, u64) + Send,
{
    let total = resp
        .content_length()
        .filter(|&n| n > 0)
        .or(size_bytes)
        .unwrap_or(0);

    let _ = tokio::fs::remove_file(path).await;
    let mut file = tokio::fs::File::create(path)
        .await
        .with_context(|| format!("failed to create {}", path.display()))?;

    let mut stream = resp.bytes_stream();
    let mut hasher = Sha256::new();
    let mut downloaded: u64 = 0;
    let mut last_emit = Instant::now();
    on_progress(0, total);

    while let Some(chunk) = stream.next().await {
        let bytes = chunk.context("error while downloading update")?;
        file.write_all(&bytes).await?;
        hasher.update(&bytes);
        downloaded += bytes.len() as u64;
        if last_emit.elapsed() >= Duration::from_millis(100) {
            on_progress(downloaded, total);
            last_emit = Instant::now();
        }
    }
    file.flush().await?;
    drop(file);
    on_progress(downloaded, total.max(downloaded));
    Ok(hex::encode(hasher.finalize()))
}

/// Apply an update previously fetched with [`download_update`].
pub async fn install_downloaded_update(
    update: DownloadedUpdate,
    mode: InstallMode,
    version: &str,
) -> Result<String> {
    apply_downloaded_update(update, mode, version).await
}

fn download_root() -> Result<PathBuf> {
    #[cfg(target_os = "android")]
    {
        Ok(PathBuf::from(
            std::env::var_os("TAILDROP_CONFIG_DIR")
                .context("TAILDROP_CONFIG_DIR is not set on Android")?,
        ))
    }
    #[cfg(not(target_os = "android"))]
    {
        Ok(std::env::temp_dir())
    }
}

/// Where to write the download, and where it goes once verified.
fn download_target(root: &Path) -> Result<(PathBuf, DownloadedUpdate)> {
    #[cfg(target_os = "android")]
    {
        std::fs::create_dir_all(root)?;
        Ok((
            root.join("taildrop-update.apk.part"),
            DownloadedUpdate {
                path: root.join("taildrop-update.apk"),
                _dir: None,
            },
        ))
    }
    #[cfg(not(target_os = "android"))]
    {
        let mut builder = tempfile::Builder::new();
        builder.prefix("taildrop-update-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let dir = builder
            .tempdir_in(root)
            .with_context(|| format!("failed to create a directory in {}", root.display()))?;
        Ok((
            dir.path().join("taildrop-update.tar.gz.part"),
            DownloadedUpdate {
                path: dir.path().join("taildrop-update.tar.gz"),
                _dir: Some(dir),
            },
        ))
    }
}

#[cfg(target_os = "android")]
async fn apply_downloaded_update(
    _update: DownloadedUpdate,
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
    update: DownloadedUpdate,
    mode: InstallMode,
    version: &str,
) -> Result<String> {
    let version = version.to_string();
    tokio::task::spawn_blocking(move || apply_linux_tarball(update, mode, &version))
        .await
        .context("update installer task panicked")?
}

#[cfg(all(unix, not(target_os = "android")))]
fn apply_linux_tarball(
    update: DownloadedUpdate,
    mode: InstallMode,
    version: &str,
) -> Result<String> {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    let extract_dir = update.path.with_file_name("extracted");
    std::fs::create_dir(&extract_dir)?;

    let output = Command::new("tar")
        .arg("-xzf")
        .arg(&update.path)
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
                bail!("downloaded archive does not contain `taildrop`");
            }
            (true, new_app.is_file())
        }
        InstallMode::AppAndRelaunch => {
            if !new_app.is_file() {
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
        staged_binaries.push((stage(&new_cli, &cli_dest)?, cli_dest.clone()));
    }
    if update_app {
        match stage(&new_app, &app_dest) {
            Ok(staged) => staged_binaries.push((staged, app_dest.clone())),
            Err(err) => {
                for (staged, _) in &staged_binaries {
                    let _ = std::fs::remove_file(staged);
                }
                return Err(err);
            }
        }
    }

    for (staged, dest) in &staged_binaries {
        if let Err(err) = std::fs::rename(staged, dest) {
            for (remaining, _) in &staged_binaries {
                let _ = std::fs::remove_file(remaining);
            }
            return Err(err).with_context(|| format!("failed to replace {}", dest.display()));
        }
    }

    // `process::exit` skips destructors, so clean up before relaunching.
    drop(update);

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
    _update: DownloadedUpdate,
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

    const ASSET: &str = "taildrop-linux-x86_64.tar.gz";
    const BODY: &[u8] = b"not really a tarball";

    /// Serve `BODY` and, if given, `SHA256SUMS` on loopback.
    async fn serve(sums: Option<String>) -> AvailableUpdate {
        use axum::routing::get;

        let mut router = axum::Router::new().route(&format!("/{ASSET}"), get(|| async { BODY }));
        if let Some(sums) = sums {
            router = router.route("/SHA256SUMS", get(move || async move { sums }));
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await });
        AvailableUpdate {
            version: "9.9.9".to_string(),
            download_url: format!("http://{addr}/{ASSET}"),
            size_bytes: None,
            notes: None,
        }
    }

    async fn download(root: &Path, sums: Option<String>) -> Result<DownloadedUpdate> {
        let update = serve(sums).await;
        download_update_in(root, "0.1.0", &update, |_, _| {}).await
    }

    fn body_hash() -> String {
        hex::encode(Sha256::digest(BODY))
    }

    fn is_empty(dir: &Path) -> bool {
        std::fs::read_dir(dir).unwrap().next().is_none()
    }

    #[test]
    fn parse_checksum_reads_both_name_forms_and_fails_closed() {
        let hash = "a".repeat(64);
        for line in [
            format!("{hash}  {ASSET}"),
            format!("{hash} *{ASSET}"),
            format!("{}  {ASSET}\r\n", hash.to_uppercase()),
        ] {
            let sums = format!("{}  install.sh\n{line}\n", "b".repeat(64));
            assert_eq!(parse_checksum(&sums, ASSET).unwrap(), hash, "{line}");
        }

        for sums in [
            String::new(),
            format!("{hash}  {ASSET}.sig"),
            format!("{hash}  **{ASSET}"),
            format!("{}  {ASSET}", &hash[1..]),
            format!("{}  {ASSET}", "g".repeat(64)),
            format!("{hash}  {ASSET}\n{}  {ASSET}", "b".repeat(64)),
        ] {
            assert!(parse_checksum(&sums, ASSET).is_err(), "{sums}");
        }
    }

    #[tokio::test]
    async fn verified_download_lands_in_a_private_unique_directory() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let sums = format!("{} *{ASSET}\n", body_hash());
        let first = download(root.path(), Some(sums.clone())).await.unwrap();
        let second = download(root.path(), Some(sums)).await.unwrap();

        let dir = first.path.parent().unwrap().to_path_buf();
        assert_ne!(dir, second.path.parent().unwrap());
        assert_eq!(dir.parent(), Some(root.path()));
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        assert_eq!(std::fs::read(&first.path).unwrap(), BODY);

        drop(first);
        assert!(!dir.exists());
        second.discard();
        assert!(is_empty(root.path()));
    }

    #[tokio::test]
    async fn unverifiable_download_is_rejected_and_removed() {
        let wrong = "0".repeat(64);
        let oversized = format!(
            "{}  {ASSET}\n{}",
            body_hash(),
            " ".repeat(MAX_CHECKSUMS_BYTES)
        );
        for (sums, message) in [
            (Some(format!("{wrong}  {ASSET}")), "checksum mismatch"),
            (Some(format!("{wrong}  install.sh")), "has no entry"),
            (Some(format!("nope  {ASSET}")), "malformed"),
            (Some(oversized), "too large"),
            (None, "HTTP 404"),
        ] {
            let root = tempfile::tempdir().unwrap();
            let err = download(root.path(), sums).await.unwrap_err();
            assert!(err.to_string().contains(message), "{err}");
            assert!(is_empty(root.path()), "{message}");
        }
    }

    #[tokio::test]
    async fn failed_install_removes_the_download() {
        let root = tempfile::tempdir().unwrap();
        let sums = format!("{}  {ASSET}", body_hash());
        let downloaded = download(root.path(), Some(sums)).await.unwrap();

        let err = install_downloaded_update(downloaded, InstallMode::CliInPlace, "9.9.9")
            .await
            .unwrap_err();

        assert!(err.to_string().contains("tar -xzf"), "{err}");
        assert!(is_empty(root.path()));
    }
}
