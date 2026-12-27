#!/usr/bin/env python3
"""Resolve samply frame RVAs to names using dbghelp + the local PDBs.

samply's --save-only output on Windows carries raw RVAs (funcTable.name is
"0x…") for every module; this walks the recordings, loads each PE module at a
synthetic base with SymLoadModuleEx, and asks SymFromAddr for the name (and
SymGetLineFromAddr64 for the source line).

Usage: python perf/symbolize_samply.py [profile.json.gz ...]
Writes perf/results/symbols.json = {"libs": {lib: {hex_rva: "name|file:line"}}}
"""
import ctypes
import glob
import gzip
import json
import os
import struct
import sys
from ctypes import wintypes as wt

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
DIR = os.path.join(ROOT, "perf", "results", "samply")

dbghelp = ctypes.WinDLL("dbghelp.dll", use_last_error=True)

SYMOPT_UNDNAME = 0x00000002
SYMOPT_DEFERRED_LOADS = 0x00000004
SYMOPT_LOAD_LINES = 0x00000010
SYMOPT_FAIL_CRITICAL_ERRORS = 0x00000200


class SYMBOL_INFO(ctypes.Structure):
    _fields_ = [
        ("SizeOfStruct", wt.ULONG),
        ("TypeIndex", wt.ULONG),
        ("Reserved", ctypes.c_ulonglong * 2),
        ("Index", wt.ULONG),
        ("Size", wt.ULONG),
        ("ModBase", ctypes.c_ulonglong),
        ("Flags", wt.ULONG),
        ("Value", ctypes.c_ulonglong),
        ("Address", ctypes.c_ulonglong),
        ("Register", wt.ULONG),
        ("Scope", wt.ULONG),
        ("Tag", wt.ULONG),
        ("NameLen", wt.ULONG),
        ("MaxNameLen", wt.ULONG),
        ("Name", ctypes.c_char * 2048),
    ]


class IMAGEHLP_LINE64(ctypes.Structure):
    _fields_ = [
        ("SizeOfStruct", wt.DWORD),
        ("Key", ctypes.c_void_p),
        ("LineNumber", wt.DWORD),
        ("FileName", ctypes.c_char_p),
        ("Address", ctypes.c_ulonglong),
    ]


dbghelp.SymInitialize.argtypes = [wt.HANDLE, wt.LPCSTR, wt.BOOL]
dbghelp.SymInitialize.restype = wt.BOOL
dbghelp.SymSetOptions.argtypes = [wt.DWORD]
dbghelp.SymSetOptions.restype = wt.DWORD
dbghelp.SymLoadModuleEx.argtypes = [
    wt.HANDLE, wt.HANDLE, wt.LPCSTR, wt.LPCSTR, ctypes.c_ulonglong,
    wt.DWORD, ctypes.c_void_p, wt.DWORD,
]
dbghelp.SymLoadModuleEx.restype = ctypes.c_ulonglong
dbghelp.SymFromAddr.argtypes = [wt.HANDLE, ctypes.c_ulonglong, ctypes.POINTER(ctypes.c_ulonglong), ctypes.POINTER(SYMBOL_INFO)]
dbghelp.SymFromAddr.restype = wt.BOOL
dbghelp.SymGetLineFromAddr64.argtypes = [wt.HANDLE, ctypes.c_ulonglong, ctypes.POINTER(wt.DWORD), ctypes.POINTER(IMAGEHLP_LINE64)]
dbghelp.SymGetLineFromAddr64.restype = wt.BOOL
dbghelp.SymSetSearchPath.argtypes = [wt.HANDLE, wt.LPCSTR]
dbghelp.SymCleanup.argtypes = [wt.HANDLE]
dbghelp.SymCleanup.restype = wt.BOOL


def sym_handle():
    h = ctypes.c_void_p(0x1234)  # pseudo process handle: dbghelp just keys on it
    dbghelp.SymSetOptions(SYMOPT_UNDNAME | SYMOPT_DEFERRED_LOADS | SYMOPT_LOAD_LINES | SYMOPT_FAIL_CRITICAL_ERRORS)
    if not dbghelp.SymInitialize(h, None, False):
        raise OSError(f"SymInitialize: {ctypes.get_last_error()}")
    return h


def pe_size_of_image(path):
    """SizeOfImage from the PE32+ optional header (dbghelp needs the range)."""
    with open(path, "rb") as f:
        head = f.read(4096)
    e_lfanew = struct.unpack_from("<I", head, 0x3C)[0]
    opt = e_lfanew + 24
    return struct.unpack_from("<I", head, opt + 56)[0]


def load_module(h, path, base):
    # A zero DllSize leaves the module without an address range and SymFromAddr
    # then fails with ERROR_MOD_NOT_FOUND (126): pass SizeOfImage.
    try:
        size = pe_size_of_image(path)
    except Exception:
        size = 0
    r = dbghelp.SymLoadModuleEx(h, None, path.encode(), None, base, size, None, 0)
    if not r:
        err = ctypes.get_last_error()
        if err not in (0, 126):  # ERROR_SUCCESS / ERROR_MOD_NOT_FOUND (no PDB) are fine
            return 0
    return base


def lookup(h, addr):
    # dbghelp validates SizeOfStruct against the canonical 88-byte SYMBOL_INFO
    # (Name[1] at offset 84 + 8-byte struct alignment); ours carries Name[2048].
    si = SYMBOL_INFO()
    si.SizeOfStruct = SYMBOL_INFO.Name.offset + 4
    si.MaxNameLen = 2048
    disp = ctypes.c_ulonglong(0)
    if not dbghelp.SymFromAddr(h, addr, ctypes.byref(disp), ctypes.byref(si)):
        return None
    name = si.Name.decode("utf-8", "replace")
    line = IMAGEHLP_LINE64()
    line.SizeOfStruct = ctypes.sizeof(IMAGEHLP_LINE64)
    d2 = wt.DWORD(0)
    src = ""
    if dbghelp.SymGetLineFromAddr64(h, addr, ctypes.byref(d2), ctypes.byref(line)):
        try:
            fn = line.FileName.decode("utf-8", "replace") if line.FileName else ""
        except Exception:
            fn = ""
        src = f"{fn}:{line.LineNumber}"
    return name, src


def main(argv):
    paths = argv[1:] or sorted(glob.glob(os.path.join(DIR, "*.json.gz")))
    if not paths:
        print("no profile found")
        return 1
    h = sym_handle()
    lib_bases = {}
    out = {}
    for path in paths:
        p = json.load(gzip.open(path, "rt", encoding="utf-8"))
        libs = p["libs"]
        for t in p["threads"]:
            fn = t["funcTable"]
            rt = t["resourceTable"]
            for fi in range(fn["length"]):
                name_idx = fn["name"][fi]
                if name_idx is None:
                    continue
                raw = t["stringArray"][name_idx]
                if not raw.startswith("0x"):
                    continue
                res = fn["resource"][fi]
                if res is None or res < 0:
                    continue
                li = rt["lib"][res]
                lib = libs[li]
                key = (lib["name"], lib["path"])
                if key not in lib_bases:
                    base = 0x10000000 + len(lib_bases) * 0x02000000
                    got = load_module(h, lib["path"], base)
                    lib_bases[key] = got
                base = lib_bases[key]
                rva = int(raw, 16)
                res_name = None
                if base:
                    got = lookup(h, base + rva)
                    if got:
                        res_name = got[0] + ("|" + got[1] if got[1] else "")
                d = out.setdefault(lib["name"], {})
                d[hex(rva)] = res_name
    resolved = sum(1 for lib in out.values() for v in lib.values() if v)
    total = sum(len(lib) for lib in out.values())
    print(f"symbolized {resolved}/{total} RVAs across {len(out)} modules")
    with open(os.path.join(ROOT, "perf", "results", "symbols.json"), "w", encoding="utf-8") as f:
        json.dump(out, f, indent=0)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
