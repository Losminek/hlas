//! Tray icon over StatusNotifierItem (block 2C), with `ksni` and no GTK.
//!
//! ksni serves D-Bus on its own thread and calls the menu callbacks there,
//! holding the tray state. The callbacks therefore only send an `Action` to the
//! main thread, which does the work (config, autostart, downloads) and asks
//! ksni to re-read the menu. Calling `Handle::update` from a callback would
//! deadlock.
//!
//! On GNOME the icon needs the AppIndicator extension (Ubuntu and Zorin ship
//! it). Without a tray host Hlas keeps running: dictation works from the
//! `hlas --toggle` shortcut and the status comes as notifications.
//!
//! Settings and History windows come later; until then the menu carries the
//! everyday choices and the rest lives in config.json in the data folder.

use super::overlay::{self, Pill};
use super::{autostart, shell};
use crate::app::coordinator::{self, Event, Phase};
use crate::app::{engine, state};
use crate::core::config::{Config, Engine, OutputMode};
use crate::core::errors::{user_message, LocalError};
use crate::core::languages;
use anyhow::Result;
use crossbeam_channel::{RecvTimeoutError, Sender};
use ksni::blocking::{Handle, TrayMethods};
use ksni::menu::{CheckmarkItem, MenuItem, RadioGroup, RadioItem, StandardItem, SubMenu};
use once_cell::sync::{Lazy, OnceCell};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

const IDLE: &[u8] = include_bytes!("../../assets/tray-idle.rgba");
const RECORDING: &[u8] = include_bytes!("../../assets/tray-recording.rgba");
const ICON_SIZE: i32 = 32;

/// What the icon and tooltip show. Derived from the coordinator's phase, with
/// the wording from the last dictation pill (see `status_for`).
#[derive(Debug, Clone, PartialEq)]
pub enum TrayStatus {
    Idle,
    Recording {
        smart: bool,
    },
    /// Transcribing, formatting or downloading; the text says which.
    Busy(String),
}

impl TrayStatus {
    fn label(&self) -> String {
        match self {
            TrayStatus::Idle => "Ready".into(),
            TrayStatus::Recording { smart: false } => "Listening".into(),
            TrayStatus::Recording { smart: true } => "Listening - Smart text".into(),
            TrayStatus::Busy(text) => text.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Action {
    Toggle,
    Cancel,
    Language(String),
    Output(OutputMode),
    Engine(Engine),
    DownloadModel,
    LaunchAtLogin,
    OpenDataFolder,
    Quit,
}

/// The last dictation pill as the overlay saw it; side messages leave it alone.
static ACTIVITY: Lazy<Mutex<TrayStatus>> = Lazy::new(|| Mutex::new(TrayStatus::Idle));
/// What the tray shows now, so `refresh` only talks to D-Bus on a change.
static SHOWN: Lazy<Mutex<TrayStatus>> = Lazy::new(|| Mutex::new(TrayStatus::Idle));
static HANDLE: OnceCell<Handle<HlasTray>> = OnceCell::new();
static ACTIONS: OnceCell<Sender<Action>> = OnceCell::new();
static DOWNLOADING: AtomicBool = AtomicBool::new(false);
static DOWNLOAD_CANCEL: AtomicBool = AtomicBool::new(false);
static WARNED_OFFLINE: AtomicBool = AtomicBool::new(false);

/// Called from the overlay thread with the wording of a dictation pill
/// (Recording, Transcribing, Formatting, Downloading).
pub(super) fn set_activity(activity: TrayStatus) {
    *ACTIVITY.lock().unwrap() = activity;
}

/// The dictation state comes from the coordinator, not from the last pill: a
/// message or a download notice during a recording must not turn the tray
/// back to "Start dictation".
pub(super) fn status_for(phase: Phase, activity: &TrayStatus) -> TrayStatus {
    match (phase, activity) {
        (Phase::Idle, _) => TrayStatus::Idle,
        (Phase::Recording, TrayStatus::Recording { smart }) => {
            TrayStatus::Recording { smart: *smart }
        }
        (Phase::Recording, _) => TrayStatus::Recording { smart: false },
        (Phase::Processing, TrayStatus::Busy(text)) => TrayStatus::Busy(text.clone()),
        (Phase::Processing, _) => TrayStatus::Busy("Transcribing".into()),
    }
}

fn current_status() -> TrayStatus {
    status_for(coordinator::phase(), &ACTIVITY.lock().unwrap())
}

/// Pushes the current status to the tray if it changed. Called by the overlay
/// after every pill and by the tray loop as a safety net. Before the tray runs
/// it does nothing; `run` starts from `current_status`.
pub(super) fn refresh() {
    let Some(handle) = HANDLE.get() else {
        return;
    };
    // Held across the update, so two threads cannot push out of order. The
    // ksni thread never takes this lock.
    let mut shown = SHOWN.lock().unwrap();
    let status = current_status();
    if *shown != status {
        *shown = status.clone();
        handle.update(|tray| tray.status = status);
    }
}

/// Ends `run`, as the Quit menu item does. For a future `hlas --quit`.
pub fn quit() {
    if let Some(tx) = ACTIONS.get() {
        let _ = tx.send(Action::Quit);
    }
}

/// SNI wants ARGB32 in network byte order; the assets are RGBA.
fn argb(rgba: &[u8]) -> Vec<u8> {
    let (pixels, _) = rgba.as_chunks::<4>();
    pixels
        .iter()
        .flat_map(|&[r, g, b, a]| [a, r, g, b])
        .collect()
}

fn pixmap(rgba: &[u8]) -> ksni::Icon {
    ksni::Icon {
        width: ICON_SIZE,
        height: ICON_SIZE,
        data: argb(rgba),
    }
}

/// Auto-detect, the favourites and the current language, in that order.
fn language_codes(cfg: &Config) -> Vec<String> {
    let mut codes = vec![languages::AUTO.0.to_string()];
    codes.extend(cfg.favorite_languages.iter().cloned());
    if !codes.contains(&cfg.language) {
        codes.push(cfg.language.clone());
    }
    codes.dedup();
    codes
}

fn engine_label(engine: Engine) -> &'static str {
    match engine {
        Engine::Local => "On this PC (local)",
        Engine::HlasCloud => "Hlas Cloud",
        Engine::Groq => "Groq cloud",
        Engine::OpenAI => "OpenAI cloud",
    }
}

const OUTPUTS: [OutputMode; 2] = [OutputMode::Smart, OutputMode::Transcript];

struct HlasTray {
    status: TrayStatus,
    actions: Sender<Action>,
}

impl HlasTray {
    fn send(&self, action: Action) {
        let _ = self.actions.send(action);
    }
}

fn item(label: &str, enabled: bool, action: Option<Action>) -> MenuItem<HlasTray> {
    StandardItem {
        label: label.into(),
        enabled,
        activate: Box::new(move |tray: &mut HlasTray| {
            if let Some(action) = &action {
                tray.send(action.clone());
            }
        }),
        ..Default::default()
    }
    .into()
}

fn radio<T: Clone + Send + 'static>(
    label: &str,
    choices: Vec<(String, T)>,
    selected: usize,
    action: fn(T) -> Action,
) -> MenuItem<HlasTray> {
    let options = choices
        .iter()
        .map(|(label, _)| RadioItem {
            label: label.clone(),
            ..Default::default()
        })
        .collect();
    let values: Vec<T> = choices.into_iter().map(|(_, v)| v).collect();
    SubMenu {
        label: label.into(),
        submenu: vec![RadioGroup {
            selected,
            select: Box::new(move |tray: &mut HlasTray, i| {
                if let Some(value) = values.get(i) {
                    tray.send(action(value.clone()));
                }
            }),
            options,
        }
        .into()],
        ..Default::default()
    }
    .into()
}

impl ksni::Tray for HlasTray {
    // Left click opens the menu everywhere, as it does on GNOME anyway.
    const MENU_ON_ACTIVATE: bool = true;

    fn id(&self) -> String {
        "hlas".into()
    }

    fn title(&self) -> String {
        "Hlas".into()
    }

    // GNOME's AppIndicator extension prefers a themed icon and falls back to
    // the pixmap when the name is not in the theme. Until packaging installs
    // `hlas` and `hlas-recording` icons, the bundled pixmaps show.
    fn icon_name(&self) -> String {
        match self.status {
            TrayStatus::Idle => "hlas".into(),
            _ => "hlas-recording".into(),
        }
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        vec![pixmap(match self.status {
            TrayStatus::Idle => IDLE,
            _ => RECORDING,
        })]
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        let model = engine::model::status();
        // A download from the menu runs outside any dictation.
        let label = if self.status == TrayStatus::Idle && model.active {
            format!("Downloading model {}%", model.percent)
        } else {
            self.status.label()
        };
        ksni::ToolTip {
            title: format!("Hlas - {label}"),
            description: "Run hlas --toggle from a keyboard shortcut".into(),
            ..Default::default()
        }
    }

    fn watcher_offline(&self, reason: ksni::OfflineReason) -> bool {
        log::warn!("no tray host: {reason:?}");
        if !WARNED_OFFLINE.swap(true, Ordering::SeqCst) {
            overlay::show_for(
                Pill::Message {
                    text: "Hlas runs without a tray icon. On GNOME, turn on the AppIndicator extension. Dictation still works with hlas --toggle.".into(),
                    error: false,
                },
                Duration::from_secs(10),
            );
        }
        true
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let cfg = state::config();
        let model = engine::model::status();
        let downloading = model.active || DOWNLOADING.load(Ordering::SeqCst);

        let toggle = match &self.status {
            TrayStatus::Idle => item("Start dictation", true, Some(Action::Toggle)),
            TrayStatus::Recording { .. } => item("Stop dictation", true, Some(Action::Toggle)),
            TrayStatus::Busy(_) => item("Start dictation", false, None),
        };
        let cancel = item(
            "Cancel",
            self.status != TrayStatus::Idle || downloading,
            Some(Action::Cancel),
        );

        let codes = language_codes(&cfg);
        let selected = codes.iter().position(|c| *c == cfg.language).unwrap_or(0);
        let langs = codes
            .into_iter()
            .map(|c| (languages::name(&c), c))
            .collect();
        let outputs = OUTPUTS
            .iter()
            .map(|m| (m.title().to_string(), *m))
            .collect();
        let engines = Engine::ALL
            .iter()
            .map(|e| (engine_label(*e).to_string(), *e))
            .collect();

        let download = if downloading {
            item(
                &format!("Downloading model {}%", model.percent),
                false,
                None,
            )
        } else if engine::model::present() {
            item("Local model is ready", false, None)
        } else {
            item("Download local model", true, Some(Action::DownloadModel))
        };

        vec![
            item("Run hlas --toggle from a keyboard shortcut", false, None),
            MenuItem::Separator,
            toggle,
            cancel,
            MenuItem::Separator,
            radio("Language", langs, selected, Action::Language),
            radio(
                "Output mode",
                outputs,
                OUTPUTS
                    .iter()
                    .position(|m| *m == cfg.output_mode)
                    .unwrap_or(0),
                Action::Output,
            ),
            radio(
                "Engine",
                engines,
                Engine::ALL
                    .iter()
                    .position(|e| *e == cfg.engine)
                    .unwrap_or(0),
                Action::Engine,
            ),
            download,
            MenuItem::Separator,
            CheckmarkItem {
                label: "Launch at login".into(),
                checked: autostart::is_enabled(),
                activate: Box::new(|tray: &mut Self| tray.send(Action::LaunchAtLogin)),
                ..Default::default()
            }
            .into(),
            item("Open data folder", true, Some(Action::OpenDataFolder)),
            MenuItem::Separator,
            item("Quit Hlas", true, Some(Action::Quit)),
        ]
    }
}

/// Runs the tray on the calling (main) thread until the user quits. Needs
/// `state::init` first: the menu reads the config.
pub fn run() -> Result<()> {
    let (tx, rx) = crossbeam_channel::unbounded::<Action>();
    let _ = ACTIONS.set(tx.clone());
    let tray = HlasTray {
        status: TrayStatus::Idle,
        actions: tx,
    };
    // Wait for a tray host instead of failing: GNOME may start the
    // AppIndicator extension after us, or the user turns it on later.
    let handle = tray.assume_sni_available(true).spawn()?;
    let _ = HANDLE.set(handle.clone());
    // SHOWN and the tray both start at Idle; catch up with a dictation that
    // began before the tray.
    refresh();

    let mut seen = state::generation();
    let mut seen_download = download_snapshot();
    loop {
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(Action::Quit) | Err(RecvTimeoutError::Disconnected) => break,
            Ok(action) => perform(action, &handle),
            Err(RecvTimeoutError::Timeout) => {}
        }
        refresh();
        // The menu reads the config and the shared model download, which
        // change without telling the tray: a cancelled transfer can end
        // after its notice, or a dictation starts the download.
        let generation = state::generation();
        let download = download_snapshot();
        if generation != seen || download != seen_download {
            seen = generation;
            seen_download = download;
            handle.update(|_| {});
        }
    }
    cancel_download();
    handle.shutdown().wait();
    Ok(())
}

fn perform(action: Action, handle: &Handle<HlasTray>) {
    match action {
        Action::Toggle => coordinator::send(Event::Toggle),
        Action::Cancel => {
            coordinator::send(Event::Cancel);
            cancel_download();
        }
        Action::Language(code) => state::update_config(|c| c.language = code),
        Action::Output(mode) => state::update_config(|c| c.output_mode = mode),
        Action::Engine(choice) => {
            state::update_config(|c| c.engine = choice);
            if choice == Engine::Local && !engine::model::present() {
                overlay::show_for(
                    Pill::Message {
                        text: "The local model is not on this PC yet. Choose Download local model in the tray menu.".into(),
                        error: false,
                    },
                    Duration::from_secs(6),
                );
            }
        }
        Action::DownloadModel => download_model(),
        Action::LaunchAtLogin => {
            let on = !autostart::is_enabled();
            match autostart::set(on) {
                Ok(()) => state::update_config(|c| c.launch_at_login = on),
                Err(e) => {
                    log::error!("autostart change failed: {e}");
                    overlay::show_for(
                        Pill::Message {
                            text: format!("Could not change launch at login: {e}"),
                            error: true,
                        },
                        Duration::from_secs(5),
                    );
                    // Re-read the checkmark.
                    handle.update(|_| {});
                }
            }
        }
        Action::OpenDataFolder => match Config::dir() {
            Ok(dir) => {
                if let Err(e) = std::fs::create_dir_all(&dir) {
                    log::error!("data folder unavailable: {e}");
                }
                shell::open(&dir.to_string_lossy());
            }
            Err(e) => log::error!("data folder unknown: {e}"),
        },
        Action::Quit => {}
    }
}

/// Whether a model download runs (anyone's, or our worker still winding down)
/// and how far it is. Changes refresh the menu.
fn download_snapshot() -> (bool, bool, u8) {
    let model = engine::model::status();
    (
        model.active,
        DOWNLOADING.load(Ordering::SeqCst),
        model.percent,
    )
}

/// Stops the shared model download, whoever started it: the tray's Download
/// item or a dictation that needs the local model. Cancelling only the
/// coordinator's wait would leave the transfer running.
fn cancel_download() {
    if DOWNLOADING.load(Ordering::SeqCst) {
        DOWNLOAD_CANCEL.store(true, Ordering::SeqCst);
    }
    if DOWNLOADING.load(Ordering::SeqCst) || engine::model::status().active {
        engine::model::cancel();
    }
}

/// Downloads the local model on a worker thread, progress in the tray and a
/// notification. Cancel in the menu stops it.
fn download_model() {
    if DOWNLOADING.swap(true, Ordering::SeqCst) {
        return;
    }
    DOWNLOAD_CANCEL.store(false, Ordering::SeqCst);
    state::bump();
    let spawned = std::thread::Builder::new()
        .name("hlas-model-download".into())
        .spawn(|| {
            let progress = |p: u8| {
                if !DOWNLOAD_CANCEL.load(Ordering::SeqCst) {
                    overlay::show(Pill::Downloading(p));
                }
            };
            let result = engine::model::ensure(progress, &DOWNLOAD_CANCEL);
            DOWNLOADING.store(false, Ordering::SeqCst);
            match result {
                Ok(()) => overlay::show_for(
                    Pill::Message {
                        text: "The local model is ready.".into(),
                        error: false,
                    },
                    Duration::from_secs(5),
                ),
                Err(e)
                    if DOWNLOAD_CANCEL.load(Ordering::SeqCst)
                        || e.downcast_ref::<LocalError>() == Some(&LocalError::Cancelled) =>
                {
                    overlay::show_for(Pill::Cancelled, Duration::from_millis(800))
                }
                Err(e) => {
                    log::warn!("model download failed: {e}");
                    overlay::show_for(
                        Pill::Message {
                            text: user_message(&e),
                            error: true,
                        },
                        Duration::from_secs(8),
                    );
                }
            }
            state::bump();
        });
    if let Err(e) = spawned {
        log::error!("model download thread failed: {e}");
        DOWNLOADING.store(false, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_follows_the_coordinator_phase() {
        let listening = TrayStatus::Recording { smart: true };
        let downloading = TrayStatus::Busy("Downloading model 40%".into());
        // A message or a download notice during a recording keeps "Stop".
        assert_eq!(status_for(Phase::Recording, &listening), listening);
        assert_eq!(
            status_for(Phase::Recording, &downloading),
            TrayStatus::Recording { smart: false }
        );
        // A download from the menu while idle does not block Start.
        assert_eq!(status_for(Phase::Idle, &downloading), TrayStatus::Idle);
        assert_eq!(status_for(Phase::Idle, &listening), TrayStatus::Idle);
        assert_eq!(status_for(Phase::Processing, &downloading), downloading);
        assert_eq!(
            status_for(Phase::Processing, &listening),
            TrayStatus::Busy("Transcribing".into())
        );
    }

    #[test]
    fn rgba_becomes_argb_network_order() {
        let rgba = [0x10, 0x20, 0x30, 0xff, 0x01, 0x02, 0x03, 0x00];
        assert_eq!(
            argb(&rgba),
            vec![0xff, 0x10, 0x20, 0x30, 0x00, 0x01, 0x02, 0x03]
        );
    }

    #[test]
    fn tray_assets_are_32x32_rgba() {
        for asset in [IDLE, RECORDING] {
            assert_eq!(asset.len(), (ICON_SIZE * ICON_SIZE * 4) as usize);
            assert_eq!(pixmap(asset).data.len(), asset.len());
        }
    }

    #[test]
    fn languages_start_with_auto_and_keep_the_current_one() {
        let mut cfg = Config {
            favorite_languages: vec!["cs".into(), "en".into()],
            language: "de".into(),
            ..Default::default()
        };
        assert_eq!(language_codes(&cfg), ["auto", "cs", "en", "de"]);
        cfg.language = "cs".into();
        assert_eq!(language_codes(&cfg), ["auto", "cs", "en"]);
    }

    /// Shows the real tray for `HLAS_TRAY_DEMO_SECS` (default 20) seconds and
    /// sends dictation pills. The coordinator does not run here, so the icon
    /// stays idle and only the notifications change. Reads the config, never
    /// writes it unless a menu item is clicked.
    /// `cargo test --locked tray_demo -- --ignored --nocapture`
    #[test]
    #[ignore = "needs a desktop session with a tray host"]
    fn tray_demo() {
        let secs: u64 = std::env::var("HLAS_TRAY_DEMO_SECS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(20);
        state::init(Config::load());
        overlay::start();
        std::thread::spawn(move || {
            let step = Duration::from_secs(secs / 5);
            std::thread::sleep(step);
            overlay::show(Pill::Recording { smart: false });
            std::thread::sleep(step);
            overlay::show(Pill::Transcribing);
            std::thread::sleep(step);
            overlay::show_for(
                Pill::Message {
                    text: "Demo <message> & done".into(),
                    error: false,
                },
                step,
            );
            std::thread::sleep(step * 2);
            quit();
        });
        run().expect("tray");
    }
}
