pub mod ffi;
pub mod mmap;
pub mod pin;
pub mod scanner;
pub mod source;

mod plan;

pub use ffi::{
    CChunkView, CEngineHandle, CPartitionRange, ABI_VERSION, CAP_CONFIGURABLE_DELIMITER,
    CAP_ERROR_STRINGS, CAP_FILE_PIN, CAP_FIXED_SIZE_CHUNKING, CAP_MULTI_BYTE_DELIMITER,
    CAP_MULTI_BYTE_PARTITIONING, CAP_RECORD_PARTITIONING, CAP_WINDOWED_PLANNING, CAP_ZERO_COPY,
    SOURCE_MODE_MMAP, SOURCE_MODE_PREAD, SOURCE_MODE_WINDOWED,
};
pub use mmap::MmapFile;
pub use pin::{
    FileIdentity, PinMismatch, PinMismatchKind, PinnedFile, PIN_ALL, PIN_IDENTITY, PIN_MTIME,
    PIN_SIZE,
};
pub use scanner::find_tail_record_boundaries;
pub use scanner::ChunkCursor;
pub use scanner::PatternChunkCursor;
pub use source::{
    plan_tail_boundaries, plan_tail_ranges, MmapSource, PlannerOptions, PreadSource, SourceMode,
    WindowedMmapSource, DEFAULT_SCAN_BUFFER_BYTES, DEFAULT_WINDOW_BYTES, MIN_WINDOW_BYTES,
};

use std::io;
use std::path::Path;

use plan::ChunkPlan;

/// Safe Rust interface for memory-mapped file chunking.
///
/// Wraps [`MmapFile`] with a chunk-layout state machine supporting
/// three scan modes: delimited, fixed-size, and record-aligned
/// partition planning.
///
/// # Safety
///
/// The constructor [`MmapChunker::open`] is `unsafe` because
/// file-backed memory mappings can violate Rust's `&[u8]` immutability
/// guarantee if the underlying file is mutated concurrently. Every
/// other method on this type is safe after construction.
///
/// # Example
///
/// ```no_run
/// use std::io;
/// # fn main() -> io::Result<()> {
/// let mut file = unsafe {
///     mmap_chunker_core::MmapChunker::open("records.jsonl")?
/// };
/// let count = file.scan_delimited(64 * 1024, b'\n');
/// for i in 0..count {
///     if let Some(chunk) = file.get_chunk(i) {
///         let _data: &[u8] = chunk;
///     }
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Debug)]
pub struct MmapChunker {
    mmap: MmapFile,
    plan: ChunkPlan,
    pinned: Option<PinnedFile>,
    pin_error: Option<PinMismatch>,
}

impl MmapChunker {
    /// Open and memory-map the file at `path` for read-only chunked
    /// access.
    ///
    /// Accepts any type that converts to `Path` (`&str`, `&Path`,
    /// `PathBuf`, `&OsStr`). On Windows the path is encoded as UTF-16
    /// directly; on Unix the raw OS path bytes are used.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the backing file is not modified,
    /// truncated, deleted, or otherwise invalidated for the entire
    /// lifetime of this `MmapChunker` and all `&[u8]` slices derived
    /// from it (via [`get_chunk`](Self::get_chunk) or
    /// [`as_bytes`](Self::as_bytes)).
    ///
    /// Concurrent file mutation by any process — including the calling
    /// process — violates the immutability guarantee of `&[u8]` and is
    /// Rust undefined behavior.
    ///
    /// On POSIX systems, another process may freely open the same file
    /// for writing. Use external synchronization (file locks,
    /// snapshots, or immutable files) to satisfy this contract. On
    /// Windows, `FILE_SHARE_READ` prevents other processes from
    /// opening the file for writing, but same-process mutation remains
    /// possible.
    pub unsafe fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let mmap = MmapFile::open_path(path)?;
        Ok(Self {
            mmap,
            plan: ChunkPlan::empty(),
            pinned: None,
            pin_error: None,
        })
    }

    /// Open and memory-map the file at `path` with file-identity pinning.
    ///
    /// Snapshots the path identity via [`PinnedFile::capture`] (size, mtime,
    /// plus the Unix `dev/ino` key; size+mtime fallback on Windows/other
    /// targets) using `std::fs::metadata`. `flags`
    /// selects which classes are enforced (`PIN_SIZE` / `PIN_IDENTITY` /
    /// `PIN_MTIME` from [`crate::pin`]); `0` means all. Unknown flag bits
    /// fail closed with [`io::ErrorKind::InvalidInput`].
    ///
    /// Snapshot and mapping are separate path-based steps: a swap landing
    /// between capture and map is caught at the first gated scan/plan call.
    ///
    /// Every subsequent [`scan_delimited`](Self::scan_delimited),
    /// [`scan_fixed`](Self::scan_fixed),
    /// [`scan_delimited_pattern`](Self::scan_delimited_pattern),
    /// [`partition_records`](Self::partition_records), and
    /// [`partition_records_pattern`](Self::partition_records_pattern) call
    /// revalidates the live path first. On mismatch the plan is reset to
    /// empty, the call returns `0`, and the mismatch is stashed for
    /// [`take_pin_error`](Self::take_pin_error) / [`pin_status`](Self::pin_status).
    /// `get_chunk` and the streaming cursors deliberately do NOT revalidate
    /// (hot path; a scan must precede any read, so the scan gate suffices).
    ///
    /// # Safety
    ///
    /// Same contract as [`open`](Self::open). Pinning is a fail-closed
    /// trip-wire, not a substitute for the immutability obligation: it
    /// detects visible rotation/replacement/truncation/mtime jumps via
    /// re-stat, but a same-size/same-mtime/same-key swap is undecidable by
    /// stat alone (hash-anchoring is future work).
    pub unsafe fn open_pinned(path: impl AsRef<Path>, flags: u32) -> io::Result<Self> {
        let pinned = PinnedFile::capture(path.as_ref(), flags)?;
        let mmap = MmapFile::open_path(path)?;
        Ok(Self {
            mmap,
            plan: ChunkPlan::empty(),
            pinned: Some(pinned),
            pin_error: None,
        })
    }

    /// Take the stashed pin mismatch from the last scan/plan call, if any.
    ///
    /// Scan/plan functions keep their `usize` signatures and cannot
    /// propagate the mismatch directly, so on mismatch they reset the plan
    /// to empty, return `0`, and stash the [`PinMismatch`] here. A
    /// successful revalidation clears the stash.
    pub fn take_pin_error(&mut self) -> Option<PinMismatch> {
        self.pin_error.take()
    }

    /// Peek at the stashed pin mismatch without taking it.
    ///
    /// Returns `Ok(())` when no mismatch is stashed (unpinned handles are
    /// always `Ok`). Reflects the last scan/plan revalidation, not a live
    /// re-stat; call a scan to refresh after an external change.
    pub fn pin_status(&self) -> Result<(), &PinMismatch> {
        match &self.pin_error {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    /// Revalidate the pin (when present) before a scan/plan call.
    ///
    /// On mismatch resets the plan to empty, stashes the error, and returns
    /// `false` so the caller can return `0` early. On success clears any
    /// prior stash and returns `true`.
    fn check_pinned(&mut self) -> bool {
        match &self.pinned {
            None => true,
            Some(pinned) => match pinned.revalidate() {
                Ok(()) => {
                    self.pin_error = None;
                    true
                }
                Err(err) => {
                    self.plan = ChunkPlan::empty();
                    self.pin_error = Some(err);
                    false
                }
            },
        }
    }

    /// Returns the number of chunks in the current layout.
    ///
    /// Returns 0 if no scan has been performed or if the file is empty.
    #[inline]
    pub fn chunk_count(&self) -> usize {
        self.plan.len()
    }

    /// Scan the file with the given approximate chunk size and
    /// single-byte delimiter.
    ///
    /// Chunk boundaries are placed at or after each `chunk_size`
    /// interval, snapped to the next occurrence of `delimiter`.
    /// The last chunk extends to EOF.
    ///
    /// Replaces any previous layout. Returns the number of chunks.
    ///
    /// When opened via [`open_pinned`](Self::open_pinned), revalidates the
    /// pin first; on mismatch resets the plan to empty, stashes the error
    /// (see [`take_pin_error`](Self::take_pin_error)), and returns `0`.
    pub fn scan_delimited(&mut self, chunk_size: usize, delimiter: u8) -> usize {
        if !self.check_pinned() {
            return 0;
        }
        let data = self.mmap.as_bytes();
        if data.is_empty() {
            self.plan = ChunkPlan::empty();
            return 0;
        }
        let chunks = scanner::find_chunk_boundaries(data, chunk_size, delimiter);
        self.plan = ChunkPlan::from_ranges(chunks);
        self.plan.len()
    }

    /// Partition the file into sequential fixed-size chunks.
    ///
    /// Chunks are at exact `chunk_size` intervals with the last chunk
    /// potentially shorter at EOF. No delimiter scanning.
    ///
    /// Replaces any previous layout. Returns the number of chunks.
    ///
    /// Pinned handles revalidate first (see [`scan_delimited`](Self::scan_delimited)).
    pub fn scan_fixed(&mut self, chunk_size: usize) -> usize {
        if !self.check_pinned() {
            return 0;
        }
        let file_len = self.mmap.len();
        self.plan = ChunkPlan::fixed(file_len, chunk_size);
        self.plan.len()
    }

    /// Plan record-aligned partition byte ranges for N-way parallel
    /// consumers.
    ///
    /// Computes approximately balanced byte ranges where every
    /// partition boundary falls on a record boundary (immediately
    /// after `delimiter`), ensuring no record is split.
    ///
    /// Actual partition count may be less than `num_partitions` if
    /// giant records span multiple ideal target positions.
    ///
    /// Replaces any previous layout. Returns the number of partitions.
    ///
    /// Pinned handles revalidate first (see [`scan_delimited`](Self::scan_delimited)).
    pub fn partition_records(&mut self, num_partitions: usize, delimiter: u8) -> usize {
        if !self.check_pinned() {
            return 0;
        }
        let data = self.mmap.as_bytes();
        let file_len = data.len();
        if file_len == 0 || num_partitions == 0 {
            self.plan = ChunkPlan::empty();
            return 0;
        }
        let partitions = scanner::find_partition_boundaries(data, num_partitions, delimiter);
        self.plan = ChunkPlan::from_ranges(partitions);
        self.plan.len()
    }

    /// Plan record-aligned partition byte ranges using a multi-byte
    /// delimiter pattern.
    ///
    /// Same semantics as [`partition_records`](Self::partition_records)
    /// but each partition boundary falls immediately after the complete
    /// `delimiter` pattern — e.g. `b"\r\n"` for CRLF records or
    /// `b"\r\n\r\n"` for HTTP-style framing.
    ///
    /// When `delimiter.len() == 1`, this delegates to the single-byte
    /// path and produces byte-identical output.
    ///
    /// Replaces any previous layout. Returns the number of partitions.
    ///
    /// # Panics
    ///
    /// Panics if `delimiter` is empty.
    ///
    /// Pinned handles revalidate first (see [`scan_delimited`](Self::scan_delimited)).
    pub fn partition_records_pattern(&mut self, num_partitions: usize, delimiter: &[u8]) -> usize {
        if !self.check_pinned() {
            return 0;
        }
        let data = self.mmap.as_bytes();
        let file_len = data.len();
        if file_len == 0 || num_partitions == 0 {
            self.plan = ChunkPlan::empty();
            return 0;
        }
        let partitions =
            scanner::find_partition_boundaries_pattern(data, num_partitions, delimiter);
        self.plan = ChunkPlan::from_ranges(partitions);
        self.plan.len()
    }

    /// Plan record-aligned ranges from the tail (EOF) of the mapped file,
    /// bounded by `max_records` and/or `max_bytes`.
    ///
    /// Selected complete records are stored in chronological order for
    /// zero-copy access via [`get_chunk`](Self::get_chunk). Replaces any
    /// previous layout and returns the number of selected tail records.
    ///
    /// # Panics
    ///
    /// Panics if `delimiter` is empty.
    ///
    /// Pinned handles revalidate first (see [`scan_delimited`](Self::scan_delimited)).
    pub fn scan_tail_records(
        &mut self,
        max_records: Option<usize>,
        max_bytes: Option<usize>,
        delimiter: &[u8],
    ) -> usize {
        assert!(!delimiter.is_empty(), "delimiter must not be empty");
        if !self.check_pinned() {
            return 0;
        }
        let data = self.mmap.as_bytes();
        if data.is_empty() || max_records == Some(0) || max_bytes == Some(0) {
            self.plan = ChunkPlan::empty();
            return 0;
        }
        let ranges = scanner::find_tail_record_boundaries(data, max_records, max_bytes, delimiter);
        self.plan = ChunkPlan::from_ranges(ranges);
        self.plan.len()
    }

    /// Create a lazy streaming cursor for sequential chunk consumption.
    ///
    /// Returns a [`ChunkCursor`] that yields chunks one at a time using
    /// the same delimiter-aware boundary semantics as
    /// [`scan_delimited`](Self::scan_delimited), but without
    /// pre-computing a `Vec` of all boundaries.
    ///
    /// O(1) state (~40 bytes on 64-bit) regardless of file size.
    /// Ideal for low-memory streaming consumers where random access
    /// via [`get_chunk`](Self::get_chunk) is not needed.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use mmap_chunker_core::MmapChunker;
    ///
    /// let file = unsafe { MmapChunker::open("records.jsonl")? };
    /// for chunk in file.delimited_cursor(64 * 1024, b'\n') {
    ///     let _data: &[u8] = chunk;
    /// }
    /// # Ok::<(), std::io::Error>(())
    /// ```
    #[inline]
    pub fn delimited_cursor(&self, chunk_size: usize, delimiter: u8) -> ChunkCursor<'_> {
        ChunkCursor::new(self.as_bytes(), chunk_size, delimiter)
    }

    /// Scan with a multi-byte delimiter (e.g., `b"\r\n"` for CRLF).
    ///
    /// Same semantics as [`scan_delimited`](Self::scan_delimited) but
    /// the delimiter can be multiple bytes. Chunk boundaries are placed
    /// immediately after the complete delimiter.
    ///
    /// When `delimiter.len() == 1`, this produces identical results to
    /// the single-byte path. Delegates to the SWAR fast path internally.
    ///
    /// # Panics
    ///
    /// Panics if `delimiter` is empty.
    ///
    /// Pinned handles revalidate first (see [`scan_delimited`](Self::scan_delimited)).
    pub fn scan_delimited_pattern(&mut self, chunk_size: usize, delimiter: &[u8]) -> usize {
        if !self.check_pinned() {
            return 0;
        }
        let data = self.mmap.as_bytes();
        if data.is_empty() {
            self.plan = ChunkPlan::empty();
            return 0;
        }
        let chunks = scanner::find_chunk_boundaries_pattern(data, chunk_size, delimiter);
        self.plan = ChunkPlan::from_ranges(chunks);
        self.plan.len()
    }

    /// Create a lazy streaming cursor with a multi-byte delimiter.
    ///
    /// Returns a [`PatternChunkCursor`] — same O(1) memory semantics
    /// as [`delimited_cursor`](Self::delimited_cursor), but for
    /// multi-byte delimiters like `b"\r\n"`.
    ///
    /// # Panics
    ///
    /// Panics if `delimiter` is empty.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use mmap_chunker_core::MmapChunker;
    ///
    /// let file = unsafe { MmapChunker::open("records.jsonl")? };
    /// for chunk in file.delimited_cursor_pattern(64 * 1024, b"\r\n") {
    ///     let _data: &[u8] = chunk;
    /// }
    /// # Ok::<(), std::io::Error>(())
    /// ```
    #[inline]
    pub fn delimited_cursor_pattern<'a>(
        &'a self,
        chunk_size: usize,
        delimiter: &'a [u8],
    ) -> PatternChunkCursor<'a, 'a> {
        PatternChunkCursor::new(self.as_bytes(), chunk_size, delimiter)
    }

    /// Retrieve a zero-copy chunk by index.
    ///
    /// Returns `Some(&[u8])` pointing directly into the mapped file,
    /// or `None` if the index is out of bounds or no scan has been
    /// performed.
    ///
    /// The returned slice is valid for the lifetime of `self`.
    pub fn get_chunk(&self, index: usize) -> Option<&[u8]> {
        let data = self.mmap.as_bytes();
        let (start, end) = self.plan.range_at(index, data.len())?;
        Some(&data[start..end])
    }

    /// Returns the mapped file contents as a byte slice.
    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        self.mmap.as_bytes()
    }

    /// Returns the file size in bytes.
    #[inline]
    pub fn len(&self) -> usize {
        self.mmap.len()
    }

    /// Returns `true` if the file is empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.mmap.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(name: &str, content: &[u8]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("mmap_chunker_core_mc_{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file_path = dir.join("data.txt");
        std::fs::write(&file_path, content).unwrap();
        file_path
    }

    fn cleanup(path: &std::path::Path) {
        if let Some(parent) = path.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }

    #[test]
    fn test_chunker_open_nonexistent() {
        unsafe {
            let err = MmapChunker::open("definitely_does_not_exist_12345.dat").unwrap_err();
            assert!(
                err.kind() == std::io::ErrorKind::NotFound
                    || err.kind() == std::io::ErrorKind::Other
            );
        }
    }

    #[test]
    fn test_chunker_open_empty_file() {
        let path = temp_file("empty", b"");

        unsafe {
            let file = MmapChunker::open(&path).unwrap();
            assert!(file.is_empty());
            assert_eq!(file.len(), 0);
            assert_eq!(file.chunk_count(), 0);
            assert_eq!(file.as_bytes(), b"");
        }

        cleanup(&path);
    }

    #[test]
    fn test_chunker_scan_delimited_basic() {
        let path = temp_file("delimited", b"aaa\nbbb\nccc\nddd\n");

        unsafe {
            let mut file = MmapChunker::open(&path).unwrap();
            let count = file.scan_delimited(4, b'\n');
            assert_eq!(count, 2);
            assert_eq!(file.chunk_count(), 2);

            assert_eq!(file.get_chunk(0), Some(b"aaa\nbbb\n" as &[u8]));
            assert_eq!(file.get_chunk(1), Some(b"ccc\nddd\n" as &[u8]));
            assert_eq!(file.get_chunk(2), None);
        }

        cleanup(&path);
    }

    #[test]
    fn test_chunker_get_chunk_before_scan() {
        let path = temp_file("prescan", b"some data\n");

        unsafe {
            let file = MmapChunker::open(&path).unwrap();
            assert_eq!(file.chunk_count(), 0);
            assert_eq!(file.get_chunk(0), None);
        }

        cleanup(&path);
    }

    #[test]
    fn test_chunker_scan_fixed() {
        let path = temp_file("fixed", b"AAAABBBBCCCCDDDD");

        unsafe {
            let mut file = MmapChunker::open(&path).unwrap();
            let count = file.scan_fixed(4);
            assert_eq!(count, 4);
            assert_eq!(file.chunk_count(), 4);

            assert_eq!(file.get_chunk(0), Some(b"AAAA" as &[u8]));
            assert_eq!(file.get_chunk(1), Some(b"BBBB" as &[u8]));
            assert_eq!(file.get_chunk(2), Some(b"CCCC" as &[u8]));
            assert_eq!(file.get_chunk(3), Some(b"DDDD" as &[u8]));
            assert_eq!(file.get_chunk(4), None);
        }

        cleanup(&path);
    }

    #[test]
    fn test_chunker_scan_fixed_short_last() {
        let path = temp_file("fixed_short", b"XXXXXXXXX");

        unsafe {
            let mut file = MmapChunker::open(&path).unwrap();
            let count = file.scan_fixed(4);
            assert_eq!(count, 3);
            assert_eq!(file.get_chunk(0).map(|c| c.len()), Some(4));
            assert_eq!(file.get_chunk(1).map(|c| c.len()), Some(4));
            assert_eq!(file.get_chunk(2).map(|c| c.len()), Some(1));
        }

        cleanup(&path);
    }

    #[test]
    fn test_chunker_partition_records() {
        let path = temp_file("partition", b"record1\nrecord2\nrecord3\nrecord4\n");

        unsafe {
            let mut file = MmapChunker::open(&path).unwrap();
            let count = file.partition_records(2, b'\n');
            assert!(count == 2);

            let mut total = 0usize;
            for i in 0..count {
                let chunk = file.get_chunk(i).unwrap();
                total += chunk.len();
                assert!(!chunk.is_empty());
            }
            assert_eq!(total, file.len());
        }

        cleanup(&path);
    }

    #[test]
    fn test_chunker_partition_records_pattern_crlf() {
        let path = temp_file(
            "partition_crlf",
            b"record1\r\nrecord2\r\nrecord3\r\nrecord4\r\n",
        );

        unsafe {
            let mut file = MmapChunker::open(&path).unwrap();
            let count = file.partition_records_pattern(2, b"\r\n");
            assert_eq!(count, 2);

            let mut total = 0usize;
            for i in 0..count {
                let chunk = file.get_chunk(i).unwrap();
                total += chunk.len();
                assert!(!chunk.is_empty());
                if i + 1 < count {
                    assert!(chunk.ends_with(b"\r\n"), "partition split a CRLF record");
                }
            }
            assert_eq!(total, file.len());
            assert_eq!(file.get_chunk(0), Some(b"record1\r\nrecord2\r\n" as &[u8]));
        }

        cleanup(&path);
    }

    #[test]
    fn test_chunker_partition_records_pattern_single_byte_parity() {
        let path = temp_file("partition_parity", b"a\nb\nc\nd\ne\n");

        unsafe {
            let mut single = MmapChunker::open(&path).unwrap();
            let single_count = single.partition_records(3, b'\n');
            let single_ranges: Vec<Option<Vec<u8>>> = (0..single_count)
                .map(|i| single.get_chunk(i).map(<[u8]>::to_vec))
                .collect();

            let mut pattern = MmapChunker::open(&path).unwrap();
            let pattern_count = pattern.partition_records_pattern(3, b"\n");
            let pattern_ranges: Vec<Option<Vec<u8>>> = (0..pattern_count)
                .map(|i| pattern.get_chunk(i).map(<[u8]>::to_vec))
                .collect();

            assert_eq!(single_count, pattern_count);
            assert_eq!(single_ranges, pattern_ranges);
        }

        cleanup(&path);
    }

    #[test]
    fn test_chunker_as_bytes() {
        let path = temp_file("as_bytes", b"hello world!");

        unsafe {
            let file = MmapChunker::open(&path).unwrap();
            assert_eq!(file.as_bytes(), b"hello world!");
            assert_eq!(file.len(), 12);
            assert!(!file.is_empty());
        }

        cleanup(&path);
    }

    #[test]
    fn test_chunker_mode_switching() {
        let path = temp_file("mode_switch", b"aaa\nbbb\nccc\nddd\n");

        unsafe {
            let mut file = MmapChunker::open(&path).unwrap();

            let dc = file.scan_delimited(4, b'\n');
            assert!(dc > 0);

            let fc = file.scan_fixed(4);
            assert!(fc > 0);
            assert_eq!(file.chunk_count(), fc);

            let dc2 = file.scan_delimited(4, b'\n');
            assert_eq!(dc2, dc);

            let pc = file.partition_records(2, b'\n');
            assert_eq!(pc, 2);
            assert_eq!(file.chunk_count(), 2);
        }

        cleanup(&path);
    }

    #[test]
    fn test_chunker_large_file() {
        let path = temp_file("large", &vec![b'x'; 100_000]);

        unsafe {
            let mut file = MmapChunker::open(&path).unwrap();
            assert_eq!(file.len(), 100_000);

            let count = file.scan_fixed(4096);
            assert!(count > 0);

            let mut total = 0usize;
            for i in 0..count {
                let chunk = file.get_chunk(i).unwrap();
                total += chunk.len();
            }
            assert_eq!(total, 100_000);
        }

        cleanup(&path);
    }

    #[test]
    fn test_open_pinned_scan_works_and_status_clean() {
        let path = temp_file("pinned_ok", b"aaa\nbbb\nccc\nddd\n");

        unsafe {
            let mut file = MmapChunker::open_pinned(&path, 0).unwrap();
            assert!(file.pin_status().is_ok());
            let count = file.scan_delimited(4, b'\n');
            assert_eq!(count, 2);
            assert!(file.pin_status().is_ok());
            assert!(file.take_pin_error().is_none());
        }

        cleanup(&path);
    }

    #[test]
    fn test_open_pinned_unknown_flags_rejected() {
        let path = temp_file("pinned_flags", b"data\n");

        unsafe {
            let err = MmapChunker::open_pinned(&path, 1 << 30).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        }

        cleanup(&path);
    }

    #[test]
    fn test_pinned_scan_after_replace_yields_empty_plan_and_error() {
        let dir = std::env::temp_dir().join("mmap_chunker_core_mc_pinned_replace");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("data.txt");
        std::fs::write(&path, b"original-content\n").unwrap();

        unsafe {
            let mut file = MmapChunker::open_pinned(&path, 0).unwrap();
            let baseline = file.scan_delimited(4, b'\n');
            assert!(baseline > 0);

            // Replace by rename-over with identical bytes. On Unix the
            // dev/ino key changes so the pin trips as Replaced even though
            // size and mtime may match; this is the atomic-deploy hazard.
            let tmp = dir.join("replacement.tmp");
            std::fs::write(&tmp, b"original-content\n").unwrap();
            match std::fs::rename(&tmp, &path) {
                Ok(()) => {
                    let count = file.scan_delimited(4, b'\n');
                    assert_eq!(count, 0);
                    assert_eq!(file.chunk_count(), 0);
                    assert!(file.pin_status().is_err());
                    let err = file.take_pin_error();
                    assert!(err.is_some());
                    // Stash is drained by take.
                    assert!(file.take_pin_error().is_none());
                }
                Err(e) => {
                    // Windows file locking (FILE_SHARE_READ without DELETE)
                    // can refuse rename-over while mapped. The pin cannot be
                    // exercised through the live handle on such targets;
                    // PinnedFile-only tests cover the detector itself.
                    eprintln!("SKIP pinned-replace (rename refused): {e}");
                }
            }
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_unpinned_open_unaffected_by_later_file_change() {
        let dir = std::env::temp_dir().join("mmap_chunker_core_mc_unpinned_change");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("data.txt");
        std::fs::write(&path, b"aaa\nbbb\nccc\nddd\n").unwrap();

        unsafe {
            let mut file = MmapChunker::open(&path).unwrap();
            let first = file.scan_delimited(4, b'\n');
            assert!(first > 0);
            // Unpinned handles never stash pin errors, no matter what the
            // path does afterwards.
            assert!(file.pin_status().is_ok());
            assert!(file.take_pin_error().is_none());
            // Second scan still runs (no fail-closed gate for unpinned).
            let second = file.scan_delimited(4, b'\n');
            assert_eq!(second, first);
            assert!(file.pin_status().is_ok());
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_chunker_open_directory_refused() {
        let dir = std::env::temp_dir().join("mmap_chunker_core_mc_probe_dir");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        unsafe {
            let err = MmapChunker::open(&dir).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
            assert!(err.to_string().contains("not a regular file"));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
