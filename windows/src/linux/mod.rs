//! Linux layer. Desktop mode runs dictation from a shortcut (`hlas --toggle`),
//! a tray icon and notifications; the CLI mode transcribes files.
//!
//! Who calls what across modules (keep these signatures stable):
//! - `app` (startup) calls `single_instance`, `overlay::start`, `tray::run`;
//! - `ui` calls `clipboard::set_text` for results that could not be pasted;
//! - `tray` and `single_instance` send `coordinator::Event::Toggle`/`Cancel`.

mod app;
pub mod autostart;
pub mod clipboard;
pub mod hotkey;
pub mod inject;
pub mod overlay;
pub mod platform;
pub mod shell;
pub mod single_instance;
pub mod tray;
pub mod ui;

pub fn main() -> i32 {
    app::main()
}
