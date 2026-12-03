//! Dictation logic that does not touch the OS directly: the coordinator,
//! shared state, microphone capture (cpal), API key storage (keyring),
//! transcription engines, the update check and the command-line mode.
//!
//! Whatever it needs from the desktop (hotkey, paste, status pill, windows,
//! dialogs) it calls through `crate::platform`, which is `crate::win` on
//! Windows and `crate::linux` on Linux.

pub mod cli;
pub mod coordinator;
pub mod engine;
pub mod keystore;
pub mod logging;
pub mod mic;
pub mod state;
pub mod update;
