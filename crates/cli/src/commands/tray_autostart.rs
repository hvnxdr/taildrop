//! Login autostart for the Taildrop tray icon (`taildrop-app --background`), installed next
//! to the background service. With the service installed, the app is only a front end: it
//! drives the daemon over its control socket and never binds the Taildrop port itself.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result};
use serde_json::{Value, json};

use super::app::locate_app_binary;

#[cfg(target_os = "macos")]
const MACOS_TRAY_LABEL: &str = "dev.hvnxdr.taildrop.tray";

/// Where the tray's login autostart entry lives.
pub fn autostart_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)?;
    #[cfg(target_os = "macos")]
    {
        Some(home.join(format!("Library/LaunchAgents/{MACOS_TRAY_LABEL}.plist")))
    }
    #[cfg(not(target_os = "macos"))]
    {
        Some(home.join(".config/autostart/taildrop-tray.desktop"))
    }
}

/// What installing the tray did, for the `service install` report.
pub struct TrayOutcome {
    pub enabled: bool,
    pub path: Option<PathBuf>,
    pub app: Option<PathBuf>,
    pub launched: bool,
    pub note: Option<String>,
}

impl TrayOutcome {
    fn skipped(note: impl Into<String>) -> Self {
        Self {
            enabled: false,
            path: None,
            app: None,
            launched: false,
            note: Some(note.into()),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "path": self.path.as_ref().map(|p| p.display().to_string()),
            "app": self.app.as_ref().map(|p| p.display().to_string()),
            "launched": self.launched,
            "note": self.note,
        })
    }

    pub fn summary(&self) -> String {
        match (&self.path, self.launched, &self.note) {
            (Some(path), true, _) => format!("enabled ({}), started", path.display()),
            (Some(path), false, Some(note)) => format!("enabled ({}); {note}", path.display()),
            (Some(path), false, None) => format!("enabled ({})", path.display()),
            (None, _, Some(note)) => format!("skipped: {note}"),
            (None, _, None) => "skipped".to_string(),
        }
    }
}

/// Install the tray autostart entry and, when no app is running yet, start the tray now.
pub fn install(dry_run: bool, disabled: bool) -> Result<TrayOutcome> {
    if disabled {
        return Ok(TrayOutcome::skipped("--no-tray"));
    }
    let Some(app) = locate_app_binary() else {
        return Ok(TrayOutcome::skipped(
            "`taildrop-app` not found next to `taildrop` or on PATH",
        ));
    };
    let Some(path) = autostart_path() else {
        return Ok(TrayOutcome::skipped("HOME is not set"));
    };
    let content = render(&app);
    let mut outcome = TrayOutcome {
        enabled: true,
        path: Some(path.clone()),
        app: Some(app.clone()),
        launched: false,
        note: None,
    };
    if dry_run {
        return Ok(outcome);
    }

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    fs::write(&path, content).with_context(|| format!("failed to write {}", path.display()))?;

    match app_running() {
        Some(true) => {
            outcome.note = Some(
                "Taildrop is already open; restart it to switch it to the service".to_string(),
            );
        }
        Some(false) => match launch_now(&app, &path) {
            Ok(true) => outcome.launched = true,
            Ok(false) => {
                outcome.note = Some("no graphical session; it starts at next login".to_string())
            }
            Err(err) => outcome.note = Some(format!("couldn't start it now: {err:#}")),
        },
        None => outcome.note = Some("it starts at next login".to_string()),
    }
    Ok(outcome)
}

/// After an update: start the tray again if its autostart entry is installed and no app is
/// running, so updating doesn't leave the service without its icon. Returns whether it started.
pub fn start_if_enabled() -> Result<bool> {
    let Some(path) = autostart_path().filter(|path| path.exists()) else {
        return Ok(false);
    };
    let Some(app) = locate_app_binary() else {
        return Ok(false);
    };
    if app_running() != Some(false) {
        return Ok(false);
    }
    launch_now(&app, &path)
}

/// Remove the tray autostart entry. Returns whether one was there.
pub fn uninstall(dry_run: bool) -> Result<bool> {
    let Some(path) = autostart_path() else {
        return Ok(false);
    };
    if !path.exists() {
        return Ok(false);
    }
    if dry_run {
        return Ok(true);
    }
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("launchctl")
            .arg("unload")
            .arg("-w")
            .arg(&path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    fs::remove_file(&path).with_context(|| format!("failed to remove {}", path.display()))?;
    Ok(true)
}

/// Whether a `taildrop-app` process is running; `None` when that can't be told.
fn app_running() -> Option<bool> {
    let status = Command::new("pgrep")
        .args(["-x", "taildrop-app"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .ok()?;
    match status.code() {
        Some(0) => Some(true),
        Some(1) => Some(false),
        _ => None,
    }
}

#[cfg(target_os = "macos")]
fn launch_now(_app: &Path, plist: &Path) -> Result<bool> {
    let status = Command::new("launchctl")
        .arg("load")
        .arg("-w")
        .arg(plist)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("failed to run launchctl")?;
    anyhow::ensure!(status.success(), "`launchctl load` failed: {status}");
    Ok(true)
}

#[cfg(not(target_os = "macos"))]
fn launch_now(app: &Path, _entry: &Path) -> Result<bool> {
    let graphical = ["DISPLAY", "WAYLAND_DISPLAY"]
        .iter()
        .any(|var| std::env::var_os(var).is_some_and(|v| !v.is_empty()));
    if !graphical {
        return Ok(false);
    }
    let mut command = Command::new(app);
    command
        .arg("--background")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command
        .spawn()
        .with_context(|| format!("failed to launch {}", app.display()))?;
    Ok(true)
}

#[cfg(target_os = "macos")]
fn render(app: &Path) -> String {
    let app = xml_escape(&app.display().to_string());
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">
<plist version=\"1.0\">
<dict>
    <key>Label</key>
    <string>{MACOS_TRAY_LABEL}</string>

    <key>ProgramArguments</key>
    <array>
        <string>{app}</string>
        <string>--background</string>
    </array>

    <key>RunAtLoad</key>
    <true/>

    <key>LimitLoadToSessionType</key>
    <string>Aqua</string>

    <key>ProcessType</key>
    <string>Interactive</string>
</dict>
</plist>
"
    )
}

#[cfg(target_os = "macos")]
fn xml_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(not(target_os = "macos"))]
fn render(app: &Path) -> String {
    format!(
        "[Desktop Entry]\n\
Type=Application\n\
Name=Taildrop\n\
Comment=Taildrop tray icon for the background service\n\
Exec={} --background\n\
Icon=taildrop\n\
Terminal=false\n\
NoDisplay=true\n\
X-GNOME-Autostart-enabled=true\n",
        desktop_exec_quote(&app.display().to_string())
    )
}

/// Quote one argument for a desktop entry's `Exec` key (Desktop Entry Specification).
#[cfg(not(target_os = "macos"))]
fn desktop_exec_quote(arg: &str) -> String {
    let arg = arg.replace('%', "%%");
    let needs_quotes = arg.is_empty()
        || arg.chars().any(|c| {
            c.is_whitespace()
                || matches!(
                    c,
                    '"' | '\''
                        | '\\'
                        | '>'
                        | '<'
                        | '~'
                        | '|'
                        | '&'
                        | ';'
                        | '$'
                        | '*'
                        | '?'
                        | '#'
                        | '('
                        | ')'
                        | '`'
                )
        });
    if !needs_quotes {
        return arg;
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    for c in arg.chars() {
        if matches!(c, '"' | '`' | '$' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    // The desktop entry format itself unescapes backslashes once more in string values.
    out.replace('\\', "\\\\")
}

#[cfg(all(test, not(target_os = "macos")))]
mod tests {
    use super::*;

    #[test]
    fn desktop_entry_runs_the_app_in_the_background() {
        let entry = render(Path::new("/usr/bin/taildrop-app"));
        assert!(entry.contains("Exec=/usr/bin/taildrop-app --background\n"));
        assert!(entry.starts_with("[Desktop Entry]\n"));
    }

    #[test]
    fn desktop_exec_quotes_spaces_and_escapes_specials() {
        assert_eq!(desktop_exec_quote("/opt/a b/app"), "\"/opt/a b/app\"");
        assert_eq!(desktop_exec_quote("/opt/50%/app"), "/opt/50%%/app");
        assert_eq!(desktop_exec_quote("/opt/$x/app"), "\"/opt/\\\\$x/app\"");
    }
}
