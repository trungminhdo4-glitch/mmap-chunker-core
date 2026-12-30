use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use mmap_chunker_core::source::{
    plan_tail_boundaries, plan_tail_ranges, ByteSource, PlannerOptions, SourceMode,
    MIN_WINDOW_BYTES,
};
use mmap_chunker_core::{find_tail_record_boundaries, MmapChunker};

static NEXT_FIXTURE: AtomicUsize = AtomicUsize::new(0);

fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_mmap-chunker")
}

fn fixture_dir(label: &str) -> PathBuf {
    let seq = NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "mmap_chunker_tail_{label}_{}_{}",
        std::process::id(),
        seq
    ))
}

fn write_fixture(label: &str, contents: &[u8]) -> (PathBuf, PathBuf) {
    let dir = fixture_dir(label);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("records.jsonl");
    fs::write(&path, contents).unwrap();
    (dir, path)
}

fn run_cli(args: &[&str]) -> Output {
    let os_args: Vec<OsString> = args.iter().map(OsString::from).collect();
    Command::new(binary()).args(os_args).output().unwrap()
}

struct DribbleCountingSource<'a> {
    data: &'a [u8],
    max_read: usize,
    bytes_returned: AtomicU64,
}

impl<'a> DribbleCountingSource<'a> {
    fn new(data: &'a [u8], max_read: usize) -> Self {
        Self {
            data,
            max_read,
            bytes_returned: AtomicU64::new(0),
        }
    }

    fn returned(&self) -> u64 {
        self.bytes_returned.load(Ordering::Relaxed)
    }
}

impl ByteSource for DribbleCountingSource<'_> {
    fn len(&self) -> usize {
        self.data.len()
    }

    fn read_at(&self, offset: usize, out: &mut [u8]) -> io::Result<usize> {
        if offset >= self.data.len() || out.is_empty() {
            return Ok(0);
        }
        let n = out.len().min(self.max_read).min(self.data.len() - offset);
        out[..n].copy_from_slice(&self.data[offset..offset + n]);
        self.bytes_returned.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }

    fn as_slice(&self) -> Option<&[u8]> {
        None
    }
}

/// Forward reference oracle for non-self-overlapping delimiters.
fn forward_records_oracle(data: &[u8], delimiter: &[u8]) -> Vec<(usize, usize)> {
    if data.is_empty() {
        return Vec::new();
    }
    let dlen = delimiter.len();
    let mut records = Vec::new();
    let mut start = 0usize;
    let mut cursor = 0usize;
    while cursor + dlen <= data.len() {
        if &data[cursor..cursor + dlen] == delimiter {
            let end = cursor + dlen;
            records.push((start, end));
            start = end;
            cursor = end;
        } else {
            cursor += 1;
        }
    }
    if start < data.len() {
        records.push((start, data.len()));
    }
    records
}

fn tail_oracle(
    data: &[u8],
    max_records: Option<usize>,
    max_bytes: Option<usize>,
    delimiter: &[u8],
) -> Vec<(usize, usize)> {
    if data.is_empty() || max_records == Some(0) || max_bytes == Some(0) {
        return Vec::new();
    }
    let all = forward_records_oracle(data, delimiter);
    let mut selected = Vec::new();
    let mut used = 0usize;
    for &(s, e) in all.iter().rev() {
        if let Some(mr) = max_records {
            if selected.len() >= mr {
                break;
            }
        }
        let len = e - s;
        if let Some(mb) = max_bytes {
            if used + len > mb {
                break;
            }
        }
        selected.push((s, e));
        used += len;
    }
    selected.reverse();
    selected
}

#[test]
fn tail_boundaries_match_forward_oracle_across_edge_cases() {
    let corpora: &[(&[u8], &[u8])] = &[
        (b"", b"\n"),
        (b"\n", b"\n"),
        (b"\n\n\n", b"\n"),
        (b"alpha\nbeta\ngamma\n", b"\n"),
        (b"alpha\nbeta\ngamma", b"\n"),
        (b"only-unterminated-record", b"\n"),
        (b"r1\r\nr2\r\n\r\nr4\r\n", b"\r\n"),
        (b"r1\r\nr2\r\nr3", b"\r\n"),
        (b"\r\n\r\n", b"\r\n"),
        (b"A\x00\xffB\x00\xffC", b"\x00\xff"),
    ];

    let record_caps = [None, Some(0), Some(1), Some(2), Some(3), Some(10)];
    let byte_caps = [
        None,
        Some(0),
        Some(1),
        Some(2),
        Some(5),
        Some(8),
        Some(12),
        Some(100),
    ];

    for &(data, delim) in corpora {
        for &mr in &record_caps {
            for &mb in &byte_caps {
                let expected = tail_oracle(data, mr, mb, delim);
                let actual = find_tail_record_boundaries(data, mr, mb, delim);
                assert_eq!(
                    actual, expected,
                    "mismatch for data={data:?} delim={delim:?} mr={mr:?} mb={mb:?}"
                );

                // Verify 1-byte dribble buffered source matches slice scanner identically.
                let dribble = DribbleCountingSource::new(data, 1);
                let buffered = plan_tail_boundaries(&dribble, mr, mb, delim, 4).unwrap();
                assert_eq!(
                    buffered, expected,
                    "dribble mismatch for data={data:?} delim={delim:?} mr={mr:?} mb={mb:?}"
                );
            }
        }
    }
}

#[test]
fn tail_reads_remain_bounded_on_large_files_and_delimitersless_blobs() {
    // 1 MiB JSONL file (~16,000 lines): tailing last 5 records must read only ~4 KiB.
    let mut jsonl = Vec::new();
    for i in 0..16_000u32 {
        jsonl.extend_from_slice(format!("{{\"seq\":{i},\"ok\":true}}\n").as_bytes());
    }
    let source = DribbleCountingSource::new(&jsonl, 4096);
    let ranges = plan_tail_boundaries(&source, Some(5), None, b"\n", 65536).unwrap();
    assert_eq!(ranges.len(), 5);
    assert_eq!(ranges.last().unwrap().1, jsonl.len());
    assert!(
        source.returned() <= 8192,
        "expected bounded tail read <= 8 KiB on 380 KiB JSONL, got {} bytes",
        source.returned()
    );

    // 512 KiB blob with ZERO newlines and max_bytes = Some(1024):
    // must abort within ~1025 bytes without scanning the whole file or tearing the blob.
    let blob = vec![b'x'; 512 * 1024];
    let blob_source = DribbleCountingSource::new(&blob, 4096);
    let blob_ranges =
        plan_tail_boundaries(&blob_source, Some(5), Some(1024), b"\n", 65536).unwrap();
    assert!(blob_ranges.is_empty());
    assert!(
        blob_source.returned() <= 2048,
        "expected byte-budget early stop <= 2 KiB on delimiterless blob, got {} bytes",
        blob_source.returned()
    );
}

#[test]
fn mmap_chunker_scan_tail_records_and_all_source_modes_agree() {
    let mut content = Vec::new();
    for i in 0..3000u32 {
        content.extend_from_slice(format!("entry-{i:04}-payload-0123456789\r\n").as_bytes());
    }
    let (dir, path) = write_fixture("modes", &content);

    let expected = find_tail_record_boundaries(&content, Some(12), Some(500), b"\r\n");
    assert!(!expected.is_empty());

    unsafe {
        let mut chunker = MmapChunker::open_pinned(&path, 0).unwrap();
        let count = chunker.scan_tail_records(Some(12), Some(500), b"\r\n");
        assert_eq!(count, expected.len());
        assert!(chunker.pin_status().is_ok());
        for (idx, &(s, e)) in expected.iter().enumerate() {
            assert_eq!(chunker.get_chunk(idx), Some(&content[s..e]));
        }
    }

    for mode in [SourceMode::Mmap, SourceMode::Windowed, SourceMode::Pread] {
        let options = PlannerOptions::new(mode)
            .with_window_bytes(MIN_WINDOW_BYTES)
            .with_scan_buffer_bytes(64);
        let actual =
            unsafe { plan_tail_ranges(&path, Some(12), Some(500), b"\r\n", &options) }.unwrap();
        assert_eq!(actual, expected, "mismatch in mode {mode:?}");
    }

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn cli_tail_emits_records_and_summary_and_rejects_bad_flags() {
    let content = b"{\"id\":1}\r\n{\"id\":2}\r\n{\"id\":3}\r\n{\"id\":4}\r\n";
    let (dir, path) = write_fixture("cli", content);
    let p = path.to_str().unwrap();

    let out = run_cli(&[
        "tail",
        p,
        "--records",
        "2",
        "--delimiter-hex",
        "0d0a",
        "--source",
        "pread",
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "0\t20\t30\t10\n1\t30\t40\t10\n"
    );

    let summary = run_cli(&[
        "tail",
        p,
        "--max-bytes",
        "25",
        "--delimiter-hex",
        "0d0a",
        "--summary",
    ]);
    assert!(summary.status.success());
    assert_eq!(
        String::from_utf8_lossy(&summary.stdout),
        "0\t20\t40\t20\t2\n"
    );

    // Missing both --records and --max-bytes must fail closed.
    let missing = run_cli(&["tail", p]);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr)
        .contains("requires `--records` and/or `--max-bytes`"));

    // Zero record limit must fail closed.
    let zero = run_cli(&["tail", p, "--records", "0"]);
    assert!(!zero.status.success());

    let _ = fs::remove_dir_all(dir);
}

fn lcg_records(seed: u32, delim: &[u8]) -> Vec<u8> {
    let mut state = seed;
    let mut data = Vec::new();
    for _ in 0..300 {
        state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        let len = [0usize, 1, 2, 5, 30, 200][(state >> 16) as usize % 6];
        for _ in 0..len {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            data.push(b"ab x|\r"[(state >> 16) as usize % 6]);
        }
        data.extend_from_slice(delim);
    }
    data
}

fn assert_buffered_tail_parity(data: &[u8], delim: &[u8]) {
    let caps = [(Some(50), None), (None, Some(700)), (Some(400), Some(5000))];
    for scan_buffer in [1usize, 3, 7, 64, 4096] {
        for max_read in [1usize, 5, 4096] {
            for (mr, mb) in caps {
                let expected = find_tail_record_boundaries(data, mr, mb, delim);
                let source = DribbleCountingSource::new(data, max_read);
                let plan = plan_tail_boundaries(&source, mr, mb, delim, scan_buffer);
                assert_eq!(
                    plan.unwrap(),
                    expected,
                    "len={} delim={delim:?} buf={scan_buffer} read={max_read}",
                    data.len()
                );
            }
        }
    }
}

#[test]
fn tail_probe_cache_finds_delimiters_straddling_window_edges() {
    // Tiny scan buffers make many multi-byte delimiters straddle the start of
    // the cached probe window; the buffered planner must match the scanner.
    let delims: [&[u8]; 4] = [b"\r\n", b"||", b"aba", b"\x00\x01\x02\x03"];
    for delim in delims {
        let data = lcg_records(0x2545_f491, delim);
        assert_buffered_tail_parity(&data, delim);
        assert_buffered_tail_parity(&data[..data.len() - 1], delim);
    }
}

#[test]
fn cli_end_of_options_accepts_leading_dash_filenames_across_subcommands() {
    let dir = fixture_dir("end_of_options");
    fs::create_dir_all(&dir).unwrap();
    let dash_name = "-leading-dash.jsonl";
    let flag_like_name = "--summary";
    fs::write(dir.join(dash_name), b"{\"a\":1}\n{\"a\":2}\n{\"a\":3}\n").unwrap();
    fs::write(dir.join(flag_like_name), b"{\"b\":4}\n{\"b\":5}\n").unwrap();

    // 1. tail with `--` before a filename that looks like a flag (`--summary`)
    let tail_out = Command::new(binary())
        .current_dir(&dir)
        .args(["tail", "--records", "2", "--", flag_like_name])
        .output()
        .unwrap();
    assert!(
        tail_out.status.success(),
        "tail -- failed: {}",
        String::from_utf8_lossy(&tail_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&tail_out.stdout),
        "0\t0\t8\t8\n1\t8\t16\t8\n"
    );

    // 2. tail rejects extra positional argument after `--`
    let tail_extra = Command::new(binary())
        .current_dir(&dir)
        .args(["tail", "--records", "2", "--", dash_name, flag_like_name])
        .output()
        .unwrap();
    assert!(!tail_extra.status.success());
    assert!(String::from_utf8_lossy(&tail_extra.stderr).contains("unexpected argument"));

    // 3. partition with `--` before leading-dash filename
    let part_out = Command::new(binary())
        .current_dir(&dir)
        .args(["partition", "--parts", "2", "--", dash_name])
        .output()
        .unwrap();
    assert!(
        part_out.status.success(),
        "partition -- failed: {}",
        String::from_utf8_lossy(&part_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&part_out.stdout),
        "0\t0\t16\t16\n1\t16\t24\t8\n"
    );

    // 4. partition rejects extra positional argument after `--`
    let part_extra = Command::new(binary())
        .current_dir(&dir)
        .args(["partition", "--parts", "2", "--", dash_name, flag_like_name])
        .output()
        .unwrap();
    assert!(!part_extra.status.success());
    assert!(String::from_utf8_lossy(&part_extra.stderr).contains("unexpected argument"));

    // 5. partition-files with `--` accepts multiple leading-dash filenames
    let pf_out = Command::new(binary())
        .current_dir(&dir)
        .args([
            "partition-files",
            "--parts",
            "2",
            "--",
            dash_name,
            flag_like_name,
        ])
        .output()
        .unwrap();
    assert!(
        pf_out.status.success(),
        "partition-files -- failed: {}",
        String::from_utf8_lossy(&pf_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&pf_out.stdout),
        "0\t0\t0\t24\t24\n1\t1\t0\t16\t16\n"
    );

    // 6. Without `--`, leading-dash filename is still rejected as unexpected option
    let no_sep = Command::new(binary())
        .current_dir(&dir)
        .args(["tail", "--records", "1", dash_name])
        .output()
        .unwrap();
    assert!(!no_sep.status.success());
    assert!(String::from_utf8_lossy(&no_sep.stderr).contains("unexpected option"));

    let _ = fs::remove_dir_all(dir);
}
