use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::path::Path;

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TailscalePeer {
    pub id: String,
    pub host_name: String,
    pub dns_name: String,
    pub os: String,
    pub ipv4: Option<Ipv4Addr>,
    pub online: bool,
    pub user_id: Option<u64>,
    pub is_self: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TailscaleStatus {
    pub backend_state: String,
    pub self_peer: Option<TailscalePeer>,
    pub peers: Vec<TailscalePeer>,
}

impl TailscaleStatus {
    /// Fail when Tailscale is logged out, awaiting approval or still starting. It then answers
    /// with an empty device list, which callers must not mistake for a tailnet without other devices.
    pub(crate) fn require_connected(self) -> Result<Self> {
        let running = self.backend_state.eq_ignore_ascii_case("running");
        if !running && (self.self_ipv4().is_none() || self.peers.is_empty()) {
            return Err(anyhow!(
                "Tailscale is not connected ({})",
                self.backend_state
            ));
        }
        Ok(self)
    }

    pub fn self_ipv4(&self) -> Option<Ipv4Addr> {
        self.self_peer.as_ref().and_then(|p| p.ipv4)
    }

    pub fn self_user_id(&self) -> Option<u64> {
        self.self_peer.as_ref().and_then(|p| p.user_id)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawStatus {
    #[serde(default)]
    backend_state: String,
    #[serde(rename = "Self")]
    self_node: Option<RawNode>,
    /// Ordered by key, so peers that tie in the sort below keep the same order every time.
    /// Go writes a nil map or pointer as `null`, which `serde(default)` alone would reject.
    peer: Option<BTreeMap<String, Option<RawNode>>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawNode {
    #[serde(rename = "ID", default)]
    id: String,
    #[serde(default)]
    host_name: String,
    #[serde(rename = "DNSName", default)]
    dns_name: String,
    #[serde(rename = "OS", default)]
    os: String,
    #[serde(rename = "TailscaleIPs")]
    tailscale_ips: Option<Vec<String>>,
    #[serde(default)]
    online: bool,
    #[serde(rename = "UserID")]
    user_id: Option<u64>,
}

fn convert_node(raw: RawNode, is_self: bool) -> TailscalePeer {
    let ipv4 = raw
        .tailscale_ips
        .iter()
        .flatten()
        .find_map(|ip| ip.parse::<Ipv4Addr>().ok());
    let dns_name = raw.dns_name.trim_end_matches('.').to_string();
    TailscalePeer {
        id: raw.id,
        host_name: raw.host_name,
        dns_name,
        os: raw.os,
        ipv4,
        online: raw.online || is_self,
        user_id: raw.user_id,
        is_self,
    }
}

/// Check whether an IPv4 address is in Tailscale's CGNAT range (`100.64.0.0/10`).
pub fn is_tailscale_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    a == 100 && (b & 0xC0) == 64
}

/// Detect the local device's Tailscale IPv4 (`100.64.0.0/10`) without needing `tailscaled.sock`
/// or the `tailscale` CLI (essential on Android where Tailscale runs as a sandboxed VPN app).
pub fn detect_tailscale_ipv4() -> Option<Ipv4Addr> {
    if let Ok(raw) = std::env::var("TAILDROP_LOCAL_IP")
        && let Ok(ip) = raw.trim().parse::<Ipv4Addr>()
        && is_tailscale_ipv4(ip)
    {
        return Some(ip);
    }

    // Connecting a UDP socket to Tailscale's Quad100 MagicDNS address does not send packets;
    // the kernel selects the Tailscale TUN interface's 100.64.0.0/10 source IP.
    let sock = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    sock.connect((Ipv4Addr::new(100, 100, 100, 100), 53)).ok()?;
    match sock.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(ip) if is_tailscale_ipv4(ip) => Some(ip),
        _ => None,
    }
}

/// Discover Tailscale status using LocalAPI Unix socket first, falling back to `tailscale status --json`.
pub async fn discover_status() -> Result<TailscaleStatus> {
    #[cfg(target_os = "android")]
    {
        return Err(anyhow!(
            "Tailscale LocalAPI is sandboxed on Android; add a desktop peer via + to discover tailnet peers"
        ));
    }

    #[cfg(all(unix, not(target_os = "android")))]
    {
        // `/var/run` is usually a link to `/run`; don't wait for the same socket twice.
        let mut tried = None;
        for sock in [
            "/run/tailscale/tailscaled.sock",
            "/var/run/tailscale/tailscaled.sock",
        ] {
            let Ok(path) = Path::new(sock).canonicalize() else {
                continue;
            };
            if tried.as_ref() == Some(&path) {
                continue;
            }
            if let Ok(status) = query_unix_socket(&path).await {
                return Ok(status);
            }
            tried = Some(path);
        }
    }

    #[cfg(not(target_os = "android"))]
    query_cli_status().await
}

#[cfg(unix)]
async fn query_unix_socket(socket_path: &Path) -> Result<TailscaleStatus> {
    use tokio::net::UnixStream;

    // HTTP/1.0, so the server can't chunk the body: it ends when the connection closes.
    let req = "GET /localapi/v0/status HTTP/1.0\r\nHost: local-tailscaled.sock\r\n\r\n";
    let exchange = async {
        let mut stream = UnixStream::connect(socket_path)
            .await
            .with_context(|| format!("failed to connect to {}", socket_path.display()))?;
        stream.write_all(req.as_bytes()).await?;
        let mut buf = Vec::new();
        stream.take(16 * 1024 * 1024).read_to_end(&mut buf).await?;
        anyhow::Ok(buf)
    };
    let buf = tokio::time::timeout(std::time::Duration::from_secs(5), exchange)
        .await
        .context("timed out waiting for tailscaled LocalAPI")??;

    let body = extract_http_body(&buf)?;
    parse_status_json(body)
}

async fn query_cli_status() -> Result<TailscaleStatus> {
    let output = Command::new("tailscale")
        .args(["status", "--json"])
        .output()
        .await
        .context("failed to execute `tailscale status --json`")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow!("tailscale status failed: {}", stderr.trim()));
    }
    parse_status_json(&output.stdout)
}

pub(crate) fn extract_http_body(raw: &[u8]) -> Result<&[u8]> {
    let sep = b"\r\n\r\n";
    let pos = raw
        .windows(sep.len())
        .position(|w| w == sep)
        .ok_or_else(|| anyhow!("malformed HTTP response from tailscaled"))?;
    let header = std::str::from_utf8(&raw[..pos]).unwrap_or_default();
    if !header.starts_with("HTTP/1.1 200") && !header.starts_with("HTTP/1.0 200") {
        let first_line = header.lines().next().unwrap_or("unknown");
        return Err(anyhow!("tailscaled LocalAPI returned {first_line}"));
    }
    Ok(&raw[pos + sep.len()..])
}

pub fn parse_status_json(bytes: &[u8]) -> Result<TailscaleStatus> {
    let raw: RawStatus = serde_json::from_slice(bytes).context("invalid tailscale status JSON")?;
    let self_peer = raw.self_node.map(|n| convert_node(n, true));
    let mut peers: Vec<TailscalePeer> = raw
        .peer
        .unwrap_or_default()
        .into_values()
        .flatten()
        .map(|n| convert_node(n, false))
        .collect();
    peers.sort_by(|a, b| {
        b.online
            .cmp(&a.online)
            .then_with(|| a.host_name.to_lowercase().cmp(&b.host_name.to_lowercase()))
    });
    Ok(TailscaleStatus {
        backend_state: raw.backend_state,
        self_peer,
        peers,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tailscale_status_json() {
        let sample = br#"{
            "BackendState": "Running",
            "Self": {
                "ID": "self-1",
                "HostName": "workstation",
                "DNSName": "workstation.tailnet.ts.net.",
                "OS": "linux",
                "TailscaleIPs": ["100.64.0.1", "fd7a::1"],
                "Online": true,
                "UserID": 42
            },
            "Peer": {
                "k1": {
                    "ID": "peer-1",
                    "HostName": "pixel-9",
                    "DNSName": "pixel-9.tailnet.ts.net.",
                    "OS": "android",
                    "TailscaleIPs": ["100.64.0.2"],
                    "Online": true,
                    "UserID": 42
                },
                "k2": {
                    "ID": "peer-2",
                    "HostName": "macbook",
                    "DNSName": "macbook.tailnet.ts.net.",
                    "OS": "macOS",
                    "TailscaleIPs": ["100.64.0.3"],
                    "Online": false,
                    "UserID": 42
                }
            }
        }"#;
        let st = parse_status_json(sample).unwrap();
        assert_eq!(st.backend_state, "Running");
        assert_eq!(st.self_ipv4(), Some(Ipv4Addr::new(100, 64, 0, 1)));
        assert_eq!(st.peers.len(), 2);
        assert_eq!(st.peers[0].host_name, "pixel-9");
        assert!(st.peers[0].online);
        assert_eq!(st.peers[1].host_name, "macbook");
        assert!(!st.peers[1].online);
    }

    #[test]
    fn treats_null_like_missing() {
        for json in [
            r#"{"BackendState": "Running", "Self": null, "Peer": null}"#,
            r#"{"Self": {"TailscaleIPs": null}, "Peer": {"k1": null}}"#,
            r#"{"Peer": {"k1": {"TailscaleIPs": null, "UserID": null}}}"#,
        ] {
            let st = parse_status_json(json.as_bytes()).expect(json);
            assert_eq!(st.self_ipv4(), None);
            assert!(st.peers.iter().all(|p| p.ipv4.is_none()));
        }
    }

    #[test]
    fn logged_out_is_not_an_empty_tailnet() {
        let status = |json: &str| parse_status_json(json.as_bytes()).unwrap();
        for (state, json) in [
            (
                "NeedsLogin",
                r#"{"BackendState": "NeedsLogin", "Self": {}, "Peer": null}"#,
            ),
            (
                "NeedsMachineAuth",
                r#"{"BackendState": "NeedsMachineAuth", "Self": {"TailscaleIPs": ["100.64.0.1"]}, "Peer": null}"#,
            ),
        ] {
            let err = status(json).require_connected().unwrap_err();
            assert!(err.to_string().contains(state), "{err}");
        }

        let alone = r#"{"BackendState": "Running", "Self": {"TailscaleIPs": ["100.64.0.1"]}, "Peer": null}"#;
        assert!(status(alone).require_connected().is_ok());
    }

    /// Answers one request on a throwaway socket the way Go's server does: chunked for
    /// HTTP/1.1, delimited by closing the connection for HTTP/1.0.
    #[cfg(unix)]
    async fn query_fake_socket(status: &str, body: &str) -> Result<TailscaleStatus> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tailscaled.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let (status, body) = (status.to_string(), body.to_string());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut req = Vec::new();
            while !req.ends_with(b"\r\n\r\n") {
                req.push(stream.read_u8().await.unwrap());
            }
            let reply = if String::from_utf8_lossy(&req).contains(" HTTP/1.1\r\n") {
                let len = body.len();
                format!(
                    "HTTP/1.1 {status}\r\nTransfer-Encoding: chunked\r\n\r\n{len:x}\r\n{body}\r\n0\r\n\r\n"
                )
            } else {
                format!("HTTP/1.0 {status}\r\n\r\n{body}")
            };
            stream.write_all(reply.as_bytes()).await.unwrap();
        });
        let result = query_unix_socket(&path).await;
        server.await.unwrap();
        result
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reads_status_from_local_api_socket() {
        let st = query_fake_socket("200 OK", r#"{"BackendState": "Running"}"#)
            .await
            .unwrap();
        assert_eq!(st.backend_state, "Running");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rejects_non_200_from_local_api() {
        let err = query_fake_socket("403 Forbidden", "{}").await.unwrap_err();
        assert!(err.to_string().contains("403"), "{err}");
    }
}
