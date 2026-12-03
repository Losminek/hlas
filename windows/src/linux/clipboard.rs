//! Clipboard (block 2B). Used by `inject` before Ctrl+V and by `ui` when a
//! result could not be pasted.

/// Puts `text` on the clipboard and keeps it there after this call returns.
pub fn set_text(_text: &str) -> anyhow::Result<()> {
    anyhow::bail!("clipboard is not implemented on Linux yet")
}
