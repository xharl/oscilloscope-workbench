#!/usr/bin/env python3
"""Collect the hyperfine exports under perf/results/cli into one table.

hyperfine 2.0 JSON schema: {"results": [{"command": ..., "measurements":
[{"time_wall_clock": {"value": s, "unit": "second"}, "time_user": {...},
"time_system": {...}, "exit_code": 0}, ...]}]} — wall time is in seconds.

Usage: python perf/summarize_hyperfine.py
Writes perf/results/cli_summary.json and cli_summary.md.
"""
import glob
import json
import os
import statistics

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
DIR = os.path.join(ROOT, "perf", "results", "cli")
OUT = os.path.join(ROOT, "perf", "results")


def main():
    rows = []
    for p in sorted(glob.glob(os.path.join(DIR, "*.json"))):
        d = json.load(open(p, encoding="utf-8"))
        r = d["results"][0]
        ms = r.get("measurements")
        if ms:
            walls = [m["time_wall_clock"]["value"] * 1000.0 for m in ms]
            users = [m.get("time_user", {}).get("value", 0.0) * 1000.0 for m in ms]
            syss = [m.get("time_system", {}).get("value", 0.0) * 1000.0 for m in ms]
            codes = [m.get("exit_code", 0) for m in ms]
        else:  # hyperfine 1.x schema
            walls = [t * 1000.0 for t in r["times"]]
            users = [r.get("user", 0.0) * 1000.0]
            syss = [r.get("system", 0.0) * 1000.0]
            codes = [0]
        rows.append(
            {
                "name": os.path.basename(p)[:-5],
                "mean_ms": round(statistics.mean(walls), 2),
                "stddev_ms": round(statistics.stdev(walls), 2) if len(walls) > 1 else 0.0,
                "median_ms": round(statistics.median(walls), 2),
                "min_ms": round(min(walls), 2),
                "max_ms": round(max(walls), 2),
                "runs": len(walls),
                "exit_codes_ok": all(c == 0 for c in codes),
                "user_ms": round(statistics.mean(users), 1),
                "system_ms": round(statistics.mean(syss), 1),
            }
        )
    rows.sort(key=lambda x: x["mean_ms"])
    json.dump(rows, open(os.path.join(OUT, "cli_summary.json"), "w", encoding="utf-8"), indent=1)
    lines = ["| command | mean | σ | median | min | max | user | sys |", "|---|---:|---:|---:|---:|---:|---:|---:|"]
    for r in rows:
        lines.append(
            f"| `{r['name']}` | {r['mean_ms']} ms | {r['stddev_ms']} ms | {r['median_ms']} ms | {r['min_ms']} ms | {r['max_ms']} ms | {r['user_ms']} ms | {r['system_ms']} ms |"
        )
    open(os.path.join(OUT, "cli_summary.md"), "w", encoding="utf-8").write("\n".join(lines) + "\n")
    for r in rows:
        print(f"{r['name']:<24} {r['mean_ms']:>9.2f} ms  sd {r['stddev_ms']:>7.2f}  ok={r['exit_codes_ok']}  n={r['runs']}")


if __name__ == "__main__":
    main()
