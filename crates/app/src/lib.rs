//! Taildrop app: a native AirDrop / Quick Share-style window for desktop and Android.

#![forbid(unsafe_code)]

mod state;
#[cfg(not(target_os = "android"))]
mod tray;
mod ui;
mod worker;

use rune::{App, AppSpec};
use tracing_subscriber::EnvFilter;

fn init_tracing() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(false)
        .try_init();
}

fn on_open_files(s: &mut state::State, paths: &[std::path::PathBuf], _tx: &mut rune::Tx) {
    state::send_files(s, paths.to_vec());
}

fn app_spec(size: (f32, f32), min_size: Option<(f32, f32)>) -> AppSpec<state::State> {
    AppSpec::<state::State> {
        min_size,
        scenes: &[("demo", state::demo_scene)],
        ..AppSpec::new("Taildrop", size, state::init, ui::view)
    }
}

pub fn run_desktop() {
    init_tracing();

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

    let spec = app_spec((760.0, 560.0), Some((640.0, 480.0)));

    let mut app = App::new(spec)
        .on_open_files(on_open_files)
        .keep_running()
        .release_gpu_when_closed();
    if background {
        app = app.windowless();
    }
    let handle = app.handle();

    #[cfg(not(target_os = "android"))]
    let mut _tray = None;
    if !headless {
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        state::attach_commands(cmd_tx);
        worker::spawn(handle.clone(), cmd_rx);

        let click_handle = handle.clone();
        rune_notify::on_click(move |_click: rune_notify::Click| {
            click_handle.open();
        });
        #[cfg(not(target_os = "android"))]
        {
            _tray = tray::install(handle);
        }
    }

    app.run();
}

#[cfg(target_os = "android")]
pub fn start_android() {
    init_tracing();
    rune::set_app_id(state::APP_ID);

    let identity = rune_notify::Identity::new(state::APP_ID, "Taildrop");
    if let Err(err) = rune_notify::register(&identity) {
        tracing::warn!("notification registration skipped: {err}");
    }

    let spec = app_spec((390.0, 844.0), None);
    let app = App::new(spec).on_open_files(on_open_files);
    let handle = app.handle();

    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
    state::attach_commands(cmd_tx);
    worker::spawn(handle.clone(), cmd_rx);

    let click_handle = handle.clone();
    rune_notify::on_click(move |_click: rune_notify::Click| {
        click_handle.open();
    });

    app.run();
}

#[cfg(target_os = "android")]
rune::android_main!(start_android);
