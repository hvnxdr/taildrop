//! `taildrop pair`: print pairing details and a scannable QR code for this device.

use qrcode::{Color, QrCode};
use serde_json::json;
use taildrop_core::DeviceIdentity;
use taildrop_core::tailscale::{detect_tailscale_ipv4, discover_status};

use super::AppContext;
use crate::cli::PairArgs;
use crate::exit::{CliError, CliResult};

pub async fn run(ctx: &AppContext, args: PairArgs) -> CliResult<()> {
    let identity = DeviceIdentity::load_or_create(&ctx.config_dir, None)
        .map_err(|err| CliError::general(err.context("failed to load device identity")))?;

    let mut ipv4 = None;
    let mut dns_name = None;
    if let Ok(status) = discover_status().await {
        ipv4 = status.self_ipv4();
        dns_name = status
            .self_peer
            .as_ref()
            .map(|peer| peer.dns_name.clone())
            .filter(|name| !name.is_empty());
    }
    if ipv4.is_none() {
        ipv4 = detect_tailscale_ipv4();
    }

    let ipv4 = ipv4.ok_or_else(|| {
        CliError::unavailable("no Tailscale IPv4 address detected")
            .with_hint("ensure Tailscale is running and connected")
    })?;
    let port = args.port.unwrap_or_else(|| ctx.config.effective_port());
    let addr = format!("{ipv4}:{port}");

    if ctx.output.is_json() || ctx.output.is_ndjson() {
        let payload = json!({
            "device_name": &identity.name,
            "device_id": &identity.device_id,
            "os": &identity.os,
            "addr": &addr,
            "dns_name": &dns_name,
            "port": port,
        });
        if ctx.output.is_json() {
            ctx.output.print_json(&payload)?;
        } else {
            ctx.output.print_ndjson(&payload)?;
        }
        return Ok(());
    }

    if ctx.output.is_plain() {
        println!("{addr}");
        return Ok(());
    }

    if !args.no_qr {
        let qr = render_qr_unicode(&addr)?;
        println!("{qr}\n");
    }

    let pairs = [
        ("Address", addr),
        ("DNS Name", dns_name.unwrap_or_else(|| "-".to_string())),
        ("Device", identity.name),
        ("Device ID", identity.device_id),
    ];
    ctx.output.print_kv(&pairs);
    Ok(())
}

/// Render a QR code as Unicode half blocks with a 1-module quiet zone.
pub fn render_qr_unicode(data: &str) -> CliResult<String> {
    let code = QrCode::new(data.as_bytes())
        .map_err(|err| CliError::general(format!("failed to generate QR code: {err}")))?;
    let width = code.width();
    let colors = code.to_colors();
    let padded = width + 2;

    let is_dark = |x: isize, y: isize| -> bool {
        let mx = x - 1;
        let my = y - 1;
        if mx < 0 || my < 0 || mx >= width as isize || my >= width as isize {
            return false;
        }
        colors[my as usize * width + mx as usize] == Color::Dark
    };

    let mut out = String::new();
    let mut y = 0usize;
    while y < padded {
        if y > 0 {
            out.push('\n');
        }
        for x in 0..padded {
            let top = is_dark(x as isize, y as isize);
            let bottom = if y + 1 < padded {
                is_dark(x as isize, (y + 1) as isize)
            } else {
                false
            };
            let ch = match (top, bottom) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            };
            out.push(ch);
        }
        y += 2;
    }
    Ok(out)
}
