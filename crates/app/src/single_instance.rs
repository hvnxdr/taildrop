//! One desktop app per user. A later launch (the tray autostarted by `service install`,
//! then the app opened from the launcher) hands its request to the running instance over
//! a per-user socket and exits, so there is only ever one window and one tray icon.

use std::path::PathBuf;

/// What a launch asks the running instance to do.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Launch {
    /// Started with `--background`: don't raise the window.
    pub background: bool,
    /// Files passed on the command line to send.
    pub paths: Vec<PathBuf>,
}

impl Launch {
    pub fn from_args(args: impl IntoIterator<Item = String>) -> Self {
        let mut background = false;
        let mut paths = Vec::new();
        for arg in args {
            if arg == "--background" {
                background = true;
            } else if !arg.starts_with('-') {
                let path = PathBuf::from(arg);
                paths.push(std::fs::canonicalize(&path).unwrap_or(path));
            }
        }
        Self { background, paths }
    }

    fn encode(&self) -> String {
        let mut out = String::from(if self.background {
            "background\n"
        } else {
            "open\n"
        });
        for path in &self.paths {
            if let Some(path) = path.to_str().filter(|p| !p.contains('\n')) {
                out.push_str(path);
                out.push('\n');
            }
        }
        out
    }

    /// `None` for an empty message: a connection that only checks we're still alive.
    fn decode(input: &str) -> Option<Self> {
        let mut lines = input.lines();
        let background = match lines.next()? {
            "background" => true,
            "open" => false,
            _ => return None,
        };
        let paths = lines.filter(|l| !l.is_empty()).map(PathBuf::from).collect();
        Some(Self { background, paths })
    }
}

/// Becoming the running instance: either we are it (and get its listener), or another
/// one took our launch and this process should exit.
pub(crate) enum Claim {
    Primary(Primary),
    Forwarded,
}

#[cfg(unix)]
pub(crate) struct Primary(Option<(std::os::unix::net::UnixListener, PathBuf)>);

#[cfg(not(unix))]
pub(crate) struct Primary;

/// Per-user socket, keyed to the config dir so a `TAILDROP_CONFIG_DIR` profile is its own
/// instance. The runtime dir keeps the path short (Unix socket paths are capped near 100 bytes).
fn socket_path() -> PathBuf {
    let config = taildrop_core::identity::default_config_dir();
    let custom = std::env::var_os("TAILDROP_CONFIG_DIR").is_some_and(|d| !d.is_empty());
    match std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()) {
        Some(runtime) if !custom => PathBuf::from(runtime).join("taildrop-app.sock"),
        _ => config.join("app.sock"),
    }
}

#[cfg(unix)]
pub(crate) fn claim(launch: &Launch) -> Claim {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};

    let path = socket_path();
    if std::env::var_os(taildrop_core::updater::RELAUNCH_ENV).is_some() {
        wait_for_previous_instance(&path);
    }
    if let Ok(mut stream) = UnixStream::connect(&path) {
        match stream.write_all(launch.encode().as_bytes()) {
            Ok(()) => return Claim::Forwarded,
            Err(err) => tracing::warn!("running Taildrop didn't take the launch: {err}"),
        }
    }

    // Nobody answered: any socket file left there is stale.
    let _ = std::fs::remove_file(&path);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match UnixListener::bind(&path) {
        Ok(listener) => {
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
            Claim::Primary(Primary(Some((listener, path))))
        }
        Err(err) => {
            // Run anyway rather than not at all; worst case is a second tray icon.
            tracing::warn!(
                "single-instance socket {} unavailable: {err}",
                path.display()
            );
            Claim::Primary(Primary(None))
        }
    }
}

/// After an in-app update the old process spawns us and then exits: wait for it to let go
/// of the socket instead of handing our launch back to it.
#[cfg(unix)]
fn wait_for_previous_instance(path: &std::path::Path) {
    use std::time::{Duration, Instant};

    let deadline = Instant::now() + Duration::from_secs(10);
    while std::os::unix::net::UnixStream::connect(path).is_ok() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(not(unix))]
pub(crate) fn claim(_launch: &Launch) -> Claim {
    Claim::Primary(Primary)
}

impl Primary {
    /// Serve later launches on a background thread, calling `on_launch` for each.
    #[cfg(unix)]
    pub fn serve(self, on_launch: impl Fn(Launch) + Send + 'static) {
        use std::io::Read;

        let Some((listener, _path)) = self.0 else {
            return;
        };
        let spawned = std::thread::Builder::new()
            .name("taildrop-single-instance".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    let Ok(stream) = stream else { continue };
                    let mut input = String::new();
                    if stream.take(64 * 1024).read_to_string(&mut input).is_ok()
                        && let Some(launch) = Launch::decode(&input)
                    {
                        on_launch(launch);
                    }
                }
            });
        if let Err(err) = spawned {
            tracing::warn!("couldn't serve later launches: {err}");
        }
    }

    #[cfg(not(unix))]
    pub fn serve(self, _on_launch: impl Fn(Launch) + Send + 'static) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_round_trips() {
        let launch = Launch {
            background: false,
            paths: vec![PathBuf::from("/a b/c.txt"), PathBuf::from("/d")],
        };
        assert_eq!(Launch::decode(&launch.encode()), Some(launch));
        let bg = Launch {
            background: true,
            paths: vec![],
        };
        assert_eq!(Launch::decode(&bg.encode()), Some(bg));
        assert_eq!(Launch::decode(""), None);
    }
}
