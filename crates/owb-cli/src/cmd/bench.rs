//! `owb bench` — the per-frame budget meter.
//!
//! ```text
//! owb bench [--frames <K>] [--fs <hz>] [--fps <hz>] [--help]
//! ```
//!
//! The real-time question of the whole workbench is "does one frame fit in the
//! frame period?" (architecture §4, budget). This command answers it: it builds
//! the default `text -> fit -> scan` graph in code, compiles it against the
//! built-in [`Registry`], and then times two stages with [`Instant`], once per
//! frame:
//!
//! 1. `Plan::eval_frame` — the graph, from the Hershey text to a `Frame` of
//! `n = round(fs / fps)` samples. The two static nodes (text, fit) are
//! memoised after frame 0, so the later frames price the scanner alone,
//! which is what a steady image costs; frame 0's cold pass is what the max
//! column shows.
//! 2. `ScopeSim::render` — the analog chain, the beam/phosphor deposition and
//! the tone map, for that same frame. The phosphor accumulates across
//! frames, exactly as it does in `owb render`.
//!
//! The report is a table of `stage / samples/frame / mean ms / max ms / % of the
//! frame period`, plus a `total` row — the per-frame sum, which is what the
//! budget actually has to hold — and a verdict. The frame period is
//! `1000 / fps` ms: the deadline, not the rounded `n / fs`.
//!
//! Exit codes: `0` success, `2` bad command line, `1` the built-in graph failed
//! to compile (a bug — the catalogue is frozen).
//!
//! Timing is wall clock and therefore non-deterministic: nothing here is
//! asserted exactly, and the tests only require finite, non-negative numbers
//! and a well-formed table.

use std::fmt;
use std::hint::black_box;
use std::process::ExitCode;
use std::time::Instant;

use owb_core::frame::FrameSpec;
use owb_graph::{FrameCtx, Graph, Node, Registry};
use owb_sim::{ScopeProfile, ScopeSim};

use super::args::{option_value, parse_frames_at_most, parse_rate, Fail, MAX_FRAME_SAMPLES};

/// Frames timed when `--frames` is not given: half a second at 60 fps — long
/// enough to average out scheduler noise, short enough to stay a quick command.
const DEFAULT_FRAMES: usize = 30;

/// Stream rate used when `--fs` is not given (the `ideal-dc` preset's rate).
const DEFAULT_FS: f64 = 96_000.0;

/// Frame rate used when `--fps` is not given.
const DEFAULT_FPS: f64 = 60.0;

/// The text the default pipeline draws.
///
/// Nine glyphs is a busy enough image to be representative (dozens of strokes
/// for the solver to order) while staying readable in the report's header.
const BENCH_TEXT: &str = "OWB BENCH";

/// Upper bound on the frame count: 10 000 frames is already ~3 minutes at
/// 60 fps, i.e. past "benchmark" and into "batch job".
const MAX_FRAMES: usize = 10_000;

/// Width of the table body, in characters (the rule line under the header).
const TABLE_WIDTH: usize = 55;

/// Usage text for `--help` and argument errors.
fn usage() -> &'static str {
    "usage: owb bench [--frames <K>] [--fs <hz>] [--fps <hz>]\n\n\
     Times the default text -> fit -> scan graph and the ScopeSim render per\n\
     frame, and prints mean / max milliseconds against the frame period.\n\n\
     options:\n  \
     --frames <K>   frames to time, default 30\n  \
     --fs <hz>      stream rate of the scanned frames, default 96000\n  \
     --fps <hz>     frame rate, gives n = round(fs / fps) samples, default 60"
}

/// Parsed command line.
struct Args {
    frames: usize,
    fs: f64,
    fps: f64,
}

fn parse_args(args: &[String]) -> Result<Args, Fail> {
    let mut frames = DEFAULT_FRAMES;
    let mut fs = DEFAULT_FS;
    let mut fps = DEFAULT_FPS;

    let mut i = 0;
    while i < args.len() {
        let raw = args[i].clone();
        i += 1;
        // `--name=value` splits into flag + inline value; a bare word that
        // happens to contain '=' is not a long option and is left whole.
        let (flag, inline) = match raw.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f.to_string(), Some(v.to_string())),
            _ => (raw.clone(), None),
        };

        match flag.as_str() {
            "--frames" => {
                let v = option_value(args, &mut i, inline, "--frames")?;
                frames = parse_frames_at_most(&v, MAX_FRAMES)?;
            }
            "--fs" => {
                let v = option_value(args, &mut i, inline, "--fs")?;
                fs = parse_rate(&v, "--fs")?;
            }
            "--fps" => {
                let v = option_value(args, &mut i, inline, "--fps")?;
                fps = parse_rate(&v, "--fps")?;
            }
            other if other.len() > 1 && other.starts_with('-') => {
                return Err(Fail::usage(format!("unknown option {other:?}")));
            }
            _ => {
                return Err(Fail::usage(format!("unexpected extra argument {raw:?}")));
            }
        }
    }

    Ok(Args { frames, fs, fps })
}

/// Samples per frame: `n = round(fs / fps)` (the `FrameSpec::n` rule),
/// range-checked so a bad clock cannot reach an allocation.
fn frame_len(spec: &FrameSpec) -> Result<u32, Fail> {
    let n = spec.n();
    if n < 1 {
        return Err(Fail::usage(format!(
            "--fps {} is too high for a {} Hz stream: a frame would hold {n} samples",
            spec.fps, spec.fs
        )));
    }
    if n > MAX_FRAME_SAMPLES {
        return Err(Fail::usage(format!(
            "--fps {} is too low for a {} Hz stream: a frame would hold {n} samples \
             (limit {MAX_FRAME_SAMPLES})",
            spec.fps, spec.fs
        )));
    }
    Ok(n)
}

/// The default pipeline, built in code so the command has no project file to
/// lose: the same `text -> fit -> scan` chain `owb render` runs, at the
/// catalogue defaults (`n` 0 = take the budget from the frame context,
/// solve / length / hard-jump / 2-sample blank floor).
fn pipeline() -> Graph {
    let mut graph = Graph::new();
    let text = graph.add_node(Node::new("text", "text").with_text(BENCH_TEXT));
    let fit_node = graph.add_node(Node::new("fit", "fit"));
    let scan = graph.add_node(Node::new("scan", "scan"));
    graph.connect((text, 0), (fit_node, 0));
    graph.connect((fit_node, 0), (scan, 0));
    graph
}

/// Mean and max of one stage over the timed frames, in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Stats {
    mean: f64,
    max: f64,
}

impl Stats {
    /// Summarise per-frame samples. An empty slice cannot happen
    /// (`--frames >= 1`); zero is the neutral answer if it ever does.
    fn of(ms: &[f64]) -> Self {
        if ms.is_empty() {
            return Self {
                mean: 0.0,
                max: 0.0,
            };
        }
        let sum: f64 = ms.iter().sum();
        Self {
            mean: sum / ms.len() as f64,
            max: ms.iter().fold(0.0f64, |m, &v| m.max(v)),
        }
    }
}

/// What a successful run measured; printed through its `Display`.
#[derive(Debug)]
struct Report {
    /// Frames timed (one timing sample per stage per frame).
    frames: usize,
    /// Stream rate of the scanned frames.
    fs: f64,
    /// Frame rate; the budget is `1000 / fps` ms.
    fps: f64,
    /// Samples per frame, `n = round(fs / fps)`.
    n: u32,
    /// Nodes in the compiled plan.
    nodes: usize,
    /// Compile time — reported for scale, not part of the per-frame budget.
    compile_ms: f64,
    /// Scope preset the simulator ran.
    profile: String,
    /// Raster edge of the simulator.
    res: u32,
    /// `Plan::eval_frame`: text -> fit -> scan, per frame.
    eval: Stats,
    /// `ScopeSim::render`: analog chain + beam/phosphor + tone map, per frame.
    render: Stats,
    /// Per-frame `eval + render` — the number the budget has to hold.
    total: Stats,
}

impl Report {
    /// The real-time deadline of one frame, in milliseconds.
    fn period_ms(&self) -> f64 {
        1000.0 / self.fps
    }

    /// A stage's mean as a percentage of the frame period.
    fn pct_of_period(&self, stats: Stats) -> f64 {
        stats.mean / self.period_ms() * 100.0
    }
}

/// One table row, using the column widths of the header.
fn table_row(
    f: &mut fmt::Formatter<'_>,
    stage: &str,
    samples: u32,
    stats: Stats,
    pct: f64,
) -> fmt::Result {
    writeln!(
        f,
        "  {stage:<12} {samples:>13} {:>9.3} {:>8.3} {:>8.1}%",
        stats.mean, stats.max, pct
    )
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "owb bench — per-frame budget meter")?;
        writeln!(
            f,
            "  graph:   text {:?} -> fit -> scan, {} nodes compiled in {:.3} ms",
            BENCH_TEXT, self.nodes, self.compile_ms
        )?;
        writeln!(
            f,
            "  clock:   {} Hz / {} fps -> n = {} samples/frame, frame period {:.3} ms",
            self.fs,
            self.fps,
            self.n,
            self.period_ms()
        )?;
        writeln!(
            f,
            "  sim:     {} profile, {}x{} raster",
            self.profile, self.res, self.res
        )?;
        writeln!(
            f,
            "  frames:  {} timed; frame 0 pays the cold text -> fit pass, later frames hit the memo",
            self.frames
        )?;
        writeln!(f)?;

        writeln!(
            f,
            "  {:<12} {:>13} {:>9} {:>8} {:>9}",
            "stage", "samples/frame", "mean ms", "max ms", "% period"
        )?;
        let rule = format!("  {}", "-".repeat(TABLE_WIDTH));
        writeln!(f, "{rule}")?;
        table_row(
            f,
            "eval_frame",
            self.n,
            self.eval,
            self.pct_of_period(self.eval),
        )?;
        table_row(
            f,
            "sim render",
            self.n,
            self.render,
            self.pct_of_period(self.render),
        )?;
        writeln!(f, "{rule}")?;
        table_row(
            f,
            "total",
            self.n,
            self.total,
            self.pct_of_period(self.total),
        )?;
        writeln!(f)?;

        let spare = self.period_ms() - self.total.mean;
        if spare >= 0.0 {
            writeln!(
                f,
                "  verdict: within budget — {spare:.3} ms spare per frame at the mean"
            )?;
        } else {
            writeln!(
                f,
                "  verdict: over budget — {:.3} ms too slow per frame at the mean",
                -spare
            )?;
        }
        writeln!(
            f,
            "  % period = mean ms / frame period ({:.3} ms = 1000 / fps)",
            self.period_ms()
        )
    }
}

/// Milliseconds since `since`, as `f64`.
fn ms_since(since: Instant) -> f64 {
    since.elapsed().as_secs_f64() * 1000.0
}

/// Do the work; `Err` carries the exit code and the message.
fn execute(args: &[String]) -> Result<Report, Fail> {
    let args = parse_args(args)?;

    // The clock is the frame: n = round(fs / fps), exactly (FrameSpec).
    let spec = FrameSpec::new(args.fs, args.fps);
    let n = frame_len(&spec)?;

    // Compile once — module instances (the scanner's state, a morph plan) live
    // in the plan, so this is the cost `owb run` pays at startup, not per frame.
    let graph = pipeline();
    let registry = Registry::builtin();
    let t = Instant::now();
    let mut plan = graph.compile(&registry).map_err(|e| {
        Fail::failed(format!(
            "cannot compile the built-in text -> fit -> scan graph: {e}"
        ))
    })?;
    let compile_ms = ms_since(t);

    // The reference scope at the requested stream rate: the scan ran at
    // `args.fs`, so the analog chain and the beam `dt` must use it too.
    let mut profile = ScopeProfile::ideal_dc();
    profile.fs = args.fs;
    let mut sim = ScopeSim::new(&profile);

    let mut eval_ms = Vec::with_capacity(args.frames);
    let mut render_ms = Vec::with_capacity(args.frames);
    let mut total_ms = Vec::with_capacity(args.frames);
    for k in 0..args.frames as u64 {
        let ctx = FrameCtx::from_spec(k, &spec);

        let t = Instant::now();
        let frame = plan
            .eval_frame(&ctx)
            .map_err(|e| Fail::failed(format!("eval_frame failed at frame {k}: {e}")))?;
        let eval = ms_since(t);

        let t = Instant::now();
        let image = sim.render(&frame);
        let render = ms_since(t);
        // Keep the raster alive: a release build must not be free to drop the
        // rendering work and report a fiction.
        black_box(&image);

        eval_ms.push(eval);
        render_ms.push(render);
        total_ms.push(eval + render);
    }

    Ok(Report {
        frames: args.frames,
        fs: args.fs,
        fps: args.fps,
        n,
        nodes: plan.len(),
        compile_ms,
        profile: profile.name,
        res: sim.res,
        eval: Stats::of(&eval_ms),
        render: Stats::of(&render_ms),
        total: Stats::of(&total_ms),
    })
}

/// The command body, writing to `out`; a test can pass a `String` to capture
/// exactly what `run` would print.
fn run_with_writer(args: &[String], out: &mut dyn fmt::Write) -> ExitCode {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        let _ = writeln!(out, "{}", usage());
        return ExitCode::SUCCESS;
    }
    match execute(args) {
        Ok(report) => {
            let _ = write!(out, "{report}");
            ExitCode::SUCCESS
        }
        Err(fail) => {
            eprintln!("owb bench: {}", fail.msg);
            if fail.code == 2 {
                eprintln!("{}", usage());
            }
            ExitCode::from(fail.code)
        }
    }
}

pub fn run(args: &[String]) -> ExitCode {
    // Build the whole table first and print it in one write, so no per-frame
    // work can interleave with it.
    let mut out = String::new();
    let code = run_with_writer(args, &mut out);
    print!("{out}");
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    /// Std has no `PartialEq` for `ExitCode`, so compare the platform rendering.
    fn assert_exit(code: ExitCode, want: u8) {
        assert_eq!(
            format!("{code:?}"),
            format!("{:?}", ExitCode::from(want)),
            "expected exit code {want}, got {code:?}"
        );
    }

    /// One invocation: exit code plus everything that went to stdout.
    fn bench(parts: &[&str]) -> (ExitCode, String) {
        let mut out = String::new();
        let code = run_with_writer(&args(parts), &mut out);
        (code, out)
    }

    #[test]
    fn bench_prints_the_budget_table() {
        let (code, out) = bench(&["--frames", "3", "--fs", "48000", "--fps", "60"]);
        assert_exit(code, 0);

        let header = out
            .lines()
            .find(|line| line.contains("stage"))
            .unwrap_or_else(|| panic!("the table needs a header row:\n{out}"));
        for column in ["stage", "samples/frame", "mean ms", "max ms", "% period"] {
            assert!(
                header.contains(column),
                "header must have a {column:?} column: {header:?}"
            );
        }

        // Every stage has a row: stage name, samples, mean ms, max ms, % period.
        // The stage name may itself contain a space ("sim render"), so the four
        // data cells are taken from the end of the row.
        for stage in ["eval_frame", "sim render", "total"] {
            let row = out
                .lines()
                .find(|line| line.trim_start().starts_with(stage))
                .unwrap_or_else(|| panic!("missing the {stage} row:\n{out}"));
            let cells: Vec<&str> = row.split_whitespace().collect();
            assert!(cells.len() >= 5, "row must be stage + 4 cells: {row:?}");
            let (name, data) = cells.split_at(cells.len() - 4);
            assert_eq!(name.join(" "), stage, "row labels the wrong stage: {row:?}");
            assert_eq!(data[0], "800", "n = round(48000 / 60), row: {row:?}");
            for cell in &data[1..] {
                let v: f64 = cell
                    .trim_end_matches('%')
                    .parse()
                    .unwrap_or_else(|_| panic!("{stage}: {cell:?} is not a number"));
                assert!(
                    v.is_finite() && v >= 0.0,
                    "{stage}: {cell:?} must be finite and non-negative"
                );
            }
        }

        assert!(
            out.contains("n = 800 samples/frame"),
            "the clock line must state samples/frame:\n{out}"
        );
        assert!(
            out.contains("frame period 16.667 ms"),
            "48000 / 60 is 16.667 ms:\n{out}"
        );
    }

    #[test]
    fn bench_reports_finite_positive_timings() {
        let report = execute(&args(&["--frames", "2", "--fs", "48000", "--fps", "60"]))
            .expect("a valid command line must run");

        assert_eq!(report.frames, 2, "one timing sample per requested frame");
        assert_eq!(report.n, 800, "n = round(48000 / 60)");
        assert_eq!(report.nodes, 3, "text, fit, scan");
        assert_eq!(report.res, 1024, "the ideal-dc raster edge");
        assert_eq!(report.profile, "ideal-dc");
        assert!(report.compile_ms.is_finite() && report.compile_ms >= 0.0);

        // Timing is wall clock; only finiteness and sign are asserted.
        for (stage, stats) in [
            ("eval_frame", report.eval),
            ("sim render", report.render),
            ("total", report.total),
        ] {
            assert!(
                stats.mean.is_finite() && stats.mean > 0.0,
                "{stage}: mean {} must be finite and positive",
                stats.mean
            );
            assert!(
                stats.max.is_finite() && stats.max >= stats.mean,
                "{stage}: max {} must be at least the mean {}",
                stats.max,
                stats.mean
            );
        }
        // The total is the per-frame sum, so it cannot undercut either part.
        assert!(report.total.mean >= report.eval.mean);
        assert!(report.total.mean >= report.render.mean);

        // The % column really is mean / frame period: parse it back out of the
        // printed table and compare with the raw numbers (1 decimal place).
        let expect = report.total.mean / report.period_ms() * 100.0;
        let text = report.to_string();
        let row = text
            .lines()
            .find(|line| line.trim_start().starts_with("total"))
            .unwrap_or_else(|| panic!("missing the total row:\n{text}"));
        let cells: Vec<&str> = row.split_whitespace().collect();
        let printed: f64 = cells[cells.len() - 1]
            .trim_end_matches('%')
            .parse()
            .expect("the % period cell is a number");
        assert!(
            (printed - expect).abs() <= 0.05 + 1e-9,
            "the % column must be mean / frame period: printed {printed}, expected {expect}"
        );
        assert_eq!(report.period_ms(), 1000.0 / 60.0);
    }

    #[test]
    fn bench_defaults_are_30_frames_at_96k_60fps() {
        let parsed = parse_args(&[]).expect("the bare command line must parse");
        assert_eq!(parsed.frames, 30, "--frames defaults to 30");
        assert_eq!(parsed.fs, 96_000.0, "--fs defaults to 96000");
        assert_eq!(parsed.fps, 60.0, "--fps defaults to 60");

        // ...and the default clock really is the 1600-sample budget.
        let report = execute(&args(&["--frames", "1"])).expect("the defaults must run");
        assert_eq!(report.fs, 96_000.0);
        assert_eq!(report.fps, 60.0);
        assert_eq!(report.n, 1600, "n = round(96000 / 60)");
        assert!(report.to_string().contains("samples/frame"));
    }

    #[test]
    fn bench_bad_arguments_exit_2() {
        let cases: [(&str, Vec<String>); 10] = [
            ("unknown option", args(&["--bogus"])),
            ("extra positional", args(&["stray"])),
            ("--frames 0", args(&["--frames", "0"])),
            ("--frames not a number", args(&["--frames", "many"])),
            ("--frames too many", args(&["--frames", "100000"])),
            ("--fs 0", args(&["--fs", "0"])),
            ("--fs negative", args(&["--fs", "-1"])),
            ("--fs not a number", args(&["--fs", "fast"])),
            ("--fps 0", args(&["--fps", "0"])),
            (
                "--fps too high for the stream",
                args(&["--fs", "96000", "--fps", "10000000"]),
            ),
        ];

        for (what, argv) in cases {
            let fail = execute(&argv).expect_err(what);
            assert_eq!(fail.code, 2, "{what} must be a usage error: {fail:?}");
            let mut out = String::new();
            let code = run_with_writer(&argv, &mut out);
            assert_exit(code, 2);
            assert!(out.is_empty(), "{what} must print no table, got {out:?}");
        }

        // A frame budget above the cap is a usage error, not an allocation.
        let fail = execute(&args(&["--fs", "96000", "--fps", "0.001"]))
            .expect_err("a 96M-sample frame must be refused");
        assert_eq!(fail.code, 2);
    }

    #[test]
    fn bench_missing_option_value_exits_2() {
        for flag in ["--frames", "--fs", "--fps"] {
            let argv = args(&[flag]);
            let fail = execute(&argv).expect_err("a dangling option must be a usage error");
            assert_eq!(fail.code, 2, "{flag} without a value: {fail:?}");
            assert_exit(run(&argv), 2);
        }
    }

    #[test]
    fn bench_help_exits_0() {
        for flag in ["--help", "-h"] {
            let (code, out) = bench(&[flag]);
            assert_exit(code, 0);
            assert!(
                out.starts_with("usage: owb bench"),
                "{flag} must print the usage: {out:?}"
            );
        }
    }
}
