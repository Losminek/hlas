//! Paste through RemoteDesktop on Wayland or XTest on X11. Wayland cannot
//! identify the target window; terminals needing Ctrl+Shift+V are unsupported.

mod portal;
mod token;
mod x11;

use super::clipboard;
use std::sync::Arc;
use std::time::{Duration, Instant};

const NORMAL_TIMEOUT: Duration = Duration::from_secs(5);
const CONSENT_TIMEOUT: Duration = Duration::from_secs(60);
const RESTORE_DELAY: Duration = Duration::from_millis(400);

#[derive(Debug, Clone)]
pub struct Target {
    backend: Backend,
}

#[derive(Debug, Clone)]
enum Backend {
    Wayland(Arc<portal::Preparation>),
    X11,
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionType {
    Wayland,
    X11,
    Unsupported,
}

fn session_type(kind: Option<&str>, wayland: Option<&str>, display: Option<&str>) -> SessionType {
    if kind == Some("wayland") || wayland.is_some_and(|s| !s.is_empty()) {
        SessionType::Wayland
    } else if kind == Some("x11")
        || (kind.is_none_or(str::is_empty) && display.is_some_and(|s| !s.is_empty()))
    {
        SessionType::X11
    } else {
        SessionType::Unsupported
    }
}

impl Target {
    pub fn capture() -> Option<Self> {
        let backend = match session_type(
            std::env::var("XDG_SESSION_TYPE").ok().as_deref(),
            std::env::var("WAYLAND_DISPLAY").ok().as_deref(),
            std::env::var("DISPLAY").ok().as_deref(),
        ) {
            SessionType::Wayland => Backend::Wayland(Arc::new(portal::Preparation::start())),
            SessionType::X11 => Backend::X11,
            SessionType::Unsupported => Backend::Unsupported,
        };
        Some(Self { backend })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Blocked {
    PortalDenied,
    PortalUnavailable,
    Clipboard,
    Unsupported,
    TimedOut,
    X11Unavailable,
}

impl Blocked {
    pub fn message(self) -> &'static str {
        match self {
            Self::PortalDenied => "Remote Desktop permission was denied or cancelled. Your text is ready to copy.",
            Self::PortalUnavailable => "The Remote Desktop portal is unavailable or the session was closed. Your text is ready to copy.",
            Self::Clipboard => "Could not access the clipboard. Your text is ready to copy.",
            Self::Unsupported => "This desktop session does not support automatic pasting. Your text is ready to copy.",
            Self::TimedOut => "Automatic pasting timed out. Your text is ready to copy.",
            Self::X11Unavailable => "X11 keyboard injection is unavailable. Your text is ready to copy.",
        }
    }
}

pub fn insert(text: &str, target: Option<&Target>) -> Result<(), Blocked> {
    let backend = target.map(|t| &t.backend);
    let preparation = match backend {
        Some(Backend::Wayland(preparation)) => Some(preparation),
        _ => None,
    };
    let budget = preparation.map_or(NORMAL_TIMEOUT, |p| p.budget());
    let deadline = Instant::now() + budget;
    let result = (|| {
        let ready = match backend {
            Some(Backend::Wayland(p)) => p.wait(deadline - clipboard::TIMEOUT),
            Some(Backend::X11) => Ok(()),
            _ => Err(Blocked::Unsupported),
        };
        let snapshot = clipboard::replace(text, deadline.min(Instant::now() + clipboard::TIMEOUT))
            .map_err(|_| Blocked::Clipboard)?;
        // Even a refused/unavailable portal leaves the result ready for manual paste.
        ready?;
        let paste_deadline = deadline.min(Instant::now() + NORMAL_TIMEOUT);
        match backend {
            Some(Backend::Wayland(p)) => p.paste(paste_deadline)?,
            Some(Backend::X11) => x11::paste(paste_deadline)?,
            _ => return Err(Blocked::Unsupported),
        }
        if paste_deadline.saturating_duration_since(Instant::now()) < RESTORE_DELAY {
            return Err(Blocked::TimedOut);
        }
        std::thread::sleep(RESTORE_DELAY);
        clipboard::restore(
            snapshot,
            paste_deadline.min(Instant::now() + clipboard::TIMEOUT),
        )
        .map_err(|_| Blocked::Clipboard)
    })();
    if let Some(preparation) = preparation {
        preparation.cancel();
    }
    result
}

pub fn shift_held() -> bool {
    false
}

fn key_sequence(ctrl: u8, v: u8) -> [(u8, bool); 4] {
    [(ctrl, true), (v, true), (v, false), (ctrl, false)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_wayland_before_xwayland() {
        assert_eq!(
            session_type(Some("wayland"), None, Some(":0")),
            SessionType::Wayland
        );
        assert_eq!(
            session_type(Some("x11"), Some("wayland-0"), Some(":0")),
            SessionType::Wayland
        );
        assert_eq!(
            session_type(None, Some("wayland-0"), None),
            SessionType::Wayland
        );
    }

    #[test]
    fn detects_x11_and_unsupported_sessions() {
        assert_eq!(
            session_type(Some("x11"), None, Some(":0")),
            SessionType::X11
        );
        assert_eq!(session_type(None, None, Some(":0")), SessionType::X11);
        assert_eq!(
            session_type(Some("tty"), None, Some(":0")),
            SessionType::Unsupported
        );
        assert_eq!(
            session_type(None, Some(""), Some("")),
            SessionType::Unsupported
        );
    }

    #[test]
    fn evdev_paste_sequence_releases_both_keys() {
        assert_eq!(
            key_sequence(29, 47),
            [(29, true), (47, true), (47, false), (29, false)]
        );
    }
}
