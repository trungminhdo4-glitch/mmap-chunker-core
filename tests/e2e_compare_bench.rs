//! P64 Comparative End-to-End Rust Benchmark:
//! `mmap-chunker-core` (`mmap`, `windowed`, `pread`) vs `std::io::BufReader`.
//!
//! Run:
//!   cargo test --release --test e2e_compare_bench -- --ignored --nocapture
//!
//! Measures end-to-end execution:
//!   file open -> partition planning -> full chunk materialization -> downstream
//!   record count + FNV-1a 64-bit checksum over every emitted byte (preventing
//!   dead-code elimination and proving byte-for-byte parity).
//!
//! Synthetic files (10 MiB, 100 MiB, 250 MiB + edge cases) are created in a
//! temporary directory and removed on completion.

use std::alloc::{GlobalAlloc, Layout, System};
use std::fs::File;
use std::hint::black_box;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use mmap_chunker_core::source::{plan_partition_ranges, PlannerOptions, SourceMode};

const MIB: usize = 1024 * 1024;
const READ_BUF: usize = 256 * 1024;

// ── Test-only allocation tracker ──────────────────────────────────────────

struct CountingAllocator;

static ALLOC_CURRENT: AtomicUsize = AtomicUsize::new(0);
static ALLOC_PEAK: AtomicUsize = AtomicUsize::new(0);

impl CountingAllocator {
    fn reset() {
        let cur = ALLOC_CURRENT.load(Ordering::SeqCst);
        ALLOC_PEAK.store(cur, Ordering::SeqCst);
    }

    fn peak_delta(base: usize) -> usize {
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
                ALLOC_PEAK.fetch_max(new, Ordering::Relaxed);
            } else {
                ALLOC_CURRENT.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
            }
        }
        new_ptr
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

// ── Downstream consumer (FNV-1a 64-bit checksum + delimiter count) ────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Digest {
    bytes: usize,
    records: usize,
    fnv1a: u64,
}

#[inline]
fn fnv1a_update(mut hash: u64, data: &[u8]) -> u64 {
    for &b in data {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn count_delim(haystack: &[u8], delim: &[u8]) -> usize {
    if delim.is_empty() || haystack.len() < delim.len() {
        return 0;
    }
    if delim.len() == 1 {
        let b = delim[0];
        return haystack.iter().filter(|&&x| x == b).count();
    }
    let mut count = 0;
    let mut i = 0;
    while i + delim.len() <= haystack.len() {
        if &haystack[i..i + delim.len()] == delim {
            count += 1;
            i += delim.len();
        } else {
            i += 1;
        }
    }
    count
}

fn consume_ranges(path: &Path, ranges: &[(usize, usize)], delim: &[u8]) -> io::Result<Digest> {
    let mut file = File::open(path)?;
    let mut buf = vec![0u8; READ_BUF];
    let mut total_bytes = 0usize;
    let mut total_records = 0usize;
    let mut hash = 0xcbf29ce484222325u64;

    for &(start, end) in ranges {
        file.seek(SeekFrom::Start(start as u64))?;
        let mut remaining = end - start;
        let mut carry: Vec<u8> = Vec::new();
        while remaining > 0 {
            let to_read = remaining.min(buf.len());
            let n = file.read(&mut buf[..to_read])?;
            if n == 0 {
                break;
            }
            let slice = &buf[..n];
            hash = fnv1a_update(hash, slice);
            total_bytes += n;
            if delim.len() == 1 {
                total_records += count_delim(slice, delim);
            } else {
                carry.extend_from_slice(slice);
                // Count complete non-overlapping matches; keep tail of len delim-1.
                let mut i = 0;
                let mut last_end = 0;
                while i + delim.len() <= carry.len() {
                    if &carry[i..i + delim.len()] == delim {
                        total_records += 1;
                        i += delim.len();
                        last_end = i;
                    } else {
                        i += 1;
                    }
                }
                let keep_from = last_end.max(carry.len().saturating_sub(delim.len() - 1));
                carry.drain(..keep_from);
            }
            remaining -= n;
        }
    }
    Ok(Digest {
        bytes: total_bytes,
        records: total_records,
        fnv1a: hash,
    })
}

fn e2e_mmap_chunker(
    path: &Path,
    parts: usize,
    delim: &[u8],
    mode: SourceMode,
) -> io::Result<(u128, Digest)> {
    let opts = PlannerOptions::new(mode);
    let t0 = Instant::now();
    let ranges = unsafe { plan_partition_ranges(path, parts, delim, &opts) }?;
    let plan_ns = t0.elapsed().as_nanos();
    let digest = consume_ranges(path, &ranges, delim)?;
    Ok((plan_ns, digest))
}

fn e2e_bufreader(path: &Path, parts: usize, delim: &[u8]) -> io::Result<(u128, Digest)> {
    let file = File::open(path)?;
    let file_len = file.metadata()?.len() as usize;
    if file_len == 0 {
        return Ok((
            0,
            Digest {
                bytes: 0,
                records: 0,
                fnv1a: 0xcbf29ce484222325u64,
            },
        ));
    }

    let t0 = Instant::now();
    let mut reader = BufReader::with_capacity(READ_BUF, file);
    let mut boundaries = Vec::new();
    let targets: Vec<usize> = (1..parts).map(|i| (file_len * i) / parts).collect();
    let mut t_idx = 0usize;
    let mut offset = 0usize;

    if delim.len() == 1 {
        let mut line = Vec::with_capacity(1024);
        loop {
            line.clear();
            let n = reader.read_until(delim[0], &mut line)?;
            if n == 0 {
                break;
            }
            offset += n;
            while t_idx < targets.len() && offset >= targets[t_idx] {
                if boundaries.last().copied().unwrap_or(0) < offset {
                    boundaries.push(offset);
                }
                t_idx += 1;
            }
        }
    } else {
        // Streaming multi-byte delimiter scan via BufReader.
        let mut window = Vec::with_capacity(READ_BUF + delim.len());
        let mut chunk = vec![0u8; READ_BUF];
        loop {
            let n = reader.read(&mut chunk)?;
            if n == 0 {
                break;
            }
            let base_off = offset - window.len();
            window.extend_from_slice(&chunk[..n]);
            let mut i = 0;
            let mut last_end = 0;
            while i + delim.len() <= window.len() {
                if &window[i..i + delim.len()] == delim {
                    let rec_end = base_off + i + delim.len();
                    while t_idx < targets.len() && rec_end >= targets[t_idx] {
                        if boundaries.last().copied().unwrap_or(0) < rec_end {
                            boundaries.push(rec_end);
                        }
                        t_idx += 1;
                    }
                    i += delim.len();
                    last_end = i;
                } else {
                    i += 1;
                }
            }
            offset += n;
            let keep = last_end.max(window.len().saturating_sub(delim.len() - 1));
            window.drain(..keep);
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
    let plan_ns = t0.elapsed().as_nanos();

    let digest = consume_ranges(path, &ranges, delim)?;
    Ok((plan_ns, digest))
}

fn generate_fixture(
    path: &Path,
    total_bytes: usize,
    rec_bytes: usize,
    delim: &[u8],
    extra: usize,
) -> usize {
    if total_bytes == 0 {
        std::fs::write(path, b"").unwrap();
        return 0;
    }
    let payload_len = rec_bytes.saturating_sub(delim.len()).max(1);
    let mut rec = vec![b'a'; payload_len + delim.len()];
    rec[payload_len..].copy_from_slice(delim);

    let target = total_bytes + extra;
    let block_reps = (4 * MIB / rec.len()).max(1);
    let mut block = Vec::with_capacity(rec.len() * block_reps);
    for _ in 0..block_reps {
        block.extend_from_slice(&rec);
    }

    let mut fh = File::create(path).unwrap();
    let mut written = 0usize;
    while written + block.len() <= target {
        fh.write_all(&block).unwrap();
        written += block.len();
    }
    let rem = target - written;
    if rem > 0 {
        let full = rem / rec.len();
        for _ in 0..full {
            fh.write_all(&rec).unwrap();
            written += rec.len();
        }
        let tail = target - written;
        if tail >= delim.len() {
            let mut last = vec![b'z'; tail];
            last[tail - delim.len()..].copy_from_slice(delim);
            fh.write_all(&last).unwrap();
            written += tail;
        }
    }
    fh.flush().unwrap();
    written
}

fn percentile_ms(samples_ns: &[u128], p: f64) -> f64 {
    let mut v = samples_ns.to_vec();
    v.sort_unstable();
    let idx = (((v.len() as f64) * p).ceil() as usize)
        .saturating_sub(1)
        .min(v.len() - 1);
    v[idx] as f64 / 1_000_000.0
}

#[test]
#[ignore = "manual P64 comparative E2E benchmark"]
#[allow(clippy::assertions_on_constants)]
fn p64_rust_e2e_compare() {
    assert!(!cfg!(debug_assertions), "must run with --release");

    let root = PathBuf::from("target")
        .join("p64-e2e-fixtures")
        .join(format!("pid_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();

    let cases: &[(&str, usize, usize, &[u8], usize)] = &[
        ("scale_10MiB", 10 * MIB, 256, b"\n", 17),
        ("scale_100MiB", 100 * MIB, 256, b"\n", 17),
        ("scale_250MiB", 250 * MIB, 256, b"\n", 17),
        ("edge_empty", 0, 64, b"\n", 0),
        ("edge_huge_2MiB_rec", 2 * MIB, 2 * MIB, b"\n", 0),
        ("edge_crlf_10MiB", 10 * MIB, 256, b"\r\n", 17),
        ("edge_multibyte_10MiB", 10 * MIB, 256, b"<REC>\n", 17),
        ("edge_unaligned_10MiB", 10 * MIB, 131, b"\n", 37),
    ];

    let parts = 8usize;
    println!(
        "\n{:<22} {:<16} {:>8} {:>11} {:>10} {:>10} {:>9} {:>11}",
        "scenario",
        "engine",
        "size_MiB",
        "plan_p50_ms",
        "e2e_p50_ms",
        "e2e_p95_ms",
        "MiB/s",
        "peak_heap_K"
    );

    for &(name, total_b, rec_b, delim, extra) in cases {
        let path = root.join(format!("{name}.dat"));
        let actual = generate_fixture(&path, total_b, rec_b, delim, extra);
        let reps = if actual <= 100 * MIB { 5usize } else { 3usize };

        let engines: &[(&str, Option<SourceMode>)] = &[
            ("mmap", Some(SourceMode::Mmap)),
            ("windowed", Some(SourceMode::Windowed)),
            ("pread", Some(SourceMode::Pread)),
            ("std_BufReader", None),
        ];

        let mut ref_digest: Option<Digest> = None;

        for &(ename, mode) in engines {
            let run_once = || match mode {
                Some(m) => e2e_mmap_chunker(&path, parts, delim, m).unwrap(),
                None => e2e_bufreader(&path, parts, delim).unwrap(),
            };

            // 1 warmup
            let _ = black_box(run_once());

            let mut e2e_ns = Vec::with_capacity(reps);
            let mut plan_ns = Vec::with_capacity(reps);
            let mut peak_heap = 0usize;
            let mut last_digest = None;

            for _ in 0..reps {
                let base = CountingAllocator::current();
                CountingAllocator::reset();
                let t0 = Instant::now();
                let (p_ns, digest) = black_box(run_once());
                let dt = t0.elapsed().as_nanos();
                let peak = CountingAllocator::peak_delta(base);
                e2e_ns.push(dt);
                plan_ns.push(p_ns);
                peak_heap = peak_heap.max(peak);
                last_digest = Some(digest);
            }

            let digest = last_digest.unwrap();
            if let Some(ref_d) = ref_digest {
                assert_eq!(digest, ref_d, "parity mismatch on {name} engine={ename}");
            } else {
                ref_digest = Some(digest);
            }

            let p50 = percentile_ms(&e2e_ns, 0.50);
            let p95 = percentile_ms(&e2e_ns, 0.95);
            let plan_p50 = percentile_ms(&plan_ns, 0.50);
            let mib_s = if p50 > 0.0 && actual > 0 {
                (actual as f64 / MIB as f64) / (p50 / 1000.0)
            } else {
                0.0
            };

            println!(
                "{:<22} {:<16} {:>8.2} {:>11.3} {:>10.3} {:>10.3} {:>9.1} {:>11.1}",
                name,
                ename,
                actual as f64 / MIB as f64,
                plan_p50,
                p50,
                p95,
                mib_s,
                peak_heap as f64 / 1024.0
            );
        }

        let _ = std::fs::remove_file(&path);
    }

    let _ = std::fs::remove_dir_all(&root);
    println!(
        "ALL RUST E2E PARITY CHECKS PASSED (bytes, records, FNV-1a identical across all engines)."
    );
}
