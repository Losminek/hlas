//! Startup: CLI mode, commands for a running instance (block 2A), or the
//! desktop app (blocks 2A and 2C).
//!
//! - `hlas` starts the desktop app, or asks a running one to show itself.
//! - `hlas --toggle` / `--cancel` go to the running instance over its socket.
//!   With none running, `--toggle` starts the app and then starts dictating,
//!   so the first press of the desktop shortcut launches Hlas.
//! - `hlas --set-key <account>` reads a key from stdin (never argv, which
//!   lands in shell history and `ps`); `--clear-key <account>` removes it.
//! - `hlas hlas://activate?key=...` stores a Hlas Cloud licence.

use super::overlay::{self, Pill};
use super::single_instance::{self, Command, Instance};
use super::{autostart, tray};
use crate::app::coordinator::{self, Event};
use crate::app::{cli, engine, keystore, logging, state};
use crate::core::config::{Config, Engine};
use std::io::{IsTerminal, Read};
use std::time::Duration;

/// Longest key accepted on stdin. Real keys are well under 200 bytes.
const MAX_KEY: usize = 4096;

pub fn main() -> i32 {
    let args: Vec<String> = std::env::args().collect();
    if cli::wants_cli(&args) {
        return cli::run(&args);
    }
    if has(&args, "--set-key") {
        return set_key(value(&args, "--set-key"));
    }
    if has(&args, "--clear-key") {
        return clear_key(value(&args, "--clear-key"));
    }
    // A typo must not start the whole desktop app instead.
    if let Some(unknown) = unknown_option(&args) {
        eprintln!("hlas: unknown option {unknown}, see --help");
        return 2;
    }

    // `hlas://activate?key=...` from the page shown after payment. The key
    // goes straight into the keyring, which both instances read.
    let link_key = args
        .iter()
        .find_map(|a| crate::core::cloud::key_from_activation_url(a));
    if let Some(key) = &link_key {
        if let Err(e) = keystore::set_key(keystore::HLAS_CLOUD, key) {
            eprintln!("hlas: {}", store_error("store the Hlas Cloud licence", &e));
            return 1;
        }
    }
    let activated = link_key.is_some();

    let request = if has(&args, "--toggle") {
        Some(Command::Toggle)
    } else if has(&args, "--cancel") {
        Some(Command::Cancel)
    } else {
        None
    };

    let instance = match single_instance::acquire() {
        Ok(Some(instance)) => instance,
        Ok(None) => {
            let command = match request {
                Some(command) => command,
                None if activated => Command::Activated,
                None => Command::Show,
            };
            return match single_instance::send(command) {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("hlas: {e:#}");
                    1
                }
            };
        }
        Err(e) => {
            eprintln!("hlas: cannot check for a running Hlas: {e:#}");
            return 1;
        }
    };
    if request == Some(Command::Cancel) {
        // Nothing records, so there is nothing to cancel. Starting the app
        // from a cancel shortcut would only surprise.
        eprintln!("hlas: Hlas is not running, nothing to cancel");
        return 0;
    }
    run_desktop(instance, request == Some(Command::Toggle), activated)
}

fn run_desktop(mut instance: Instance, toggle: bool, activated: bool) -> i32 {
    logging::init();
    log::info!("Hlas for Linux {} starting", env!("CARGO_PKG_VERSION"));

    let config = Config::load();
    state::init(config.clone());
    // No `engine::model::migrate_legacy` here: it moves the model out of the
    // Windows roaming profile, where 0.1.0 kept it. Linux never had that.
    if activated {
        state::update_config(|c| c.engine = Engine::HlasCloud);
    }
    // Launch at login must point at this binary, wherever it was installed.
    if autostart::is_enabled() {
        if let Err(e) = autostart::set(true) {
            log::warn!("could not refresh launch at login: {e}");
        }
    }

    overlay::start();
    coordinator::start(config.hotkey_vk);
    // Queue the launching --toggle before the socket serves anything, so a
    // --cancel sent meanwhile lands after it instead of being dropped as idle.
    if toggle {
        coordinator::send(Event::Toggle);
    }
    if let Err(e) = instance.serve(on_command) {
        log::error!("{e:#}, --toggle will not reach this instance");
    }
    if activated {
        log::info!("Hlas Cloud licence activated from link");
        notify("Hlas Cloud is active.");
    }

    match tray::run() {
        Ok(()) => {}
        Err(e) => {
            // GNOME without the AppIndicator extension has no tray. Dictation
            // still works from the shortcut, so keep running until SIGTERM or
            // SIGINT, whose default action ends the process. The lock goes
            // with it; the next start replaces the socket file.
            log::warn!("no tray ({e:#}), running without one until SIGTERM or SIGINT");
            loop {
                std::thread::park();
            }
        }
    }
    engine::local::unload_now();
    log::info!("Hlas quit");
    drop(instance);
    0
}

/// What the instance does with a command from another `hlas` process.
fn on_command(command: Command) {
    match command {
        Command::Toggle => coordinator::send(Event::Toggle),
        Command::Cancel => coordinator::send(Event::Cancel),
        Command::Show => notify("Hlas is already running."),
        Command::Activated => {
            log::info!("Hlas Cloud licence activated from link");
            state::update_config(|c| c.engine = Engine::HlasCloud);
            notify("Hlas Cloud is active.");
        }
    }
}

fn notify(text: &str) {
    overlay::show_for(
        Pill::Message {
            text: text.into(),
            error: false,
        },
        Duration::from_secs(4),
    );
}

/// The first argument that looks like an option the desktop start does not
/// know. Other arguments (an activation link) pass.
fn unknown_option(args: &[String]) -> Option<&str> {
    args.iter()
        .skip(1)
        .map(String::as_str)
        .find(|a| a.starts_with('-') && !matches!(*a, "--toggle" | "--cancel"))
}

fn has(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

fn value(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

const ACCOUNTS: &str = "groq, openai or hlascloud";

fn account(name: &str) -> Option<&'static str> {
    match name {
        "groq" => Some(keystore::GROQ),
        "openai" => Some(keystore::OPENAI),
        "hlascloud" => Some(keystore::HLAS_CLOUD),
        _ => None,
    }
}

/// `hlas --set-key <account>`: the key comes on stdin, trimmed.
fn set_key(name: Option<String>) -> i32 {
    let name = name.unwrap_or_default();
    let Some(account) = account(&name) else {
        eprintln!("hlas: --set-key needs an account: {ACCOUNTS}");
        return 2;
    };
    let mut stdin = std::io::stdin();
    if stdin.is_terminal() {
        eprintln!("Paste the {name} key, then press Enter and Ctrl+D:");
    }
    let mut raw = String::new();
    if let Err(e) = (&mut stdin)
        .take(MAX_KEY as u64 + 1)
        .read_to_string(&mut raw)
    {
        eprintln!("hlas: cannot read the key from stdin: {e}");
        return 1;
    }
    if raw.len() > MAX_KEY {
        eprintln!("hlas: that is too long for a key, nothing was stored");
        return 2;
    }
    let mut key = raw.trim().to_string();
    if key.is_empty() {
        eprintln!(
            "hlas: no key on stdin, nothing was stored (to remove a key use --clear-key {name})"
        );
        return 2;
    }
    if account == keystore::HLAS_CLOUD {
        match crate::core::cloud::normalize_key(&key) {
            Some(normalized) => key = normalized,
            None => {
                eprintln!(
                    "hlas: that does not look like a Hlas Cloud licence key, nothing was stored"
                );
                return 2;
            }
        }
    }
    match keystore::set_key(account, &key) {
        Ok(()) => {
            eprintln!("hlas: {name} key stored in the Secret Service");
            0
        }
        Err(e) => {
            eprintln!(
                "hlas: {}",
                store_error(&format!("store the {name} key"), &e)
            );
            1
        }
    }
}

/// `hlas --clear-key <account>`. A key that was not there is not an error.
fn clear_key(name: Option<String>) -> i32 {
    let name = name.unwrap_or_default();
    let Some(account) = account(&name) else {
        eprintln!("hlas: --clear-key needs an account: {ACCOUNTS}");
        return 2;
    };
    match keystore::delete_key(account) {
        Ok(()) => {
            eprintln!("hlas: {name} key removed");
            0
        }
        Err(e) => {
            eprintln!(
                "hlas: {}",
                store_error(&format!("remove the {name} key"), &e)
            );
            1
        }
    }
}

/// A Secret Service failure in words a user can act on.
fn store_error(what: &str, e: &anyhow::Error) -> String {
    match e.downcast_ref::<keyring::Error>() {
        Some(keyring::Error::NoStorageAccess(_) | keyring::Error::PlatformFailure(_)) => format!(
            "cannot {what}: the Secret Service (GNOME Keyring or KWallet) is not available or \
             is locked. Run hlas inside your desktop session and unlock the keyring. ({e})"
        ),
        _ => format!("cannot {what}: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accounts_map_to_keystore_entries() {
        assert_eq!(account("groq"), Some(keystore::GROQ));
        assert_eq!(account("openai"), Some(keystore::OPENAI));
        assert_eq!(account("hlascloud"), Some(keystore::HLAS_CLOUD));
        assert_eq!(account("Groq"), None);
        assert_eq!(account(""), None);
    }

    #[test]
    fn missing_account_is_a_usage_error() {
        assert_eq!(set_key(None), 2);
        assert_eq!(set_key(Some("soniox".into())), 2);
        assert_eq!(clear_key(None), 2);
    }

    #[test]
    fn flag_values() {
        let args: Vec<String> = ["hlas", "--set-key", "groq"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert!(has(&args, "--set-key"));
        assert!(!has(&args, "--toggle"));
        assert_eq!(value(&args, "--set-key").as_deref(), Some("groq"));
        assert_eq!(value(&args, "groq"), None);
    }

    #[test]
    fn unknown_options_are_refused() {
        let args = |list: &[&str]| -> Vec<String> {
            std::iter::once("hlas")
                .chain(list.iter().copied())
                .map(String::from)
                .collect()
        };
        assert_eq!(unknown_option(&args(&[])), None);
        assert_eq!(unknown_option(&args(&["--toggle"])), None);
        assert_eq!(unknown_option(&args(&["--cancel"])), None);
        assert_eq!(unknown_option(&args(&["hlas://activate?key=x"])), None);
        assert_eq!(unknown_option(&args(&["--togle"])), Some("--togle"));
        assert_eq!(unknown_option(&args(&["-t"])), Some("-t"));
    }

    #[test]
    fn store_errors_name_the_secret_service() {
        let e = anyhow::Error::from(keyring::Error::NoStorageAccess("no D-Bus".into()));
        let text = store_error("store the groq key", &e);
        assert!(text.contains("Secret Service"), "{text}");
        assert!(!text.contains('\u{2014}') && !text.contains('\u{2013}'));
    }
}
