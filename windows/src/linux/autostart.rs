//! Launch at login through `~/.config/autostart/` (block 2C).

pub fn is_enabled() -> bool {
    false
}

pub fn set(_enabled: bool) -> anyhow::Result<()> {
    anyhow::bail!("launch at login is not implemented on Linux yet")
}
