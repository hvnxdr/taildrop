//! Property tests (tear-pbt) for the app's pure logic: version ordering for the self-updater,
//! release-note trimming, Quick Send classification and the drop-event reducer.

use std::cmp::Ordering;
use std::collections::HashSet;

use taildrop_core::{
    DropEvent, DropStatus, FileMeta, OfferPayload, OfferRequest, OfferStatus, TransferProgress,
};
use tear_pbt::prelude::*;
use uuid::Uuid;

use crate::state::{self, QuickPayload};
use crate::updater::{clean_release_notes, compare_versions};

// ---------------------------------------------------------------------------------------------
// Versions

/// Version strings as they appear in tags and builds: `v` prefixes, missing or extra parts,
/// pre-release and build suffixes, junk.
fn version() -> Gen<String> {
    let part = gens::u32_range(0..=3).map(|n| n.to_string());
    gens::tuple((
        gens::constant_from(["", "v", "V", " "]),
        gens::vec(part, 0..=4),
        gens::constant_from(["", "", "-rc1", "+build.5", "-beta.2+x", ".x"]),
    ))
    .map(|(prefix, parts, suffix)| format!("{prefix}{}{suffix}", parts.join(".")))
}

/// `compare_versions` is a total preorder, so the updater can never flip-flop between two
/// releases: reflexive, antisymmetric, transitive, and blind to `v` and trailing `.0`s.
#[tear_pbt::test]
fn version_order_is_a_total_preorder() {
    property((version(), version(), version()), |cx, (a, b, c)| {
        let ab = compare_versions(&a, &b);
        cx.collect(format!("{ab:?}"));
        prop_assert_eq!(compare_versions(&a, &a), Ordering::Equal, "{a:?} vs itself");
        prop_assert_eq!(compare_versions(&b, &a), ab.reverse(), "{a:?} / {b:?}");
        let bc = compare_versions(&b, &c);
        if ab != Ordering::Greater && bc != Ordering::Greater {
            prop_assert_ne!(
                compare_versions(&a, &c),
                Ordering::Greater,
                "{a:?} ≤ {b:?} ≤ {c:?}"
            );
        }
        prop_assert_eq!(
            compare_versions(&format!("v{}", a.trim()), &a),
            Ordering::Equal
        );
        if !a.contains(['-', '+']) && !a.trim().is_empty() {
            prop_assert_eq!(
                compare_versions(&format!("{a}.0"), &a),
                Ordering::Equal,
                "{a:?}.0"
            );
        }
    })
    .check();
}

/// Bumping any one part of a release makes it newer.
#[tear_pbt::test]
fn bumping_a_part_is_an_upgrade() {
    let parts = gens::vec(gens::u32_range(0..=20), 1..=4);
    property((parts, gens::usize_range(0..=3)), |_cx, (parts, i)| {
        let i = i % parts.len();
        let old = parts
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(".");
        let mut bumped = parts.clone();
        bumped[i] += 1;
        let new = bumped
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(".");
        prop_assert_eq!(
            compare_versions(&new, &old),
            Ordering::Greater,
            "{new} vs {old}"
        );
    })
    .check();
}

/// Release notes shown in the update banner: at most three lines and 220 characters, never the
/// GitHub boilerplate, never a blank line.
#[tear_pbt::test]
fn release_notes_fit_the_banner() {
    let line = gens::one_of([
        gens::string().max_len(120),
        gens::constant_from([
            "## What's Changed",
            "**Full Changelog**: a...b",
            "",
            "   ",
            "* fix",
        ])
        .map(str::to_owned),
    ]);
    property(gens::vec(line, 0..=8), |cx, lines| {
        let notes = clean_release_notes(&lines.join("\n"));
        cx.collect(if notes.ends_with('…') {
            "truncated"
        } else {
            "whole"
        });
        prop_assert!(
            notes.chars().count() <= 220,
            "{} chars",
            notes.chars().count()
        );
        prop_assert!(notes.lines().count() <= 3, "{notes:?}");
        prop_assert!(!notes.contains("## What's Changed"));
        prop_assert!(!notes.contains("**Full Changelog**"));
    })
    .check();
}

// ---------------------------------------------------------------------------------------------
// Quick Send

/// The Quick Send bar sends a link exactly when the trimmed input is an http(s) URL with no
/// whitespace, always sends trimmed text, and classifying its own output changes nothing.
#[tear_pbt::test]
fn quick_send_classifies_links() {
    let input = gens::tuple((
        gens::constant_from(["", " ", "\n", "\t"]),
        gens::constant_from(["", "http://", "https://", "HTTP://", "ftp://", "https:/"]),
        gens::string_of(
            gens::frequency([
                (6, gens::char_from(Charset::Alphanumeric)),
                (1, gens::constant_from([' ', '\u{a0}', '/', '.', '\n'])),
                (1, gens::char()),
            ]),
            0..=12,
        ),
        gens::constant_from(["", " ", "\n"]),
    ))
    .map(|(a, b, c, d)| format!("{a}{b}{c}{d}"));
    property(input, |cx, input| {
        let out = state::classify_quick(&input);
        let trimmed = input.trim();
        let (text, is_link) = match &out {
            QuickPayload::Link { url, title } => {
                prop_assert!(title.is_none());
                (url.as_str(), true)
            }
            QuickPayload::Text(text) => (text.as_str(), false),
        };
        cx.collect(if is_link { "link" } else { "text" });
        prop_assert_eq!(text, trimmed);
        let want_link = (trimmed.starts_with("http://") || trimmed.starts_with("https://"))
            && !trimmed.chars().any(char::is_whitespace);
        prop_assert_eq!(is_link, want_link, "{input:?}");
        prop_assert_eq!(state::classify_quick(text), out.clone(), "not stable");
    })
    .check();
}

// ---------------------------------------------------------------------------------------------
// The drop-event reducer

fn offer(n: u8, files: bool) -> OfferRequest {
    OfferRequest {
        offer_id: Uuid::from_u128(u128::from(n) + 1),
        sender_device_id: "d".into(),
        sender_name: format!("peer{n}"),
        sender_os: "linux".into(),
        sender_public_key_b64: String::new(),
        sender_base_url: String::new(),
        timestamp_unix: u64::from(n),
        payload: if files {
            OfferPayload::Files {
                files: vec![FileMeta {
                    id: "0".into(),
                    name: "f".into(),
                    size: 10,
                    sha256: None,
                }],
            }
        } else {
            OfferPayload::Text { text: "hi".into() }
        },
        signature_b64: String::new(),
    }
}

/// Events about three offers, in any order, with repeats: what a node may broadcast.
fn drop_event() -> Gen<DropEvent> {
    let id = || gens::u8_range(0..=2);
    gens::one_of([
        gens::tuple((id(), gens::bool())).map(|(n, f)| DropEvent::OfferReceived(offer(n, f))),
        gens::tuple((id(), gens::bool())).map(|(n, f)| DropEvent::OfferAutoAccepted(offer(n, f))),
        gens::tuple((
            id(),
            gens::constant_from([OfferStatus::Accepted, OfferStatus::Rejected]),
        ))
        .map(|(n, status)| DropEvent::OfferStatusChanged {
            offer_id: offer(n, false).offer_id,
            status,
        }),
        gens::tuple((id(), gens::u64_range(0..=10))).map(|(n, t)| {
            DropEvent::TransferProgress(TransferProgress {
                offer_id: offer(n, false).offer_id,
                file_name: "f".into(),
                transferred_bytes: t,
                total_bytes: 10,
            })
        }),
        id().map(|n| DropEvent::TransferCompleted {
            offer_id: offer(n, false).offer_id,
            saved_paths: vec![],
        }),
        id().map(|n| DropEvent::TransferFailed {
            offer_id: offer(n, false).offer_id,
            error: "x".into(),
        }),
    ])
}

/// However events arrive (repeats included), the history lists each offer once, and every
/// offer the stream mentioned in an OfferReceived/AutoAccepted is listed.
#[tear_pbt::test]
fn history_lists_each_offer_once() {
    property(gens::vec(drop_event(), 0..=16), |_cx, events| {
        let mut s = state::init();
        for e in &events {
            state::apply_drop_event(&mut s, e);
        }
        let ids: Vec<Uuid> = s.records.iter().map(|r| r.offer_id).collect();
        let unique: HashSet<_> = ids.iter().copied().collect();
        prop_assert_eq!(unique.len(), ids.len(), "an offer is listed twice");
        for e in &events {
            if let DropEvent::OfferReceived(o) | DropEvent::OfferAutoAccepted(o) = e {
                prop_assert!(unique.contains(&o.offer_id));
            }
        }
    })
    .check();
}

/// One offer's events as a node broadcasts them, in order: it arrives (asked about, or accepted
/// on its own), may be answered, may transfer with growing progress, and may finish. Any
/// prefix of a lifecycle is one, so offers can still be in flight.
fn lifecycle(n: u8) -> Gen<Vec<DropEvent>> {
    gens::tuple((
        gens::bool(),
        gens::bool(),
        gens::constant_from([0u8, 1, 2]),
        gens::vec(gens::u64_range(1..=3), 0..=3),
        gens::constant_from([0u8, 1, 2]),
        gens::usize_range(1..=8),
    ))
    .map(move |(files, prompt, answer, steps, end, keep)| {
        let o = offer(n, files);
        let id = o.offer_id;
        let mut ev = Vec::new();
        let accepted = if prompt {
            ev.push(DropEvent::OfferReceived(o));
            match answer {
                0 => false,
                1 => {
                    ev.push(DropEvent::OfferStatusChanged {
                        offer_id: id,
                        status: OfferStatus::Accepted,
                    });
                    true
                }
                _ => {
                    ev.push(DropEvent::OfferStatusChanged {
                        offer_id: id,
                        status: OfferStatus::Rejected,
                    });
                    false
                }
            }
        } else {
            ev.push(DropEvent::OfferAutoAccepted(o));
            true
        };
        if accepted && files {
            let mut done = 0;
            for step in steps {
                done = (done + step).min(10);
                ev.push(DropEvent::TransferProgress(TransferProgress {
                    offer_id: id,
                    file_name: "f".into(),
                    transferred_bytes: done,
                    total_bytes: 10,
                }));
            }
            match end {
                0 => {}
                1 => ev.push(DropEvent::TransferCompleted {
                    offer_id: id,
                    saved_paths: vec![format!("/dl/f{n}").into()],
                }),
                _ => ev.push(DropEvent::TransferFailed {
                    offer_id: id,
                    error: "x".into(),
                }),
            }
        }
        ev.truncate(keep);
        ev
    })
}

/// Three offers' lifecycles interleaved in a generated order.
fn event_stream() -> Gen<Vec<DropEvent>> {
    gens::tuple((
        lifecycle(0),
        lifecycle(1),
        lifecycle(2),
        gens::vec(gens::u8_range(0..=2), 0..=24),
    ))
    .map(|(a, b, c, order)| {
        let mut queues = [a.into_iter(), b.into_iter(), c.into_iter()];
        let mut out: Vec<DropEvent> = order
            .into_iter()
            .filter_map(|i| queues[usize::from(i)].next())
            .collect();
        for q in queues {
            out.extend(q);
        }
        out
    })
}

fn history(s: &state::State) -> Vec<(Uuid, DropStatus, Vec<std::path::PathBuf>)> {
    let mut v: Vec<_> = s
        .records
        .iter()
        .map(|r| (r.offer_id, r.status.clone(), r.saved_paths.clone()))
        .collect();
    v.sort_by_key(|(id, ..)| *id);
    v
}

fn fold(events: &[DropEvent]) -> state::State {
    let mut s = state::init();
    for e in events {
        state::apply_drop_event(&mut s, e);
    }
    s
}

/// When the UI's event stream lags (tokio's broadcast drops a run of events), the worker
/// resyncs with `merge_records(node.records())`. The snapshot is read after the lag and lands
/// at some later moment, between events that keep arriving. Whatever the timing, the UI ends
/// showing what the node shows. (The node's record list is played by the UI's own reducer
/// over the full stream: both apply the same transitions.)
#[tear_pbt::test]
fn lag_resync_catches_up_with_the_node() {
    let n = || gens::usize_range(0..=24);
    property(
        (event_stream(), n(), n(), n(), n()),
        |cx, (events, at, gap, snap, merge_at)| {
            let len = events.len();
            let at = at.min(len);
            let end = (at + gap.max(1)).min(len);
            let snap = (end + snap).min(len); // the node is read after the lag was noticed
            let merge_at = (end + merge_at).min(len); // and the result lands a little later
            cx.collect(if snap > merge_at {
                "snapshot newer than UI"
            } else {
                "snapshot older than UI"
            });

            let node = fold(&events);
            let mut ui = fold(&events[..at]);
            for e in &events[end..merge_at] {
                state::apply_drop_event(&mut ui, e);
            }
            state::merge_records(&mut ui, fold(&events[..snap]).records);
            for e in &events[merge_at..] {
                state::apply_drop_event(&mut ui, e);
            }
            prop_assert_eq!(history(&ui), history(&node), "stale after resync");
        },
    )
    .check();
}
