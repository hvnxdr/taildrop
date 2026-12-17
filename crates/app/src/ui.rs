//! The Taildrop desktop window — Split Inspector layout (hairline two-pane master-detail).
//!
//! Colour discipline: only device status dots carry colour. Every surface, hairline, label and
//! control is neutral monochrome (zinc/graphite in dark mode, white/zinc in light mode).

use rune::{
    Align, BackGestureEvent, Color, Cursor, Cx, El, FileDialogOptions, LineCap, LocalTime,
    ScrollSpec, Shape, TextStyle, Tx, canvas, col, el, row, text, text_input,
};
use taildrop_core::protocol::format_bytes;
use taildrop_core::{DropDirection, DropRecord, DropStatus, OfferPayload, PeerStatus};

use crate::state::{self, Notice, NoticeKind, PendingShare, State};

/// Shared fixed heights for headers and footers so both horizontal hairlines
/// align seamlessly across the sidebar and workspace panes.
const HEADER_H: f32 = 56.0;
const FOOTER_H: f32 = 56.0;
const SIDEBAR_W: f32 = 220.0;

#[derive(Clone, Copy)]
struct Palette {
    bg: Color,
    bg_subtle: Color,
    bg_selected: Color,
    bg_hover: Color,
    line: Color,
    line_strong: Color,
    ink: Color,
    ink_2: Color,
    ink_3: Color,
    solid_bg: Color,
    solid_ink: Color,
    solid_hover: Color,
    solid_press: Color,
    track: Color,
    fill: Color,
    dot_ready: Color,
    dot_online: Color,
    dot_offline: Color,
    dot_error: Color,
    backdrop: Color,
}

impl Palette {
    fn new(dark: bool) -> Self {
        let c = Color::srgb;
        if dark {
            Self {
                bg: c(0x0e0e10),
                bg_subtle: c(0x141417),
                bg_selected: c(0x232329),
                bg_hover: c(0x212126),
                line: c(0x242429),
                line_strong: c(0x34343c),
                ink: c(0xf4f4f5),
                ink_2: c(0xa1a1aa),
                ink_3: c(0x71717a),
                solid_bg: c(0xf4f4f5),
                solid_ink: c(0x09090b),
                solid_hover: c(0xe4e4e7),
                solid_press: c(0xd4d4d8),
                track: c(0x27272a),
                fill: c(0xe4e4e7),
                dot_ready: c(0x34d399),
                dot_online: c(0xfbbf24),
                dot_offline: c(0x52525b),
                dot_error: c(0xf87171),
                backdrop: Color::srgba_u8(0, 0, 0, 145),
            }
        } else {
            Self {
                bg: c(0xffffff),
                bg_subtle: c(0xf7f7f8),
                bg_selected: c(0xe7e7eb),
                bg_hover: c(0xebebee),
                line: c(0xe4e4e7),
                line_strong: c(0xd4d4d8),
                ink: c(0x18181b),
                ink_2: c(0x52525b),
                ink_3: c(0x8c8c96),
                solid_bg: c(0x18181b),
                solid_ink: c(0xfafafa),
                solid_hover: c(0x27272a),
                solid_press: c(0x3f3f46),
                track: c(0xe4e4e7),
                fill: c(0x18181b),
                dot_ready: c(0x16a34a),
                dot_online: c(0xd97706),
                dot_offline: c(0xa1a1aa),
                dot_error: c(0xdc2626),
                backdrop: Color::srgba_u8(15, 15, 18, 82),
            }
        }
    }
}

pub(crate) fn view(s: &State, cx: &mut Cx<State>) -> El {
    let n = Palette::new(cx.system_dark());
    if cx.window_width() >= 560.0 {
        let mut root = row()
            .key("taildrop")
            .w_full()
            .h_full()
            .fill(n.bg)
            .child(sidebar(s, n))
            .child(workspace(s, n));
        if s.settings_open {
            root = root.child(desktop_settings_drawer(s, n));
        }
        root
    } else {
        mobile_view(s, cx, n)
    }
}

// ---------------------------------------------------------------------------
// Left sidebar rail
// ---------------------------------------------------------------------------

fn sidebar(s: &State, n: Palette) -> El {
    let total = s.peers.len();
    let ready = s.peers.iter().filter(|peer| peer.app_ready).count();
    let peers: Vec<El> = if s.peers.is_empty() {
        vec![peer_empty_state(s, n)]
    } else {
        s.peers
            .iter()
            .map(|peer| peer_row(peer, s.selected == Some(peer.addr), n))
            .collect()
    };

    col()
        .key("sidebar")
        .w(SIDEBAR_W)
        .h_full()
        .min_h(0.0)
        .fill(n.bg_subtle)
        .border_sides([0.0, 1.0, 0.0, 0.0], n.line)
        .child(sidebar_header(s, n))
        .children(
            s.add_peer_open
                .then(|| add_peer_bar(s, n, "sidebar-add-peer", 8.0, 8.0, 32.0)),
        )
        .child(
            row()
                .key("devices-section")
                .w_full()
                .px(14.0)
                .pt(12.0)
                .pb(6.0)
                .justify_between()
                .items_center()
                .child(text("Devices").font(TextStyle::new(11.0, 500.0)).color(n.ink_3))
                .child(
                    text(format!("{ready}/{total}"))
                        .font(TextStyle::new(11.0, 450.0).mono())
                        .color(n.ink_3),
                ),
        )
        .child(
            col()
                .key("peer-list")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .px(8.0)
                .pb(8.0)
                .gap(2.0)
                .children(peers),
        )
        .child(sidebar_footer(s, n))
}

fn sidebar_header(s: &State, n: Palette) -> El {
    let refresh_label = if s.refreshing { "Refreshing…" } else { "Refresh" };
    row()
        .key("sidebar-header")
        .w_full()
        .h(HEADER_H)
        .pl(14.0)
        .pr(8.0)
        .justify_between()
        .items_center()
        .border_sides([0.0, 0.0, 1.0, 0.0], n.line)
        .child(
            text("Taildrop")
                .font(TextStyle::new(13.5, 600.0).tracking(-0.15))
                .color(n.ink),
        )
        .child(
            row()
                .gap(2.0)
                .items_center()
                .child(icon_button(
                    "add-peer-toggle",
                    "Add peer",
                    plus_icon(if s.add_peer_open { n.ink } else { n.ink_2 }, 15.0),
                    n,
                    IconTone::Ghost,
                    28.0,
                    6.0,
                    |s: &mut State, _tx: &mut Tx| state::toggle_add_peer(s),
                ))
                .child(icon_button(
                    "refresh-peers",
                    refresh_label,
                    refresh_icon(if s.refreshing { n.ink_3 } else { n.ink_2 }, 15.0),
                    n,
                    IconTone::Ghost,
                    28.0,
                    6.0,
                    |s: &mut State, _tx: &mut Tx| state::request_refresh(s),
                )),
        )
}

fn sidebar_footer(s: &State, n: Palette) -> El {
    let dot_color = if s.listening {
        n.dot_ready
    } else if s.startup_error.is_some() {
        n.dot_error
    } else {
        n.dot_offline
    };
    col()
        .key("sidebar-footer")
        .w_full()
        .h(FOOTER_H)
        .px(14.0)
        .justify_center()
        .gap(3.0)
        .border_sides([1.0, 0.0, 0.0, 0.0], n.line)
        .child(
            row()
                .items_center()
                .gap(6.0)
                .child(dot(dot_color, 6.0))
                .child(
                    text(s.device_name.clone())
                        .font(TextStyle::new(12.0, 550.0))
                        .color(n.ink)
                        .max_lines(1),
                ),
        )
        .child(
            text(endpoint_line(s))
                .font(TextStyle::new(11.0, 450.0).mono())
                .color(n.ink_3)
                .max_lines(1),
        )
}

fn endpoint_line(s: &State) -> String {
    if !s.listening {
        return if s.startup_error.is_some() {
            "Listener unavailable".into()
        } else {
            "Starting listener…".into()
        };
    }
    match (&s.tailscale_ip, &s.listen_addr) {
        (Some(ip), Some(addr)) => {
            let port = addr.rsplit_once(':').map_or("7331", |(_, port)| port);
            format!("{ip}:{port}")
        }
        (None, Some(addr)) => addr.clone(),
        _ => "Listening".into(),
    }
}

fn peer_empty_state(s: &State, n: Palette) -> El {
    let title = if s.refreshing {
        "Scanning your tailnet…"
    } else {
        "No devices yet"
    };
    col()
        .key("peers-empty")
        .w_full()
        .px(6.0)
        .pt(16.0)
        .gap(6.0)
        .child(text(title).font(TextStyle::new(12.5, 550.0)).color(n.ink))
        .child(
            text("Make sure Tailscale is connected and Taildrop is running on your other devices.")
                .font(TextStyle::new(11.5, 450.0))
                .color(n.ink_3)
                .wrap()
                .w_full(),
        )
}

fn peer_row(peer: &PeerStatus, selected: bool, n: Palette) -> El {
    let addr = peer.addr;
    let (status_color, _) = peer_status(peer, n);
    let os = os_label(&peer.os);
    let label = format!("Select {} ({os})", peer.name);
    let fill = if selected { n.bg_selected } else { Color::TRANSPARENT };
    let hover_fill = if selected { n.bg_selected } else { n.bg_hover };

    row()
        .key(format!("peer-{addr}"))
        .role("button")
        .label(label)
        .focusable(true)
        .cursor(Cursor::Pointer)
        .w_full()
        .h(32.0)
        .px(8.0)
        .gap(8.0)
        .items_center()
        .justify_between()
        .radius(7.0)
        .fill(fill)
        .hover_fill(hover_fill)
        .press_fill(n.bg_selected)
        .on_press(move |s: &mut State| {
            s.selected = Some(addr);
            if s.notice.as_ref().is_some_and(|notice| notice.kind == NoticeKind::Error) {
                s.notice = None;
            }
        })
        .child(
            row()
                .gap(8.0)
                .items_center()
                .min_w(0.0)
                .grow(1.0)
                .child(dot(status_color, 6.0))
                .child(
                    text(peer.name.clone())
                        .font(TextStyle::new(12.5, 500.0))
                        .color(if selected { n.ink } else { n.ink_2 })
                        .max_lines(1)
                        .grow(1.0)
                        .min_w(0.0),
                ),
        )
        .child(
            text(os)
                .font(TextStyle::new(11.0, 450.0))
                .color(n.ink_3)
                .max_lines(1),
        )
}

// ---------------------------------------------------------------------------
// Right workspace
// ---------------------------------------------------------------------------

fn workspace(s: &State, n: Palette) -> El {
    let feed: Vec<El> = if s.records.is_empty() {
        vec![feed_empty_state(s, n)]
    } else {
        s.records
            .iter()
            .map(|record| feed_row(record, n, 20.0, 20.0))
            .collect()
    };

    let mut pane = col()
        .key("workspace")
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .h_full()
        .fill(n.bg)
        .on_drop_files(|s: &mut State, files, _tx: &mut Tx| {
            s.drop_hover = false;
            state::send_files(s, files.to_vec());
        })
        .on_drop_hover(|s: &mut State, over, _tx: &mut Tx| {
            s.drop_hover = over;
        })
        .child(workspace_header(s, n))
        .children(
            s.notice
                .as_ref()
                .map(|notice| notice_banner(notice, n, 20.0, 20.0)),
        )
        .children(
            s.pending_share
                .as_ref()
                .map(|share| pending_share_bar(s, share, n, 20.0, 20.0)),
        )
        .child(
            col()
                .key("feed")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .children(feed),
        )
        .child(composer(s, n));

    if s.drop_hover {
        pane = pane.child(drop_overlay(s, n));
    }
    pane
}

fn workspace_header(s: &State, n: Palette) -> El {
    let (title, subtitle, status_dot) = match s.selected_peer() {
        Some(peer) => {
            let (status_color, status_label) = peer_status(peer, n);
            let subtitle = if peer.dns_name.is_empty() {
                status_label.to_string()
            } else {
                format!("{} · {}", peer.dns_name, status_label)
            };
            (peer.name.clone(), subtitle, Some(dot(status_color, 6.0)))
        }
        None => (
            "No device selected".to_string(),
            if s.peers.is_empty() {
                "No devices found".to_string()
            } else {
                "Pick a device on the left".to_string()
            },
            None,
        ),
    };

    row()
        .key("workspace-header")
        .w_full()
        .h(HEADER_H)
        .px(20.0)
        .gap(12.0)
        .items_center()
        .justify_between()
        .border_sides([0.0, 0.0, 1.0, 0.0], n.line)
        .child(
            col()
                .gap(2.0)
                .min_w(0.0)
                .grow(1.0)
                .child(
                    text(title)
                        .font(TextStyle::new(14.0, 600.0).tracking(-0.15))
                        .color(n.ink)
                        .max_lines(1),
                )
                .child(
                    row()
                        .gap(6.0)
                        .items_center()
                        .min_w(0.0)
                        .children(status_dot)
                        .child(
                            text(subtitle)
                                .font(TextStyle::new(11.5, 450.0).mono())
                                .color(n.ink_3)
                                .max_lines(1)
                                .grow(1.2)
                                .min_w(0.0),
                        ),
                ),
        )
        .child(
            row()
                .gap(6.0)
                .items_center()
                .children(
                    s.available_update
                        .as_ref()
                        .map(|upd| update_pill(&upd.version, s.settings_open, n, "desktop-update-pill", 26.0)),
                )
                .child(settings_toggle_button(s, n, "desktop-settings-toggle", 28.0, 6.0, 15.0)),
        )
}

fn notice_banner(notice: &Notice, n: Palette, pad_left: f32, pad_right: f32) -> El {
    let glyph = match notice.kind {
        NoticeKind::Info => "i",
        NoticeKind::Success => "✓",
        NoticeKind::Error => "!",
    };
    row()
        .key("notice")
        .w_full()
        .pl(pad_left)
        .pr(pad_right)
        .py(8.0)
        .gap(8.0)
        .items_center()
        .fill(n.bg_subtle)
        .border_sides([0.0, 0.0, 1.0, 0.0], n.line)
        .child(
            row()
                .size(16.0, 16.0)
                .radius(8.0)
                .center()
                .border(1.0, n.line_strong)
                .child(text(glyph).font(TextStyle::new(9.5, 700.0)).color(n.ink_2)),
        )
        .child(
            text(notice.text.clone())
                .font(TextStyle::new(12.0, 450.0))
                .color(n.ink)
                .max_lines(2),
        )
}

fn pending_share_bar(
    s: &State,
    share: &PendingShare,
    n: Palette,
    pad_left: f32,
    pad_right: f32,
) -> El {
    let (kicker, summary, ready) = match share {
        PendingShare::PreparingFiles { count, .. } => {
            let what = if *count == 1 {
                "Preparing 1 file…".to_string()
            } else {
                format!("Preparing {count} files…")
            };
            ("Share".to_string(), what, false)
        }
        PendingShare::Files { paths, summary, .. } => {
            let kicker = if paths.len() == 1 {
                "Shared file".to_string()
            } else {
                format!("{} shared files", paths.len())
            };
            (kicker, summary.clone(), true)
        }
        PendingShare::Link { url, title } => (
            "Shared link".to_string(),
            title.clone().unwrap_or_else(|| url.clone()),
            true,
        ),
        PendingShare::Text { text } => (
            "Shared note".to_string(),
            text.replace('\n', " "),
            true,
        ),
    };

    let target_peer = s.selected_peer().filter(|peer| peer.app_ready);
    let action_label = match target_peer {
        Some(peer) => format!("Send to {}", peer.name),
        None => "Pick a device".to_string(),
    };

    let mut actions = row().gap(4.0).items_center();
    if ready && target_peer.is_some() {
        actions = actions.child(solid_button(
            "pending-share-send",
            action_label,
            n,
            |s: &mut State, _tx: &mut Tx| state::send_pending_share(s),
        ));
    } else if ready {
        actions = actions.child(
            text(action_label)
                .font(TextStyle::new(11.5, 500.0))
                .color(n.ink_3),
        );
    }
    actions = actions.child(icon_button(
        "pending-share-dismiss",
        "Dismiss share",
        close_icon(n.ink_2, 14.0),
        n,
        IconTone::Ghost,
        28.0,
        6.0,
        |s: &mut State, _tx: &mut Tx| state::dismiss_pending_share(s),
    ));

    row()
        .key("pending-share")
        .w_full()
        .pl(pad_left)
        .pr(pad_right)
        .py(10.0)
        .gap(10.0)
        .items_center()
        .justify_between()
        .fill(n.bg_subtle)
        .border_sides([0.0, 0.0, 1.0, 0.0], n.line)
        .child(
            col()
                .gap(2.0)
                .min_w(0.0)
                .grow(1.0)
                .child(
                    text(kicker)
                        .font(TextStyle::new(11.0, 500.0))
                        .color(n.ink_3)
                        .max_lines(1),
                )
                .child(
                    text(summary)
                        .font(TextStyle::new(12.5, 500.0))
                        .color(n.ink)
                        .max_lines(1),
                ),
        )
        .child(actions)
}

fn feed_empty_state(s: &State, n: Palette) -> El {
    let hint = match s.selected_peer() {
        Some(peer) if peer.app_ready => format!(
            "Drop files anywhere in this pane, or send a link or note to {}.",
            peer.name
        ),
        Some(peer) => format!("{} is listed, but Taildrop isn't running there yet.", peer.name),
        None => "Pick a device on the left to start sending.".to_string(),
    };
    col()
        .key("feed-empty")
        .w_full()
        .px(20.0)
        .pt(40.0)
        .gap(6.0)
        .items_center()
        .child(
            text("No transfers yet")
                .font(TextStyle::new(13.0, 550.0))
                .color(n.ink_2)
                .align(Align::Center),
        )
        .child(
            text(hint)
                .font(TextStyle::new(12.0, 450.0))
                .color(n.ink_3)
                .align(Align::Center)
                .wrap()
                .w_full(),
        )
}

fn feed_row(record: &DropRecord, n: Palette, pad_left: f32, pad_right: f32) -> El {
    let incoming = record.direction == DropDirection::Incoming;
    let (arrow, dir_word) = if incoming { ("↓", "From") } else { ("↑", "To") };
    let offer_key = format!("record-{}", record.offer_id);
    let title = payload_title(&record.payload);
    let meta_line = format!("{dir_word} {} · {}", record.peer_name, payload_meta(record));
    let pending = matches!(record.status, DropStatus::PendingApproval);
    let progress = match &record.status {
        DropStatus::Transferring { transferred, total } => Some((*transferred, *total)),
        _ => None,
    };
    let saved_files = matches!(record.status, DropStatus::Completed) && !record.saved_paths.is_empty();

    let right = if pending && incoming {
        let offer_id = record.offer_id;
        row()
            .gap(6.0)
            .items_center()
            .child(solid_button(
                format!("{offer_key}/accept"),
                "Accept",
                n,
                move |s: &mut State, _tx: &mut Tx| state::accept_offer(s, offer_id),
            ))
            .child(icon_button(
                format!("{offer_key}/decline"),
                "Decline",
                close_icon(n.ink_2, 14.0),
                n,
                IconTone::Ghost,
                28.0,
                6.0,
                move |s: &mut State, _tx: &mut Tx| state::decline_offer(s, offer_id),
            ))
    } else if let Some((transferred, total)) = progress {
        let pct = if total > 0 {
            ((transferred as f64 / total as f64) * 100.0).round().clamp(0.0, 100.0) as u32
        } else {
            100
        };
        row().items_center().child(
            text(format!("{pct}%"))
                .font(TextStyle::new(11.5, 500.0).mono())
                .color(n.ink_2),
        )
    } else if saved_files {
        let open_paths = record.saved_paths.clone();
        let reveal_path = record.saved_paths[0].clone();
        row()
            .gap(2.0)
            .items_center()
            .mr(-4.0)
            .child(icon_button(
                format!("{offer_key}/open"),
                "Open",
                file_icon(n.ink_2, 15.0),
                n,
                IconTone::Ghost,
                26.0,
                6.0,
                move |s: &mut State, tx: &mut Tx| {
                    for path in &open_paths {
                        if let Err(err) = tx.open_path(path) {
                            s.notice =
                                Some(Notice::error(format!("Couldn't open the file: {err}")));
                            break;
                        }
                    }
                },
            ))
            .child(icon_button(
                format!("{offer_key}/reveal"),
                "Reveal in folder",
                folder_icon(n.ink_2, 15.0),
                n,
                IconTone::Ghost,
                26.0,
                6.0,
                move |s: &mut State, tx: &mut Tx| {
                    if let Err(err) = tx.reveal_path(&reveal_path) {
                        s.notice = Some(Notice::error(format!("Couldn't reveal the file: {err}")));
                    }
                },
            ))
    } else {
        let status_label = match &record.status {
            DropStatus::PendingApproval => Some("Awaiting approval"),
            DropStatus::Rejected => Some("Declined"),
            DropStatus::Failed(_) => Some("Failed"),
            DropStatus::Completed | DropStatus::Transferring { .. } => None,
        };
        row()
            .gap(8.0)
            .items_center()
            .children(status_label.map(|label| {
                text(label)
                    .font(TextStyle::new(11.5, 450.0))
                    .color(n.ink_2)
            }))
            .child(
                text(format_clock(record.timestamp_unix))
                    .font(TextStyle::new(11.5, 450.0).mono())
                    .color(n.ink_3),
            )
    };

    let body = row()
        .w_full()
        .items_center()
        .justify_between()
        .gap(12.0)
        .child(
            row()
                .gap(10.0)
                .items_center()
                .min_w(0.0)
                .grow(1.0)
                .child(
                    row()
                        .w(16.0)
                        .center()
                        .child(text(arrow).font(TextStyle::new(12.5, 500.0)).color(n.ink_3)),
                )
                .child(
                    col()
                        .min_w(0.0)
                        .grow(1.0)
                        .gap(2.0)
                        .child(
                            text(title)
                                .font(TextStyle::new(13.0, 500.0))
                                .color(n.ink)
                                .max_lines(1),
                        )
                        .child(
                            text(meta_line)
                                .font(TextStyle::new(11.5, 450.0))
                                .color(n.ink_3)
                                .max_lines(1),
                        ),
                ),
        )
        .child(right);

    let mut item = col()
        .key(offer_key)
        .w_full()
        .pl(pad_left)
        .pr(pad_right)
        .py(12.0)
        .gap(8.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], n.line)
        .child(body);

    if let Some((transferred, total)) = progress {
        let ratio = if total > 0 {
            (transferred as f32 / total as f32).clamp(0.0, 1.0)
        } else {
            1.0
        };
        item = item.child(
            row()
                .w_full()
                .h(2.0)
                .radius(1.0)
                .fill(n.track)
                .child(row().w_frac(ratio).h(2.0).radius(1.0).fill(n.fill)),
        );
    }
    item
}

fn payload_title(payload: &OfferPayload) -> String {
    match payload {
        OfferPayload::Files { files } => match files.as_slice() {
            [] => "Files".into(),
            [file] => file.name.clone(),
            [first, rest @ ..] => format!("{} + {} more", first.name, rest.len()),
        },
        OfferPayload::Link { url, title } => title
            .clone()
            .filter(|title| !title.is_empty())
            .unwrap_or_else(|| url.clone()),
        OfferPayload::Text { text } => text.replace('\n', " "),
    }
}

fn payload_meta(record: &DropRecord) -> String {
    match (&record.payload, &record.status) {
        (OfferPayload::Files { .. }, DropStatus::Transferring { transferred, total }) => {
            format!("{} / {}", format_bytes(*transferred), format_bytes(*total))
        }
        (OfferPayload::Files { files }, _) => {
            let total: u64 = files.iter().map(|file| file.size).sum();
            format_bytes(total)
        }
        (OfferPayload::Link { .. }, _) => "Link".into(),
        (OfferPayload::Text { .. }, _) => "Text".into(),
    }
}

fn composer(s: &State, n: Palette) -> El {
    let placeholder = match s.selected_peer() {
        Some(peer) => format!("Drop files anywhere, or send a link / note to {}...", peer.name),
        None => "Drop files anywhere, or send a link / note...".to_string(),
    };

    row()
        .key("composer")
        .w_full()
        .h(FOOTER_H)
        .px(16.0)
        .gap(8.0)
        .items_center()
        .fill(n.bg_subtle)
        .border_sides([1.0, 0.0, 0.0, 0.0], n.line)
        .child(
            row()
                .key("quick-input-wrap")
                .grow(1.0)
                .min_w(0.0)
                .h(34.0)
                .pl(1.0)
                .pr(10.0)
                .gap(4.0)
                .radius(7.0)
                .fill(n.bg)
                .border(1.0, n.line_strong)
                .center_y()
                .child(icon_button(
                    "choose-files",
                    "Attach files",
                    attach_icon(n.ink_2, 16.0),
                    n,
                    IconTone::Ghost,
                    32.0,
                    5.0,
                    |_s: &mut State, tx: &mut Tx| {
                        tx.pick_files(
                            FileDialogOptions {
                                title: "Choose files to send".into(),
                                ..Default::default()
                            },
                            |s: &mut State, result, _tx: &mut Tx| match result {
                                Ok(Some(files)) if !files.is_empty() => {
                                    state::send_file_handles(s, files);
                                }
                                Ok(Some(_)) | Ok(None) => {}
                                Err(err) => {
                                    s.notice = Some(Notice::error(format!(
                                        "Couldn't open the file picker: {err}"
                                    )));
                                }
                            },
                        );
                    },
                ))
                .child(
                    text_input(&s.quick_send, TextStyle::new(12.5, 450.0))
                        .key("quick-input")
                        .label("Link or note")
                        .placeholder(placeholder, n.ink_3)
                        .color(n.ink)
                        .single_line()
                        .grow(1.0)
                        .min_w(0.0)
                        .on_edit(|s: &mut State| &mut s.quick_send)
                        .on_submit(|s: &mut State, _tx: &mut Tx| state::send_quick(s)),
                ),
        )
        .child(icon_button(
            "quick-send-button",
            "Send",
            send_icon(n.solid_ink, 16.0),
            n,
            IconTone::Solid,
            32.0,
            6.0,
            |s: &mut State, _tx: &mut Tx| state::send_quick(s),
        ))
}

fn drop_overlay(s: &State, n: Palette) -> El {
    let (title, subtitle) = match s.selected_peer() {
        Some(peer) if peer.app_ready => (
            format!("Release to send to {}", peer.name),
            "Files transfer directly, peer to peer.".to_string(),
        ),
        Some(peer) => (
            format!("{} isn't ready yet", peer.name),
            format!("Taildrop isn't running on {}.", peer.name),
        ),
        None => (
            "Select a device first".to_string(),
            "Pick a device on the left, then drop files here.".to_string(),
        ),
    };
    col()
        .key("drop-overlay")
        .pin(Some(8.0), Some(8.0), Some(8.0), Some(8.0))
        .center()
        .gap(4.0)
        .radius(10.0)
        .fill(n.bg.mix(n.bg_subtle, 0.55))
        .border(1.5, n.line_strong)
        .border_dash(5.0, 4.0)
        .child(
            text(title)
                .font(TextStyle::new(13.5, 600.0))
                .color(n.ink)
                .align(Align::Center),
        )
        .child(
            text(subtitle)
                .font(TextStyle::new(12.0, 450.0))
                .color(n.ink_3)
                .align(Align::Center),
        )
}

// ---------------------------------------------------------------------------
// Mobile layout (viewport narrower than 560 pt)
// ---------------------------------------------------------------------------

fn mobile_view(s: &State, cx: &mut Cx<State>, n: Palette) -> El {
    let [top, right, bottom, left] = cx.safe_area();
    let bottom_pad = bottom.max(cx.keyboard_inset());
    let feed: Vec<El> = if s.records.is_empty() {
        vec![mobile_feed_empty_state(s, n, left, right)]
    } else {
        s.records
            .iter()
            .map(|record| feed_row(record, n, 16.0 + left, 16.0 + right))
            .collect()
    };

    let mut root = col()
        .key("taildrop-mobile")
        .w_full()
        .h_full()
        .fill(n.bg)
        .child(mobile_top_bar(s, n, top, left, right))
        .children(
            s.add_peer_open
                .then(|| add_peer_bar(s, n, "mobile-add-peer", 12.0 + left, 12.0 + right, 36.0)),
        )
        .children(
            s.notice
                .as_ref()
                .map(|notice| notice_banner(notice, n, 14.0 + left, 14.0 + right)),
        )
        .child(mobile_peer_strip(s, n, left, right))
        .children(
            s.pending_share
                .as_ref()
                .map(|share| pending_share_bar(s, share, n, 14.0 + left, 10.0 + right)),
        )
        .child(
            col()
                .key("mobile-feed")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .fill(n.bg)
                .children(feed),
        )
        .child(mobile_composer(s, n, left, right, bottom_pad));

    if s.settings_open {
        root = root.child(mobile_settings_view(s, n, top, left, right, bottom));
    }
    root
}

fn mobile_top_bar(s: &State, n: Palette, top: f32, left: f32, right: f32) -> El {
    let dot_color = if s.listening {
        n.dot_ready
    } else if s.startup_error.is_some() {
        n.dot_error
    } else {
        n.dot_offline
    };
    let refresh_label = if s.refreshing { "Refreshing…" } else { "Refresh" };
    col()
        .key("mobile-top-bar")
        .w_full()
        .pt(top)
        .fill(n.bg)
        .border_sides([0.0, 0.0, 1.0, 0.0], n.line)
        .child(
            row()
                .w_full()
                .h(HEADER_H)
                .pl(14.0 + left)
                .pr(8.0 + right)
                .gap(8.0)
                .items_center()
                .justify_between()
                .child(
                    col()
                        .gap(2.0)
                        .min_w(0.0)
                        .grow(1.0)
                        .child(
                            text("Taildrop")
                                .font(TextStyle::new(14.0, 600.0).tracking(-0.15))
                                .color(n.ink)
                                .max_lines(1),
                        )
                        .child(
                            row()
                                .gap(6.0)
                                .items_center()
                                .min_w(0.0)
                                .child(dot(dot_color, 6.0))
                                .child(
                                    text(local_status_text(s))
                                        .font(TextStyle::new(11.0, 450.0).mono())
                                        .color(n.ink_3)
                                        .max_lines(1)
                                        .grow(1.0)
                                        .min_w(0.0),
                                ),
                        ),
                )
                .child(
                    row()
                        .gap(2.0)
                        .items_center()
                        .children(
                            s.available_update.as_ref().map(|upd| {
                                update_pill(&upd.version, s.settings_open, n, "mobile-update-pill", 28.0)
                            }),
                        )
                        .child(icon_button(
                            "mobile-add-peer-toggle",
                            "Add peer",
                            plus_icon(if s.add_peer_open { n.ink } else { n.ink_2 }, 17.0),
                            n,
                            IconTone::Ghost,
                            36.0,
                            8.0,
                            |s: &mut State, _tx: &mut Tx| state::toggle_add_peer(s),
                        ))
                        .child(icon_button(
                            "mobile-refresh-peers",
                            refresh_label,
                            refresh_icon(if s.refreshing { n.ink_3 } else { n.ink_2 }, 17.0),
                            n,
                            IconTone::Ghost,
                            36.0,
                            8.0,
                            |s: &mut State, _tx: &mut Tx| state::request_refresh(s),
                        ))
                        .child(settings_toggle_button(
                            s,
                            n,
                            "mobile-settings-toggle",
                            36.0,
                            8.0,
                            17.0,
                        )),
                ),
        )
}

fn update_pill(
    version: &str,
    active: bool,
    n: Palette,
    key: &str,
    height: f32,
) -> El {
    let (fill, hover_fill, press_fill, border, fg) = if active {
        (n.solid_bg, n.solid_hover, n.solid_press, n.solid_bg, n.solid_ink)
    } else {
        (n.bg_subtle, n.bg_hover, n.bg_selected, n.line_strong, n.ink)
    };
    row()
        .key(key)
        .role("button")
        .label(format!("Update available: v{version}"))
        .focusable(true)
        .cursor(Cursor::Pointer)
        .h(height)
        .px(9.0)
        .gap(5.0)
        .items_center()
        .radius(height / 2.0)
        .fill(fill)
        .border(1.0, border)
        .hover_fill(hover_fill)
        .press_fill(press_fill)
        .on_press(|s: &mut State, _tx: &mut Tx| state::open_settings(s))
        .child(download_icon(fg, 13.0))
        .child(
            text(format!("v{version}"))
                .font(TextStyle::new(11.5, 550.0).mono())
                .color(fg)
                .max_lines(1),
        )
}

fn settings_toggle_button(
    s: &State,
    n: Palette,
    key: &str,
    size: f32,
    corner: f32,
    icon_size: f32,
) -> El {
    let color = if s.settings_open { n.ink } else { n.ink_2 };
    icon_button(
        key,
        "Settings",
        settings_icon(color, icon_size),
        n,
        IconTone::Ghost,
        size,
        corner,
        |s: &mut State, _tx: &mut Tx| state::toggle_settings(s),
    )
}

fn desktop_settings_drawer(s: &State, n: Palette) -> El {
    row()
        .key("desktop-settings-backdrop")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(n.backdrop)
        .on_escape(|s: &mut State, _tx: &mut Tx| {
            s.settings_open = false;
        })
        .on_back_gesture(|s: &mut State, ev: BackGestureEvent, _tx: &mut Tx| {
            if matches!(ev, BackGestureEvent::Committed) {
                s.settings_open = false;
            }
            true
        })
        .child(
            el()
                .key("desktop-settings-scrim")
                .grow(1.0)
                .h_full()
                .on_press(|s: &mut State| {
                    s.settings_open = false;
                }),
        )
        .child(
            col()
                .key("desktop-settings-drawer")
                .w(292.0)
                .h_full()
                .fill(n.bg)
                .border_sides([0.0, 0.0, 0.0, 1.0], n.line_strong)
                .child(
                    row()
                        .w_full()
                        .h(HEADER_H)
                        .pl(16.0)
                        .pr(10.0)
                        .items_center()
                        .justify_between()
                        .border_sides([0.0, 0.0, 1.0, 0.0], n.line)
                        .child(
                            text("Settings")
                                .font(TextStyle::new(14.0, 600.0).tracking(-0.15))
                                .color(n.ink),
                        )
                        .child(icon_button(
                            "desktop-settings-close",
                            "Close settings",
                            close_icon(n.ink_2, 14.0),
                            n,
                            IconTone::Ghost,
                            28.0,
                            6.0,
                            |s: &mut State, _tx: &mut Tx| {
                                s.settings_open = false;
                            },
                        )),
                )
                .child(settings_body(s, n, 16.0, 16.0, 16.0)),
        )
}

fn mobile_settings_view(
    s: &State,
    n: Palette,
    top: f32,
    left: f32,
    right: f32,
    bottom: f32,
) -> El {
    col()
        .key("mobile-settings-page")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(n.bg)
        .on_escape(|s: &mut State, _tx: &mut Tx| {
            s.settings_open = false;
        })
        .on_back_gesture(|s: &mut State, ev: BackGestureEvent, _tx: &mut Tx| {
            if matches!(ev, BackGestureEvent::Committed) {
                s.settings_open = false;
            }
            true
        })
        .child(
            col()
                .w_full()
                .pt(top)
                .fill(n.bg)
                .border_sides([0.0, 0.0, 1.0, 0.0], n.line)
                .child(
                    row()
                        .w_full()
                        .h(HEADER_H)
                        .pl(8.0 + left)
                        .pr(12.0 + right)
                        .gap(6.0)
                        .items_center()
                        .child(icon_button(
                            "mobile-settings-back",
                            "Back",
                            back_icon(n.ink, 17.0),
                            n,
                            IconTone::Ghost,
                            36.0,
                            8.0,
                            |s: &mut State, _tx: &mut Tx| {
                                s.settings_open = false;
                            },
                        ))
                        .child(
                            text("Settings")
                                .font(TextStyle::new(14.5, 600.0).tracking(-0.15))
                                .color(n.ink),
                        ),
                ),
        )
        .child(settings_body(s, n, 16.0 + left, 16.0 + right, 16.0 + bottom))
}

fn settings_body(s: &State, n: Palette, pad_left: f32, pad_right: f32, pad_bottom: f32) -> El {
    let dot_color = if s.listening {
        n.dot_ready
    } else if s.startup_error.is_some() {
        n.dot_error
    } else {
        n.dot_offline
    };
    let tailscale_ip = s
        .tailscale_ip
        .clone()
        .unwrap_or_else(|| "Not detected".to_string());
    let listener_port = if s.listening {
        s.listen_addr
            .as_deref()
            .and_then(|a| a.rsplit_once(':').map(|(_, p)| p.to_string()))
            .unwrap_or_else(|| state::DEFAULT_PORT.to_string())
    } else if s.startup_error.is_some() {
        "Unavailable".to_string()
    } else {
        "Starting…".to_string()
    };

    col()
        .key("settings-body")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec::default())
        .pl(pad_left)
        .pr(pad_right)
        .pt(16.0)
        .pb(pad_bottom)
        .gap(16.0)
        .child(
            col()
                .w_full()
                .gap(6.0)
                .child(settings_section_label("THIS DEVICE", n))
                .child(
                    col()
                        .w_full()
                        .radius(10.0)
                        .fill(n.bg_subtle)
                        .border(1.0, n.line)
                        .child(settings_kv_row("Name", s.device_name.clone(), false, false, n))
                        .child(settings_kv_row("Tailscale IP", tailscale_ip, true, true, n))
                        .child(
                            row()
                                .w_full()
                                .px(12.0)
                                .py(11.0)
                                .items_center()
                                .justify_between()
                                .border_sides([1.0, 0.0, 0.0, 0.0], n.line)
                                .child(
                                    text("Listener")
                                        .font(TextStyle::new(12.5, 450.0))
                                        .color(n.ink_2),
                                )
                                .child(
                                    row()
                                        .gap(6.0)
                                        .items_center()
                                        .child(dot(dot_color, 6.0))
                                        .child(
                                            text(listener_port)
                                                .font(TextStyle::new(12.5, 500.0).mono())
                                                .color(n.ink),
                                        ),
                                ),
                        ),
                ),
        )
        .child(
            col()
                .w_full()
                .gap(6.0)
                .child(settings_section_label("UPDATES", n))
                .child(settings_update_card(s, n)),
        )
}

fn settings_section_label(label: &str, n: Palette) -> El {
    text(label)
        .font(TextStyle::new(10.5, 600.0).tracking(0.6))
        .color(n.ink_3)
        .pl(2.0)
}

fn settings_kv_row(key: &str, value: String, mono: bool, top_border: bool, n: Palette) -> El {
    let mut style = TextStyle::new(12.5, 500.0);
    if mono {
        style = style.mono();
    }
    let mut r = row()
        .w_full()
        .px(12.0)
        .py(11.0)
        .gap(10.0)
        .items_center()
        .justify_between();
    if top_border {
        r = r.border_sides([1.0, 0.0, 0.0, 0.0], n.line);
    }
    r.child(text(key).font(TextStyle::new(12.5, 450.0)).color(n.ink_2))
        .child(text(value).font(style).color(n.ink).max_lines(1))
}

fn progress_bar(ratio: f32, n: Palette) -> El {
    row()
        .w_full()
        .h(4.0)
        .radius(2.0)
        .fill(n.track)
        .child(row().w_frac(ratio).h(4.0).radius(2.0).fill(n.fill))
}

fn settings_update_card(s: &State, n: Palette) -> El {
    let card = col()
        .w_full()
        .radius(10.0)
        .fill(n.bg_subtle)
        .border(1.0, n.line)
        .px(12.0)
        .py(12.0)
        .gap(10.0);

    if let Some(dl) = &s.update_download {
        let ratio = if dl.total > 0 {
            (dl.downloaded as f32 / dl.total as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let pct = (ratio * 100.0).round() as u32;
        let size_meta = if dl.total > 0 {
            format!("{} / {}", format_bytes(dl.downloaded), format_bytes(dl.total))
        } else {
            format_bytes(dl.downloaded)
        };
        return card
            .child(
                row()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap(8.0)
                    .child(
                        text(format!("Downloading v{}…", dl.version))
                            .font(TextStyle::new(12.5, 600.0))
                            .color(n.ink),
                    )
                    .child(
                        text(format!("{pct}%"))
                            .font(TextStyle::new(11.0, 500.0).mono())
                            .color(n.ink_2),
                    ),
            )
            .child(progress_bar(ratio, n))
            .child(
                row()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .child(
                        text(size_meta)
                            .font(TextStyle::new(11.0, 450.0).mono())
                            .color(n.ink_3),
                    )
                    .child(
                        text(crate::updater::platform_target_label())
                            .font(TextStyle::new(11.0, 450.0).mono())
                            .color(n.ink_3),
                    ),
            );
    }

    if let Some(upd) = &s.available_update {
        let mut meta = format!("v{} → v{}", s.app_version, upd.version);
        if let Some(bytes) = upd.size_bytes {
            meta.push_str(&format!(" · {}", format_bytes(bytes)));
        }
        let next_ver = upd.version.clone();
        card.child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .gap(8.0)
                .child(
                    col()
                        .gap(2.0)
                        .min_w(0.0)
                        .grow(1.0)
                        .child(
                            text("Update available")
                                .font(TextStyle::new(12.5, 600.0))
                                .color(n.ink),
                        )
                        .child(
                            text(meta)
                                .font(TextStyle::new(11.0, 450.0).mono())
                                .color(n.ink_3)
                                .max_lines(1),
                        ),
                )
                .child(
                    row()
                        .px(7.0)
                        .py(3.0)
                        .radius(999.0)
                        .fill(n.bg_selected)
                        .child(
                            text("New")
                                .font(TextStyle::new(11.0, 600.0))
                                .color(n.ink),
                        ),
                ),
        )
        .children(upd.notes.as_ref().map(|notes| {
            text(notes.clone())
                .font(TextStyle::new(11.5, 450.0))
                .color(n.ink_3)
                .wrap()
                .w_full()
        }))
        .child(
            row()
                .key("settings-download-install")
                .role("button")
                .label(format!("Download and install v{next_ver}"))
                .focusable(true)
                .cursor(Cursor::Pointer)
                .w_full()
                .h(36.0)
                .px(14.0)
                .gap(6.0)
                .center()
                .radius(8.0)
                .fill(n.solid_bg)
                .hover_fill(n.solid_hover)
                .press_fill(n.solid_press)
                .on_press(|s: &mut State, _tx: &mut Tx| state::trigger_update_now(s))
                .child(download_icon(n.solid_ink, 14.0))
                .child(
                    text(format!("Download & install v{next_ver}"))
                        .font(TextStyle::new(12.5, 600.0))
                        .color(n.solid_ink),
                ),
        )
    } else {
        let btn_label = if s.checking_updates {
            "Checking…"
        } else {
            "Check"
        };
        card.child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .gap(8.0)
                .child(
                    col()
                        .gap(2.0)
                        .min_w(0.0)
                        .grow(1.0)
                        .child(
                            row()
                                .gap(6.0)
                                .items_center()
                                .child(check_icon(n.ink, 13.5))
                                .child(
                                    text("Up to date")
                                        .font(TextStyle::new(12.5, 600.0))
                                        .color(n.ink),
                                ),
                        )
                        .child(
                            text(format!("Taildrop v{}", s.app_version))
                                .font(TextStyle::new(11.0, 450.0).mono())
                                .color(n.ink_3),
                        ),
                )
                .child(
                    row()
                        .key("settings-check-updates")
                        .role("button")
                        .label("Check for updates")
                        .focusable(true)
                        .cursor(Cursor::Pointer)
                        .h(30.0)
                        .px(11.0)
                        .center()
                        .radius(7.0)
                        .fill(Color::TRANSPARENT)
                        .border(1.0, n.line_strong)
                        .hover_fill(n.bg_hover)
                        .press_fill(n.bg_selected)
                        .on_press(|s: &mut State, _tx: &mut Tx| state::trigger_update_now(s))
                        .child(
                            text(btn_label)
                                .font(TextStyle::new(12.0, 500.0))
                                .color(if s.checking_updates { n.ink_3 } else { n.ink }),
                        ),
                ),
        )
    }
}

fn local_status_text(s: &State) -> String {
    if let Some(ip) = &s.tailscale_ip {
        return ip.clone();
    }
    if !s.listening {
        return if s.startup_error.is_some() {
            "Listener unavailable".into()
        } else {
            "Starting listener…".into()
        };
    }
    "No Tailscale IP".into()
}

fn add_peer_bar(
    s: &State,
    n: Palette,
    key: &str,
    pad_left: f32,
    pad_right: f32,
    height: f32,
) -> El {
    row()
        .key(key)
        .w_full()
        .pl(pad_left)
        .pr(pad_right)
        .py(8.0)
        .gap(6.0)
        .items_center()
        .fill(n.bg_subtle)
        .border_sides([0.0, 0.0, 1.0, 0.0], n.line)
        .on_escape(|s: &mut State, _tx: &mut Tx| {
            s.add_peer_open = false;
        })
        .on_back_gesture(|s: &mut State, ev: BackGestureEvent, _tx: &mut Tx| {
            if matches!(ev, BackGestureEvent::Committed) {
                s.add_peer_open = false;
            }
            true
        })
        .child(
            row()
                .grow(1.0)
                .min_w(0.0)
                .h(height)
                .px(8.0)
                .radius(7.0)
                .fill(n.bg)
                .border(1.0, n.line_strong)
                .center_y()
                .child(
                    text_input(&s.add_peer_input, TextStyle::new(12.0, 450.0))
                        .key(format!("{key}-input"))
                        .label("Tailscale IP or hostname")
                        .placeholder("Tailscale IP or hostname...", n.ink_3)
                        .color(n.ink)
                        .single_line()
                        .grow(1.0)
                        .min_w(0.0)
                        .on_edit(|s: &mut State| &mut s.add_peer_input)
                        .on_submit(|s: &mut State, _tx: &mut Tx| state::submit_add_peer(s)),
                ),
        )
        .child(solid_button_h(
            format!("{key}-submit"),
            "Add",
            height,
            n,
            |s: &mut State, _tx: &mut Tx| state::submit_add_peer(s),
        ))
}

fn mobile_peer_strip(s: &State, n: Palette, left: f32, right: f32) -> El {
    let content = if s.peers.is_empty() {
        let hint = if s.refreshing {
            "Scanning your tailnet…"
        } else {
            "No devices yet — tap + to add a peer"
        };
        row()
            .h(56.0)
            .pl(14.0 + left)
            .pr(14.0 + right)
            .items_center()
            .child(
                text(hint)
                    .font(TextStyle::new(12.0, 450.0))
                    .color(n.ink_3)
                    .max_lines(1),
            )
    } else {
        row()
            .h(56.0)
            .pl(12.0 + left)
            .pr(12.0 + right)
            .gap(8.0)
            .items_center()
            .children(
                s.peers
                    .iter()
                    .map(|peer| mobile_peer_chip(peer, s.selected == Some(peer.addr), n)),
            )
    };
    row()
        .key("mobile-peer-strip")
        .w_full()
        .h(56.0)
        .scroll_x()
        .fill(n.bg)
        .border_sides([0.0, 0.0, 1.0, 0.0], n.line)
        .child(content)
}

fn mobile_peer_chip(peer: &PeerStatus, selected: bool, n: Palette) -> El {
    let addr = peer.addr;
    let (status_color, _) = peer_status(peer, n);
    let os = os_label(&peer.os);
    let label = format!("Select {} ({os})", peer.name);
    let fill = if selected { n.bg_selected } else { n.bg_subtle };
    let hover_fill = if selected { n.bg_selected } else { n.bg_hover };
    row()
        .key(format!("mobile-peer-{addr}"))
        .role("button")
        .label(label)
        .focusable(true)
        .cursor(Cursor::Pointer)
        .h(34.0)
        .px(12.0)
        .gap(7.0)
        .items_center()
        .radius(17.0)
        .fill(fill)
        .border(1.0, if selected { n.line_strong } else { n.line })
        .hover_fill(hover_fill)
        .press_fill(n.bg_selected)
        .on_press(move |s: &mut State| {
            s.selected = Some(addr);
            if s.notice.as_ref().is_some_and(|notice| notice.kind == NoticeKind::Error) {
                s.notice = None;
            }
        })
        .child(dot(status_color, 6.0))
        .child(
            text(peer.name.clone())
                .font(TextStyle::new(12.5, 500.0))
                .color(if selected { n.ink } else { n.ink_2 })
                .max_lines(1),
        )
}

fn mobile_feed_empty_state(s: &State, n: Palette, left: f32, right: f32) -> El {
    let hint = match s.selected_peer() {
        Some(peer) if peer.app_ready => {
            format!("Send files, a link, or a note to {}.", peer.name)
        }
        Some(peer) => format!("{} is listed, but Taildrop isn't running there yet.", peer.name),
        None => "Tap + to add a peer by Tailscale IP.".to_string(),
    };
    col()
        .key("mobile-feed-empty")
        .w_full()
        .pl(16.0 + left)
        .pr(16.0 + right)
        .pt(32.0)
        .gap(6.0)
        .items_center()
        .child(
            text("No transfers yet")
                .font(TextStyle::new(13.0, 550.0))
                .color(n.ink_2)
                .align(Align::Center),
        )
        .child(
            text(hint)
                .font(TextStyle::new(12.0, 450.0))
                .color(n.ink_3)
                .align(Align::Center)
                .wrap()
                .w_full(),
        )
}

fn mobile_composer(s: &State, n: Palette, left: f32, right: f32, bottom_pad: f32) -> El {
    let placeholder = match s.selected_peer() {
        Some(peer) => format!("Message {}...", peer.name),
        None => "Drop files or type a note...".to_string(),
    };
    col()
        .key("mobile-composer")
        .w_full()
        .pb(bottom_pad)
        .fill(n.bg_subtle)
        .border_sides([1.0, 0.0, 0.0, 0.0], n.line)
        .child(
            row()
                .w_full()
                .h(FOOTER_H)
                .pl(12.0 + left)
                .pr(12.0 + right)
                .gap(8.0)
                .items_center()
                .child(
                    row()
                        .key("mobile-quick-input-wrap")
                        .grow(1.0)
                        .min_w(0.0)
                        .h(36.0)
                        .pl(1.0)
                        .pr(10.0)
                        .gap(4.0)
                        .radius(8.0)
                        .fill(n.bg)
                        .border(1.0, n.line_strong)
                        .center_y()
                        .child(icon_button(
                            "mobile-choose-files",
                            "Attach files",
                            attach_icon(n.ink_2, 16.0),
                            n,
                            IconTone::Ghost,
                            34.0,
                            6.0,
                            |_s: &mut State, tx: &mut Tx| {
                                tx.pick_files(
                                    FileDialogOptions {
                                        title: "Choose files to send".into(),
                                        ..Default::default()
                                    },
                                    |s: &mut State, result, _tx: &mut Tx| match result {
                                        Ok(Some(files)) if !files.is_empty() => {
                                            state::send_file_handles(s, files);
                                        }
                                        Ok(Some(_)) | Ok(None) => {}
                                        Err(err) => {
                                            s.notice = Some(Notice::error(format!(
                                                "Couldn't open the file picker: {err}"
                                            )));
                                        }
                                    },
                                );
                            },
                        ))
                        .child(
                            text_input(&s.quick_send, TextStyle::new(13.0, 450.0))
                                .key("mobile-quick-input")
                                .label("Link or note")
                                .placeholder(placeholder, n.ink_3)
                                .color(n.ink)
                                .single_line()
                                .grow(1.0)
                                .min_w(0.0)
                                .on_edit(|s: &mut State| &mut s.quick_send)
                                .on_submit(|s: &mut State, _tx: &mut Tx| state::send_quick(s)),
                        ),
                )
                .child(icon_button(
                    "mobile-quick-send-button",
                    "Send",
                    send_icon(n.solid_ink, 16.0),
                    n,
                    IconTone::Solid,
                    36.0,
                    8.0,
                    |s: &mut State, _tx: &mut Tx| state::send_quick(s),
                )),
        )
}

// ---------------------------------------------------------------------------
// Shared pieces
// ---------------------------------------------------------------------------

fn dot(color: Color, size: f32) -> El {
    el().size(size, size).radius(size * 0.5).fill(color)
}

// ---------------------------------------------------------------------------
// Monochrome vector icons (16×16 viewBox unless noted, SVG path data rendered by Rune)
// ---------------------------------------------------------------------------

fn icon_canvas(shape: Shape, size: f32) -> El {
    canvas(shape).size(size, size)
}

fn refresh_icon(color: Color, size: f32) -> El {
    let shape = Shape::new().view_box(16.0, 16.0).stroke_svg(
        "M14 8a6 6 0 1 1-6-6c1.68 0 3.29.67 4.49 1.83L14 5.33M14 2v3.33h-3.33",
        1.5,
        LineCap::Round,
        color,
    );
    icon_canvas(shape, size)
}

fn plus_icon(color: Color, size: f32) -> El {
    let shape = Shape::new().view_box(16.0, 16.0).stroke_svg(
        "M8 3.25v9.5M3.25 8h9.5",
        1.5,
        LineCap::Round,
        color,
    );
    icon_canvas(shape, size)
}

fn attach_icon(color: Color, size: f32) -> El {
    let shape = Shape::new().view_box(16.0, 16.0).stroke_svg(
        "M11 5.5v5a3 3 0 0 1-6 0V4a2 2 0 0 1 4 0v6a1 1 0 0 1-2 0V5",
        1.5,
        LineCap::Round,
        color,
    );
    icon_canvas(shape, size)
}

fn send_icon(color: Color, size: f32) -> El {
    let shape = Shape::new().view_box(16.0, 16.0).stroke_svg(
        "M8 13V3M3.75 7.25L8 3l4.25 4.25",
        1.6,
        LineCap::Round,
        color,
    );
    icon_canvas(shape, size)
}

fn file_icon(color: Color, size: f32) -> El {
    let shape = Shape::new().view_box(16.0, 16.0).stroke_svg(
        "M9.25 1.75H4.5A1.25 1.25 0 0 0 3.25 3v10a1.25 1.25 0 0 0 1.25 1.25h7A1.25 1.25 0 0 0 12.75 13V5.25ZM9.25 1.75v3.5h3.5",
        1.4,
        LineCap::Round,
        color,
    );
    icon_canvas(shape, size)
}

fn folder_icon(color: Color, size: f32) -> El {
    let shape = Shape::new().view_box(16.0, 16.0).stroke_svg(
        "M2 12V4a1.5 1.5 0 0 1 1.5-1.5h2.6c.55 0 1.07.3 1.35.78l.42.72h4.63A1.5 1.5 0 0 1 14 5.5V12a1.5 1.5 0 0 1-1.5 1.5h-9A1.5 1.5 0 0 1 2 12Z",
        1.4,
        LineCap::Round,
        color,
    );
    icon_canvas(shape, size)
}

fn close_icon(color: Color, size: f32) -> El {
    let shape = Shape::new().view_box(16.0, 16.0).stroke_svg(
        "M4.25 4.25l7.5 7.5M11.75 4.25l-7.5 7.5",
        1.5,
        LineCap::Round,
        color,
    );
    icon_canvas(shape, size)
}

/// Gear drawn on a 24×24 grid; stroke width is in points, so it isn't scaled by the view box.
fn settings_icon(color: Color, size: f32) -> El {
    let shape = Shape::new().view_box(24.0, 24.0).stroke_svg(
        "M9.671 4.136a2.34 2.34 0 0 1 4.659 0 2.34 2.34 0 0 0 3.319 1.915 2.34 2.34 0 0 1 2.33 4.033 2.34 2.34 0 0 0 0 3.831 2.34 2.34 0 0 1-2.33 4.033 2.34 2.34 0 0 0-3.319 1.915 2.34 2.34 0 0 1-4.659 0 2.34 2.34 0 0 0-3.32-1.915 2.34 2.34 0 0 1-2.33-4.033 2.34 2.34 0 0 0 0-3.831A2.34 2.34 0 0 1 6.35 6.051a2.34 2.34 0 0 0 3.319-1.915M9 12a3 3 0 1 0 6 0a3 3 0 1 0-6 0",
        1.3,
        LineCap::Round,
        color,
    );
    icon_canvas(shape, size)
}

fn download_icon(color: Color, size: f32) -> El {
    let shape = Shape::new().view_box(16.0, 16.0).stroke_svg(
        "M8 2.5v7.5M5 7.25L8 10.25l3-3M2.75 11.75v1a1.25 1.25 0 0 0 1.25 1.25h8a1.25 1.25 0 0 0 1.25-1.25v-1",
        1.45,
        LineCap::Round,
        color,
    );
    icon_canvas(shape, size)
}

fn back_icon(color: Color, size: f32) -> El {
    let shape = Shape::new().view_box(16.0, 16.0).stroke_svg(
        "M10 3.5L5.5 8 10 12.5",
        1.5,
        LineCap::Round,
        color,
    );
    icon_canvas(shape, size)
}

fn check_icon(color: Color, size: f32) -> El {
    let shape = Shape::new().view_box(16.0, 16.0).stroke_svg(
        "M3.5 8.5l3 3 6-6.5",
        1.6,
        LineCap::Round,
        color,
    );
    icon_canvas(shape, size)
}

#[derive(Clone, Copy)]
enum IconTone {
    /// Transparent square icon button with a subtle hover fill and no border.
    Ghost,
    /// High-contrast monochrome square icon button (near-white on dark, near-black on light).
    Solid,
}

fn icon_button(
    key: impl Into<String>,
    label: impl Into<String>,
    icon: El,
    n: Palette,
    tone: IconTone,
    size: f32,
    corner: f32,
    on_press: impl Fn(&mut State, &mut Tx) + 'static,
) -> El {
    let key = key.into();
    let label = label.into();
    let (fill, hover_fill, press_fill) = match tone {
        IconTone::Ghost => (Color::TRANSPARENT, n.bg_hover, n.bg_selected),
        IconTone::Solid => (n.solid_bg, n.solid_hover, n.solid_press),
    };
    row()
        .key(key)
        .role("button")
        .label(label)
        .focusable(true)
        .cursor(Cursor::Pointer)
        .size(size, size)
        .center()
        .radius(corner)
        .fill(fill)
        .hover_fill(hover_fill)
        .press_fill(press_fill)
        .on_press(on_press)
        .child(icon)
}

/// The only coloured elements in the window: device status dots.
fn peer_status(peer: &PeerStatus, n: Palette) -> (Color, &'static str) {
    if peer.app_ready {
        (n.dot_ready, "Ready")
    } else if peer.online {
        (n.dot_online, "Online")
    } else {
        (n.dot_offline, "Offline")
    }
}

/// High-contrast monochrome text CTA: near-white on dark, near-black on light.
fn solid_button(
    key: impl Into<String>,
    label: impl Into<String>,
    n: Palette,
    on_press: impl Fn(&mut State, &mut Tx) + 'static,
) -> El {
    solid_button_h(key, label, 26.0, n, on_press)
}

fn solid_button_h(
    key: impl Into<String>,
    label: impl Into<String>,
    height: f32,
    n: Palette,
    on_press: impl Fn(&mut State, &mut Tx) + 'static,
) -> El {
    let key = key.into();
    let label = label.into();
    row()
        .key(key)
        .role("button")
        .label(label.clone())
        .focusable(true)
        .cursor(Cursor::Pointer)
        .h(height)
        .px(11.0)
        .center()
        .radius(6.0)
        .fill(n.solid_bg)
        .hover_fill(n.solid_hover)
        .press_fill(n.solid_press)
        .on_press(on_press)
        .child(text(label).font(TextStyle::new(12.0, 600.0)).color(n.solid_ink))
}

fn os_label(os: &str) -> String {
    match os.trim().to_ascii_lowercase().as_str() {
        "macos" | "mac" | "darwin" => "macOS".into(),
        "ios" | "iphoneos" => "iOS".into(),
        "android" => "Android".into(),
        "windows" | "win" => "Windows".into(),
        "linux" => "Linux".into(),
        "" => "Device".into(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => "Device".into(),
            }
        }
    }
}

fn format_clock(timestamp: u64) -> String {
    if timestamp == 0 {
        return "--:--".into();
    }
    let local = LocalTime::at(timestamp as i64 * 1000);
    format!("{:02}:{:02}", local.hour, local.minute)
}
