use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use futures_util::StreamExt;
use reqwest::Client;
use sha2::{Digest, Sha256};
use tokio::fs::{self, OpenOptions};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::broadcast;

use crate::protocol::{
    DeviceInfo, DropEvent, FileMeta, GossipPeer, OfferPayload, OfferRequest, OfferResponse,
    OfferStatus, TransferProgress,
};

/// Request header carrying the sender's own listen port, so a peer that receives a probe
/// from us can probe back (and remember us) without a manual add.
pub const PORT_HEADER: &str = "x-taildrop-port";

pub fn build_http_client() -> Client {
    Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .build()
        .expect("failed to build reqwest client")
}

/// [`build_http_client`] that also announces this node's listen port on every request.
pub fn build_http_client_for_port(listen_port: u16) -> Client {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(PORT_HEADER, reqwest::header::HeaderValue::from(listen_port));
    Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .default_headers(headers)
        .build()
        .expect("failed to build reqwest client")
}

pub async fn probe_peer(client: &Client, addr: SocketAddr) -> Option<DeviceInfo> {
    let url = format!("http://{addr}/v1/info");
    let resp = client
        .get(&url)
        .timeout(Duration::from_millis(1200))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json::<DeviceInfo>().await.ok()
}

/// Fetch the peer gossip list from `addr`'s `GET /v1/peers` endpoint.
///
/// Older peers that do not expose `/v1/peers` simply return `None`.
pub async fn fetch_peer_gossip(client: &Client, addr: SocketAddr) -> Option<Vec<GossipPeer>> {
    let url = format!("http://{addr}/v1/peers");
    let resp = client
        .get(&url)
        .timeout(Duration::from_millis(1200))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json::<Vec<GossipPeer>>().await.ok()
}

pub async fn send_offer(
    client: &Client,
    addr: SocketAddr,
    offer: &OfferRequest,
) -> Result<OfferResponse> {
    let url = format!("http://{addr}/v1/offer");
    let resp = client
        .post(&url)
        .json(offer)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .with_context(|| format!("failed to send offer to {addr}"))?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        // A blocked sender gets a structured rejection body (HTTP 403). Surface it as
        // an `OfferResponse` so callers can report offer_rejected instead of unreachable.
        if let Ok(rejected) = serde_json::from_str::<OfferResponse>(&body)
            && rejected.status == OfferStatus::Rejected
        {
            return Ok(rejected);
        }
        return Err(anyhow!("peer {addr} rejected offer ({status}): {body}"));
    }

    resp.json::<OfferResponse>()
        .await
        .context("invalid offer response JSON")
}

/// Pull all files described in `offer` from `offer.sender_base_url` into `download_dir`.
pub async fn pull_offer_files(
    client: &Client,
    offer: &OfferRequest,
    download_dir: &Path,
    events: &broadcast::Sender<DropEvent>,
) -> Result<Vec<PathBuf>> {
    let files = match &offer.payload {
        OfferPayload::Files { files } => files,
        _ => return Ok(Vec::new()),
    };

    fs::create_dir_all(download_dir)
        .await
        .with_context(|| format!("failed to create download dir {}", download_dir.display()))?;

    let mut saved = Vec::with_capacity(files.len());
    for (index, file) in files.iter().enumerate() {
        let path = pull_single_file(client, offer, index, file, download_dir, events).await?;
        saved.push(path);
    }
    let base = offer.sender_base_url.trim_end_matches('/');
    let complete_url = format!("{base}/v1/transfers/{}/complete", offer.offer_id);
    let _ = client
        .post(&complete_url)
        .timeout(Duration::from_secs(3))
        .send()
        .await;
    Ok(saved)
}

async fn pull_single_file(
    client: &Client,
    offer: &OfferRequest,
    index: usize,
    file: &FileMeta,
    download_dir: &Path,
    events: &broadcast::Sender<DropEvent>,
) -> Result<PathBuf> {
    let safe_name = sanitize_filename(&file.name);
    // Not named after the file: a name near NAME_MAX would leave no room for the affixes.
    let part_path = download_dir.join(format!(".{}.{index}.part", offer.offer_id));
    let existing_len = match fs::metadata(&part_path).await {
        Ok(m) if m.len() <= file.size => m.len(),
        _ => 0,
    };

    let base = offer.sender_base_url.trim_end_matches('/');
    let url = format!("{base}/v1/transfers/{}/{}", offer.offer_id, file.id);

    let mut req = client.get(&url);
    if existing_len > 0 && existing_len < file.size {
        req = req.header(http::header::RANGE, format!("bytes={existing_len}-"));
    }

    let resp = req
        .send()
        .await
        .with_context(|| format!("failed to GET {url}"))?;
    let status = resp.status();
    if status == reqwest::StatusCode::CONFLICT {
        let _ = fs::remove_file(&part_path).await;
        return Err(anyhow!(
            "{safe_name}: the sender's file shrank since it was offered"
        ));
    }
    if !status.is_success() {
        return Err(anyhow!("transfer GET {url} failed with {status}"));
    }

    let resumed = status == reqwest::StatusCode::PARTIAL_CONTENT;
    if resumed {
        let content_range = resp
            .headers()
            .get(http::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        let requested = existing_len > 0 && existing_len < file.size;
        if !requested
            || !content_range.starts_with(&format!("bytes {existing_len}-"))
            || !content_range.ends_with(&format!("/{}", file.size))
        {
            let _ = fs::remove_file(&part_path).await;
            return Err(anyhow!(
                "{safe_name}: sender returned the wrong range ({content_range:?}) for a {} byte file",
                file.size
            ));
        }
    }
    let mut out = if resumed {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&part_path)
            .await?
    } else {
        OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&part_path)
            .await?
    };

    let mut transferred = if resumed { existing_len } else { 0 };
    let mut stream = resp.bytes_stream();
    let mut last_emitted = 0u64;

    while let Some(chunk) = stream.next().await {
        let chunk = chunk.with_context(|| {
            format!(
                "{safe_name}: transfer stopped after {transferred} of {} bytes",
                file.size
            )
        })?;
        if chunk.len() as u64 > file.size - transferred {
            drop(out);
            let _ = fs::remove_file(&part_path).await;
            return Err(anyhow!(
                "{safe_name}: sender sent more than the {} bytes offered",
                file.size
            ));
        }
        out.write_all(&chunk).await?;
        transferred += chunk.len() as u64;

        if transferred == file.size || transferred.saturating_sub(last_emitted) >= 64 * 1024 {
            last_emitted = transferred;
            let _ = events.send(DropEvent::TransferProgress(TransferProgress {
                offer_id: offer.offer_id,
                file_name: safe_name.clone(),
                transferred_bytes: transferred,
                total_bytes: file.size,
            }));
        }
    }
    out.flush().await?;
    drop(out);
    if transferred < file.size {
        return Err(anyhow!(
            "{safe_name}: transfer stopped after {transferred} of {} bytes",
            file.size
        ));
    }

    if let Some(expected_sha) = &file.sha256 {
        let actual_sha = hash_file(&part_path, file.size).await?;
        if !actual_sha.eq_ignore_ascii_case(expected_sha) {
            let _ = fs::remove_file(&part_path).await;
            return Err(anyhow!(
                "SHA-256 mismatch for {}: expected {expected_sha}, got {actual_sha}",
                file.name
            ));
        }
    }

    let final_path = claim_dest_path(download_dir, &safe_name).await?;
    fs::rename(&part_path, &final_path).await?;
    Ok(final_path)
}

/// SHA-256 of the first `len` bytes, so a file that is still growing hashes as it was offered.
pub async fn hash_file(path: &Path, len: u64) -> Result<String> {
    let f = fs::File::open(path)
        .await
        .with_context(|| format!("failed to open {} for hashing", path.display()))?;
    let mut f = f.take(len);
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    if f.limit() > 0 {
        return Err(anyhow!(
            "{} has less content than its size of {len} bytes",
            path.display()
        ));
    }
    // Files in /proc and some network mounts report no size, and would arrive empty.
    let mut f = f.into_inner();
    if len == 0 && f.read(&mut buf).await? > 0 && f.metadata().await?.len() == 0 {
        return Err(anyhow!(
            "{} has content but reports a size of 0 bytes",
            path.display()
        ));
    }
    Ok(hex::encode(hasher.finalize()))
}

pub fn sanitize_filename(name: &str) -> String {
    let base = Path::new(name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let cleaned: String = base
        .chars()
        .map(|c| match c {
            '/' | '\\' | '\0' => '_',
            _ => c,
        })
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "file".to_string()
    } else {
        cleaned
    }
}

/// Reserves a free destination for `filename` in `dir` (`name.ext`, then `name (1).ext`, …) by
/// creating it empty with `create_new`, so two transfers finishing together can never pick the
/// same path: the caller then renames its finished download onto the reservation.
pub(crate) async fn claim_dest_path(dir: &Path, filename: &str) -> Result<PathBuf> {
    let path = Path::new(filename);
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let ext = path.extension().and_then(|s| s.to_str());
    let candidates = std::iter::once(fit_name("", stem, "", ext))
        .chain((1..10_000).map(|i| fit_name("", stem, &format!(" ({i})"), ext)))
        .chain(std::iter::once_with(|| {
            fit_name(&format!("{}-", uuid::Uuid::new_v4()), stem, "", ext)
        }))
        .map(|name| dir.join(name));
    for candidate in candidates {
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
            .await
        {
            Ok(_) => return Ok(candidate),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("failed to create {}", candidate.display()));
            }
        }
    }
    Err(anyhow!(
        "no free file name for {filename} in {}",
        dir.display()
    ))
}

/// Longest file name, in bytes, that common filesystems accept.
const MAX_NAME_BYTES: usize = 255;

/// `{prefix}{stem}{suffix}.{ext}`, shortening `stem` to stay within [`MAX_NAME_BYTES`].
fn fit_name(prefix: &str, stem: &str, suffix: &str, ext: Option<&str>) -> String {
    let dot_ext = ext.map(|e| format!(".{e}")).unwrap_or_default();
    let room = MAX_NAME_BYTES.saturating_sub(prefix.len() + suffix.len() + dot_ext.len());
    let mut end = stem.len().min(room);
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    // An extension too long to keep is shortened along with the stem.
    if end == 0 && ext.is_some() {
        return fit_name(prefix, &format!("{stem}{dot_ext}"), suffix, None);
    }
    format!("{prefix}{}{suffix}{dot_ext}", &stem[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::DeviceIdentity;
    use axum::body::{Body, Bytes};
    use axum::response::Response;
    use uuid::Uuid;

    /// A sender that answers every GET with `status`, `content_range` and `chunks`, without a
    /// Content-Length, and the offer of one `size`-byte file pointing at it.
    async fn fake_sender(
        size: u64,
        status: u16,
        content_range: Option<&'static str>,
        chunks: &'static [&'static [u8]],
    ) -> OfferRequest {
        let app = axum::Router::new().fallback(move || async move {
            let stream = futures_util::stream::iter(
                chunks
                    .iter()
                    .map(|c| Ok::<_, std::io::Error>(Bytes::from_static(c))),
            );
            let mut response = Response::builder().status(status);
            if let Some(range) = content_range {
                response = response.header(http::header::CONTENT_RANGE, range);
            }
            response.body(Body::from_stream(stream)).unwrap()
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        let files = vec![FileMeta {
            id: Uuid::new_v4().to_string(),
            name: "f.bin".into(),
            size,
            sha256: None,
        }];
        OfferRequest::new_signed(
            &DeviceIdentity::ephemeral("fake"),
            format!("http://{addr}"),
            OfferPayload::Files { files },
        )
        .unwrap()
    }

    async fn pull(offer: &OfferRequest, dir: &Path) -> Result<Vec<PathBuf>> {
        let (events, _) = broadcast::channel(16);
        pull_offer_files(&build_http_client(), offer, dir, &events).await
    }

    fn is_empty(dir: &Path) -> bool {
        std::fs::read_dir(dir).unwrap().next().is_none()
    }

    #[tokio::test]
    async fn a_file_that_grows_before_hashing_hashes_as_offered() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("live.log");
        std::fs::write(&path, b"as offered, and more").unwrap();
        let hash = hash_file(&path, 10).await.unwrap();
        assert_eq!(hash, hex::encode(Sha256::digest(b"as offered")));
        assert!(hash_file(&path, 100).await.is_err());
        // An empty log that got its first line is fine; a file without a real size isn't.
        assert!(hash_file(&path, 0).await.is_ok());
        #[cfg(target_os = "linux")]
        assert!(hash_file(Path::new("/proc/version"), 0).await.is_err());
    }

    #[tokio::test]
    async fn more_than_the_offered_size_is_refused_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        let offer = fake_sender(10, 200, None, &[b"0123456789", b"extra"]).await;
        let err = pull(&offer, dir.path()).await.unwrap_err();
        assert!(err.to_string().contains("more than the 10 bytes"), "{err}");
        assert!(is_empty(dir.path()));
    }

    #[tokio::test]
    async fn less_than_the_offered_size_is_not_saved() {
        let dir = tempfile::tempdir().unwrap();
        let offer = fake_sender(10, 200, None, &[b"0123"]).await;
        let err = pull(&offer, dir.path()).await.unwrap_err();
        assert!(err.to_string().contains("after 4 of 10 bytes"), "{err}");
        assert!(!dir.path().join("f.bin").exists());
    }

    #[tokio::test]
    async fn resume_appends_only_the_requested_range() {
        for (range, saved) in [
            ("bytes 4-9/10", true),
            ("bytes 0-9/10", false),
            ("bytes 4-9/12", false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let offer = fake_sender(10, 206, Some(range), &[b"456789"]).await;
            let part = dir.path().join(format!(".{}.0.part", offer.offer_id));
            std::fs::write(&part, b"0123").unwrap();
            let result = pull(&offer, dir.path()).await;
            if saved {
                assert_eq!(std::fs::read(&result.unwrap()[0]).unwrap(), b"0123456789");
            } else {
                assert!(result.is_err(), "{range}");
                assert!(is_empty(dir.path()), "{range}");
            }
        }
    }

    #[tokio::test]
    async fn long_names_are_claimed_with_room_for_the_suffix() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            format!("{}.txt", "a".repeat(251)),
            format!("a{}.txt", "é".repeat(125)),
            "n".repeat(255),
            format!("a.{}", "e".repeat(253)),
            "w".repeat(600),
        ] {
            let first = claim_dest_path(dir.path(), &name).await.unwrap();
            let second = claim_dest_path(dir.path(), &name).await.unwrap();
            assert_ne!(first, second);
            for path in [&first, &second] {
                assert!(path.file_name().unwrap().len() <= MAX_NAME_BYTES);
            }
            let second = second.file_name().unwrap().to_str().unwrap();
            assert!(second.contains(" (1)"), "{second}");
            if name.ends_with(".txt") {
                assert!(second.ends_with(" (1).txt"), "{second}");
            }
        }
    }
}
