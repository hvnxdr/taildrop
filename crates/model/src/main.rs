//! A tear model test of the offer lifecycle between two real Taildrop nodes.
//!
//! Each trial starts `alpha` (the sender) and `beta` (the receiver, in prompt mode) on loopback,
//! each with its own temporary config and download directories. tear then drives seeded
//! sequences of sends, accepts and rejects. With `concurrency: 2` two actions can run at the
//! same moment on separate threads, so two accepts race the way two taps in the UI would.
//!
//! At quiet, once every accepted transfer has finished, the check reads the receiver's download
//! directory and its drop history and asserts what must hold however the actions interleaved:
//! every accepted file landed whole with its own bytes, at its own path, inside the download
//! directory, with nothing left over; and no offer was answered twice.
//!
//! ```sh
//! tear test crates/model/Cargo.toml --runs 50
//! ```

use std::collections::{BTreeMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use taildrop_core::{DropDirection, DropStatus, NodeConfig, OfferStatus, TaildropNode};
use tear_host::{
    Choice, Failure, Host, HostCtx, Hosts, Sent, Test, TestInfo, World, parallel_round, serve_tests,
};
use uuid::Uuid;

/// File names a sender offers. Repeats on purpose: the receiver must keep both copies.
const NAMES: [&str; 3] = ["photo.jpg", "notes.txt", "photo (1).jpg"];
/// File sizes: empty, tiny, and big enough to stream in several chunks.
const SIZES: [usize; 3] = [0, 7, 200_000];

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Action {
    /// alpha offers one file to beta.
    SendFile { name: usize, size: usize },
    /// alpha sends beta a text snippet.
    SendText,
    /// beta accepts an offer (pending, or one it already answered).
    Accept { offer: Uuid },
    /// beta declines a pending offer.
    Reject { offer: Uuid },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "snake_case")]
enum Reply {
    Offered { offer: Uuid, status: OfferStatus },
    Answered { offer: Uuid },
    Refused { offer: Uuid, error: String },
    SendFailed { error: String },
}

/// What the host remembers about the trial, beyond what the nodes report.
#[derive(Default, Serialize)]
struct Book {
    /// Bytes of every file alpha offered, by offer.
    sent: BTreeMap<Uuid, (String, Vec<u8>)>,
    /// Offers beta is waiting on, in arrival order.
    pending: Vec<Uuid>,
    /// Offers beta accepted, and how many accept/reject calls succeeded per offer.
    accepted: HashSet<Uuid>,
    answers: BTreeMap<Uuid, u32>,
    next_file: u32,
}

struct Pair {
    rt: tokio::runtime::Runtime,
    alpha: TaildropNode,
    beta: TaildropNode,
    alpha_dir: tempfile::TempDir,
    _beta_dir: tempfile::TempDir,
    book: Mutex<Book>,
}

fn start_node(
    rt: &tokio::runtime::Runtime,
    name: &str,
    dir: &Path,
    auto_accept: bool,
) -> TaildropNode {
    rt.block_on(TaildropNode::start(NodeConfig {
        bind_addr: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
        port: 0,
        config_dir: dir.join("config"),
        download_dir: dir.join("downloads"),
        device_name: Some(name.into()),
        auto_accept_default: auto_accept,
        auto_accept_from_config: false,
        ephemeral_identity: true,
        tailscale_discovery: false,
    }))
    .expect("start node")
}

/// Deterministic, distinct content for the n-th file of a trial.
fn content(seed: u64, n: u32, size: usize) -> Vec<u8> {
    let mut x = seed ^ (u64::from(n) + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    (0..size)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

impl Pair {
    fn apply(&self, action: Action, ctx: &HostCtx) -> Reply {
        match action {
            Action::SendFile { name, size } => {
                let (path, bytes) = {
                    let mut book = self.book.lock().unwrap();
                    book.next_file += 1;
                    let n = book.next_file;
                    let dir = self.alpha_dir.path().join("outbox").join(n.to_string());
                    std::fs::create_dir_all(&dir).unwrap();
                    let path = dir.join(NAMES[name % NAMES.len()]);
                    let bytes = content(ctx.seed, n, SIZES[size % SIZES.len()]);
                    std::fs::write(&path, &bytes).unwrap();
                    (path, bytes)
                };
                let name = NAMES[name % NAMES.len()].to_owned();
                let sent = self.rt.block_on(self.alpha.send_files(
                    self.beta.listen_addr,
                    "beta".into(),
                    vec![path],
                ));
                self.offered(sent, Some((name, bytes)))
            }
            Action::SendText => {
                let sent = self.rt.block_on(self.alpha.send_text(
                    self.beta.listen_addr,
                    "beta".into(),
                    "hello from alpha".into(),
                ));
                self.offered(sent, None)
            }
            Action::Accept { offer } | Action::Reject { offer } => {
                let accept = matches!(action, Action::Accept { .. });
                let result = if accept {
                    self.rt.block_on(self.beta.accept_offer(offer))
                } else {
                    self.rt.block_on(self.beta.reject_offer(offer))
                };
                let mut book = self.book.lock().unwrap();
                match result {
                    Ok(()) => {
                        book.pending.retain(|p| *p != offer);
                        *book.answers.entry(offer).or_default() += 1;
                        if accept {
                            book.accepted.insert(offer);
                        }
                        Reply::Answered { offer }
                    }
                    Err(err) => Reply::Refused {
                        offer,
                        error: err.to_string(),
                    },
                }
            }
        }
    }

    fn offered(
        &self,
        sent: anyhow::Result<taildrop_core::OfferResponse>,
        file: Option<(String, Vec<u8>)>,
    ) -> Reply {
        match sent {
            Ok(resp) => {
                let mut book = self.book.lock().unwrap();
                if resp.status == OfferStatus::Pending {
                    book.pending.push(resp.offer_id);
                }
                if let Some(file) = file {
                    book.sent.insert(resp.offer_id, file);
                }
                Reply::Offered {
                    offer: resp.offer_id,
                    status: resp.status,
                }
            }
            Err(err) => Reply::SendFailed {
                error: format!("{err:#}"),
            },
        }
    }

    /// Waits until every accepted file offer has finished on beta, one way or the other.
    fn wait_for_transfers(&self) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let waiting: Vec<Uuid> = {
                let book = self.book.lock().unwrap();
                let records = self.rt.block_on(self.beta.records());
                book.accepted
                    .iter()
                    .filter(|id| book.sent.contains_key(id))
                    .filter(|id| {
                        !records.iter().any(|r| {
                            r.offer_id == **id
                                && matches!(r.status, DropStatus::Completed | DropStatus::Failed(_))
                        })
                    })
                    .copied()
                    .collect()
            };
            if waiting.is_empty() {
                return Ok(());
            }
            if Instant::now() > deadline {
                return Err(format!("transfers never finished: {waiting:?}"));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

struct PairHost;

impl Host for PairHost {
    type App = Pair;
    type Action = Action;
    type Reply = Reply;
    type Snap = Value;

    fn open(&self, _ctx: &HostCtx) -> Result<Pair, Failure> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .map_err(|e| Failure::assert("open", e.to_string()))?;
        let alpha_dir = tempfile::tempdir().unwrap();
        let beta_dir = tempfile::tempdir().unwrap();
        let alpha = start_node(&rt, "alpha", alpha_dir.path(), true);
        let beta = start_node(&rt, "beta", beta_dir.path(), false);
        Ok(Pair {
            rt,
            alpha,
            beta,
            alpha_dir,
            _beta_dir: beta_dir,
            book: Mutex::default(),
        })
    }

    fn act(&self, app: &mut Pair, action: Action, ctx: &HostCtx) -> Result<Reply, Failure> {
        Ok(app.apply(action, ctx))
    }

    /// Two actions start together on their own threads: two taps on "Accept" at once.
    fn round(
        &self,
        app: &mut Pair,
        actions: Vec<Action>,
        ctx: &HostCtx,
    ) -> Result<Vec<Reply>, Failure> {
        parallel_round(app, actions, |app, action| Ok(app.apply(action, ctx)))
    }

    fn settle(&self, app: &mut Pair, _ctx: &HostCtx) -> Result<(), String> {
        app.wait_for_transfers()
    }

    fn observe(&self, app: &Pair, _ctx: &HostCtx) -> Option<Value> {
        let book = app.book.lock().unwrap();
        let records = app.rt.block_on(app.beta.records());
        Some(json!({
            "pending": book.pending,
            "answers": book.answers,
            "received": records
                .iter()
                .filter(|r| r.direction == DropDirection::Incoming)
                .map(|r| json!({
                    "offer": r.offer_id,
                    "status": format!("{:?}", r.status),
                    "saved": r.saved_paths.iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect::<Vec<_>>(),
                }))
                .collect::<Vec<_>>(),
        }))
    }
}

struct OfferLifecycle;

impl Test for OfferLifecycle {
    type State = ();
    type Action = Action;

    fn info(&self) -> TestInfo {
        TestInfo {
            id: "offer-lifecycle".into(),
            description: Some(
                "alpha offers files and text to beta; beta accepts and declines, sometimes two at once"
                    .into(),
            ),
            max_steps: Some(12),
            bug: None,
            services: None,
            hosts: vec!["pair".into()],
            concurrency: Some(2),
            allow_pending: None,
            processes: None,
        }
    }

    fn hosts(&self) -> Hosts {
        Hosts::new().host("pair", PairHost)
    }

    fn state(&self) {}

    fn choices(&self, w: &World<'_, ()>) -> Vec<Choice<Action>> {
        let pair = w.app::<Pair>("pair");
        let book = pair.book.lock().unwrap();
        let mut choices = vec![
            Choice::exact(Action::SendFile { name: 0, size: 1 }).weight(3),
            Choice::exact(Action::SendFile { name: 0, size: 2 }).weight(2),
            Choice::exact(Action::SendFile { name: 1, size: 0 }),
            Choice::exact(Action::SendFile { name: 2, size: 1 }),
            Choice::exact(Action::SendText),
        ];
        for offer in &book.pending {
            choices.push(Choice::exact(Action::Accept { offer: *offer }).weight(4));
            choices.push(Choice::exact(Action::Reject { offer: *offer }));
        }
        // Answering an offer again must be refused.
        for offer in book.answers.keys().take(2) {
            choices.push(Choice::exact(Action::Accept { offer: *offer }));
        }
        choices
    }

    fn act(&self, w: &mut World<'_, ()>, action: Action) -> Result<(), Failure> {
        w.send("pair", action);
        Ok(())
    }

    fn reply(&self, _w: &mut World<'_, ()>, sent: &Sent, reply: Value) -> Result<(), Failure> {
        let reply: Reply = serde_json::from_value(reply)
            .map_err(|e| Failure::assert("reply-shape", e.to_string()))?;
        match (sent.decode::<Action>(), &reply) {
            (_, Reply::SendFailed { error }) => Err(Failure::assert(
                "send-ok",
                format!("sending to beta failed: {error}"),
            )),
            (Ok(Action::SendFile { .. } | Action::SendText), Reply::Offered { status, .. })
                if *status != OfferStatus::Pending =>
            {
                Err(Failure::assert(
                    "prompt-mode",
                    format!("beta answered {status:?} without asking"),
                ))
            }
            _ => Ok(()),
        }
    }

    fn check(&self, w: &World<'_, ()>) -> Result<(), Failure> {
        let pair = w.app::<Pair>("pair");
        let book = pair.book.lock().unwrap();
        let records = pair.rt.block_on(pair.beta.records());
        let download_dir = pair.beta.download_dir.clone();

        for (offer, n) in &book.answers {
            if *n > 1 {
                return Err(Failure::assert(
                    "answered-once",
                    format!("offer {offer} was answered {n} times"),
                ));
            }
        }

        let mut saved: Vec<PathBuf> = Vec::new();
        for r in records
            .iter()
            .filter(|r| r.direction == DropDirection::Incoming)
        {
            if let DropStatus::Failed(err) = &r.status {
                return Err(Failure::assert(
                    "transfer-ok",
                    format!("offer {}: {err}", r.offer_id),
                ));
            }
            let Some((name, bytes)) = book.sent.get(&r.offer_id) else {
                continue;
            };
            if !book.accepted.contains(&r.offer_id) {
                if !r.saved_paths.is_empty() {
                    return Err(Failure::assert(
                        "declined-not-saved",
                        format!("{} saved without accept", r.offer_id),
                    ));
                }
                continue;
            }
            if r.saved_paths.len() != 1 {
                return Err(Failure::assert(
                    "file-saved",
                    format!(
                        "offer {} ({name}) saved {} files",
                        r.offer_id,
                        r.saved_paths.len()
                    ),
                ));
            }
            let path = &r.saved_paths[0];
            if path.parent() != Some(download_dir.as_path()) {
                return Err(Failure::assert(
                    "inside-downloads",
                    format!("{} is outside {}", path.display(), download_dir.display()),
                ));
            }
            let on_disk = std::fs::read(path).map_err(|e| {
                Failure::assert(
                    "file-exists",
                    format!("{name} from {} → {}: {e}", r.offer_id, path.display()),
                )
            })?;
            if &on_disk != bytes {
                return Err(Failure::assert(
                    "file-intact",
                    format!(
                        "{} holds {} bytes that aren't {name} from offer {} ({} bytes): another transfer overwrote it",
                        path.display(),
                        on_disk.len(),
                        r.offer_id,
                        bytes.len()
                    ),
                ));
            }
            saved.push(path.clone());
        }

        let distinct: HashSet<_> = saved.iter().collect();
        if distinct.len() != saved.len() {
            return Err(Failure::assert(
                "distinct-paths",
                format!("two transfers share a path: {saved:?}"),
            ));
        }

        let mut on_disk: Vec<String> = std::fs::read_dir(&download_dir)
            .map(|dir| {
                dir.filter_map(|e| Some(e.ok()?.file_name().to_string_lossy().into_owned()))
                    .collect()
            })
            .unwrap_or_default();
        on_disk.sort();
        if on_disk.len() != saved.len() {
            return Err(Failure::mismatch(
                "no-strays",
                saved
                    .iter()
                    .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
                    .collect::<Vec<_>>(),
                on_disk,
            ));
        }
        Ok(())
    }
}

fn main() {
    if let Err(err) = serve_tests(vec![Box::new(OfferLifecycle)]) {
        eprintln!("taildrop-model: {err}");
        std::process::exit(1);
    }
}
