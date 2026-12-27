#!/usr/bin/env python3
"""Rank the dhat heap profile (perf/dhat-heap.json) by allocation site.

Usage: python perf/summarize_dhat.py [path/to/dhat-heap.json]
Prints the top program points by total allocated bytes and by live bytes, and
writes perf/results/dhat_summary.md.
"""
import json
import os
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
SRC = sys.argv[1] if len(sys.argv) > 1 else os.path.join(ROOT, "perf", "dhat-heap.json")


def short(frame):
    # "0x7ff…: name (path:line:col)" -> "name (file:line)"
    s = frame.split(": ", 1)[-1]
    if " (" in s:
        head, tail = s.rsplit(" (", 1)
        tail = tail.rstrip(")")
        fileline = tail.split(":0)")[0] if False else tail
        parts = fileline.split("\\")
        return f"{head} [{parts[-1][:60]}]"
    return s[:90]


def main():
    d = json.load(open(SRC, encoding="utf-8"))
    ftbl = d["ftbl"]
    pps = d["pps"]
    tot = sum(p["tb"] for p in pps)
    live_peak = max(p["mb"] for p in pps) if pps else 0
    top = sorted(pps, key=lambda p: -p["tb"])[:25]
    lines = [
        f"dhat ({d['mode']}), total allocated {tot:,} bytes in {sum(p['tbk'] for p in pps):,} blocks; "
        f"peak live per point {live_peak:,} bytes; duration {round((d['te'] - d['tg']) / 1e6, 2)} s",
        "",
        "| total bytes | blocks | peak live | innermost frames |",
        "|---:|---:|---:|---|",
    ]
    for p in top:
        frames = [short(ftbl[i]) for i in p["fs"][:4]]
        lines.append(f"| {p['tb']:,} | {p['tbk']:,} | {p['mb']:,} | {' ← '.join(frames)} |")
    out = os.path.join(ROOT, "perf", "results", "dhat_summary.md")
    os.makedirs(os.path.dirname(out), exist_ok=True)
    open(out, "w", encoding="utf-8").write("\n".join(lines) + "\n")
    print("\n".join(lines[:30]))
    print("\nwrote", out)


if __name__ == "__main__":
    main()
