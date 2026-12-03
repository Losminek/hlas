//! Results that could not be pasted (block 2C): clipboard + notification.

pub enum Command {
    ShowResult {
        text: String,
        original: String,
        message: String,
    },
}

pub fn send(_command: Command) {}
