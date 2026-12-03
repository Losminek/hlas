//! One clipboard owner for the lifetime of the app. In particular, dropping an
//! arboard instance on Wayland would stop serving its selection.

use anyhow::{anyhow, bail, Result};
use crossbeam_channel::{bounded, Sender};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

type Job = Box<dyn FnOnce(&mut Owner) + Send>;
static OWNER: OnceLock<Result<Sender<Job>, ()>> = OnceLock::new();
pub(super) const TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Default)]
struct Owner {
    clipboard: Option<arboard::Clipboard>,
    generation: u64,
}

// Deliberately no Debug: neither the old clipboard nor the transcript is loggable.
pub(super) struct Snapshot {
    previous: Option<String>,
    inserted: String,
    generation: u64,
}

impl Owner {
    fn clipboard(&mut self) -> Result<&mut arboard::Clipboard> {
        if self.clipboard.is_none() {
            self.clipboard =
                Some(arboard::Clipboard::new().map_err(|_| anyhow!("Clipboard is unavailable"))?);
        }
        Ok(self.clipboard.as_mut().expect("clipboard initialized"))
    }
}

fn request<T: Send + 'static>(
    deadline: Instant,
    action: impl FnOnce(&mut Owner) -> Result<T> + Send + 'static,
) -> Result<T> {
    let sender = OWNER
        .get_or_init(|| {
            let (tx, rx) = bounded::<Job>(8);
            std::thread::Builder::new()
                .name("hlas-clipboard".into())
                .spawn(move || {
                    let mut owner = Owner::default();
                    for job in rx {
                        job(&mut owner);
                    }
                })
                .map_err(|_| ())?;
            Ok(tx)
        })
        .as_ref()
        .map_err(|_| anyhow!("Clipboard worker is unavailable"))?;
    let (tx, rx) = bounded(1);
    sender
        .send_deadline(
            Box::new(move |owner| {
                let result = check_deadline(deadline).and_then(|()| action(owner));
                let _ = tx.send(result);
            }),
            deadline,
        )
        .map_err(|_| anyhow!("Clipboard worker timed out"))?;
    rx.recv_deadline(deadline)
        .map_err(|_| anyhow!("Clipboard worker timed out"))?
}

fn check_deadline(deadline: Instant) -> Result<()> {
    if Instant::now() >= deadline {
        bail!("Clipboard operation timed out");
    }
    Ok(())
}

/// Puts `text` on the clipboard and keeps it there after this call returns.
pub fn set_text(text: &str) -> Result<()> {
    let text = text.to_owned();
    let deadline = Instant::now() + TIMEOUT;
    request(deadline, move |owner| {
        let clipboard = owner.clipboard()?;
        check_deadline(deadline)?;
        clipboard
            .set_text(text)
            .map_err(|_| anyhow!("Could not write to the clipboard"))?;
        owner.generation = owner.generation.wrapping_add(1);
        Ok(())
    })
}

pub(super) fn replace(text: &str, deadline: Instant) -> Result<Snapshot> {
    let inserted = text.to_owned();
    request(deadline, move |owner| {
        let clipboard = owner.clipboard()?;
        let previous = match clipboard.get_text() {
            Ok(text) => Some(text),
            // MVP preserves text only; do not treat an image/empty selection as an error.
            Err(arboard::Error::ContentNotAvailable) => None,
            Err(_) => bail!("Could not read the clipboard"),
        };
        // Reading another application's selection may have exhausted the deadline.
        check_deadline(deadline)?;
        clipboard
            .set_text(inserted.clone())
            .map_err(|_| anyhow!("Could not write to the clipboard"))?;
        owner.generation = owner.generation.wrapping_add(1);
        Ok(Snapshot {
            previous,
            inserted,
            generation: owner.generation,
        })
    })
}

fn should_restore(snapshot: &Snapshot, generation: u64, current: &str) -> bool {
    snapshot.previous.is_some() && snapshot.generation == generation && snapshot.inserted == current
}

pub(super) fn restore(snapshot: Snapshot, deadline: Instant) -> Result<()> {
    request(deadline, move |owner| {
        if snapshot.previous.is_none() || snapshot.generation != owner.generation {
            return Ok(());
        }
        let current = match owner.clipboard()?.get_text() {
            Ok(text) => text,
            Err(arboard::Error::ContentNotAvailable) => return Ok(()),
            Err(_) => bail!("Could not check the clipboard before restoring it"),
        };
        if should_restore(&snapshot, owner.generation, &current) {
            check_deadline(deadline)?;
            owner
                .clipboard()?
                .set_text(snapshot.previous.expect("previous text checked"))
                .map_err(|_| anyhow!("Could not restore the clipboard"))?;
            owner.generation = owner.generation.wrapping_add(1);
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restores_only_our_unchanged_text() {
        let snapshot = Snapshot {
            previous: Some("previous".into()),
            inserted: "dictated".into(),
            generation: 1,
        };
        assert!(should_restore(&snapshot, 1, "dictated"));
        assert!(!should_restore(&snapshot, 1, "user copied something"));
        assert!(!should_restore(&snapshot, 2, "dictated"));
    }

    #[test]
    fn no_text_snapshot_is_not_restored() {
        let snapshot = Snapshot {
            previous: None,
            inserted: "dictated".into(),
            generation: 1,
        };
        assert!(!should_restore(&snapshot, 1, "dictated"));
    }

    #[test]
    fn expired_clipboard_job_is_rejected() {
        assert!(check_deadline(Instant::now() - Duration::from_millis(1)).is_err());
    }
}
