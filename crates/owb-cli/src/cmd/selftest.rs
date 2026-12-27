//! `owb selftest [--golden DIR]` — implemented in M1.
//!
//! Exit codes: `0` every case passed, `1` a failed case or an unusable
//! `--golden` directory, `2` bad command line.
//!
//! The verdict is printed *after* the golden step, so a run that cannot write its
//! goldens exits 1 without an "ALL PASS" line above the error, and the error names
//! the directory and the reason (issue #87). The oracle is embedded in `owb-sim`, so
//! the suite runs from a release tarball with no `tests/` tree beside the binary
//! (issue #58).
use std::fmt::{self, Write as _};
use std::path::PathBuf;
use std::process::ExitCode;

use super::args::Fail;

/// Usage text for `--help` and argument errors.
fn usage() -> &'static str {
    "usage: owb selftest [--golden DIR]\n\n\
     Runs the simulator self-calibration suite against the analytic oracle.\n\
     With --golden DIR it also re-renders the golden rasters into DIR.\n\n\
     options:\n  \
     --golden DIR   also render the golden rasters into DIR"
}

/// Parsed command line.
struct Args {
    /// `--golden DIR`: also render the golden rasters into `DIR`.
    golden: Option<PathBuf>,
}

/// Parse the command line; `Err` is the message of a usage error (exit 2).
///
/// `--golden` takes a value, so a bare `--golden` is a usage error — it used
/// to fall through `it.next().map(PathBuf::from)` as `None` and run the suite
/// as if the flag had been omitted.
fn parse_args(args: &[String]) -> Result<Args, String> {
    let mut golden: Option<PathBuf> = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--golden" => match it.next() {
                Some(dir) if !dir.is_empty() => golden = Some(PathBuf::from(dir)),
                Some(_) => return Err("--golden must not be empty".to_string()),
                None => {
                    return Err("--golden needs a directory, e.g. --golden tests/golden".to_string())
                }
            },
            other => return Err(format!("unknown option: {other}")),
        }
    }
    Ok(Args { golden })
}

/// Everything one invocation does, split from the printing so a test can assert on
/// the stdout text, the failure message and the exit code together (issue #87).
struct Run {
    /// What goes to stdout.
    out: String,
    /// The failure for stderr; `None` when the run has nothing to complain about.
    fail: Option<Fail>,
    /// `0` success, `1` failure, `2` bad command line.
    code: u8,
}

impl Run {
    /// The exit code, from the platform rendering of `ExitCode`.
    fn exit(&self) -> ExitCode {
        ExitCode::from(self.code)
    }
}

/// The command body: run the suite, then the goldens, then the verdict.
fn execute(args: &[String]) -> Run {
    // `--help` is a successful query, like every other subcommand.
    if args.iter().any(|a| a == "--help" || a == "-h") {
        return Run {
            out: format!("{}\n", usage()),
            fail: None,
            code: 0,
        };
    }
    let args = match parse_args(args) {
        Ok(args) => args,
        Err(msg) => {
            return Run {
                out: String::new(),
                fail: Some(Fail::usage(msg)),
                code: 2,
            }
        }
    };

    // An oracle that cannot be read is a plain exit-1 error, never a panic: the
    // release tarball has no `tests/` tree, and the fallback lives in the binary
    // (issue #58). Only a broken `OWB_NUMBERS_JSON` or a corrupt embedded copy can
    // reach this arm.
    let suite = match owb_sim::selftest::oracle() {
        Ok(oracle) => owb_sim::selftest::Suite::run(&oracle),
        Err(msg) => {
            return Run {
                out: String::new(),
                fail: Some(Fail::failed(msg)),
                code: 1,
            }
        }
    };
    let mut out = suite.table();

    // The goldens come before the verdict, and a failure here returns the table
    // without one: it used to print "ALL PASS (9/9)" and then the error (issue #87).
    if let Some(dir) = &args.golden {
        if let Err(msg) = owb_sim::selftest::render_goldens(dir) {
            return Run {
                out,
                fail: Some(Fail::failed(msg)),
                code: 1,
            };
        }
        let _ = writeln!(out, "goldens -> {}", dir.display());
    }

    let pass = suite.all_pass();
    let _ = writeln!(out, "\n{}", suite.verdict());
    Run {
        out,
        fail: None,
        code: if pass { 0 } else { 1 },
    }
}

/// The command body, writing its stdout to `out`; a test can pass a `String` to
/// capture exactly what `run` prints.
fn run_with_writer(args: &[String], out: &mut dyn fmt::Write) -> ExitCode {
    let run = execute(args);
    let _ = write!(out, "{}", run.out);
    if let Some(fail) = &run.fail {
        eprintln!("owb selftest: {}", fail.msg);
        if fail.code == 2 {
            eprintln!("{}", usage());
        }
    }
    run.exit()
}

pub fn run(args: &[String]) -> ExitCode {
    let mut out = String::new();
    let code = run_with_writer(args, &mut out);
    print!("{out}");
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `run` takes `&[String]`; keep the call sites readable.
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

    /// A scratch directory for one test, unique to the process and the test name.
    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("owb-cli-selftest-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    #[test]
    fn issue_26_selftest_help_exits_0_and_golden_needs_a_value() {
        // `--help` is a successful query, like every other subcommand.
        for flag in ["--help", "-h"] {
            assert_exit(run(&args(&[flag])), 0, flag);
        }
        // `--golden` takes a directory: without one it is a usage error, not
        // "no golden directory to render into".
        assert_exit(run(&args(&["--golden"])), 2, "--golden without a value");
        assert_exit(run(&args(&["--golden", ""])), 2, "--golden with no name");
        // An unknown option stays an error.
        assert_exit(run(&args(&["--bogus"])), 2, "unknown option");
    }

    #[test]
    fn issue_26_selftest_help_prints_usage_on_stdout() {
        for flag in ["--help", "-h"] {
            let mut out = String::new();
            let code = run_with_writer(&args(&[flag]), &mut out);
            assert_exit(code, 0, flag);
            assert!(
                out.starts_with("usage: owb selftest"),
                "{flag} must print the usage on stdout, got {out:?}"
            );
            assert!(
                out.contains("--golden DIR"),
                "{flag} must document --golden, got {out:?}"
            );
        }

        // A usage error writes to stderr, not to the standard output.
        for argv in [args(&["--golden"]), args(&["--bogus"])] {
            let mut out = String::new();
            assert_exit(run_with_writer(&argv, &mut out), 2, "usage error");
            assert!(
                out.is_empty(),
                "a usage error must not print to stdout, got {out:?}"
            );
        }
    }

    /// Issue #87: a golden step that cannot write names the path and the reason, and
    /// no "ALL PASS (9/9)" line sits next to the exit code 1.
    #[test]
    fn issue_87_golden_failure_names_the_path_and_prints_no_verdict() {
        let dir = scratch("golden");

        // `--golden out.png`: a file, not a directory.
        let file = dir.join("out.png");
        std::fs::write(&file, b"x").expect("blocker file");
        let file_arg = file.display().to_string();
        let run = execute(&args(&["--golden", &file_arg]));
        assert_eq!(run.code, 1, "a golden failure exits 1");
        assert!(
            !run.out.contains("ALL PASS"),
            "no verdict next to exit 1, got {:?}",
            run.out
        );
        assert!(
            run.out.contains("[PASS]"),
            "the case table stays as the diagnostic, got {:?}",
            run.out
        );
        let msg = run.fail.expect("a failure message").msg;
        assert!(
            msg.starts_with(&format!("cannot write {file_arg}")),
            "the message must name the path, got {msg:?}"
        );
        assert!(
            msg.contains("not a directory"),
            "the message must say why, got {msg:?}"
        );
    }

    /// Issue #87: the clean run keeps the verdict, printed after the golden step.
    #[test]
    fn issue_87_clean_golden_run_prints_the_verdict_last() {
        let dir = scratch("clean");
        let golden = dir.join("golden");
        let golden_arg = golden.display().to_string();
        let run = execute(&args(&["--golden", &golden_arg]));
        assert!(run.fail.is_none(), "{:?}", run.fail.map(|f| f.msg));
        assert_eq!(run.code, 0);
        assert!(
            run.out.contains("ALL PASS (9/9)"),
            "a clean run still reports the score, got {:?}",
            run.out
        );
        let written = run
            .out
            .find(&format!("goldens -> {golden_arg}"))
            .expect("the golden line");
        let verdict = run.out.find("ALL PASS").expect("the verdict line");
        assert!(
            written < verdict,
            "the golden step is reported before the verdict, got {:?}",
            run.out
        );
        assert!(golden.join("dc_circle_48k.png").is_file());
        assert!(golden.join("skew_1sample_48k.png").is_file());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
