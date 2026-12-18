//! System tray icon and menu.

use rune::{AppHandle, Tray, TrayEvent, TrayIcon, TrayItem, TraySpec};

use crate::state::{self, APP_ID, Command, State};

pub(crate) fn install(handle: AppHandle<State>) -> Option<Tray> {
    let spec = TraySpec::new(APP_ID, "Taildrop", tray_icon())
        .tooltip("Taildrop — click to open")
        .menu(tray_menu());

    match Tray::new(spec, move |event| match event {
        TrayEvent::Activate { token } => {
            if let Some(token) = token {
                handle.activate(token);
            } else {
                handle.open();
            }
        }
        TrayEvent::Menu(id) => match id.as_str() {
            "open" => handle.open(),
            "refresh" => {
                let _ = state::send_command(Command::RefreshPeers);
            }
            "quit" => handle.quit(),
            _ => {}
        },
        _ => {}
    }) {
        Ok(tray) => Some(tray),
        Err(err) => {
            tracing::warn!("system tray unavailable: {err}");
            None
        }
    }
}

fn tray_menu() -> Vec<TrayItem> {
    vec![
        TrayItem::action("open", "Open Taildrop"),
        TrayItem::action("refresh", "Refresh Peers"),
        TrayItem::Separator,
        TrayItem::action("quit", "Quit"),
    ]
}

fn tray_icon() -> TrayIcon {
    TrayIcon::rgba(44, 44, render_icon(44))
        .with_rgba(22, 22, render_icon(22))
        .point_size(22.0, 22.0)
}

/// Strokes of the Taildrop mark (an arrow dropping into a tray) on a 22×22 grid.
/// Keep in sync with `packaging/linux/taildrop.svg` and `android/res/drawable/`.
const MARK: [[f32; 4]; 10] = [
    // Arrow shaft and head.
    [11.0, 5.0, 11.0, 12.75],
    [7.75, 9.5, 11.0, 12.75],
    [14.25, 9.5, 11.0, 12.75],
    // Tray, with each rounded corner approximated by two chords.
    [5.75, 14.0, 5.75, 15.5],
    [5.75, 15.5, 6.19, 16.56],
    [6.19, 16.56, 7.25, 17.0],
    [7.25, 17.0, 14.75, 17.0],
    [14.75, 17.0, 15.81, 16.56],
    [15.81, 16.56, 16.25, 15.5],
    [16.25, 15.5, 16.25, 14.0],
];
const MARK_GRID: f32 = 22.0;
const MARK_STROKE: f32 = 1.8;

/// A rounded graphite tile with the near-white mark, supersampled for clean small-size edges.
fn render_icon(size: u32) -> Vec<u8> {
    const SAMPLES: u32 = 4;
    let mut pixels = vec![0u8; (size * size * 4) as usize];
    let inv = 1.0 / (size as f32 * SAMPLES as f32);

    for y in 0..size {
        for x in 0..size {
            let mut r_sum = 0.0f32;
            let mut g_sum = 0.0f32;
            let mut b_sum = 0.0f32;
            let mut covered = 0u32;

            for sy in 0..SAMPLES {
                for sx in 0..SAMPLES {
                    let px = (x as f32 * SAMPLES as f32 + sx as f32 + 0.5) * inv;
                    let py = (y as f32 * SAMPLES as f32 + sy as f32 + 0.5) * inv;
                    let Some((r, g, b)) = sample(px, py) else {
                        continue;
                    };
                    r_sum += r;
                    g_sum += g;
                    b_sum += b;
                    covered += 1;
                }
            }

            let index = ((y * size + x) * 4) as usize;
            if covered > 0 {
                let n = covered as f32;
                pixels[index] = (r_sum / n).round() as u8;
                pixels[index + 1] = (g_sum / n).round() as u8;
                pixels[index + 2] = (b_sum / n).round() as u8;
                pixels[index + 3] =
                    (covered as f32 / (SAMPLES * SAMPLES) as f32 * 255.0).round() as u8;
            }
        }
    }
    pixels
}

fn sample(x: f32, y: f32) -> Option<(f32, f32, f32)> {
    // Tile bounds and corner radius in normalized coordinates.
    let (x0, y0, x1, y1, radius) = (0.055, 0.055, 0.945, 0.945, 0.235);
    if !inside_rounded_rect(x, y, x0, y0, x1, y1, radius) {
        return None;
    }

    let (mx, my) = (x * MARK_GRID, y * MARK_GRID);
    if MARK
        .iter()
        .any(|&[ax, ay, bx, by]| inside_capsule(mx, my, ax, ay, bx, by, MARK_STROKE / 2.0))
    {
        return Some((244.0, 244.0, 245.0));
    }

    // Vertical neutral graphite gradient.
    let t = ((y - y0) / (y1 - y0)).clamp(0.0, 1.0);
    let top = (58.0, 58.0, 64.0);
    let bottom = (24.0, 24.0, 28.0);
    let r = top.0 + (bottom.0 - top.0) * t;
    let g = top.1 + (bottom.1 - top.1) * t;
    let b = top.2 + (bottom.2 - top.2) * t;
    Some((r, g, b))
}

fn inside_rounded_rect(x: f32, y: f32, x0: f32, y0: f32, x1: f32, y1: f32, radius: f32) -> bool {
    let dx = (x0 + radius - x).max(x - (x1 - radius)).max(0.0);
    let dy = (y0 + radius - y).max(y - (y1 - radius)).max(0.0);
    dx * dx + dy * dy <= radius * radius
}

fn inside_capsule(x: f32, y: f32, ax: f32, ay: f32, bx: f32, by: f32, radius: f32) -> bool {
    let (vx, vy) = (bx - ax, by - ay);
    let (wx, wy) = (x - ax, y - ay);
    let len2 = vx * vx + vy * vy;
    let t = ((wx * vx + wy * vy) / len2).clamp(0.0, 1.0);
    let (dx, dy) = (x - (ax + vx * t), y - (ay + vy * t));
    dx * dx + dy * dy <= radius * radius
}
