//! Differential and property-based parity tests across `mmap`, `windowed`, and `pread`.
//!
//! Exercises lazy exponential buffer growth across unusual file structures:
//! - empty and 1-byte files
//! - multi-byte & custom binary delimiters (`\r\n`, `\r\n\r\n`, `\x00\xff\x00`, `END|`)
//! - records larger than the initial 4 KiB buffer (16 KiB, 256 KiB, >1 MiB)
//! - delimiters straddling exact power-of-two buffer growth boundaries
//! - unterminated trailing records
//! - deterministic randomized property-based differential corpus
//! - multi-file CLI `partition-files` parity across all three backends

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use mmap_chunker_core::scanner;
use mmap_chunker_core::source::{
    plan_partition_ranges, plan_tail_ranges, PlannerOptions, SourceMode, DEFAULT_SCAN_BUFFER_BYTES,
    MIN_WINDOW_BYTES,
};

static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "mmap_chunker_diff_{label}_{}_{}",
        std::process::id(),
        seq
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn assert_partition_invariants(
    content: &[u8],
    ranges: &[(usize, usize)],
    parts: usize,
    delimiter: &[u8],
    label: &str,
) {
    if content.is_empty() || parts == 0 {
        assert!(ranges.is_empty(), "{label}: expected empty ranges");
        return;
    }
    assert!(
        ranges.len() <= parts,
        "{label}: returned {} ranges for parts={parts}",
        ranges.len()
    );
    let mut cursor = 0usize;
    for (idx, &(start, end)) in ranges.iter().enumerate() {
        assert_eq!(start, cursor, "{label}: gap/overlap at range {idx}");
        assert!(end > start, "{label}: empty range at {idx}");
        assert!(end <= content.len(), "{label}: range {idx} past EOF");
        if idx + 1 < ranges.len() {
            assert_eq!(
                &content[end - delimiter.len()..end],
                delimiter,
                "{label}: range {idx} does not end on delimiter"
            );
        }
        cursor = end;
    }
    assert_eq!(cursor, content.len(), "{label}: incomplete coverage");
}

fn assert_all_backends_partition_parity(
    path: &Path,
    content: &[u8],
    parts: usize,
    delimiter: &[u8],
    scan_buffer_bytes: usize,
    label: &str,
) {
    let expected = scanner::find_partition_boundaries_pattern(content, parts, delimiter);
    assert_partition_invariants(content, &expected, parts, delimiter, label);

    for mode in [SourceMode::Mmap, SourceMode::Windowed, SourceMode::Pread] {
        let opts = PlannerOptions::new(mode)
            .with_window_bytes(MIN_WINDOW_BYTES)
            .with_scan_buffer_bytes(scan_buffer_bytes);
        let actual = unsafe { plan_partition_ranges(path, parts, delimiter, &opts) }.unwrap();
        assert_eq!(
            actual, expected,
            "{label}: mode={mode:?} parts={parts} buf={scan_buffer_bytes} mismatch"
        );
    }
}

fn assert_all_backends_tail_parity(
    path: &Path,
    content: &[u8],
    max_records: Option<usize>,
    max_bytes: Option<usize>,
    delimiter: &[u8],
    scan_buffer_bytes: usize,
    label: &str,
) {
    let expected = scanner::find_tail_record_boundaries(content, max_records, max_bytes, delimiter);

    for mode in [SourceMode::Mmap, SourceMode::Windowed, SourceMode::Pread] {
        let opts = PlannerOptions::new(mode)
            .with_window_bytes(MIN_WINDOW_BYTES)
            .with_scan_buffer_bytes(scan_buffer_bytes);
        let actual =
            unsafe { plan_tail_ranges(path, max_records, max_bytes, delimiter, &opts) }.unwrap();
        assert_eq!(
            actual, expected,
            "{label}: tail mode={mode:?} mr={max_records:?} mb={max_bytes:?} buf={scan_buffer_bytes} mismatch"
        );
    }
}

#[test]
fn differential_empty_and_single_byte_files() {
    let dir = temp_dir("tiny");
    let cases: &[(&str, &[u8])] = &[
        ("empty", b""),
        ("one_lf", b"\n"),
        ("one_non_delim", b"x"),
        ("one_cr", b"\r"),
        ("two_crlf", b"\r\n"),
    ];
    let delims: &[&[u8]] = &[b"\n", b"\r\n", b"END|"];

    for &(name, content) in cases {
        let path = dir.join(name);
        fs::write(&path, content).unwrap();
        for &delim in delims {
            for parts in [0usize, 1, 2, 4] {
                assert_all_backends_partition_parity(
                    &path,
                    content,
                    parts,
                    delim,
                    DEFAULT_SCAN_BUFFER_BYTES,
                    name,
                );
            }
            for &(mr, mb) in &[
                (Some(0), None),
                (Some(1), None),
                (Some(5), None),
                (None, Some(1)),
                (None, Some(10)),
                (Some(3), Some(3)),
            ] {
                assert_all_backends_tail_parity(
                    &path,
                    content,
                    mr,
                    mb,
                    delim,
                    DEFAULT_SCAN_BUFFER_BYTES,
                    name,
                );
            }
        }
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn differential_records_exceeding_initial_4kib_buffer_up_to_over_1mib() {
    let dir = temp_dir("large_records");

    // 16 KiB, 256 KiB, and 1.25 MiB records (both terminated and unterminated),
    // exercising lazy exponential growth (4K -> 8K -> 16K -> ... -> 1M cap)
    // and multi-window sliding past the 1 MiB cap.
    let sizes_and_labels: &[(usize, &str)] = &[
        (16 * 1024, "16kib"),
        (256 * 1024, "256kib"),
        (1280 * 1024, "1280kib"),
    ];
    let delims: &[(&[u8], &str)] = &[(b"\n", "lf"), (b"\r\n", "crlf"), (b"\x00\xff\x00", "bin3")];

    for &(rec_size, slabel) in sizes_and_labels {
        for &(delim, dlabel) in delims {
            for &unterminated in &[false, true] {
                let mut content = Vec::with_capacity(rec_size * 3 + 64);
                for r in 0..3u8 {
                    content.extend(std::iter::repeat(b'A' + r).take(rec_size));
                    if !unterminated || r < 2 {
                        content.extend_from_slice(delim);
                    }
                }
                let label = format!("{slabel}_{dlabel}_unterm_{unterminated}");
                let path = dir.join(&label);
                fs::write(&path, &content).unwrap();

                for parts in [1usize, 2, 4, 7, 16] {
                    assert_all_backends_partition_parity(
                        &path,
                        &content,
                        parts,
                        delim,
                        DEFAULT_SCAN_BUFFER_BYTES,
                        &label,
                    );
                }

                // Also verify tail across large records
                assert_all_backends_tail_parity(
                    &path,
                    &content,
                    Some(2),
                    None,
                    delim,
                    DEFAULT_SCAN_BUFFER_BYTES,
                    &label,
                );
                assert_all_backends_tail_parity(
                    &path,
                    &content,
                    Some(2),
                    Some(rec_size + delim.len() + 10),
                    delim,
                    DEFAULT_SCAN_BUFFER_BYTES,
                    &label,
                );
                let _ = fs::remove_file(&path);
            }
        }
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn differential_delimiters_straddling_growth_boundaries() {
    let dir = temp_dir("growth_edges");
    // Place multi-byte delimiters right at power-of-two offsets minus 1
    // (4095, 8191, 16383, 32767, 65535) so they straddle buffer growth edges.
    let delims: &[&[u8]] = &[b"\r\n", b"\r\n\r\n", b"END_REC|"];
    for (di, &delim) in delims.iter().enumerate() {
        let mut content = Vec::new();
        for &pad in &[4095usize, 8191, 16383, 32767, 65535, 131071] {
            content.extend(std::iter::repeat(b'z').take(pad));
            content.extend_from_slice(delim);
        }
        // Unterminated trailing tail
        content.extend(std::iter::repeat(b'q').take(5000));

        let path = dir.join(format!("edge_{di}.bin"));
        fs::write(&path, &content).unwrap();

        for parts in [2usize, 3, 5, 8, 13] {
            assert_all_backends_partition_parity(
                &path,
                &content,
                parts,
                delim,
                DEFAULT_SCAN_BUFFER_BYTES,
                "growth_edge",
            );
        }
        assert_all_backends_tail_parity(
            &path,
            &content,
            Some(4),
            None,
            delim,
            DEFAULT_SCAN_BUFFER_BYTES,
            "growth_edge",
        );
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn property_based_randomized_differential_parity() {
    let dir = temp_dir("prop_diff");
    let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
    let next_u64 = |s: &mut u64| -> u64 {
        // xorshift64*
        *s ^= *s >> 12;
        *s ^= *s << 25;
        *s ^= *s >> 27;
        s.wrapping_mul(0x2545_f491_4f6c_dd1d)
    };

    let delims: &[&[u8]] = &[b"\n", b"\r\n", b"\r\n\r\n", b"\x00\xff", b"||", b"aba"];
    let scan_bufs: &[usize] = &[7, 64, 4096, 32 * 1024, DEFAULT_SCAN_BUFFER_BYTES];

    for case in 0..48usize {
        let delim = delims[(next_u64(&mut seed) as usize) % delims.len()];
        let num_recs = 1 + ((next_u64(&mut seed) as usize) % 24);
        let trailing_delim = (next_u64(&mut seed) & 1) == 0;

        let mut content = Vec::new();
        for r in 0..num_recs {
            // Mix tiny, medium, and >4 KiB records up to ~20 KiB
            let bucket = (next_u64(&mut seed) as usize) % 5;
            let rec_len = match bucket {
                0 => 0,
                1 => 1 + ((next_u64(&mut seed) as usize) % 32),
                2 => 64 + ((next_u64(&mut seed) as usize) % 1024),
                3 => 4000 + ((next_u64(&mut seed) as usize) % 500),
                _ => 8000 + ((next_u64(&mut seed) as usize) % 12000),
            };
            let fill_byte = b"ab\r|\x00x"[(next_u64(&mut seed) as usize) % 6];
            content.extend(std::iter::repeat(fill_byte).take(rec_len));
            if r + 1 < num_recs || trailing_delim {
                content.extend_from_slice(delim);
            }
        }

        let path = dir.join(format!("case_{case}.dat"));
        fs::write(&path, &content).unwrap();

        let parts = [1usize, 2, 3, 5, 8, 17][(next_u64(&mut seed) as usize) % 6];
        let buf = scan_bufs[(next_u64(&mut seed) as usize) % scan_bufs.len()];
        let label = format!("prop_{case}");

        assert_all_backends_partition_parity(&path, &content, parts, delim, buf, &label);

        let mr = Some(1 + ((next_u64(&mut seed) as usize) % 8));
        let mb = if (next_u64(&mut seed) & 1) == 0 {
            Some(100 + ((next_u64(&mut seed) as usize) % 20000))
        } else {
            None
        };
        assert_all_backends_tail_parity(&path, &content, mr, mb, delim, buf, &label);

        let _ = fs::remove_file(&path);
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn differential_cli_partition_files_all_backends_mixed_structures() {
    let dir = temp_dir("multifile");
    let bin = env!("CARGO_BIN_EXE_mmap-chunker");

    let empty = dir.join("01_empty.dat");
    let one_byte = dir.join("02_one.dat");
    let large_recs = dir.join("03_large.dat");
    let crlf_unterm = dir.join("04_unterm.dat");

    fs::write(&empty, b"").unwrap();
    fs::write(&one_byte, b"x").unwrap();

    let mut large = Vec::new();
    for i in 0..4u8 {
        large.extend(std::iter::repeat(b'A' + i).take(20 * 1024));
        large.extend_from_slice(b"\r\n");
    }
    fs::write(&large_recs, &large).unwrap();
    fs::write(&crlf_unterm, b"row1\r\nrow2\r\nunterminated-tail").unwrap();

    let paths: Vec<&str> = vec![
        empty.to_str().unwrap(),
        one_byte.to_str().unwrap(),
        large_recs.to_str().unwrap(),
        crlf_unterm.to_str().unwrap(),
        // Duplicate path in ordered dataset
        large_recs.to_str().unwrap(),
    ];

    for parts in ["1", "2", "5", "11"] {
        let run = |source: &str| -> String {
            let mut args = vec![
                "partition-files",
                "--parts",
                parts,
                "--delimiter-hex",
                "0d0a",
                "--source",
                source,
            ];
            if source == "windowed" {
                args.push("--window");
                args.push("65536");
            }
            args.extend_from_slice(&paths);
            let out = Command::new(bin).args(&args).output().unwrap();
            assert!(
                out.status.success(),
                "partition-files failed for source={source} parts={parts}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap()
        };

        let mmap_out = run("mmap");
        let windowed_out = run("windowed");
        let pread_out = run("pread");

        assert_eq!(
            windowed_out, mmap_out,
            "partition-files windowed != mmap for parts={parts}"
        );
        assert_eq!(
            pread_out, mmap_out,
            "partition-files pread != mmap for parts={parts}"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}
