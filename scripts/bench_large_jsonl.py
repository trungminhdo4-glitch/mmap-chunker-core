#!/usr/bin/env python3
"""Reproducible offline large-JSONL benchmark for mmap-chunker-core (0 external deps).

Generates realistic synthetic agent-ledger / event-log JSONL files (default: 20 MiB and
100 MiB) inside a temporary directory that is always cleaned up on exit, and benchmarks:

  1. Full record-aligned partitioning (`partition --parts 8`):
     - mmap-chunker (mmap, windowed, pread)
     - Python stdlib linear chunker baseline
     - Node.js stdlib linear chunker baseline (if `node` is on PATH)

  2. Bounded reverse tail slicing (`tail --records 50 --max-bytes 65536`):
     - mmap-chunker (pread, mmap, pread --summary)
     - Python stdlib full-scan tail baseline
     - Node.js stdlib full-scan tail baseline (if `node` is on PATH)
     - Node.js bounded reverse pread tail baseline (mirrors tool-efficiency)

For every run, measures wall-clock latency, throughput (MiB/s over logical file size),
OS peak RSS (PeakWorkingSetSize on Windows), OS ReadTransferCount (bytes read via read
syscalls on Windows), and asserts 100% byte/record parity across all engines.
"""

from __future__ import annotations

import argparse
import ctypes
import hashlib
import json
import os
import platform
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any


REPO_ROOT = Path(__file__).resolve().parent.parent


def default_binary() -> Path:
    exe = "mmap-chunker.exe" if os.name == "nt" else "mmap-chunker"
    return REPO_ROOT / "target" / "release" / exe


class _ProcessMemoryCounters(ctypes.Structure):
    _fields_ = [
        ("cb", ctypes.c_uint32),
        ("PageFaultCount", ctypes.c_uint32),
        ("PeakWorkingSetSize", ctypes.c_size_t),
        ("WorkingSetSize", ctypes.c_size_t),
        ("QuotaPeakPagedPoolUsage", ctypes.c_size_t),
        ("QuotaPagedPoolUsage", ctypes.c_size_t),
        ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t),
        ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
        ("PagefileUsage", ctypes.c_size_t),
        ("PeakPagefileUsage", ctypes.c_size_t),
    ]


class _IoCounters(ctypes.Structure):
    _fields_ = [
        ("ReadOperationCount", ctypes.c_uint64),
        ("WriteOperationCount", ctypes.c_uint64),
        ("OtherOperationCount", ctypes.c_uint64),
        ("ReadTransferCount", ctypes.c_uint64),
        ("WriteTransferCount", ctypes.c_uint64),
        ("OtherTransferCount", ctypes.c_uint64),
    ]


def run_measured(cmd: list[str]) -> dict[str, Any]:
    """Run subprocess and collect wall time, Peak RSS, and OS read transfer bytes."""
    t0 = time.perf_counter()
    proc = subprocess.Popen(
        cmd,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    stdout, stderr = proc.communicate()
    elapsed_ms = (time.perf_counter() - t0) * 1000.0

    peak_rss_bytes: int | None = None
    read_transfer_bytes: int | None = None
    if os.name == "nt":
        pmc = _ProcessMemoryCounters()
        pmc.cb = ctypes.sizeof(pmc)
        if ctypes.windll.psapi.GetProcessMemoryInfo(
            int(proc._handle), ctypes.byref(pmc), pmc.cb
        ):
            peak_rss_bytes = int(pmc.PeakWorkingSetSize)
        io_c = _IoCounters()
        if ctypes.windll.kernel32.GetProcessIoCounters(
            int(proc._handle), ctypes.byref(io_c)
        ):
            read_transfer_bytes = int(io_c.ReadTransferCount)

    if proc.returncode != 0:
        raise RuntimeError(
            f"Command failed (rc={proc.returncode}): {' '.join(cmd)}\n"
            f"stderr: {stderr.decode('utf-8', errors='replace')}"
        )

    return {
        "stdout": stdout.decode("utf-8"),
        "elapsed_ms": elapsed_ms,
        "peak_rss_bytes": peak_rss_bytes,
        "read_transfer_bytes": read_transfer_bytes,
    }


def generate_synthetic_jsonl(path: Path, target_mib: int) -> dict[str, Any]:
    """Generate a realistic deterministic agent-ledger JSONL file >= target_mib."""
    target_bytes = target_mib * 1024 * 1024
    agents = ("planner", "coder", "verifier", "researcher", "perf-eng")
    tools = (
        "run_command",
        "read_file",
        "edit_file",
        "grep_search",
        "cargo_test",
        "git_diff",
    )
    statuses = ("ok", "ok", "ok", "ok", "warn", "retry")

    buf: list[bytes] = []
    buf_bytes = 0
    total_bytes = 0
    total_records = 0
    flush_threshold = 4 * 1024 * 1024

    with path.open("wb") as f:
        while total_bytes < target_bytes:
            i = total_records
            agent = agents[i % len(agents)]
            tool = tools[(i * 7) % len(tools)]
            status = statuses[(i * 13) % len(statuses)]
            pad_len = 64 + ((i * 53) % 280)
            payload = ("x" * pad_len) + (f"-run-{i:07d}")
            # Include occasional UTF-8 multibyte text to exercise UTF-8 boundary safety
            note = "ok-✓-μs" if (i % 19 == 0) else "ok"
            line = (
                f'{{"seq":{i},"ts":"2026-12-07T10:{(i // 3600) % 24:02d}:'
                f'{(i // 60) % 60:02d}.{i % 1000:03d}Z","session":"sess-{i // 250:04d}",'
                f'"agent":"{agent}","tool":"{tool}","status":"{status}",'
                f'"duration_ms":{(i * 17) % 1200},"bytes_in":{(i * 31) % 8192},'
                f'"note":"{note}","detail":"{payload}"}}\n'
            ).encode("utf-8")
            buf.append(line)
            buf_bytes += len(line)
            total_bytes += len(line)
            total_records += 1
            if buf_bytes >= flush_threshold:
                f.write(b"".join(buf))
                buf.clear()
                buf_bytes = 0
        if buf:
            f.write(b"".join(buf))

    return {
        "path": str(path),
        "bytes": total_bytes,
        "mib": total_bytes / (1024 * 1024),
        "records": total_records,
    }


PYTHON_PARTITION_SCRIPT = r"""
import os, sys

path = sys.argv[1]
parts = int(sys.argv[2])
size = os.path.getsize(path)
if size == 0:
    sys.exit(0)

# Exact same record-aligned partition semantics as mmap-chunker partition:
# For each ideal split point floor(k * size / parts) (k = 1..parts-1),
# advance to the next '\n' (0x0A) byte (inclusive) so every range ends on a record boundary.
with open(path, "rb") as f:
    data = f.read()

ranges = []
start = 0
for k in range(1, parts):
    if start >= size:
        break
    target = (k * size) // parts
    if target <= start:
        continue
    nl = data.find(b"\n", target)
    end = size if nl == -1 else nl + 1
    if end > start:
        ranges.append((start, end))
        start = end
if start < size:
    ranges.append((start, size))

out = sys.stdout.write
for idx, (s, e) in enumerate(ranges):
    out(f"{idx}\t{s}\t{e}\t{e - s}\n")
"""


NODE_PARTITION_SCRIPT = r"""
const fs = require('node:fs');
const filePath = process.argv[2];
const parts = Number(process.argv[3]);
const data = fs.readFileSync(filePath);
const size = data.length;
if (size === 0) process.exit(0);

const ranges = [];
let start = 0;
for (let k = 1; k < parts; k++) {
  if (start >= size) break;
  const target = Math.floor((k * size) / parts);
  if (target <= start) continue;
  const nl = data.indexOf(0x0a, target);
  const end = nl === -1 ? size : nl + 1;
  if (end > start) {
    ranges.push([start, end]);
    start = end;
  }
}
if (start < size) ranges.push([start, size]);
let out = '';
for (let i = 0; i < ranges.length; i++) {
  const [s, e] = ranges[i];
  out += `${i}\t${s}\t${e}\t${e - s}\n`;
}
process.stdout.write(out);
"""


PYTHON_TAIL_FULLSCAN_SCRIPT = r"""
import collections, sys

path = sys.argv[1]
max_records = int(sys.argv[2])
max_bytes = int(sys.argv[3])

# Standard naive Python JSONL tail reader: reads all lines sequentially into a bounded deque,
# then applies the byte budget from the tail.
recent = collections.deque(maxlen=max_records)
offset = 0
with open(path, "rb") as f:
    for line in f:
        n = len(line)
        recent.append((offset, offset + n))
        offset += n

selected = []
used = 0
for s, e in reversed(recent):
    length = e - s
    if used + length > max_bytes:
        break
    selected.append((s, e))
    used += length
selected.reverse()

out = sys.stdout.write
for idx, (s, e) in enumerate(selected):
    out(f"{idx}\t{s}\t{e}\t{e - s}\n")
"""


NODE_TAIL_FULLSCAN_SCRIPT = r"""
const fs = require('node:fs');
const filePath = process.argv[2];
const maxRecords = Number(process.argv[3]);
const maxBytes = Number(process.argv[4]);

const data = fs.readFileSync(filePath);
const size = data.length;
const ranges = [];
let pos = 0;
while (pos < size) {
  const nl = data.indexOf(0x0a, pos);
  const end = nl === -1 ? size : nl + 1;
  ranges.push([pos, end]);
  pos = end;
}
const selected = [];
let used = 0;
for (let i = ranges.length - 1; i >= 0 && selected.length < maxRecords; i--) {
  const [s, e] = ranges[i];
  const len = e - s;
  if (used + len > maxBytes) break;
  selected.push([s, e]);
  used += len;
}
selected.reverse();
let out = '';
for (let i = 0; i < selected.length; i++) {
  const [s, e] = selected[i];
  out += `${i}\t${s}\t${e}\t${e - s}\n`;
}
process.stdout.write(out);
"""


NODE_TAIL_PREAD_SCRIPT = r"""
const fs = require('node:fs');
const filePath = process.argv[2];
const maxRecords = Number(process.argv[3]);
const maxBytes = Number(process.argv[4]);

const fd = fs.openSync(filePath, 'r');
try {
  const fileBytes = fs.fstatSync(fd).size;
  const readSlice = (offset, length) => {
    const buf = Buffer.allocUnsafe(length);
    let filled = 0;
    while (filled < length) {
      const n = fs.readSync(fd, buf, filled, length - filled, offset + filled);
      if (n === 0) break;
      filled += n;
    }
    return buf.subarray(0, filled);
  };

  const revRanges = [];
  let recordEnd = fileBytes;
  let usedBytes = 0;
  let stepProbe = 4096;

  while (recordEnd > 0) {
    if (revRanges.length >= maxRecords) break;
    const remBytes = maxBytes - usedBytes;
    if (remBytes <= 0) break;
    const minStart = Math.max(0, recordEnd - remBytes);
    let searchLimit = recordEnd;
    if (recordEnd === fileBytes) {
      const lastByte = readSlice(recordEnd - 1, 1);
      if (lastByte.length === 1 && lastByte[0] === 0x0a) searchLimit = recordEnd - 1;
    } else {
      searchLimit = recordEnd - 1;
    }
    if (searchLimit < minStart) break;
    const floor = Math.max(0, minStart - 1);
    let windowEnd = searchLimit;
    let foundPos = -1;
    while (windowEnd > floor) {
      const want = Math.min(stepProbe, windowEnd - floor);
      const windowStart = windowEnd - want;
      const chunk = readSlice(windowStart, want);
      const rel = chunk.lastIndexOf(0x0a);
      if (rel !== -1) {
        foundPos = windowStart + rel;
        break;
      }
      if (windowStart === floor) break;
      windowEnd = windowStart;
      stepProbe = Math.min(stepProbe * 2, 1024 * 1024);
    }
    let recStart;
    if (foundPos !== -1) recStart = foundPos + 1;
    else if (minStart === 0) recStart = 0;
    else break;
    const recLen = recordEnd - recStart;
    if (recLen > remBytes) break;
    revRanges.push([recStart, recordEnd]);
    usedBytes += recLen;
    recordEnd = recStart;
  }
  revRanges.reverse();
  let out = '';
  for (let i = 0; i < revRanges.length; i++) {
    const [s, e] = revRanges[i];
    out += `${i}\t${s}\t${e}\t${e - s}\n`;
  }
  process.stdout.write(out);
} finally {
  fs.closeSync(fd);
}
"""


def parse_tsv_ranges(stdout: str) -> list[tuple[int, int, int, int]]:
    rows = []
    for line in stdout.strip().splitlines():
        if not line.strip():
            continue
        parts = line.split("\t")
        rows.append(tuple(int(x) for x in parts))
    return rows


def sha256_window(path: Path, start: int, end: int) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        f.seek(start)
        rem = end - start
        while rem > 0:
            chunk = f.read(min(65536, rem))
            if not chunk:
                break
            h.update(chunk)
            rem -= len(chunk)
    return h.hexdigest()[:16]


def benchmark_case(
    name: str,
    cmd: list[str],
    file_mib: float,
    runs: int,
    warmup: int = 1,
) -> dict[str, Any]:
    last_out = ""
    for _ in range(warmup):
        res = run_measured(cmd)
        last_out = res["stdout"]

    times_ms: list[float] = []
    rss_list: list[int] = []
    io_list: list[int] = []
    for _ in range(runs):
        res = run_measured(cmd)
        last_out = res["stdout"]
        times_ms.append(res["elapsed_ms"])
        if res["peak_rss_bytes"] is not None:
            rss_list.append(res["peak_rss_bytes"])
        if res["read_transfer_bytes"] is not None:
            io_list.append(res["read_transfer_bytes"])

    med_ms = statistics.median(times_ms)
    min_ms = min(times_ms)
    throughput_mib_s = file_mib / (med_ms / 1000.0) if med_ms > 0 else 0.0
    return {
        "engine": name,
        "median_ms": round(med_ms, 2),
        "min_ms": round(min_ms, 2),
        "throughput_mib_s": round(throughput_mib_s, 1),
        "peak_rss_mib": round(statistics.median(rss_list) / (1024 * 1024), 2)
        if rss_list
        else None,
        "read_kib": round(statistics.median(io_list) / 1024.0, 1)
        if io_list
        else None,
        "stdout": last_out,
    }


def format_markdown(report: dict[str, Any]) -> str:
    lines: list[str] = []
    env = report["environment"]
    lines.append("# Large JSONL Benchmark Report — `mmap-chunker-core`")
    lines.append("")
    lines.append(
        f"- **Date**: {report['timestamp']} | **OS**: {env['platform']} | "
        f"**CPU**: {env['cpu_count']} logical cores"
    )
    lines.append(
        f"- **Binary**: `{env['binary_version']}` (`--release`) | "
        f"**Python**: `{env['python_version']}` | **Node**: `{env['node_version']}`"
    )
    lines.append(
        f"- **Methodology**: Synthetic deterministic agent-ledger JSONL generated in a "
        f"temporary directory (cleaned up after run); {report['runs']} timed runs after "
        f"1 warmup run per engine; median latency, logical-file throughput, OS Peak RSS "
        f"(`PeakWorkingSetSize`), and OS `ReadTransferCount` (note: `mmap` faults pages "
        f"via VM rather than `ReadFile`, so its `ReadTransferCount` is ~0 KiB while "
        f"`pread` reports the bytes it requested). ReadTransferCount counts bytes requested "
        f"from the OS, served from the page cache or disk alike; it is NOT physical disk I/O. "
        f"All wall times are whole-process times including runtime startup "
        f"(see scripts/bench_jsonl_verify.py and BENCHMARK_VERIFY_2026-12-07.md for "
        f"startup floors, physical disk bytes and cold/warm cache)."
    )
    lines.append("")

    for ds in report["datasets"]:
        lines.append(
            f"## Dataset: {ds['target_mib']} MiB Synthetic Agent-Ledger JSONL "
            f"({ds['bytes']:,} bytes, {ds['records']:,} records)"
        )
        lines.append("")
        lines.append(
            f"### Workload A — Full Record-Aligned Partitioning (`--parts {report['parts']}`)"
        )
        lines.append("")
        lines.append(
            "| Engine | Median (ms) | Min (ms) | Throughput (MiB/s) | Peak RSS (MiB) | Requested via ReadFile (KiB) | Parity |"
        )
        lines.append("|---|---:|---:|---:|---:|---:|---|")
        for row in ds["partition"]:
            rss = f"{row['peak_rss_mib']:.2f}" if row["peak_rss_mib"] is not None else "n/a"
            io_kib = f"{row['read_kib']:.1f}" if row["read_kib"] is not None else "n/a"
            lines.append(
                f"| `{row['engine']}` | {row['median_ms']:.2f} | {row['min_ms']:.2f} | "
                f"{row['throughput_mib_s']:.1f} | {rss} | {io_kib} | {row['parity']} |"
            )
        lines.append("")
        lines.append(
            f"### Workload B — Bounded Reverse Tail Slicing "
            f"(`--records {report['tail_records']} --max-bytes {report['tail_max_bytes']}`)"
        )
        lines.append("")
        lines.append(
            f"- Tail window: `{ds['tail_summary']['records']}` complete records, "
            f"`{ds['tail_summary']['window_bytes']:,}` bytes "
            f"(`[{ds['tail_summary']['start']}, {ds['tail_summary']['end']})`, "
            f"SHA-256 prefix `{ds['tail_summary']['sha256_16']}`)."
        )
        lines.append("")
        lines.append(
            "| Engine | Median (ms) | Min (ms) | File size / median (MiB/s, not a scan rate) | Peak RSS (MiB) | Requested via ReadFile (KiB) | Parity |"
        )
        lines.append("|---|---:|---:|---:|---:|---:|---|")
        for row in ds["tail"]:
            rss = f"{row['peak_rss_mib']:.2f}" if row["peak_rss_mib"] is not None else "n/a"
            io_kib = f"{row['read_kib']:.1f}" if row["read_kib"] is not None else "n/a"
            lines.append(
                f"| `{row['engine']}` | {row['median_ms']:.2f} | {row['min_ms']:.2f} | "
                f"{row['throughput_mib_s']:.1f} | {rss} | {io_kib} | {row['parity']} |"
            )
        lines.append("")

    return "\n".join(lines)


def main() -> int:
    parser = argparse.ArgumentParser(description="Benchmark mmap-chunker-core on large JSONL files.")
    parser.add_argument("--binary", type=Path, default=default_binary())
    parser.add_argument("--sizes-mib", default="20,100")
    parser.add_argument("--parts", type=int, default=8)
    parser.add_argument("--tail-records", type=int, default=50)
    parser.add_argument("--tail-max-bytes", type=int, default=65536)
    parser.add_argument("--runs", type=int, default=10)
    parser.add_argument("--json-out", type=Path, default=None)
    parser.add_argument("--markdown-out", type=Path, default=None)
    args = parser.parse_args()

    binary = args.binary.resolve()
    if not binary.is_file():
        raise SystemExit(f"Release binary not found at {binary}. Run `cargo build --release` first.")

    ver_out = subprocess.check_output([str(binary), "--version"], text=True).strip()
    node_bin = shutil.which("node")
    node_ver = (
        subprocess.check_output([node_bin, "--version"], text=True).strip()
        if node_bin
        else "unavailable"
    )
    sizes = [int(s.strip()) for s in args.sizes_mib.split(",") if s.strip()]

    report: dict[str, Any] = {
        "timestamp": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "runs": args.runs,
        "parts": args.parts,
        "tail_records": args.tail_records,
        "tail_max_bytes": args.tail_max_bytes,
        "environment": {
            "platform": platform.platform(),
            "cpu_count": os.cpu_count(),
            "binary_version": ver_out,
            "python_version": platform.python_version(),
            "node_version": node_ver,
        },
        "datasets": [],
    }

    with tempfile.TemporaryDirectory(prefix="mmap-chunker-bench-") as tmp:
        tmp_dir = Path(tmp)
        py_part = tmp_dir / "py_part.py"
        py_tail = tmp_dir / "py_tail.py"
        py_part.write_text(PYTHON_PARTITION_SCRIPT, encoding="utf-8")
        py_tail.write_text(PYTHON_TAIL_FULLSCAN_SCRIPT, encoding="utf-8")

        node_part = tmp_dir / "node_part.cjs"
        node_tail_full = tmp_dir / "node_tail_full.cjs"
        node_tail_pread = tmp_dir / "node_tail_pread.cjs"
        if node_bin:
            node_part.write_text(NODE_PARTITION_SCRIPT, encoding="utf-8")
            node_tail_full.write_text(NODE_TAIL_FULLSCAN_SCRIPT, encoding="utf-8")
            node_tail_pread.write_text(NODE_TAIL_PREAD_SCRIPT, encoding="utf-8")

        for size_mib in sizes:
            data_path = tmp_dir / f"agent-ledger-{size_mib}mib.jsonl"
            meta = generate_synthetic_jsonl(data_path, size_mib)
            file_mib = meta["mib"]

            # --- Workload A: Full Partitioning ---
            part_cases: list[tuple[str, list[str]]] = [
                (
                    "mmap-chunker partition (mmap)",
                    [str(binary), "partition", str(data_path), "--parts", str(args.parts), "--source", "mmap"],
                ),
                (
                    "mmap-chunker partition (windowed)",
                    [str(binary), "partition", str(data_path), "--parts", str(args.parts), "--source", "windowed"],
                ),
                (
                    "mmap-chunker partition (pread)",
                    [str(binary), "partition", str(data_path), "--parts", str(args.parts), "--source", "pread"],
                ),
                (
                    "python3 linear partition",
                    [sys.executable, str(py_part), str(data_path), str(args.parts)],
                ),
            ]
            if node_bin:
                part_cases.append(
                    (
                        "node linear partition",
                        [node_bin, str(node_part), str(data_path), str(args.parts)],
                    )
                )

            part_results = []
            ref_part_rows = None
            for name, cmd in part_cases:
                res = benchmark_case(name, cmd, file_mib, args.runs)
                rows = parse_tsv_ranges(res.pop("stdout"))
                if ref_part_rows is None:
                    ref_part_rows = rows
                    assert sum(r[3] for r in rows) == meta["bytes"], "partition bytes != file size"
                    parity = f"EXACT ({len(rows)} parts)"
                else:
                    assert rows == ref_part_rows, f"Partition parity mismatch for {name}: {rows} != {ref_part_rows}"
                    parity = f"EXACT ({len(rows)} parts)"
                res["parity"] = parity
                part_results.append(res)

            # --- Workload B: Bounded Reverse Tail Slicing ---
            tail_cases: list[tuple[str, list[str], bool]] = [
                (
                    "mmap-chunker tail (pread)",
                    [
                        str(binary),
                        "tail",
                        str(data_path),
                        "--records",
                        str(args.tail_records),
                        "--max-bytes",
                        str(args.tail_max_bytes),
                        "--source",
                        "pread",
                    ],
                    False,
                ),
                (
                    "mmap-chunker tail (mmap)",
                    [
                        str(binary),
                        "tail",
                        str(data_path),
                        "--records",
                        str(args.tail_records),
                        "--max-bytes",
                        str(args.tail_max_bytes),
                        "--source",
                        "mmap",
                    ],
                    False,
                ),
                (
                    "mmap-chunker tail (pread --summary)",
                    [
                        str(binary),
                        "tail",
                        str(data_path),
                        "--records",
                        str(args.tail_records),
                        "--max-bytes",
                        str(args.tail_max_bytes),
                        "--source",
                        "pread",
                        "--summary",
                    ],
                    True,
                ),
                (
                    "python3 full-scan tail",
                    [
                        sys.executable,
                        str(py_tail),
                        str(data_path),
                        str(args.tail_records),
                        str(args.tail_max_bytes),
                    ],
                    False,
                ),
            ]
            if node_bin:
                tail_cases.append(
                    (
                        "node full-scan tail",
                        [
                            node_bin,
                            str(node_tail_full),
                            str(data_path),
                            str(args.tail_records),
                            str(args.tail_max_bytes),
                        ],
                        False,
                    )
                )
                tail_cases.append(
                    (
                        "node bounded pread tail (tool-efficiency)",
                        [
                            node_bin,
                            str(node_tail_pread),
                            str(data_path),
                            str(args.tail_records),
                            str(args.tail_max_bytes),
                        ],
                        False,
                    )
                )

            tail_results = []
            ref_tail_rows = None
            ref_summary = None
            for name, cmd, is_summary in tail_cases:
                res = benchmark_case(name, cmd, file_mib, args.runs)
                rows = parse_tsv_ranges(res.pop("stdout"))
                if is_summary:
                    assert len(rows) == 1, f"expected 1 summary row, got {rows}"
                    _, s, e, length, recs = rows[0]
                    assert (s, e, length, recs) == (
                        ref_summary["start"],
                        ref_summary["end"],
                        ref_summary["window_bytes"],
                        ref_summary["records"],
                    ), f"Summary parity mismatch: {rows[0]} vs {ref_summary}"
                    res["parity"] = f"EXACT (summary {recs} recs)"
                else:
                    if ref_tail_rows is None:
                        ref_tail_rows = rows
                        start = rows[0][1]
                        end = rows[-1][2]
                        ref_summary = {
                            "start": start,
                            "end": end,
                            "window_bytes": end - start,
                            "records": len(rows),
                            "sha256_16": sha256_window(data_path, start, end),
                        }
                        res["parity"] = f"EXACT ({len(rows)} recs)"
                    else:
                        assert rows == ref_tail_rows, f"Tail parity mismatch for {name}"
                        res["parity"] = f"EXACT ({len(rows)} recs)"
                tail_results.append(res)

            report["datasets"].append(
                {
                    "target_mib": size_mib,
                    "bytes": meta["bytes"],
                    "records": meta["records"],
                    "partition": part_results,
                    "tail_summary": ref_summary,
                    "tail": tail_results,
                }
            )

    md = format_markdown(report)
    print(md)
    if args.json_out:
        args.json_out.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    if args.markdown_out:
        args.markdown_out.write_text(md + "\n", encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
