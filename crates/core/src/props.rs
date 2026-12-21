//! Property tests (tear-pbt). Each property states a rule that must hold for every generated
//! input, against the real code. Run with `cargo test -p taildrop-core props`; a failure prints
//! a `PBT_REPLAY=tpbt2_…` command that reproduces it exactly.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Component, Path};
use std::sync::{Arc, OnceLock};

use tear_pbt::prelude::*;
use tokio::sync::{RwLock, broadcast};
use uuid::Uuid;

use crate::client::{claim_dest_path, sanitize_filename};
use crate::identity::{DeviceIdentity, TrustStore};
use crate::known_peers::KnownPeersStore;
use crate::protocol::{FileMeta, GossipPeer, OfferPayload, OfferRequest, format_bytes};
use crate::saved_peers::SavedPeersStore;
use crate::server::{OutgoingFile, ServerState, parse_byte_range, start_server};
use crate::tailscale::{extract_http_body, parse_status_json};

// ---------------------------------------------------------------------------------------------
// Generators

/// Characters a hostile or careless sender might put in a file name.
fn nasty_char() -> Gen<char> {
    gens::frequency([
        (
            4,
            gens::constant_from(['.', '/', '\\', '\0', ' ', ':', '~']),
        ),
        (4, gens::char_from(Charset::Alphanumeric)),
        (1, gens::char()),
    ])
}

fn nasty_name() -> Gen<String> {
    gens::one_of([
        gens::string_of(nasty_char(), 0..=12),
        gens::constant_from([
            "..",
            ".",
            "",
            "/",
            "../../etc/passwd",
            "..\\..\\boot.ini",
            "a/../..",
            "/etc/shadow",
            "foo/..",
            "./",
            "...",
            "\0",
            "C:\\Windows\\x.dll",
        ])
        .map(str::to_owned),
    ])
}

fn small_string() -> Gen<String> {
    gens::string().max_len(16)
}

fn payload() -> Gen<OfferPayload> {
    let file = gens::tuple((
        gens::alphanumeric().max_len(8),
        small_string(),
        gens::u64_range(0..=u64::MAX),
        gens::option(gens::alphanumeric().max_len(64)),
    ))
    .map(|(id, name, size, sha256)| FileMeta {
        id,
        name,
        size,
        sha256,
    });
    gens::one_of([
        gens::tuple((small_string(), gens::option(small_string())))
            .map(|(url, title)| OfferPayload::Link { url, title }),
        small_string().map(|text| OfferPayload::Text { text }),
        gens::vec(file, 0..=3).map(|files| OfferPayload::Files { files }),
    ])
}

/// Addresses from a small pool, so the same device shows up again and again.
fn pool_addr(max: u16) -> Gen<SocketAddr> {
    gens::u16_range(0..=max)
        .map(|i| SocketAddr::new(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)), 7000 + i))
}

fn identity() -> &'static DeviceIdentity {
    static ID: OnceLock<DeviceIdentity> = OnceLock::new();
    ID.get_or_init(|| DeviceIdentity::ephemeral("prop-sender"))
}

// ---------------------------------------------------------------------------------------------
// File names from the wire

/// Whatever name a peer sends, the receiver writes exactly one plain file name directly inside
/// its download directory: no separators, no `..`, nothing empty.
#[tear_pbt::test]
fn sanitized_names_never_leave_the_download_dir() {
    property(nasty_name(), |cx, name| {
        cx.collect(if name.contains('/') || name.contains('\\') {
            "has separator"
        } else {
            "flat"
        });
        let safe = sanitize_filename(&name);
        prop_assert!(!safe.is_empty(), "empty name for {name:?}");
        prop_assert!(
            safe != "." && safe != "..",
            "dot name {safe:?} for {name:?}"
        );
        prop_assert!(
            !safe.contains(['/', '\\', '\0']),
            "separator kept in {safe:?}"
        );

        let dir = Path::new("/downloads");
        let joined = dir.join(&safe);
        prop_assert_eq!(joined.parent(), Some(dir), "{name:?} → {safe:?} escapes");
        let comps: Vec<_> = Path::new(&safe).components().collect();
        prop_assert!(
            matches!(comps.as_slice(), [Component::Normal(_)]),
            "{safe:?} is not one normal component"
        );
        prop_assert_eq!(sanitize_filename(&safe), safe.clone(), "not idempotent");
    })
    .example("../../etc/passwd".to_owned())
    .example("..".to_owned())
    .check();
}

/// An already-safe name is left alone, so the user sees the sender's file name.
#[tear_pbt::test]
fn plain_names_are_kept() {
    let plain = gens::string_of(
        gens::frequency([
            (6, gens::char_from(Charset::Alphanumeric)),
            (2, gens::constant_from(['.', ' ', '-', '_', '(', ')'])),
            (1, gens::char()),
        ]),
        1..=16,
    )
    .filter_with_tries(64, |s| {
        s != "." && s != ".." && !s.contains(['/', '\\', '\0'])
    });
    property(plain, |_cx, name| {
        prop_assert_eq!(sanitize_filename(&name), name);
    })
    .check();
}

fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap()
    })
}

const DEST_POOL: [&str; 8] = [
    "a.txt",
    "a (1).txt",
    "a (2).txt",
    "a",
    "a (1)",
    ".hidden",
    "x.tar.gz",
    "x.tar (1).gz",
];

/// A claimed destination never was an existing file, stays in the directory and keeps the
/// extension, and now exists, reserved for the caller.
#[tear_pbt::test]
fn claimed_destinations_never_overwrite() {
    let existing = gens::vec(gens::constant_from(DEST_POOL), 0..=8);
    let wanted = gens::constant_from(DEST_POOL);
    property((existing, wanted), |cx, (existing, wanted)| {
        let tmp = tempfile::tempdir().unwrap();
        for name in &existing {
            std::fs::write(tmp.path().join(name), b"taken").unwrap();
        }
        cx.collect(if existing.contains(&wanted) {
            "collides"
        } else {
            "free"
        });
        let dest = runtime()
            .block_on(claim_dest_path(tmp.path(), wanted))
            .unwrap();
        let name = dest.file_name().unwrap().to_str().unwrap();
        prop_assert!(!existing.contains(&name), "{name} already existed");
        prop_assert_eq!(
            std::fs::read(&dest).unwrap(),
            Vec::<u8>::new(),
            "not a fresh reservation"
        );
        prop_assert_eq!(dest.parent(), Some(tmp.path()));
        let ext = |p: &Path| p.extension().map(|e| e.to_owned());
        prop_assert_eq!(ext(&dest), ext(Path::new(wanted)), "extension changed");
    })
    .check();
}

/// Transfers that finish together each get their own destination, even with the same name.
#[tear_pbt::test(runs = 50)]
fn concurrent_claims_get_distinct_paths() {
    let names = gens::vec(
        gens::constant_from(["photo.jpg", "photo (1).jpg", "notes"]),
        2..=6,
    );
    property(names, |_cx, names| {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let paths = runtime().block_on(async {
            let tasks: Vec<_> = names
                .iter()
                .map(|n| {
                    let (dir, n) = (dir.clone(), *n);
                    tokio::spawn(async move { claim_dest_path(&dir, n).await.unwrap() })
                })
                .collect();
            let mut out = Vec::new();
            for t in tasks {
                out.push(t.await.unwrap());
            }
            out
        });
        let distinct: HashSet<_> = paths.iter().collect();
        prop_assert_eq!(distinct.len(), names.len(), "shared paths: {paths:?}");
        prop_assert_eq!(std::fs::read_dir(&dir).unwrap().count(), names.len());
    })
    .check();
}

// ---------------------------------------------------------------------------------------------
// HTTP Range: the pure parser, then the real server

/// A parsed range never reaches past the end of the file, and a well-formed one is kept.
#[tear_pbt::test]
fn parsed_ranges_stay_inside_the_file() {
    let n = || gens::u64_range(0..=12);
    let header = gens::one_of([
        gens::tuple((n(), n())).map(|(a, b)| format!("bytes={a}-{b}")),
        n().map(|a| format!("bytes={a}-")),
        n().map(|b| format!("bytes=-{b}")),
        gens::tuple((n(), n(), n())).map(|(a, b, c)| format!("bytes={a}-{b}, {c}-")),
        gens::ascii_printable().max_len(16),
    ]);
    property((header, n()), |cx, (header, total)| {
        let parsed = parse_byte_range(&header, total);
        cx.collect(if parsed.is_some() {
            "parsed"
        } else {
            "ignored"
        });
        if let Some((start, end)) = parsed
            && total > 0
        {
            prop_assert!(end < total, "{header:?} on {total} bytes gave end {end}");
            let _ = start;
        }
        if let Some((a, b)) = header
            .strip_prefix("bytes=")
            .and_then(|r| r.split_once('-'))
            .and_then(|(a, b)| Some((a.parse::<u64>().ok()?, b.parse::<u64>().ok()?)))
            && a <= b
            && b < total
        {
            prop_assert_eq!(parsed, Some((a, b)), "{header:?}");
        }
    })
    .check();
}

struct RangeServer {
    rt: tokio::runtime::Runtime,
    addr: SocketAddr,
    state: ServerState,
    client: reqwest::Client,
}

fn range_server() -> &'static RangeServer {
    static SERVER: OnceLock<RangeServer> = OnceLock::new();
    SERVER.get_or_init(|| {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let state = ServerState {
            identity: identity().clone(),
            listen_port: 0,
            tailscale_user_id: Arc::new(RwLock::new(None)),
            download_dir: std::env::temp_dir(),
            auto_accept_default: false,
            trust_store: Arc::new(RwLock::new(TrustStore::in_memory())),
            outgoing_files: Default::default(),
            outgoing_remaining: Default::default(),
            completed_outgoing: Default::default(),
            active_incoming_pulls: Default::default(),
            active_outgoing_streams: Default::default(),
            last_outgoing_activity_ms: Default::default(),
            pending_incoming: Default::default(),
            pending_outgoing: Default::default(),
            gossip_peers: Default::default(),
            learned_peers: Default::default(),
            http_client: reqwest::Client::new(),
            events: broadcast::channel(16).0,
        };
        let (addr, _) = rt
            .block_on(start_server((Ipv4Addr::LOCALHOST, 0).into(), state.clone()))
            .unwrap();
        RangeServer {
            rt,
            addr,
            state,
            client: reqwest::Client::new(),
        }
    })
}

/// Through the real axum server and a real HTTP client: whatever Range a receiver asks for,
/// a 206 carries exactly the bytes its Content-Range names, a 200 carries the whole file, and a
/// satisfiable `bytes=a-b` is honoured. This is what resumed downloads stand on.
#[tear_pbt::test(runs = 60)]
fn served_ranges_carry_exactly_the_named_bytes() {
    let n = || gens::u64_range(0..=24);
    let header = gens::option(gens::one_of([
        gens::tuple((n(), n())).map(|(a, b)| format!("bytes={a}-{b}")),
        n().map(|a| format!("bytes={a}-")),
        n().map(|b| format!("bytes=-{b}")),
        gens::ascii_printable().max_len(12),
    ]));
    property((gens::bytes_len(0..=20), header), |cx, (data, header)| {
        let srv = range_server();
        let offer_id = Uuid::new_v4();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        std::fs::write(&path, &data).unwrap();
        let (status, content_range, body) = srv.rt.block_on(async {
            srv.state.outgoing_files.write().await.insert(
                (offer_id, "f".into()),
                OutgoingFile {
                    path,
                    size: data.len() as u64,
                    file_name: "f".into(),
                },
            );
            let url = format!("http://{}/v1/transfers/{offer_id}/f", srv.addr);
            let mut req = srv.client.get(url);
            if let Some(h) = &header {
                req = req.header(reqwest::header::RANGE, h);
            }
            let resp = req.send().await.unwrap();
            let status = resp.status().as_u16();
            let cr = resp
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .map(|v| v.to_str().unwrap().to_owned());
            (status, cr, resp.bytes().await.unwrap().to_vec())
        });
        cx.collect(status.to_string());
        match status {
            200 => prop_assert_eq!(body, data, "200 must carry the whole file"),
            206 => {
                let cr = content_range.expect("206 without Content-Range");
                let (range, total) = cr
                    .strip_prefix("bytes ")
                    .and_then(|r| r.split_once('/'))
                    .expect("malformed Content-Range");
                let (s, e) = range.split_once('-').unwrap();
                let (s, e): (usize, usize) = (s.parse().unwrap(), e.parse().unwrap());
                prop_assert_eq!(total.parse::<usize>().unwrap(), data.len());
                prop_assert!(s <= e && e < data.len(), "{cr} on {} bytes", data.len());
                prop_assert_eq!(body, data[s..=e].to_vec(), "{cr}");
            }
            416 => prop_assert_eq!(content_range, Some(format!("bytes */{}", data.len()))),
            other => prop_assert!(false, "unexpected status {other} for {header:?}"),
        }
        // A satisfiable explicit range must be honoured, not ignored.
        if let Some((a, b)) = header
            .as_deref()
            .and_then(|h| h.strip_prefix("bytes="))
            .and_then(|r| r.split_once('-'))
            .and_then(|(a, b)| Some((a.parse::<usize>().ok()?, b.parse::<usize>().ok()?)))
            && a <= b
            && b < data.len()
        {
            prop_assert_eq!(status, 206, "{header:?} on {} bytes", data.len());
        }
    })
    .check();
}

// ---------------------------------------------------------------------------------------------
// Signed offers

/// A signed offer still verifies after it crosses the wire as JSON, whatever it carries.
#[tear_pbt::test]
fn signed_offers_survive_the_wire() {
    property((small_string(), payload()), |cx, (base_url, payload)| {
        cx.collect(match &payload {
            OfferPayload::Link { .. } => "link",
            OfferPayload::Text { .. } => "text",
            OfferPayload::Files { .. } => "files",
        });
        let offer = OfferRequest::new_signed(identity(), base_url, payload).unwrap();
        let wire = serde_json::to_string(&offer).unwrap();
        let received: OfferRequest = serde_json::from_str(&wire).unwrap();
        prop_assert!(received.verify().is_ok(), "{wire}");
    })
    .check();
}

/// Changing any one signed field after signing makes the offer fail verification.
#[tear_pbt::test]
fn tampered_offers_are_rejected() {
    property(
        (payload(), gens::u8_range(0..=8), small_string()),
        |cx, (payload, field, junk)| {
            let mut offer =
                OfferRequest::new_signed(identity(), "http://100.64.0.1:7331".into(), payload)
                    .unwrap();
            let junk = format!("{junk}!");
            let tag = match field {
                0 => {
                    offer.offer_id = Uuid::from_u128(offer.offer_id.as_u128() ^ 1);
                    "offer_id"
                }
                1 => {
                    offer.sender_device_id.push_str(&junk);
                    "device_id"
                }
                2 => {
                    offer.sender_name.push_str(&junk);
                    "name"
                }
                3 => {
                    offer.sender_os.push_str(&junk);
                    "os"
                }
                4 => {
                    offer.sender_public_key_b64 =
                        DeviceIdentity::ephemeral("mallory").public_key_b64();
                    "public_key"
                }
                5 => {
                    offer.sender_base_url = format!("http://evil/{junk}");
                    "base_url"
                }
                6 => {
                    offer.timestamp_unix = offer.timestamp_unix.wrapping_add(1);
                    "timestamp"
                }
                7 => {
                    offer.payload = OfferPayload::Text { text: junk };
                    "payload"
                }
                _ => {
                    let other = DeviceIdentity::ephemeral("mallory");
                    offer.signature_b64 = other.sign(b"something else");
                    "signature"
                }
            };
            cx.collect(tag);
            prop_assert!(offer.verify().is_err(), "tampered {tag} still verifies");
        },
    )
    .check();
}

// ---------------------------------------------------------------------------------------------
// Device caches

fn gossip_peer() -> Gen<GossipPeer> {
    gens::tuple((
        pool_addr(299),
        gens::constant_from(["pixel", "mac", "nas"]),
        gens::bool(),
    ))
    .map(|(addr, name, online)| GossipPeer {
        name: name.into(),
        dns_name: format!("{name}.ts.net."),
        os: "linux".into(),
        addr,
        online,
    })
}

/// Gossip batches, optionally after one big batch that fills the cache close to its cap.
fn gossip_batches() -> Gen<Vec<Vec<GossipPeer>>> {
    let batch = gens::vec(gossip_peer(), 0..=40);
    let warmup = gens::option(gens::u16_range(200..=299));
    gens::tuple((warmup, gens::vec(batch, 1..=4))).map(|(warmup, mut batches)| {
        if let Some(n) = warmup {
            let big = (0..=n)
                .map(|i| GossipPeer {
                    name: format!("d{i}"),
                    dns_name: String::new(),
                    os: "linux".into(),
                    addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)), 7000 + i),
                    online: true,
                })
                .collect();
            batches.insert(0, big);
        }
        batches
    })
}

/// Feeds every batch to a store on disk; returns its list, the list a fresh load reads, and
/// the raw entries in `known_peers.json`.
fn remember_all(
    batches: &[Vec<GossipPeer>],
) -> (Vec<GossipPeer>, Vec<GossipPeer>, Vec<GossipPeer>) {
    let tmp = tempfile::tempdir().unwrap();
    let mut store = KnownPeersStore::load_or_create(tmp.path()).unwrap();
    for b in batches {
        store.remember(b.clone()).unwrap();
    }
    let reloaded = KnownPeersStore::load_or_create(tmp.path()).unwrap().list();
    let raw = std::fs::read_to_string(tmp.path().join("known_peers.json"))
        .map(|json| {
            serde_json::from_str::<KnownPeersStore>(&json)
                .unwrap()
                .peers
        })
        .unwrap_or_default();
    (store.list(), reloaded, raw)
}

/// After any sequence of gossip batches the cache holds each address once, at most 256 of
/// them, all offline, and reloads from disk unchanged.
#[tear_pbt::test(runs = 60)]
fn known_peers_cache_invariants() {
    property(gossip_batches(), |cx, batches| {
        let (list, reloaded, raw) = remember_all(&batches);
        cx.collect(if list.len() >= 256 {
            "at cap"
        } else {
            "under cap"
        });
        let addrs: HashSet<_> = list.iter().map(|p| p.addr).collect();
        prop_assert_eq!(addrs.len(), list.len(), "duplicate address");
        prop_assert!(list.len() <= 256);
        prop_assert!(
            list.iter().all(|p| !p.online),
            "a cached device is listed online"
        );
        prop_assert!(
            raw.iter().all(|p| !p.online),
            "`online` was written to disk"
        );
        prop_assert_eq!(reloaded, list, "disk copy differs");
    })
    .check();
}

/// "The oldest entries drop off first": a device in the latest batch was just heard from, so
/// it survives the cap with that batch's details.
#[tear_pbt::test(runs = 60)]
fn known_peers_keep_devices_just_heard_from() {
    property(gossip_batches(), |_cx, batches| {
        let (list, _, _) = remember_all(&batches);
        let last = batches.last().unwrap();
        for (i, peer) in last.iter().enumerate() {
            if last[i + 1..].iter().any(|later| later.addr == peer.addr) {
                continue; // a later entry in the same batch wins
            }
            let found = list.iter().find(|p| p.addr == peer.addr);
            prop_assert!(
                found.is_some(),
                "{} from the latest batch was evicted",
                peer.addr
            );
            prop_assert_eq!(&found.unwrap().name, &peer.name);
        }
    })
    .check();
}

#[derive(Clone, Debug)]
enum SavedOp {
    Add(SocketAddr, Option<String>),
    Remove(SocketAddr),
}

/// Manual devices: each address once, `remove` reports exactly whether it was there, `add`
/// keeps an old label unless given a new one, and the file on disk always matches.
#[tear_pbt::test]
fn saved_peers_add_and_remove() {
    let op = gens::one_of([
        gens::tuple((
            pool_addr(3),
            gens::option(gens::constant_from(["home", "work"])),
        ))
        .map(|(a, l)| SavedOp::Add(a, l.map(str::to_owned))),
        pool_addr(3).map(SavedOp::Remove),
    ]);
    property(gens::vec(op, 0..=12), |_cx, ops| {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SavedPeersStore::load_or_create(tmp.path()).unwrap();
        for op in ops {
            let before = store.list();
            match op {
                SavedOp::Add(addr, label) => {
                    let old = before.iter().find(|p| p.addr == addr).cloned();
                    store.add(addr, label.clone()).unwrap();
                    let now = store.list().into_iter().find(|p| p.addr == addr);
                    let want = label.or(old.and_then(|o| o.label));
                    prop_assert_eq!(now.map(|p| p.label), Some(want));
                }
                SavedOp::Remove(addr) => {
                    let was = before.iter().any(|p| p.addr == addr);
                    prop_assert_eq!(store.remove(addr).unwrap(), was);
                    prop_assert!(store.list().iter().all(|p| p.addr != addr));
                }
            }
            let list = store.list();
            let addrs: HashSet<_> = list.iter().map(|p| p.addr).collect();
            prop_assert_eq!(addrs.len(), list.len(), "duplicate address");
            let disk = SavedPeersStore::load_or_create(tmp.path()).unwrap().list();
            prop_assert_eq!(disk, list, "disk copy differs");
        }
    })
    .check();
}

// ---------------------------------------------------------------------------------------------
// Tailscale input

/// Whatever tailscaled (or something pretending to be it) answers, parsing never panics, and a
/// 200 response hands back exactly its body.
#[tear_pbt::test]
fn tailscale_responses_never_panic() {
    let status_line = gens::constant_from([
        "HTTP/1.1 200 OK",
        "HTTP/1.0 200 OK",
        "HTTP/1.1 500 x",
        "",
        "garbage",
    ]);
    property(
        (
            status_line,
            gens::bytes_len(0..=64),
            gens::bytes_len(0..=32),
        ),
        |cx, (line, body, junk)| {
            let raw = [
                format!("{line}\r\nContent-Type: json\r\n\r\n").as_bytes(),
                &body,
            ]
            .concat();
            match extract_http_body(&raw) {
                Ok(got) => {
                    cx.collect("ok");
                    prop_assert!(line.contains(" 200"), "accepted {line:?}");
                    prop_assert_eq!(got, &body[..]);
                }
                Err(_) => {
                    cx.collect("err");
                    prop_assert!(!line.contains(" 200"), "rejected a 200");
                }
            }
            let _ = extract_http_body(&junk);
            let _ = parse_status_json(&body);
            let _ = parse_status_json(&junk);
        },
    )
    .check();
}

/// The same `tailscale status` JSON always yields the same peer order, so the device list and
/// the default selection don't shuffle between refreshes.
#[tear_pbt::test]
fn tailscale_peer_order_is_stable() {
    let peer = gens::tuple((
        gens::constant_from(["pixel", "Pixel", "nas", "NAS"]),
        gens::bool(),
    ));
    property(gens::vec(peer, 0..=6), |_cx, peers| {
        let entries: Vec<String> = peers
            .iter()
            .enumerate()
            .map(|(i, (name, online))| {
                format!(r#""k{i}": {{"ID": "p{i}", "HostName": "{name}", "Online": {online}}}"#)
            })
            .collect();
        let json = format!(
            r#"{{"BackendState": "Running", "Peer": {{{}}}}}"#,
            entries.join(",")
        );
        let ids = |_: ()| -> Vec<String> {
            parse_status_json(json.as_bytes())
                .unwrap()
                .peers
                .into_iter()
                .map(|p| p.id)
                .collect()
        };
        let first = ids(());
        for _ in 0..8 {
            prop_assert_eq!(ids(()), first.clone(), "peer order changed between parses");
        }
    })
    .check();
}

// ---------------------------------------------------------------------------------------------
// Display

/// A size never reads as "1024.0 KB": the number shown stays under 1024 until the last unit,
/// and stays within rounding of the real size.
#[tear_pbt::test]
fn format_bytes_never_shows_1024_of_a_unit() {
    let size = gens::frequency([
        (
            3,
            gens::u32_range(0..=40).map(|k| (1u64 << (10 * (k / 10 + 1))) - 1 - u64::from(k % 10)),
        ),
        (1, gens::u64_range(0..=u64::MAX)),
    ]);
    property(size, |_cx, bytes| {
        let shown = format_bytes(bytes);
        let (num, unit) = shown.split_once(' ').unwrap();
        let num: f64 = num.parse().unwrap();
        prop_assert!(unit == "TB" || num < 1024.0, "{bytes} bytes → {shown:?}");
        let scale = ["B", "KB", "MB", "GB", "TB"]
            .iter()
            .position(|u| *u == unit)
            .unwrap();
        let approx = num * 1024f64.powi(scale as i32);
        let err = (approx - bytes as f64).abs() / (bytes as f64).max(1.0);
        prop_assert!(
            err <= 0.05,
            "{bytes} bytes → {shown:?} is {:.1}% off",
            err * 100.0
        );
    })
    .example(1_048_575)
    .example(1023)
    .check();
}
