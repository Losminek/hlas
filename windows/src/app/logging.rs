//! The debug log, shared by both desktop apps: `debug.log` in the data folder
//! (`%LOCALAPPDATA%\Hlas` on Windows, `~/.local/share/Hlas` on Linux).
//! Never log transcript text or keys.

use crate::core::config::Config;

pub fn init() {
    use simplelog::{ConfigBuilder, LevelFilter, WriteLogger};
    let Ok(dir) = Config::dir() else { return };
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("debug.log");
    // Keep the log small: rotate once it passes 1 MB.
    if std::fs::metadata(&path)
        .map(|m| m.len() > 1_000_000)
        .unwrap_or(false)
    {
        let _ = std::fs::rename(&path, dir.join("debug.old.log"));
    }
    if let Ok(file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let config = ConfigBuilder::new().set_time_format_rfc3339().build();
        let _ = WriteLogger::init(LevelFilter::Info, config, file);
    }
}
