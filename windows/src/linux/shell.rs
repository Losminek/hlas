//! Opening links and folders with the desktop's default handler (block 2C).

use std::process::{Command, Stdio};

/// Hands `target` (a URL or a path) to `xdg-open` and returns at once. No
/// shell is involved, so the target is one argument whatever it contains.
/// Failures go to the log.
pub fn open(target: &str) {
    // xdg-open reads a leading dash as an option.
    if target.is_empty() || target.starts_with('-') {
        log::warn!("refusing to open an empty or dash-prefixed target");
        return;
    }
    let child = Command::new("xdg-open")
        .arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    match child {
        // Reap it on a side thread so no zombie is left and the caller never waits.
        Ok(mut child) => {
            let _ = std::thread::Builder::new()
                .name("hlas-xdg-open".into())
                .spawn(move || match child.wait() {
                    Ok(status) if !status.success() => {
                        log::warn!("xdg-open failed: {status}")
                    }
                    Err(e) => log::warn!("xdg-open failed: {e}"),
                    _ => {}
                });
        }
        Err(e) => log::error!("xdg-open could not start: {e}"),
    }
}
