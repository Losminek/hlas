use super::{key_sequence, token, Blocked, Cancellation, CONSENT_TIMEOUT, NORMAL_TIMEOUT};
use crate::core::config::Config;
use ashpd::desktop::remote_desktop::{DeviceType, KeyState, RemoteDesktop, SelectDevicesOptions};
use ashpd::desktop::{PersistMode, Session};
use ashpd::zbus::export::futures_core::Stream;
use crossbeam_channel::{bounded, Receiver, Sender};
use std::future::{poll_fn, Future};
use std::path::PathBuf;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::Poll;
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

static RUNTIME: OnceLock<Result<tokio::runtime::Handle, ()>> = OnceLock::new();
const CLOSE_TIMEOUT: Duration = Duration::from_millis(500);
type PasteResult = Result<(), Blocked>;
// Connection/session setup and SelectDevices each get NORMAL_TIMEOUT. Start
// always gets a full consent window, even when a saved grant was supplied.
const PREPARATION_TIMEOUT: Duration = NORMAL_TIMEOUT
    .saturating_add(NORMAL_TIMEOUT)
    .saturating_add(CONSENT_TIMEOUT);

#[derive(Debug)]
pub(super) struct Preparation {
    ready: Receiver<PasteResult>,
    command: Mutex<Option<oneshot::Sender<Paste>>>,
    cancellation: Mutex<Option<oneshot::Sender<()>>>,
    deadline: Instant,
    cancelled: Arc<Cancellation>,
    grants: Arc<GrantStore>,
}

#[derive(Debug)]
struct GrantStore {
    path: Option<PathBuf>,
    used: bool,
    confirmed: AtomicBool,
    invalidated: AtomicBool,
    writing: Mutex<()>,
}

impl GrantStore {
    fn publish_ready(&self, ready: &Sender<PasteResult>) -> PasteResult {
        // Start confirmed this grant. Publish that before waking the paste caller.
        self.confirmed.store(true, Ordering::SeqCst);
        ready.send(Ok(())).map_err(|_| Blocked::PortalUnavailable)
    }

    fn save(&self, granted: Option<&str>) {
        let _writing = self.writing.lock().unwrap_or_else(|e| e.into_inner());
        if self.invalidated.load(Ordering::SeqCst) && !self.confirmed.load(Ordering::SeqCst) {
            return;
        }
        if let Some(path) = &self.path {
            if token::save(path, granted).is_err() {
                log::warn!("could not save portal restore token");
            }
        }
    }

    fn invalidate(self: &Arc<Self>, reason: Blocked) -> Option<tokio::task::JoinHandle<()>> {
        if !self.used
            || self.confirmed.load(Ordering::SeqCst)
            || !matches!(reason, Blocked::TimedOut | Blocked::PortalDenied)
            || self.invalidated.swap(true, Ordering::SeqCst)
        {
            return None;
        }
        let store = self.clone();
        runtime().ok().map(|runtime| {
            runtime.spawn_blocking(move || {
                // Serialize with an in-flight save so it cannot resurrect a bad grant.
                let _writing = store.writing.lock().unwrap_or_else(|e| e.into_inner());
                if store.confirmed.load(Ordering::SeqCst) {
                    return;
                }
                if let Some(path) = &store.path {
                    if token::save(path, None).is_err() {
                        log::warn!("could not remove portal restore token");
                    }
                }
            })
        })
    }
}

// No transcript or token is sent with keyboard commands.
#[derive(Debug)]
struct Paste {
    deadline: Instant,
    reply: Sender<PasteResult>,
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
    pub(super) fn start(cancelled_flag: Arc<Cancellation>) -> Self {
        let deadline = Instant::now() + PREPARATION_TIMEOUT;
        let (ready_tx, ready) = bounded(1);
        let (command, receiver) = oneshot::channel();
        let (cancel, cancelled) = oneshot::channel();
        let path = match Config::dir() {
            Ok(dir) => Some(dir.join("portal-token")),
            Err(_) => {
                log::warn!("portal restore token directory is unavailable");
                None
            }
        };
        let saved_grant = path.as_deref().and_then(token::read);
        let grants = Arc::new(GrantStore {
            path,
            used: saved_grant.is_some(),
            confirmed: AtomicBool::new(false),
            invalidated: AtomicBool::new(false),
            writing: Mutex::new(()),
        });
        match runtime() {
            Ok(runtime) => {
                let grants = grants.clone();
                let cancelled_flag = cancelled_flag.clone();
                runtime.spawn(async move {
                    if let Err(reason) = serve(
                        &ready_tx,
                        receiver,
                        &grants,
                        saved_grant,
                        &cancelled_flag,
                        cancelled,
                    )
                    .await
                    {
                        drop(grants.invalidate(reason));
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
            deadline,
            cancelled: cancelled_flag,
            grants,
        }
    }

    pub(super) fn deadline(&self) -> Instant {
        self.deadline
    }

    pub(super) fn wait(&self) -> Result<(), Blocked> {
        let result = self
            .cancelled
            .wait(&self.ready, self.deadline, Blocked::PortalUnavailable);
        if let Err(reason) = result {
            drop(self.grants.invalidate(reason));
        }
        result
    }

    pub(super) fn paste(&self, deadline: Instant) -> Result<(), Blocked> {
        self.cancelled.check()?;
        // A session task that ended on a cancel is a cancel, not a missing portal.
        let unavailable = || self.cancelled.check().and(Err(Blocked::PortalUnavailable));
        let command = match self.command.lock().ok().and_then(|mut c| c.take()) {
            Some(command) => command,
            None => return unavailable(),
        };
        let (reply, result) = bounded(1);
        if command.send(Paste { deadline, reply }).is_err() {
            return unavailable();
        }
        let result = super::wait_accepted(
            &result,
            deadline,
            &self.cancelled,
            Blocked::PortalUnavailable,
        );
        if let Err(reason) = result {
            drop(self.grants.invalidate(reason));
        }
        result
    }

    pub(super) fn cancel(&self) {
        if let Ok(mut sender) = self.cancellation.lock() {
            // Dropping the sender also cancels preparation while Start shows a dialog.
            sender.take();
        }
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
        if let Some(session) = self.0.as_ref() {
            close_session(session).await;
            self.0.take();
        }
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        if let Some(session) = self.0.take() {
            // Cancellation drops the async work. Cleanup still runs on our live runtime.
            tokio::spawn(async move { close_session(&session).await });
        }
    }
}

async fn close_session(session: &Session<RemoteDesktop>) {
    if !matches!(
        tokio::time::timeout(CLOSE_TIMEOUT, session.close()).await,
        Ok(Ok(()))
    ) {
        log::warn!("portal session close failed or timed out");
    }
}

async fn serve(
    ready: &Sender<PasteResult>,
    command: oneshot::Receiver<Paste>,
    grants: &Arc<GrantStore>,
    saved_grant: Option<String>,
    cancelled: &Cancellation,
    mut stop: oneshot::Receiver<()>,
) -> Result<(), Blocked> {
    let setup = tokio::time::timeout(NORMAL_TIMEOUT, async {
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
    });
    let (proxy, session) = race(setup, &mut stop)
        .await
        .map_err(|()| Blocked::Cancelled)?
        .map_err(|_| Blocked::TimedOut)??;
    let mut guard = SessionGuard(Some(session));
    let completed = {
        let proxy = &proxy;
        let session = guard.0.as_ref().expect("open session");
        let prepare = async {
            let closed = session.receive_closed().await.map_err(portal_error)?;
            let mut closed = pin!(closed);
            let next_closed = poll_fn(|cx| closed.as_mut().poll_next(cx));
            let work = async {
                tokio::time::timeout(NORMAL_TIMEOUT, async {
                    proxy
                        .select_devices(
                            session,
                            SelectDevicesOptions::default()
                                .set_devices(ashpd::enumflags2::BitFlags::from(
                                    DeviceType::Keyboard,
                                ))
                                .set_persist_mode(PersistMode::ExplicitlyRevoked)
                                .set_restore_token(saved_grant.as_deref()),
                        )
                        .await?
                        .response()
                })
                .await
                .map_err(|_| Blocked::TimedOut)?
                .map_err(portal_error)?;
                let response = tokio::time::timeout(
                    CONSENT_TIMEOUT,
                    proxy.start(session, None, Default::default()),
                )
                .await
                .map_err(|_| Blocked::TimedOut)?
                .map_err(portal_error)?
                .response()
                .map_err(portal_error)?;
                if !response.devices().contains(DeviceType::Keyboard) {
                    return Err(Blocked::PortalDenied);
                }
                let granted = response.restore_token().map(str::to_owned);
                grants.publish_ready(ready)?;
                let store = grants.clone();
                // Persistence is best effort and must never hold up a paste.
                tokio::task::spawn_blocking(move || store.save(granted.as_deref()));
                command.await.map_err(|_| Blocked::PortalUnavailable)
            };
            race(work, next_closed)
                .await
                .unwrap_or(Err(Blocked::PortalUnavailable))
        };
        paste_when_ready(prepare, stop, |deadline| async move {
            let result = tokio::time::timeout_at(
                deadline.into(),
                send_keys(proxy, session, deadline, cancelled),
            )
            .await
            .unwrap_or(Err(Blocked::TimedOut));
            if result.is_err() {
                // Best effort key-up after a partial sequence, even if its deadline expired.
                let _ = tokio::time::timeout(CLOSE_TIMEOUT, release_keys(proxy, session)).await;
            }
            result
        })
        .await
    };
    reply_before_close(completed, guard.close()).await
}

async fn paste_when_ready<F: Future<Output = PasteResult>>(
    prepare: impl Future<Output = Result<Paste, Blocked>>,
    stop: impl Future,
    paste: impl FnOnce(Instant) -> F,
) -> Result<(Sender<PasteResult>, PasteResult), Blocked> {
    let command = race(prepare, stop)
        .await
        .map_err(|()| Blocked::Cancelled)??;
    // Once accepted, cancellation must not drop key-up or session cleanup futures.
    let result = paste(command.deadline).await;
    Ok((command.reply, result))
}

async fn reply_before_close(
    completed: Result<(Sender<PasteResult>, PasteResult), Blocked>,
    close: impl Future<Output = ()>,
) -> Result<(), Blocked> {
    let result = match completed {
        Ok((reply, result)) => {
            let _ = reply.send(result);
            result
        }
        Err(reason) => Err(reason),
    };
    close.await;
    result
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
    cancelled: &Cancellation,
) -> Result<(), Blocked> {
    send_sequence(deadline, cancelled, |code, down| async move {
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
            .map_err(portal_error)
    })
    .await
}

async fn send_sequence<F: Future<Output = PasteResult>>(
    deadline: Instant,
    cancelled: &Cancellation,
    mut send: impl FnMut(u8, bool) -> F,
) -> PasteResult {
    cancelled.check()?;
    for (code, down) in key_sequence(29, 47) {
        if down && Instant::now() >= deadline {
            return Err(Blocked::TimedOut);
        }
        send(code, down).await?;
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

    fn preparation(
        deadline: Instant,
        used: bool,
    ) -> (
        Preparation,
        Sender<PasteResult>,
        oneshot::Receiver<Paste>,
        oneshot::Receiver<()>,
    ) {
        let (ready_tx, ready) = bounded(1);
        let (command, receiver) = oneshot::channel();
        let (cancel, cancelled) = oneshot::channel();
        (
            Preparation {
                ready,
                command: Mutex::new(Some(command)),
                cancellation: Mutex::new(Some(cancel)),
                deadline,
                cancelled: Arc::new(Cancellation::new()),
                grants: Arc::new(GrantStore {
                    path: None,
                    used,
                    confirmed: AtomicBool::new(false),
                    invalidated: AtomicBool::new(false),
                    writing: Mutex::new(()),
                }),
            },
            ready_tx,
            receiver,
            cancelled,
        )
    }

    #[test]
    fn preparation_timeout_is_bounded_without_a_portal() {
        let start = Instant::now();
        let (preparation, _tx, _command, _cancelled) =
            preparation(start + Duration::from_millis(10), true);
        assert_eq!(preparation.wait(), Err(Blocked::TimedOut));
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn preparation_preserves_denial_and_disconnection() {
        let (preparation, tx, _command, _cancelled) =
            preparation(Instant::now() + NORMAL_TIMEOUT, false);
        tx.send(Err(Blocked::PortalDenied)).unwrap();
        assert_eq!(preparation.wait(), Err(Blocked::PortalDenied));
        drop(tx);
        assert_eq!(preparation.wait(), Err(Blocked::PortalUnavailable));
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
    fn consent_deadline_is_absolute_and_independent_of_saved_grants() {
        let start = Instant::now();
        // A late Allow still leaves the separate clipboard and paste budget.
        assert_eq!(PREPARATION_TIMEOUT, CONSENT_TIMEOUT + NORMAL_TIMEOUT * 2);
        for used in [false, true] {
            let deadline = start + PREPARATION_TIMEOUT;
            let (preparation, tx, _command, _cancelled) = preparation(deadline, used);
            assert_eq!(preparation.deadline(), deadline);
            tx.send(Ok(())).unwrap();
            assert_eq!(preparation.wait(), Ok(()));
            assert_eq!(preparation.deadline(), deadline);
        }
        // Recording has already exhausted the wait. Do not start another 60 s.
        let (preparation, _tx, _command, _cancelled) =
            preparation(start - Duration::from_secs(1), true);
        assert_eq!(preparation.wait(), Err(Blocked::TimedOut));
        assert!(start.elapsed() < NORMAL_TIMEOUT);
    }

    #[test]
    fn paste_success_is_replied_before_slow_session_close() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let (preparation, _ready, command, cancelled) =
            preparation(Instant::now() + NORMAL_TIMEOUT, false);
        let (tx, rx) = bounded(1);
        preparation
            .command
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .send(Paste {
                deadline: Instant::now() + NORMAL_TIMEOUT,
                reply: tx,
            })
            .unwrap();
        let (finish_close, closed) = oneshot::channel();
        let mut close_completed = false;
        runtime.block_on(async {
            let close = async {
                assert_eq!(rx.try_recv().unwrap(), Ok(()));
                // This is the same cancellation insert performs immediately after success.
                preparation.cancel();
                closed.await.unwrap();
                close_completed = true;
            };
            let mut work = pin!(async {
                let completed = paste_when_ready(
                    async { command.await.map_err(|_| Blocked::PortalUnavailable) },
                    cancelled,
                    |_| async { Ok(()) },
                )
                .await;
                reply_before_close(completed, close).await
            });
            poll_fn(|cx| {
                assert!(work.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            finish_close.send(()).unwrap();
            assert_eq!(work.await, Ok(()));
        });
        assert!(close_completed);
    }

    #[test]
    fn target_cancel_during_key_down_still_finishes_all_four_events() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let (preparation, _ready, command, cancelled) =
            preparation(Instant::now() + NORMAL_TIMEOUT, false);
        let preparation = Arc::new(preparation);
        let target = super::super::Target {
            backend: super::super::Backend::Wayland(preparation.clone()),
            cancellation: preparation.cancelled.clone(),
        };
        let (tx, rx) = bounded(1);
        preparation
            .command
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .send(Paste {
                deadline: Instant::now() + NORMAL_TIMEOUT,
                reply: tx,
            })
            .unwrap();
        let events = Mutex::new(Vec::new());
        let completed = runtime.block_on(paste_when_ready(
            async { command.await.map_err(|_| Blocked::PortalUnavailable) },
            cancelled,
            |deadline| {
                send_sequence(deadline, &target.cancellation, |code, down| {
                    events.lock().unwrap().push((code, down));
                    if (code, down) == (29, true) {
                        target.cancel();
                    }
                    async {
                        tokio::task::yield_now().await;
                        Ok(())
                    }
                })
            },
        ));
        assert_eq!(
            runtime.block_on(reply_before_close(completed, async {})),
            Ok(())
        );
        assert_eq!(rx.try_recv().unwrap(), Ok(()));
        assert_eq!(*events.lock().unwrap(), key_sequence(29, 47));
    }

    #[test]
    fn paste_timeout_after_ready_preserves_the_fresh_grant() {
        let dir =
            std::env::temp_dir().join(format!("hlas-confirmed-grant-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("portal-token");
        token::save(&path, Some("old grant")).unwrap();
        let (mut preparation, ready, command, _cancelled) =
            preparation(Instant::now() + NORMAL_TIMEOUT, true);
        Arc::get_mut(&mut preparation.grants).unwrap().path = Some(path.clone());
        preparation.grants.publish_ready(&ready).unwrap();
        assert_eq!(preparation.wait(), Ok(()));
        let preparation = Arc::new(preparation);
        let worker_preparation = preparation.clone();
        let worker = std::thread::spawn(move || worker_preparation.paste(Instant::now()));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let paste = runtime.block_on(command).unwrap();
        assert_eq!(worker.join().unwrap(), Err(Blocked::TimedOut));
        // Persistence may finish after the caller has already timed out.
        preparation.grants.save(Some("fresh grant"));
        for reason in [Blocked::TimedOut, Blocked::PortalDenied] {
            assert!(preparation.grants.invalidate(reason).is_none());
        }
        assert!(!preparation.grants.invalidated.load(Ordering::SeqCst));
        assert_eq!(token::read(&path).as_deref(), Some("fresh grant"));
        drop(paste);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn target_cancel_aborts_preparation_and_waiting_paste() {
        let deadline = Instant::now() + CONSENT_TIMEOUT;
        let (preparation, _tx, mut command, mut cancelled) = preparation(deadline, false);
        let preparation = Arc::new(preparation);
        let target = super::super::Target {
            backend: super::super::Backend::Wayland(preparation.clone()),
            cancellation: preparation.cancelled.clone(),
        };
        let worker = std::thread::spawn(move || preparation.paste(deadline));
        // Wait for the worker to actually send its paste command, without a portal.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let paste = runtime.block_on(&mut command).unwrap();
        target.cancel();
        assert_eq!(
            cancelled.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        );
        // The session task saw the cancel before the first key and dropped the paste.
        drop(paste);
        assert_eq!(worker.join().unwrap(), Err(Blocked::Cancelled));
        if let super::super::Backend::Wayland(preparation) = &target.backend {
            assert_eq!(preparation.wait(), Err(Blocked::Cancelled));
        }
    }

    #[test]
    fn a_paste_already_sent_is_not_reported_as_cancelled() {
        let deadline = Instant::now() + CONSENT_TIMEOUT;
        let (preparation, _tx, mut command, _cancelled) = preparation(deadline, false);
        let preparation = Arc::new(preparation);
        let target = super::super::Target {
            backend: super::super::Backend::Wayland(preparation.clone()),
            cancellation: preparation.cancelled.clone(),
        };
        let worker = std::thread::spawn(move || preparation.paste(deadline));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let paste = runtime.block_on(&mut command).unwrap();
        // Cancel lands while the keys are going out; the session task finishes them.
        target.cancel();
        paste.reply.send(Ok(())).unwrap();
        assert_eq!(worker.join().unwrap(), Ok(()));
    }

    #[test]
    fn only_timeout_or_denial_invalidates_a_used_grant() {
        let dir = std::env::temp_dir().join(format!("hlas-grant-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("portal-token");
        for reason in [
            Blocked::TimedOut,
            Blocked::PortalDenied,
            Blocked::PortalUnavailable,
            Blocked::Cancelled,
        ] {
            for used in [false, true] {
                token::save(&path, Some("test grant")).unwrap();
                let (mut preparation, _tx, _command, _cancelled) =
                    preparation(Instant::now(), used);
                Arc::get_mut(&mut preparation.grants).unwrap().path = Some(path.clone());
                if let Some(job) = preparation.grants.invalidate(reason) {
                    runtime().unwrap().block_on(job).unwrap();
                }
                let invalidated =
                    used && matches!(reason, Blocked::TimedOut | Blocked::PortalDenied);
                assert_eq!(
                    preparation.grants.invalidated.load(Ordering::SeqCst),
                    invalidated
                );
                assert_eq!(token::read(&path).is_none(), invalidated);
                // A delayed save from this session must not resurrect the rejected grant.
                preparation.grants.save(Some("later grant"));
                assert_eq!(token::read(&path).is_none(), invalidated);
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn grant_write_failure_and_missing_directory_are_nonfatal() {
        let store = GrantStore {
            path: Some(PathBuf::from("/dev/null/portal-token")),
            used: false,
            confirmed: AtomicBool::new(false),
            invalidated: AtomicBool::new(false),
            writing: Mutex::new(()),
        };
        store.save(Some("test grant"));
        let store = GrantStore {
            path: None,
            ..store
        };
        store.save(Some("test grant"));
    }
}
