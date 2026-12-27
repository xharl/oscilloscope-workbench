#!/usr/bin/env python3
"""Summarise samply (Firefox Profiler format) recordings into self-time tables.

Usage: python perf/analyze_samply.py [profile.json.gz ...] [--top N]
       (default: every *.json.gz under perf/results/samply)
Reads perf/results/symbols.json (from symbolize_samply.py) to turn the raw
Windows RVAs into function names. Writes perf/results/samply_summary.json and
prints the top functions per profile.
"""
import glob
import gzip
import json
import os
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
DIR = os.path.join(ROOT, "perf", "results", "samply")
SYMFILE = os.path.join(ROOT, "perf", "results", "symbols.json")


def load_symbols():
    if os.path.exists(SYMFILE):
        return json.load(open(SYMFILE, encoding="utf-8"))
    return {}


def short_src(src):
    if not src:
        return ""
    return src.replace("\\", "/").rsplit("/", 1)[-1]


def analyze(path, symmap, top_n=25):
    p = json.load(gzip.open(path, "rt", encoding="utf-8"))
    libs = [l["name"] for l in p["libs"]]
    cats = [c["name"] for c in p.get("meta", {}).get("categories", [])]
    self_ms = {}
    cat_ms = {}
    mod_ms = {}
    total_w = 0.0
    resolved = 0
    unresolved = 0
    for t in p["threads"]:
        s = t.get("samples") or {}
        wts = s.get("weight") or []
        stacks = s.get("stack") or []
        if not wts:
            continue
        st = t["stackTable"]
        ft = t["frameTable"]
        fn = t["funcTable"]
        rt = t["resourceTable"]
        strs = t["stringArray"]
        for i, w in enumerate(wts):
            if w is None:
                continue
            total_w += w
            stack = stacks[i] if i < len(stacks) else None
            if stack is None:
                self_ms["(idle)"] = self_ms.get("(idle)", 0.0) + w
                continue
            frame = st["frame"][stack]
            func = ft["func"][frame]
            raw = strs[fn["name"][func]]
            lib = ""
            res = fn["resource"][func]
            if res is not None and res >= 0:
                lib = libs[rt["lib"][res]]
            if raw.startswith("0x"):
                hit = symmap.get(lib, {}).get(hex(int(raw, 16)))
                if hit:
                    name, _, src = hit.partition("|")
                    name = f"{name}  [{short_src(src)}]" if src else name
                    resolved += 1
                else:
                    name = f"{lib}!{raw}"
                    unresolved += 1
            else:
                name = raw
                resolved += 1
            self_ms[name] = self_ms.get(name, 0.0) + w
            mod_ms[lib or "?"] = mod_ms.get(lib or "?", 0.0) + w
            c = ft["category"][frame]
            cn = cats[c] if c is not None and c < len(cats) else "?"
            cat_ms[cn] = cat_ms.get(cn, 0.0) + w
    top = sorted(self_ms.items(), key=lambda kv: -kv[1])[:top_n]
    return {
        "file": os.path.basename(path),
        "total_weight_ms": round(total_w, 1),
        "samples_resolved": resolved,
        "samples_unresolved": unresolved,
        "categories": {k: round(v, 1) for k, v in sorted(cat_ms.items(), key=lambda kv: -kv[1])},
        "modules": {k: round(v, 1) for k, v in list(sorted(mod_ms.items(), key=lambda kv: -kv[1]))[:12]},
        "top": [(k, round(v, 1)) for k, v in top],
    }


def main(argv):
    top_n = 25
    args = argv[1:]
    if "--top" in args:
        i = args.index("--top")
        top_n = int(args[i + 1])
        del args[i : i + 2]
    paths = args or sorted(glob.glob(os.path.join(DIR, "*.json.gz")))
    if not paths:
        print("no profile found in", DIR)
        return 1
    symmap = load_symbols()
    out = []
    for path in paths:
        r = analyze(path, symmap, top_n)
        out.append(r)
        print("=" * 110)
        print(f"{r['file']}  total={r['total_weight_ms']} ms  resolved={r['samples_resolved']} unresolved={r['samples_unresolved']}")
        print("  cats: " + ", ".join(f"{k}={v}" for k, v in r["categories"].items()))
        print("  modules: " + ", ".join(f"{k}={v}" for k, v in r["modules"].items()))
        for name, w in r["top"]:
            print(f"  {w:9.1f}  {name[:120]}")
    with open(os.path.join(ROOT, "perf", "results", "samply_summary.json"), "w", encoding="utf-8") as f:
        json.dump(out, f, indent=1)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
