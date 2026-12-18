//! Where the app's Taildrop node lives.
//!
//! On desktop Unix, a `taildrop daemon` (usually the installed user service) may already own
//! the listener port. The app then drives that daemon over its control socket instead of
//! starting a second node that would fail to bind. With no daemon, the app runs its own node
//! in-process, as before. Android always runs its own node.

use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use taildrop_core::{DropEvent, DropRecord, NodeConfig, OfferResponse, PeerStatus, TaildropNode};
use tokio::sync::broadcast::{self, error::RecvError};

#[cfg(daemon_backend)]
use taildrop_core::control::{ControlClient, ControlEvent, ControlEventStream};

/// How long to keep retrying a daemon that went away before taking the port ourselves.
/// Covers `systemctl --user restart` and the service's `RestartSec=5`.
#[cfg(daemon_backend)]
pub(crate) const DAEMON_RECONNECT_GRACE: Duration = Duration::from_secs(15);
#[cfg(daemon_backend)]
const DAEMON_RETRY_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Clone)]
pub(crate) enum Backend {
    Local(Arc<TaildropNode>),
    #[cfg(daemon_backend)]
    Daemon(Arc<Daemon>),
}

#[cfg(daemon_backend)]
pub(crate) struct Daemon {
    socket: PathBuf,
}

pub(crate) struct Summary {
    pub device_name: String,
    pub listen_addr: SocketAddr,
    pub tailscale_ip: Option<Ipv4Addr>,
}

pub(crate) fn control_socket_path() -> PathBuf {
    taildrop_core::control::default_control_socket_path(
        &taildrop_core::identity::default_config_dir(),
    )
}

/// Use a running daemon if one answers, otherwise start an in-process node.
///
/// When the background service is installed, the daemon owns the Taildrop port: the app
/// only ever waits for it, so a tray app started at login (or left running across
/// `taildrop service stop`) never holds the port and blocks the service. Without the
/// service, a daemon that stays away for `grace` is replaced by an in-process node.
/// `on_wait` runs once, with a message for the UI, when the app starts waiting.
pub(crate) async fn connect(
    socket: &std::path::Path,
    grace: Duration,
    on_wait: impl FnOnce(String),
) -> Result<Backend> {
    #[cfg(daemon_backend)]
    {
        let started = tokio::time::Instant::now();
        let mut on_wait = Some(on_wait);
        loop {
            if let Some(daemon) = try_daemon(socket).await {
                return Ok(daemon);
            }
            let service = service_unit_installed();
            if !service && started.elapsed() >= grace {
                break;
            }
            if let Some(on_wait) = on_wait.take() {
                on_wait(if service {
                    "Waiting for the Taildrop service. Start it with `taildrop service start`."
                        .to_string()
                } else {
                    "Lost the Taildrop daemon. Reconnecting…".to_string()
                });
            }
            tokio::time::sleep(DAEMON_RETRY_INTERVAL).await;
        }
    }
    #[cfg(not(daemon_backend))]
    let _ = (grace, on_wait);

    match TaildropNode::start(NodeConfig::default()).await {
        Ok(node) => Ok(Backend::Local(Arc::new(node))),
        Err(err) if is_addr_in_use(&err) => {
            // A daemon may have bound the port but not opened its socket yet.
            #[cfg(daemon_backend)]
            for _ in 0..6 {
                tokio::time::sleep(DAEMON_RETRY_INTERVAL).await;
                if let Some(daemon) = try_daemon(socket).await {
                    return Ok(daemon);
                }
            }
            Err(err.context(format!(
                "the Taildrop port is in use, and no Taildrop daemon answers at {}",
                socket.display()
            )))
        }
        Err(err) => Err(err),
    }
}

/// Whether `taildrop service install` has put a user service in place. Mirrors the CLI's
/// unit paths.
#[cfg(daemon_backend)]
fn service_unit_installed() -> bool {
    let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) else {
        return false;
    };
    let home = PathBuf::from(home);
    #[cfg(target_os = "macos")]
    let unit = home.join("Library/LaunchAgents/dev.hvnxdr.taildrop.plist");
    #[cfg(not(target_os = "macos"))]
    let unit = home.join(".config/systemd/user/taildrop.service");
    unit.exists()
}

#[cfg(daemon_backend)]
async fn try_daemon(socket: &std::path::Path) -> Option<Backend> {
    let mut client = ControlClient::connect(socket).await.ok()?;
    match client.status().await {
        Ok(status) => {
            tracing::info!(
                socket = %socket.display(),
                listen_addr = %status.listen_addr,
                "using the running Taildrop daemon"
            );
            Some(Backend::Daemon(Arc::new(Daemon {
                socket: socket.to_path_buf(),
            })))
        }
        Err(err) => {
            tracing::warn!(socket = %socket.display(), "Taildrop daemon socket didn't answer: {err:#}");
            None
        }
    }
}

fn is_addr_in_use(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::AddrInUse)
    })
}

#[cfg(daemon_backend)]
impl Daemon {
    /// One connection per request: requests run concurrently and a slow send never blocks
    /// another, and a restarted daemon is picked up without extra state.
    async fn client(&self) -> Result<ControlClient> {
        ControlClient::connect(&self.socket).await
    }
}

impl Backend {
    pub(crate) fn is_daemon(&self) -> bool {
        match self {
            Backend::Local(_) => false,
            #[cfg(daemon_backend)]
            Backend::Daemon(_) => true,
        }
    }

    pub(crate) async fn summary(&self) -> Result<Summary> {
        match self {
            Backend::Local(node) => Ok(Summary {
                device_name: node.identity.name.clone(),
                listen_addr: node.listen_addr,
                tailscale_ip: node.tailscale_ip().await,
            }),
            #[cfg(daemon_backend)]
            Backend::Daemon(d) => {
                let status = d.client().await?.status().await?;
                Ok(Summary {
                    device_name: status.device_name,
                    listen_addr: status.listen_addr,
                    tailscale_ip: status.tailscale_ip,
                })
            }
        }
    }

    pub(crate) async fn peers(&self) -> Result<Vec<PeerStatus>> {
        match self {
            Backend::Local(node) => Ok(node.peers().await),
            #[cfg(daemon_backend)]
            Backend::Daemon(d) => d.client().await?.list_peers(0, false).await,
        }
    }

    pub(crate) async fn refresh_peers(&self, port: u16) -> Result<Vec<PeerStatus>> {
        match self {
            Backend::Local(node) => node.refresh_peers(port).await,
            #[cfg(daemon_backend)]
            Backend::Daemon(d) => d.client().await?.list_peers(port, true).await,
        }
    }

    pub(crate) async fn tailscale_ip(&self) -> Option<Ipv4Addr> {
        match self {
            Backend::Local(node) => node.tailscale_ip().await,
            #[cfg(daemon_backend)]
            Backend::Daemon(_) => self.summary().await.ok()?.tailscale_ip,
        }
    }

    /// The node's records; empty when the daemon can't be reached (merging empty is a no-op).
    pub(crate) async fn records(&self) -> Vec<DropRecord> {
        match self {
            Backend::Local(node) => node.records().await,
            #[cfg(daemon_backend)]
            Backend::Daemon(d) => {
                let result = async { d.client().await?.list_history(None).await }.await;
                result.unwrap_or_else(|err| {
                    tracing::warn!("couldn't read records from the daemon: {err:#}");
                    Vec::new()
                })
            }
        }
    }

    pub(crate) async fn add_peer(&self, target: &str) -> Result<PeerStatus> {
        match self {
            Backend::Local(node) => node.add_manual_peer(target).await,
            #[cfg(daemon_backend)]
            Backend::Daemon(d) => d.client().await?.add_peer(target).await,
        }
    }

    pub(crate) async fn send_files(
        &self,
        peer_addr: SocketAddr,
        peer_name: String,
        paths: Vec<PathBuf>,
    ) -> Result<OfferResponse> {
        match self {
            Backend::Local(node) => node.send_files(peer_addr, peer_name, paths).await,
            #[cfg(daemon_backend)]
            Backend::Daemon(d) => {
                // The daemon runs as this user on this machine, but may have another working
                // directory, so hand it absolute paths.
                let paths = paths.into_iter().map(absolute).collect();
                d.client()
                    .await?
                    .send_files(peer_addr, peer_name, paths)
                    .await
            }
        }
    }

    pub(crate) async fn send_link(
        &self,
        peer_addr: SocketAddr,
        peer_name: String,
        url: String,
        title: Option<String>,
    ) -> Result<OfferResponse> {
        match self {
            Backend::Local(node) => node.send_link(peer_addr, peer_name, url, title).await,
            #[cfg(daemon_backend)]
            Backend::Daemon(d) => {
                d.client()
                    .await?
                    .send_link(peer_addr, peer_name, url, title)
                    .await
            }
        }
    }

    pub(crate) async fn send_text(
        &self,
        peer_addr: SocketAddr,
        peer_name: String,
        text: String,
    ) -> Result<OfferResponse> {
        match self {
            Backend::Local(node) => node.send_text(peer_addr, peer_name, text).await,
            #[cfg(daemon_backend)]
            Backend::Daemon(d) => {
                d.client()
                    .await?
                    .send_text(peer_addr, peer_name, text)
                    .await
            }
        }
    }

    pub(crate) async fn accept_offer(&self, offer_id: uuid::Uuid) -> Result<()> {
        match self {
            Backend::Local(node) => node.accept_offer(offer_id).await,
            #[cfg(daemon_backend)]
            Backend::Daemon(d) => d.client().await?.accept_offer(offer_id).await,
        }
    }

    pub(crate) async fn reject_offer(&self, offer_id: uuid::Uuid) -> Result<()> {
        match self {
            Backend::Local(node) => node.reject_offer(offer_id).await,
            #[cfg(daemon_backend)]
            Backend::Daemon(d) => d.client().await?.reject_offer(offer_id).await,
        }
    }

    pub(crate) async fn events(&self) -> Result<Events> {
        match self {
            Backend::Local(node) => Ok(Events::Local(node.subscribe())),
            #[cfg(daemon_backend)]
            Backend::Daemon(d) => Ok(Events::Daemon(d.client().await?.subscribe_events().await?)),
        }
    }
}

#[cfg(daemon_backend)]
fn absolute(path: PathBuf) -> PathBuf {
    std::path::absolute(&path).unwrap_or(path)
}

pub(crate) enum Events {
    Local(broadcast::Receiver<DropEvent>),
    #[cfg(daemon_backend)]
    Daemon(ControlEventStream),
}

#[allow(clippy::large_enum_variant)] // short-lived, moved straight to its handler
pub(crate) enum EventItem {
    Event(DropEvent),
    /// Some events were dropped; the caller should resync records.
    Lagged(u64),
    /// The stream ended: the node shut down or the daemon went away.
    Closed,
}

impl Events {
    pub(crate) async fn next(&mut self) -> EventItem {
        match self {
            Events::Local(rx) => match rx.recv().await {
                Ok(event) => EventItem::Event(event),
                Err(RecvError::Lagged(skipped)) => EventItem::Lagged(skipped),
                Err(RecvError::Closed) => EventItem::Closed,
            },
            #[cfg(daemon_backend)]
            Events::Daemon(stream) => loop {
                match stream.next_event().await {
                    Ok(Some(ControlEvent::Lagged { skipped })) => {
                        return EventItem::Lagged(skipped);
                    }
                    Ok(Some(event)) => {
                        if let Some(event) = event.into_drop_event() {
                            return EventItem::Event(event);
                        }
                    }
                    Ok(None) => return EventItem::Closed,
                    Err(err) => {
                        tracing::warn!("daemon event stream failed: {err:#}");
                        return EventItem::Closed;
                    }
                }
            },
        }
    }
}

#[cfg(all(test, daemon_backend))]
mod tests {
    use super::*;
    use std::net::IpAddr;

    async fn test_node(name: &str, dir: &std::path::Path) -> TaildropNode {
        TaildropNode::start(NodeConfig {
            bind_addr: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            port: 0,
            config_dir: dir.join("config"),
            download_dir: dir.join("downloads"),
            device_name: Some(name.into()),
            auto_accept_default: true,
            ephemeral_identity: true,
            tailscale_discovery: false,
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn drives_a_running_daemon_and_reports_when_it_goes_away() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon = test_node("daemon", &tmp.path().join("d")).await;
        let peer = test_node("peer", &tmp.path().join("p")).await;
        let socket = tmp.path().join("control.sock");
        let server = taildrop_core::control::start_control_server(daemon.clone(), socket.clone())
            .await
            .unwrap();

        let backend = connect(&socket, Duration::ZERO, |m| panic!("waited: {m}"))
            .await
            .unwrap();
        assert!(backend.is_daemon());
        let summary = backend.summary().await.unwrap();
        assert_eq!(summary.device_name, "daemon");
        assert_eq!(summary.listen_addr, daemon.listen_addr);

        let mut events = backend.events().await.unwrap();
        backend
            .add_peer(&peer.listen_addr.to_string())
            .await
            .unwrap();
        assert!(
            backend
                .peers()
                .await
                .unwrap()
                .iter()
                .any(|p| p.addr == peer.listen_addr)
        );

        // A drop arriving at the daemon reaches the app as a node event.
        let sent = peer
            .send_text(daemon.listen_addr, "daemon".into(), "hello".into())
            .await
            .unwrap();
        let received = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let EventItem::Event(DropEvent::OfferAutoAccepted(offer)) = events.next().await {
                    return offer.offer_id;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(received, sent.offer_id);

        // Sends go out through the daemon, with relative paths made absolute.
        let file = tmp.path().join("note.txt");
        std::fs::write(&file, b"x").unwrap();
        let out = backend
            .send_files(peer.listen_addr, "peer".into(), vec![file])
            .await
            .unwrap();
        assert!(
            backend
                .records()
                .await
                .iter()
                .any(|r| r.offer_id == out.offer_id)
        );

        drop(server);
        let closed = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let EventItem::Closed = events.next().await {
                    return;
                }
            }
        })
        .await;
        assert!(
            closed.is_ok(),
            "event stream should end when the daemon stops"
        );
    }
}
