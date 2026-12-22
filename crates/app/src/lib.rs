//! Taildrop app: a native AirDrop / Quick Share-style window for Linux and Android.

#![forbid(unsafe_code)]

#[cfg(not(any(target_os = "linux", target_os = "android")))]
compile_error!("the Taildrop app supports Linux and Android only");

#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub fn run_desktop() {}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod backend;
#[cfg(any(target_os = "linux", target_os = "android"))]
mod open_file;
#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
mod props;
#[cfg(any(target_os = "linux", target_os = "android"))]
mod single_instance;
#[cfg(any(target_os = "linux", target_os = "android"))]
mod state;
#[cfg(target_os = "linux")]
mod tray;
#[cfg(any(target_os = "linux", target_os = "android"))]
mod ui;
#[cfg(any(target_os = "linux", target_os = "android"))]
mod updater;
#[cfg(any(target_os = "linux", target_os = "android"))]
mod worker;

#[cfg(any(target_os = "linux", target_os = "android"))]
use rune::{App, AppSpec};
#[cfg(any(target_os = "linux", target_os = "android"))]
use tracing_subscriber::EnvFilter;

#[cfg(any(target_os = "linux", target_os = "android"))]
fn init_tracing() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(false)
        .try_init();
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn on_open_files(s: &mut state::State, paths: &[std::path::PathBuf], _tx: &mut rune::Tx) {
    state::send_files(s, paths.to_vec());
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn on_share(s: &mut state::State, content: rune::SharedContent, _tx: &mut rune::Tx) {
    state::receive_share(s, content);
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn app_spec(size: (f32, f32), min_size: Option<(f32, f32)>) -> AppSpec<state::State> {
    rune::text::set_pretty_wrap(true);
    AppSpec::<state::State> {
        min_size,
        fonts: rune_theme_opencode::FONTS,
        families: rune_theme_opencode::FAMILIES,
        scenes: &[
            ("demo", state::demo_scene),
            ("empty", state::empty_scene),
            ("scanning", state::scanning_scene),
            ("ready-empty", state::ready_empty_scene),
            ("add-device", state::add_device_scene),
            ("add-device-error", state::add_device_error_scene),
            ("statuses", state::statuses_scene),
            ("received", state::received_scene),
            ("drop-overlay", state::drop_overlay_scene),
            ("pending-share", state::pending_share_scene),
            ("settings", state::settings_update_scene),
            ("settings-downloading", state::settings_downloading_scene),
        ],
        ..AppSpec::new("Taildrop", size, state::init, ui::view)
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn run_desktop() {
    init_tracing();

    let headless = rune::is_headless();
    let launch = single_instance::Launch::from_args(std::env::args().skip(1));
    let background = launch.background;
    rune::set_app_id(state::APP_ID);

    // A second launch (e.g. opening the app while the tray started by `service install`
    // runs) hands over to the running instance instead of adding another tray icon.
    let primary = if headless {
        None
    } else {
        match single_instance::claim(&launch) {
            single_instance::Claim::Primary(primary) => Some(primary),
            single_instance::Claim::Forwarded => return,
        }
    };

    if !headless {
        let identity = rune_notify::Identity::new(state::APP_ID, "Taildrop").icon_name("taildrop");
        if let Err(err) = rune_notify::register(&identity) {
            tracing::warn!("notification registration skipped: {err}");
        }
    }

    let spec = app_spec((760.0, 560.0), Some((640.0, 480.0)));

    let mut app = App::new(spec)
        .on_open_files(on_open_files)
        .on_share(on_share)
        .keep_running()
        .release_gpu_when_closed();
    if background {
        app = app.windowless();
    }
    let handle = app.handle();

    #[cfg(target_os = "linux")]
    let mut _tray = None;
    if !headless {
        worker::start_or_attach(handle.clone());

        rune_notify::on_click(move |_click: rune_notify::Click| {
            worker::open_window();
        });
        if let Some(primary) = primary {
            let handle = handle.clone();
            primary.serve(move |launch| {
                if !launch.background {
                    handle.open();
                }
                if !launch.paths.is_empty() {
                    handle.update(move |s, _tx| state::send_files(s, launch.paths));
                }
            });
        }
        #[cfg(target_os = "linux")]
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
    let app = App::new(spec)
        .on_open_files(on_open_files)
        .on_share(on_share);
    let handle = app.handle();

    worker::start_or_attach(handle);

    rune_notify::on_click(move |_click: rune_notify::Click| {
        worker::open_window();
    });

    app.run();
}

#[cfg(target_os = "android")]
rune::android_main!(start_android);
