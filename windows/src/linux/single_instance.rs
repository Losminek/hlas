//! One desktop instance per user session, and commands to it from
//! `hlas --toggle` and friends over a Unix socket (block 2A).
//!
//! - The directory is `$XDG_RUNTIME_DIR/hlas/`, or `/tmp/hlas-<uid>/` without
//!   a runtime dir. Mode 0700 and owned by us, or we refuse to use it.
//! - `lock` is held with `flock` for the life of the instance. A socket left
//!   behind by a crash is replaced only by whoever holds the lock.
//! - `hlas.sock` (mode 0600) takes one ASCII line per connection: `toggle`,
//!   `cancel`, `show` or `activated`. The answer is `ok` or `err <reason>`.
//!
//! Only those four words are ever acted on, and a rejected line is never
//! logged. Keys never travel over the socket: `--set-key` and activation
//! links write the keyring themselves.

use anyhow::{anyhow, bail, Context};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions, Permissions, TryLockError};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const LOCK_FILE: &str = "lock";
const SOCKET_FILE: &str = "hlas.sock";
/// Longest accepted command line, newline included.
pub const MAX_LINE: usize = 64;
/// How long the instance waits for a client to send its line.
const READ_TIMEOUT: Duration = Duration::from_secs(1);
/// How long a client waits for the socket of an instance that holds the
/// lock but may still be starting.
const CONNECT_WAIT: Duration = Duration::from_secs(3);
/// How long a client waits for the answer. The instance serves the socket
/// only after its coordinator runs, which can take a moment at startup.
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Toggle,
    Cancel,
    Show,
    Activated,
}

impl Command {
    pub fn as_str(self) -> &'static str {
        match self {
            Command::Toggle => "toggle",
            Command::Cancel => "cancel",
            Command::Show => "show",
            Command::Activated => "activated",
        }
    }

    /// Exact match only: no case folding, no surrounding whitespace.
    pub fn parse(word: &[u8]) -> Option<Command> {
        match word {
            b"toggle" => Some(Command::Toggle),
            b"cancel" => Some(Command::Cancel),
            b"show" => Some(Command::Show),
            b"activated" => Some(Command::Activated),
            _ => None,
        }
    }
}

/// `$XDG_RUNTIME_DIR/hlas`, or `/tmp/hlas-<uid>`, created and checked.
pub fn runtime_dir() -> anyhow::Result<PathBuf> {
    let uid = fs::metadata("/proc/self")
        .context("cannot read /proc/self to learn our user id")?
        .uid();
    resolve_dir(
        std::env::var_os("XDG_RUNTIME_DIR").as_deref(),
        Path::new("/tmp"),
        uid,
    )
}

fn resolve_dir(xdg: Option<&OsStr>, tmp: &Path, uid: u32) -> anyhow::Result<PathBuf> {
    let dir = match xdg.map(Path::new) {
        Some(base) if base.is_absolute() => base.join("hlas"),
        _ => tmp.join(format!("hlas-{uid}")),
    };
    ensure_private_dir(&dir, uid)?;
    Ok(dir)
}

/// Creates `dir` with mode 0700, or checks that an existing one is a real
/// directory (not a symlink) owned by `uid`, and tightens its mode to 0700.
fn ensure_private_dir(dir: &Path, uid: u32) -> anyhow::Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e).with_context(|| format!("cannot create {}", dir.display())),
    }
    let meta =
        fs::symlink_metadata(dir).with_context(|| format!("cannot read {}", dir.display()))?;
    if !meta.file_type().is_dir() {
        bail!("{} is not a directory", dir.display());
    }
    if meta.uid() != uid {
        bail!("{} belongs to another user", dir.display());
    }
    if meta.mode() & 0o777 != 0o700 {
        fs::set_permissions(dir, Permissions::from_mode(0o700))
            .with_context(|| format!("cannot restrict {}", dir.display()))?;
    }
    Ok(())
}

/// The running instance: holds the lock and owns the socket.
pub struct Instance {
    _lock: File,
    socket: PathBuf,
    listener: Option<UnixListener>,
}

/// `Ok(None)` means another instance holds the lock.
pub fn acquire() -> anyhow::Result<Option<Instance>> {
    acquire_in(&runtime_dir()?)
}

pub fn acquire_in(dir: &Path) -> anyhow::Result<Option<Instance>> {
    let lock_path = dir.join(LOCK_FILE);
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(&lock_path)
        .with_context(|| format!("cannot open {}", lock_path.display()))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(None),
        Err(TryLockError::Error(e)) => {
            return Err(e).with_context(|| format!("cannot lock {}", lock_path.display()))
        }
    }
    let socket = dir.join(SOCKET_FILE);
    // We hold the lock, so a socket that is still there was left by an
    // instance that died without cleaning up.
    match fs::remove_file(&socket) {
        Ok(()) => log::info!("replaced a stale instance socket"),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("cannot remove {}", socket.display())),
    }
    let listener =
        UnixListener::bind(&socket).with_context(|| format!("cannot bind {}", socket.display()))?;
    fs::set_permissions(&socket, Permissions::from_mode(0o600))
        .with_context(|| format!("cannot restrict {}", socket.display()))?;
    Ok(Some(Instance {
        _lock: lock,
        socket,
        listener: Some(listener),
    }))
}

impl Instance {
    /// Answers commands on a thread of its own. Connections queued before
    /// this call (a `--toggle` during startup) are served once it runs.
    pub fn serve(&mut self, handler: impl Fn(Command) + Send + 'static) -> anyhow::Result<()> {
        let listener = self
            .listener
            .take()
            .ok_or_else(|| anyhow!("the instance socket is already served"))?;
        std::thread::Builder::new()
            .name("hlas-socket".into())
            .spawn(move || {
                for conn in listener.incoming() {
                    match conn {
                        Ok(stream) => handle(stream, &handler),
                        Err(e) => log::warn!("instance socket accept failed: {e}"),
                    }
                }
            })
            .context("cannot start the socket thread")?;
        Ok(())
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        // Still under the lock, which is released right after this.
        let _ = fs::remove_file(&self.socket);
    }
}

fn handle(mut stream: UnixStream, handler: &impl Fn(Command)) {
    let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
    let _ = stream.set_write_timeout(Some(READ_TIMEOUT));
    let command =
        read_line(&mut stream).and_then(|line| Command::parse(&line).ok_or("unknown command"));
    let reply = match command {
        Ok(command) => {
            log::info!("instance socket: {}", command.as_str());
            handler(command);
            "ok\n".to_string()
        }
        Err(reason) => {
            // Never log the line itself: it is untrusted and could be a key
            // someone pasted into the wrong place.
            log::warn!("instance socket: rejected a line ({reason})");
            format!("err {reason}\n")
        }
    };
    let _ = stream.write_all(reply.as_bytes());
}

/// Reads one line of at most `MAX_LINE` bytes, newline included. A line may
/// also end where the client shuts down its side. Returns it without the
/// newline; anything after the first newline is ignored.
fn read_line(stream: &mut impl Read) -> Result<Vec<u8>, &'static str> {
    let mut buf = [0u8; MAX_LINE];
    let mut len = 0;
    loop {
        if let Some(end) = buf[..len].iter().position(|&b| b == b'\n') {
            return Ok(buf[..end].to_vec());
        }
        if len == buf.len() {
            return Err("line too long");
        }
        match stream.read(&mut buf[len..]) {
            Ok(0) if len == 0 => return Err("empty line"),
            Ok(0) => return Ok(buf[..len].to_vec()),
            Ok(n) => len += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Err("timeout")
            }
            Err(_) => return Err("read failed"),
        }
    }
}

/// Sends a command to the running instance and waits for its answer.
pub fn send(command: Command) -> anyhow::Result<()> {
    send_in(&runtime_dir()?, command, CONNECT_WAIT)
}

pub fn send_in(dir: &Path, command: Command, connect_wait: Duration) -> anyhow::Result<()> {
    let socket = dir.join(SOCKET_FILE);
    let began = Instant::now();
    let mut stream = loop {
        match UnixStream::connect(&socket) {
            Ok(stream) => break stream,
            Err(e) if began.elapsed() >= connect_wait => {
                return Err(e).context("Hlas is running but its socket does not answer");
            }
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    };
    stream.set_read_timeout(Some(REPLY_TIMEOUT))?;
    stream.set_write_timeout(Some(REPLY_TIMEOUT))?;
    stream.write_all(format!("{}\n", command.as_str()).as_bytes())?;
    let mut reply = String::new();
    stream
        .take(MAX_LINE as u64)
        .read_to_string(&mut reply)
        .context("no answer from the running Hlas")?;
    match reply.trim_end_matches('\n') {
        "ok" => Ok(()),
        other => match other.strip_prefix("err ") {
            Some(reason) => bail!("the running Hlas refused {}: {reason}", command.as_str()),
            None => bail!("unexpected answer from the running Hlas"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{mpsc, Mutex};

    /// A fresh directory standing in for `$XDG_RUNTIME_DIR` (and for /tmp).
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> TempDir {
            static N: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "hlas-test-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
            TempDir(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn uid() -> u32 {
        fs::metadata("/proc/self").unwrap().uid()
    }

    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().mode() & 0o777
    }

    fn private_dir(tmp: &TempDir) -> PathBuf {
        resolve_dir(Some(tmp.0.as_os_str()), Path::new("/nonexistent"), uid()).unwrap()
    }

    /// Sends raw bytes and returns the raw answer.
    fn raw(dir: &Path, bytes: &[u8]) -> String {
        let mut stream = UnixStream::connect(dir.join(SOCKET_FILE)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        // The server may answer and close before reading everything.
        let _ = stream.write_all(bytes);
        let mut reply = String::new();
        let _ = stream.read_to_string(&mut reply);
        reply
    }

    fn serving(dir: &Path) -> (Instance, mpsc::Receiver<Command>) {
        let mut instance = acquire_in(dir).unwrap().expect("lock is free");
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        instance
            .serve(move |c| tx.lock().unwrap().send(c).unwrap())
            .unwrap();
        (instance, rx)
    }

    #[test]
    fn parses_only_the_four_commands() {
        for c in [
            Command::Toggle,
            Command::Cancel,
            Command::Show,
            Command::Activated,
        ] {
            assert_eq!(Command::parse(c.as_str().as_bytes()), Some(c));
        }
        for bad in [
            &b""[..],
            b"Toggle",
            b" toggle",
            b"toggle ",
            b"toggle\r",
            b"set-key groq",
            b"quit",
            b"toggle\0",
        ] {
            assert_eq!(Command::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn reads_one_bounded_line() {
        assert_eq!(read_line(&mut &b"toggle\n"[..]), Ok(b"toggle".to_vec()));
        assert_eq!(
            read_line(&mut &b"cancel\nshow\n"[..]),
            Ok(b"cancel".to_vec())
        );
        assert_eq!(read_line(&mut &b"show"[..]), Ok(b"show".to_vec()));
        assert_eq!(read_line(&mut &b""[..]), Err("empty line"));
        let longest = [b'a'; MAX_LINE - 1];
        let mut ok = longest.to_vec();
        ok.push(b'\n');
        assert_eq!(read_line(&mut &ok[..]), Ok(longest.to_vec()));
        let too_long = [b'a'; MAX_LINE + 10];
        assert_eq!(read_line(&mut &too_long[..]), Err("line too long"));
    }

    #[test]
    fn runtime_dir_is_private_and_ours() {
        let tmp = TempDir::new();
        let dir = private_dir(&tmp);
        assert_eq!(dir, tmp.0.join("hlas"));
        assert_eq!(mode(&dir), 0o700);

        // A too-open directory of ours is tightened.
        fs::set_permissions(&dir, Permissions::from_mode(0o755)).unwrap();
        assert_eq!(private_dir(&tmp), dir);
        assert_eq!(mode(&dir), 0o700);

        // Without (or with a relative) XDG_RUNTIME_DIR: <tmp>/hlas-<uid>.
        let fallback = tmp.0.join(format!("hlas-{}", uid()));
        assert_eq!(resolve_dir(None, &tmp.0, uid()).unwrap(), fallback);
        assert_eq!(
            resolve_dir(Some(OsStr::new("relative")), &tmp.0, uid()).unwrap(),
            fallback
        );
        assert_eq!(mode(&fallback), 0o700);

        // Someone else's directory is refused (pretend to be another uid).
        assert!(resolve_dir(None, &tmp.0, uid() + 1).is_err());
    }

    #[test]
    fn symlink_or_file_in_place_of_the_dir_is_refused() {
        let tmp = TempDir::new();
        let target = tmp.0.join("elsewhere");
        fs::create_dir(&target).unwrap();
        std::os::unix::fs::symlink(&target, tmp.0.join(format!("hlas-{}", uid()))).unwrap();
        assert!(resolve_dir(None, &tmp.0, uid()).is_err());

        fs::write(tmp.0.join("hlas"), b"").unwrap();
        assert!(resolve_dir(Some(tmp.0.as_os_str()), &tmp.0, uid()).is_err());
    }

    #[test]
    fn socket_is_private_and_only_one_instance_runs() {
        let tmp = TempDir::new();
        let dir = private_dir(&tmp);
        let first = acquire_in(&dir).unwrap().expect("lock is free");
        assert_eq!(mode(&dir.join(SOCKET_FILE)), 0o600);
        assert_eq!(mode(&dir.join(LOCK_FILE)), 0o600);
        // flock locks belong to the open file, so a second open conflicts
        // even inside this process.
        assert!(acquire_in(&dir).unwrap().is_none());
        drop(first);
        assert!(!dir.join(SOCKET_FILE).exists(), "socket removed on exit");
        assert!(acquire_in(&dir).unwrap().is_some());
    }

    #[test]
    fn stale_socket_is_replaced_only_under_the_lock() {
        let tmp = TempDir::new();
        let dir = private_dir(&tmp);
        // A crashed instance: the socket file stays, nobody listens.
        drop(UnixListener::bind(dir.join(SOCKET_FILE)).unwrap());
        assert!(dir.join(SOCKET_FILE).exists());
        assert!(send_in(&dir, Command::Toggle, Duration::from_millis(100)).is_err());
        let (_instance, rx) = serving(&dir);
        send_in(&dir, Command::Toggle, Duration::from_secs(1)).unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(Command::Toggle));

        // While the lock is held, a second start leaves the socket alone.
        assert!(acquire_in(&dir).unwrap().is_none());
        send_in(&dir, Command::Cancel, Duration::from_secs(1)).unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(Command::Cancel));
    }

    #[test]
    fn server_runs_known_commands_and_rejects_the_rest() {
        let tmp = TempDir::new();
        let dir = private_dir(&tmp);
        let (_instance, rx) = serving(&dir);

        for c in [Command::Show, Command::Activated] {
            send_in(&dir, c, Duration::from_secs(1)).unwrap();
            assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(c));
        }
        assert_eq!(raw(&dir, b"toggle\n"), "ok\n");
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(Command::Toggle));

        assert_eq!(raw(&dir, b"rm -rf /\n"), "err unknown command\n");
        assert_eq!(raw(&dir, b"TOGGLE\n"), "err unknown command\n");
        assert_eq!(raw(&dir, &[b'x'; 200]), "err line too long\n");
        let mut long = vec![b'a'; MAX_LINE];
        long.extend_from_slice(b"toggle\n");
        assert_eq!(raw(&dir, &long), "err line too long\n");
        assert!(
            rx.recv_timeout(Duration::from_millis(200)).is_err(),
            "nothing rejected was run"
        );
    }

    #[test]
    fn silent_client_times_out() {
        let tmp = TempDir::new();
        let dir = private_dir(&tmp);
        let (_instance, rx) = serving(&dir);
        let mut stream = UnixStream::connect(dir.join(SOCKET_FILE)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream.write_all(b"tog").unwrap();
        let mut reply = String::new();
        let _ = stream.read_to_string(&mut reply);
        assert_eq!(reply, "err timeout\n");
        assert!(rx.try_recv().is_err());
        // The server still answers the next client.
        send_in(&dir, Command::Toggle, Duration::from_secs(1)).unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(Command::Toggle));
    }

    #[test]
    fn no_instance_means_send_fails() {
        let tmp = TempDir::new();
        let dir = private_dir(&tmp);
        assert!(send_in(&dir, Command::Toggle, Duration::from_millis(100)).is_err());
    }
}
