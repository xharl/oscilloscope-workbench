#!/usr/bin/env python3
"""Collect the criterion estimates under perf/target/criterion into one table.

Usage: python perf/summarize_criterion.py  (run from anywhere)
Writes perf/results/criterion_summary.json and criterion_summary.md.
"""
import json
import os
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
CRIT = os.path.join(ROOT, "perf", "target", "criterion")
OUT = os.path.join(ROOT, "perf", "results")


def human(ns):
    if ns < 1000:
        return f"{ns:.0f} ns"
    if ns < 1e6:
        return f"{ns / 1e3:.3f} µs"
    if ns < 1e9:
        return f"{ns / 1e6:.3f} ms"
    return f"{ns / 1e9:.3f} s"


def main():
    rows = []
    for dirpath, dirnames, filenames in os.walk(CRIT):
        if os.path.basename(dirpath) != "new":
            continue
        est_p = os.path.join(dirpath, "estimates.json")
        bm_p = os.path.join(dirpath, "benchmark.json")
        if not (os.path.exists(est_p) and os.path.exists(bm_p)):
            continue
        est = json.load(open(est_p, encoding="utf-8"))
        bm = json.load(open(bm_p, encoding="utf-8"))
        med = est["median"]["point_estimate"]
        mean = est["mean"]["point_estimate"]
        sd = est["std_dev"]["point_estimate"]
        rows.append(
            {
                "id": bm.get("full_id") or bm.get("title"),
                "median_ns": med,
                "mean_ns": mean,
                "stddev_ns": sd,
                "median": human(med),
                "mean": human(mean),
                "cv_pct": round(100.0 * sd / mean, 2) if mean else None,
            }
        )
    rows.sort(key=lambda r: r["id"])
    os.makedirs(OUT, exist_ok=True)
    with open(os.path.join(OUT, "criterion_summary.json"), "w", encoding="utf-8") as f:
        json.dump(rows, f, indent=1)
    lines = ["| benchmark | median | mean | cv % |", "|---|---:|---:|---:|"]
    for r in rows:
        lines.append(f"| `{r['id']}` | {r['median']} | {r['mean']} | {r['cv_pct']} |")
    with open(os.path.join(OUT, "criterion_summary.md"), "w", encoding="utf-8") as f:
        f.write("\n".join(lines) + "\n")
    print(f"{len(rows)} benchmarks -> {OUT}/criterion_summary.md")
    for r in rows:
        print(f"{r['id']:<48} {r['median']:>12}  cv={r['cv_pct']}%")


if __name__ == "__main__":
    sys.exit(main())
