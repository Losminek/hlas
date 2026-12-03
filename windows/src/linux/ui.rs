//! Results that could not be pasted (block 2C): clipboard + notification.
//!
//! Windows opens a result window; Linux has no windows yet, so the text goes
//! to the clipboard and a notification says so. The text itself is never
//! logged.

use super::overlay::{escape_markup, DESKTOP_ENTRY, NOTIFICATION_ICON};
use notify_rust::{Notification, Urgency};

pub enum Command {
    ShowResult {
        text: String,
        original: String,
        message: String,
    },
}

/// How much of the text a notification shows when the clipboard failed.
const PREVIEW_CHARS: usize = 200;

/// Returns at once; the clipboard and D-Bus work runs on a short-lived thread,
/// so the coordinator never waits for them.
pub fn send(command: Command) {
    let Command::ShowResult { text, message, .. } = command;
    let spawned = std::thread::Builder::new()
        .name("hlas-result".into())
        .spawn(move || show_result(&text, &message));
    if let Err(e) = spawned {
        log::error!("result thread failed: {e}");
    }
}

fn show_result(text: &str, message: &str) {
    let body = match super::clipboard::set_text(text) {
        Ok(()) => copied_body(message),
        Err(e) => {
            log::warn!("result not copied to the clipboard: {e}");
            let history = crate::app::state::config().history_enabled;
            fallback_body(message, text, history)
        }
    };
    let shown = Notification::new()
        .appname("Hlas")
        .summary("Hlas")
        .body(&escape_markup(&body))
        .icon(NOTIFICATION_ICON)
        .urgency(Urgency::Normal)
        .hint(notify_rust::Hint::DesktopEntry(DESKTOP_ENTRY.into()))
        .show();
    if let Err(e) = shown {
        log::warn!("result notification failed: {e}");
    }
}

/// "Smart text is ready" + "." when the message has no closing punctuation.
fn sentence(message: &str) -> String {
    let message = message.trim();
    if message.is_empty() || message.ends_with(['.', '!', '?']) {
        message.to_string()
    } else {
        format!("{message}.")
    }
}

fn copied_body(message: &str) -> String {
    format!("{} Text copied to clipboard.", sentence(message))
        .trim_start()
        .to_string()
}

fn fallback_body(message: &str, text: &str, history: bool) -> String {
    let mut preview: String = text.chars().take(PREVIEW_CHARS).collect();
    if text.chars().count() > PREVIEW_CHARS {
        preview.push_str("...");
    }
    let where_full = if history {
        "The full text is in History (history.json in the data folder, see the tray menu)."
    } else {
        "History is off, so this is the only copy."
    };
    format!(
        "{} Could not copy to the clipboard.\n\n{preview}\n\n{where_full}",
        sentence(message)
    )
    .trim_start()
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copied_body_reads_as_sentences() {
        assert_eq!(
            copied_body("Smart text is ready"),
            "Smart text is ready. Text copied to clipboard."
        );
        assert_eq!(
            copied_body("Review before copying."),
            "Review before copying. Text copied to clipboard."
        );
        assert_eq!(copied_body(""), "Text copied to clipboard.");
    }

    #[test]
    fn fallback_shows_at_most_200_chars() {
        let text = "a".repeat(250);
        let body = fallback_body("Done", &text, true);
        assert!(body.contains(&format!("{}...", "a".repeat(200))));
        assert!(!body.contains(&"a".repeat(201)));
        assert!(body.contains("History"));

        let short = fallback_body("Done", "hello", false);
        assert!(short.contains("\n\nhello\n\n"));
        assert!(short.contains("History is off"));
    }

    #[test]
    fn fallback_counts_characters_not_bytes() {
        let text = "č".repeat(300);
        let body = fallback_body("", &text, true);
        assert!(body.contains(&"č".repeat(200)));
        assert!(!body.contains(&"č".repeat(201)));
    }
}
