//! Open a received file in the system's default app.
//!
//! Desktop hosts use Rune's `Tx::open_path`. Rune has no Android implementation, so on Android the
//! path is written to a signal file (`$TAILDROP_CONFIG_DIR/.open-file`) that `TaildropActivity`
//! watches; it turns the path into a content URI and starts an `ACTION_VIEW` chooser.

use std::path::Path;

use rune::Tx;

/// Whether the platform can show a file selected in a file manager.
pub const CAN_REVEAL: bool = !cfg!(target_os = "android");

#[cfg(not(target_os = "android"))]
pub fn open_received(tx: &mut Tx, path: &Path) -> Result<(), String> {
    tx.open_path(path).map_err(|err| err.to_string())
}

#[cfg(target_os = "android")]
pub fn open_received(_tx: &mut Tx, path: &Path) -> Result<(), String> {
    let dir = std::env::var_os("TAILDROP_CONFIG_DIR")
        .ok_or_else(|| "TAILDROP_CONFIG_DIR is not set".to_string())?;
    let path = path
        .to_str()
        .ok_or_else(|| "the file path is not valid UTF-8".to_string())?;
    std::fs::write(Path::new(&dir).join(".open-file"), path).map_err(|err| err.to_string())
}
