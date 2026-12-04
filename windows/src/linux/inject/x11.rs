use super::{key_sequence, Blocked, Cancellation};
use crossbeam_channel::{bounded, Sender};
use std::sync::{Arc, OnceLock};
use std::time::Instant;
use x11rb::connection::Connection;
use x11rb::protocol::{xproto, xtest};

const CONTROL_L: u32 = 0xffe3;
const V: u32 = 0x76;
type Job = (Instant, Arc<Cancellation>, Sender<Result<(), Blocked>>);
static WORKER: OnceLock<Result<Sender<Job>, ()>> = OnceLock::new();

fn keycode(min: u8, per_keycode: u8, mapping: &[u32], keysym: u32) -> Option<u8> {
    if per_keycode == 0 {
        return None;
    }
    mapping
        .chunks(usize::from(per_keycode))
        .position(|symbols| symbols.contains(&keysym))
        .and_then(|offset| u8::try_from(usize::from(min) + offset).ok())
}

pub(super) fn paste(deadline: Instant, cancelled: Arc<Cancellation>) -> Result<(), Blocked> {
    cancelled.check()?;
    let (tx, rx) = bounded(1);
    let worker = WORKER
        .get_or_init(|| {
            let (tx, rx) = bounded::<Job>(1);
            std::thread::Builder::new()
                .name("hlas-x11-paste".into())
                .spawn(move || {
                    for (deadline, cancelled, reply) in rx {
                        let result = cancelled.check().and_then(|()| {
                            if Instant::now() >= deadline {
                                Err(Blocked::TimedOut)
                            } else {
                                send(deadline, &cancelled).map_err(|_| {
                                    cancelled.check().err().unwrap_or(Blocked::X11Unavailable)
                                })
                            }
                        });
                        let _ = reply.send(result);
                    }
                })
                .map_err(|_| ())?;
            Ok(tx)
        })
        .as_ref()
        .map_err(|_| Blocked::X11Unavailable)?;
    crossbeam_channel::select_biased! {
        recv(cancelled.signal) -> _ => return Err(Blocked::Cancelled),
        send(worker, (deadline, cancelled.clone(), tx)) -> result => {
            result.map_err(|_| Blocked::X11Unavailable)?;
        },
        default(deadline.saturating_duration_since(Instant::now())) => return Err(Blocked::TimedOut),
    }
    super::wait_accepted(&rx, deadline, &cancelled, Blocked::X11Unavailable)
}

/// The window that has the user's focus: `_NET_ACTIVE_WINDOW` from the window
/// manager, else the X input focus. `None` when it cannot be told.
pub(super) fn active_window() -> Option<u32> {
    let (connection, screen) = x11rb::connect(None).ok()?;
    let root = connection.setup().roots[screen].root;
    let atom = xproto::intern_atom(&connection, true, b"_NET_ACTIVE_WINDOW")
        .ok()?
        .reply()
        .ok()?
        .atom;
    if atom != x11rb::NONE {
        let active = xproto::get_property(
            &connection,
            false,
            root,
            atom,
            xproto::AtomEnum::WINDOW,
            0,
            1,
        )
        .ok()?
        .reply()
        .ok()
        .and_then(|r| r.value32().and_then(|mut v| v.next()));
        if let Some(window) = active.filter(|w| *w != x11rb::NONE) {
            return Some(window);
        }
    }
    let focus = xproto::get_input_focus(&connection)
        .ok()?
        .reply()
        .ok()?
        .focus;
    // 0 is None and 1 is PointerRoot: neither names a window.
    (focus > 1).then_some(focus)
}

fn send(deadline: Instant, cancelled: &Cancellation) -> anyhow::Result<()> {
    let (connection, screen) = x11rb::connect(None)?;
    xtest::get_version(&connection, 2, 2)?.reply()?;
    let setup = connection.setup();
    let mapping = xproto::get_keyboard_mapping(
        &connection,
        setup.min_keycode,
        setup.max_keycode - setup.min_keycode + 1,
    )?
    .reply()?;
    let find = |symbol| {
        keycode(
            setup.min_keycode,
            mapping.keysyms_per_keycode,
            &mapping.keysyms,
            symbol,
        )
        .ok_or_else(|| anyhow::anyhow!("Required paste key is absent from the X11 keymap"))
    };
    let (ctrl, v) = (find(CONTROL_L)?, find(V)?);
    let root = setup.roots[screen].root;
    let result = (|| {
        let mut sent = Vec::with_capacity(4);
        for (code, down) in key_sequence(ctrl, v) {
            if down && cancelled.check().is_err() {
                anyhow::bail!("X11 paste cancelled");
            }
            // Never send a late paste after the coordinator has shown a fallback.
            if down && Instant::now() >= deadline {
                anyhow::bail!("X11 paste timed out");
            }
            sent.push(xtest::fake_input(
                &connection,
                if down {
                    xproto::KEY_PRESS_EVENT
                } else {
                    xproto::KEY_RELEASE_EVENT
                },
                code,
                x11rb::CURRENT_TIME,
                root,
                0,
                0,
                0,
            )?);
        }
        // Queue key-up before waiting for replies, so a stalled reply cannot
        // prevent the server from receiving the rest of the chord.
        connection.flush()?;
        for cookie in sent {
            cookie.check()?;
        }
        Ok(())
    })();
    if result.is_err() {
        // A failed/partial sequence must not leave Control or V held down.
        for code in [v, ctrl] {
            let _ = xtest::fake_input(
                &connection,
                xproto::KEY_RELEASE_EVENT,
                code,
                x11rb::CURRENT_TIME,
                root,
                0,
                0,
                0,
            );
        }
        let _ = connection.flush();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_paste_never_connects_to_x11() {
        let cancelled = Arc::new(Cancellation::new());
        cancelled.cancel();
        assert_eq!(paste(Instant::now(), cancelled), Err(Blocked::Cancelled));
    }

    #[test]
    fn keycodes_come_from_server_mapping_including_other_groups() {
        let mapping = [0, 0, CONTROL_L, 0, 0, V, 0, 0];
        assert_eq!(keycode(8, 2, &mapping, CONTROL_L), Some(9));
        assert_eq!(keycode(8, 2, &mapping, V), Some(10));
        assert_eq!(keycode(8, 2, &mapping, 99), None);
        assert_eq!(keycode(8, 0, &mapping, V), None);
    }
}
