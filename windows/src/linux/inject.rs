//! Paste into the focused window (block 2B): RemoteDesktop portal on Wayland,
//! XTest on X11, otherwise the result is shown for copying.

#[derive(Debug, Clone, Copy)]
pub struct Target;

impl Target {
    pub fn capture() -> Option<Self> {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Blocked {
    Unsupported,
}

impl Blocked {
    pub fn message(self) -> &'static str {
        "Text injection is not implemented on Linux yet. Use --transcribe with --out."
    }
}

pub fn insert(_text: &str, _target: Option<&Target>) -> Result<(), Blocked> {
    Err(Blocked::Unsupported)
}

pub fn shift_held() -> bool {
    false
}
