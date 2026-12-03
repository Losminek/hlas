use super::{key_sequence, token, Blocked, CONSENT_TIMEOUT, NORMAL_TIMEOUT};
use crate::core::config::Config;
use ashpd::desktop::remote_desktop::{DeviceType, KeyState, RemoteDesktop, SelectDevicesOptions};
use ashpd::desktop::{PersistMode, Session};
use ashpd::zbus::export::futures_core::Stream;
use crossbeam_channel::{bounded, Receiver, Sender};
use std::future::{poll_fn, Future};
use std::path::PathBuf;
use std::pin::pin;
use std::sync::{Mutex, OnceLock};
use std::task::Poll;
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

static RUNTIME: OnceLock<Result<tokio::runtime::Handle, ()>> = OnceLock::new();
const CLOSE_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Debug)]
pub(super) struct Preparation {
    ready: Receiver<Result<(), Blocked>>,
    command: Mutex<Option<oneshot::Sender<Paste>>>,
    cancellation: Mutex<Option<oneshot::Sender<()>>>,
    first_consent: bool,
}

// No transcript or token is sent with keyboard commands.
#[derive(Debug)]
struct Paste {
    deadline: Instant,
    reply: Sender<Result<(), Blocked>>,
}

fn runtime() -> Result<&'static tokio::runtime::Handle, Blocked> {
    RUNTIME
        .get_or_init(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|_| ())?;
            let handle = runtime.handle().clone();
            std::thread::Builder::new()
                .name("hlas-portal".into())
                .spawn(move || runtime.block_on(std::future::pending::<()>()))
                .map_err(|_| ())?;
            Ok(handle)
        })
        .as_ref()
        .map_err(|_| Blocked::PortalUnavailable)
}

impl Preparation {
    pub(super) fn start() -> Self {
        let (ready_tx, ready) = bounded(1);
        let (command, receiver) = oneshot::channel();
        let (cancel, cancelled) = oneshot::channel();
        let path = Config::dir().ok().map(|dir| dir.join("portal-token"));
        let saved_grant = path.as_deref().and_then(token::read);
        let first_consent = saved_grant.is_none();
        match runtime() {
            Ok(runtime) => {
                runtime.spawn(async move {
                    let work = serve(&ready_tx, receiver, path, saved_grant);
                    if let Ok(Err(reason)) = race(work, cancelled).await {
                        let _ = ready_tx.try_send(Err(reason));
                    }
                });
            }
            Err(reason) => {
                let _ = ready_tx.send(Err(reason));
            }
        }
        Self {
            ready,
            command: Mutex::new(Some(command)),
            cancellation: Mutex::new(Some(cancel)),
            first_consent,
        }
    }

    pub(super) fn budget(&self) -> Duration {
        if self.first_consent && self.ready.is_empty() {
            CONSENT_TIMEOUT
        } else {
            NORMAL_TIMEOUT
        }
    }

    pub(super) fn wait(&self, deadline: Instant) -> Result<(), Blocked> {
        wait_ready(&self.ready, deadline)
    }

    pub(super) fn paste(&self, deadline: Instant) -> Result<(), Blocked> {
        let command = self
            .command
            .lock()
            .map_err(|_| Blocked::PortalUnavailable)?
            .take()
            .ok_or(Blocked::PortalUnavailable)?;
        let (reply, result) = bounded(1);
        command
            .send(Paste { deadline, reply })
            .map_err(|_| Blocked::PortalUnavailable)?;
        result
            .recv_deadline(deadline)
            .map_err(|_| Blocked::TimedOut)?
    }

    pub(super) fn cancel(&self) {
        if let Ok(mut sender) = self.cancellation.lock() {
            // Dropping the sender also cancels preparation while Start shows a dialog.
            sender.take();
        }
    }
}

fn wait_ready(ready: &Receiver<Result<(), Blocked>>, deadline: Instant) -> Result<(), Blocked> {
    match ready.recv_deadline(deadline) {
        Ok(result) => result,
        Err(crossbeam_channel::RecvTimeoutError::Timeout) => Err(Blocked::TimedOut),
        Err(crossbeam_channel::RecvTimeoutError::Disconnected) => Err(Blocked::PortalUnavailable),
    }
}

/// Race without adding a futures dependency or requiring tokio's macro feature.
async fn race<F: Future, G: Future>(work: F, stop: G) -> Result<F::Output, ()> {
    let (mut work, mut stop) = (pin!(work), pin!(stop));
    poll_fn(|cx| {
        if stop.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(()));
        }
        work.as_mut().poll(cx).map(Ok)
    })
    .await
}

struct SessionGuard(Option<Session<RemoteDesktop>>);

impl SessionGuard {
    async fn close(&mut self) {
        if let Some(session) = self.0.take() {
            close_session(session).await;
        }
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        if let Some(session) = self.0.take() {
            // Cancellation drops the async work. Cleanup still runs on our live runtime.
            tokio::spawn(close_session(session));
        }
    }
}

async fn close_session(session: Session<RemoteDesktop>) {
    if !matches!(
        tokio::time::timeout(CLOSE_TIMEOUT, session.close()).await,
        Ok(Ok(()))
    ) {
        log::warn!("portal session close failed or timed out");
    }
}

async fn serve(
    ready: &Sender<Result<(), Blocked>>,
    command: oneshot::Receiver<Paste>,
    token_path: Option<PathBuf>,
    saved_grant: Option<String>,
) -> Result<(), Blocked> {
    let (proxy, session) = tokio::time::timeout(NORMAL_TIMEOUT, async {
        // A private connection also bounds the lifetime of sessions if Close fails.
        let connection = ashpd::zbus::Connection::session()
            .await
            .map_err(|_| Blocked::PortalUnavailable)?;
        let proxy = RemoteDesktop::with_connection(connection)
            .await
            .map_err(portal_error)?;
        let session = proxy
            .create_session(Default::default())
            .await
            .map_err(portal_error)?;
        Ok::<_, Blocked>((proxy, session))
    })
    .await
    .map_err(|_| Blocked::TimedOut)??;
    let mut guard = SessionGuard(Some(session));
    let completed = {
        let session = guard.0.as_ref().expect("open session");
        let closed = session.receive_closed().await.map_err(portal_error)?;
        let mut closed = pin!(closed);
        let next_closed = poll_fn(|cx| closed.as_mut().poll_next(cx));
        let work = async {
            tokio::time::timeout(NORMAL_TIMEOUT, async {
                proxy
                    .select_devices(
                        session,
                        SelectDevicesOptions::default()
                            .set_devices(ashpd::enumflags2::BitFlags::from(DeviceType::Keyboard))
                            .set_persist_mode(PersistMode::ExplicitlyRevoked)
                            .set_restore_token(saved_grant.as_deref()),
                    )
                    .await?
                    .response()
            })
            .await
            .map_err(|_| Blocked::TimedOut)?
            .map_err(portal_error)?;
            let start_budget = if saved_grant.is_none() {
                CONSENT_TIMEOUT
            } else {
                NORMAL_TIMEOUT
            };
            let response =
                tokio::time::timeout(start_budget, proxy.start(session, None, Default::default()))
                    .await
                    .map_err(|_| Blocked::TimedOut)?
                    .map_err(portal_error)?
                    .response()
                    .map_err(portal_error)?;
            if !response.devices().contains(DeviceType::Keyboard) {
                return Err(Blocked::PortalDenied);
            }
            let path = token_path.ok_or(Blocked::PortalUnavailable)?;
            let granted = response.restore_token().map(str::to_owned);
            // Disk sync must not stop our current-thread runtime from closing
            // sessions or observing cancellation/deadlines.
            tokio::task::spawn_blocking(move || token::save(&path, granted.as_deref()))
                .await
                .map_err(|_| Blocked::PortalUnavailable)?
                .map_err(|_| {
                    log::warn!("could not save portal restore token");
                    Blocked::PortalUnavailable
                })?;
            ready.send(Ok(())).map_err(|_| Blocked::PortalUnavailable)?;
            let paste = command.await.map_err(|_| Blocked::PortalUnavailable)?;
            let result = tokio::time::timeout_at(
                paste.deadline.into(),
                send_keys(&proxy, session, paste.deadline),
            )
            .await
            .unwrap_or(Err(Blocked::TimedOut));
            if result.is_err() {
                // Best effort key-up after a partial sequence, even if its deadline expired.
                let _ = tokio::time::timeout(CLOSE_TIMEOUT, release_keys(&proxy, session)).await;
            }
            Ok((paste.reply, result))
        };
        race(work, next_closed)
            .await
            .unwrap_or(Err(Blocked::PortalUnavailable))
    };
    guard.close().await;
    let (reply, result) = completed?;
    let _ = reply.send(result);
    Ok(())
}

fn portal_error(error: ashpd::Error) -> Blocked {
    match error {
        ashpd::Error::Response(_)
        | ashpd::Error::Portal(
            ashpd::PortalError::NotAllowed(_) | ashpd::PortalError::Cancelled(_),
        ) => Blocked::PortalDenied,
        _ => Blocked::PortalUnavailable,
    }
}

async fn send_keys(
    proxy: &RemoteDesktop,
    session: &Session<RemoteDesktop>,
    deadline: Instant,
) -> Result<(), Blocked> {
    for (code, down) in key_sequence(29, 47) {
        if down && Instant::now() >= deadline {
            return Err(Blocked::TimedOut);
        }
        proxy
            .notify_keyboard_keycode(
                session,
                i32::from(code),
                if down {
                    KeyState::Pressed
                } else {
                    KeyState::Released
                },
                Default::default(),
            )
            .await
            .map_err(portal_error)?;
    }
    Ok(())
}

async fn release_keys(proxy: &RemoteDesktop, session: &Session<RemoteDesktop>) {
    for code in [47, 29] {
        if proxy
            .notify_keyboard_keycode(session, code, KeyState::Released, Default::default())
            .await
            .is_err()
        {
            log::warn!("portal keyboard release failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preparation_timeout_is_bounded_without_a_portal() {
        let (_tx, rx) = bounded(1);
        let start = Instant::now();
        assert_eq!(
            wait_ready(&rx, start + Duration::from_millis(10)),
            Err(Blocked::TimedOut)
        );
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn preparation_preserves_denial_and_disconnection() {
        let (tx, rx) = bounded(1);
        tx.send(Err(Blocked::PortalDenied)).unwrap();
        assert_eq!(
            wait_ready(&rx, Instant::now() + NORMAL_TIMEOUT),
            Err(Blocked::PortalDenied)
        );
        drop(tx);
        assert_eq!(
            wait_ready(&rx, Instant::now() + NORMAL_TIMEOUT),
            Err(Blocked::PortalUnavailable)
        );
    }

    #[test]
    fn cancelled_work_is_not_polled() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let result = runtime.block_on(race(
            async {
                panic!("cancelled work must not start");
            },
            std::future::ready(()),
        ));
        assert!(result.is_err());
    }

    #[test]
    fn only_initial_pending_consent_gets_the_long_budget() {
        let (ready_tx, ready) = bounded(1);
        let (command, _receiver) = oneshot::channel();
        let preparation = Preparation {
            ready,
            command: Mutex::new(Some(command)),
            cancellation: Mutex::new(None),
            first_consent: true,
        };
        assert_eq!(preparation.budget(), CONSENT_TIMEOUT);
        ready_tx.send(Ok(())).unwrap();
        assert_eq!(preparation.budget(), NORMAL_TIMEOUT);
        let mut preparation = preparation;
        preparation.ready.recv().unwrap().unwrap();
        preparation.first_consent = false;
        assert_eq!(preparation.budget(), NORMAL_TIMEOUT);
    }
}
