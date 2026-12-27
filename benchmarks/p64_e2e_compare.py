#!/usr/bin/env python3
"""P64 Comparative End-to-End Benchmark for mmap-chunker-core.

Measures full end-to-end pipelines (file open -> partition planning -> full chunk
materialization -> downstream record count + SHA-256 over all emitted chunks to
prevent dead-code elimination and verify byte-exact parity):

  1. mmap_chunker (source="mmap")     + range-bounded chunk read & SHA-256
  2. mmap_chunker (source="windowed") + range-bounded chunk read & SHA-256
  3. mmap_chunker (source="pread")    + range-bounded chunk read & SHA-256
  4. Python stdlib io.BufferedReader  (delimiter chunking + SHA-256)
  5. Python stdlib mmap.mmap          (delimiter boundary scan + slice SHA-256)

Generates synthetic files in a temporary directory and deletes them on exit.
"""

from __future__ import annotations

import argparse
import ctypes
import gc
import hashlib
import io
import json
import mmap
import os
import platform
import shutil
import statistics
import sys
import tempfile
import time
import tracemalloc
from pathlib import Path
from typing import Callable

# Allow running directly from a source checkout without editable install.
_REPO_ROOT = Path(__file__).resolve().parents[1]
_PY_SRC = _REPO_ROOT / "python"
if _PY_SRC.is_dir() and str(_PY_SRC) not in sys.path:
    sys.path.insert(0, str(_PY_SRC))

try:
    from mmap_chunker import plan_file_ranges

    HAS_MMAP_CHUNKER = True
except Exception as _exc:  # pragma: no cover - e.g. Linux without .so
    HAS_MMAP_CHUNKER = False
    _IMPORT_ERR = str(_exc)

MIB = 1024 * 1024
READ_BUF = 1024 * 1024  # 1 MiB streaming chunk buffer for materialization


def current_rss_bytes() -> int:
    """Return current process RSS in bytes (Windows & POSIX)."""
    if sys.platform == "win32":
        class PROCESS_MEMORY_COUNTERS(ctypes.Structure):
            _fields_ = [
                ("cb", ctypes.c_ulong),
                ("PageFaultCount", ctypes.c_ulong),
                ("PeakWorkingSetSize", ctypes.c_size_t),
                ("WorkingSetSize", ctypes.c_size_t),
                ("QuotaPeakPagedPoolUsage", ctypes.c_size_t),
                ("QuotaPagedPoolUsage", ctypes.c_size_t),
                ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t),
                ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
                ("PagefileUsage", ctypes.c_size_t),
                ("PeakPagefileUsage", ctypes.c_size_t),
            ]

        counters = PROCESS_MEMORY_COUNTERS()
        counters.cb = ctypes.sizeof(counters)
        handle = ctypes.windll.kernel32.GetCurrentProcess()
        if ctypes.windll.psapi.GetProcessMemoryInfo(
            handle, ctypes.byref(counters), counters.cb
        ):
            return int(counters.WorkingSetSize)
        return 0
    try:
        with open("/proc/self/statm", "r", encoding="utf-8") as fh:
            pages = int(fh.read().split()[1])
        return pages * os.sysconf("SC_PAGE_SIZE")
    except OSError:
        import resource

        return int(resource.getrusage(resource.RUSAGE_SELF).ru_maxrss) * 1024


def generate_file(
    path: Path,
    total_bytes: int,
    record_bytes: int,
    delim: bytes = b"\n",
    unaligned_extra: int = 17,
) -> int:
    """Create a deterministic synthetic file with exact delimiter-terminated records."""
    if total_bytes == 0:
        path.write_bytes(b"")
        return 0

    payload_len = max(1, record_bytes - len(delim))
    # Deterministic varied payload so SHA-256 is non-trivial.
    unit = (b'{"id":123456,"text":"' + b"x" * max(0, payload_len - 23) + b'"}')[:payload_len]
    if len(unit) < payload_len:
        unit = unit + b"a" * (payload_len - len(unit))
    rec = unit + delim

    target = total_bytes + unaligned_extra
    block_reps = max(1, (4 * MIB) // len(rec))
    block = rec * block_reps

    written = 0
    with open(path, "wb") as fh:
        while written + len(block) <= target:
            fh.write(block)
            written += len(block)
        rem = target - written
        if rem > 0:
            full = rem // len(rec)
            if full > 0:
                fh.write(rec * full)
                written += full * len(rec)
            tail = target - written
            if tail >= len(delim):
                fh.write(b"z" * (tail - len(delim)) + delim)
                written += tail
    return written


def _process_range_fd(
    fh: io.BufferedReader,
    start: int,
    end: int,
    delim_byte: bytes,
) -> tuple[int, int, str]:
    """Read [start, end), count records, and compute SHA-256 over emitted bytes."""
    fh.seek(start)
    remaining = end - start
    h = hashlib.sha256()
    records = 0
    total = 0
    while remaining > 0:
        chunk = fh.read(min(READ_BUF, remaining))
        if not chunk:
            break
        h.update(chunk)
        records += chunk.count(delim_byte)
        total += len(chunk)
        remaining -= len(chunk)
    return total, records, h.hexdigest()


def run_mmap_chunker_e2e(
    path: Path, parts: int, source: str, delim: bytes = b"\n"
) -> tuple[float, int, int, str]:
    """Plan with mmap_chunker_core, then materialize and hash every planned range."""
    t_plan0 = time.perf_counter()
    plan = plan_file_ranges(path, parts=parts, delimiter=delim, source=source)
    plan_s = time.perf_counter() - t_plan0

    total_bytes = 0
    total_records = 0
    whole_hash = hashlib.sha256()
    with open(path, "rb", buffering=READ_BUF) as fh:
        for r in plan.ranges:
            fh.seek(r.start)
            remaining = r.length
            while remaining > 0:
                chunk = fh.read(min(READ_BUF, remaining))
                if not chunk:
                    break
                whole_hash.update(chunk)
                total_records += chunk.count(delim)
                total_bytes += len(chunk)
                remaining -= len(chunk)
    return plan_s, total_bytes, total_records, whole_hash.hexdigest()


def run_stdlib_buffered_e2e(
    path: Path, parts: int, delim: bytes = b"\n"
) -> tuple[float, int, int, str]:
    """Stdlib io.BufferedReader chunking + record count + SHA-256."""
    file_size = path.stat().st_size
    if file_size == 0:
        return 0.0, 0, 0, hashlib.sha256().hexdigest()

    # Pass 1 (planning): scan with BufferedReader to find record-aligned partition boundaries.
    t_plan0 = time.perf_counter()
    targets = [(file_size * i) // parts for i in range(1, parts)]
    boundaries: list[int] = []
    t_idx = 0
    offset = 0
    with open(path, "rb", buffering=READ_BUF) as fh:
        for line in fh:
            offset += len(line)
            while t_idx < len(targets) and offset >= targets[t_idx]:
                if not boundaries or boundaries[-1] < offset:
                    boundaries.append(offset)
                t_idx += 1
    ranges: list[tuple[int, int]] = []
    start = 0
    for b in boundaries:
        if b > start:
            ranges.append((start, b))
            start = b
    if start < file_size:
        ranges.append((start, file_size))
    plan_s = time.perf_counter() - t_plan0

    # Pass 2 (materialization & downstream SHA-256 + record count).
    total_bytes = 0
    total_records = 0
    whole_hash = hashlib.sha256()
    with open(path, "rb", buffering=READ_BUF) as fh:
        for s, e in ranges:
            fh.seek(s)
            rem = e - s
            while rem > 0:
                chunk = fh.read(min(READ_BUF, rem))
                if not chunk:
                    break
                whole_hash.update(chunk)
                total_records += chunk.count(delim)
                total_bytes += len(chunk)
                rem -= len(chunk)
    return plan_s, total_bytes, total_records, whole_hash.hexdigest()


def run_stdlib_mmap_e2e(
    path: Path, parts: int, delim: bytes = b"\n"
) -> tuple[float, int, int, str]:
    """Stdlib mmap.mmap boundary scanning + materialized slice SHA-256."""
    file_size = path.stat().st_size
    if file_size == 0:
        return 0.0, 0, 0, hashlib.sha256().hexdigest()

    t_plan0 = time.perf_counter()
    with open(path, "rb") as fh:
        with mmap.mmap(fh.fileno(), 0, access=mmap.ACCESS_READ) as mm:
            boundaries: list[int] = []
            last = 0
            for i in range(1, parts):
                target = (file_size * i) // parts
                if target <= last:
                    continue
                pos = mm.find(delim, target)
                boundary = (pos + len(delim)) if pos != -1 else file_size
                if boundary > last:
                    boundaries.append(boundary)
                    last = boundary
                if last == file_size:
                    break
            ranges: list[tuple[int, int]] = []
            start = 0
            for b in boundaries:
                if b > start:
                    ranges.append((start, b))
                    start = b
            if start < file_size:
                ranges.append((start, file_size))
            plan_s = time.perf_counter() - t_plan0

            total_bytes = 0
            total_records = 0
            whole_hash = hashlib.sha256()
            for s, e in ranges:
                pos = s
                while pos < e:
                    end_slice = min(pos + READ_BUF, e)
                    chunk = mm[pos:end_slice]
                    whole_hash.update(chunk)
                    total_records += chunk.count(delim)
                    total_bytes += len(chunk)
                    pos = end_slice
    return plan_s, total_bytes, total_records, whole_hash.hexdigest()


def percentile(values: list[float], p: float) -> float:
    sv = sorted(values)
    if not sv:
        return 0.0
    idx = min(len(sv) - 1, max(0, int((len(sv) * p) + 0.999999) - 1))
    return sv[idx]


def bench_one(
    fn: Callable[[], tuple[float, int, int, str]],
    reps: int,
    file_size: int,
) -> dict[str, object]:
    # 1 warmup
    fn()
    gc.collect()

    e2e_ms: list[float] = []
    plan_ms: list[float] = []
    peak_py_kib = 0.0
    max_rss_delta_kib = 0.0
    last_check = (0, 0, "")

    for _ in range(reps):
        gc.collect()
        rss_before = current_rss_bytes()
        tracemalloc.start()
        t0 = time.perf_counter()
        plan_s, nbytes, nrecs, digest = fn()
        dt = time.perf_counter() - t0
        _, peak_py = tracemalloc.get_traced_memory()
        tracemalloc.stop()
        rss_after = current_rss_bytes()

        e2e_ms.append(dt * 1000.0)
        plan_ms.append(plan_s * 1000.0)
        peak_py_kib = max(peak_py_kib, peak_py / 1024.0)
        max_rss_delta_kib = max(max_rss_delta_kib, max(0, rss_after - rss_before) / 1024.0)
        last_check = (nbytes, nrecs, digest)

    p50 = percentile(e2e_ms, 0.50)
    p95 = percentile(e2e_ms, 0.95)
    plan_p50 = percentile(plan_ms, 0.50)
    mib_s = (file_size / MIB) / (p50 / 1000.0) if p50 > 0 and file_size > 0 else 0.0
    return {
        "p50_ms": round(p50, 3),
        "p95_ms": round(p95, 3),
        "plan_p50_ms": round(plan_p50, 3),
        "throughput_mib_s": round(mib_s, 1),
        "peak_py_kib": round(peak_py_kib, 1),
        "rss_delta_kib": round(max_rss_delta_kib, 1),
        "bytes": last_check[0],
        "records": last_check[1],
        "sha256": last_check[2],
    }


def main() -> int:
    parser = argparse.ArgumentParser(description="P64 Comparative E2E Benchmark")
    parser.add_argument(
        "--sizes-mib",
        type=str,
        default="10,100,250",
        help="Comma-separated synthetic file sizes in MiB (default: 10,100,250)",
    )
    parser.add_argument("--parts", type=int, default=8)
    parser.add_argument("--reps", type=int, default=5)
    parser.add_argument("--temp-dir", type=str, default=None)
    parser.add_argument("--stdlib-only", action="store_true")
    parser.add_argument("--json-out", type=str, default=None)
    args = parser.parse_args()

    sizes_mib = [int(x.strip()) for x in args.sizes_mib.split(",") if x.strip()]
    use_native = HAS_MMAP_CHUNKER and not args.stdlib_only

    tmp_root = Path(
        tempfile.mkdtemp(prefix="p64_e2e_bench_", dir=args.temp_dir)
    )
    results: list[dict[str, object]] = []
    try:
        print(
            f"Platform: {platform.system()} {platform.release()} | "
            f"Python {platform.python_version()} | temp={tmp_root} | "
            f"native_mmap_chunker={use_native}"
        )
        print(
            f"{'scenario':<20} {'engine':<22} {'size_MiB':>8} "
            f"{'plan_p50_ms':>11} {'e2e_p50_ms':>10} {'e2e_p95_ms':>10} "
            f"{'MiB/s':>8} {'py_KiB':>9} {'rss_d_KiB':>10}"
        )

        # Build test cases: large scale + edge cases
        cases: list[tuple[str, int, int, bytes, int]] = []
        for sm in sizes_mib:
            cases.append((f"scale_{sm}MiB", sm * MIB, 256, b"\n", 17))
        cases.extend(
            [
                ("edge_empty", 0, 64, b"\n", 0),
                ("edge_huge_2MiB_rec", 2 * MIB, 2 * MIB, b"\n", 0),
                ("edge_crlf_10MiB", 10 * MIB, 256, b"\r\n", 17),
                ("edge_unaligned_10MiB", 10 * MIB, 131, b"\n", 37),
            ]
        )

        for name, total_b, rec_b, delim, extra in cases:
            fpath = tmp_root / f"{name}.jsonl"
            actual_size = generate_file(
                fpath, total_b, rec_b, delim=delim, unaligned_extra=extra
            )
            reps = args.reps if actual_size <= 100 * MIB else max(3, args.reps - 2)

            engines: list[tuple[str, Callable[[], tuple[float, int, int, str]]]] = []
            if use_native:
                engines.extend(
                    [
                        ("mmap_chunker(mmap)", lambda p=fpath: run_mmap_chunker_e2e(p, args.parts, "mmap")),
                        ("mmap_chunker(windowed)", lambda p=fpath: run_mmap_chunker_e2e(p, args.parts, "windowed")),
                        ("mmap_chunker(pread)", lambda p=fpath: run_mmap_chunker_e2e(p, args.parts, "pread")),
                    ]
                )
            engines.extend(
                [
                    ("stdlib_BufferedReader", lambda p=fpath: run_stdlib_buffered_e2e(p, args.parts)),
                    ("stdlib_mmap", lambda p=fpath: run_stdlib_mmap_e2e(p, args.parts)),
                ]
            )

            ref_check = None
            for ename, efn in engines:
                m = bench_one(efn, reps=reps, file_size=actual_size)
                chk = (m["bytes"], m["records"], m["sha256"])
                if ref_check is None:
                    ref_check = chk
                elif chk != ref_check:
                    raise AssertionError(
                        f"PARITY MISMATCH in {name} ({ename}): {chk} != {ref_check}"
                    )
                row = {"scenario": name, "engine": ename, "size_bytes": actual_size, **m}
                results.append(row)
                print(
                    f"{name:<20} {ename:<22} {actual_size / MIB:>8.2f} "
                    f"{m['plan_p50_ms']:>11.3f} {m['p50_ms']:>10.3f} {m['p95_ms']:>10.3f} "
                    f"{m['throughput_mib_s']:>8.1f} {m['peak_py_kib']:>9.1f} {m['rss_delta_kib']:>10.1f}"
                )
            fpath.unlink(missing_ok=True)

        if args.json_out:
            Path(args.json_out).write_text(json.dumps(results, indent=2) + "\n", encoding="utf-8")
        print("ALL PARITY CHECKS PASSED (bytes, records, SHA-256 identical across all engines).")
    finally:
        shutil.rmtree(tmp_root, ignore_errors=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
