//! Desktop seam for the experimental headless Linux build.

pub use super::{hotkey, inject, overlay, ui};

/// Used by --version and the update check's Hlas-Linux/<version> User-Agent.
pub const NAME: &str = "Linux";
pub const INSTALL_ID_PREFIX: &str = "linux";

pub fn mic_allowed() -> bool {
    true
}

/// No interactive desktop dialogs in CLI mode. Never confirm an action.
pub fn message(text: &str, _confirm: bool) -> bool {
    eprintln!("{text}");
    false
}

pub use super::shell::open;
