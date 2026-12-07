#!/usr/bin/env python3
"""Independent re-measurement of the JSONL tail claims (Windows only).

Separates three byte quantities that the 2026-12-07 report merged into one
"OS-I/O" column:

  requested  - bytes the process asked the OS to read via ReadFile
               (GetProcessIoCounters.ReadTransferCount). Page faults on a
               memory mapping are NOT counted here.
  returned   - bytes of the tail window the engine reports (sum of record
               lengths in its TSV output). Identical for every engine.
  physical   - bytes the physical disks read during the run, from the
               system-wide raw counter \\PhysicalDisk(_Total)\\Disk Read Bytes/sec
               (cumulative raw value, PDH). System-wide: background activity
               of other processes is included; an idle window of the same
               length is measured as a noise reference.

Cache states:
  warm - file read once before the run (page cache populated).
  cold - before every run the file's cache is purged by opening it with
         FILE_FLAG_NO_BUFFERING (no admin needed). The script verifies the
         purge works by checking that a full Python read afterwards causes
         physical reads of roughly the file size; if not, cold numbers are
         marked as unverified.

Process startup is part of every wall-clock number. To make that visible the
script also times a no-op invocation of each runtime (startup floor).
Startup-subtracted values are an estimate (median minus median), not a direct
in-process measurement.

Usage:
  python scripts/bench_jsonl_verify.py --mib 100 --runs 15 --warmup 2 --json out.json
"""

from __future__ import annotations

import argparse
import ctypes
import ctypes.wintypes as wt
import hashlib
import json
import os
import platform
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import bench_large_jsonl as base

if os.name != "nt":
    raise SystemExit("bench_jsonl_verify.py needs Windows (GetProcessIoCounters, PDH)")

k32 = ctypes.WinDLL("kernel32", use_last_error=True)
pdh = ctypes.WinDLL("pdh")


class PDH_RAW_COUNTER(ctypes.Structure):
    _fields_ = [
        ("CStatus", wt.DWORD),
        ("TimeStamp", wt.FILETIME),
        ("FirstValue", ctypes.c_longlong),
        ("SecondValue", ctypes.c_longlong),
        ("MultiCount", wt.DWORD),
    ]


class DiskCounter:
    PATH = r"\PhysicalDisk(_Total)\Disk Read Bytes/sec"

    def __init__(self) -> None:
        self.q = ctypes.c_void_p()
        self.c = ctypes.c_void_p()
        if pdh.PdhOpenQueryW(None, 0, ctypes.byref(self.q)) != 0:
            raise OSError("PdhOpenQueryW failed")
        if pdh.PdhAddEnglishCounterW(self.q, self.PATH, 0, ctypes.byref(self.c)) != 0:
            raise OSError("PdhAddEnglishCounterW failed")

    def read(self) -> int:
        pdh.PdhCollectQueryData(self.q)
        raw = PDH_RAW_COUNTER()
        typ = wt.DWORD()
        if pdh.PdhGetRawCounterValue(self.c, ctypes.byref(typ), ctypes.byref(raw)) != 0:
            raise OSError("PdhGetRawCounterValue failed")
        return int(raw.FirstValue)


DISK = DiskCounter()


def purge_file_cache(path: Path) -> None:
    """Open with FILE_FLAG_NO_BUFFERING: NTFS flushes + purges the cached
    section of a file when a non-cached handle is opened and no other cached
    handle is open."""
    GENERIC_READ = 0x80000000
    FILE_SHARE_READ = 0x1
    OPEN_EXISTING = 3
    FILE_FLAG_NO_BUFFERING = 0x20000000
    k32.CreateFileW.restype = wt.HANDLE
    h = k32.CreateFileW(str(path), GENERIC_READ, FILE_SHARE_READ, None,
                        OPEN_EXISTING, FILE_FLAG_NO_BUFFERING, None)
    if h in (None, wt.HANDLE(-1).value):
        raise OSError(ctypes.get_last_error(), "CreateFileW NO_BUFFERING failed")
    k32.CloseHandle(h)


def run_once(cmd: list[str]) -> dict:
    d0 = DISK.read()
    t0 = time.perf_counter()
    proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    out, err = proc.communicate()
    wall = (time.perf_counter() - t0) * 1000.0
    d1 = DISK.read()
    pmc = base._ProcessMemoryCounters()
    pmc.cb = ctypes.sizeof(pmc)
    ctypes.windll.psapi.GetProcessMemoryInfo(int(proc._handle), ctypes.byref(pmc), pmc.cb)
    io = base._IoCounters()
    ctypes.windll.kernel32.GetProcessIoCounters(int(proc._handle), ctypes.byref(io))
    if proc.returncode != 0:
        raise RuntimeError(f"rc={proc.returncode}: {cmd}\n{err.decode(errors='replace')}")
    return {
        "stdout": out.decode(),
        "wall_ms": wall,
        "requested_bytes": int(io.ReadTransferCount),
        "read_ops": int(io.ReadOperationCount),
        "page_faults": int(pmc.PageFaultCount),
        "peak_ws": int(pmc.PeakWorkingSetSize),
        "physical_bytes": d1 - d0,
    }


def stats(xs: list[float]) -> dict:
    xs = sorted(xs)
    n = len(xs)
    q = lambda p: xs[min(n - 1, max(0, round(p * (n - 1))))]
    return {
        "n": n,
        "median": statistics.median(xs),
        "min": xs[0],
        "max": xs[-1],
        "p25": q(0.25),
        "p75": q(0.75),
        "stdev": statistics.stdev(xs) if n > 1 else 0.0,
    }


def returned_bytes(stdout: str) -> tuple[int, int, list]:
    rows = base.parse_tsv_ranges(stdout)
    return sum(r[3] for r in rows), len(rows), [(r[1], r[2]) for r in rows]


def measure(cmd, runs, warmup, cold, path):
    for _ in range(warmup):
        if cold:
            purge_file_cache(path)
        run_once(cmd)
    samples = []
    for _ in range(runs):
        if cold:
            purge_file_cache(path)
        samples.append(run_once(cmd))
    return samples


def idle_noise(seconds: float, reps: int) -> dict:
    vals = []
    for _ in range(reps):
        d0 = DISK.read()
        time.sleep(seconds)
        vals.append(DISK.read() - d0)
    return stats(vals)


def summarize(samples: list[dict]) -> dict:
    return {
        "wall_ms": stats([s["wall_ms"] for s in samples]),
        "requested_bytes": stats([s["requested_bytes"] for s in samples]),
        "read_ops": stats([s["read_ops"] for s in samples]),
        "page_faults": stats([s["page_faults"] for s in samples]),
        "peak_ws_mib": stats([s["peak_ws"] / 1048576 for s in samples]),
        "physical_bytes": stats([s["physical_bytes"] for s in samples]),
    }


def hardware() -> dict:
    info = {"platform": platform.platform(), "python": platform.python_version(),
            "logical_cpus": os.cpu_count()}
    try:
        ps = ("Get-CimInstance Win32_Processor | Select -First 1 -Expand Name;"
              "(Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory;"
              "Get-PhysicalDisk | ForEach-Object { $_.FriendlyName + ' | ' + $_.MediaType + ' | ' + $_.BusType }")
        out = subprocess.check_output(["powershell", "-NoProfile", "-Command", ps], text=True,
                                      timeout=60).strip().splitlines()
        info["cpu"] = out[0].strip()
        info["ram_gib"] = round(int(out[1]) / 2**30, 1)
        info["disks"] = [x.strip() for x in out[2:] if x.strip()]
    except (OSError, subprocess.SubprocessError, ValueError, IndexError) as exc:
        info["hw_error"] = str(exc)
    return info


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--mib", type=int, default=100)
    ap.add_argument("--runs", type=int, default=15)
    ap.add_argument("--warmup", type=int, default=2)
    ap.add_argument("--records", type=int, default=50)
    ap.add_argument("--max-bytes", type=int, default=65536)
    ap.add_argument("--binary", type=Path, default=base.default_binary())
    ap.add_argument("--json", type=Path)
    ap.add_argument("--workdir", type=Path, help="directory for the generated file (default: temp)")
    args = ap.parse_args()

    node = "node"
    report: dict = {"hardware": hardware(), "args": {k: str(v) for k, v in vars(args).items()}}
    report["versions"] = {
        "binary": subprocess.check_output([str(args.binary), "--version"], text=True).strip(),
        "node": subprocess.check_output([node, "--version"], text=True).strip(),
    }

    with tempfile.TemporaryDirectory(prefix="mmapverify-", dir=args.workdir) as td:
        td = Path(td)
        data = td / f"ledger_{args.mib}mib.jsonl"
        meta = base.generate_synthetic_jsonl(data, args.mib)
        report["dataset"] = {"bytes": meta["bytes"], "records": meta.get("records"),
                             "sha256": hashlib.sha256(data.read_bytes()).hexdigest()}
        scripts = {}
        for name, src in (("py_tail", base.PYTHON_TAIL_FULLSCAN_SCRIPT),
                          ("node_tail", base.NODE_TAIL_FULLSCAN_SCRIPT),
                          ("node_pread", base.NODE_TAIL_PREAD_SCRIPT)):
            p = td / (name + (".py" if name.startswith("py") else ".js"))
            p.write_text(src, encoding="utf-8")
            scripts[name] = str(p)
        noop_js = td / "noop.js"
        noop_js.write_text("", encoding="utf-8")
        noop_py = td / "noop.py"
        noop_py.write_text("", encoding="utf-8")

        R, B = str(args.records), str(args.max_bytes)
        engines = {
            "mmap-chunker tail (pread)": [str(args.binary), "tail", str(data), "--records", R, "--max-bytes", B, "--source", "pread"],
            "mmap-chunker tail (mmap)": [str(args.binary), "tail", str(data), "--records", R, "--max-bytes", B, "--source", "mmap"],
            "python full-scan tail": [sys.executable, scripts["py_tail"], str(data), R, B],
            "node full-scan tail": [node, scripts["node_tail"], str(data), R, B],
            "node bounded pread tail": [node, scripts["node_pread"], str(data), R, B],
        }
        floors = {
            "startup: mmap-chunker --version": [str(args.binary), "--version"],
            "startup: python empty script": [sys.executable, str(noop_py)],
            "startup: node empty script": [node, str(noop_js)],
        }

        # Result equality first.
        ref = None
        parity = {}
        for name, cmd in engines.items():
            out = run_once(cmd)["stdout"]
            rb, nrec, ranges = returned_bytes(out)
            if ref is None:
                ref = ranges
            s, e = ranges[0][0], ranges[-1][1]
            parity[name] = {"returned_bytes": rb, "records": nrec, "equal_to_first": ranges == ref,
                            "window": [s, e], "sha256_16": base.sha256_window(data, s, e)}
        report["parity"] = parity
        assert all(v["equal_to_first"] for v in parity.values()), parity

        # Cold-purge self-check: full read after purge must hit the disk.
        purge_file_cache(data)
        chk = run_once([sys.executable, "-c", f"open(r'{data}','rb').read()"])
        purge_ok = chk["physical_bytes"] >= 0.8 * meta["bytes"]
        warm_chk = run_once([sys.executable, "-c", f"open(r'{data}','rb').read()"])
        report["purge_check"] = {"cold_full_read_physical": chk["physical_bytes"],
                                 "warm_full_read_physical": warm_chk["physical_bytes"],
                                 "file_bytes": meta["bytes"], "purge_effective": purge_ok}

        report["idle_noise_100ms"] = idle_noise(0.1, 15)

        results = {"warm": {}, "cold": {}}
        for state in ("warm", "cold"):
            if state == "warm":
                data.read_bytes()  # populate cache
            for name, cmd in {**floors, **engines}.items():
                cold = state == "cold" and name in engines
                results[state][name] = summarize(measure(cmd, args.runs, args.warmup, cold, data))
                print(f"[{state}] {name}: median {results[state][name]['wall_ms']['median']:.2f} ms",
                      file=sys.stderr)
        report["results"] = results

    text = json.dumps(report, indent=2)
    if args.json:
        args.json.write_text(text, encoding="utf-8")
    print(text)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
