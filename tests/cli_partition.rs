use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT_FIXTURE: AtomicUsize = AtomicUsize::new(0);
type BinaryDelimiterCase<'a> = (&'a str, &'a [u8], u8, &'a str, Option<usize>);

fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_mmap-chunker")
}

fn fixture_dir(label: &str) -> PathBuf {
    let sequence = NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "mmap_chunker_cli_{label}_{}_{}",
        std::process::id(),
        sequence
    ))
}

fn write_fixture(label: &str, name: OsString, contents: &[u8]) -> (PathBuf, PathBuf) {
    let directory = fixture_dir(label);
    fs::create_dir_all(&directory).unwrap();
    let path = directory.join(name);
    fs::write(&path, contents).unwrap();
    (directory, path)
}

fn run(arguments: &[&std::ffi::OsStr]) -> Output {
    Command::new(binary()).args(arguments).output().unwrap()
}

fn run_partition(path: &Path, parts: &str, delimiter: Option<u8>, worker: Option<usize>) -> Output {
    let mut arguments = vec![
        OsString::from("partition"),
        path.as_os_str().to_owned(),
        OsString::from("--parts"),
        OsString::from(parts),
    ];
    if let Some(delimiter) = delimiter {
        arguments.push(OsString::from("--delimiter-byte"));
        arguments.push(OsString::from(delimiter.to_string()));
    }
    if let Some(worker) = worker {
        arguments.push(OsString::from("--worker"));
        arguments.push(OsString::from(worker.to_string()));
    }
    Command::new(binary()).args(arguments).output().unwrap()
}

fn run_partition_hex(path: &Path, parts: &str, hex: &str, worker: Option<usize>) -> Output {
    let mut arguments = vec![
        OsString::from("partition"),
        path.as_os_str().to_owned(),
        OsString::from("--parts"),
        OsString::from(parts),
        OsString::from("--delimiter-hex"),
        OsString::from(hex),
    ];
    if let Some(worker) = worker {
        arguments.push(OsString::from("--worker"));
        arguments.push(OsString::from(worker.to_string()));
    }
    Command::new(binary()).args(arguments).output().unwrap()
}

fn run_partition_sourced(
    path: &Path,
    parts: &str,
    hex: Option<&str>,
    source: &str,
    window: Option<&str>,
    worker: Option<usize>,
) -> Output {
    let mut arguments = vec![
        OsString::from("partition"),
        path.as_os_str().to_owned(),
        OsString::from("--parts"),
        OsString::from(parts),
    ];
    if let Some(hex) = hex {
        arguments.push(OsString::from("--delimiter-hex"));
        arguments.push(OsString::from(hex));
    }
    arguments.push(OsString::from("--source"));
    arguments.push(OsString::from(source));
    if let Some(window) = window {
        arguments.push(OsString::from("--window"));
        arguments.push(OsString::from(window));
    }
    if let Some(worker) = worker {
        arguments.push(OsString::from("--worker"));
        arguments.push(OsString::from(worker.to_string()));
    }
    Command::new(binary()).args(arguments).output().unwrap()
}

fn assert_partition_hex_oracle(path: &Path, parts: &str, hex: &str, delimiter: &[u8]) {
    let first = run_partition_hex(path, parts, hex, None);
    assert!(
        first.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert!(first.stderr.is_empty());
    let second = run_partition_hex(path, parts, hex, None);
    assert_eq!(
        first.stdout, second.stdout,
        "CLI output was not deterministic"
    );

    let source = fs::read(path).unwrap();
    let ranges = parse_ranges(&first.stdout);
    if source.is_empty() {
        assert!(ranges.is_empty());
        return;
    }

    let mut cursor = 0;
    let mut reconstructed = Vec::new();
    for (expected_index, (index, start, end, length)) in ranges.iter().copied().enumerate() {
        assert_eq!(index, expected_index);
        assert_eq!(start, cursor, "gap or overlap at range {index}");
        assert_eq!(end - start, length);
        assert!(end <= source.len());
        reconstructed.extend_from_slice(&source[start..end]);
        if index + 1 < ranges.len() {
            assert_eq!(
                &source[end - delimiter.len()..end],
                delimiter,
                "range {index} split a record"
            );
        }
        cursor = end;
    }
    assert_eq!(
        cursor,
        source.len(),
        "ranges did not cover the complete file"
    );
    assert_eq!(
        reconstructed, source,
        "ranges did not reconstruct the source"
    );
}

fn parse_ranges(stdout: &[u8]) -> Vec<(usize, usize, usize, usize)> {
    let text = std::str::from_utf8(stdout).unwrap();
    text.lines()
        .map(|line| {
            let fields: Vec<_> = line.split('\t').collect();
            assert_eq!(fields.len(), 4, "unexpected output line: {line}");
            (
                fields[0].parse().unwrap(),
                fields[1].parse().unwrap(),
                fields[2].parse().unwrap(),
                fields[3].parse().unwrap(),
            )
        })
        .collect()
}

fn assert_worker_projection_oracle(path: &Path, parts: usize, delimiter: Option<u8>) {
    let parts_text = parts.to_string();
    let full = run_partition(path, &parts_text, delimiter, None);
    assert!(
        full.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&full.stderr)
    );
    assert!(full.stderr.is_empty());
    let ranges = parse_ranges(&full.stdout);

    for worker in 0..parts {
        let selected = run_partition(path, &parts_text, delimiter, Some(worker));
        assert!(
            selected.status.success(),
            "worker {worker} stderr: {}",
            String::from_utf8_lossy(&selected.stderr)
        );
        assert!(selected.stderr.is_empty(), "worker {worker} wrote stderr");

        let expected = ranges
            .get(worker)
            .map(|(index, start, end, length)| format!("{index}\t{start}\t{end}\t{length}\n"))
            .unwrap_or_default();
        assert_eq!(
            String::from_utf8(selected.stdout).unwrap(),
            expected,
            "worker {worker} was not the exact projection of the full plan"
        );
    }
}

fn assert_partition_oracle(path: &Path, parts: &str, expected_count: Option<usize>) {
    assert_partition_oracle_with_delimiter(path, parts, None, b'\n', expected_count);
}

fn assert_partition_oracle_with_delimiter(
    path: &Path,
    parts: &str,
    delimiter: Option<u8>,
    expected_delimiter: u8,
    expected_count: Option<usize>,
) {
    let first = run_partition(path, parts, delimiter, None);
    assert!(
        first.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert!(first.stderr.is_empty());
    let second = run_partition(path, parts, delimiter, None);
    assert_eq!(
        first.stdout, second.stdout,
        "CLI output was not deterministic"
    );

    let source = fs::read(path).unwrap();
    let ranges = parse_ranges(&first.stdout);
    if let Some(expected_count) = expected_count {
        assert_eq!(ranges.len(), expected_count);
    }
    if source.is_empty() {
        assert!(ranges.is_empty());
        return;
    }

    let mut cursor = 0;
    let mut reconstructed = Vec::new();
    for (expected_index, (index, start, end, length)) in ranges.iter().copied().enumerate() {
        assert_eq!(index, expected_index);
        assert_eq!(start, cursor, "gap or overlap at range {index}");
        assert_eq!(end - start, length);
        assert!(end <= source.len());
        reconstructed.extend_from_slice(&source[start..end]);
        if index + 1 < ranges.len() {
            assert_eq!(
                source[end - 1],
                expected_delimiter,
                "range {index} split a record"
            );
        }
        cursor = end;
    }
    assert_eq!(
        cursor,
        source.len(),
        "ranges did not cover the complete file"
    );
    assert_eq!(
        reconstructed, source,
        "ranges did not reconstruct the source"
    );
}

#[test]
fn partitions_cover_representative_record_layouts() {
    let cases: &[(&str, &[u8], &str, Option<usize>)] = &[
        ("empty", b"", "8", Some(0)),
        ("one_partition", b"a\nb\nc\n", "1", Some(1)),
        ("one_record", b"only record", "8", Some(1)),
        ("final_newline", b"a\nb\nc\n", "2", Some(2)),
        ("no_final_newline", b"a\nb\nc", "4", None),
        (
            "uneven_jsonl",
            b"{\"id\":1}\n{\"id\":2,\"payload\":\"longer\"}\n{\"id\":3}\n",
            "4",
            None,
        ),
        (
            "giant_record",
            b"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\nsmall\n",
            "8",
            Some(2),
        ),
        ("sparse", b"aaaaaaaaaaaaaaaaaaaa\nb\n", "8", Some(2)),
    ];
    for (label, contents, parts, expected_count) in cases {
        let (directory, path) = write_fixture(label, OsString::from("records.jsonl"), contents);
        assert_partition_oracle(&path, parts, *expected_count);
        assert_worker_projection_oracle(&path, parts.parse().unwrap(), None);
        fs::remove_dir_all(directory).unwrap();
    }
}

#[test]
fn exact_record_boundaries_produce_four_cli_ranges() {
    let (directory, path) = write_fixture(
        "exact_boundaries",
        OsString::from("four-records.jsonl"),
        b"a\nb\nc\nd\n",
    );
    let output = run_partition(&path, "4", None, None);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    assert_eq!(
        parse_ranges(&output.stdout),
        vec![(0, 0, 2, 2), (1, 2, 4, 2), (2, 4, 6, 2), (3, 6, 8, 2)]
    );
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn configurable_delimiter_covers_required_bytes_and_default_equivalence() {
    let cases: &[(&str, &[u8], u8, &str)] = &[
        ("lf", b"one\ntwo\nthree\n", b'\n', "records.txt"),
        (
            "nul",
            &[0x01, 0x00, 0xFE, 0x02, 0x00, 0x00, 0x80, 0x00],
            0x00,
            "records.bin",
        ),
        ("comma", b"left,right,,tail", b',', "records.bin"),
        ("pipe", b"left|middle||tail", b'|', "records.bin"),
        (
            "ff",
            &[0x00, 0xFF, 0x10, 0xFF, 0xFF, 0x80],
            0xFF,
            "records.bin",
        ),
    ];

    for (label, contents, delimiter, name) in cases {
        let (directory, path) = write_fixture(label, OsString::from(name), contents);
        assert_partition_oracle_with_delimiter(&path, "8", Some(*delimiter), *delimiter, None);
        assert_worker_projection_oracle(&path, 8, Some(*delimiter));

        if *delimiter == b'\n' {
            let default = run_partition(&path, "8", None, None);
            let explicit = run_partition(&path, "8", Some(0x0A), None);
            assert!(default.status.success());
            assert!(explicit.status.success());
            assert_eq!(default.stdout, explicit.stdout);
            assert_eq!(default.stderr, explicit.stderr);
        }
        fs::remove_dir_all(directory).unwrap();
    }
}

#[test]
fn configurable_delimiter_covers_binary_and_boundary_edge_cases() {
    let cases: &[BinaryDelimiterCase<'_>] = &[
        ("empty_binary", b"", 0xFF, "8", Some(0)),
        ("no_delimiter", &[0x01, 0x02, 0x03], 0x00, "4", Some(1)),
        ("every_byte_delimiter", &[0, 0, 0, 0], 0x00, "8", None),
        (
            "delimiter_at_start_and_eof",
            &[0, 0x10, 0x20, 0],
            0x00,
            "2",
            None,
        ),
        ("no_final_delimiter", b"aa\0bb\0cc", 0x00, "4", None),
        (
            "giant_record",
            &[0x10, 0x10, 0x10, 0x10, 0x10, 0x7C, 0x01, 0x7C],
            0x7C,
            "8",
            None,
        ),
        (
            "sparse_delimiters",
            &[0x20, 0x20, 0x20, 0x20, 0x2C, 0x01, 0x2C],
            b',',
            "8",
            None,
        ),
    ];

    for (label, contents, delimiter, parts, expected_count) in cases {
        let (directory, path) =
            write_fixture(label, OsString::from("binary records.bin"), contents);
        assert_partition_oracle_with_delimiter(
            &path,
            parts,
            Some(*delimiter),
            *delimiter,
            *expected_count,
        );
        assert_worker_projection_oracle(&path, parts.parse().unwrap(), Some(*delimiter));
        fs::remove_dir_all(directory).unwrap();
    }
}

#[test]
fn delimiter_hex_partitions_multibyte_records() {
    let cases: &[(&str, &[u8], &str, &[u8])] = &[
        ("crlf", b"a\r\nb\r\nc\r\nd\r\n", "2", b"\r\n"),
        (
            "double_crlf",
            b"head\r\n\r\nbody\r\n\r\ntail\r\n\r\n",
            "2",
            b"\r\n\r\n",
        ),
        (
            "embedded_nul_pair",
            b"a\x00\x01b\x00\x01c\x00\x01",
            "2",
            b"\x00\x01",
        ),
        ("no_delimiter", b"abcdef", "4", b"\r\n"),
        ("longer_than_file", b"abc", "4", b"abcdef"),
        ("empty", b"", "4", b"\r\n"),
    ];

    for (label, contents, parts, delimiter) in cases {
        let hex: String = delimiter.iter().map(|byte| format!("{byte:02x}")).collect();
        let (directory, path) = write_fixture(label, OsString::from("records.log"), contents);
        assert_partition_hex_oracle(&path, parts, &hex, delimiter);

        // Worker projection holds for multi-byte delimiters too.
        let full = run_partition_hex(&path, parts, &hex, None);
        let ranges = parse_ranges(&full.stdout);
        for (worker, _) in ranges.iter().enumerate() {
            let selected = run_partition_hex(&path, parts, &hex, Some(worker));
            assert!(selected.status.success());
            let expected = format!(
                "{}\t{}\t{}\t{}\n",
                ranges[worker].0, ranges[worker].1, ranges[worker].2, ranges[worker].3
            );
            assert_eq!(
                String::from_utf8(selected.stdout).unwrap(),
                expected,
                "worker {worker} was not the exact projection"
            );
        }
        fs::remove_dir_all(directory).unwrap();
    }
}

#[test]
fn delimiter_hex_single_byte_matches_delimiter_byte() {
    let (directory, path) = write_fixture(
        "hex_byte_equivalence",
        OsString::from("records.txt"),
        b"one\ntwo\nthree\n",
    );
    let byte = run_partition(&path, "8", Some(0x0A), None);
    let hex = run_partition_hex(&path, "8", "0a", None);
    let upper_hex = run_partition_hex(&path, "8", "0A", None);
    assert!(byte.status.success() && hex.status.success() && upper_hex.status.success());
    assert_eq!(hex.stdout, byte.stdout);
    assert_eq!(upper_hex.stdout, byte.stdout);
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn delimiter_hex_rejects_invalid_forms() {
    let (directory, path) = write_fixture(
        "hex_invalid",
        OsString::from("records.txt"),
        b"one\ntwo\nthree\n",
    );
    for hex in ["", "0", "0d0", "0x0a", "zz", "0d 0a", "-1"] {
        let output = run_partition_hex(&path, "2", hex, None);
        assert!(
            !output.status.success(),
            "hex `{hex}` unexpectedly succeeded"
        );
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(
            stderr.contains("--delimiter-hex"),
            "stderr does not name the option: {stderr}"
        );
    }

    // The two delimiter options are mutually exclusive.
    let arguments = [
        OsString::from("partition"),
        path.as_os_str().to_owned(),
        OsString::from("--parts"),
        OsString::from("2"),
        OsString::from("--delimiter-byte"),
        OsString::from("10"),
        OsString::from("--delimiter-hex"),
        OsString::from("0d0a"),
    ];
    let argument_refs: Vec<&OsStr> = arguments.iter().map(OsString::as_os_str).collect();
    let output = run(&argument_refs);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("duplicate delimiter option"),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // The two delimiter options are mutually exclusive for `partition-files` too.
    let both_arguments = [
        OsString::from("partition-files"),
        OsString::from("--parts"),
        OsString::from("2"),
        OsString::from("--delimiter-byte"),
        OsString::from("10"),
        OsString::from("--delimiter-hex"),
        OsString::from("0d0a"),
        path.as_os_str().to_owned(),
    ];
    let both_refs: Vec<&OsStr> = both_arguments.iter().map(OsString::as_os_str).collect();
    let both_output = run(&both_refs);
    assert!(!both_output.status.success());
    assert!(both_output.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&both_output.stderr).contains("duplicate delimiter option"),
        "stderr: {}",
        String::from_utf8_lossy(&both_output.stderr)
    );

    // `partition-files` accepts `--delimiter-hex` (multi-byte coverage lives
    // in `tests/cli_partition_files.rs`); it must succeed here.
    let files_arguments = [
        OsString::from("partition-files"),
        OsString::from("--parts"),
        OsString::from("2"),
        OsString::from("--delimiter-hex"),
        OsString::from("0d0a"),
        path.as_os_str().to_owned(),
    ];
    let files_refs: Vec<&OsStr> = files_arguments.iter().map(OsString::as_os_str).collect();
    let files_output = run(&files_refs);
    assert!(
        files_output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&files_output.stderr)
    );
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn cr_delimiter_is_single_byte_not_crlf() {
    let (directory, path) = write_fixture(
        "crlf_semantics",
        OsString::from("records-ä.txt"),
        b"a\r\nb\r\nc\r\n",
    );
    let output = run_partition(&path, "2", Some(0x0D), None);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let ranges = parse_ranges(&output.stdout);
    assert_eq!(ranges.len(), 2);
    assert_eq!(ranges[0].2, 5);
    let source = fs::read(&path).unwrap();
    assert_eq!(source[ranges[0].2 - 1], 0x0D);
    assert_eq!(source[ranges[0].2], 0x0A);
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn supports_paths_with_spaces_and_non_ascii_characters() {
    let (directory, path) = write_fixture(
        "path",
        OsString::from("records with space-ä.jsonl"),
        b"first\nsecond\nthird\n",
    );
    assert_partition_oracle(&path, "2", Some(2));
    assert_worker_projection_oracle(&path, 2, None);
    fs::remove_dir_all(directory).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn supports_non_utf8_linux_paths() {
    use std::os::unix::ffi::OsStringExt;

    let (directory, path) = write_fixture(
        "non_utf8_path",
        OsString::from_vec(b"records-\xff.jsonl".to_vec()),
        b"first\nsecond\n",
    );
    assert_partition_oracle(&path, "2", None);
    assert_worker_projection_oracle(&path, 2, None);
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn reports_invalid_invocations_to_stderr() {
    let cases: &[&[&str]] = &[
        &[],
        &["partition"],
        &["partition", "records.jsonl"],
        &["partition", "records.jsonl", "--parts", "nope"],
        &["partition", "records.jsonl", "--parts", "0"],
        &["partition", "records.jsonl", "--parts", "1", "--parts", "2"],
        &[
            "partition",
            "records.jsonl",
            "--parts",
            "1",
            "--delimiter-byte",
        ],
        &[
            "partition",
            "records.jsonl",
            "--parts",
            "1",
            "--delimiter-byte",
            "nope",
        ],
        &[
            "partition",
            "records.jsonl",
            "--parts",
            "1",
            "--delimiter-byte",
            "-1",
        ],
        &[
            "partition",
            "records.jsonl",
            "--parts",
            "1",
            "--delimiter-byte",
            "256",
        ],
        &[
            "partition",
            "records.jsonl",
            "--parts",
            "1",
            "--delimiter-byte",
            "0x0a",
        ],
        &[
            "partition",
            "records.jsonl",
            "--parts",
            "1",
            "--delimiter-byte",
            "10",
            "--delimiter-byte",
            "10",
        ],
        &["partition", "records.jsonl", "--parts", "1", "--worker"],
        &[
            "partition",
            "records.jsonl",
            "--parts",
            "1",
            "--worker",
            "nope",
        ],
        &[
            "partition",
            "records.jsonl",
            "--parts",
            "1",
            "--worker",
            "-1",
        ],
        &[
            "partition",
            "records.jsonl",
            "--parts",
            "1",
            "--worker",
            "0",
            "--worker",
            "0",
        ],
        &[
            "partition",
            "records.jsonl",
            "--parts",
            "8",
            "--worker",
            "8",
        ],
        &[
            "partition",
            "records.jsonl",
            "--parts",
            "8",
            "--worker",
            "9",
        ],
        &[
            "partition",
            "records.jsonl",
            "--parts",
            "8",
            "--worker",
            "3/8",
        ],
        &["partition", "records.jsonl", "--parts", "1", "extra"],
    ];
    for case in cases {
        let arguments: Vec<_> = case.iter().map(std::ffi::OsStr::new).collect();
        let output = run(&arguments);
        assert!(
            !output.status.success(),
            "case unexpectedly succeeded: {case:?}"
        );
        assert!(output.stdout.is_empty());
        assert!(!output.stderr.is_empty());
    }

    let nonexistent = run(&[
        std::ffi::OsStr::new("partition"),
        std::ffi::OsStr::new("definitely-not-a-real-file.jsonl"),
        std::ffi::OsStr::new("--parts"),
        std::ffi::OsStr::new("1"),
    ]);
    assert!(!nonexistent.status.success());
    assert!(nonexistent.stdout.is_empty());
    assert!(!nonexistent.stderr.is_empty());
}

#[test]
fn accepts_worker_before_parts() {
    let (directory, path) = write_fixture(
        "worker_order",
        OsString::from("records.jsonl"),
        b"a\nb\nc\nd\n",
    );
    let full = run(&[
        std::ffi::OsStr::new("partition"),
        path.as_os_str(),
        std::ffi::OsStr::new("--parts"),
        std::ffi::OsStr::new("4"),
    ]);
    let selected = run(&[
        std::ffi::OsStr::new("partition"),
        path.as_os_str(),
        std::ffi::OsStr::new("--worker"),
        std::ffi::OsStr::new("1"),
        std::ffi::OsStr::new("--parts"),
        std::ffi::OsStr::new("4"),
    ]);
    assert!(
        full.status.success(),
        "full stderr: {}",
        String::from_utf8_lossy(&full.stderr)
    );
    assert!(
        selected.status.success(),
        "selected stderr: {}",
        String::from_utf8_lossy(&selected.stderr)
    );
    let range = parse_ranges(&full.stdout)[1];
    assert_eq!(
        String::from_utf8(selected.stdout).unwrap(),
        format!("{}\t{}\t{}\t{}\n", range.0, range.1, range.2, range.3)
    );
    assert!(selected.stderr.is_empty());
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn extreme_parts_request_remains_bounded() {
    let (directory, path) =
        write_fixture("extreme_parts", OsString::from("records.jsonl"), b"a\nb\n");
    let parts = usize::MAX.to_string();
    let output = run(&[
        std::ffi::OsStr::new("partition"),
        path.as_os_str(),
        std::ffi::OsStr::new("--parts"),
        std::ffi::OsStr::new(&parts),
        std::ffi::OsStr::new("--worker"),
        std::ffi::OsStr::new("0"),
    ]);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    assert_eq!(parse_ranges(&output.stdout), vec![(0, 0, 2, 2)]);
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn help_and_version_are_available() {
    let help = run(&[std::ffi::OsStr::new("--help")]);
    assert!(help.status.success());
    assert!(help.stderr.is_empty());
    let help_text = String::from_utf8_lossy(&help.stdout);
    assert!(help_text.contains("Usage:"));
    assert!(help_text.contains("--delimiter-byte B"));
    assert!(help_text.contains("--delimiter-hex HEX"));
    assert!(help_text.contains("0..255"));
    assert!(help_text.contains("Raw byte framing only"));
    assert!(help_text.contains("Mutually exclusive with --delimiter-hex"));
    assert!(help_text.contains("Valid for `partition`, `partition-files`, and `tail`"));
    assert!(help_text.contains("End of options; treat all following arguments as FILE paths"));
    assert!(help_text.contains("--worker K"));
    assert!(help_text.contains("no actual partition K exists"));
    assert!(help_text.contains("--source MODE"));
    assert!(help_text.contains("--window BYTES"));

    let version = run(&[std::ffi::OsStr::new("--version")]);
    assert!(version.status.success());
    assert!(version.stderr.is_empty());
    assert!(String::from_utf8_lossy(&version.stdout).starts_with("mmap-chunker "));
}

#[test]
fn source_backends_emit_identical_ranges() {
    let (directory, path) = write_fixture(
        "source_parity",
        OsString::from("records.log"),
        b"alpha\r\nbeta\r\ngamma\r\ndelta\r\nepsilon\r\nzeta\r\n",
    );
    for hex in [None, Some("0d0a")] {
        let reference = match hex {
            Some(hex) => run_partition_hex(&path, "4", hex, None),
            None => run_partition(&path, "4", Some(0x0A), None),
        };
        assert!(
            reference.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&reference.stderr)
        );
        for source in ["mmap", "windowed", "pread"] {
            let output = run_partition_sourced(&path, "4", hex, source, None, None);
            assert!(
                output.status.success(),
                "source {source} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(output.stderr.is_empty());
            assert_eq!(
                output.stdout, reference.stdout,
                "source {source} diverged from mmap"
            );
            // Deterministic repeated planning per backend.
            let repeat = run_partition_sourced(&path, "4", hex, source, None, None);
            assert_eq!(
                output.stdout, repeat.stdout,
                "source {source} not deterministic"
            );
        }
        // Explicit small window still matches.
        let windowed = run_partition_sourced(&path, "4", hex, "windowed", Some("65536"), None);
        assert!(windowed.status.success());
        assert_eq!(windowed.stdout, reference.stdout);
        // Worker projection through the sourced path.
        let worker = run_partition_sourced(&path, "4", hex, "pread", None, Some(1));
        assert!(worker.status.success());
        let reference_worker = match hex {
            Some(hex) => run_partition_hex(&path, "4", hex, Some(1)),
            None => run_partition(&path, "4", Some(0x0A), Some(1)),
        };
        assert_eq!(worker.stdout, reference_worker.stdout);
    }
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn source_rejects_invalid_forms() {
    let (directory, path) = write_fixture(
        "source_invalid",
        OsString::from("records.txt"),
        b"one\ntwo\nthree\n",
    );
    // Unknown backend.
    let output = run_partition_sourced(&path, "2", None, "direct", None, None);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("--source"),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // --window without --source windowed.
    let output = run_partition_sourced(&path, "2", None, "pread", Some("65536"), None);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("--window"),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // --window below the 64 KiB minimum.
    let output = run_partition_sourced(&path, "2", None, "windowed", Some("1024"), None);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("--window"),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // Duplicate --source.
    let arguments = [
        OsString::from("partition"),
        path.as_os_str().to_owned(),
        OsString::from("--parts"),
        OsString::from("2"),
        OsString::from("--source"),
        OsString::from("mmap"),
        OsString::from("--source"),
        OsString::from("pread"),
    ];
    let argument_refs: Vec<&OsStr> = arguments.iter().map(OsString::as_os_str).collect();
    let output = run(&argument_refs);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("duplicate option `--source`"),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn partition_on_directory_reports_precise_refusal() {
    let directory = fixture_dir("refusal_dir");
    fs::create_dir_all(&directory).unwrap();
    let output = run_partition(&directory, "2", None, None);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("not a regular file"), "stderr: {stderr}");
    fs::remove_dir_all(directory).unwrap();
}
