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
    for file in files {
        let path = pull_single_file(client, offer, file, download_dir, events).await?;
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
    file: &FileMeta,
    download_dir: &Path,
    events: &broadcast::Sender<DropEvent>,
) -> Result<PathBuf> {
    let safe_name = sanitize_filename(&file.name);
    let part_path = download_dir.join(format!(".{}.{}.part", offer.offer_id, safe_name));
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
    if !status.is_success() {
        return Err(anyhow!("transfer GET {url} failed with {status}"));
    }

    let resumed = status == reqwest::StatusCode::PARTIAL_CONTENT && existing_len > 0;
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
        let chunk = chunk.context("error reading transfer stream")?;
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

    if let Some(expected_sha) = &file.sha256 {
        let actual_sha = hash_file(&part_path).await?;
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

pub async fn hash_file(path: &Path) -> Result<String> {
    let mut f = fs::File::open(path)
        .await
        .with_context(|| format!("failed to open {} for hashing", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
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
    let candidates = std::iter::once(dir.join(filename))
        .chain((1..10_000).map(|i| match ext {
            Some(e) => dir.join(format!("{stem} ({i}).{e}")),
            None => dir.join(format!("{stem} ({i})")),
        }))
        .chain(std::iter::once(dir.join(format!(
            "{}-{}",
            uuid::Uuid::new_v4(),
            filename
        ))));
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
