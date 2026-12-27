//! owb-cli — the `owb` command line, and the render API a host can link.
//!
//! The binary ([`cmd::dispatch`]) owns argv; [`api`] is the same render pipeline
//! behind a plain Rust surface (options, a progress hook that can stop, a summary)
//! for hosts without a terminal — the desktop app's Render dialog.

pub mod api;
pub mod cmd;
pub mod wav;
