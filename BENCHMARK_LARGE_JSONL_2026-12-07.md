# Large JSONL Benchmark Report — `mmap-chunker-core`

- **Date**: 2026-12-07T10:11:56Z | **OS**: Windows-11-10.0.26300-SP0 | **CPU**: 12 logical cores
- **Binary**: `mmap-chunker 0.4.0` (`--release`) | **Python**: `3.12.10` | **Node**: `v24.20.0`
- **Methodology**: Synthetic deterministic agent-ledger JSONL generated in a temporary directory (cleaned up after run); 3 timed runs after 1 warmup run per engine; median latency, logical-file throughput, OS Peak RSS (`PeakWorkingSetSize`), and OS `ReadTransferCount` (note: `mmap` faults pages via VM rather than `ReadFile`, so its `ReadTransferCount` is ~0 KiB while `pread` reports exact syscall bytes read).

> **Korrektur (2026-12-07, Nachmessung):** Siehe `BENCHMARK_VERIFY_2026-12-07.md`. Die Spalte „OS Read (KiB)“ zeigt *angeforderte* Bytes (`ReadTransferCount`), keine physische Platten-I/O; bei warmem Cache lesen alle Engines physisch ≈ 0 B. Alle ms-Werte sind Ende-zu-Ende-Prozesszeiten inkl. Laufzeitstart (native EXE ≈ 18–20 ms, Python ≈ 43 ms, Node ≈ 62–72 ms in der Nachmessung) — die 6,89 ms sind im Wesentlichen Prozessstart. „Eff. Scan Rate“ ist Dateigröße / Laufzeit und keine Scanrate (der Tail liest nur ~20 KiB). Abgeleitete Aussagen wie „5.126× weniger I/O“ und „7,1× schneller als Node-pread“ gelten nur als „weniger angeforderte Bytes“ bzw. „schneller pro Prozessaufruf, dominiert von Node-Startzeit“. Nur 3 Läufe, 1 Aufwärmlauf.

## Dataset: 20 MiB Synthetic Agent-Ledger JSONL (20,971,834 bytes, 53,127 records)

### Workload A — Full Record-Aligned Partitioning (`--parts 8`)

| Engine | Median (ms) | Min (ms) | Throughput (MiB/s) | Peak RSS (MiB) | OS Read (KiB) | Parity |
|---|---:|---:|---:|---:|---:|---|
| `mmap-chunker partition (mmap)` | 8.15 | 7.45 | 2454.3 | 4.89 | 0.0 | EXACT (8 parts) |
| `mmap-chunker partition (windowed)` | 7.45 | 6.95 | 2683.1 | 5.64 | 0.0 | EXACT (8 parts) |
| `mmap-chunker partition (pread)` | 9.89 | 6.82 | 2022.3 | 5.59 | 28.0 | EXACT (8 parts) |
| `python3 linear partition` | 30.23 | 29.11 | 661.7 | 30.24 | 20502.9 | EXACT (8 parts) |
| `node linear partition` | 51.73 | 50.52 | 386.7 | 78.52 | 20481.1 | EXACT (8 parts) |

### Workload B — Bounded Reverse Tail Slicing (`--records 50 --max-bytes 65536`)

- Tail window: `50` complete records, `19,975` bytes (`[20951859, 20971834)`, SHA-256 prefix `b6422f34b87efe37`).

| Engine | Median (ms) | Min (ms) | Eff. Scan Rate (MiB/s) | Peak RSS (MiB) | OS Read (KiB) | Parity |
|---|---:|---:|---:|---:|---:|---|
| `mmap-chunker tail (pread)` | 7.92 | 7.46 | 2523.9 | 5.59 | 20.0 | EXACT (50 recs) |
| `mmap-chunker tail (mmap)` | 7.15 | 7.12 | 2795.6 | 4.89 | 0.0 | EXACT (50 recs) |
| `mmap-chunker tail (pread --summary)` | 8.73 | 6.85 | 2290.4 | 5.59 | 20.0 | EXACT (summary 50 recs) |
| `python3 full-scan tail` | 51.75 | 50.97 | 386.5 | 10.70 | 20601.8 | EXACT (50 recs) |
| `node full-scan tail` | 60.87 | 60.86 | 328.6 | 85.97 | 20481.1 | EXACT (50 recs) |
| `node bounded pread tail (tool-efficiency)` | 47.90 | 46.81 | 417.5 | 58.85 | 202.2 | EXACT (50 recs) |

## Dataset: 100 MiB Synthetic Agent-Ledger JSONL (104,857,795 bytes, 265,100 records)

### Workload A — Full Record-Aligned Partitioning (`--parts 8`)

| Engine | Median (ms) | Min (ms) | Throughput (MiB/s) | Peak RSS (MiB) | OS Read (KiB) | Parity |
|---|---:|---:|---:|---:|---:|---|
| `mmap-chunker partition (mmap)` | 9.58 | 7.15 | 10442.7 | 4.89 | 0.0 | EXACT (8 parts) |
| `mmap-chunker partition (windowed)` | 7.95 | 7.85 | 12575.5 | 5.64 | 0.0 | EXACT (8 parts) |
| `mmap-chunker partition (pread)` | 8.21 | 7.47 | 12184.1 | 5.59 | 28.0 | EXACT (8 parts) |
| `python3 linear partition` | 60.05 | 58.91 | 1665.3 | 110.24 | 102422.8 | EXACT (8 parts) |
| `node linear partition` | 82.66 | 82.33 | 1209.8 | 158.99 | 102400.9 | EXACT (8 parts) |

### Workload B — Bounded Reverse Tail Slicing (`--records 50 --max-bytes 65536`)

- Tail window: `50` complete records, `19,737` bytes (`[104838058, 104857795)`, SHA-256 prefix `fe8819077967d479`).

| Engine | Median (ms) | Min (ms) | Eff. Scan Rate (MiB/s) | Peak RSS (MiB) | OS Read (KiB) | Parity |
|---|---:|---:|---:|---:|---:|---|
| `mmap-chunker tail (pread)` | 6.89 | 6.82 | 14507.7 | 5.59 | 20.0 | EXACT (50 recs) |
| `mmap-chunker tail (mmap)` | 7.80 | 7.28 | 12823.5 | 4.90 | 0.0 | EXACT (50 recs) |
| `mmap-chunker tail (pread --summary)` | 8.50 | 7.37 | 11758.5 | 5.59 | 20.0 | EXACT (summary 50 recs) |
| `python3 full-scan tail` | 123.04 | 121.99 | 812.8 | 10.70 | 102521.7 | EXACT (50 recs) |
| `node full-scan tail` | 126.48 | 120.78 | 790.6 | 189.50 | 102401.0 | EXACT (50 recs) |
| `node bounded pread tail (tool-efficiency)` | 48.69 | 47.53 | 2054.0 | 58.96 | 202.2 | EXACT (50 recs) |

