//! CLI subcommands: one module per command (each owned by one task).

/// Shared `Fail` / `Look` and the `--flag` parsers every command module used to copy.
pub(crate) mod args;
pub mod bench;
pub mod convert;
pub mod live;
/// The `--music` music bed: stereo WAV → render rate → per-frame slices for the mixer.
pub(crate) mod music;
pub mod osc;
/// The render pipeline `owb osc render` and `owb project render` share (issue #33).
pub mod pipeline;
pub mod play;
pub mod project;
pub mod render;
pub mod run;
pub mod scope;
pub mod selftest;
pub mod show;
pub mod sim;
pub mod view;

use std::fmt;
use std::process::ExitCode;

/// The version `--version` prints: the crate's own, so it always matches the
/// archive name (`owb-<ver>-<platform>`) built from the same manifest.
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Command list and options, printed on stdout by `--help` and on stderr for a
/// bad command line.
fn usage_text() -> &'static str {
    "owb — oscilloscope workbench CLI\n\n\
     usage: owb <command> [options]\n\
     \x20      owb [-h | --help | -V | --version]\n\n\
     commands:\n  \
     selftest [--golden DIR]   run the simulator self-calibration suite\n  \
     render ...                text/shape -> frame PNG (+ WAV)   [task cli-render]\n  \
     convert <file> ...        any import -> WAV/PNG            [task cli-convert]\n  \
     sim <wav> --out x.png     WAV -> simulator image            [task cli-sim]\n  \
     view <wav> --port 8099    live CRT preview over HTTP, MJPEG  [task cli-view]\n  \
     run <project> --frames N  headless graph runner             [task cli-run]\n  \
     project render <file.owb>  project timeline -> WAV/PNG/MP4   [task cli-project]\n  \
     project play <file.owb>    live session on an internal/MIDI clock   [task cli-live]\n  \
     show <file.owb> --dry     headless show: WAV + PNG + JSONL control [task s2-05]\n  \
     scope <file.owb>          live show preview over HTTP, MJPEG     [task s4-08]\n  \
     osc render <file.osc>     one oscillation -> WAV/PNG/MP4      [task cli-osc-render]\n  \
     bench                     per-node budget meter             [task cli-bench]\n  \
     play <wav> | --list-devices  stream a stereo WAV to the output device (ALSA)\n\n\
     exit codes:\n  \
     0  the command did what it was asked\n  \
     2  bad command line: an unknown flag, a missing value, a number out of range,\n  \
     \x20  or an argument that draws nothing\n  \
     1  the input was read, but the command failed: I/O, a malformed or unreadable\n  \
     \x20  file, an import error, or content that holds nothing to draw\n\n\
     -h, --help prints this usage and exits 0\n\
     -V, --version prints `owb <version>` and exits 0"
}

/// `--help` is a successful query, not a usage error: usage on stdout, exit 0.
fn help(out: &mut dyn fmt::Write) -> ExitCode {
    let _ = writeln!(out, "{}", usage_text());
    ExitCode::SUCCESS
}

/// `--version` / `-V` / `version`: the one line a script or bug report wants, exit 0
/// (issue #85 — there was no way to ask a released binary what it was).
fn version(out: &mut dyn fmt::Write) -> ExitCode {
    let _ = writeln!(out, "owb {VERSION}");
    ExitCode::SUCCESS
}

/// A bad command line: usage on stderr, exit 2 — unchanged for real errors.
fn bad_command_line() -> ExitCode {
    eprintln!("{}", usage_text());
    ExitCode::from(2)
}

/// Dispatch, writing the help text to `out`; a test can pass a `String` to
/// capture exactly what `dispatch` prints on stdout.
fn dispatch_with_writer(args: &[String], out: &mut dyn fmt::Write) -> ExitCode {
    match args.first().map(String::as_str) {
        Some("--help" | "-h" | "help") => help(out),
        Some("--version" | "-V" | "version") => version(out),
        Some("selftest") => selftest::run(&args[1..]),
        Some("render") => render::run(&args[1..]),
        Some("convert") => convert::run(&args[1..]),
        Some("sim") => sim::run(&args[1..]),
        Some("run") => run::run(&args[1..]),
        // `project` owns its subcommand word: `play` is this crate's live command, every
        // other word (and the missing-subcommand case) stays with `project`.
        Some("project") => match args.get(1).map(String::as_str) {
            Some("play") => live::run(&args[2..]),
            _ => project::run(&args[1..]),
        },
        Some("bench") => bench::run(&args[1..]),
        Some("show") => show::run(&args[1..]),
        Some("scope") => scope::run(&args[1..]),
        Some("view") => view::run(&args[1..]),
        Some("play") => play::run(&args[1..]),
        // `osc` owns its subcommand word too: `render` is the only one it has.
        Some("osc") => osc::run(&args[1..]),
        _ => bad_command_line(),
    }
}

pub fn dispatch(args: &[String]) -> ExitCode {
    let mut out = String::new();
    let code = dispatch_with_writer(args, &mut out);
    print!("{out}");
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `dispatch` takes `&[String]`; keep the call sites readable.
    fn args(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    /// Std has no `PartialEq` for `ExitCode`, so compare the platform rendering.
    fn assert_exit(code: ExitCode, want: u8, what: &str) {
        assert_eq!(
            format!("{code:?}"),
            format!("{:?}", ExitCode::from(want)),
            "{what}: expected exit code {want}, got {code:?}"
        );
    }

    #[test]
    fn cli_convert_is_listed_and_dispatched() {
        // `owb --help` must name the command, and `owb convert` must reach the
        // command's own parser (a missing <input> is its exit-2 usage error, not
        // the "unknown command" one).
        let text = usage_text();
        assert!(
            text.contains("convert <file>"),
            "the command list must mention convert: {text}"
        );
        let mut out = String::new();
        assert_exit(
            dispatch_with_writer(&args(&["convert"]), &mut out),
            2,
            "convert without an input",
        );
        assert!(
            out.is_empty(),
            "a usage error must not print to stdout, got {out:?}"
        );
    }

    #[test]
    fn cli_project_is_listed_and_dispatched() {
        // `owb --help` must name the command, and `owb project render` must reach the
        // command's own parser (a missing <file.owb> is its exit-2 usage error, not the
        // "unknown command" one).
        let text = usage_text();
        assert!(
            text.contains("project render <file.owb>"),
            "the command list must mention project render: {text}"
        );
        let mut out = String::new();
        assert_exit(
            dispatch_with_writer(&args(&["project", "render"]), &mut out),
            2,
            "project render without a file",
        );
        assert!(
            out.is_empty(),
            "a usage error must not print to stdout, got {out:?}"
        );
        assert_exit(
            dispatch_with_writer(&args(&["project"]), &mut out),
            2,
            "project without a subcommand",
        );
    }

    #[test]
    fn cli_project_play_is_listed_and_dispatched() {
        // `owb --help` must name the command, and `owb project play` must reach the live
        // command's own parser (a missing <file.owb> is its exit-2 usage error, not the
        // "unknown subcommand" one from `project`).
        let text = usage_text();
        assert!(
            text.contains("project play <file.owb>"),
            "the command list must mention project play: {text}"
        );
        let mut out = String::new();
        assert_exit(
            dispatch_with_writer(&args(&["project", "play"]), &mut out),
            2,
            "project play without a file",
        );
        assert!(
            out.is_empty(),
            "a usage error must not print to stdout, got {out:?}"
        );
        // `project render` keeps its own parser: still exit 2 for a missing file.
        let mut out = String::new();
        assert_exit(
            dispatch_with_writer(&args(&["project", "play", "--bogus"]), &mut out),
            2,
            "project play with an unknown flag",
        );
    }

    #[test]
    fn cli_osc_is_listed_and_dispatched() {
        // `owb --help` must name the command, and `owb osc render` must reach the
        // command's own parser (a missing <file.osc> is its exit-2 usage error, not the
        // "unknown command" one).
        let text = usage_text();
        assert!(
            text.contains("osc render <file.osc>"),
            "the command list must mention osc render: {text}"
        );
        let mut out = String::new();
        assert_exit(
            dispatch_with_writer(&args(&["osc", "render"]), &mut out),
            2,
            "osc render without a file",
        );
        assert!(
            out.is_empty(),
            "a usage error must not print to stdout, got {out:?}"
        );
        assert_exit(
            dispatch_with_writer(&args(&["osc"]), &mut out),
            2,
            "osc without a subcommand",
        );
        assert_exit(
            dispatch_with_writer(&args(&["osc", "render", "--bogus"]), &mut out),
            2,
            "osc render with an unknown flag",
        );
    }

    #[test]
    fn issue_26_help_is_a_successful_query() {
        for flag in ["--help", "-h"] {
            assert_exit(dispatch(&args(&[flag])), 0, flag);
        }
        // A bad command line keeps exiting 2 with the usage on stderr.
        assert_exit(dispatch(&args(&["bogus"])), 2, "unknown command");
        assert_exit(dispatch(&args(&[])), 2, "no command");
    }

    #[test]
    fn issue_26_help_prints_usage_on_stdout() {
        for flag in ["--help", "-h"] {
            let mut out = String::new();
            let code = dispatch_with_writer(&args(&[flag]), &mut out);
            assert_exit(code, 0, flag);
            assert!(
                out.starts_with("owb — oscilloscope workbench CLI"),
                "{flag} must print the usage on stdout, got {out:?}"
            );
            assert!(
                out.contains("usage: owb <command> [options]"),
                "{flag} must describe the command line, got {out:?}"
            );
        }

        // A bad command line still writes its usage to stderr, not stdout.
        for argv in [args(&["bogus"]), args(&[])] {
            let mut out = String::new();
            assert_exit(dispatch_with_writer(&argv, &mut out), 2, "bad command line");
            assert!(
                out.is_empty(),
                "a usage error must not print to stdout, got {out:?}"
            );
        }
    }

    // ---- issue #85: there was no way to ask the binary its version ----

    #[test]
    fn issue_85_version_flag_prints_the_version_and_exits_zero() {
        // Every spelling of "what am I?" is a successful query on stdout, never the
        // full usage on stderr with exit 2.
        let want = format!("owb {}\n", env!("CARGO_PKG_VERSION"));
        for word in ["--version", "-V", "version"] {
            let mut out = String::new();
            assert_exit(
                dispatch_with_writer(&args(&[word]), &mut out),
                0,
                "owb --version",
            );
            assert_eq!(
                out, want,
                "{word} must print `owb <version>` and nothing else"
            );
            // The version is one line: `owb 0.1.0-beta.1`.
            assert_eq!(out.lines().count(), 1, "{word} printed {out:?}");
            assert!(
                out.starts_with("owb "),
                "{word} must name the binary and its version, got {out:?}"
            );
        }
        // It is a *version*, not a usage dump.
        let mut out = String::new();
        let _ = dispatch_with_writer(&args(&["--version"]), &mut out);
        assert!(
            !out.contains("usage: owb"),
            "--version must not print the usage text, got {out:?}"
        );
    }

    #[test]
    fn issue_85_help_word_is_a_successful_query() {
        // `owb help` used to fall through to the unknown-command branch (exit 2).
        for word in ["help", "--help", "-h"] {
            let mut out = String::new();
            assert_exit(
                dispatch_with_writer(&args(&[word]), &mut out),
                0,
                "owb help",
            );
            assert!(
                out.contains("usage: owb <command> [options]"),
                "{word} must print the usage on stdout, got {out:?}"
            );
        }
        // An unknown command is still exit 2 with the usage on stderr only.
        let mut out = String::new();
        assert_exit(
            dispatch_with_writer(&args(&["bogus"]), &mut out),
            2,
            "unknown command",
        );
        assert!(out.is_empty(), "stderr only for a usage error: {out:?}");
    }
}
