//! Multi-dimensional source & planner benchmark (BEFORE/AFTER lazy buffer comparison).
//!
//! Run:
//!   cargo test --release --test source_bench -- --ignored --nocapture
//!
//! Measures:
//! - File sizes: 1 MiB, 16 MiB, 64 MiB
//! - Record lengths: 64 B (short), 1 KiB (medium), 64 KiB (long)
//! - Delimiters: `\n` (1B), `\r\n` (2B)
//! - Backends: `mmap`, `windowed`, `pread` + `BufReader` full-file scan baseline
//! - Operations: `plan_partition_ranges` (N=8) and `plan_tail_ranges` (K=20)
//! - Metrics: p10 / p50 / p90 latency (us), throughput (GiB/s), `read_at` syscall count,
//!   bytes read, and peak heap bytes allocated per call (via test-only `CountingAllocator`).
//!
//! Note: Warm OS page cache measurements (local SSD/RAM). Cold-cache I/O is
//! dominated by storage latency rather than buffer allocation.

use std::alloc::{GlobalAlloc, Layout, System};
use std::fs::File;
use std::hint::black_box;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

use mmap_chunker_core::source::{
    plan_partition_boundaries, plan_partition_ranges, plan_tail_boundaries, plan_tail_ranges,
    ByteSource, PlannerOptions, PreadSource, SourceMode, DEFAULT_SCAN_BUFFER_BYTES,
};

// ── Test-only allocation tracker ──────────────────────────────────────────

struct CountingAllocator;

static ALLOC_CURRENT: AtomicUsize = AtomicUsize::new(0);
static ALLOC_PEAK: AtomicUsize = AtomicUsize::new(0);
static ALLOC_TOTAL_BYTES: AtomicU64 = AtomicU64::new(0);

impl CountingAllocator {
    fn reset() {
        let cur = ALLOC_CURRENT.load(Ordering::SeqCst);
        ALLOC_PEAK.store(cur, Ordering::SeqCst);
        ALLOC_TOTAL_BYTES.store(0, Ordering::SeqCst);
    }

    fn peak_delta_since_reset(base: usize) -> usize {
        ALLOC_PEAK.load(Ordering::SeqCst).saturating_sub(base)
    }

    fn current() -> usize {
        ALLOC_CURRENT.load(Ordering::SeqCst)
    }
}

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            let new = ALLOC_CURRENT.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            ALLOC_TOTAL_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
            ALLOC_PEAK.fetch_max(new, Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        ALLOC_CURRENT.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() {
            if new_size >= layout.size() {
                let diff = new_size - layout.size();
                let new = ALLOC_CURRENT.fetch_add(diff, Ordering::Relaxed) + diff;
                ALLOC_TOTAL_BYTES.fetch_add(diff as u64, Ordering::Relaxed);
                ALLOC_PEAK.fetch_max(new, Ordering::Relaxed);
            } else {
                let diff = layout.size() - new_size;
                ALLOC_CURRENT.fetch_sub(diff, Ordering::Relaxed);
            }
        }
        new_ptr
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

// ── Counting ByteSource wrapper for syscall/byte telemetry ────────────────

struct TelemetrySource<S> {
    inner: S,
    read_calls: AtomicU64,
    bytes_read: AtomicU64,
}

impl<S: ByteSource> TelemetrySource<S> {
    fn new(inner: S) -> Self {
        Self {
            inner,
            read_calls: AtomicU64::new(0),
            bytes_read: AtomicU64::new(0),
        }
    }

    fn stats(&self) -> (u64, u64) {
        (
            self.read_calls.load(Ordering::Relaxed),
            self.bytes_read.load(Ordering::Relaxed),
        )
    }
}

impl<S: ByteSource> ByteSource for TelemetrySource<S> {
    fn len(&self) -> usize {
        self.inner.len()
    }

    fn read_at(&self, offset: usize, out: &mut [u8]) -> io::Result<usize> {
        self.read_calls.fetch_add(1, Ordering::Relaxed);
        let n = self.inner.read_at(offset, out)?;
        self.bytes_read.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }

    fn as_slice(&self) -> Option<&[u8]> {
        None
    }
}

// ── Reproducible BufReader full-file scan baseline ────────────────────────

fn bufreader_partition_lf(path: &Path, parts: usize) -> io::Result<Vec<(usize, usize)>> {
    let file = File::open(path)?;
    let file_len = file.metadata()?.len() as usize;
    if file_len == 0 || parts == 0 {
        return Ok(Vec::new());
    }
    if parts == 1 {
        return Ok(vec![(0, file_len)]);
    }
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut line_ends = Vec::new();
    let mut offset = 0usize;
    let mut buf = Vec::with_capacity(1024);
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        offset += n;
        line_ends.push(offset);
    }

    let n = parts.min(file_len);
    let mut boundaries = Vec::new();
    let mut last = 0usize;
    for i in 1..n {
        let target = ((file_len as u128) * (i as u128) / (n as u128)) as usize;
        if target <= last {
            continue;
        }
        // First line_end >= target
        let idx = line_ends.partition_point(|&e| e < target);
        let boundary = line_ends.get(idx).copied().unwrap_or(file_len);
        boundaries.push(boundary);
        last = boundary;
        if boundary == file_len {
            break;
        }
    }
    let mut ranges = Vec::new();
    let mut start = 0usize;
    for b in boundaries {
        if b > start {
            ranges.push((start, b));
            start = b;
        }
    }
    if start < file_len {
        ranges.push((start, file_len));
    }
    Ok(ranges)
}

// ── Fixture generation & stats ────────────────────────────────────────────

fn make_fixture(path: &Path, total_bytes: usize, record_bytes: usize, delim: &[u8]) {
    assert!(record_bytes > delim.len());
    let payload_len = record_bytes - delim.len();
    let mut record = vec![b'a'; record_bytes];
    record[payload_len..].copy_from_slice(delim);

    let actual_size = total_bytes + 17;
    let mut data = Vec::with_capacity(actual_size + record_bytes);
    while data.len() < actual_size {
        data.extend_from_slice(&record);
    }
    // +17 breaks power-of-two exact-target alignment so every partition target
    // lands mid-record and exercises the forward scan.
    data.truncate(actual_size);
    if data.len() >= delim.len() {
        let start = data.len() - delim.len();
        data[start..].copy_from_slice(delim);
    }
    std::fs::write(path, &data).unwrap();
}

fn percentile_us(samples_ns: &[u128], p: f64) -> f64 {
    let mut v = samples_ns.to_vec();
    v.sort_unstable();
    let idx = ((v.len() - 1) as f64 * p) as usize;
    v[idx] as f64 / 1_000.0
}

fn gib_per_sec(file_bytes: usize, p50_us: f64) -> f64 {
    if p50_us <= 0.0 {
        return 0.0;
    }
    (file_bytes as f64 / (p50_us * 1e-6)) / (1024.0 * 1024.0 * 1024.0)
}

fn run_samples<T>(reps: usize, mut f: impl FnMut() -> T) -> (Vec<u128>, usize, T) {
    // 2 warmups
    let _ = black_box(f());
    let _ = black_box(f());

    let mut times = Vec::with_capacity(reps);
    let mut max_peak_delta = 0usize;
    let mut last_out = None;

    for _ in 0..reps {
        let base = CountingAllocator::current();
        CountingAllocator::reset();
        let t0 = Instant::now();
        let out = f();
        let dt = t0.elapsed().as_nanos();
        let peak_delta = CountingAllocator::peak_delta_since_reset(base);
        max_peak_delta = max_peak_delta.max(peak_delta);
        times.push(dt);
        last_out = Some(out);
    }
    (times, max_peak_delta, last_out.unwrap())
}

#[test]
#[ignore = "manual multi-dimensional source benchmark"]
#[allow(clippy::assertions_on_constants)]
fn source_multidim_bench() {
    assert!(!cfg!(debug_assertions), "must run with --release");

    const MIB: usize = 1024 * 1024;
    let root = PathBuf::from("target")
        .join("source-bench-fixtures")
        .join(format!("pid_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();

    let file_sizes: &[(usize, &str)] = &[(MIB, "1MiB"), (16 * MIB, "16MiB"), (64 * MIB, "64MiB")];
    let rec_sizes: &[(usize, &str)] = &[(64, "64B"), (1024, "1KiB"), (64 * 1024, "64KiB")];
    let delims: &[(&[u8], &str)] = &[(b"\n", "LF"), (b"\r\n", "CRLF")];
    let parts = 8usize;
    let reps = 11usize;

    println!("\n=== PART 1: plan_partition_ranges (N={parts}, reps={reps}, warm OS cache) ===");
    println!(
        "{:<6} {:<6} {:<5} {:<10} {:>9} {:>9} {:>9} {:>9} {:>7} {:>10} {:>10}",
        "size",
        "rec",
        "delim",
        "backend",
        "p10_us",
        "p50_us",
        "p90_us",
        "GiB/s",
        "reads",
        "bytes_rd",
        "peak_heap"
    );

    for &(fsize, flabel) in file_sizes {
        for &(rsize, rlabel) in rec_sizes {
            for &(delim, dlabel) in delims {
                let path = root.join(format!("{flabel}_{rlabel}_{dlabel}.dat"));
                make_fixture(&path, fsize, rsize, delim);

                // Reference via mmap
                let mmap_opts = PlannerOptions::new(SourceMode::Mmap);
                let (mmap_t, mmap_heap, mmap_res) = run_samples(reps, || {
                    unsafe { plan_partition_ranges(&path, parts, delim, &mmap_opts) }.unwrap()
                });
                let p50 = percentile_us(&mmap_t, 0.50);
                println!(
                    "{:<6} {:<6} {:<5} {:<10} {:>9.1} {:>9.1} {:>9.1} {:>9.2} {:>7} {:>10} {:>10}",
                    flabel,
                    rlabel,
                    dlabel,
                    "mmap",
                    percentile_us(&mmap_t, 0.10),
                    p50,
                    percentile_us(&mmap_t, 0.90),
                    gib_per_sec(fsize, p50),
                    "-",
                    "-",
                    mmap_heap
                );

                // Windowed
                let win_opts = PlannerOptions::new(SourceMode::Windowed);
                let (win_t, win_heap, win_res) = run_samples(reps, || {
                    unsafe { plan_partition_ranges(&path, parts, delim, &win_opts) }.unwrap()
                });
                assert_eq!(win_res, mmap_res, "windowed parity failed");
                let p50 = percentile_us(&win_t, 0.50);
                println!(
                    "{:<6} {:<6} {:<5} {:<10} {:>9.1} {:>9.1} {:>9.1} {:>9.2} {:>7} {:>10} {:>10}",
                    flabel,
                    rlabel,
                    dlabel,
                    "windowed",
                    percentile_us(&win_t, 0.10),
                    p50,
                    percentile_us(&win_t, 0.90),
                    gib_per_sec(fsize, p50),
                    "-",
                    "-",
                    win_heap
                );

                // Pread
                let pread_opts = PlannerOptions::new(SourceMode::Pread);
                let (pread_t, pread_heap, pread_res) = run_samples(reps, || {
                    unsafe { plan_partition_ranges(&path, parts, delim, &pread_opts) }.unwrap()
                });
                assert_eq!(pread_res, mmap_res, "pread parity failed");

                // Telemetry for pread read_at calls & bytes read
                let tel = TelemetrySource::new(PreadSource::open_path(&path).unwrap());
                let tel_res =
                    plan_partition_boundaries(&tel, parts, delim, DEFAULT_SCAN_BUFFER_BYTES)
                        .unwrap();
                assert_eq!(tel_res, mmap_res);
                let (reads, bytes_rd) = tel.stats();

                let p50 = percentile_us(&pread_t, 0.50);
                println!(
                    "{:<6} {:<6} {:<5} {:<10} {:>9.1} {:>9.1} {:>9.1} {:>9.2} {:>7} {:>10} {:>10}",
                    flabel,
                    rlabel,
                    dlabel,
                    "pread",
                    percentile_us(&pread_t, 0.10),
                    p50,
                    percentile_us(&pread_t, 0.90),
                    gib_per_sec(fsize, p50),
                    reads,
                    bytes_rd,
                    pread_heap
                );

                // BufReader baseline on LF 16MiB/64B & 16MiB/64KiB & 64MiB/1KiB
                if delim == b"\n"
                    && ((fsize == 16 * MIB && (rsize == 64 || rsize == 64 * 1024))
                        || (fsize == 64 * MIB && rsize == 1024))
                {
                    let (br_t, br_heap, br_res) =
                        run_samples(5, || bufreader_partition_lf(&path, parts).unwrap());
                    assert_eq!(br_res, mmap_res, "bufreader parity failed");
                    let p50 = percentile_us(&br_t, 0.50);
                    println!(
                        "{:<6} {:<6} {:<5} {:<10} {:>9.1} {:>9.1} {:>9.1} {:>9.2} {:>7} {:>10} {:>10}",
                        flabel,
                        rlabel,
                        dlabel,
                        "bufreader",
                        percentile_us(&br_t, 0.10),
                        p50,
                        percentile_us(&br_t, 0.90),
                        gib_per_sec(fsize, p50),
                        "-",
                        fsize,
                        br_heap
                    );
                }

                let _ = std::fs::remove_file(&path);
            }
        }
    }

    println!("\n=== PART 2: plan_tail_ranges (K=20, reps={reps}, warm OS cache) ===");
    println!(
        "{:<6} {:<6} {:<5} {:<10} {:>9} {:>9} {:>9} {:>7} {:>10} {:>10}",
        "size",
        "rec",
        "delim",
        "backend",
        "p10_us",
        "p50_us",
        "p90_us",
        "reads",
        "bytes_rd",
        "peak_heap"
    );

    for &(fsize, flabel) in &[(16 * MIB, "16MiB"), (64 * MIB, "64MiB")] {
        for &(rsize, rlabel) in rec_sizes {
            for &(delim, dlabel) in delims {
                let path = root.join(format!("tail_{flabel}_{rlabel}_{dlabel}.dat"));
                make_fixture(&path, fsize, rsize, delim);

                let mmap_opts = PlannerOptions::new(SourceMode::Mmap);
                let (mmap_t, mmap_heap, mmap_res) = run_samples(reps, || {
                    unsafe { plan_tail_ranges(&path, Some(20), None, delim, &mmap_opts) }.unwrap()
                });
                println!(
                    "{:<6} {:<6} {:<5} {:<10} {:>9.1} {:>9.1} {:>9.1} {:>7} {:>10} {:>10}",
                    flabel,
                    rlabel,
                    dlabel,
                    "mmap",
                    percentile_us(&mmap_t, 0.10),
                    percentile_us(&mmap_t, 0.50),
                    percentile_us(&mmap_t, 0.90),
                    "-",
                    "-",
                    mmap_heap
                );

                let pread_opts = PlannerOptions::new(SourceMode::Pread);
                let (pread_t, pread_heap, pread_res) = run_samples(reps, || {
                    unsafe { plan_tail_ranges(&path, Some(20), None, delim, &pread_opts) }.unwrap()
                });
                assert_eq!(pread_res, mmap_res, "tail pread parity failed");

                let tel = TelemetrySource::new(PreadSource::open_path(&path).unwrap());
                let tel_res =
                    plan_tail_boundaries(&tel, Some(20), None, delim, DEFAULT_SCAN_BUFFER_BYTES)
                        .unwrap();
                assert_eq!(tel_res, mmap_res);
                let (reads, bytes_rd) = tel.stats();

                println!(
                    "{:<6} {:<6} {:<5} {:<10} {:>9.1} {:>9.1} {:>9.1} {:>7} {:>10} {:>10}",
                    flabel,
                    rlabel,
                    dlabel,
                    "pread",
                    percentile_us(&pread_t, 0.10),
                    percentile_us(&pread_t, 0.50),
                    percentile_us(&pread_t, 0.90),
                    reads,
                    bytes_rd,
                    pread_heap
                );

                let _ = std::fs::remove_file(&path);
            }
        }
    }

    let _ = std::fs::remove_dir_all(&root);
}
