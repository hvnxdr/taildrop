//! The AirDrop / Quick Share-style Taildrop window.

use rune::tok::{self, type_};
use rune::{
    Align, Color, Cursor, Cx, El, FileDialogOptions, LocalTime, ScrollSpec, TextCase, TextStyle,
    Tx, col, el, row, text, text_input,
};
use taildrop_core::protocol::format_bytes;
use taildrop_core::{DropDirection, DropRecord, DropStatus, OfferPayload, PeerStatus};

use crate::state::{self, Notice, NoticeKind, QuickPayload, State};

#[derive(Clone, Copy)]
struct Palette {
    t: tok::Theme,
    dark: bool,
    accent: Color,
    accent_solid: Color,
    accent_hover: Color,
    violet: Color,
    success: Color,
    warning: Color,
    danger: Color,
    sidebar: Color,
}

impl Palette {
    fn new(dark: bool) -> Self {
        let t = tok::theme(dark);
        let accent = tok::accent(0, dark);
        let accent_solid = if dark {
            rune::oklch(0.58, 0.17, 256.0)
        } else {
            rune::oklch(0.54, 0.19, 256.0)
        };
        let accent_hover = if dark {
            rune::oklch(0.63, 0.17, 256.0)
        } else {
            rune::oklch(0.59, 0.19, 256.0)
        };
        let violet = if dark {
            rune::oklch(0.72, 0.15, 300.0)
        } else {
            rune::oklch(0.55, 0.17, 298.0)
        };
        let success = if dark {
            rune::oklch(0.77, 0.16, 152.0)
        } else {
            rune::oklch(0.55, 0.15, 150.0)
        };
        let warning = if dark {
            rune::oklch(0.82, 0.14, 80.0)
        } else {
            rune::oklch(0.60, 0.14, 68.0)
        };
        let danger = if dark {
            rune::oklch(0.72, 0.18, 25.0)
        } else {
            rune::oklch(0.55, 0.19, 25.0)
        };
        Self {
            t,
            dark,
            accent,
            accent_solid,
            accent_hover,
            violet,
            success,
            warning,
            danger,
            sidebar: t.bg.mix(t.card, 0.55),
        }
    }

    fn tint(&self, color: Color, dark_alpha: f32, light_alpha: f32) -> Color {
        color.alpha(if self.dark { dark_alpha } else { light_alpha })
    }

    fn accent_tint(&self) -> Color {
        self.tint(self.accent, 0.16, 0.10)
    }

    fn avatar(&self, name: &str) -> Color {
        let palette = [self.accent, self.violet, self.success, self.warning];
        let hash = name
            .bytes()
            .fold(0usize, |acc, byte| acc.wrapping_mul(31).wrapping_add(byte as usize));
        palette[hash % palette.len()]
    }
}

#[derive(Clone, Copy)]
enum Tone {
    Primary,
    Soft,
    Secondary,
}

pub(crate) fn view(s: &State, cx: &mut Cx<State>) -> El {
    let p = Palette::new(cx.system_dark());
    col()
        .key("taildrop")
        .w_full()
        .h_full()
        .fill(p.t.bg)
        .child(top_bar(s, p))
        .children(s.notice.as_ref().map(|notice| notice_banner(notice, p)))
        .child(
            row()
                .key("main")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .child(sidebar(s, p))
                .child(right_column(s, p)),
        )
}

fn top_bar(s: &State, p: Palette) -> El {
    let t = p.t;
    let endpoint = endpoint_line(s);
    let (status_color, status_label) = if s.listening {
        (p.success, "Listening")
    } else if s.startup_error.is_some() {
        (p.danger, "Offline")
    } else {
        (p.warning, "Starting…")
    };
    let refresh_label = if s.refreshing { "Refreshing…" } else { "Refresh" };

    row()
        .key("top-bar")
        .w_full()
        .h(62.0)
        .px(18.0)
        .gap(12.0)
        .center_y()
        .fill(t.bg)
        .border_sides([0.0, 0.0, 1.0, 0.0], t.separator)
        .child(
            row()
                .size(34.0, 34.0)
                .radius(10.0)
                .center()
                .fill(p.accent_solid)
                .child(text("T").font(TextStyle::new(17.0, 700.0)).color(Color::WHITE)),
        )
        .child(
            col()
                .gap(2.0)
                .min_w(0.0)
                .grow(1.0)
                .child(text("Taildrop").font(TextStyle::new(16.0, 650.0)).color(t.text))
                .child(
                    row()
                        .gap(6.0)
                        .items_center()
                        .min_w(0.0)
                        .child(
                            text(s.device_name.clone())
                                .font(type_::LABEL)
                                .color(t.text_secondary)
                                .max_lines(1),
                        )
                        .child(el().size(3.0, 3.0).radius(1.5).fill(t.text_secondary.alpha(0.55)))
                        .child(
                            text(endpoint)
                                .font(type_::MONO_CAPTION.mono())
                                .color(t.text_secondary)
                                .max_lines(1),
                        ),
                ),
        )
        .child(
            row()
                .h(28.0)
                .px(10.0)
                .gap(6.0)
                .radius(14.0)
                .center_y()
                .fill(p.tint(status_color, 0.12, 0.10))
                .border(1.0, p.tint(status_color, 0.26, 0.22))
                .child(el().size(8.0, 8.0).radius(4.0).fill(status_color))
                .child(text(status_label).font(type_::LABEL).color(status_color)),
        )
        .child(button(
            "refresh-peers",
            refresh_label,
            p,
            Tone::Secondary,
            false,
            |s: &mut State, _tx: &mut Tx| state::request_refresh(s),
        ))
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

fn notice_banner(notice: &Notice, p: Palette) -> El {
    let t = p.t;
    let color = match notice.kind {
        NoticeKind::Info => p.accent,
        NoticeKind::Success => p.success,
        NoticeKind::Error => p.danger,
    };
    let glyph = match notice.kind {
        NoticeKind::Info => "i",
        NoticeKind::Success => "✓",
        NoticeKind::Error => "!",
    };
    row()
        .key("notice")
        .w_full()
        .px(18.0)
        .py(8.0)
        .gap(8.0)
        .items_center()
        .fill(p.tint(color, 0.12, 0.08))
        .border_sides([0.0, 0.0, 1.0, 0.0], p.tint(color, 0.18, 0.16))
        .child(
            row()
                .size(18.0, 18.0)
                .radius(9.0)
                .center()
                .fill(color)
                .child(text(glyph).font(TextStyle::new(10.5, 700.0)).color(Color::WHITE)),
        )
        .child(text(notice.text.clone()).font(type_::LABEL).color(t.text).max_lines(2))
}

fn sidebar(s: &State, p: Palette) -> El {
    let t = p.t;
    let count = s.peers.len().to_string();
    let peers: Vec<El> = if s.peers.is_empty() {
        vec![peer_empty_state(s, p)]
    } else {
        s.peers
            .iter()
            .map(|peer| peer_row(peer, s.selected == Some(peer.addr), p))
            .collect()
    };

    col()
        .key("sidebar")
        .w(242.0)
        .h_full()
        .min_h(0.0)
        .fill(p.sidebar)
        .border_sides([0.0, 1.0, 0.0, 0.0], t.separator)
        .px(12.0)
        .py(14.0)
        .gap(10.0)
        .child(
            row()
                .w_full()
                .justify_between()
                .items_center()
                .px(4.0)
                .child(
                    text("Nearby Peers")
                        .font(TextStyle::new(11.5, 650.0))
                        .color(t.text_secondary)
                        .text_case(TextCase::Uppercase),
                )
                .child(
                    row()
                        .h(20.0)
                        .px(7.0)
                        .radius(10.0)
                        .center()
                        .fill(t.control_off)
                        .child(text(count).font(TextStyle::new(11.0, 600.0)).color(t.text_secondary)),
                ),
        )
        .child(
            col()
                .key("peer-list")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .gap(6.0)
                .children(peers),
        )
        .child(
            row()
                .w_full()
                .px(4.0)
                .gap(6.0)
                .items_center()
                .child(el().size(6.0, 6.0).radius(3.0).fill(p.accent.alpha(0.8)))
                .child(
                    text("Peer-to-peer over your tailnet")
                        .font(TextStyle::new(10.5, 450.0))
                        .color(t.text_secondary.alpha(0.85)),
                ),
        )
}

fn peer_empty_state(s: &State, p: Palette) -> El {
    let t = p.t;
    let title = if s.refreshing {
        "Scanning your tailnet…"
    } else {
        "No nearby peers yet"
    };
    col()
        .key("peers-empty")
        .w_full()
        .pt(22.0)
        .pb(10.0)
        .px(6.0)
        .center()
        .gap(8.0)
        .child(
            row()
                .size(42.0, 42.0)
                .radius(21.0)
                .center()
                .fill(p.accent_tint())
                .border(1.0, p.tint(p.accent, 0.25, 0.20))
                .child(text("T").font(TextStyle::new(16.0, 650.0)).color(p.accent)),
        )
        .child(text(title).font(TextStyle::new(13.0, 600.0)).color(t.text).align(Align::Center))
        .child(
            text("Make sure Tailscale is connected and Taildrop is running on your other devices.")
                .font(TextStyle::new(11.5, 450.0))
                .color(t.text_secondary)
                .align(Align::Center)
                .wrap()
                .w_full(),
        )
        .child(button(
            "scan-again",
            if s.refreshing { "Refreshing…" } else { "Refresh Peers" },
            p,
            Tone::Soft,
            true,
            |s: &mut State, _tx: &mut Tx| state::request_refresh(s),
        ))
}

fn peer_row(peer: &PeerStatus, selected: bool, p: Palette) -> El {
    let t = p.t;
    let addr = peer.addr;
    let (status_color, status_label) = if peer.app_ready {
        (p.success, "Ready")
    } else if peer.online {
        (p.warning, "Online")
    } else {
        (t.text_secondary.alpha(0.65), "Offline")
    };
    let avatar = p.avatar(&peer.name);
    let os = os_label(&peer.os);
    let initial = peer
        .name
        .chars()
        .next()
        .map(|c| c.to_uppercase().collect::<String>())
        .unwrap_or_else(|| "?".into());
    let label = format!("Select {} ({os})", peer.name);
    let fill = if selected { p.accent_tint() } else { t.card };
    let border_width = if selected { 1.5 } else { 1.0 };
    let border_color = if selected {
        p.tint(p.accent, 0.70, 0.60)
    } else {
        t.card_border
    };

    row()
        .key(format!("peer-{addr}"))
        .role("button")
        .label(label)
        .focusable(true)
        .cursor(Cursor::Pointer)
        .w_full()
        .h(56.0)
        .px(9.0)
        .gap(9.0)
        .center_y()
        .radius(12.0)
        .fill(fill)
        .border(border_width, border_color)
        .hover(t.hover)
        .press(t.press)
        .on_press(move |s: &mut State| {
            s.selected = Some(addr);
            if s.notice.as_ref().is_some_and(|notice| notice.kind == NoticeKind::Error) {
                s.notice = None;
            }
        })
        .child(
            row()
                .size(34.0, 34.0)
                .radius(10.0)
                .center()
                .fill(p.tint(avatar, 0.20, 0.15))
                .border(1.0, p.tint(avatar, 0.32, 0.28))
                .child(text(initial).font(TextStyle::new(14.0, 650.0)).color(avatar)),
        )
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(4.0)
                .child(
                    row()
                        .items_center()
                        .gap(6.0)
                        .child(
                            text(peer.name.clone())
                                .font(TextStyle::new(12.5, 600.0))
                                .color(t.text)
                                .max_lines(1)
                                .grow(1.0)
                                .min_w(0.0),
                        )
                        .children(selected.then(|| el().size(7.0, 7.0).radius(3.5).fill(p.accent))),
                )
                .child(
                    row()
                        .items_center()
                        .gap(5.0)
                        .child(el().size(6.0, 6.0).radius(3.0).fill(status_color))
                        .child(
                            text(status_label)
                                .font(TextStyle::new(10.5, 550.0))
                                .color(status_color),
                        )
                        .child(el().size(2.0, 2.0).radius(1.0).fill(t.text_secondary.alpha(0.45)))
                        .child(
                            row()
                                .h(17.0)
                                .px(5.0)
                                .radius(5.0)
                                .center_y()
                                .fill(t.control_off)
                                .child(
                                    text(os)
                                        .font(TextStyle::new(9.5, 600.0))
                                        .color(t.text_secondary),
                                ),
                        ),
                ),
        )
}

fn right_column(s: &State, p: Palette) -> El {
    let activity: Vec<El> = if s.records.is_empty() {
        vec![activity_empty_state(p)]
    } else {
        s.records.iter().map(|record| activity_row(record, p)).collect()
    };

    col()
        .key("right")
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .h_full()
        .px(18.0)
        .py(14.0)
        .gap(10.0)
        .child(drop_zone(s, p))
        .child(quick_send_bar(s, p))
        .child(activity_header(s, p))
        .child(
            col()
                .key("activity-list")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .gap(7.0)
                .children(activity),
        )
}

fn drop_zone(s: &State, p: Palette) -> El {
    let t = p.t;
    let target = s.selected_peer();
    let hover = s.drop_hover;
    let ready = target.is_some_and(|peer| peer.app_ready);
    let title = if hover {
        match target {
            Some(peer) if peer.app_ready => format!("Release to send to {}", peer.name),
            Some(peer) => format!("{} isn't ready yet", peer.name),
            None => "Select a peer first".to_string(),
        }
    } else {
        "Drop files here to send".to_string()
    };
    let subtitle = match target {
        Some(peer) if peer.app_ready => "They'll transfer directly, peer to peer".to_string(),
        Some(peer) => format!("{} is listed, but Taildrop isn't running there", peer.name),
        None => "Pick a nearby peer on the left, then drop files".to_string(),
    };
    let fill = if hover {
        p.tint(p.accent, 0.18, 0.10)
    } else if ready {
        t.card.mix(p.accent, if p.dark { 0.03 } else { 0.025 })
    } else {
        t.card
    };
    let border_color = if hover { p.accent } else { t.card_border };
    let border_width = if hover { 2.0 } else { 1.0 };
    let icon_color = if hover || ready { p.accent } else { t.text_secondary };

    let mut zone = row()
        .key("drop-zone")
        .w_full()
        .h(100.0)
        .px(16.0)
        .py(12.0)
        .gap(13.0)
        .center_y()
        .radius(16.0)
        .fill(fill)
        .border(border_width, border_color)
        .on_drop_files(|s: &mut State, files, _tx: &mut Tx| {
            s.drop_hover = false;
            state::send_files(s, files.to_vec());
        })
        .on_drop_hover(|s: &mut State, over, _tx: &mut Tx| {
            s.drop_hover = over;
        })
        .child(
            row()
                .size(42.0, 42.0)
                .radius(21.0)
                .center()
                .fill(p.tint(icon_color, 0.16, 0.11))
                .border(1.0, p.tint(icon_color, 0.28, 0.22))
                .child(text("↑").font(TextStyle::new(19.0, 650.0)).color(icon_color)),
        )
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(3.0)
                .child(text(title).font(TextStyle::new(13.5, 600.0)).color(t.text).max_lines(1))
                .child(
                    text(subtitle)
                        .font(TextStyle::new(11.5, 450.0))
                        .color(t.text_secondary)
                        .max_lines(1),
                ),
        )
        .child(button(
            "choose-files",
            "Choose Files…",
            p,
            Tone::Secondary,
            false,
            |_s: &mut State, tx: &mut Tx| {
                tx.open_files(
                    FileDialogOptions {
                        title: "Choose files to send".into(),
                        ..Default::default()
                    },
                    |s: &mut State, result, _tx: &mut Tx| match result {
                        Ok(Some(paths)) if !paths.is_empty() => state::send_files(s, paths),
                        Ok(Some(_)) | Ok(None) => {}
                        Err(err) => {
                            s.notice = Some(Notice::error(format!(
                                "Couldn't open the file picker: {err}"
                            )));
                        }
                    },
                );
            },
        ));

    if !hover {
        zone = zone.border_dash(5.0, 4.0);
    }
    zone
}

fn quick_send_bar(s: &State, p: Palette) -> El {
    let t = p.t;
    let input = s.quick_send.text.trim();
    let hint = if input.is_empty() {
        "Links open on the other device; anything else arrives as a message.".to_string()
    } else {
        match state::classify_quick(input) {
            QuickPayload::Link(_) => "Detected a link — it'll open in their browser.".to_string(),
            QuickPayload::Text(_) => "Detected text — it'll arrive as a message.".to_string(),
        }
    };
    let hint_color = if input.is_empty() {
        t.text_secondary.alpha(0.55)
    } else {
        p.accent
    };

    col()
        .key("quick-send")
        .w_full()
        .px(11.0)
        .py(9.0)
        .gap(6.0)
        .radius(14.0)
        .fill(t.card)
        .border(1.0, t.card_border)
        .child(
            row()
                .w_full()
                .gap(8.0)
                .items_center()
                .child(
                    row()
                        .key("quick-input-wrap")
                        .grow(1.0)
                        .min_w(0.0)
                        .h(34.0)
                        .px(10.0)
                        .radius(9.0)
                        .fill(t.bg)
                        .border(1.0, t.separator)
                        .center_y()
                        .child(
                            text_input(&s.quick_send, type_::BODY)
                                .key("quick-input")
                                .label("Link or message")
                                .placeholder("Paste a link or type a quick message…", t.text_secondary.alpha(0.65))
                                .color(t.text)
                                .single_line()
                                .grow(1.0)
                                .min_w(0.0)
                                .on_edit(|s: &mut State| &mut s.quick_send)
                                .on_submit(|s: &mut State, _tx: &mut Tx| state::send_quick(s)),
                        ),
                )
                .child(button(
                    "quick-send-button",
                    "Send Link / Text",
                    p,
                    Tone::Primary,
                    false,
                    |s: &mut State, _tx: &mut Tx| state::send_quick(s),
                )),
        )
        .child(
            row()
                .w_full()
                .gap(6.0)
                .items_center()
                .px(2.0)
                .child(el().size(5.0, 5.0).radius(2.5).fill(hint_color))
                .child(
                    text(hint)
                        .key("quick-hint")
                        .font(TextStyle::new(10.5, 450.0))
                        .color(hint_color)
                        .max_lines(1),
                ),
        )
}

fn activity_header(s: &State, p: Palette) -> El {
    let t = p.t;
    row()
        .key("activity-header")
        .w_full()
        .justify_between()
        .items_center()
        .child(
            row()
                .items_center()
                .gap(7.0)
                .child(text("Activity & Inbox").font(TextStyle::new(13.5, 650.0)).color(t.text))
                .children((!s.records.is_empty()).then(|| {
                    row()
                        .h(20.0)
                        .px(7.0)
                        .radius(10.0)
                        .center()
                        .fill(t.control_off)
                        .child(
                            text(s.records.len().to_string())
                                .font(TextStyle::new(10.5, 600.0))
                                .color(t.text_secondary),
                        )
                })),
        )
        .child(
            text("Incoming & outgoing")
                .font(TextStyle::new(11.0, 450.0))
                .color(t.text_secondary.alpha(0.8)),
        )
}

fn activity_empty_state(p: Palette) -> El {
    let t = p.t;
    col()
        .key("activity-empty")
        .w_full()
        .pt(26.0)
        .pb(12.0)
        .px(16.0)
        .center()
        .gap(6.0)
        .child(
            row()
                .size(40.0, 40.0)
                .radius(20.0)
                .center()
                .fill(t.control_off)
                .child(text("↓").font(TextStyle::new(17.0, 600.0)).color(t.text_secondary)),
        )
        .child(text("Nothing here yet").font(TextStyle::new(13.0, 600.0)).color(t.text))
        .child(
            text("Files, links and messages you send or receive will appear here.")
                .font(TextStyle::new(11.5, 450.0))
                .color(t.text_secondary)
                .align(Align::Center)
                .wrap()
                .w_full(),
        )
}

fn activity_row(record: &DropRecord, p: Palette) -> El {
    let t = p.t;
    let incoming = record.direction == DropDirection::Incoming;
    let (dir_color, arrow, dir_word) = if incoming {
        (p.success, "↓", "From")
    } else {
        (p.accent, "↑", "To")
    };
    let (status_label, status_color) = status_badge(record, p);
    let summary = record.payload.summary();
    let time = format_clock(record.timestamp_unix);
    let pending = incoming && matches!(record.status, DropStatus::PendingApproval);
    let progress = match &record.status {
        DropStatus::Transferring { transferred, total } => Some((*transferred, *total)),
        _ => None,
    };
    let offer_key = format!("record-{}", record.offer_id);

    let mut details = col()
        .grow(1.0)
        .min_w(0.0)
        .gap(4.0)
        .child(
            row()
                .w_full()
                .items_center()
                .gap(6.0)
                .child(
                    text(format!("{dir_word} {}", record.peer_name))
                        .font(TextStyle::new(12.5, 600.0))
                        .color(t.text)
                        .max_lines(1)
                        .grow(1.0)
                        .min_w(0.0),
                )
                .child(badge(status_label, status_color, p)),
        )
        .child(
            row()
                .w_full()
                .items_center()
                .gap(8.0)
                .child(
                    text(summary)
                        .font(TextStyle::new(11.5, 450.0))
                        .color(t.text_secondary)
                        .max_lines(1)
                        .grow(1.0)
                        .min_w(0.0),
                )
                .child(text(time).font(TextStyle::new(10.0, 450.0)).color(t.text_secondary.alpha(0.7))),
        );

    if let Some((transferred, total)) = progress {
        let ratio = if total > 0 {
            (transferred as f32 / total as f32).clamp(0.0, 1.0)
        } else {
            1.0
        };
        details = details.child(
            row()
                .w_full()
                .items_center()
                .gap(8.0)
                .child(
                    row()
                        .grow(1.0)
                        .min_w(0.0)
                        .h(4.0)
                        .radius(2.0)
                        .fill(t.control_track)
                        .child(row().w_frac(ratio).h(4.0).radius(2.0).fill(p.accent)),
                )
                .child(
                    text(format!(
                        "{} / {}",
                        format_bytes(transferred),
                        format_bytes(total)
                    ))
                    .font(TextStyle::new(10.0, 450.0))
                    .color(t.text_secondary),
                ),
        );
    }

    if pending {
        let offer_id = record.offer_id;
        let accept_key = format!("{offer_key}/accept");
        let decline_key = format!("{offer_key}/decline");
        details = details.child(
            row()
                .w_full()
                .gap(6.0)
                .items_center()
                .child(button(
                    accept_key,
                    "Accept",
                    p,
                    Tone::Primary,
                    true,
                    move |s: &mut State, _tx: &mut Tx| state::accept_offer(s, offer_id),
                ))
                .child(button(
                    decline_key,
                    "Decline",
                    p,
                    Tone::Secondary,
                    true,
                    move |s: &mut State, _tx: &mut Tx| state::decline_offer(s, offer_id),
                )),
        );
    } else if !record.saved_paths.is_empty() {
        let open_paths = record.saved_paths.clone();
        let reveal_path = record.saved_paths[0].clone();
        let open_key = format!("{offer_key}/open");
        let reveal_key = format!("{offer_key}/reveal");
        details = details.child(
            row()
                .w_full()
                .gap(6.0)
                .items_center()
                .child(button(
                    open_key,
                    "Open",
                    p,
                    Tone::Soft,
                    true,
                    move |s: &mut State, tx: &mut Tx| {
                        for path in &open_paths {
                            if let Err(err) = tx.open_path(path) {
                                s.notice = Some(Notice::error(format!(
                                    "Couldn't open the file: {err}"
                                )));
                                break;
                            }
                        }
                    },
                ))
                .child(button(
                    reveal_key,
                    "Reveal",
                    p,
                    Tone::Secondary,
                    true,
                    move |s: &mut State, tx: &mut Tx| {
                        if let Err(err) = tx.reveal_path(&reveal_path) {
                            s.notice = Some(Notice::error(format!(
                                "Couldn't reveal the file: {err}"
                            )));
                        }
                    },
                )),
        );
    }

    row()
        .key(offer_key)
        .w_full()
        .px(10.0)
        .py(9.0)
        .gap(10.0)
        .items_start()
        .radius(12.0)
        .fill(t.card)
        .border(1.0, t.card_border)
        .child(
            row()
                .size(30.0, 30.0)
                .radius(9.0)
                .center()
                .fill(p.tint(dir_color, 0.16, 0.11))
                .border(1.0, p.tint(dir_color, 0.28, 0.22))
                .child(text(arrow).font(TextStyle::new(14.0, 700.0)).color(dir_color)),
        )
        .child(details)
}

fn status_badge(record: &DropRecord, p: Palette) -> (String, Color) {
    match &record.status {
        DropStatus::PendingApproval => {
            let label = if record.direction == DropDirection::Outgoing {
                "Awaiting approval"
            } else {
                "Needs approval"
            };
            (label.to_string(), p.warning)
        }
        DropStatus::Transferring { transferred, total } => {
            let pct = if *total > 0 {
                ((*transferred as f64 / *total as f64) * 100.0).round().clamp(0.0, 100.0) as u32
            } else {
                100
            };
            (format!("{pct}%"), p.accent)
        }
        DropStatus::Completed => {
            let label = if record.direction == DropDirection::Outgoing {
                "Delivered"
            } else if matches!(record.payload, OfferPayload::Files { .. })
                && !record.saved_paths.is_empty()
            {
                "Saved"
            } else {
                "Received"
            };
            (label.to_string(), p.success)
        }
        DropStatus::Rejected => ("Declined".to_string(), p.t.text_secondary),
        DropStatus::Failed(_) => ("Failed".to_string(), p.danger),
    }
}

fn badge(label: String, color: Color, p: Palette) -> El {
    row()
        .h(20.0)
        .px(7.0)
        .radius(10.0)
        .center_y()
        .fill(p.tint(color, 0.16, 0.12))
        .child(text(label).font(TextStyle::new(10.0, 600.0)).color(color))
}

fn button(
    key: impl Into<String>,
    label: impl Into<String>,
    p: Palette,
    tone: Tone,
    small: bool,
    on_press: impl Fn(&mut State, &mut Tx) + 'static,
) -> El {
    let key = key.into();
    let label = label.into();
    let t = p.t;
    let (fill, border_color, hover_fill, press_fill, text_color) = match tone {
        Tone::Primary => (
            p.accent_solid,
            p.accent_solid,
            p.accent_hover,
            p.accent_solid.mix(Color::BLACK, 0.12),
            Color::WHITE,
        ),
        Tone::Soft => (
            p.tint(p.accent, 0.15, 0.10),
            p.tint(p.accent, 0.30, 0.24),
            p.tint(p.accent, 0.24, 0.17),
            p.tint(p.accent, 0.30, 0.22),
            p.accent,
        ),
        Tone::Secondary => (
            t.card,
            t.card_border,
            t.card.mix(if p.dark { Color::WHITE } else { Color::BLACK }, 0.055),
            t.card.mix(if p.dark { Color::BLACK } else { Color::BLACK }, 0.11),
            t.text,
        ),
    };
    let height = if small { 24.0 } else { 34.0 };
    let px = if small { 9.0 } else { 13.0 };
    let corner = if small { 7.0 } else { 9.0 };
    let font = if small {
        TextStyle::new(11.0, 600.0)
    } else {
        TextStyle::new(12.5, 600.0)
    };

    row()
        .key(key)
        .role("button")
        .label(label.clone())
        .focusable(true)
        .cursor(Cursor::Pointer)
        .h(height)
        .px(px)
        .center()
        .radius(corner)
        .fill(fill)
        .border(1.0, border_color)
        .hover_fill(hover_fill)
        .press_fill(press_fill)
        .on_press(on_press)
        .child(text(label).font(font).color(text_color))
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
