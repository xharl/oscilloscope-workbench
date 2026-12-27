//! owb — headless command line for the oscilloscope workbench.

mod cmd;
mod wav;

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    cmd::dispatch(&args)
}
