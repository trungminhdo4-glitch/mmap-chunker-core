use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT_FIXTURE: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Row {
    worker: usize,
    source: usize,
    start: usize,
    end_exclusive: usize,
    length: usize,
}

fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_mmap-chunker")
}

fn write_sources(label: &str, contents: &[&[u8]]) -> (PathBuf, Vec<PathBuf>) {
    let sequence = NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed);
    let directory = std::env::temp_dir().join(format!(
        "mmap_chunker_cli_files_{label}_{}_{}",
        std::process::id(),
        sequence
    ));
    fs::create_dir_all(&directory).unwrap();
    let paths = contents
        .iter()
        .enumerate()
        .map(|(index, content)| {
            let path = directory.join(format!("source-{index}.dat"));
            fs::write(&path, content).unwrap();
            path
        })
        .collect();
    (directory, paths)
}

fn run_partition_files(paths: &[&Path], parts: usize, delimiter: Option<u8>) -> Output {
    let mut arguments = vec![
        OsString::from("partition-files"),
        OsString::from("--parts"),
        OsString::from(parts.to_string()),
    ];
    if let Some(delimiter) = delimiter {
        arguments.push(OsString::from("--delimiter-byte"));
        arguments.push(OsString::from(delimiter.to_string()));
    }
    arguments.extend(paths.iter().map(|path| path.as_os_str().to_owned()));
    Command::new(binary()).args(arguments).output().unwrap()
}

fn run_partition_files_hex(paths: &[&Path], parts: usize, hex: &str) -> Output {
    let mut arguments = vec![
        OsString::from("partition-files"),
        OsString::from("--parts"),
        OsString::from(parts.to_string()),
        OsString::from("--delimiter-hex"),
        OsString::from(hex),
    ];
    arguments.extend(paths.iter().map(|path| path.as_os_str().to_owned()));
    Command::new(binary()).args(arguments).output().unwrap()
}

fn parse_rows(stdout: &[u8]) -> Vec<Row> {
    let text = std::str::from_utf8(stdout).unwrap();
    text.lines()
        .enumerate()
        .map(|(line_number, line)| {
            let fields: Vec<_> = line.split('\t').collect();
            assert_eq!(
                fields.len(),
                5,
                "unexpected output line {line_number}: {line}"
            );
            Row {
                worker: fields[0].parse().unwrap(),
                source: fields[1].parse().unwrap(),
                start: fields[2].parse().unwrap(),
                end_exclusive: fields[3].parse().unwrap(),
                length: fields[4].parse().unwrap(),
            }
        })
        .collect()
}

fn is_record_boundary(data: &[u8], offset: usize, delimiter: u8) -> bool {
    offset == 0 || offset == data.len() || (offset > 0 && data[offset - 1] == delimiter)
}

fn is_record_boundary_pattern(data: &[u8], offset: usize, delimiter: &[u8]) -> bool {
    assert!(!delimiter.is_empty());
    offset == 0
        || offset == data.len()
        || (offset >= delimiter.len() && data[offset - delimiter.len()..offset] == delimiter[..])
}

fn assert_dataset_oracle(paths: &[PathBuf], parts: usize, delimiter: Option<u8>) -> Vec<Row> {
    let path_refs: Vec<_> = paths.iter().map(PathBuf::as_path).collect();
    let first = run_partition_files(&path_refs, parts, delimiter);
    assert!(
        first.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert!(first.stderr.is_empty());

    let second = run_partition_files(&path_refs, parts, delimiter);
    assert!(second.status.success());
    assert_eq!(
        first.stdout, second.stdout,
        "CLI output was not deterministic"
    );

    let delimiter = delimiter.unwrap_or(b'\n');
    let source_bytes: Vec<Vec<u8>> = paths.iter().map(|path| fs::read(path).unwrap()).collect();
    let expected: Vec<u8> = source_bytes.iter().flatten().copied().collect();
    let rows = parse_rows(&first.stdout);
    if expected.is_empty() {
        assert!(rows.is_empty(), "all-empty datasets must emit empty stdout");
        return rows;
    }
    assert!(!rows.is_empty());
    assert_eq!(rows[0].worker, 0);

    let mut cursors = vec![0usize; source_bytes.len()];
    let mut worker_bytes = Vec::new();
    let mut reconstructed = Vec::new();
    let mut previous_worker = 0;
    let mut previous_source = 0;
    for (row_index, row) in rows.iter().copied().enumerate() {
        if row_index > 0 {
            assert!(row.worker == previous_worker || row.worker == previous_worker + 1);
            if row.worker == previous_worker {
                assert!(row.source >= previous_source);
            }
        }
        assert!(row.source < source_bytes.len());
        let source = &source_bytes[row.source];
        assert!(row.start <= row.end_exclusive);
        assert!(row.end_exclusive <= source.len());
        assert_eq!(row.end_exclusive - row.start, row.length);
        assert!(is_record_boundary(source, row.start, delimiter));
        assert!(is_record_boundary(source, row.end_exclusive, delimiter));
        assert_eq!(
            row.start, cursors[row.source],
            "gap or overlap in source range"
        );
        cursors[row.source] = row.end_exclusive;
        reconstructed.extend_from_slice(&source[row.start..row.end_exclusive]);

        while worker_bytes.len() <= row.worker {
            worker_bytes.push(0);
        }
        worker_bytes[row.worker] += row.length;
        previous_worker = row.worker;
        previous_source = row.source;
    }

    for (source_index, (cursor, source)) in cursors.iter().zip(&source_bytes).enumerate() {
        assert_eq!(
            *cursor,
            source.len(),
            "source {source_index} was not covered exactly"
        );
    }
    assert_eq!(
        reconstructed, expected,
        "worker/source rows did not reconstruct dataset"
    );

    let ideal = expected.len() as f64 / worker_bytes.len() as f64;
    let max_worker = *worker_bytes.iter().max().unwrap();
    eprintln!(
        "partition-files balance: sources={} workers={} logical_bytes={} max_worker_bytes={} max_over_ideal={:.3}",
        paths.len(),
        worker_bytes.len(),
        expected.len(),
        max_worker,
        max_worker as f64 / ideal
    );
    rows
}

fn assert_dataset_oracle_pattern(
    paths: &[PathBuf],
    parts: usize,
    hex: &str,
    delimiter: &[u8],
) -> Vec<Row> {
    assert!(!delimiter.is_empty());
    let path_refs: Vec<_> = paths.iter().map(PathBuf::as_path).collect();
    let first = run_partition_files_hex(&path_refs, parts, hex);
    assert!(
        first.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert!(first.stderr.is_empty());

    let second = run_partition_files_hex(&path_refs, parts, hex);
    assert!(second.status.success());
    assert_eq!(
        first.stdout, second.stdout,
        "CLI output was not deterministic"
    );

    let source_bytes: Vec<Vec<u8>> = paths.iter().map(|path| fs::read(path).unwrap()).collect();
    let expected: Vec<u8> = source_bytes.iter().flatten().copied().collect();
    let rows = parse_rows(&first.stdout);
    if expected.is_empty() {
        assert!(rows.is_empty(), "all-empty datasets must emit empty stdout");
        return rows;
    }
    assert!(!rows.is_empty());
    assert_eq!(rows[0].worker, 0);

    let mut cursors = vec![0usize; source_bytes.len()];
    let mut reconstructed = Vec::new();
    let mut previous_worker = 0;
    let mut previous_source = 0;
    for (row_index, row) in rows.iter().copied().enumerate() {
        if row_index > 0 {
            assert!(row.worker == previous_worker || row.worker == previous_worker + 1);
            if row.worker == previous_worker {
                assert!(row.source >= previous_source);
            }
        }
        assert!(row.source < source_bytes.len());
        let source = &source_bytes[row.source];
        assert!(row.start <= row.end_exclusive);
        assert!(row.end_exclusive <= source.len());
        assert_eq!(row.end_exclusive - row.start, row.length);
        assert!(
            is_record_boundary_pattern(source, row.start, delimiter),
            "row start split a record: {row:?}"
        );
        assert!(
            is_record_boundary_pattern(source, row.end_exclusive, delimiter),
            "row end split a record: {row:?}"
        );
        assert_eq!(
            row.start, cursors[row.source],
            "gap or overlap in source range"
        );
        cursors[row.source] = row.end_exclusive;
        reconstructed.extend_from_slice(&source[row.start..row.end_exclusive]);
        previous_worker = row.worker;
        previous_source = row.source;
    }

    for (source_index, (cursor, source)) in cursors.iter().zip(&source_bytes).enumerate() {
        assert_eq!(
            *cursor,
            source.len(),
            "source {source_index} was not covered exactly"
        );
    }
    assert_eq!(
        reconstructed, expected,
        "worker/source rows did not reconstruct dataset"
    );
    rows
}

#[test]
fn reconstructs_ordered_jsonl_sources_and_allows_scatter_gather_rows() {
    let (directory, paths) = write_sources(
        "jsonl_scatter",
        &[
            b"{\"id\":1}\n",
            b"",
            b"{\"id\":2}\n{\"id\":3}\n{\"id\":4,\"p\":\"x\"}\n",
            b"{\"id\":5}\n",
        ],
    );
    let rows = assert_dataset_oracle(&paths, 3, None);

    let mut rows_per_worker = vec![0usize; rows.last().unwrap().worker + 1];
    for row in rows {
        rows_per_worker[row.worker] += 1;
    }
    assert!(
        rows_per_worker.iter().any(|count| *count > 1),
        "at least one worker should receive multiple source ranges or records"
    );
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn keeps_file_boundary_as_a_logical_partition_boundary() {
    let (directory, paths) = write_sources("file_boundary", &[b"a\n", b"b\n"]);
    let rows = assert_dataset_oracle(&paths, 2, None);
    assert_eq!(
        rows,
        vec![
            Row {
                worker: 0,
                source: 0,
                start: 0,
                end_exclusive: 2,
                length: 2,
            },
            Row {
                worker: 1,
                source: 1,
                start: 0,
                end_exclusive: 2,
                length: 2,
            },
        ]
    );
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn proves_empty_sources_no_final_delimiter_and_partition_count_edges() {
    let (directory, paths) = write_sources("all_empty", &[b"", b"", b""]);
    assert_dataset_oracle(&paths, 8, None);
    fs::remove_dir_all(directory).unwrap();

    let (directory, paths) = write_sources(
        "empty_edges",
        &[
            b"",
            b"",
            b"one\n",
            b"",
            b"",
            b"two\nthree",
            b"single record",
            b"",
        ],
    );
    assert_dataset_oracle(&paths, 1, None);
    let rows = assert_dataset_oracle(&paths, usize::MAX, None);
    assert!(
        rows.len() <= 5,
        "record alignment should collapse excess targets"
    );
    fs::remove_dir_all(directory).unwrap();

    let (directory, paths) = write_sources("giant_record", &[&[b'x'; 128], b"small\n"]);
    let rows = assert_dataset_oracle(&paths, 16, None);
    let worker_count = rows.last().unwrap().worker + 1;
    assert!(
        worker_count < 16,
        "a giant record must collapse worker targets"
    );
    fs::remove_dir_all(directory).unwrap();

    let huge_record = vec![b'x'; 2048];
    let (directory, paths) = write_sources("tiny_huge_tiny", &[b"a\n", &huge_record, b"z\n"]);
    assert_dataset_oracle(&paths, 8, None);
    fs::remove_dir_all(directory).unwrap();

    let (directory, paths) = write_sources("one_record", &[b"only record\n"]);
    let rows = assert_dataset_oracle(&paths, 8, None);
    assert_eq!(rows.len(), 1);
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn supports_binary_delimiters_and_duplicate_paths_as_distinct_sources() {
    let (directory, paths) =
        write_sources("binary", &[&[0x01, 0x00, 0xFE, 0x00, 0x02, 0x00, 0x03]]);
    assert_dataset_oracle(&paths, 4, Some(0));

    let duplicate_paths = vec![paths[0].clone(), paths[0].clone()];
    let rows = assert_dataset_oracle(&duplicate_paths, 3, Some(0));
    assert!(rows.iter().any(|row| row.source == 0));
    assert!(rows.iter().any(|row| row.source == 1));
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn rejects_empty_file_list_missing_paths_and_invalid_options() {
    let no_files = run_partition_files(&[], 2, None);
    assert!(!no_files.status.success());
    assert!(no_files.stdout.is_empty());
    assert!(!no_files.stderr.is_empty());

    let missing = PathBuf::from("definitely-not-a-real-source-file.jsonl");
    let missing_output = run_partition_files(&[&missing], 2, None);
    assert!(!missing_output.status.success());
    assert!(missing_output.stdout.is_empty());
    assert!(!missing_output.stderr.is_empty());

    let (directory, paths) = write_sources("invalid", &[b"a\n"]);
    let invalid_parts = Command::new(binary())
        .args([
            OsString::from("partition-files"),
            OsString::from("--parts"),
            OsString::from("0"),
            paths[0].as_os_str().to_owned(),
        ])
        .output()
        .unwrap();
    assert!(!invalid_parts.status.success());
    assert!(invalid_parts.stdout.is_empty());

    let invalid_delimiter = Command::new(binary())
        .args([
            OsString::from("partition-files"),
            OsString::from("--parts"),
            OsString::from("1"),
            OsString::from("--delimiter-byte"),
            OsString::from("256"),
            paths[0].as_os_str().to_owned(),
        ])
        .output()
        .unwrap();
    assert!(!invalid_delimiter.status.success());
    assert!(invalid_delimiter.stdout.is_empty());
    let unexpected_worker = Command::new(binary())
        .args([
            OsString::from("partition-files"),
            OsString::from("--parts"),
            OsString::from("1"),
            OsString::from("--worker"),
            OsString::from("0"),
            paths[0].as_os_str().to_owned(),
        ])
        .output()
        .unwrap();
    assert!(!unexpected_worker.status.success());
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn opens_all_sources_before_emitting_machine_readable_output() {
    let (directory, paths) = write_sources("atomic_open", &[b"first\n", b"second\n"]);
    let missing = directory.join("missing-middle.dat");
    let output = run_partition_files(&[&paths[0], &paths[1], &missing], 3, None);

    assert!(!output.status.success());
    assert!(
        output.stdout.is_empty(),
        "open failures must not emit TSV rows"
    );
    assert!(!output.stderr.is_empty());
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn help_documents_the_multi_file_contract() {
    let output = Command::new(binary())
        .args([OsString::from("partition-files"), OsString::from("--help")])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let help = String::from_utf8_lossy(&output.stdout);
    assert!(help.contains("partition-files --parts N"));
    assert!(help.contains("worker<TAB>source<TAB>start<TAB>end_exclusive<TAB>length"));
    assert!(help.contains("ordered logical dataset"));
    assert!(help.contains("all-empty dataset succeeds"));
    assert!(help.contains("[--source MODE]"));
    assert!(help.contains("never hold more than one source open"));
}

#[test]
fn hex_crlf_partitions_records_across_sources() {
    let (directory, paths) = write_sources(
        "hex_crlf",
        &[
            b"row-1\r\nrow-2\r\n",
            b"",
            b"row-3\r\nrow-4\r\nrow-5\r\n",
            b"row-6\r\n",
        ],
    );
    let rows = assert_dataset_oracle_pattern(&paths, 3, "0d0a", b"\r\n");
    assert!(rows.iter().any(|row| row.source == 0));
    assert!(rows.iter().any(|row| row.source == 2));
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn hex_single_byte_matches_delimiter_byte_exactly() {
    let (directory, paths) =
        write_sources("hex_parity", &[b"one\ntwo\nthree\nfour\n", b"five\nsix\n"]);
    let path_refs: Vec<_> = paths.iter().map(PathBuf::as_path).collect();
    for parts in [1, 2, 3, 8] {
        let byte = run_partition_files(&path_refs, parts, Some(b'\n'));
        let hex = run_partition_files_hex(&path_refs, parts, "0a");
        let upper_hex = run_partition_files_hex(&path_refs, parts, "0A");
        assert!(byte.status.success() && hex.status.success() && upper_hex.status.success());
        assert_eq!(
            hex.stdout, byte.stdout,
            "hex 0a diverged from --delimiter-byte 10 at parts={parts}"
        );
        assert_eq!(
            upper_hex.stdout, byte.stdout,
            "hex 0A diverged from --delimiter-byte 10 at parts={parts}"
        );
    }
    // NUL through hex takes the same single-byte path as --delimiter-byte 0.
    let (nul_directory, nul_paths) =
        write_sources("hex_nul_parity", &[&[0x01, 0x00, 0x02, 0x00, 0x03]]);
    let nul_refs: Vec<_> = nul_paths.iter().map(PathBuf::as_path).collect();
    let byte = run_partition_files(&nul_refs, 2, Some(0));
    let hex = run_partition_files_hex(&nul_refs, 2, "00");
    assert!(byte.status.success() && hex.status.success());
    assert_eq!(hex.stdout, byte.stdout);
    fs::remove_dir_all(directory).unwrap();
    fs::remove_dir_all(nul_directory).unwrap();
}

#[test]
fn hex_handles_overlapping_and_repeated_patterns() {
    // Overlapping pattern "AA": occurrences at 1, 4, 7 in "aAAbAAcAA".
    // Targets 3 and 6 already follow a complete pattern, so both are
    // accepted exactly (mirrors the single-file exact-target rule).
    let (directory, paths) = write_sources("hex_overlap", &[b"aAAbAAcAA"]);
    let rows = assert_dataset_oracle_pattern(&paths, 3, "4141", b"AA");
    assert_eq!(
        rows,
        vec![
            Row {
                worker: 0,
                source: 0,
                start: 0,
                end_exclusive: 3,
                length: 3,
            },
            Row {
                worker: 1,
                source: 0,
                start: 3,
                end_exclusive: 6,
                length: 3,
            },
            Row {
                worker: 2,
                source: 0,
                start: 6,
                end_exclusive: 9,
                length: 3,
            },
        ]
    );
    fs::remove_dir_all(directory).unwrap();

    // Consecutive CRLF records and a missing trailing delimiter.
    let (directory, paths) =
        write_sources("hex_consecutive", &[b"\r\n\r\n\r\n", b"tail-no-delimiter"]);
    assert_dataset_oracle_pattern(&paths, 4, "0d0a", b"\r\n");
    fs::remove_dir_all(directory).unwrap();

    // Double-CRLF framing and a delimiter longer than a source.
    let (directory, paths) = write_sources(
        "hex_double_crlf",
        &[b"a\r\n\r\nb\r\n\r\n", b"\r\n", b"tiny"],
    );
    assert_dataset_oracle_pattern(&paths, 4, "0d0a0d0a", b"\r\n\r\n");
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn hex_handles_empty_giant_and_collapsed_targets() {
    let (directory, paths) = write_sources("hex_all_empty", &[b"", b"", b""]);
    assert_dataset_oracle_pattern(&paths, 8, "0d0a", b"\r\n");
    fs::remove_dir_all(directory).unwrap();

    let (directory, paths) = write_sources(
        "hex_empty_edges",
        &[b"", b"one\r\n", b"two\r\nthree", b"single record"],
    );
    assert_dataset_oracle_pattern(&paths, 1, "0d0a", b"\r\n");
    let rows = assert_dataset_oracle_pattern(&paths, usize::MAX, "0d0a", b"\r\n");
    assert!(
        rows.len() <= 5,
        "record alignment should collapse excess targets"
    );
    fs::remove_dir_all(directory).unwrap();

    let giant_record = vec![b'x'; 2048];
    let (directory, paths) = write_sources("hex_giant", &[b"a\r\n", &giant_record, b"z\r\n"]);
    let rows = assert_dataset_oracle_pattern(&paths, 16, "0d0a", b"\r\n");
    let worker_count = rows.last().unwrap().worker + 1;
    assert!(
        worker_count < 16,
        "a giant record must collapse worker targets"
    );
    fs::remove_dir_all(directory).unwrap();

    // Duplicate paths stay distinct sources under a hex delimiter.
    let (directory, paths) = write_sources("hex_duplicate", &[b"k\r\nv\r\n"]);
    let duplicates = vec![paths[0].clone(), paths[0].clone()];
    let rows = assert_dataset_oracle_pattern(&duplicates, 3, "0d0a", b"\r\n");
    assert!(rows.iter().any(|row| row.source == 0));
    assert!(rows.iter().any(|row| row.source == 1));
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn hex_rejects_invalid_forms_and_conflicts() {
    let (directory, paths) = write_sources("hex_invalid", &[b"a\r\nb\r\n"]);
    let path_refs: Vec<_> = paths.iter().map(PathBuf::as_path).collect();
    for hex in ["", "0", "0d0", "0x0a", "zz", "0d 0a", "-1"] {
        let output = run_partition_files_hex(&path_refs, 2, hex);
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

    let both = Command::new(binary())
        .args([
            OsString::from("partition-files"),
            OsString::from("--parts"),
            OsString::from("2"),
            OsString::from("--delimiter-byte"),
            OsString::from("10"),
            OsString::from("--delimiter-hex"),
            OsString::from("0d0a"),
            paths[0].as_os_str().to_owned(),
        ])
        .output()
        .unwrap();
    assert!(!both.status.success());
    assert!(both.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&both.stderr).contains("duplicate delimiter option"),
        "stderr: {}",
        String::from_utf8_lossy(&both.stderr)
    );

    let duplicate_hex = Command::new(binary())
        .args([
            OsString::from("partition-files"),
            OsString::from("--parts"),
            OsString::from("2"),
            OsString::from("--delimiter-hex"),
            OsString::from("0d0a"),
            OsString::from("--delimiter-hex"),
            OsString::from("0a"),
            paths[0].as_os_str().to_owned(),
        ])
        .output()
        .unwrap();
    assert!(!duplicate_hex.status.success());
    assert!(duplicate_hex.stdout.is_empty());
    fs::remove_dir_all(directory).unwrap();
}

fn run_partition_files_sourced(
    paths: &[&Path],
    parts: usize,
    delimiter_byte: Option<u8>,
    delimiter_hex: Option<&str>,
    source: &str,
    window: Option<usize>,
) -> Output {
    assert!(delimiter_byte.is_some() != delimiter_hex.is_some());
    let mut arguments = vec![
        OsString::from("partition-files"),
        OsString::from("--parts"),
        OsString::from(parts.to_string()),
    ];
    match (delimiter_byte, delimiter_hex) {
        (Some(delimiter), None) => {
            arguments.push(OsString::from("--delimiter-byte"));
            arguments.push(OsString::from(delimiter.to_string()));
        }
        (None, Some(hex)) => {
            arguments.push(OsString::from("--delimiter-hex"));
            arguments.push(OsString::from(hex));
        }
        _ => unreachable!("exactly one delimiter form is required"),
    }
    arguments.push(OsString::from("--source"));
    arguments.push(OsString::from(source));
    if let Some(window) = window {
        arguments.push(OsString::from("--window"));
        arguments.push(OsString::from(window.to_string()));
    }
    arguments.extend(paths.iter().map(|path| path.as_os_str().to_owned()));
    Command::new(binary()).args(arguments).output().unwrap()
}

/// Differential contract: a sourced run must emit byte-identical stdout to
/// the default mmap engine for the same inputs. Oracle properties of the
/// shared output are validated through the existing mmap oracles.
fn assert_sourced_matches_mmap(
    paths: &[PathBuf],
    parts: usize,
    delimiter_byte: Option<u8>,
    delimiter_hex: Option<&str>,
    hex_bytes: Option<&[u8]>,
    source: &str,
    window: Option<usize>,
) {
    let path_refs: Vec<_> = paths.iter().map(PathBuf::as_path).collect();
    let expected = match (delimiter_byte, delimiter_hex) {
        (Some(delimiter), None) => run_partition_files(&path_refs, parts, Some(delimiter)),
        (None, Some(hex)) => run_partition_files_hex(&path_refs, parts, hex),
        _ => unreachable!("exactly one delimiter form is required"),
    };
    assert!(expected.status.success());
    let got = run_partition_files_sourced(
        &path_refs,
        parts,
        delimiter_byte,
        delimiter_hex,
        source,
        window,
    );
    assert!(
        got.status.success(),
        "source={source} window={window:?} stderr: {}",
        String::from_utf8_lossy(&got.stderr)
    );
    assert!(got.stderr.is_empty());
    assert_eq!(
        got.stdout, expected.stdout,
        "source={source} window={window:?} diverged from mmap"
    );
    match (delimiter_byte, delimiter_hex, hex_bytes) {
        (Some(delimiter), None, None) => {
            assert_dataset_oracle(paths, parts, Some(delimiter));
        }
        (None, Some(hex), Some(delimiter)) => {
            assert_dataset_oracle_pattern(paths, parts, hex, delimiter);
        }
        _ => unreachable!("hex runs require the decoded delimiter"),
    }
}

#[test]
fn sourced_backends_match_mmap_across_corpora() {
    let (directory, paths) = write_sources(
        "sourced_jsonl",
        &[
            b"{\"id\":1}\n{\"id\":2}\n",
            b"",
            b"{\"id\":3}\n{\"id\":4,\"p\":\"x\"}\n{\"id\":5}\n",
            b"tail-no-delimiter",
        ],
    );
    let (binary_directory, binary_paths) =
        write_sources("sourced_nul", &[&[0x01, 0x00, 0xFE, 0x00, 0x02]]);
    let (crlf_directory, crlf_paths) = write_sources(
        "sourced_crlf",
        &[b"row-1\r\nrow-2\r\n", b"", b"row-3\r\nrow-4\r\n"],
    );

    // `--window` is only valid with `--source windowed`; pread always
    // runs without it.
    for (source, window) in [
        ("windowed", None),
        ("windowed", Some(65536)),
        ("pread", None),
    ] {
        assert_sourced_matches_mmap(&paths, 4, Some(b'\n'), None, None, source, window);
        assert_sourced_matches_mmap(&binary_paths, 3, Some(0), None, None, source, window);
        assert_sourced_matches_mmap(
            &crlf_paths,
            3,
            None,
            Some("0d0a"),
            Some(b"\r\n"),
            source,
            window,
        );
    }
    // Explicit `--source mmap` takes the legacy engine path and matches the
    // default invocation exactly.
    let path_refs: Vec<_> = paths.iter().map(PathBuf::as_path).collect();
    let implicit = run_partition_files(&path_refs, 4, None);
    let explicit = run_partition_files_sourced(&path_refs, 4, None, Some("0a"), "mmap", None);
    assert!(implicit.status.success() && explicit.status.success());
    assert_eq!(explicit.stdout, implicit.stdout);

    fs::remove_dir_all(directory).unwrap();
    fs::remove_dir_all(binary_directory).unwrap();
    fs::remove_dir_all(crlf_directory).unwrap();
}

#[test]
fn sourced_handles_window_straddling_and_long_delimiters() {
    // CRLF split exactly across the 64 KiB window edge with a minimum window.
    let edge = 65536usize;
    let mut straddle = vec![0u8; 0];
    straddle.extend_from_slice(&b"ab\r\n".repeat((edge - 1) / 4));
    straddle.resize(edge - 1, b'x');
    straddle.extend_from_slice(b"\r\ntail\r\n");
    assert_eq!(&straddle[edge - 1..edge + 1], b"\r\n");
    let (directory, paths) = write_sources("sourced_straddle", &[&straddle]);
    for (source, window) in [("windowed", Some(65536)), ("pread", None)] {
        assert_sourced_matches_mmap(&paths, 4, None, Some("0d0a"), Some(b"\r\n"), source, window);
    }
    fs::remove_dir_all(directory).unwrap();

    // 200-byte delimiter: longer than any adaptive initial probe and far
    // beyond a single tiny read.
    let long_pattern = [b'A'; 199];
    let mut long_delimiter = long_pattern.to_vec();
    long_delimiter.push(b'\n');
    assert_eq!(long_delimiter.len(), 200);
    let mut long_body = Vec::new();
    for _ in 0..6 {
        long_body.extend_from_slice(&long_delimiter);
    }
    long_body.extend_from_slice(b"tail");
    let long_hex: String = long_delimiter.iter().map(|b| format!("{b:02x}")).collect();
    let (directory, paths) = write_sources("sourced_long", &[&long_body]);
    for (source, window) in [("windowed", Some(65536)), ("pread", None)] {
        assert_sourced_matches_mmap(
            &paths,
            3,
            None,
            Some(&long_hex),
            Some(&long_delimiter),
            source,
            window,
        );
    }
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn sourced_rejects_invalid_source_and_window_options() {
    let (directory, paths) = write_sources("sourced_invalid", &[b"a\nb\n"]);
    let path_refs: Vec<_> = paths.iter().map(PathBuf::as_path).collect();

    // `--window` requires `--source windowed`, for every other mode.
    for mode in ["mmap", "pread"] {
        let output = Command::new(binary())
            .args([
                OsString::from("partition-files"),
                OsString::from("--parts"),
                OsString::from("2"),
                OsString::from("--source"),
                OsString::from(mode),
                OsString::from("--window"),
                OsString::from("65536"),
                paths[0].as_os_str().to_owned(),
            ])
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("`--window` requires `--source windowed`"),
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let _ = path_refs;

    // Below-minimum, non-numeric, unknown, duplicate, and missing values.
    let bad_options: Vec<Vec<OsString>> = vec![
        vec![
            OsString::from("--source"),
            OsString::from("windowed"),
            OsString::from("--window"),
            OsString::from("1000"),
        ],
        vec![
            OsString::from("--source"),
            OsString::from("windowed"),
            OsString::from("--window"),
            OsString::from("nope"),
        ],
        vec![OsString::from("--source"), OsString::from("mmapx")],
        vec![
            OsString::from("--source"),
            OsString::from("pread"),
            OsString::from("--source"),
            OsString::from("mmap"),
        ],
        vec![
            OsString::from("--source"),
            OsString::from("windowed"),
            OsString::from("--window"),
            OsString::from("65536"),
            OsString::from("--window"),
            OsString::from("131072"),
        ],
        vec![OsString::from("--source")],
        vec![
            OsString::from("--source"),
            OsString::from("windowed"),
            OsString::from("--window"),
        ],
    ];
    for options in bad_options {
        let mut arguments = vec![
            OsString::from("partition-files"),
            OsString::from("--parts"),
            OsString::from("2"),
        ];
        arguments.extend(options);
        arguments.push(paths[0].as_os_str().to_owned());
        let output = Command::new(binary()).args(arguments).output().unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(!output.stderr.is_empty());
    }
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn single_byte_accepts_exact_target_boundaries() {
    // Every ideal target (2, 4, 6) of this 8-byte fixture already follows
    // a newline, so all three must be accepted exactly — mirroring the
    // slice oracle (scanner::find_partition_boundaries) and the
    // multi-byte CLI path. Previously the single-byte paths skipped the
    // check and collapsed to two ranges.
    let (directory, paths) = write_sources("single_byte_exact", &[b"a\nb\nc\nd\n"]);
    let path_refs: Vec<_> = paths.iter().map(PathBuf::as_path).collect();
    let expected = vec![
        Row {
            worker: 0,
            source: 0,
            start: 0,
            end_exclusive: 2,
            length: 2,
        },
        Row {
            worker: 1,
            source: 0,
            start: 2,
            end_exclusive: 4,
            length: 2,
        },
        Row {
            worker: 2,
            source: 0,
            start: 4,
            end_exclusive: 6,
            length: 2,
        },
        Row {
            worker: 3,
            source: 0,
            start: 6,
            end_exclusive: 8,
            length: 2,
        },
    ];
    for mode in ["mmap", "windowed", "pread"] {
        let output = run_partition_files_sourced(&path_refs, 4, Some(b'\n'), None, mode, None);
        assert!(
            output.status.success(),
            "mode={mode} stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            parse_rows(&output.stdout),
            expected,
            "mode={mode} diverged on exact-target fixture"
        );
    }
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn single_file_and_files_agree_on_exact_targets() {
    // Cross-surface differential: `partition` (library oracle) and
    // `partition-files` must emit identical byte coverage for one file.
    let (directory, paths) = write_sources("single_vs_files", &[b"a\nb\nc\nd\n"]);
    let single = Command::new(binary())
        .args([
            OsString::from("partition"),
            paths[0].as_os_str().to_owned(),
            OsString::from("--parts"),
            OsString::from("4"),
        ])
        .output()
        .unwrap();
    assert!(single.status.success());
    let single_ranges: Vec<(usize, usize)> = std::str::from_utf8(&single.stdout)
        .unwrap()
        .lines()
        .map(|line| {
            let fields: Vec<_> = line.split('\t').collect();
            assert_eq!(fields.len(), 4, "unexpected partition line: {line}");
            (fields[1].parse().unwrap(), fields[2].parse().unwrap())
        })
        .collect();
    assert_eq!(single_ranges, vec![(0, 2), (2, 4), (4, 6), (6, 8)]);

    let path_refs: Vec<_> = paths.iter().map(PathBuf::as_path).collect();
    for mode in ["mmap", "windowed", "pread"] {
        let output = run_partition_files_sourced(&path_refs, 4, Some(b'\n'), None, mode, None);
        assert!(output.status.success());
        let files_ranges: Vec<(usize, usize)> = parse_rows(&output.stdout)
            .iter()
            .map(|row| (row.start, row.end_exclusive))
            .collect();
        assert_eq!(
            files_ranges, single_ranges,
            "mode={mode}: partition-files disagrees with partition"
        );
    }
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn sourced_refuses_directories_with_mmap_parity() {
    let (directory, paths) = write_sources("sourced_dir_refusal", &[b"a\nb\nc\nd\n"]);
    let subdir = directory.join("nested_dir");
    fs::create_dir_all(&subdir).unwrap();

    // Regression: previously `partition-files --source pread|windowed`
    // only called `fs::metadata` in Phase 1 and never checked regular-file
    // eligibility, so passing a directory alone (or with `--parts 1`, or
    // alongside a regular file) silently succeeded while `--source mmap`
    // failed closed.
    let dir_only = [subdir.as_path()];
    let mixed = [subdir.as_path(), paths[0].as_path()];

    for mode in ["mmap", "windowed", "pread"] {
        for parts in [1usize, 4] {
            for input in [&dir_only[..], &mixed[..]] {
                let output =
                    run_partition_files_sourced(input, parts, Some(b'\n'), None, mode, None);
                assert!(
                    !output.status.success(),
                    "mode={mode} parts={parts} input={input:?} unexpectedly accepted a directory"
                );
                assert!(
                    output.stdout.is_empty(),
                    "mode={mode} emitted stdout despite directory error"
                );
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert!(
                    stderr.contains("not a regular file"),
                    "mode={mode} parts={parts} stderr did not report non-regular file: {stderr}"
                );
            }
        }
    }

    fs::remove_dir_all(directory).unwrap();
}
