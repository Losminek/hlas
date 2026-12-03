//! Startup: CLI mode, commands for a running instance (block 2A), or the
//! desktop app (blocks 2A and 2C).

use crate::app::cli;

pub fn main() -> i32 {
    let args: Vec<String> = std::env::args().collect();
    if cli::wants_cli(&args) {
        return cli::run(&args);
    }
    eprintln!("desktop mode is not implemented on Linux yet, see --help");
    2
}
