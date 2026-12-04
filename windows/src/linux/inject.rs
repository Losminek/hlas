//! Paste through RemoteDesktop on Wayland or XTest on X11. On X11 the paste
//! only goes to the window focused when recording started; Wayland cannot
//! identify the target window. Terminals needing Ctrl+Shift+V are unsupported.
//! Portal evdev Ctrl+V assumes V is at its QWERTY position (Dvorak sends Ctrl+K).
//! Clipboard images are not restored. Modifiers held by the user are not released.

mod portal;
mod token;
mod x11;

use super::clipboard;
use crossbeam_channel::{bounded, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const NORMAL_TIMEOUT: Duration = Duration::from_secs(5);
const CONSENT_TIMEOUT: Duration = Duration::from_secs(60);
const RESTORE_DELAY: Duration = Duration::from_secs(1);

#[derive(Debug, Clone)]
pub struct Target {
    backend: Backend,
    cancellation: Arc<Cancellation>,
}

/// Disconnecting the channel wakes every clone, including a waiting paste worker.
#[derive(Debug)]
struct Cancellation {
    sender: Mutex<Option<Sender<()>>>,
    signal: Receiver<()>,
}

impl Cancellation {
    fn new() -> Self {
        let (sender, signal) = bounded(0);
        Self {
            sender: Mutex::new(Some(sender)),
            signal,
        }
    }

    fn cancel(&self) {
        self.sender.lock().unwrap_or_else(|e| e.into_inner()).take();
    }

    fn check(&self) -> Result<(), Blocked> {
        match self.signal.try_recv() {
            Err(crossbeam_channel::TryRecvError::Empty) => Ok(()),
            _ => Err(Blocked::Cancelled),
        }
    }

    fn wait(
        &self,
        result: &Receiver<Result<(), Blocked>>,
        deadline: Instant,
        disconnected: Blocked,
    ) -> Result<(), Blocked> {
        crossbeam_channel::select_biased! {
            recv(result) -> result => result.unwrap_or(Err(disconnected)),
            recv(self.signal) -> _ => Err(Blocked::Cancelled),
            default(deadline.saturating_duration_since(Instant::now())) => Err(Blocked::TimedOut),
        }
    }
}

/// Waits for a paste already handed to its worker. The worker checks for a
/// cancel itself before the first key goes out and reports it then, so a
/// paste that did happen is never reported as cancelled. A worker that stopped
/// on the cancel without replying counts as cancelled. Bounded by deadline.
fn wait_accepted(
    result: &Receiver<Result<(), Blocked>>,
    deadline: Instant,
    cancelled: &Cancellation,
    disconnected: Blocked,
) -> Result<(), Blocked> {
    match result.recv_deadline(deadline) {
        Ok(result) => result,
        Err(crossbeam_channel::RecvTimeoutError::Timeout) => Err(Blocked::TimedOut),
        Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
            cancelled.check().and(Err(disconnected))
        }
    }
}

#[derive(Debug, Clone)]
enum Backend {
    Wayland(Arc<portal::Preparation>),
    /// The window focused when recording started, when X11 can tell it.
    X11(Option<u32>),
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionType {
    Wayland,
    X11,
    Unsupported,
}

fn session_type(kind: Option<&str>, wayland: Option<&str>, display: Option<&str>) -> SessionType {
    if kind == Some("x11") {
        SessionType::X11
    } else if kind == Some("wayland") || wayland.is_some_and(|s| !s.is_empty()) {
        SessionType::Wayland
    } else if display.is_some_and(|s| !s.is_empty()) {
        SessionType::X11
    } else {
        SessionType::Unsupported
    }
}

impl Target {
    pub fn capture() -> Option<Self> {
        let cancellation = Arc::new(Cancellation::new());
        let backend = match session_type(
            std::env::var("XDG_SESSION_TYPE").ok().as_deref(),
            std::env::var("WAYLAND_DISPLAY").ok().as_deref(),
            std::env::var("DISPLAY").ok().as_deref(),
        ) {
            SessionType::Wayland => {
                Backend::Wayland(Arc::new(portal::Preparation::start(cancellation.clone())))
            }
            SessionType::X11 => Backend::X11(x11::active_window()),
            SessionType::Unsupported => Backend::Unsupported,
        };
        Some(Self {
            backend,
            cancellation,
        })
    }

    pub fn cancel(&self) {
        self.cancellation.cancel();
        if let Backend::Wayland(preparation) = &self.backend {
            preparation.cancel();
        }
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
    WindowChanged,
    Cancelled,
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
            Self::WindowChanged => "You switched windows. Your text is ready to copy.",
            Self::Cancelled => "Dictation cancelled.",
        }
    }
}

pub fn insert(text: &str, target: Option<&Target>) -> Result<(), Blocked> {
    let backend = target.map(|t| &t.backend);
    let preparation = match backend {
        Some(Backend::Wayland(preparation)) => Some(preparation),
        _ => None,
    };
    let deadline = preparation.map_or(Instant::now() + NORMAL_TIMEOUT, |p| {
        // Consent runs during recording. Reserve clipboard and paste time after
        // its remaining budget, including an Allow at the end of the dialog.
        p.deadline().max(Instant::now()) + clipboard::TIMEOUT + NORMAL_TIMEOUT
    });
    let result = (|| {
        let cancellation = &target.ok_or(Blocked::Unsupported)?.cancellation;
        cancellation.check()?;
        let ready = match backend {
            Some(Backend::Wayland(p)) => p.wait(),
            Some(Backend::X11(_)) => Ok(()),
            _ => Err(Blocked::Unsupported),
        };
        cancellation.check()?;
        let snapshot = clipboard::replace(text, deadline.min(Instant::now() + clipboard::TIMEOUT))
            .map_err(|_| Blocked::Clipboard)?;
        // Even a refused/unavailable portal leaves the result ready for manual paste.
        ready?;
        cancellation.check()?;
        let paste_deadline = deadline.min(Instant::now() + NORMAL_TIMEOUT);
        paste_and_restore(
            snapshot,
            paste_deadline,
            || match backend {
                Some(Backend::Wayland(p)) => p.paste(paste_deadline),
                Some(Backend::X11(started_in)) => {
                    // Like the Windows target check: never paste into a window the
                    // user switched to while Hlas was transcribing. Wayland gives
                    // apps no way to tell, so this guard is X11 only.
                    if !same_window(*started_in, x11::active_window()) {
                        return Err(Blocked::WindowChanged);
                    }
                    x11::paste(paste_deadline, cancellation.clone())
                }
                _ => Err(Blocked::Unsupported),
            },
            |snapshot, deadline| {
                if clipboard::restore(snapshot, deadline).is_err() {
                    log::warn!("clipboard restore failed or timed out");
                }
            },
        )
    })();
    if let Some(preparation) = preparation {
        preparation.cancel();
    }
    result
}

fn paste_and_restore<S: Send + 'static>(
    snapshot: S,
    deadline: Instant,
    paste: impl FnOnce() -> Result<(), Blocked>,
    restore: impl FnOnce(S, Instant) + Send + 'static,
) -> Result<(), Blocked> {
    if let Err(reason) = paste() {
        log::debug!("clipboard restore skipped: automatic paste failed");
        return Err(reason);
    }
    restore_later(deadline, move || restore(snapshot, deadline));
    Ok(())
}

fn restore_later(deadline: Instant, restore: impl FnOnce() + Send + 'static) {
    if deadline.saturating_duration_since(Instant::now()) <= RESTORE_DELAY {
        log::debug!("clipboard restore skipped: insufficient time for restore delay");
        return;
    }
    if std::thread::Builder::new()
        .name("hlas-clipboard-restore".into())
        .spawn(move || {
            std::thread::sleep(RESTORE_DELAY);
            if Instant::now() < deadline {
                restore();
            } else {
                log::debug!("clipboard restore skipped: deadline expired during restore delay");
            }
        })
        .is_err()
    {
        log::warn!("could not start clipboard restore worker");
    }
}

pub fn shift_held() -> bool {
    false
}

/// A window recorded at the start must still have the focus. If none could be
/// recorded there is nothing to compare, as on X11 without a window manager.
fn same_window(started_in: Option<u32>, now: Option<u32>) -> bool {
    match started_in {
        Some(window) => now == Some(window),
        None => true,
    }
}

fn key_sequence(ctrl: u8, v: u8) -> [(u8, bool); 4] {
    [(ctrl, true), (v, true), (v, false), (ctrl, false)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_session_type_overrides_stale_displays() {
        assert_eq!(
            session_type(Some("wayland"), None, Some(":0")),
            SessionType::Wayland
        );
        assert_eq!(
            session_type(Some("x11"), Some("wayland-0"), Some(":0")),
            SessionType::X11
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
            SessionType::X11
        );
        assert_eq!(
            session_type(Some("tty"), Some("wayland-0"), Some(":0")),
            SessionType::Wayland
        );
        for kind in ["unspecified", "unknown", ""] {
            assert_eq!(
                session_type(Some(kind), Some("wayland-0"), None),
                SessionType::Wayland
            );
            assert_eq!(session_type(Some(kind), None, Some(":0")), SessionType::X11);
            assert_eq!(
                session_type(Some(kind), None, None),
                SessionType::Unsupported
            );
        }
        assert_eq!(
            session_type(Some("tty"), None, None),
            SessionType::Unsupported
        );
        assert_eq!(
            session_type(None, Some(""), Some("")),
            SessionType::Unsupported
        );
    }

    #[test]
    fn a_handed_off_paste_reports_its_own_result_even_after_cancel() {
        let soon = || Instant::now() + Duration::from_secs(1);
        let cancelled = Cancellation::new();
        cancelled.cancel();
        let (reply, result) = crossbeam_channel::bounded(1);
        reply.send(Ok(())).unwrap();
        assert_eq!(
            wait_accepted(&result, soon(), &cancelled, Blocked::X11Unavailable),
            Ok(())
        );
        // The worker stopped on the cancel before any key and dropped the reply.
        drop(reply);
        assert_eq!(
            wait_accepted(&result, soon(), &cancelled, Blocked::X11Unavailable),
            Err(Blocked::Cancelled)
        );

        let running = Cancellation::new();
        let (reply, result) = crossbeam_channel::bounded::<Result<(), Blocked>>(1);
        let late = Instant::now() + Duration::from_millis(20);
        assert_eq!(
            wait_accepted(&result, late, &running, Blocked::X11Unavailable),
            Err(Blocked::TimedOut)
        );
        drop(reply);
        assert_eq!(
            wait_accepted(&result, soon(), &running, Blocked::X11Unavailable),
            Err(Blocked::X11Unavailable)
        );
    }

    #[test]
    fn x11_paste_needs_the_window_recording_started_in() {
        assert!(same_window(Some(7), Some(7)));
        assert!(!same_window(Some(7), Some(8)));
        assert!(!same_window(Some(7), None));
        assert!(same_window(None, Some(8)));
    }

    #[test]
    fn evdev_paste_sequence_releases_both_keys() {
        assert_eq!(
            key_sequence(29, 47),
            [(29, true), (47, true), (47, false), (29, false)]
        );
    }

    #[test]
    fn successful_paste_stays_successful_when_restore_has_no_time_left() {
        for remaining in [Duration::ZERO, RESTORE_DELAY / 2] {
            assert_eq!(
                paste_and_restore(
                    (),
                    Instant::now() + remaining,
                    || Ok(()),
                    |(), _| { panic!("restore without enough time must be skipped") }
                ),
                Ok(())
            );
        }
    }

    #[test]
    fn clipboard_restore_waits_a_second_without_delaying_success() {
        let (tx, rx) = bounded(1);
        let start = Instant::now();
        assert_eq!(
            paste_and_restore(
                "snapshot",
                start + NORMAL_TIMEOUT,
                || Ok(()),
                move |saved, _| tx.send((saved, Instant::now())).unwrap(),
            ),
            Ok(())
        );
        assert!(start.elapsed() < RESTORE_DELAY);
        let (saved, restored) = rx.recv_timeout(NORMAL_TIMEOUT).unwrap();
        assert_eq!(saved, "snapshot");
        assert!(restored.duration_since(start) >= Duration::from_secs(1));
    }

    #[test]
    fn failed_paste_does_not_restore() {
        assert_eq!(
            paste_and_restore(
                (),
                Instant::now() + NORMAL_TIMEOUT,
                || Err(Blocked::TimedOut),
                |(), _| { panic!("failed paste must leave the text available") }
            ),
            Err(Blocked::TimedOut)
        );
    }

    #[test]
    fn cancellation_wakes_waiters_and_is_shared_by_target_clones() {
        let target = Target {
            backend: Backend::X11(Some(7)),
            cancellation: Arc::new(Cancellation::new()),
        };
        let worker_target = target.clone();
        let (_tx, rx) = bounded(1);
        let worker = std::thread::spawn(move || {
            worker_target.cancellation.wait(
                &rx,
                Instant::now() + CONSENT_TIMEOUT,
                Blocked::X11Unavailable,
            )
        });
        target.cancel();
        assert_eq!(worker.join().unwrap(), Err(Blocked::Cancelled));
        // A cancelled insert must return before accessing any clipboard or X11 API.
        assert_eq!(insert("unused", Some(&target)), Err(Blocked::Cancelled));
    }
}
