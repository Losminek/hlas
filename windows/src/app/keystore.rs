//! API keys via `keyring`: Windows Credential Manager or the Linux Secret
//! Service (GNOME Keyring, KWallet). Keys never touch config.json or the log.

use anyhow::Result;
use keyring::Entry;

const SERVICE: &str = "com.gedeon.hlas";
pub const GROQ: &str = "groq-api-key";
pub const OPENAI: &str = "openai-api-key";
/// Hlas Cloud licence key (not an API key, but just as secret).
pub const HLAS_CLOUD: &str = "hlascloud-license";

fn entry(account: &str) -> Result<Entry> {
    Ok(Entry::new(SERVICE, account)?)
}

pub fn set_key(account: &str, secret: &str) -> Result<()> {
    entry(account)?.set_password(secret)?;
    Ok(())
}

pub fn get_key(account: &str) -> Option<String> {
    match entry(account).map(|e| e.get_password()) {
        Ok(Ok(k)) => Some(k.trim().to_string()).filter(|k| !k.is_empty()),
        Ok(Err(keyring::Error::NoEntry)) => None,
        // A store that cannot be reached (e.g. no Secret Service in an SSH
        // session on Linux) is not the same as a missing key: say so.
        Ok(Err(e)) => store_unavailable(account, &e),
        Err(e) => store_unavailable(account, &e),
    }
}

fn store_unavailable(account: &str, e: &dyn std::fmt::Display) -> Option<String> {
    log::warn!("credential store read failed for {account}: {e}");
    #[cfg(target_os = "linux")]
    eprintln!("hlas: cannot read {account} from the Secret Service: {e}");
    None
}

pub fn has_key(account: &str) -> bool {
    get_key(account).is_some()
}

pub fn clear_key(account: &str) {
    let _ = delete_key(account);
}

/// Deletes a key. Deleting a missing key is not an error; an unreachable
/// store is (`hlas --clear-key` reports it).
pub fn delete_key(account: &str) -> Result<()> {
    match entry(account)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Stores a key, or removes it when the field was cleared.
pub fn persist(account: &str, value: &str) {
    let value = value.trim();
    if value.is_empty() {
        clear_key(account);
    } else if let Err(e) = set_key(account, value) {
        log::error!("credential store write failed for {account}: {e}");
    }
}
