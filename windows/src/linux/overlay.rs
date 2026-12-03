//! Status in place of the Windows pill: tray icon state and notifications (block 2C).
//!
//! The tray icon is the primary indicator, because GNOME shows no notification
//! banners in Do Not Disturb or fullscreen. Notifications are a complement:
//! one handle per dictation, shown, updated in place (same id) and closed.
//!
//! Callers only push states into a channel; one `hlas-overlay` thread talks to
//! D-Bus. That keeps the coordinator free of D-Bus latency, and the blocking
//! D-Bus helpers (they run their own Tokio runtimes) never run inside someone
//! else's runtime.

use super::tray::{self, TrayStatus};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use notify_rust::{Hint, Notification, NotificationHandle, Urgency};
use once_cell::sync::OnceCell;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq)]
pub enum Pill {
    Hidden,
    Recording { smart: bool },
    Transcribing,
    Formatting,
    Downloading(u8),
    Cancelled,
    Message { text: String, error: bool },
}

/// Matches `packaging/linux/hlas.desktop`, so GNOME groups the notifications
/// under the app once it is installed.
pub(super) const DESKTOP_ENTRY: &str = "hlas";
pub(super) const NOTIFICATION_ICON: &str = "audio-input-microphone";

static TX: OnceCell<Sender<(Pill, Option<Duration>)>> = OnceCell::new();

/// Called once at startup, before the coordinator. Until then every call is a
/// no-op, so the CLI mode never touches D-Bus.
pub fn start() {
    let (tx, rx) = crossbeam_channel::unbounded();
    if TX.set(tx).is_err() {
        return;
    }
    std::thread::Builder::new()
        .name("hlas-overlay".into())
        .spawn(move || Overlay::default().run(rx))
        .expect("overlay thread");
}

pub fn show(pill: Pill) {
    send(pill, None);
}

/// Shows `pill`, then hides it after `duration` unless another state came in.
/// GNOME ignores the notification timeout, so the overlay thread closes it.
pub fn show_for(pill: Pill, duration: Duration) {
    send(pill, Some(duration));
}

pub fn hide() {
    send(Pill::Hidden, None);
}

/// The Windows pill draws a level meter; a notification cannot, and this is
/// called every 50 ms while recording.
pub fn set_level(_level: f32) {}

fn send(pill: Pill, duration: Option<Duration>) {
    if let Some(tx) = TX.get() {
        let _ = tx.send((pill, duration));
    }
}

/// What a pill means for the notification.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Notice {
    /// Close the dictation's notification, if one is open.
    Close,
    /// Show it or update it in place.
    Show {
        summary: String,
        body: String,
        critical: bool,
    },
}

/// The tray wording a dictation pill carries. Messages, Hidden and Cancelled
/// say nothing about the dictation: whether it still runs is the
/// coordinator's phase (`tray::status_for`).
pub(super) fn activity(pill: &Pill) -> Option<TrayStatus> {
    match pill {
        Pill::Recording { smart } => Some(TrayStatus::Recording { smart: *smart }),
        Pill::Transcribing => Some(TrayStatus::Busy("Transcribing".into())),
        Pill::Formatting => Some(TrayStatus::Busy("Making smart text".into())),
        Pill::Downloading(p) => Some(TrayStatus::Busy(format!("Downloading model {p}%"))),
        Pill::Hidden | Pill::Cancelled | Pill::Message { .. } => None,
    }
}

pub(super) fn notice(pill: &Pill) -> Notice {
    const CANCEL_HINT: &str = "Cancel from the Hlas tray menu or with hlas --cancel.";
    let show = |summary: &str, body: &str, critical: bool| Notice::Show {
        summary: summary.into(),
        body: body.into(),
        critical,
    };
    match pill {
        // A new dictation starts with a fresh notification; the tray icon
        // already says "recording".
        Pill::Recording { .. } | Pill::Hidden | Pill::Cancelled => Notice::Close,
        Pill::Transcribing => show("Transcribing", CANCEL_HINT, false),
        Pill::Formatting => show("Making smart text", CANCEL_HINT, false),
        Pill::Downloading(p) => show(&format!("Downloading model {p}%"), CANCEL_HINT, false),
        Pill::Message { text, error } => show("Hlas", text, *error),
    }
}

/// Every update re-shows the banner (GNOME treats it as new), so the
/// notification follows a download in 10 % steps. The tray shows every percent.
fn download_step(pill: &Pill) -> Option<u8> {
    match pill {
        Pill::Downloading(p) => Some(p / 10),
        _ => None,
    }
}

/// The notification server may interpret body markup (GNOME does).
pub(super) fn escape_markup(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(c),
        }
    }
    out
}

#[derive(Default)]
struct Overlay {
    current: Option<Pill>,
    handle: Option<NotificationHandle>,
}

impl Overlay {
    fn run(mut self, rx: Receiver<(Pill, Option<Duration>)>) {
        let mut hide_at: Option<Instant> = None;
        loop {
            let next = match hide_at {
                Some(at) => rx.recv_timeout(at.saturating_duration_since(Instant::now())),
                None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            match next {
                Ok((pill, duration)) => {
                    hide_at = duration.map(|d| Instant::now() + d);
                    self.apply(pill);
                }
                Err(RecvTimeoutError::Timeout) => {
                    hide_at = None;
                    self.apply(Pill::Hidden);
                }
                Err(RecvTimeoutError::Disconnected) => {
                    self.close();
                    return;
                }
            }
        }
    }

    fn apply(&mut self, pill: Pill) {
        if self.current.as_ref() == Some(&pill) {
            return;
        }
        let same_step = download_step(&pill).is_some()
            && self.current.as_ref().and_then(download_step) == download_step(&pill);
        if let Some(activity) = activity(&pill) {
            tray::set_activity(activity);
        }
        // The coordinator sets its phase before it sends the pill.
        tray::refresh();
        let notice = notice(&pill);
        self.current = Some(pill);
        match notice {
            Notice::Close => self.close(),
            Notice::Show { .. } if same_step && self.handle.is_some() => {}
            Notice::Show {
                summary,
                body,
                critical,
            } => self.notify(&summary, &body, critical),
        }
    }

    fn notify(&mut self, summary: &str, body: &str, critical: bool) {
        let mut n = Notification::new();
        n.appname("Hlas")
            .summary(summary)
            .body(&escape_markup(body))
            .icon(NOTIFICATION_ICON)
            .urgency(if critical {
                Urgency::Critical
            } else {
                Urgency::Normal
            })
            .hint(Hint::Transient(true))
            .hint(Hint::DesktopEntry(DESKTOP_ENTRY.into()));
        let replaced = self.handle.take().map(|old| old.id());
        let shown = match replaced {
            Some(id) => n.clone().id(id).show().or_else(|e| {
                // GNOME 46 drops a transient notification once its banner
                // hides (about 4 s) and then rejects the old id with
                // InvalidArgs "Invalid notification ID". Show a new one.
                log::debug!("replacing notification {id} failed, showing a new one: {e}");
                n.show()
            }),
            None => n.show(),
        };
        match shown {
            Ok(handle) => self.handle = Some(handle),
            Err(e) => log::warn!("notification failed: {e}"),
        }
    }

    fn close(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.close();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dictation_pills_carry_tray_wording() {
        assert_eq!(
            activity(&Pill::Recording { smart: true }),
            Some(TrayStatus::Recording { smart: true })
        );
        assert_eq!(
            activity(&Pill::Transcribing),
            Some(TrayStatus::Busy("Transcribing".into()))
        );
        assert_eq!(
            activity(&Pill::Downloading(42)),
            Some(TrayStatus::Busy("Downloading model 42%".into()))
        );
    }

    #[test]
    fn side_pills_leave_the_dictation_state_alone() {
        assert_eq!(activity(&Pill::Hidden), None);
        assert_eq!(activity(&Pill::Cancelled), None);
        let msg = Pill::Message {
            text: "x".into(),
            error: true,
        };
        assert_eq!(activity(&msg), None);
    }

    #[test]
    fn pill_maps_to_notice() {
        assert_eq!(notice(&Pill::Recording { smart: false }), Notice::Close);
        assert_eq!(notice(&Pill::Hidden), Notice::Close);
        assert_eq!(notice(&Pill::Cancelled), Notice::Close);
        assert!(matches!(
            notice(&Pill::Formatting),
            Notice::Show {
                critical: false,
                ..
            }
        ));
        let error = Pill::Message {
            text: "Microphone failed".into(),
            error: true,
        };
        assert_eq!(
            notice(&error),
            Notice::Show {
                summary: "Hlas".into(),
                body: "Microphone failed".into(),
                critical: true,
            }
        );
        let info = Pill::Message {
            text: "ok".into(),
            error: false,
        };
        assert!(matches!(
            notice(&info),
            Notice::Show {
                critical: false,
                ..
            }
        ));
    }

    #[test]
    fn download_updates_in_steps() {
        assert_eq!(download_step(&Pill::Downloading(3)), Some(0));
        assert_eq!(download_step(&Pill::Downloading(9)), Some(0));
        assert_eq!(download_step(&Pill::Downloading(10)), Some(1));
        assert_eq!(download_step(&Pill::Downloading(100)), Some(10));
        assert_eq!(download_step(&Pill::Transcribing), None);
    }

    #[test]
    fn markup_is_escaped() {
        assert_eq!(escape_markup("a <b> & c"), "a &lt;b&gt; &amp; c");
    }
}
