//! The Taildrop window — Hex-style Panel layout built on `rune-kit` and `rune-theme-opencode`.
//!
//! Desktop layout (Variant B):
//! - Deep-canvas outer shell (`bg_deep`) framing a flush left sidebar (live tailnet devices,
//!   Settings nav item, device footer) beside a raised, rounded content panel (`bg_base`,
//!   `radius.lg`, `1 px` `border_weak`).
//! - Inside the panel: fixed `56 pt` pane header + `16 pt` page edge with `bg_base` cards
//!   lifted by `elevation.raised` and edge-to-edge `border_muted` hairlines.
//!
//! Mobile layout (`window_width() < 560 pt`):
//! - Preserves touch-friendly `36 pt` targets, safe-area / keyboard insets, horizontal peer
//!   chips, and a full-screen settings sheet.

use rune::{
    Align, Anim, BackGestureEvent, Color, Cursor, Cx, El, FileDialogOptions, LineCap, LocalTime,
    ScrollSpec, Shape, TextStyle, Tx, canvas, col, el, row, text, text_input,
};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant, Kit,
    Progress,
};
use taildrop_core::protocol::format_bytes;
use taildrop_core::{DropDirection, DropRecord, DropStatus, OfferPayload, PeerStatus};
use uuid::Uuid;

use crate::state::{self, Notice, NoticeKind, PendingShare, Received, State};

/// Layout metrics on a 4 pt spatial scale (Hex two-rail geometry).
#[derive(Clone, Copy)]
struct Metrics {
    /// Outer gap framing the raised desktop content panel and sidebar.
    shell_inset: f32,
    /// Desktop sidebar width.
    sidebar_w: f32,
    /// Selectable sidebar row height.
    nav_h: f32,
    /// Fixed pane header height.
    header_h: f32,
    /// Mobile composer footer height.
    footer_h: f32,
    /// Common alignment rail for section labels and card row icons (32 pt).
    gutter: f32,
    /// Horizontal padding inside grouped cards (16 pt).
    row_px: f32,
    /// Vertical gap between sections on a page (24 pt).
    section_gap: f32,
    /// Gap between a section label and its card (8 pt).
    label_gap: f32,
    /// Minimum height for a single-line card row.
    row_h: f32,
    /// Minimum height for a two-line (title + description) card row.
    row_h_described: f32,
    /// Desktop icon button box size.
    icon_btn: f32,
    /// Mobile icon button box size (touch-friendly).
    mobile_icon_btn: f32,
}

const M: Metrics = Metrics {
    shell_inset: 8.0,
    sidebar_w: 220.0,
    nav_h: 28.0,
    header_h: 52.0,
    footer_h: 56.0,
    gutter: 32.0,
    row_px: 16.0,
    section_gap: 24.0,
    label_gap: 8.0,
    row_h: 48.0,
    row_h_described: 60.0,
    icon_btn: 28.0,
    mobile_icon_btn: 36.0,
};

impl Metrics {
    /// Distance from the panel edge to pane titles and card edges (`gutter - row_px = 16 pt`).
    const fn page_edge(self) -> f32 {
        self.gutter - self.row_px
    }
}

/// Thin token wrapper around `rune-kit`'s resolved `Kit`, mirroring Hex's `Paint`.
#[derive(Clone, Copy)]
struct Paint {
    k: &'static Kit,
    /// Physical 1 px hairline (`1.0 / scale_factor`), matching Hex's `Paint::hair`.
    hair: f32,
}

impl Paint {
    fn new(dark: bool, scale: f32) -> Self {
        Self {
            k: rune_theme_opencode::kit(dark),
            hair: 1.0 / scale.max(1.0),
        }
    }

    /// Pane title inside the raised panel header (`14/500/21`, matching Hex's `General` header).
    fn display(self) -> TextStyle {
        self.k.ty.body_medium
    }

    /// Mobile bar / compact header title (14/500/21).
    fn title(self) -> TextStyle {
        self.k.ty.body_medium.tracking(-0.15)
    }

    /// Section heading sitting above a grouped card (`13/500/16`, Hex `Paint::label`).
    fn section_label(self) -> TextStyle {
        self.k.ty.ui_medium.lh(16.0)
    }

    /// Primary row title or card heading (13/530/20).
    fn strong(self) -> TextStyle {
        self.k.ty.ui_medium
    }

    /// Standard body / row label (13/440/20).
    fn row_title(self) -> TextStyle {
        self.k.ty.ui
    }

    /// Selectable list / sidebar item label: stronger weight when selected.
    fn item_title(self, selected: bool) -> TextStyle {
        if selected {
            self.k.ty.ui_medium
        } else {
            self.k.ty.ui
        }
    }

    /// Secondary copy, descriptions, empty-state hints, notices (`12/440/16`, Hex `DESCRIPTION`).
    fn description(self) -> TextStyle {
        TextStyle::new(12.0, 440.0).lh(16.0)
    }

    /// Compact metadata, timestamps, OS tags (11/440/12).
    fn meta(self) -> TextStyle {
        self.k.ty.small
    }

    /// Group / kicker label (11/530/12).
    fn group_label(self) -> TextStyle {
        self.k.ty.small_medium
    }

    /// Monospace copy for IPs, ports, and endpoints (12/400/18).
    fn mono(self) -> TextStyle {
        self.k.ty.mono
    }

    /// Compact monospace for metadata lines (11 pt mono).
    fn mono_small(self) -> TextStyle {
        self.k.ty.small.mono()
    }

    /// Tabular numerals (`tnum`) for dynamic counts, percentages, and clocks.
    fn tabular(self, style: TextStyle) -> TextStyle {
        style.features("'tnum' 1")
    }

    /// Selected-row fill against the current theme (matches Hex `sidebar.rs` `layer_02`).
    fn selection(self) -> Color {
        self.k.c.layer_02
    }
}

pub(crate) fn view(s: &State, cx: &mut Cx<State>) -> El {
    let p = Paint::new(cx.system_dark(), cx.env().scale);
    if cx.window_width() >= 560.0 {
        desktop_view(s, p)
    } else {
        mobile_view(s, cx, p)
    }
}

// ---------------------------------------------------------------------------
// Desktop view — Hex Panel shell (Variant B: live devices in deep sidebar)
// ---------------------------------------------------------------------------

fn desktop_view(s: &State, p: Paint) -> El {
    let panel = if s.settings_open {
        desktop_settings_panel(s, p)
    } else {
        desktop_transfer_panel(s, p)
    };

    let shell = row()
        .key("taildrop")
        .w_full()
        .h_full()
        .fill(p.k.c.bg_deep)
        .hover_motion_within(Anim::INSTANT, Anim::INSTANT)
        .child(sidebar(s, p))
        .child(panel);
    let mut layer = Vec::new();
    add_device_dialog(s, p, &mut layer);
    rune_kit::root(shell, layer)
}

/// Add a device by Tailscale IP or MagicDNS name, in a dialog on every platform.
fn add_device_dialog(s: &State, p: Paint, layer: &mut Vec<El>) {
    let c = &p.k.c;
    let field = row()
        .w_full()
        .h(32.0)
        .px(10.0)
        .radius(p.k.radius.md)
        .fill(c.bg_base)
        .border(1.0, c.border_base)
        .center_y()
        .child(
            text_input(&s.add_peer_input, p.row_title())
                .key("add-device-input")
                .label("Tailscale IP or MagicDNS name")
                .placeholder("100.64.0.1 or my-laptop", c.text_faint)
                .color(c.text_base)
                .single_line()
                .grow(1.0)
                .min_w(0.0)
                .on_edit(|s: &mut State| &mut s.add_peer_input)
                .on_submit(|s: &mut State, _tx: &mut Tx| state::submit_add_peer(s)),
        );
    let footer = row()
        .w_full()
        .pt(8.0)
        .gap(8.0)
        .justify_end()
        .child(
            Button::new("Cancel")
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Large)
                .on_press(|s: &mut State, _tx: &mut Tx| s.add_peer_open = false)
                .build(p.k)
                .key("add-device-cancel"),
        )
        .child(primary_button(
            "add-device-submit",
            "Add",
            ControlSize::Large,
            p,
            |s: &mut State, _tx: &mut Tx| state::submit_add_peer(s),
        ));
    rune_kit::Dialog::new("add-device", "Add device")
        .description("Enter its Tailscale IP or MagicDNS name.")
        .width(400.0)
        .fit()
        .body_padded(true)
        .open(s.add_peer_open)
        .on_close(|s: &mut State| s.add_peer_open = false)
        .child(
            col()
                .w_full()
                .gap(8.0)
                .child(field)
                .children(s.notice.as_ref().map(|notice| {
                    let color = match notice.kind {
                        NoticeKind::Error => c.danger.fg,
                        _ => c.text_muted,
                    };
                    text(notice.text.clone())
                        .key("add-device-status")
                        .font(p.description())
                        .color(color)
                        .wrap()
                        .w_full()
                }))
                .child(footer),
        )
        .build(p.k, layer);
}

fn sidebar(s: &State, p: Paint) -> El {
    let c = &p.k.c;
    let total = s.peers.len();
    let ready = s.peers.iter().filter(|peer| peer.app_ready).count();
    let refresh_label = if s.refreshing {
        "Refreshing…"
    } else {
        "Refresh"
    };

    let peers: Vec<El> = if s.peers.is_empty() {
        Vec::new()
    } else {
        s.peers
            .iter()
            .map(|peer| peer_row(peer, !s.settings_open && s.selected == Some(peer.addr), p))
            .collect()
    };

    col()
        .key("sidebar")
        .w(M.sidebar_w)
        .h_full()
        .min_h(0.0)
        .px(M.shell_inset)
        .pt(M.shell_inset)
        .pb(12.0)
        .gap(6.0)
        .child(
            row()
                .key("sidebar-header")
                .w_full()
                .h(32.0)
                .pl(6.0)
                .pr(2.0)
                .justify_between()
                .items_center()
                .child(
                    row()
                        .gap(8.0)
                        .items_center()
                        .child(text("Taildrop").font(p.strong()).color(c.text_base))
                        .children((total > 0).then(|| {
                            text(format!("{ready}/{total}"))
                                .font(p.tabular(p.meta()))
                                .color(c.text_faint)
                        })),
                )
                .child(
                    row()
                        .gap(2.0)
                        .items_center()
                        .child(ghost_icon_button(
                            "add-peer-toggle",
                            "Add peer",
                            M.icon_btn,
                            s.add_peer_open,
                            |color| plus_icon(color, 15.0),
                            p,
                            |s: &mut State, _tx: &mut Tx| state::toggle_add_peer(s),
                        ))
                        .child(
                            IconButton::from_el_with(|color| refresh_icon(color, 15.0))
                                .variant(IconButtonVariant::GhostMuted)
                                .side(M.icon_btn)
                                .label(refresh_label)
                                .disabled(s.refreshing)
                                .on_press(|s: &mut State, _tx: &mut Tx| state::request_refresh(s))
                                .build(p.k)
                                .key("refresh-peers"),
                        ),
                ),
        )
        .child(
            col()
                .key("peer-list")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .gap(4.0)
                .children(peers),
        )
        .child(
            col()
                .w_full()
                .gap(8.0)
                .child(sidebar_settings_item(s, p))
                .child(sidebar_footer(s, p)),
        )
}

fn sidebar_settings_item(s: &State, p: Paint) -> El {
    let c = &p.k.c;
    let selected = s.settings_open;
    let fg = if selected { c.text_base } else { c.text_muted };
    let icon_c = if selected { c.icon_base } else { c.icon_muted };

    row()
        .key("desktop-settings-toggle")
        .role("button")
        .label("Settings")
        .focusable(true)
        .cursor(Cursor::Pointer)
        .w_full()
        .h(M.nav_h)
        .px(6.0)
        .gap(8.0)
        .items_center()
        .justify_between()
        .radius(p.k.radius.sm)
        .fill(if selected {
            p.selection()
        } else {
            Color::TRANSPARENT
        })
        .hover_fill(if selected { p.selection() } else { c.hover })
        .press_fill(p.selection())
        .on_press(|s: &mut State, _tx: &mut Tx| state::toggle_settings(s))
        .child(
            row()
                .gap(8.0)
                .items_center()
                .child(sliders_icon(icon_c, 16.0))
                .child(text("Settings").font(p.item_title(selected)).color(fg)),
        )
        .children(s.available_update.as_ref().map(|upd| {
            Badge::new(format!("v{}", upd.version))
                .variant(BadgeVariant::Accent)
                .mono()
                .build(p.k)
        }))
}

fn sidebar_footer(s: &State, p: Paint) -> El {
    let c = &p.k.c;
    let dot_color = listener_dot_color(s, p);
    col()
        .key("sidebar-footer")
        .w_full()
        .px(6.0)
        .gap(2.0)
        .child(
            row()
                .h(20.0)
                .items_center()
                .gap(6.0)
                .child(dot(dot_color, 6.0))
                .child(
                    text(s.device_name.clone())
                        .font(p.meta())
                        .color(c.text_muted)
                        .max_lines(1),
                ),
        )
        .child(
            row()
                .w_full()
                .justify_between()
                .items_center()
                .gap(6.0)
                .child(
                    text(format!("v{}", s.app_version))
                        .font(p.mono_small())
                        .color(c.text_faint),
                )
                .child(
                    text(endpoint_line(s))
                        .font(p.mono_small())
                        .color(c.text_faint)
                        .max_lines(1),
                ),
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

fn peer_row(peer: &PeerStatus, selected: bool, p: Paint) -> El {
    let c = &p.k.c;
    let addr = peer.addr;
    let (status_color, _) = peer_status(peer, p);
    let os = os_label(&peer.os);
    let label = format!("Select {} ({os})", peer.name);
    let fill = if selected {
        p.selection()
    } else {
        Color::TRANSPARENT
    };
    let hover_fill = if selected { p.selection() } else { c.hover };

    row()
        .key(format!("peer-{addr}"))
        .role("button")
        .label(label)
        .focusable(true)
        .cursor(Cursor::Pointer)
        .w_full()
        .h(M.nav_h)
        .px(6.0)
        .gap(8.0)
        .items_center()
        .justify_between()
        .radius(p.k.radius.sm)
        .fill(fill)
        .hover_fill(hover_fill)
        .press_fill(p.selection())
        .on_press(move |s: &mut State| {
            s.selected = Some(addr);
            s.settings_open = false;
            if s.notice
                .as_ref()
                .is_some_and(|notice| notice.kind == NoticeKind::Error)
            {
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
                        .font(p.item_title(selected))
                        .color(if selected { c.text_base } else { c.text_muted })
                        .max_lines(1)
                        .grow(1.0)
                        .min_w(0.0),
                ),
        )
        .child(text(os).font(p.meta()).color(c.text_faint).max_lines(1))
}

// ---------------------------------------------------------------------------
// Desktop raised rounded panels (Transfer workspace & Settings)
// ---------------------------------------------------------------------------

fn raised_panel(key: &'static str, header: El, body: El, p: Paint) -> El {
    let c = &p.k.c;
    col()
        .key(key)
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .h_full()
        .py(M.shell_inset)
        .pr(M.shell_inset)
        .child(
            col()
                .w_full()
                .h_full()
                .min_h(0.0)
                .radius(p.k.radius.lg)
                .fill(c.bg_base)
                .border(p.hair, c.border_weak)
                .padding(p.hair)
                .clip_soft(0.0)
                .child(header)
                .child(body),
        )
}

fn desktop_transfer_panel(s: &State, p: Paint) -> El {
    let c = &p.k.c;
    if s.peers.is_empty() {
        return raised_panel("workspace-panel", el(), no_devices_state(s, p), p);
    }
    let (title, status_dot) = match s.selected_peer() {
        Some(peer) => {
            let (status_color, status_label) = peer_status(peer, p);
            let indicator = dot(status_color, 7.0)
                .label(status_label)
                .help(status_label);
            (peer.name.clone(), Some(indicator))
        }
        None => ("No device selected".to_string(), None),
    };

    let header = row()
        .key("workspace-header")
        .w_full()
        .h(M.header_h)
        .px(M.page_edge())
        .gap(12.0)
        .items_center()
        .justify_between()
        .border_sides([0.0, 0.0, p.hair, 0.0], c.border_weak)
        .child(
            text(title)
                .font(p.display())
                .color(c.text_base)
                .max_lines(1)
                .grow(1.0)
                .min_w(0.0),
        )
        .child(
            row()
                .gap(8.0)
                .items_center()
                .children(s.available_update.as_ref().map(|upd| {
                    update_pill(
                        &upd.version,
                        s.settings_open,
                        p,
                        "desktop-update-pill",
                        26.0,
                    )
                }))
                .children(status_dot),
        );

    let transfers_section = if s.records.is_empty() {
        hex_section(
            "Recent transfers",
            hex_card(p, vec![feed_empty_state(s, p)]),
            p,
        )
    } else {
        let rows: Vec<El> = s
            .records
            .iter()
            .map(|record| desktop_feed_card_row(s, record, p))
            .collect();
        hex_section("Recent transfers", hex_card(p, rows), p)
    };

    let mut content = col()
        .key("workspace")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .on_drop_files(|s: &mut State, files, _tx: &mut Tx| {
            s.drop_hover = false;
            state::send_files(s, files.to_vec());
        })
        .on_drop_hover(|s: &mut State, over, _tx: &mut Tx| {
            s.drop_hover = over;
        })
        .children(
            s.notice
                .as_ref()
                .filter(|_| !s.add_peer_open)
                .map(|notice| notice_banner(notice, p, M.page_edge(), M.page_edge())),
        )
        .children(
            s.pending_share
                .as_ref()
                .map(|share| pending_share_bar(s, share, p, M.page_edge(), M.page_edge())),
        )
        .child(
            col()
                .key("feed")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .px(M.page_edge())
                .py(20.0)
                .gap(M.section_gap)
                .child(hex_section("Quick send", desktop_composer_card(s, p), p))
                .child(transfers_section),
        );

    if s.drop_hover {
        content = content.child(drop_overlay(s, p));
    }

    raised_panel("workspace-panel", header, content, p)
}

fn desktop_composer_card(s: &State, p: Paint) -> El {
    let c = &p.k.c;
    let placeholder = match s.selected_peer() {
        Some(peer) => format!(
            "Drop files anywhere, or send a link or note to {}…",
            peer.name
        ),
        None => "Drop files anywhere, or send a link or note…".to_string(),
    };

    hex_card(
        p,
        vec![
            row()
                .key("composer")
                .w_full()
                .min_h(M.row_h)
                .pl(10.0)
                .pr(12.0)
                .py(8.0)
                .gap(6.0)
                .items_center()
                .child(ghost_icon_button(
                    "choose-files",
                    "Attach files",
                    M.icon_btn,
                    false,
                    |color| attach_icon(color, 16.0),
                    p,
                    |_s: &mut State, tx: &mut Tx| open_file_picker(tx),
                ))
                .child(
                    text_input(&s.quick_send, p.row_title())
                        .key("quick-input")
                        .label("Link or note")
                        .placeholder(placeholder, c.text_faint)
                        .color(c.text_base)
                        .single_line()
                        .grow(1.0)
                        .min_w(0.0)
                        .on_edit(|s: &mut State| &mut s.quick_send)
                        .on_submit(|s: &mut State, _tx: &mut Tx| state::send_quick(s)),
                )
                .child({
                    let ready = !s.quick_send.text.trim().is_empty();
                    IconButton::from_el_with(|color| send_icon(color, 15.0))
                        .variant(if ready {
                            IconButtonVariant::Contrast
                        } else {
                            IconButtonVariant::Neutral
                        })
                        .side(M.icon_btn)
                        .disabled(!ready)
                        .label("Send")
                        .on_press(|s: &mut State, _tx: &mut Tx| state::send_quick(s))
                        .build(p.k)
                        .key("quick-send-button")
                }),
        ],
    )
}

fn desktop_feed_card_row(s: &State, record: &DropRecord, p: Paint) -> El {
    let c = &p.k.c;
    let incoming = record.direction == DropDirection::Incoming;
    let dir_word = if incoming { "From" } else { "To" };
    let offer_key = format!("record-{}", record.offer_id);
    let title = payload_title(&record.payload);
    let meta_line = format!("{dir_word} {} · {}", record.peer_name, payload_meta(record));
    let pending = matches!(record.status, DropStatus::PendingApproval);
    let progress = match &record.status {
        DropStatus::Transferring { transferred, total } => Some((*transferred, *total)),
        _ => None,
    };
    let saved_files =
        matches!(record.status, DropStatus::Completed) && !record.saved_paths.is_empty();

    let received = state::received(record);
    let right = if pending && incoming {
        let offer_id = record.offer_id;
        row()
            .gap(6.0)
            .items_center()
            .child(
                Button::new("Accept")
                    .variant(ButtonVariant::Neutral)
                    .control_size(ControlSize::Large)
                    .on_press(move |s: &mut State, _tx: &mut Tx| state::accept_offer(s, offer_id))
                    .build(p.k)
                    .px(11.0)
                    .radius(p.k.radius.md)
                    .key(format!("{offer_key}/accept")),
            )
            .child(ghost_icon_button(
                format!("{offer_key}/decline"),
                "Decline",
                M.icon_btn,
                false,
                |color| close_icon(color, 14.0),
                p,
                move |s: &mut State, _tx: &mut Tx| state::decline_offer(s, offer_id),
            ))
    } else if let Some((transferred, total)) = progress {
        let ratio = if total > 0 {
            (transferred as f32 / total as f32).clamp(0.0, 1.0)
        } else {
            1.0
        };
        let pct = (ratio * 100.0).round() as u32;
        row()
            .w(140.0)
            .gap(8.0)
            .items_center()
            .child(el().grow(1.0).min_w(0.0).child(progress_bar(ratio, 3.0, p)))
            .child(
                text(format!("{pct}%"))
                    .font(p.tabular(p.meta()))
                    .color(c.text_muted),
            )
    } else if saved_files {
        let open_paths = record.saved_paths.clone();
        let reveal_path = record.saved_paths[0].clone();
        row()
            .gap(2.0)
            .items_center()
            .child(ghost_icon_button(
                format!("{offer_key}/open"),
                "Open",
                26.0,
                false,
                |color| file_icon(color, 15.0),
                p,
                move |s: &mut State, tx: &mut Tx| {
                    for path in &open_paths {
                        if let Err(err) = crate::open_file::open_received(tx, path) {
                            s.notice =
                                Some(Notice::error(format!("Couldn't open the file: {err}")));
                            break;
                        }
                    }
                },
            ))
            .child(ghost_icon_button(
                format!("{offer_key}/reveal"),
                "Reveal in folder",
                26.0,
                false,
                |color| folder_icon(color, 15.0),
                p,
                move |s: &mut State, tx: &mut Tx| {
                    if let Err(err) = tx.reveal_path(&reveal_path) {
                        s.notice = Some(Notice::error(format!("Couldn't reveal the file: {err}")));
                    }
                },
            ))
    } else if let Some(received) = &received {
        received_actions(record.offer_id, received, 26.0, p)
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
            .children(status_label.map(|label| text(label).font(p.meta()).color(c.text_muted)))
            .child(
                text(format_clock(record.timestamp_unix))
                    .font(p.tabular(p.meta()))
                    .color(c.text_faint),
            )
    };

    row()
        .key(offer_key)
        .w_full()
        .min_h(M.row_h_described)
        .px(M.row_px)
        .py(8.0)
        .gap(16.0)
        .items_center()
        .justify_between()
        .child(
            row()
                .gap(12.0)
                .items_start()
                .min_w(0.0)
                .grow(1.0)
                .child(
                    (if incoming {
                        arrow_down_icon(c.icon_base, 16.0)
                    } else {
                        arrow_up_icon(c.icon_base, 16.0)
                    })
                    .mt(3.0),
                )
                .child(row_text(s, record, received, title, meta_line, p)),
        )
        .child(right)
}

/// Latin characters that fit on one line of the narrowest row, with some margin.
const LINE_UNITS: usize = 16;
const COLLAPSED_LINES: usize = 3;
/// Keeps an expanded huge text cheap to lay out; Copy still takes all of it.
const SHOWN_CHARS: usize = 4000;

/// Whether `text` may need more than the collapsed lines, counting how each line wraps.
fn is_long_text(text: &str) -> bool {
    let (mut lines, mut units) = (1, 0);
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' if chars.peek() == Some(&'\n') => {}
            '\n' | '\r' | '\u{2028}' | '\u{2029}' => (lines, units) = (lines + 1, 0),
            _ => {
                units += if ch.is_ascii() { 1 } else { 2 };
                if units > LINE_UNITS {
                    (lines, units) = (lines + 1, units - LINE_UNITS);
                }
            }
        }
        if lines > COLLAPSED_LINES {
            return true;
        }
    }
    false
}

/// The text column of a feed row: title, the real destination of a web link, and metadata.
fn row_text(
    s: &State,
    record: &DropRecord,
    received: Option<Received<'_>>,
    title_text: String,
    meta_line: String,
    p: Paint,
) -> El {
    let c = &p.k.c;
    let column = col().min_w(0.0).grow(1.0).gap(2.0);
    let title = |title: String| text(title).font(p.row_title()).color(c.text_base);
    let meta = text(meta_line)
        .font(p.description())
        .color(c.text_muted)
        .max_lines(1);
    match received {
        Some(Received::Text(body)) => {
            let offer_id = record.offer_id;
            let expanded = s.expanded_texts.contains(&offer_id);
            let mut shown: String = body.chars().take(SHOWN_CHARS).collect();
            let cut = shown.len() < body.len();
            shown.truncate(shown.trim_end().len());
            let long = cut || is_long_text(&shown);
            if cut {
                shown.push('…');
            }
            let body = title(shown)
                .key(format!("record-{offer_id}/body"))
                .wrap_anywhere()
                .w_full();
            column
                .child(if long && expanded {
                    body
                } else {
                    body.max_lines(COLLAPSED_LINES)
                })
                .child(meta)
                .children(long.then(|| {
                    row().pt(4.0).child(
                        Button::new(if expanded { "Show less" } else { "Show more" })
                            .variant(ButtonVariant::Neutral)
                            .control_size(ControlSize::Small)
                            .on_press(move |s: &mut State, _tx: &mut Tx| {
                                if !s.expanded_texts.remove(&offer_id) {
                                    s.expanded_texts.insert(offer_id);
                                }
                            })
                            .build(p.k)
                            .key(format!("record-{offer_id}/expand")),
                    )
                }))
        }
        Some(Received::Link {
            web: Some(link), ..
        }) => column
            .child(title(title_text).max_lines(1))
            .child(
                // Never truncated: the end of a long host is the part that says who owns it.
                text(format!("Opens {}", link.host))
                    .font(p.description())
                    .color(c.text_base)
                    .wrap_anywhere()
                    .w_full(),
            )
            .child(meta),
        _ => column.child(title(title_text).max_lines(1)).child(meta),
    }
}

fn received_actions(offer_id: Uuid, received: &Received<'_>, side: f32, p: Paint) -> El {
    let (copy_label, open) = match received {
        Received::Text(_) => ("Copy text", false),
        Received::Link { web, .. } => ("Copy link", web.is_some()),
    };
    row()
        .gap(2.0)
        .items_center()
        .children(open.then(|| {
            ghost_icon_button(
                format!("record-{offer_id}/open-link"),
                "Open link",
                side,
                false,
                |color| external_icon(color, 15.0),
                p,
                move |s: &mut State, tx: &mut Tx| state::open_link(s, tx, offer_id),
            )
        }))
        .child(ghost_icon_button(
            format!("record-{offer_id}/copy"),
            copy_label,
            side,
            false,
            |color| copy_icon(color, 15.0),
            p,
            move |s: &mut State, tx: &mut Tx| state::copy_received(s, tx, offer_id),
        ))
}

fn desktop_settings_panel(s: &State, p: Paint) -> El {
    let c = &p.k.c;
    let header = row()
        .w_full()
        .h(M.header_h)
        .px(M.page_edge())
        .items_center()
        .justify_between()
        .border_sides([0.0, 0.0, p.hair, 0.0], c.border_weak)
        .child(text("Settings").font(p.display()).color(c.text_base))
        .child(ghost_icon_button(
            "desktop-settings-close",
            "Close settings",
            M.icon_btn,
            false,
            |color| close_icon(color, 14.0),
            p,
            |s: &mut State, _tx: &mut Tx| {
                s.settings_open = false;
            },
        ));

    let body = col()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .on_escape(|s: &mut State, _tx: &mut Tx| {
            s.settings_open = false;
        })
        .on_back_gesture(|s: &mut State, ev: BackGestureEvent, _tx: &mut Tx| {
            if matches!(ev, BackGestureEvent::Committed) {
                s.settings_open = false;
            }
            true
        })
        .children(
            s.notice
                .as_ref()
                .filter(|_| !s.add_peer_open)
                .map(|notice| notice_banner(notice, p, M.page_edge(), M.page_edge())),
        )
        .child(settings_body(s, p, M.page_edge(), M.page_edge(), 20.0));

    raised_panel("desktop-settings-panel", header, body, p)
}

/// Hex two-rail section: label aligns to the `32 pt` gutter (`row_px` inside `page_edge`),
/// Section heading + raised card flush on the `16 pt` page edge (Hex `v3.8.1`).
fn hex_section(title: &str, card: El, p: Paint) -> El {
    col()
        .w_full()
        .gap(M.label_gap)
        .child(text(title).font(p.section_label()).color(p.k.c.text_muted))
        .child(card)
}

/// Empty raised card surface (`bg_base` + `elevation.raised`), matching Hex `controls::raised`.
fn hex_raised_surface(p: Paint) -> El {
    let mut surface = col().w_full().fill(p.k.c.bg_base).radius(p.k.radius.lg);
    for shadow in &p.k.elevation.raised {
        surface = surface.box_shadow(*shadow);
    }
    surface
}

fn hex_card(p: Paint, rows: Vec<El>) -> El {
    let c = &p.k.c;
    let mut card = hex_raised_surface(p);
    for (idx, r) in rows.into_iter().enumerate() {
        if idx > 0 {
            card = card.child(el().w_full().h(p.hair).fill(c.border_muted));
        }
        card = card.child(r);
    }
    card
}

// ---------------------------------------------------------------------------
// Shared banners, empty states, drop overlay, settings body
// ---------------------------------------------------------------------------

fn notice_banner(notice: &Notice, p: Paint, pad_left: f32, pad_right: f32) -> El {
    let c = &p.k.c;
    let (glyph, accent) = match notice.kind {
        NoticeKind::Info => ("i", c.text_muted),
        NoticeKind::Success => ("✓", c.success.fg),
        NoticeKind::Error => ("!", c.danger.fg),
    };
    row()
        .key("notice")
        .w_full()
        .pl(pad_left)
        .pr(pad_right)
        .py(8.0)
        .gap(8.0)
        .items_center()
        .fill(c.layer_01)
        .border_sides([0.0, 0.0, 1.0, 0.0], c.border_muted)
        .child(
            row()
                .size(16.0, 16.0)
                .radius(8.0)
                .center()
                .border(1.0, c.border_base)
                .child(text(glyph).font(p.group_label()).color(accent)),
        )
        .child(
            text(notice.text.clone())
                .font(p.description())
                .color(c.text_base)
                .max_lines(2),
        )
}

fn pending_share_bar(
    s: &State,
    share: &PendingShare,
    p: Paint,
    pad_left: f32,
    pad_right: f32,
) -> El {
    let c = &p.k.c;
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
        PendingShare::Text { text } => ("Shared note".to_string(), text.replace('\n', " "), true),
    };

    let target_peer = s.selected_peer().filter(|peer| peer.app_ready);
    let action_label = match target_peer {
        Some(peer) => format!("Send to {}", peer.name),
        None => "Pick a device".to_string(),
    };

    let mut actions = row().gap(4.0).items_center();
    if ready && target_peer.is_some() {
        actions = actions.child(primary_button(
            "pending-share-send",
            action_label,
            ControlSize::Regular,
            p,
            |s: &mut State, _tx: &mut Tx| state::send_pending_share(s),
        ));
    } else if ready {
        actions = actions.child(text(action_label).font(p.meta()).color(c.text_faint));
    }
    actions = actions.child(ghost_icon_button(
        "pending-share-dismiss",
        "Dismiss share",
        M.icon_btn,
        false,
        |color| close_icon(color, 14.0),
        p,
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
        .fill(c.layer_01)
        .border_sides([0.0, 0.0, 1.0, 0.0], c.border_muted)
        .child(
            col()
                .gap(2.0)
                .min_w(0.0)
                .grow(1.0)
                .child(
                    text(kicker)
                        .font(p.group_label())
                        .color(c.text_faint)
                        .max_lines(1),
                )
                .child(
                    text(summary)
                        .font(p.strong())
                        .color(c.text_base)
                        .max_lines(1),
                ),
        )
        .child(actions)
}

fn feed_empty_state(s: &State, p: Paint) -> El {
    let c = &p.k.c;
    let hint = match s.selected_peer() {
        Some(peer) if peer.app_ready => {
            "Files and messages you send or receive show up here.".to_string()
        }
        Some(peer) => format!(
            "{} is listed, but Taildrop isn't running there yet.",
            peer.name
        ),
        None => "Pick a device on the left to start sending.".to_string(),
    };
    col()
        .key("feed-empty")
        .w_full()
        .px(M.row_px)
        .py(32.0)
        .gap(6.0)
        .items_center()
        .child(
            text("No transfers yet")
                .font(p.strong())
                .color(c.text_muted)
                .align(Align::Center),
        )
        .child(
            text(hint)
                .font(p.description())
                .color(c.text_faint)
                .align(Align::Center)
                .wrap()
                .w_full(),
        )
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

fn open_file_picker(tx: &mut Tx) {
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
}

fn drop_overlay(s: &State, p: Paint) -> El {
    let c = &p.k.c;
    let title = match s.selected_peer() {
        Some(peer) if peer.app_ready => format!("Drop to send to {}", peer.name),
        Some(peer) => format!("Open Taildrop on {} first", peer.name),
        None => "Pick a device first".to_string(),
    };
    col()
        .key("drop-overlay")
        .pin(Some(8.0), Some(8.0), Some(8.0), Some(8.0))
        .center()
        .radius(p.k.radius.lg)
        .fill(c.bg_base.mix(c.bg_deep, 0.55))
        .border(1.5, c.border_strong)
        .border_dash(5.0, 4.0)
        .child(
            text(title)
                .font(p.display())
                .color(c.text_base)
                .align(Align::Center),
        )
}

/// Shown in place of the transfer panel while the device list is empty.
fn no_devices_state(s: &State, p: Paint) -> El {
    let c = &p.k.c;
    let body = col()
        .key("no-devices")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .px(M.page_edge())
        .center()
        .gap(6.0);
    if s.refreshing {
        return body.child(
            text("Looking for devices…")
                .font(p.strong())
                .color(c.text_muted)
                .align(Align::Center),
        );
    }
    body.child(
        text("No devices yet")
            .font(p.display())
            .color(c.text_base)
            .align(Align::Center),
    )
    .child(
        text("Devices on your tailnet show up here.")
            .font(p.description())
            .color(c.text_muted)
            .align(Align::Center)
            .wrap()
            .max_w(280.0),
    )
    .child(row().pt(10.0).child(primary_button(
        "no-devices-add",
        "Add device",
        ControlSize::Large,
        p,
        |s: &mut State, _tx: &mut Tx| s.add_peer_open = true,
    )))
}

fn settings_body(s: &State, p: Paint, pad_left: f32, pad_right: f32, pad_bottom: f32) -> El {
    let c = &p.k.c;
    let dot_color = listener_dot_color(s, p);
    let tailscale_ip = s
        .tailscale_ip
        .clone()
        .unwrap_or_else(|| "Not detected".to_string());
    let listener_port = if s.listening {
        s.listen_addr
            .as_deref()
            .and_then(|a| a.rsplit_once(':').map(|(_, port)| port.to_string()))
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
        .pt(20.0)
        .pb(pad_bottom)
        .gap(M.section_gap)
        .child(hex_section(
            "This device",
            hex_card(
                p,
                vec![
                    settings_kv_row("Name", s.device_name.clone(), false, p),
                    settings_kv_row("Tailscale IP", tailscale_ip, true, p),
                    row()
                        .w_full()
                        .min_h(M.row_h)
                        .px(M.row_px)
                        .items_center()
                        .justify_between()
                        .child(text("Listener").font(p.row_title()).color(c.text_muted))
                        .child(
                            row()
                                .gap(6.0)
                                .items_center()
                                .child(dot(dot_color, 6.0))
                                .child(text(listener_port).font(p.mono()).color(c.text_base)),
                        ),
                ],
            ),
            p,
        ))
        .child(hex_section("Updates", settings_update_card(s, p), p))
}

fn settings_kv_row(key: &str, value: String, mono: bool, p: Paint) -> El {
    let c = &p.k.c;
    let style = if mono { p.mono() } else { p.strong() };
    row()
        .w_full()
        .min_h(M.row_h)
        .px(M.row_px)
        .gap(10.0)
        .items_center()
        .justify_between()
        .child(text(key).font(p.row_title()).color(c.text_muted))
        .child(text(value).font(style).color(c.text_base).max_lines(1))
}

fn progress_bar(ratio: f32, height: f32, p: Paint) -> El {
    Progress::new(Some(ratio))
        .height(height)
        .color(p.k.c.text_base)
        .track_color(p.k.c.layer_03)
        .build(p.k)
}

fn settings_update_card(s: &State, p: Paint) -> El {
    let c = &p.k.c;
    let card = hex_raised_surface(p).px(M.row_px).py(14.0).gap(10.0);

    if let Some(dl) = &s.update_download {
        let ratio = if dl.total > 0 {
            (dl.downloaded as f32 / dl.total as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let pct = (ratio * 100.0).round() as u32;
        let size_meta = if dl.total > 0 {
            format!(
                "{} / {}",
                format_bytes(dl.downloaded),
                format_bytes(dl.total)
            )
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
                            .font(p.strong())
                            .color(c.text_base),
                    )
                    .child(
                        text(format!("{pct}%"))
                            .font(p.tabular(p.meta()))
                            .color(c.text_muted),
                    ),
            )
            .child(progress_bar(ratio, 4.0, p))
            .child(
                row()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .child(
                        text(size_meta)
                            .font(p.tabular(p.mono_small()))
                            .color(c.text_faint),
                    )
                    .child(
                        text(crate::updater::platform_target_label())
                            .font(p.mono_small())
                            .color(c.text_faint),
                    ),
            );
    }

    if let Some(upd) = &s.available_update {
        let mut meta = format!("v{} → v{}", s.app_version, upd.version);
        if let Some(bytes) = upd.size_bytes {
            meta.push_str(&format!(" · {}", format_bytes(bytes)));
        }
        card.child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .gap(12.0)
                .child(
                    col()
                        .gap(2.0)
                        .min_w(0.0)
                        .grow(1.0)
                        .child(text("Update available").font(p.strong()).color(c.text_base))
                        .child(
                            text(meta)
                                .font(p.mono_small())
                                .color(c.text_faint)
                                .max_lines(1),
                        ),
                )
                .child(primary_button(
                    "settings-download-install",
                    "Install",
                    ControlSize::Large,
                    p,
                    |s: &mut State, _tx: &mut Tx| state::trigger_update_now(s),
                )),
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
                                .child(check_icon(c.text_base, 13.5))
                                .child(text("Up to date").font(p.strong()).color(c.text_base)),
                        )
                        .child(
                            text(format!("Taildrop v{}", s.app_version))
                                .font(p.mono_small())
                                .color(c.text_faint),
                        ),
                )
                .child(
                    Button::new(btn_label)
                        .variant(ButtonVariant::Neutral)
                        .control_size(ControlSize::Large)
                        .disabled(s.checking_updates)
                        .on_press(|s: &mut State, _tx: &mut Tx| state::trigger_update_now(s))
                        .build(p.k)
                        .px(11.0)
                        .radius(p.k.radius.md)
                        .key("settings-check-updates"),
                ),
        )
    }
}

fn update_pill(version: &str, active: bool, p: Paint, key: &str, height: f32) -> El {
    let c = &p.k.c;
    let (fill, hover_fill, press_fill, border, fg) = if active {
        (
            c.bg_icon_button_contrast,
            c.bg_icon_button_contrast,
            c.bg_icon_button_contrast,
            c.bg_icon_button_contrast,
            c.submit_fg,
        )
    } else {
        (c.layer_01, c.hover, c.pressed, c.border_base, c.text_base)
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
                .font(p.mono_small())
                .color(fg)
                .max_lines(1),
        )
}

// ---------------------------------------------------------------------------
// Mobile layout (viewport narrower than 560 pt)
// ---------------------------------------------------------------------------

fn mobile_view(s: &State, cx: &mut Cx<State>, p: Paint) -> El {
    let c = &p.k.c;
    let [top, right, bottom, left] = cx.safe_area();
    let bottom_pad = bottom.max(cx.keyboard_inset());
    let feed: Vec<El> = if s.peers.is_empty() {
        vec![no_devices_state(s, p)]
    } else if s.records.is_empty() {
        vec![mobile_feed_empty_state(s, p, left, right)]
    } else {
        s.records
            .iter()
            .map(|record| {
                mobile_feed_row(s, record, p, M.page_edge() + left, M.page_edge() + right)
            })
            .collect()
    };

    let mut root = col()
        .key("taildrop-mobile")
        .w_full()
        .h_full()
        .fill(c.bg_base)
        .hover_motion_within(Anim::INSTANT, Anim::INSTANT)
        .child(mobile_top_bar(s, p, top, left, right))
        .children(
            s.notice
                .as_ref()
                .filter(|_| !s.add_peer_open)
                .map(|notice| notice_banner(notice, p, 14.0 + left, 14.0 + right)),
        )
        .children((!s.peers.is_empty()).then(|| mobile_peer_strip(s, p, left, right)))
        .children(
            s.pending_share
                .as_ref()
                .map(|share| pending_share_bar(s, share, p, 14.0 + left, 10.0 + right)),
        )
        .child(
            col()
                .key("mobile-feed")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .fill(c.bg_base)
                .children(feed),
        )
        .children((!s.peers.is_empty()).then(|| mobile_composer(s, p, left, right, bottom_pad)));

    if s.settings_open {
        root = root.child(mobile_settings_view(s, p, top, left, right, bottom));
    }
    let mut layer = Vec::new();
    add_device_dialog(s, p, &mut layer);
    rune_kit::root(root, layer)
}

fn mobile_top_bar(s: &State, p: Paint, top: f32, left: f32, right: f32) -> El {
    let c = &p.k.c;
    let dot_color = listener_dot_color(s, p);
    let refresh_label = if s.refreshing {
        "Refreshing…"
    } else {
        "Refresh"
    };
    col()
        .key("mobile-top-bar")
        .w_full()
        .pt(top)
        .fill(c.bg_base)
        .border_sides([0.0, 0.0, 1.0, 0.0], c.border_muted)
        .child(
            row()
                .w_full()
                .h(M.header_h)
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
                                .font(p.title())
                                .color(c.text_base)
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
                                        .font(p.mono_small())
                                        .color(c.text_faint)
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
                        .children(s.available_update.as_ref().map(|upd| {
                            update_pill(
                                &upd.version,
                                s.settings_open,
                                p,
                                "mobile-update-pill",
                                28.0,
                            )
                        }))
                        .child(ghost_icon_button(
                            "mobile-add-peer-toggle",
                            "Add peer",
                            M.mobile_icon_btn,
                            s.add_peer_open,
                            |color| plus_icon(color, 17.0),
                            p,
                            |s: &mut State, _tx: &mut Tx| state::toggle_add_peer(s),
                        ))
                        .child(
                            IconButton::from_el_with(|color| refresh_icon(color, 17.0))
                                .variant(IconButtonVariant::GhostMuted)
                                .side(M.mobile_icon_btn)
                                .label(refresh_label)
                                .disabled(s.refreshing)
                                .on_press(|s: &mut State, _tx: &mut Tx| state::request_refresh(s))
                                .build(p.k)
                                .key("mobile-refresh-peers"),
                        )
                        .child(ghost_icon_button(
                            "mobile-settings-toggle",
                            "Settings",
                            M.mobile_icon_btn,
                            s.settings_open,
                            |color| sliders_icon(color, 17.0),
                            p,
                            |s: &mut State, _tx: &mut Tx| state::toggle_settings(s),
                        )),
                ),
        )
}

fn mobile_feed_row(s: &State, record: &DropRecord, p: Paint, pad_left: f32, pad_right: f32) -> El {
    let c = &p.k.c;
    let incoming = record.direction == DropDirection::Incoming;
    let dir_word = if incoming { "From" } else { "To" };
    let offer_key = format!("record-{}", record.offer_id);
    let title = payload_title(&record.payload);
    let meta_line = format!("{dir_word} {} · {}", record.peer_name, payload_meta(record));
    let pending = matches!(record.status, DropStatus::PendingApproval);
    let progress = match &record.status {
        DropStatus::Transferring { transferred, total } => Some((*transferred, *total)),
        _ => None,
    };
    let saved_files =
        matches!(record.status, DropStatus::Completed) && !record.saved_paths.is_empty();

    let received = state::received(record);
    let right = if pending && incoming {
        let offer_id = record.offer_id;
        row()
            .gap(6.0)
            .items_center()
            .child(
                Button::new("Accept")
                    .variant(ButtonVariant::Neutral)
                    .control_size(ControlSize::Large)
                    .on_press(move |s: &mut State, _tx: &mut Tx| state::accept_offer(s, offer_id))
                    .build(p.k)
                    .px(11.0)
                    .radius(p.k.radius.md)
                    .key(format!("{offer_key}/accept")),
            )
            .child(ghost_icon_button(
                format!("{offer_key}/decline"),
                "Decline",
                M.icon_btn,
                false,
                |color| close_icon(color, 14.0),
                p,
                move |s: &mut State, _tx: &mut Tx| state::decline_offer(s, offer_id),
            ))
    } else if let Some((transferred, total)) = progress {
        let pct = if total > 0 {
            ((transferred as f64 / total as f64) * 100.0)
                .round()
                .clamp(0.0, 100.0) as u32
        } else {
            100
        };
        text(format!("{pct}%"))
            .font(p.tabular(p.meta()))
            .color(c.text_muted)
    } else if saved_files {
        let open_paths = record.saved_paths.clone();
        let reveal_path = record.saved_paths[0].clone();
        row()
            .gap(2.0)
            .items_center()
            .child(ghost_icon_button(
                format!("{offer_key}/open"),
                "Open",
                32.0,
                false,
                |color| file_icon(color, 15.0),
                p,
                move |s: &mut State, tx: &mut Tx| {
                    for path in &open_paths {
                        if let Err(err) = crate::open_file::open_received(tx, path) {
                            s.notice =
                                Some(Notice::error(format!("Couldn't open the file: {err}")));
                            break;
                        }
                    }
                },
            ))
            .children(crate::open_file::CAN_REVEAL.then(|| {
                ghost_icon_button(
                    format!("{offer_key}/reveal"),
                    "Reveal in folder",
                    32.0,
                    false,
                    |color| folder_icon(color, 15.0),
                    p,
                    move |s: &mut State, tx: &mut Tx| {
                        if let Err(err) = tx.reveal_path(&reveal_path) {
                            s.notice =
                                Some(Notice::error(format!("Couldn't reveal the file: {err}")));
                        }
                    },
                )
            }))
    } else if let Some(received) = &received {
        received_actions(record.offer_id, received, 32.0, p)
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
            .children(status_label.map(|label| text(label).font(p.meta()).color(c.text_muted)))
            .child(
                text(format_clock(record.timestamp_unix))
                    .font(p.tabular(p.meta()))
                    .color(c.text_faint),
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
                .child(if incoming {
                    arrow_down_icon(c.icon_muted, 15.0)
                } else {
                    arrow_up_icon(c.icon_muted, 15.0)
                })
                .child(row_text(s, record, received, title, meta_line, p)),
        )
        .child(right);

    let mut item = col()
        .key(offer_key)
        .w_full()
        .pl(pad_left)
        .pr(pad_right)
        .py(12.0)
        .gap(8.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], c.border_muted)
        .child(body);

    if let Some((transferred, total)) = progress {
        let ratio = if total > 0 {
            (transferred as f32 / total as f32).clamp(0.0, 1.0)
        } else {
            1.0
        };
        item = item.child(progress_bar(ratio, 2.0, p));
    }
    item
}

fn mobile_settings_view(s: &State, p: Paint, top: f32, left: f32, right: f32, bottom: f32) -> El {
    let c = &p.k.c;
    col()
        .key("mobile-settings-page")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(c.bg_base)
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
                .fill(c.bg_base)
                .border_sides([0.0, 0.0, 1.0, 0.0], c.border_muted)
                .child(
                    row()
                        .w_full()
                        .h(M.header_h)
                        .pl(8.0 + left)
                        .pr(12.0 + right)
                        .gap(6.0)
                        .items_center()
                        .child(ghost_icon_button(
                            "mobile-settings-back",
                            "Back",
                            M.mobile_icon_btn,
                            false,
                            |color| back_icon(color, 17.0),
                            p,
                            |s: &mut State, _tx: &mut Tx| {
                                s.settings_open = false;
                            },
                        ))
                        .child(text("Settings").font(p.title()).color(c.text_base)),
                ),
        )
        .children(
            s.notice
                .as_ref()
                .filter(|_| !s.add_peer_open)
                .map(|notice| notice_banner(notice, p, 14.0 + left, 14.0 + right)),
        )
        .child(settings_body(
            s,
            p,
            M.page_edge() + left,
            M.page_edge() + right,
            M.page_edge() + bottom,
        ))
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

fn mobile_peer_strip(s: &State, p: Paint, left: f32, right: f32) -> El {
    let c = &p.k.c;
    let chips = row()
        .h(M.header_h)
        .pl(12.0 + left)
        .pr(12.0 + right)
        .gap(8.0)
        .items_center()
        .children(
            s.peers
                .iter()
                .map(|peer| mobile_peer_chip(peer, s.selected == Some(peer.addr), p)),
        );
    row()
        .key("mobile-peer-strip")
        .w_full()
        .h(M.header_h)
        .scroll_x()
        .fill(c.bg_base)
        .border_sides([0.0, 0.0, 1.0, 0.0], c.border_muted)
        .child(chips)
}

fn mobile_peer_chip(peer: &PeerStatus, selected: bool, p: Paint) -> El {
    let c = &p.k.c;
    let addr = peer.addr;
    let (status_color, _) = peer_status(peer, p);
    let os = os_label(&peer.os);
    let label = format!("Select {} ({os})", peer.name);
    let fill = if selected { p.selection() } else { c.layer_01 };
    let hover_fill = if selected { p.selection() } else { c.hover };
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
        .border(
            1.0,
            if selected {
                c.border_base
            } else {
                c.border_muted
            },
        )
        .hover_fill(hover_fill)
        .press_fill(p.selection())
        .on_press(move |s: &mut State| {
            s.selected = Some(addr);
            if s.notice
                .as_ref()
                .is_some_and(|notice| notice.kind == NoticeKind::Error)
            {
                s.notice = None;
            }
        })
        .child(dot(status_color, 6.0))
        .child(
            text(peer.name.clone())
                .font(p.item_title(selected))
                .color(if selected { c.text_base } else { c.text_muted })
                .max_lines(1),
        )
}

fn mobile_feed_empty_state(s: &State, p: Paint, left: f32, right: f32) -> El {
    let c = &p.k.c;
    let hint = match s.selected_peer() {
        Some(peer) if peer.app_ready => {
            format!("Send files, a link, or a note to {}.", peer.name)
        }
        Some(peer) => format!(
            "{} is listed, but Taildrop isn't running there yet.",
            peer.name
        ),
        None => "Tap + to add a peer by Tailscale IP.".to_string(),
    };
    col()
        .key("mobile-feed-empty")
        .w_full()
        .pl(M.page_edge() + left)
        .pr(M.page_edge() + right)
        .pt(32.0)
        .gap(6.0)
        .items_center()
        .child(
            text("No transfers yet")
                .font(p.strong())
                .color(c.text_muted)
                .align(Align::Center),
        )
        .child(
            text(hint)
                .font(p.description())
                .color(c.text_faint)
                .align(Align::Center)
                .wrap()
                .w_full(),
        )
}

fn mobile_composer(s: &State, p: Paint, left: f32, right: f32, bottom_pad: f32) -> El {
    let c = &p.k.c;
    let placeholder = match s.selected_peer() {
        Some(peer) => format!("Message {}…", peer.name),
        None => "Drop files or type a note…".to_string(),
    };
    col()
        .key("mobile-composer")
        .w_full()
        .pb(bottom_pad)
        .fill(c.bg_deep)
        .border_sides([1.0, 0.0, 0.0, 0.0], c.border_muted)
        .child(
            row()
                .w_full()
                .h(M.footer_h)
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
                        .radius(p.k.radius.lg)
                        .fill(c.bg_base)
                        .border(1.0, c.border_base)
                        .center_y()
                        .child(ghost_icon_button(
                            "mobile-choose-files",
                            "Attach files",
                            34.0,
                            false,
                            |color| attach_icon(color, 16.0),
                            p,
                            |_s: &mut State, tx: &mut Tx| open_file_picker(tx),
                        ))
                        .child(
                            text_input(&s.quick_send, p.row_title())
                                .key("mobile-quick-input")
                                .label("Link or note")
                                .placeholder(placeholder, c.text_faint)
                                .color(c.text_base)
                                .single_line()
                                .grow(1.0)
                                .min_w(0.0)
                                .on_edit(|s: &mut State| &mut s.quick_send)
                                .on_submit(|s: &mut State, _tx: &mut Tx| state::send_quick(s)),
                        ),
                )
                .child(contrast_icon_button(
                    "mobile-quick-send-button",
                    "Send",
                    M.mobile_icon_btn,
                    |color| send_icon(color, 16.0),
                    p,
                    |s: &mut State, _tx: &mut Tx| state::send_quick(s),
                )),
        )
}

// ---------------------------------------------------------------------------
// Shared pieces (kit wrappers)
// ---------------------------------------------------------------------------

fn dot(color: Color, size: f32) -> El {
    el().size(size, size).radius(size * 0.5).fill(color)
}

fn listener_dot_color(s: &State, p: Paint) -> Color {
    if s.listening {
        p.k.c.success.fg
    } else if s.startup_error.is_some() {
        p.k.c.danger.fg
    } else {
        p.k.c.icon_faint
    }
}

fn peer_status(peer: &PeerStatus, p: Paint) -> (Color, &'static str) {
    if peer.app_ready {
        (p.k.c.success.fg, "Ready")
    } else if peer.online {
        (p.k.c.warning.fg, "Online")
    } else {
        (p.k.c.icon_faint, "Offline")
    }
}

fn ghost_icon_button(
    key: impl Into<String>,
    label: impl Into<String>,
    side: f32,
    active: bool,
    glyph: impl FnMut(Color) -> El + 'static,
    p: Paint,
    on_press: impl Fn(&mut State, &mut Tx) + 'static,
) -> El {
    let mut btn = IconButton::from_el_with(glyph)
        .variant(IconButtonVariant::GhostMuted)
        .side(side)
        .label(label)
        .on_press(on_press);
    if active {
        btn = btn.pressed(true);
    }
    btn.build(p.k).key(key.into())
}

fn contrast_icon_button(
    key: impl Into<String>,
    label: impl Into<String>,
    side: f32,
    glyph: impl FnMut(Color) -> El + 'static,
    p: Paint,
    on_press: impl Fn(&mut State, &mut Tx) + 'static,
) -> El {
    IconButton::from_el_with(glyph)
        .variant(IconButtonVariant::Contrast)
        .side(side)
        .label(label)
        .on_press(on_press)
        .build(p.k)
        .key(key.into())
}

fn primary_button(
    key: impl Into<String>,
    label: impl Into<String>,
    size: ControlSize,
    p: Paint,
    on_press: impl Fn(&mut State, &mut Tx) + 'static,
) -> El {
    Button::new(label)
        .variant(ButtonVariant::Submit)
        .control_size(size)
        .on_press(on_press)
        .build(p.k)
        .key(key.into())
}

// ---------------------------------------------------------------------------
// Monochrome vector icons (16×16 viewBox, SVG path data rendered by Rune)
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

fn copy_icon(color: Color, size: f32) -> El {
    let shape = Shape::new().view_box(16.0, 16.0).stroke_svg(
        "M6.75 5.25h5a1.5 1.5 0 0 1 1.5 1.5v5a1.5 1.5 0 0 1-1.5 1.5h-5a1.5 1.5 0 0 1-1.5-1.5v-5a1.5 1.5 0 0 1 1.5-1.5ZM2.75 10.5v-6a1.75 1.75 0 0 1 1.75-1.75h6",
        1.4,
        LineCap::Round,
        color,
    );
    icon_canvas(shape, size)
}

fn external_icon(color: Color, size: f32) -> El {
    let shape = Shape::new().view_box(16.0, 16.0).stroke_svg(
        "M9.5 2.75h3.75V6.5M13 3 7.5 8.5M11.5 9.5v2.75a1 1 0 0 1-1 1H3.75a1 1 0 0 1-1-1V5.5a1 1 0 0 1 1-1H6.5",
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

fn sliders_icon(color: Color, size: f32) -> El {
    let shape = Shape::new().view_box(16.0, 16.0).stroke_svg(
        "M2.5 4.5h11M2.5 8h11M2.5 11.5h11M6 3v3M10.5 6.5v3M7 10v3",
        1.4,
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

fn arrow_down_icon(color: Color, size: f32) -> El {
    let shape = Shape::new().view_box(16.0, 16.0).stroke_svg(
        "M8 3v10M4.5 9.5L8 13l3.5-3.5",
        1.4,
        LineCap::Round,
        color,
    );
    icon_canvas(shape, size)
}

fn arrow_up_icon(color: Color, size: f32) -> El {
    let shape = Shape::new().view_box(16.0, 16.0).stroke_svg(
        "M8 13V3M4.5 6.5L8 3l3.5 3.5",
        1.4,
        LineCap::Round,
        color,
    );
    icon_canvas(shape, size)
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

#[cfg(test)]
mod tests {
    use rune::{Env, Runtime};

    use super::*;

    fn runtime(width: f32) -> Runtime<State> {
        let mut s = state::init();
        state::received_scene(&mut s);
        let mut rt = Runtime::new(s, view, (width, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt
    }

    fn key(id: u128, action: &str) -> String {
        format!("record-{}/{action}", Uuid::from_u128(id))
    }

    #[test]
    fn copy_takes_the_whole_content_and_open_takes_the_parsed_link() {
        for width in [760.0, 390.0] {
            let mut rt = runtime(width);
            let OfferPayload::Text { text } = rt.state.records[0].payload.clone() else {
                panic!("the first record is the long text");
            };
            rt.click(&key(0x21, "copy"));
            assert_eq!(rt.take_copy_request().as_deref(), Some(text.as_str()));
            assert!(rt.take_url_requests().is_empty());

            rt.click(&key(0x22, "copy"));
            assert_eq!(
                rt.take_copy_request().as_deref(),
                Some("https://bank.example@evil.example/login")
            );
            assert!(rt.take_url_requests().is_empty());

            rt.click(&key(0x22, "open-link"));
            assert_eq!(
                rt.take_url_requests(),
                ["https://bank.example@evil.example/login"]
            );

            rt.click(&key(0x21, "expand"));
            assert!(rt.state.expanded_texts.contains(&Uuid::from_u128(0x21)));
        }
    }

    #[test]
    fn long_hosts_and_words_wrap_inside_the_row() {
        for width in [760.0, 390.0, 320.0] {
            let mut rt = runtime(width);
            rt.state.records[0].payload = OfferPayload::Text {
                text: "W".repeat(300),
            };
            rt.frame(16.0);
            rt.click(&key(0x21, "expand"));
            rt.frame(32.0);
            assert!(
                rt.overflow_warnings().is_empty(),
                "{width}: {:?}",
                rt.overflow_warnings()
            );
        }
    }

    #[test]
    fn every_link_that_offers_open_can_be_opened() {
        for (url, opened) in [
            (
                "https://example.com?filter[]=a",
                "https://example.com/?filter%5B%5D=a",
            ),
            (
                "https://example.com/a|b?q={x}",
                "https://example.com/a%7Cb?q=%7Bx%7D",
            ),
            (
                "https://example.com/100%#a[b]",
                "https://example.com/100%25#a%5Bb%5D",
            ),
            (
                "https://example.com/%20?a=\\^`",
                "https://example.com/%20?a=%5C%5E%60",
            ),
            ("http://u%:p@[::1]:8080/", "http://u%25:p@[::1]:8080/"),
        ] {
            let mut rt = runtime(390.0);
            rt.state.records[1].payload = OfferPayload::Link {
                url: url.into(),
                title: None,
            };
            rt.frame(16.0);
            rt.click(&key(0x22, "open-link"));
            assert_eq!(rt.take_url_requests(), [opened]);
            assert_eq!(rt.state.notice, None, "{url}");
        }
    }

    #[test]
    fn texts_over_three_lines_are_long() {
        for text in ["a\rb\rc\rd", "a\u{2028}b\u{2029}c\nd", &"W".repeat(51)] {
            assert!(is_long_text(text), "{text:?}");
        }
        for text in [
            "HOMENETWORK-UPSTAIRS-GUEST-5GHZ-WLAN\nABCD\nXYZ",
            "a long first line that wraps to two lines here\na\nb",
        ] {
            assert!(is_long_text(text), "{text:?}");
        }
        assert!(!is_long_text("a\r\nb\r\nc"));
        assert!(!is_long_text("a short line of ordinary text"));
    }
}
