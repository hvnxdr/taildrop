//! Taildrop desktop app: a native AirDrop / Quick Share-style window, tray icon and OS notifications.

#![forbid(unsafe_code)]

mod state;
mod tray;
mod ui;
mod worker;

use rune::{App, AppSpec};
use tracing_subscriber::EnvFilter;

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let headless = rune::is_headless();
    let background = std::env::args().any(|arg| arg == "--background");
    rune::set_app_id(state::APP_ID);

    if !headless {
        let identity = rune_notify::Identity::new(state::APP_ID, "Taildrop")
            .icon_name("taildrop");
        if let Err(err) = rune_notify::register(&identity) {
            tracing::warn!("notification registration skipped: {err}");
        }
    }

    let spec = AppSpec::<state::State> {
        min_size: Some((640.0, 480.0)),
        scenes: &[("demo", state::demo_scene)],
        ..AppSpec::new("Taildrop", (760.0, 560.0), state::init, ui::view)
    };

    let mut app = App::new(spec).keep_running().release_gpu_when_closed();
    if background {
        app = app.windowless();
    }
    let handle = app.handle();

    let mut _tray = None;
    if !headless {
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        state::attach_commands(cmd_tx);
        worker::spawn(handle.clone(), cmd_rx);

        let click_handle = handle.clone();
        rune_notify::on_click(move |_click: rune_notify::Click| {
            click_handle.open();
        });
        _tray = tray::install(handle);
    }

    app.run();
}
