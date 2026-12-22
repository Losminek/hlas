//! Records a meeting: the microphone and, if wanted, the computer sound.
//!
//! One thread owns the devices and writes the sound to disk as it comes, so a
//! crash costs seconds, not the meeting. The file is `*.part.flac` until it is
//! complete; the next start offers to transcribe what a crash left behind.
//! Nothing here deletes a recording that has any sound in it.

use super::capture::{self, Block, Message, Source};
use super::coordinator::{self, Event};
use super::{mic, state};
use crate::core::audio::SAMPLE_RATE;
use crate::core::config::{ensure_private_dir, open_private, Config, Engine, OutputMode};
use crate::core::decode::{self, Strictness};
use crate::core::errors::{user_message, LocalError};
use crate::core::flac;
use crate::core::recording::{Mixer, Resampler, Track, DELAY};
use crate::platform::{self, computer_sound, overlay};
use anyhow::{Context, Result};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const PART: &str = ".part.flac";
/// How often devices are checked and sound is forced to the disk.
const CHECK: Duration = Duration::from_secs(5);
/// A longer gap between two rounds means that the computer slept.
const SLEPT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Idle,
    /// The question before recording is on screen.
    Asking,
    Recording,
    Paused,
    Saving,
}

static PHASE: AtomicU8 = AtomicU8::new(Phase::Idle as u8);
static CONTROL: Mutex<Option<Sender<Message>>> = Mutex::new(None);

pub fn phase() -> Phase {
    match PHASE.load(Ordering::SeqCst) {
        x if x == Phase::Asking as u8 => Phase::Asking,
        x if x == Phase::Recording as u8 => Phase::Recording,
        x if x == Phase::Paused as u8 => Phase::Paused,
        x if x == Phase::Saving as u8 => Phase::Saving,
        _ => Phase::Idle,
    }
}

/// True while the devices are open.
pub fn active() -> bool {
    matches!(phase(), Phase::Recording | Phase::Paused)
}

fn set_phase(phase: Phase) {
    PHASE.store(phase as u8, Ordering::SeqCst);
    state::bump();
}

fn control(message: Message) {
    if let Some(tx) = CONTROL.lock().unwrap().as_ref() {
        let _ = tx.send(message);
    }
}

/// Asks, then records until `stop`. Returns at once.
pub fn start() {
    let idle = PHASE.compare_exchange(
        Phase::Idle as u8,
        Phase::Asking as u8,
        Ordering::SeqCst,
        Ordering::SeqCst,
    );
    if idle.is_err() {
        return;
    }
    state::bump();
    // Ends every path, a panic included, so the menu never gets stuck.
    struct Done;
    impl Drop for Done {
        fn drop(&mut self) {
            if let Ok(mut control) = CONTROL.lock() {
                *control = None;
            }
            set_phase(Phase::Idle);
        }
    }
    let spawned = std::thread::Builder::new()
        .name("hlas-meeting".into())
        .spawn(|| {
            let _done = Done;
            if let Err(e) = run() {
                log::error!("meeting recording failed: {e:#}");
                say(&user_message(&e), true, 10);
            }
        });
    if let Err(e) = spawned {
        log::error!("meeting thread failed: {e}");
        set_phase(Phase::Idle);
    }
}

pub fn stop() {
    control(Message::Stop);
}

pub fn toggle_pause() {
    control(Message::Pause);
}

/// The menu item and `hlas --meeting`: one control starts and stops.
pub fn toggle() {
    if active() {
        stop();
    } else {
        start();
    }
}

/// Hlas quits. The recording stays on disk and the next start offers it.
pub fn shutdown() {
    control(Message::Quit);
    let began = Instant::now();
    while matches!(phase(), Phase::Recording | Phase::Paused | Phase::Saving)
        && began.elapsed() < Duration::from_secs(5)
    {
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub fn folder() -> Result<PathBuf> {
    let dir = Config::dir()?.join("Meetings");
    ensure_private_dir(&dir)?;
    Ok(dir)
}

fn say(text: &str, error: bool, seconds: u64) {
    overlay::show_for(
        super::events::Pill::Message {
            text: text.into(),
            error,
        },
        Duration::from_secs(seconds),
    );
}

/// Where the audio goes when the recording stops. Part of the question, so
/// nothing leaves the computer without a yes.
fn destination(cfg: &Config) -> &'static str {
    match cfg.engine {
        Engine::Local => "Hlas transcribes it on this computer.",
        Engine::HlasCloud => "Hlas then sends the whole recording to Hlas Cloud for transcription.",
        Engine::Groq => "Hlas then sends the whole recording to Groq for transcription. Groq may charge for it.",
        Engine::OpenAI => "Hlas then sends the whole recording to OpenAI for transcription. OpenAI may charge for it.",
        Engine::Gemini => "Hlas then sends the whole recording to Google for transcription. Google may charge for it.",
    }
}

fn question(cfg: &Config) -> String {
    let sources = if cfg.meeting_computer_sound {
        "your microphone and everything this computer plays"
    } else {
        "your microphone"
    };
    format!(
        "Record a meeting?\n\nHlas records {sources}. Get everyone's permission first.\n\n\
         Stop it in the Hlas menu. {} The audio stays in the Meetings folder until you delete it.",
        destination(cfg)
    )
}

/// The settings the meeting was agreed to, for its transcription.
fn session_config() -> Config {
    let mut cfg = state::config().for_dictation();
    // Smart text rewrites a message, not a conversation.
    cfg.output_mode = OutputMode::Transcript;
    cfg
}

fn run() -> Result<()> {
    let cfg = session_config();
    let fake = std::env::var_os("HLAS_FAKE_AUDIO").map(PathBuf::from);
    if fake.is_none() && !platform::confirm(&question(&cfg), "Record") {
        return Ok(());
    }
    let (tx, rx) = crossbeam_channel::unbounded();
    let mut devices = Devices::open(&cfg, fake, tx.clone())?;
    let dir = folder()?;
    let part = free_name(
        &dir,
        &chrono::Local::now()
            .format("Meeting %Y-%m-%d %H.%M")
            .to_string(),
    );
    let file = open_private(OpenOptions::new().write(true).create_new(true), &part)
        .context("cannot create the recording")?;
    let mut recorder = Recorder::new(file, devices.tracks(), Instant::now())?;
    let _awake = platform::stay_awake();
    *CONTROL.lock().unwrap() = Some(tx);
    set_phase(Phase::Recording);
    log::info!("meeting recording started ({} tracks)", devices.tracks());
    let note = if devices.computer_failed {
        "Recording the microphone only. The computer sound is not available."
    } else {
        "Recording the meeting. Stop it in the Hlas menu."
    };
    say(note, false, 5);

    let ended = record(&rx, &mut recorder, &mut devices);
    drop(devices);
    set_phase(Phase::Saving);
    // Blocks that were on their way when the devices closed.
    for message in rx.try_iter() {
        if let Message::Block(block) = message {
            recorder.add(block)?;
        }
    }
    let received = recorder.mixer.received;
    let finished = recorder.finish(Instant::now());
    if let Err(e) = ended.as_ref().and(finished.as_ref()) {
        // A full disk, for example. The next start repairs what was written.
        log::error!("meeting recording stopped early: {e:#}");
        say(
            "The recording stopped because the disk refused it. Hlas kept what it had and offers it at the next start.",
            true,
            15,
        );
        return Ok(());
    }
    let (quit, seconds) = (ended?, finished?);
    log::info!("meeting recording ended: {seconds:.0} s, received {received:?}");
    if quit {
        return Ok(());
    }
    if received == [false, false] {
        // Only the silence that Hlas itself wrote.
        std::fs::remove_file(&part)?;
        return Err(LocalError::NothingRecorded.into());
    }
    let path = complete(&part)?;
    coordinator::send(Event::Meeting { path, cfg });
    Ok(())
}

/// Until Stop (false) or Quit (true).
fn record(rx: &Receiver<Message>, recorder: &mut Recorder, devices: &mut Devices) -> Result<bool> {
    let mut last = Instant::now();
    let mut checked = last;
    // When the last block that was mixed in had arrived.
    let mut heard = last;
    loop {
        let message = rx.recv_timeout(Duration::from_millis(100));
        let now = Instant::now();
        if now - last > SLEPT {
            recorder.clock.skip(now - last);
        }
        last = now;
        match message {
            Ok(Message::Block(block)) => {
                heard = block.at;
                recorder.add(block)?;
            }
            Ok(Message::Pause) => {
                let paused = recorder.clock.toggle(now);
                set_phase(if paused {
                    Phase::Paused
                } else {
                    Phase::Recording
                });
            }
            Ok(Message::Stop) => return Ok(false),
            Ok(Message::Quit) => return Ok(true),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Ok(false),
        }
        // After a slow disk write, blocks still wait here. Writing up to now
        // before they are mixed in would put silence in their place.
        recorder.write_due(if rx.is_empty() { now } else { heard })?;
        if now - checked >= CHECK {
            checked = now;
            recorder.sync()?;
            for track in devices.check() {
                recorder.resamplers[track as usize] = None;
            }
        }
    }
}

struct Devices {
    wanted: String,
    fake: bool,
    computer: Option<Source>,
    computer_failed: bool,
    microphone: Option<Source>,
    /// Said once per loss, not every five seconds.
    warned: bool,
    tx: Sender<Message>,
}

impl Devices {
    fn open(cfg: &Config, fake: Option<PathBuf>, tx: Sender<Message>) -> Result<Devices> {
        let is_fake = fake.is_some();
        let microphone = match fake {
            Some(path) => capture::open_file(path, tx.clone())?,
            None => mic::open_for_meeting(&cfg.input_device, tx.clone())?,
        };
        let mut computer = None;
        let mut computer_failed = false;
        if cfg.meeting_computer_sound && !is_fake {
            match computer_sound::open(tx.clone()) {
                Ok(source) => computer = Some(source),
                Err(e) => {
                    log::warn!("computer sound unavailable: {e:#}");
                    computer_failed = true;
                }
            }
        }
        Ok(Devices {
            wanted: cfg.input_device.clone(),
            fake: is_fake,
            computer,
            computer_failed,
            microphone: Some(microphone),
            warned: false,
            tx,
        })
    }

    fn tracks(&self) -> usize {
        1 + usize::from(self.computer.is_some())
    }

    /// Reopens a device that was unplugged, and follows the user to another
    /// default one: headphones plugged in during a call. Returns the tracks
    /// that changed.
    fn check(&mut self) -> Vec<Track> {
        let mut changed = Vec::new();
        if self.fake {
            return changed;
        }
        let moved = |s: &Source, now: Option<String>| s.lost() || now.is_some_and(|n| n != s.name);
        if self
            .microphone
            .as_ref()
            .is_none_or(|s| moved(s, mic::current_name(&self.wanted)))
        {
            // Close first: some drivers allow one client.
            self.microphone = None;
            match mic::open_for_meeting(&self.wanted, self.tx.clone()) {
                Ok(source) => {
                    self.microphone = Some(source);
                    self.warned = false;
                }
                Err(e) if !self.warned => {
                    self.warned = true;
                    log::warn!("meeting microphone lost: {e:#}");
                    say(
                        "The microphone disconnected. The recording goes on and Hlas reconnects when it is back.",
                        true,
                        8,
                    );
                }
                Err(_) => {}
            }
            changed.push(Track::Microphone);
        }
        if let Some(source) = &self.computer {
            if moved(source, computer_sound::current_name()) {
                // Keep the old one until a new one opens, so it is tried again.
                if let Ok(source) = computer_sound::open(self.tx.clone()) {
                    self.computer = Some(source);
                    changed.push(Track::Computer);
                }
            }
        }
        changed
    }
}

/// Recorded time, without pauses.
struct Clock {
    start: Instant,
    paused: Duration,
    since: Option<Instant>,
}

impl Clock {
    fn toggle(&mut self, now: Instant) -> bool {
        match self.since.take() {
            Some(since) => self.paused += now.saturating_duration_since(since),
            None => self.since = Some(now),
        }
        self.since.is_some()
    }

    fn skip(&mut self, gap: Duration) {
        if self.since.is_none() {
            self.paused += gap;
        }
    }

    fn position(&self, at: Instant) -> i64 {
        let at = self.since.map_or(at, |since| at.min(since));
        let elapsed = at
            .saturating_duration_since(self.start)
            .saturating_sub(self.paused);
        (elapsed.as_secs_f64() * SAMPLE_RATE as f64) as i64
    }
}

struct Recorder {
    clock: Clock,
    mixer: Mixer,
    resamplers: [Option<(usize, Resampler)>; 2],
    writer: flac::Writer<File>,
    written: usize,
}

impl Recorder {
    fn new(file: File, tracks: usize, start: Instant) -> Result<Recorder> {
        Ok(Recorder {
            clock: Clock {
                start,
                paused: Duration::ZERO,
                since: None,
            },
            mixer: Mixer::new(tracks),
            resamplers: [None, None],
            writer: flac::Writer::new(file)?,
            written: 0,
        })
    }

    fn add(&mut self, block: Block) -> Result<()> {
        if self.clock.since.is_some() {
            return Ok(());
        }
        let slot = &mut self.resamplers[block.track as usize];
        if slot.as_ref().is_none_or(|(rate, _)| *rate != block.rate) {
            *slot = Some((block.rate, Resampler::new(block.rate)?));
        }
        let (_, resampler) = slot.as_mut().expect("resampler");
        let samples = resampler.push(block.mono)?;
        self.mixer
            .add(block.track, &samples, self.clock.position(block.at));
        Ok(())
    }

    fn write_due(&mut self, now: Instant) -> Result<()> {
        let samples = self.mixer.take(self.clock.position(now) - DELAY);
        self.write(&samples)
    }

    fn write(&mut self, samples: &[f32]) -> Result<()> {
        self.writer.write(samples)?;
        self.written += samples.len();
        Ok(())
    }

    /// Survives a power cut, not only a crash of Hlas.
    fn sync(&mut self) -> Result<()> {
        Ok(self.writer.get_mut().sync_data()?)
    }

    /// Returns the length in seconds.
    fn finish(mut self, now: Instant) -> Result<f64> {
        let samples = self.mixer.finish(self.clock.position(now));
        self.write(&samples)?;
        self.writer.finish()?.sync_all()?;
        Ok(self.written as f64 / SAMPLE_RATE as f64)
    }
}

/// `<name>.part.flac`, numbered when that minute already has a recording.
fn free_name(dir: &Path, name: &str) -> PathBuf {
    (1..)
        .map(|n| {
            if n == 1 {
                name.to_string()
            } else {
                format!("{name} ({n})")
            }
        })
        .find(|name| {
            !dir.join(format!("{name}{PART}")).exists()
                && !dir.join(format!("{name}.flac")).exists()
        })
        .map(|name| dir.join(format!("{name}{PART}")))
        .expect("a free name")
}

/// Drops `.part` from the name of a finished recording.
fn complete(part: &Path) -> Result<PathBuf> {
    let name = part.file_name().unwrap_or_default().to_string_lossy();
    let path = part.with_file_name(format!("{}.flac", name.trim_end_matches(PART)));
    std::fs::rename(part, &path)?;
    Ok(path)
}

/// Writes the whole frames of an interrupted recording to a complete file.
/// Returns it with its length, or None when nothing was recorded yet.
fn repair(part: &Path) -> Result<Option<(PathBuf, f64)>> {
    let tmp = part.with_extension("tmp");
    let file = open_private(
        OpenOptions::new().write(true).create(true).truncate(true),
        &tmp,
    )?;
    let mut writer = flac::Writer::new(file)?;
    let mut samples = 0;
    let decoded = decode::stream_file(part, &AtomicBool::new(false), Strictness::Lenient, |pcm| {
        samples += pcm.len();
        Ok(writer.write(&pcm)?)
    });
    writer.finish()?.sync_all()?;
    if samples < SAMPLE_RATE {
        std::fs::remove_file(&tmp)?;
        if let Err(e) = decoded {
            log::warn!("interrupted recording not readable: {e}");
        }
        return Ok(None);
    }
    // The original goes only after its complete copy is in place.
    std::fs::rename(&tmp, part)?;
    Ok(Some((complete(part)?, samples as f64 / SAMPLE_RATE as f64)))
}

/// At startup: offers to transcribe recordings that a crash, a shutdown or
/// Quit cut off. Call before anything can start a new recording.
pub fn recover() {
    let Ok(dir) = Config::dir().map(|d| d.join("Meetings")) else {
        return;
    };
    let parts: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.to_string_lossy().ends_with(PART))
        .collect();
    if parts.is_empty() {
        return;
    }
    std::thread::spawn(move || {
        for part in parts {
            match repair(&part) {
                Ok(Some((path, seconds))) => {
                    log::info!("recovered a meeting recording of {seconds:.0} s");
                    let cfg = session_config();
                    let text = format!(
                        "Hlas closed during a meeting. The recording is saved, {}.\n\nTranscribe it now? {}",
                        length(seconds),
                        destination(&cfg)
                    );
                    if platform::confirm(&text, "Transcribe") {
                        coordinator::send(Event::Meeting { path, cfg });
                    }
                }
                Ok(None) => {}
                Err(e) => log::error!("meeting recovery failed: {e:#}"),
            }
        }
    });
}

fn length(seconds: f64) -> String {
    match (seconds / 60.0).round() as u64 {
        0 | 1 => "about a minute".into(),
        n => format!("{n} minutes"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hlas-meeting-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        dir
    }

    fn block(track: Track, value: f32, at: Instant) -> Block {
        Block {
            track,
            mono: vec![value; 4800],
            rate: 48_000,
            at,
        }
    }

    /// Ten seconds of both tracks with a pause from second 4 to 6.
    fn recorded(part: &Path) -> Recorder {
        let start = Instant::now();
        let mut r = Recorder::new(File::create(part).unwrap(), 2, start).unwrap();
        for i in 1..=100u64 {
            let now = start + Duration::from_millis(100 * i);
            if i == 40 || i == 60 {
                r.clock.toggle(now);
            }
            r.add(block(Track::Microphone, 0.2, now)).unwrap();
            r.add(block(Track::Computer, 0.2, now)).unwrap();
            r.write_due(now).unwrap();
        }
        r
    }

    fn decoded(path: &Path) -> Vec<f32> {
        decode::decode_file(path, &AtomicBool::new(false)).unwrap()
    }

    #[test]
    fn a_pause_leaves_no_gap_and_both_tracks_are_heard() {
        let dir = temp("pause");
        let part = free_name(&dir, "Meeting");
        let r = recorded(&part);
        let end = r.clock.start + Duration::from_secs(10);
        let seconds = r.finish(end).unwrap();
        assert!((seconds - 8.0).abs() < 0.2, "{seconds}");
        let path = complete(&part).unwrap();
        assert_eq!(path, dir.join("Meeting.flac"));
        assert!((decode::duration(&path).unwrap() - seconds).abs() < 0.01);
        let pcm = decoded(&path);
        let quiet = pcm[4000..pcm.len() - 4000]
            .iter()
            .filter(|v| (**v - 0.288).abs() > 0.03)
            .count();
        // One block of 100 ms is dropped at the pause, the rest joins up.
        assert!(quiet < 3200, "{quiet} samples off");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_killed_recording_is_repaired() {
        let dir = temp("killed");
        let part = free_name(&dir, "Meeting");
        drop(recorded(&part));
        // The process died in the middle of a write.
        let bytes = std::fs::read(&part).unwrap();
        std::fs::write(&part, &bytes[..bytes.len() - 5]).unwrap();
        let (path, seconds) = repair(&part).unwrap().unwrap();
        assert!(seconds > 5.5, "{seconds}");
        assert!(!part.exists());
        assert!((decode::duration(&path).unwrap() - seconds).abs() < 0.01);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);

        // Killed before the first frame: nothing to offer, nothing deleted.
        let empty = free_name(&dir, "Empty");
        drop(Recorder::new(File::create(&empty).unwrap(), 1, Instant::now()).unwrap());
        assert!(repair(&empty).unwrap().is_none());
        assert!(empty.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_slow_disk_write_loses_no_sound() {
        let dir = temp("slow");
        let part = free_name(&dir, "Meeting");
        let (tx, rx) = crossbeam_channel::unbounded();
        // The writer was stuck for five seconds while blocks kept coming.
        let start = Instant::now() - Duration::from_secs(5);
        for i in 1..=50 {
            let at = start + Duration::from_millis(100 * i);
            tx.send(Message::Block(block(Track::Microphone, 0.2, at)))
                .unwrap();
        }
        tx.send(Message::Stop).unwrap();
        let mut devices = Devices {
            wanted: String::new(),
            fake: true,
            computer: None,
            computer_failed: false,
            microphone: None,
            warned: false,
            tx,
        };
        let mut r = Recorder::new(File::create(&part).unwrap(), 1, start).unwrap();
        assert!(!record(&rx, &mut r, &mut devices).unwrap());
        // The backlog goes to the disk on the way, not only at the end.
        assert!(r.written > 3 * SAMPLE_RATE, "{} written", r.written);
        r.finish(start + Duration::from_secs(5)).unwrap();
        let pcm = decoded(&complete(&part).unwrap());
        let loud = pcm.iter().filter(|v| v.abs() > 0.1).count();
        assert!(loud > 4 * SAMPLE_RATE + SAMPLE_RATE / 2, "{loud} samples");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_sleeping_computer_does_not_record_hours_of_silence() {
        let start = Instant::now();
        let mut clock = Clock {
            start,
            paused: Duration::ZERO,
            since: None,
        };
        let hour = Duration::from_secs(3600);
        clock.skip(hour);
        let at = start + hour + Duration::from_secs(2);
        assert_eq!(clock.position(at), 2 * SAMPLE_RATE as i64);
        clock.toggle(at);
        assert_eq!(clock.position(at + hour), 2 * SAMPLE_RATE as i64);
    }

    #[test]
    fn two_recordings_in_a_minute_get_two_names() {
        let dir = temp("names");
        let first = free_name(&dir, "Meeting");
        File::create(&first).unwrap();
        let second = free_name(&dir, "Meeting");
        assert_ne!(first, second);
        complete(&first).unwrap();
        assert_eq!(free_name(&dir, "Meeting"), second);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_question_names_the_sources_and_the_provider() {
        let mut cfg = Config::default();
        assert!(question(&cfg).contains("everything this computer plays"));
        assert!(question(&cfg).contains("on this computer"));
        cfg.meeting_computer_sound = false;
        cfg.engine = Engine::Gemini;
        assert!(!question(&cfg).contains("computer plays"));
        assert!(question(&cfg).contains("Google"));
        assert!(question(&cfg).contains("permission"));
        cfg.offline_only = true;
        assert!(question(&cfg.for_dictation()).contains("on this computer"));
    }

    /// Records two seconds of whatever the computer plays. CI plays a tone
    /// into a virtual sound card first.
    #[test]
    #[ignore = "needs a sound card that is playing"]
    fn computer_sound_live() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let source = computer_sound::open(tx).unwrap();
        eprintln!("recording {:?}", source.name);
        assert_eq!(computer_sound::current_name().as_ref(), Some(&source.name));
        let began = Instant::now();
        let (mut frames, mut peak, mut rate) = (0, 0f32, 0);
        while began.elapsed() < Duration::from_secs(2) {
            if let Ok(Message::Block(b)) = rx.recv_timeout(Duration::from_millis(500)) {
                frames += b.mono.len();
                rate = b.rate;
                peak = b.mono.iter().fold(peak, |m, v| m.max(v.abs()));
            }
        }
        eprintln!("{frames} frames at {rate} Hz, peak {peak}");
        assert!(frames > rate, "less than a second of sound");
        assert!(peak > 0.01, "silence");
    }

    /// The whole recorder on real devices: microphone and computer sound.
    #[test]
    #[ignore = "needs a microphone and a sound card that is playing"]
    fn both_devices_live() {
        let dir = temp("live");
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut devices = Devices::open(&Config::default(), None, tx.clone()).unwrap();
        assert_eq!(devices.tracks(), 2);
        let part = free_name(&dir, "Live");
        let mut r = Recorder::new(File::create(&part).unwrap(), 2, Instant::now()).unwrap();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(8));
            let _ = tx.send(Message::Stop);
        });
        assert!(!record(&rx, &mut r, &mut devices).unwrap());
        assert_eq!(r.mixer.received, [true, true]);
        let seconds = r.finish(Instant::now()).unwrap();
        let pcm = decoded(&complete(&part).unwrap());
        let loud = pcm.iter().filter(|v| v.abs() > 0.01).count();
        eprintln!(
            "{seconds:.1} s, {loud} of {} samples above silence",
            pcm.len()
        );
        assert!((7.5..9.5).contains(&seconds), "{seconds}");
        assert!(loud > pcm.len() / 3);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
