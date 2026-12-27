//! Byte sources and source-agnostic record-aligned range planning.
//!
//! The slice-based scanner is the reference implementation. This module
//! adds a [`ByteSource`] abstraction so the same planning semantics can
//! run on three backends:
//!
//! | Backend | Mapping | Use case |
//! |---------|---------|----------|
//! | [`MmapSource`] | full file | default; delegates to the slice scanner |
//! | [`WindowedMmapSource`] | one bounded window | very large files, limited address space, NFS |
//! | [`PreadSource`] | none | no mapping at all; positional reads |
//!
//! All three must produce byte-identical partition ranges for the same
//! file and parameters. The windowed and pread path achieves this with a
//! buffered forward search whose overlap handling — and exact-target
//! acceptance — is the streaming equivalent of
//! [`scanner::find_partition_boundaries_pattern`].

use std::fs::File;
use std::io;
use std::path::Path;

use crate::mmap::{probe_mmap_eligible, MmapFile, WindowedMmapFile, VIEW_ALIGNMENT};
use crate::scanner;

/// Default scan buffer for buffered backends (1 MiB).
pub const DEFAULT_SCAN_BUFFER_BYTES: usize = 1024 * 1024;

/// Default window size for [`WindowedMmapSource`] (64 MiB).
pub const DEFAULT_WINDOW_BYTES: usize = 64 * 1024 * 1024;

/// Minimum accepted window size (one [`VIEW_ALIGNMENT`] unit).
pub const MIN_WINDOW_BYTES: usize = VIEW_ALIGNMENT as usize;

/// Initial probe size for adaptive buffered search (4 KiB).
///
/// Dense inputs find a delimiter within the first probe, avoiding the
/// 1 MiB fixed-probe over-read. Sparse inputs double geometrically up to
/// the caller's buffer capacity. The value covers a typical record plus
/// a multi-byte delimiter while staying well below the default 1 MiB
/// buffer.
const ADAPTIVE_INITIAL_PROBE_BYTES: usize = 4096;

#[cfg(windows)]
const WINDOWS_FILE_SHARE_READ: u32 = 0x0000_0001;

/// A random-access, read-only byte source.
///
/// Implementations must be usable from multiple threads
/// (`Send + Sync`) and must return the exact file bytes for a given
/// offset. Sources that can expose the complete file as one slice
/// should do so via [`as_slice`](ByteSource::as_slice); consumers use it
/// to take the zero-copy reference path.
pub trait ByteSource: Send + Sync {
    /// Total size of the source in bytes.
    fn len(&self) -> usize;

    /// Read up to `out.len()` bytes starting at `offset`.
    ///
    /// Returns the number of bytes copied. A return value of 0 means
    /// the offset is at or beyond the end of the source.
    fn read_at(&self, offset: usize, out: &mut [u8]) -> io::Result<usize>;

    /// Return the complete source as a slice when a full mapping (or an
    /// equivalent contiguous view) is available.
    fn as_slice(&self) -> Option<&[u8]>;

    /// Returns `true` if the source is empty.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Full-file mmap source.
///
/// Delegates planning to the slice-based scanner, so this backend is
/// always the reference for the buffered backends.
#[derive(Debug)]
pub struct MmapSource {
    mmap: MmapFile,
}

impl MmapSource {
    /// Open `path` and map the complete file read-only.
    ///
    /// # Safety
    ///
    /// Same immutable-input contract as [`MmapFile::open_path`]: the
    /// file must not be modified while the source is alive.
    pub unsafe fn open_path(path: impl AsRef<Path>) -> io::Result<Self> {
        let mmap = unsafe { MmapFile::open_path(path)? };
        mmap.advise_sequential();
        Ok(Self { mmap })
    }
}

impl ByteSource for MmapSource {
    fn len(&self) -> usize {
        self.mmap.len()
    }

    fn read_at(&self, offset: usize, out: &mut [u8]) -> io::Result<usize> {
        let data = self.mmap.as_bytes();
        if out.is_empty() || offset >= data.len() {
            return Ok(0);
        }
        let n = out.len().min(data.len() - offset);
        out[..n].copy_from_slice(&data[offset..offset + n]);
        Ok(n)
    }

    fn as_slice(&self) -> Option<&[u8]> {
        Some(self.mmap.as_bytes())
    }
}

/// Windowed mmap source.
///
/// Maps at most one window at a time. Peak virtual address space is
/// bounded by the window size rather than the file size.
///
/// A window must be at least [`MIN_WINDOW_BYTES`]; smaller values are
/// rejected by the constructor.
#[derive(Debug)]
pub struct WindowedMmapSource {
    file: WindowedMmapFile,
}

impl WindowedMmapSource {
    /// Open `path` with the given bounded window size.
    ///
    /// # Safety
    ///
    /// Same immutable-input contract as
    /// [`WindowedMmapFile::open_path`]: the file must not be modified
    /// while the source is alive.
    pub unsafe fn open_path(path: impl AsRef<Path>, window_bytes: usize) -> io::Result<Self> {
        let file = unsafe { WindowedMmapFile::open_path(path, window_bytes)? };
        Ok(Self { file })
    }
}

impl ByteSource for WindowedMmapSource {
    fn len(&self) -> usize {
        self.file.len()
    }

    fn read_at(&self, offset: usize, out: &mut [u8]) -> io::Result<usize> {
        self.file.read_at(offset, out)
    }

    fn as_slice(&self) -> Option<&[u8]> {
        None
    }
}

/// Positional-read source (`pread` / `ReadFile` with offset).
///
/// Never maps the file. Reads are served by the OS; the source is safe
/// to construct and use. If the file is mutated during planning the
/// result is undefined in the sense of a torn read, but there is no
/// memory-safety hazard.
#[derive(Debug)]
pub struct PreadSource {
    file: File,
    len: usize,
}

impl PreadSource {
    /// Open `path` for positional reads.
    ///
    /// On Windows the file is opened with `FILE_SHARE_READ` only, so
    /// other processes cannot open it for writing while planning.
    pub fn open_path(path: impl AsRef<Path>) -> io::Result<Self> {
        // Fail-closed eligibility gate, identical to the mmap-backed
        // openers: refuse directories, fifos, sockets, and other
        // non-regular inputs before any open attempt (a fifo open would
        // block; a directory open succeeds on some platforms and fails
        // mid-plan with a confusing error elsewhere).
        probe_mmap_eligible(path.as_ref())?;

        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(WINDOWS_FILE_SHARE_READ);
        }
        let file = options.open(path)?;
        let len = usize::try_from(file.metadata()?.len()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "file size does not fit in usize",
            )
        })?;
        Ok(Self { file, len })
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn read_exact_at(file: &File, out: &mut [u8], offset: u64) -> io::Result<usize> {
    use std::os::unix::fs::FileExt;
    file.read_at(out, offset)
}

#[cfg(windows)]
fn read_exact_at(file: &File, out: &mut [u8], offset: u64) -> io::Result<usize> {
    use std::os::windows::fs::FileExt;
    file.seek_read(out, offset)
}

impl ByteSource for PreadSource {
    fn len(&self) -> usize {
        self.len
    }

    fn read_at(&self, offset: usize, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() || offset >= self.len {
            return Ok(0);
        }
        let n = out.len().min(self.len - offset);
        let mut total = 0usize;
        while total < n {
            let read = read_exact_at(
                &self.file,
                &mut out[total..n],
                u64::try_from(offset + total).unwrap_or(u64::MAX),
            )?;
            if read == 0 {
                break;
            }
            total += read;
        }
        Ok(total)
    }

    fn as_slice(&self) -> Option<&[u8]> {
        None
    }
}

/// Backend selection for [`plan_partition_ranges`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SourceMode {
    /// Full-file mmap; delegates to the slice scanner.
    #[default]
    Mmap,
    /// Bounded moving-window mmap.
    Windowed,
    /// Positional reads, no mapping.
    Pread,
}

impl SourceMode {
    /// Stable lowercase name used in manifests and CLI output.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mmap => "mmap",
            Self::Windowed => "windowed",
            Self::Pread => "pread",
        }
    }
}

/// Options for [`plan_partition_ranges`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlannerOptions {
    /// Backend to use.
    pub mode: SourceMode,
    /// Window size for [`SourceMode::Windowed`]; ignored otherwise.
    pub window_bytes: usize,
    /// Buffer size for buffered backends. Larger values reduce syscall
    /// or copy overhead; the value is raised automatically when needed
    /// to hold the delimiter pattern.
    pub scan_buffer_bytes: usize,
}

impl Default for PlannerOptions {
    fn default() -> Self {
        Self {
            mode: SourceMode::Mmap,
            window_bytes: DEFAULT_WINDOW_BYTES,
            scan_buffer_bytes: DEFAULT_SCAN_BUFFER_BYTES,
        }
    }
}

impl PlannerOptions {
    /// Create options for the given backend with default sizes.
    pub fn new(mode: SourceMode) -> Self {
        Self {
            mode,
            ..Self::default()
        }
    }

    /// Set the window size used by [`SourceMode::Windowed`].
    pub fn with_window_bytes(mut self, window_bytes: usize) -> Self {
        self.window_bytes = window_bytes;
        self
    }

    /// Set the scan buffer size used by buffered backends.
    pub fn with_scan_buffer_bytes(mut self, scan_buffer_bytes: usize) -> Self {
        self.scan_buffer_bytes = scan_buffer_bytes;
        self
    }
}

/// Lazily-allocated, exponentially growing scan buffer bounded by `max_len`.
///
/// Avoids eagerly allocating and zero-initializing `DEFAULT_SCAN_BUFFER_BYTES`
/// (1 MiB) on every call when dense inputs only require a 4 KiB probe. Starts
/// empty and grows on demand (2x current length or `needed`, capped at
/// `max_len`) using fallible `try_reserve_exact` so extreme allocations return
/// [`io::ErrorKind::OutOfMemory`] instead of aborting the process.
#[derive(Debug)]
pub(crate) struct LazyScanBuffer {
    buf: Vec<u8>,
    max_len: usize,
}

impl LazyScanBuffer {
    pub(crate) fn new(max_len: usize) -> io::Result<Self> {
        let max_len = max_len.max(1);
        if max_len > isize::MAX as usize {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("scan buffer size {max_len} bytes exceeds the addressable limit"),
            ));
        }
        Ok(Self {
            buf: Vec::new(),
            max_len,
        })
    }

    #[inline]
    pub(crate) fn max_len(&self) -> usize {
        self.max_len
    }

    #[inline]
    pub(crate) fn as_slice(&self) -> &[u8] {
        &self.buf
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn allocated_len(&self) -> usize {
        self.buf.len()
    }

    /// Ensure the buffer has at least `needed.min(self.max_len)` bytes and
    /// return `&mut self.buf[..target]`.
    pub(crate) fn ensure_slice_mut(&mut self, needed: usize) -> io::Result<&mut [u8]> {
        let target = needed.min(self.max_len);
        if target > self.buf.len() {
            let grow_to = if self.buf.is_empty() {
                target
            } else {
                self.buf
                    .len()
                    .saturating_mul(2)
                    .max(target)
                    .min(self.max_len)
            };
            let additional = grow_to - self.buf.len();
            self.buf.try_reserve_exact(additional).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::OutOfMemory,
                    format!("failed to allocate {grow_to}-byte scan buffer"),
                )
            })?;
            self.buf.resize(grow_to, 0);
        }
        Ok(&mut self.buf[..target])
    }
}

/// Find the first occurrence of `delimiter` at an absolute offset
/// `>= from`, reading through `source` with adaptive probe sizes.
///
/// The first probe covers `max(delimiter.len(), 4096)` bytes (capped at
/// `buffer.max_len()`); each miss doubles the probe up to `buffer.max_len()`.
/// Dense inputs therefore stop after one small read and allocate only ~4 KiB
/// instead of a full 1 MiB buffer, while sparse inputs grow exponentially up
/// to `buffer.max_len()`.
///
/// Buffers overlap by `delimiter.len() - 1` bytes so a pattern that
/// spans two reads is still found. Returns `None` when the pattern does
/// not occur in `[from, source.len())`.
pub(crate) fn find_pattern_from(
    source: &dyn ByteSource,
    from: usize,
    delimiter: &[u8],
    buffer: &mut LazyScanBuffer,
) -> io::Result<Option<usize>> {
    let file_len = source.len();
    let dlen = delimiter.len();
    debug_assert!(dlen > 0);
    debug_assert!(buffer.max_len() >= dlen);
    if buffer.max_len() == 0 || dlen == 0 {
        return Ok(None);
    }

    // Start small for dense inputs; cap at the existing maximum so a
    // single probe never exceeds the fixed-probe budget. `max(dlen, 4096)`
    // guarantees the first probe can hold one complete pattern.
    let max_probe = buffer.max_len();
    let mut probe_len = dlen.max(ADAPTIVE_INITIAL_PROBE_BYTES).min(max_probe);

    let mut offset = from;
    loop {
        if offset >= file_len {
            return Ok(None);
        }

        // Fill the window; sources may return short reads (io::Read
        // semantics), so accumulate until the window is full or the
        // source is exhausted. Without this, a dribble source would
        // starve the pattern matcher: a 1-byte read can never hold a
        // multi-byte delimiter.
        let want = probe_len.min(file_len - offset);
        let slice = buffer.ensure_slice_mut(want)?;
        let read = read_full_at(source, offset, slice)?;
        if read == 0 {
            return Ok(None);
        }

        if let Some(position) = scanner::find_pattern_in_slice(&slice[..read], delimiter) {
            return Ok(Some(offset + position));
        }

        if offset.saturating_add(read) >= file_len {
            return Ok(None);
        }

        // Keep the last `dlen - 1` bytes as overlap so a pattern
        // starting inside this buffer but ending in the next is not
        // missed. `max(1)` guarantees forward progress even when a
        // source returns fewer bytes than the overlap.
        let overlap = dlen.saturating_sub(1);
        let advance = read.saturating_sub(overlap).max(1);
        offset = offset.saturating_add(advance);

        // Geometric growth only on miss, capped at the existing maximum
        // buffer size so sparse inputs converge to fixed-probe behavior
        // with no unbounded growth.
        if probe_len < max_probe {
            probe_len = probe_len.saturating_mul(2).min(max_probe);
        }
    }
}

/// Compute N record-aligned partition boundaries from any byte source.
///
/// Identical semantics to
/// [`scanner::find_partition_boundaries_pattern`]: each non-final
/// partition ends after a complete delimiter, an ideal target that
/// already follows a complete delimiter is accepted exactly, and the
/// ranges cover `[0, file_len)` without gaps or overlaps. Sources that
/// expose a complete slice delegate directly to the slice scanner; all
/// other sources use a buffered forward search with exact parity.
///
/// The `scan_buffer_bytes` value is clamped up to the delimiter length
/// so every search window can hold at least one complete pattern.
///
/// # Errors
///
/// Returns [`io::ErrorKind::InvalidInput`] when the effective buffer size
/// (`max(scan_buffer_bytes, delimiter.len())`) exceeds the addressable
/// allocation limit, and [`io::ErrorKind::OutOfMemory`] when the
/// reservation itself fails. Extreme caller sizes therefore surface as a
/// recoverable library error instead of a capacity-overflow panic or an
/// allocator abort.
///
/// # Panics
///
/// Panics if `delimiter` is empty.
pub fn plan_partition_boundaries(
    source: &dyn ByteSource,
    num_partitions: usize,
    delimiter: &[u8],
    scan_buffer_bytes: usize,
) -> io::Result<Vec<(usize, usize)>> {
    assert!(!delimiter.is_empty(), "delimiter must not be empty");

    if let Some(data) = source.as_slice() {
        return Ok(scanner::find_partition_boundaries_pattern(
            data,
            num_partitions,
            delimiter,
        ));
    }

    let file_len = source.len();
    if file_len == 0 || num_partitions == 0 {
        return Ok(Vec::new());
    }
    if num_partitions == 1 {
        return Ok(vec![(0, file_len)]);
    }

    let dlen = delimiter.len();
    let n = num_partitions.min(file_len);
    // Lazy exponential buffer bounded by `max(scan_buffer_bytes, dlen, 1)`:
    // validates the addressable bound up front and grows on demand via
    // fallible `try_reserve_exact` so dense inputs allocate ~4 KiB instead of
    // zeroing 1 MiB up front, while extreme unallocatable growth surfaces as
    // `Err(OutOfMemory)` rather than aborting the process.
    let buffer_len = scan_buffer_bytes.max(dlen).max(1);
    let mut buffer = LazyScanBuffer::new(buffer_len)?;

    let mut boundaries = Vec::new();
    let mut last_boundary: usize = 0;

    for i in 1..n {
        // Overflow-safe: use u128 intermediate for multiplication.
        let target = ((file_len as u128) * (i as u128) / (n as u128)) as usize;
        if target <= last_boundary {
            continue;
        }

        // Exact-target acceptance + coalesced initial forward probe:
        // When `target >= dlen`, read `[target - dlen .. target + initial_probe]`
        // in one `read_at` call instead of issuing a tiny `dlen`-byte read
        // followed by a separate 4 KiB forward probe. On dense inputs this
        // halves `pread` syscalls and `windowed` mutex acquisitions while
        // preserving exact parity (including dribble sources).
        let search_from = if target >= dlen {
            let read_start = target - dlen;
            let initial_forward = dlen.max(ADAPTIVE_INITIAL_PROBE_BYTES);
            let want = dlen
                .saturating_add(initial_forward)
                .min(buffer.max_len())
                .min(file_len - read_start);
            let slice = buffer.ensure_slice_mut(want)?;
            let filled = read_full_at(source, read_start, slice)?;
            if filled >= dlen && slice[..dlen] == delimiter[..] {
                boundaries.push(target);
                last_boundary = target;
                continue;
            }
            if filled > dlen {
                if let Some(rel_pos) =
                    scanner::find_pattern_in_slice(&slice[dlen..filled], delimiter)
                {
                    let boundary = target
                        .saturating_add(rel_pos)
                        .saturating_add(dlen)
                        .min(file_len);
                    boundaries.push(boundary);
                    last_boundary = boundary;
                    continue;
                }
                if read_start.saturating_add(filled) >= file_len {
                    boundaries.push(file_len);
                    break;
                }
                let forward_scanned = filled - dlen;
                let overlap = dlen.saturating_sub(1);
                target.saturating_add(forward_scanned.saturating_sub(overlap))
            } else {
                target
            }
        } else {
            target
        };

        match find_pattern_from(source, search_from, delimiter, &mut buffer)? {
            Some(position) => {
                let boundary = position.saturating_add(dlen).min(file_len);
                boundaries.push(boundary);
                last_boundary = boundary;
            }
            None => {
                boundaries.push(file_len);
                break;
            }
        }
    }

    Ok(scanner::ranges_from_boundaries(file_len, &boundaries))
}

/// Plan record-aligned partition ranges for the file at `path` using
/// the selected [`ByteSource`] backend.
///
/// This is the source-selectable entry point behind the CLI and the
/// C ABI planning function. All backends produce identical ranges for
/// the same inputs; the mode only changes how bytes are accessed.
///
/// # Safety
///
/// The caller must ensure that the file is not modified, truncated, or
/// deleted while this function runs (mmap-backed modes; see
/// [`MmapFile::open_path`]). The pread mode has no memory-safety
/// hazard but may observe torn data if the file is mutated.
pub unsafe fn plan_partition_ranges(
    path: impl AsRef<Path>,
    num_partitions: usize,
    delimiter: &[u8],
    options: &PlannerOptions,
) -> io::Result<Vec<(usize, usize)>> {
    assert!(!delimiter.is_empty(), "delimiter must not be empty");

    if num_partitions == 0 {
        return Ok(Vec::new());
    }

    let buffer = options.scan_buffer_bytes.max(1);
    match options.mode {
        SourceMode::Mmap => {
            let source = unsafe { MmapSource::open_path(path)? };
            plan_partition_boundaries(&source, num_partitions, delimiter, buffer)
        }
        SourceMode::Windowed => {
            let source = unsafe { WindowedMmapSource::open_path(path, options.window_bytes)? };
            plan_partition_boundaries(&source, num_partitions, delimiter, buffer)
        }
        SourceMode::Pread => {
            let source = PreadSource::open_path(path)?;
            plan_partition_boundaries(&source, num_partitions, delimiter, buffer)
        }
    }
}

/// Read exact slice `[offset .. offset + out.len())` from `source`, tolerating
/// short reads until `out` is full or EOF is reached.
fn read_full_at(source: &dyn ByteSource, offset: usize, out: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0usize;
    while filled < out.len() {
        let read = source.read_at(offset + filled, &mut out[filled..])?;
        if read == 0 {
            break;
        }
        filled += read;
    }
    Ok(filled)
}

/// The bytes currently held in the reverse-scan buffer: `buffer[..len]` is a
/// verbatim copy of `source[start..start + len]`.
///
/// Consecutive tail records usually live in the same probe window, so
/// [`rfind_pattern_within`] searches this window before issuing new reads.
/// Without it every record re-reads a full initial probe, and tailing `k`
/// short records costs `k * ADAPTIVE_INITIAL_PROBE_BYTES` instead of one probe.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ProbeCache {
    start: usize,
    len: usize,
}

/// Find the rightmost occurrence of `delimiter` in `source[floor..limit]`
/// using adaptive reverse probes bounded by `buffer.len()`.
///
/// `cache` describes what `buffer` already holds. Bytes of `[floor, limit)`
/// that are in the cache are searched without I/O; reads resume just below the
/// cached window (overlapping by `delimiter.len() - 1` bytes so a delimiter
/// straddling the cache start is still found). On return `cache` describes the
/// last window read into `buffer`.
pub(crate) fn rfind_pattern_within(
    source: &dyn ByteSource,
    floor: usize,
    limit: usize,
    delimiter: &[u8],
    buffer: &mut LazyScanBuffer,
    cache: &mut ProbeCache,
) -> io::Result<Option<usize>> {
    let dlen = delimiter.len();
    debug_assert!(dlen > 0);
    debug_assert!(buffer.max_len() >= dlen);
    if buffer.max_len() == 0 || dlen == 0 || limit < floor.saturating_add(dlen) {
        return Ok(None);
    }

    let mut window_end = limit;

    let cache_end = cache.start.saturating_add(cache.len);
    if cache.len > 0 && (cache.start..=cache_end).contains(&limit) {
        let lo = floor.max(cache.start);
        if limit >= lo.saturating_add(dlen) {
            let slice = &buffer.as_slice()[lo - cache.start..limit - cache.start];
            if let Some(rel_pos) = scanner::rfind_pattern_in_slice(slice, delimiter) {
                return Ok(Some(lo + rel_pos));
            }
        }
        if lo == floor {
            // All of [floor, limit) was cached and holds no delimiter.
            return Ok(None);
        }
        // [cache.start, limit) holds no delimiter; a match can only begin
        // below cache.start and may end at most dlen - 1 bytes past it.
        window_end = limit.min(cache.start.saturating_add(dlen - 1));
    }

    let max_probe = buffer.max_len();
    let mut probe_len = dlen.max(ADAPTIVE_INITIAL_PROBE_BYTES).min(max_probe);

    while window_end >= floor.saturating_add(dlen) {
        let avail = window_end - floor;
        let want = probe_len.min(avail);
        let window_start = window_end - want;

        let slice = buffer.ensure_slice_mut(want)?;
        let filled = read_full_at(source, window_start, slice)?;
        *cache = ProbeCache {
            start: window_start,
            len: filled,
        };
        if filled < dlen {
            return Ok(None);
        }

        if let Some(rel_pos) = scanner::rfind_pattern_in_slice(&slice[..filled], delimiter) {
            return Ok(Some(window_start + rel_pos));
        }

        if window_start == floor {
            return Ok(None);
        }

        let overlap = dlen.saturating_sub(1);
        let retreat = filled.saturating_sub(overlap).max(1);
        window_end = window_end.saturating_sub(retreat);

        if probe_len < max_probe {
            probe_len = probe_len.saturating_mul(2).min(max_probe);
        }
    }

    Ok(None)
}

/// Plan record-aligned tail ranges from any [`ByteSource`] with exact parity
/// to [`scanner::find_tail_record_boundaries`].
///
/// Buffered backends (`WindowedMmapSource`, `PreadSource`) scan backwards from
/// `source.len()` using adaptive probes and stop as soon as `max_records` or
/// `max_bytes` is satisfied, keeping total bytes read `O(tail_window)`.
///
/// # Panics
///
/// Panics if `delimiter` is empty.
pub fn plan_tail_boundaries(
    source: &dyn ByteSource,
    max_records: Option<usize>,
    max_bytes: Option<usize>,
    delimiter: &[u8],
    scan_buffer_bytes: usize,
) -> io::Result<Vec<(usize, usize)>> {
    assert!(!delimiter.is_empty(), "delimiter must not be empty");

    if let Some(data) = source.as_slice() {
        return Ok(scanner::find_tail_record_boundaries(
            data,
            max_records,
            max_bytes,
            delimiter,
        ));
    }

    let file_len = source.len();
    if file_len == 0 || max_records == Some(0) || max_bytes == Some(0) {
        return Ok(Vec::new());
    }

    let dlen = delimiter.len();
    let buffer_len = scan_buffer_bytes.max(dlen).max(1);
    let mut buffer = LazyScanBuffer::new(buffer_len)?;

    let mut rev_ranges = Vec::new();
    let mut record_end = file_len;
    let mut used_bytes = 0usize;
    let mut cache = ProbeCache::default();

    while record_end > 0 {
        if let Some(limit_records) = max_records {
            if rev_ranges.len() >= limit_records {
                break;
            }
        }

        let remaining_bytes = match max_bytes {
            Some(limit_bytes) => {
                let rem = limit_bytes.saturating_sub(used_bytes);
                if rem == 0 {
                    break;
                }
                Some(rem)
            }
            None => None,
        };

        let min_start = remaining_bytes
            .map(|rem| record_end.saturating_sub(rem))
            .unwrap_or(0);

        let ends_with_delim = if record_end == file_len {
            if record_end >= dlen {
                // Coalesce the EOF delimiter check with the initial reverse
                // probe window (bounded by any max_bytes budget) so dense
                // tails within 4 KiB issue 1 read_at call instead of 2.
                let budget_cap = max_bytes
                    .map(|b| b.saturating_add(dlen))
                    .unwrap_or(usize::MAX);
                let want = ADAPTIVE_INITIAL_PROBE_BYTES
                    .max(dlen)
                    .min(buffer.max_len())
                    .min(record_end)
                    .min(budget_cap);
                let window_start = record_end - want;
                let slice = buffer.ensure_slice_mut(want)?;
                let filled = read_full_at(source, window_start, slice)?;
                cache = ProbeCache {
                    start: window_start,
                    len: filled,
                };
                filled == want && slice[filled - dlen..filled] == *delimiter
            } else {
                false
            }
        } else {
            // Every non-EOF record_end was placed immediately after a matched delimiter.
            true
        };

        let search_limit = if ends_with_delim {
            record_end - dlen
        } else {
            record_end
        };

        if search_limit < min_start {
            break;
        }

        let floor = min_start.saturating_sub(dlen);
        let rec_start = if search_limit >= floor.saturating_add(dlen) {
            match rfind_pattern_within(
                source,
                floor,
                search_limit,
                delimiter,
                &mut buffer,
                &mut cache,
            )? {
                Some(pos) => pos + dlen,
                None if min_start == 0 => 0,
                None => break,
            }
        } else if min_start == 0 {
            0
        } else {
            break;
        };

        let rec_len = record_end - rec_start;
        if let Some(rem) = remaining_bytes {
            if rec_len > rem {
                break;
            }
        }

        rev_ranges.push((rec_start, record_end));
        used_bytes = used_bytes.saturating_add(rec_len);
        record_end = rec_start;
    }

    rev_ranges.reverse();
    Ok(rev_ranges)
}

/// Plan record-aligned tail ranges for `path` using the selected [`ByteSource`]
/// backend (`Mmap`, `Windowed`, or `Pread`).
///
/// # Safety
///
/// Same immutable-input contract as [`plan_partition_ranges`] for mmap-backed
/// modes; `SourceMode::Pread` performs positional OS reads without mapping.
pub unsafe fn plan_tail_ranges(
    path: impl AsRef<Path>,
    max_records: Option<usize>,
    max_bytes: Option<usize>,
    delimiter: &[u8],
    options: &PlannerOptions,
) -> io::Result<Vec<(usize, usize)>> {
    assert!(!delimiter.is_empty(), "delimiter must not be empty");

    if max_records == Some(0) || max_bytes == Some(0) {
        return Ok(Vec::new());
    }

    let buffer = options.scan_buffer_bytes.max(1);
    match options.mode {
        SourceMode::Mmap => {
            let source = unsafe { MmapSource::open_path(path)? };
            plan_tail_boundaries(&source, max_records, max_bytes, delimiter, buffer)
        }
        SourceMode::Windowed => {
            let source = unsafe { WindowedMmapSource::open_path(path, options.window_bytes)? };
            plan_tail_boundaries(&source, max_records, max_bytes, delimiter, buffer)
        }
        SourceMode::Pread => {
            let source = PreadSource::open_path(path)?;
            plan_tail_boundaries(&source, max_records, max_bytes, delimiter, buffer)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(label: &str, content: &[u8]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("mmap_chunker_source_{label}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("data.bin");
        std::fs::write(&path, content).unwrap();
        path
    }

    fn cleanup(path: &std::path::Path) {
        if let Some(parent) = path.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }

    struct DribbleSource {
        data: Vec<u8>,
        max_read: usize,
    }

    impl ByteSource for DribbleSource {
        fn len(&self) -> usize {
            self.data.len()
        }

        fn read_at(&self, offset: usize, out: &mut [u8]) -> io::Result<usize> {
            if offset >= self.data.len() || out.is_empty() {
                return Ok(0);
            }
            let n = out.len().min(self.max_read).min(self.data.len() - offset);
            out[..n].copy_from_slice(&self.data[offset..offset + n]);
            Ok(n)
        }

        fn as_slice(&self) -> Option<&[u8]> {
            None
        }
    }

    struct CountingSource<'a> {
        data: &'a [u8],
        max_read: usize,
        calls: std::sync::atomic::AtomicU64,
        requested: std::sync::atomic::AtomicU64,
        returned: std::sync::atomic::AtomicU64,
    }

    impl<'a> CountingSource<'a> {
        fn new(data: &'a [u8], max_read: usize) -> Self {
            Self {
                data,
                max_read,
                calls: std::sync::atomic::AtomicU64::new(0),
                requested: std::sync::atomic::AtomicU64::new(0),
                returned: std::sync::atomic::AtomicU64::new(0),
            }
        }

        fn totals(&self) -> (u64, u64, u64) {
            use std::sync::atomic::Ordering;
            (
                self.calls.load(Ordering::Relaxed),
                self.requested.load(Ordering::Relaxed),
                self.returned.load(Ordering::Relaxed),
            )
        }
    }

    impl ByteSource for CountingSource<'_> {
        fn len(&self) -> usize {
            self.data.len()
        }

        fn read_at(&self, offset: usize, out: &mut [u8]) -> io::Result<usize> {
            use std::sync::atomic::Ordering;
            self.calls.fetch_add(1, Ordering::Relaxed);
            self.requested
                .fetch_add(out.len() as u64, Ordering::Relaxed);
            if offset >= self.data.len() || out.is_empty() {
                return Ok(0);
            }
            let n = out.len().min(self.max_read).min(self.data.len() - offset);
            out[..n].copy_from_slice(&self.data[offset..offset + n]);
            self.returned.fetch_add(n as u64, Ordering::Relaxed);
            Ok(n)
        }

        fn as_slice(&self) -> Option<&[u8]> {
            None
        }
    }

    fn assert_sources_match(
        content: &[u8],
        parts: usize,
        delimiter: &[u8],
        label: &str,
    ) -> Vec<(usize, usize)> {
        let expected = scanner::find_partition_boundaries_pattern(content, parts, delimiter);

        let mmap_source = DribbleSource {
            data: content.to_vec(),
            max_read: usize::MAX,
        };
        let actual = plan_partition_boundaries(&mmap_source, parts, delimiter, 16).unwrap();
        assert_eq!(actual, expected, "{label}: buffered mismatch");
        assert!(actual.len() <= parts.max(1));

        let mut covered = 0usize;
        for &(start, end) in &actual {
            assert_eq!(start, covered, "{label}: gap or overlap");
            assert!(end > start, "{label}: empty range");
            covered = end;
        }
        assert_eq!(covered, content.len(), "{label}: incomplete coverage");
        for (index, &(_, end)) in actual.iter().enumerate() {
            if index + 1 < actual.len() {
                assert_eq!(
                    &content[end - delimiter.len()..end],
                    delimiter,
                    "{label}: range {index} did not end on the delimiter"
                );
            }
        }

        expected
    }

    #[test]
    fn dribble_source_matches_reference_for_patterns() {
        let content = b"a\r\nbb\r\nccc\r\ndddd\r\neeeee\r\nffff\r\n";
        for parts in [1usize, 2, 3, 8, 64] {
            for delimiter in [&b"\n"[..], &b"\r\n"[..], &b"\r\n\r\n"[..]] {
                assert_sources_match(content, parts, delimiter, "dribble");
            }
        }
    }

    #[test]
    fn dribble_source_matches_reference_for_generated_content() {
        let mut content = Vec::new();
        for i in 0..500u32 {
            let len = (i % 23) as usize;
            content.extend(std::iter::repeat(b'a' + (i % 26) as u8).take(len));
            if i % 3 == 0 {
                content.extend_from_slice(b"\r\n");
            } else {
                content.push(b'\n');
            }
        }
        for parts in [1usize, 2, 5, 17, 100, 1000] {
            assert_sources_match(&content, parts, b"\r\n", "generated");
            assert_sources_match(&content, parts, b"\n", "generated-single");
        }
    }

    #[test]
    fn dribble_source_matches_reference_with_tiny_reads() {
        // Single-byte reads defeat the overlap fast path and the tail
        // fast path; parity must still hold via the progress guarantees.
        let content = b"a\r\nbb\r\nccc\r\ndddd\r\n";
        for parts in [1usize, 2, 3, 4, 8] {
            for delimiter in [&b"\n"[..], &b"\r\n"[..]] {
                let source = DribbleSource {
                    data: content.to_vec(),
                    max_read: 1,
                };
                let expected =
                    scanner::find_partition_boundaries_pattern(content, parts, delimiter);
                let actual = plan_partition_boundaries(&source, parts, delimiter, 8).unwrap();
                assert_eq!(actual, expected, "tiny-read mismatch for {delimiter:?}");
            }
        }
    }

    #[test]
    fn dribble_source_edge_cases() {
        assert_eq!(
            plan_partition_boundaries(
                &DribbleSource {
                    data: Vec::new(),
                    max_read: 1
                },
                4,
                b"\r\n",
                8
            )
            .unwrap(),
            Vec::new()
        );
        assert_eq!(
            plan_partition_boundaries(
                &DribbleSource {
                    data: b"x".to_vec(),
                    max_read: 1
                },
                0,
                b"\r\n",
                8
            )
            .unwrap(),
            Vec::new()
        );
        assert_eq!(
            plan_partition_boundaries(
                &DribbleSource {
                    data: b"only record".to_vec(),
                    max_read: 2
                },
                8,
                b"\r\n",
                8
            )
            .unwrap(),
            vec![(0, 11)]
        );
    }

    #[test]
    fn plan_partition_ranges_all_modes_match_slice_scanner() {
        let content = b"alpha\r\nbeta\r\ngamma\r\ndelta\r\nepsilon\r\n";
        let path = temp_file("modes", content);
        let expected = scanner::find_partition_boundaries_pattern(content, 3, b"\r\n");

        for mode in [SourceMode::Mmap, SourceMode::Windowed, SourceMode::Pread] {
            let options = PlannerOptions::new(mode)
                .with_window_bytes(MIN_WINDOW_BYTES)
                .with_scan_buffer_bytes(7);
            let ranges = unsafe { plan_partition_ranges(&path, 3, b"\r\n", &options) }.unwrap();
            assert_eq!(ranges, expected, "mode {mode:?}");
        }

        cleanup(&path);
    }

    #[test]
    fn windowed_and_pread_handle_files_larger_than_window() {
        let mut content = Vec::new();
        for i in 0..20_000u32 {
            content.extend_from_slice(format!("record-{i:06}\r\n").as_bytes());
        }
        let path = temp_file("large", &content);
        let expected = scanner::find_partition_boundaries_pattern(&content, 7, b"\r\n");

        for mode in [SourceMode::Windowed, SourceMode::Pread] {
            let options = PlannerOptions::new(mode)
                .with_window_bytes(MIN_WINDOW_BYTES)
                .with_scan_buffer_bytes(MIN_WINDOW_BYTES);
            let ranges = unsafe { plan_partition_ranges(&path, 7, b"\r\n", &options) }.unwrap();
            assert_eq!(ranges, expected, "mode {mode:?}");
        }

        cleanup(&path);
    }

    #[test]
    fn plan_partition_ranges_matches_single_byte_scanner() {
        let content = b"a\nb\nc\nd\ne\nf\ng\n";
        let path = temp_file("single", content);
        let expected = scanner::find_partition_boundaries(content, 3, b'\n');

        for mode in [SourceMode::Mmap, SourceMode::Windowed, SourceMode::Pread] {
            let options = PlannerOptions::new(mode).with_window_bytes(MIN_WINDOW_BYTES);
            let ranges = unsafe { plan_partition_ranges(&path, 3, b"\n", &options) }.unwrap();
            assert_eq!(ranges, expected, "mode {mode:?}");
        }

        cleanup(&path);
    }

    #[test]
    fn plan_partition_ranges_zero_partitions_is_empty() {
        let path = temp_file("zero", b"a\r\nb\r\n");
        for mode in [SourceMode::Mmap, SourceMode::Windowed, SourceMode::Pread] {
            let options = PlannerOptions::new(mode);
            let ranges = unsafe { plan_partition_ranges(&path, 0, b"\r\n", &options) }.unwrap();
            assert!(ranges.is_empty(), "mode {mode:?}");
        }
        cleanup(&path);
    }

    #[test]
    fn plan_partition_ranges_empty_file_is_empty() {
        let path = temp_file("empty", b"");
        for mode in [SourceMode::Mmap, SourceMode::Windowed, SourceMode::Pread] {
            let options = PlannerOptions::new(mode).with_window_bytes(MIN_WINDOW_BYTES);
            let ranges = unsafe { plan_partition_ranges(&path, 8, b"\r\n", &options) }.unwrap();
            assert!(ranges.is_empty(), "mode {mode:?}");
        }
        cleanup(&path);
    }

    #[test]
    #[should_panic(expected = "delimiter must not be empty")]
    fn plan_partition_ranges_rejects_empty_delimiter() {
        let path = temp_file("empty_delim", b"data");
        let options = PlannerOptions::default();
        let _ = unsafe { plan_partition_ranges(&path, 2, b"", &options) };
    }

    #[test]
    fn adaptive_probe_reduces_dense_read_amplification() {
        // Direct probe-level proof (immune to exact-target alignment
        // coincidences): search mid-record in dense JSONL-like input.
        // The delimiter is ~100 B ahead, so the adaptive 4 KiB first
        // probe finds it immediately while the fixed 1 MiB probe reads
        // 1 MiB. This test FAILS against the original fixed-probe
        // behavior (requested == 1 MiB).
        let line = b"2024-01-15T10:30:00Z,event_type_alpha,192.168.1.100,user_12345,session_abc,payload_00042,status_ok\n";
        let mut content = Vec::new();
        while content.len() < 1024 * 1024 {
            content.extend_from_slice(line);
        }
        let source = CountingSource::new(&content, usize::MAX);
        let mut buffer = LazyScanBuffer::new(DEFAULT_SCAN_BUFFER_BYTES).unwrap();
        let found = find_pattern_from(&source, 1, b"\n", &mut buffer)
            .unwrap()
            .expect("delimiter must be found");
        assert_eq!(found, line.len() - 1, "first delimiter position");
        assert!(
            buffer.allocated_len() <= ADAPTIVE_INITIAL_PROBE_BYTES,
            "lazy buffer over-allocated on dense input: {} bytes",
            buffer.allocated_len()
        );
        let (_, requested, returned) = source.totals();
        assert!(
            requested <= 4096,
            "read amplification not reduced: requested {requested} bytes"
        );
        assert!(
            returned <= 4096,
            "bytes returned not reduced: {returned} bytes"
        );
        // Plan-level proof with a misaligned dense file (guaranteed
        // non-exact targets): 32 MiB would be slow in unit tests, so use
        // 1 MiB + 37 B to break exact-target alignment.
        let mut misaligned = content.clone();
        misaligned.extend_from_slice(&[b'x'; 37]);
        let parts = 16usize;
        let expected = scanner::find_partition_boundaries_pattern(&misaligned, parts, b"\n");
        let source = CountingSource::new(&misaligned, usize::MAX);
        let actual =
            plan_partition_boundaries(&source, parts, b"\n", DEFAULT_SCAN_BUFFER_BYTES).unwrap();
        assert_eq!(actual, expected, "adaptive parity");
        // Gapless, overlap-free, delimiter-aligned (non-final ranges end on \n).
        let mut covered = 0usize;
        for (index, &(start, end)) in actual.iter().enumerate() {
            assert_eq!(start, covered, "gap or overlap at {index}");
            assert!(end > start, "empty range at {index}");
            if index + 1 < actual.len() {
                assert_eq!(
                    misaligned[end - 1],
                    b'\n',
                    "range {index} not delimiter-aligned"
                );
            }
            covered = end;
        }
        assert_eq!(covered, misaligned.len(), "incomplete coverage");
    }

    #[test]
    fn adaptive_probe_matches_oracle_across_adversarial_matrix() {
        // Each case checks exact backend parity with the independent slice
        // scanner plus gapless/overlap-free reconstruction.
        let cases: Vec<(Vec<u8>, usize, Vec<u8>, &str)> = vec![
            (vec![], 4, b"\n".to_vec(), "empty"),
            (b"only record".to_vec(), 8, b"\n".to_vec(), "single-record"),
            (
                b"no delimiter here".to_vec(),
                4,
                b"\n".to_vec(),
                "no-delimiter",
            ),
            (
                b"a\nb\nc\nd\ne\nf\ng\nh\n".to_vec(),
                4,
                b"\n".to_vec(),
                "dense",
            ),
            (
                vec![b'x'; 1024 * 1024],
                4,
                b"\n".to_vec(),
                "giant-no-trailing",
            ),
            (b"aaa\n".to_vec(), 4, b"\n".to_vec(), "missing-final"),
            (b"a\n\n\nb\n".to_vec(), 8, b"\n".to_vec(), "consecutive"),
            (b"\nabc\n".to_vec(), 4, b"\n".to_vec(), "start-and-end"),
            (b"aaaaaa".to_vec(), 3, b"aa".to_vec(), "overlapping-aa"),
            (
                b"a\r\n\r\nb\r\n".to_vec(),
                4,
                b"\r\n".to_vec(),
                "prefix-ambiguous-crlf",
            ),
            (
                b"one\r\n\r\ntwo\r\n\r\nthree\r\n\r\n".to_vec(),
                2,
                b"\r\n\r\n".to_vec(),
                "crlfcrlf",
            ),
            // Delimiter straddling the 4 KiB initial-probe boundary.
            (
                {
                    let mut v = vec![b'x'; 4095];
                    v.extend_from_slice(b"\r\n");
                    v.extend_from_slice(&vec![b'y'; 4095]);
                    v.extend_from_slice(b"\r\n");
                    v
                },
                4,
                b"\r\n".to_vec(),
                "cross-initial-probe",
            ),
            // EOF during an incomplete multi-byte delimiter.
            (b"abc\r".to_vec(), 2, b"\r\n".to_vec(), "eof-incomplete"),
            (
                b"a\r\nb\r\nc\r\nd\r\n".to_vec(),
                100,
                b"\r\n".to_vec(),
                "parts-gt-records",
            ),
            (
                b"a\r\nb\r\nc\r\nd\r\n".to_vec(),
                4,
                b"\r\n".to_vec(),
                "exact-target",
            ),
            (
                b"a\nb\nc\n".to_vec(),
                usize::MAX,
                b"\n".to_vec(),
                "extreme-parts",
            ),
        ];
        for (content, parts, delimiter, label) in &cases {
            // Full reads plus single-byte dribble reads.
            for max_read in [usize::MAX, 1] {
                let source = CountingSource::new(content, max_read);
                let expected =
                    scanner::find_partition_boundaries_pattern(content, *parts, delimiter);
                let actual = plan_partition_boundaries(
                    &source,
                    *parts,
                    delimiter,
                    DEFAULT_SCAN_BUFFER_BYTES,
                )
                .unwrap();
                assert_eq!(actual, expected, "{label} max_read={max_read}");
                // Gapless/overlap-free reconstruction.
                if content.is_empty() || *parts == 0 {
                    assert!(actual.is_empty(), "{label}");
                    continue;
                }
                let mut covered = 0usize;
                for (index, &(start, end)) in actual.iter().enumerate() {
                    assert_eq!(start, covered, "{label} gap/overlap at {index}");
                    assert!(end > start, "{label} empty at {index}");
                    if index + 1 < actual.len() {
                        assert_eq!(
                            &content[end - delimiter.len()..end],
                            delimiter.as_slice(),
                            "{label} range {index} not delimiter-aligned"
                        );
                    }
                    covered = end;
                }
                assert_eq!(covered, content.len(), "{label} incomplete");
            }
        }
        // Repeated deterministic planning.
        let content = b"a\r\nb\r\nc\r\nd\r\ne\r\nf\r\n".to_vec();
        let first = plan_partition_boundaries(
            &CountingSource::new(&content, usize::MAX),
            3,
            b"\r\n",
            DEFAULT_SCAN_BUFFER_BYTES,
        )
        .unwrap();
        for _ in 0..8 {
            let again = plan_partition_boundaries(
                &CountingSource::new(&content, usize::MAX),
                3,
                b"\r\n",
                DEFAULT_SCAN_BUFFER_BYTES,
            )
            .unwrap();
            assert_eq!(again, first, "nondeterministic planning");
        }
        // Single-byte semantics unchanged: pattern len 1 delegates exactly.
        let single = scanner::find_partition_boundaries(&content, 3, b'\n');
        let via_pattern = scanner::find_partition_boundaries_pattern(&content, 3, b"\n");
        assert_eq!(single, via_pattern, "single-byte parity");
    }

    #[test]
    fn adaptive_probe_handles_long_delimiter_without_unbounded_alloc() {
        // 10 KiB delimiter: the first probe starts at max(dlen, 4 KiB)
        // within the existing max(scan_buffer, dlen) buffer — no extra
        // allocation, no unbounded growth.
        let delimiter = vec![b'D'; 10 * 1024];
        let mut content = vec![b'x'; 4000];
        content.extend_from_slice(&delimiter);
        content.extend_from_slice(&[b'y'; 4000]);
        content.extend_from_slice(&delimiter);
        content.extend_from_slice(&[b'z'; 100]);
        let parts = 3usize;
        let expected = scanner::find_partition_boundaries_pattern(&content, parts, &delimiter);
        let source = CountingSource::new(&content, usize::MAX);
        let actual =
            plan_partition_boundaries(&source, parts, &delimiter, DEFAULT_SCAN_BUFFER_BYTES)
                .unwrap();
        assert_eq!(actual, expected, "long-delimiter parity");
        let (_, requested, _) = source.totals();
        // Two boundaries max; each probe is bounded by the 1 MiB buffer.
        assert!(
            requested <= 2 * DEFAULT_SCAN_BUFFER_BYTES as u64 + 2 * delimiter.len() as u64,
            "unbounded probe growth: {requested}"
        );
    }

    #[test]
    fn scan_buffer_extreme_size_returns_invalid_input() {
        // `usize::MAX` exceeds the addressable `Vec` capacity, so the old
        // `vec![0u8; len]` panicked with capacity overflow. The buffered
        // (non-slice) path must report it as a recoverable error instead.
        // `DribbleSource` never exposes a slice, guaranteeing the cold
        // allocation path is exercised.
        let source = DribbleSource {
            data: b"a\nb\nc\nd\ne\nf\n".to_vec(),
            max_read: usize::MAX,
        };
        let error = plan_partition_boundaries(&source, 2, b"\n", usize::MAX)
            .expect_err("extreme scan buffer must not succeed");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn scan_buffer_unallocatable_size_returns_out_of_memory() {
        // `isize::MAX` passes the `Vec` capacity check, so an eager or
        // unguarded allocation would attempt ~9.2 EB and abort the process.
        // With lazy allocation:
        // 1. Growing the buffer directly to `isize::MAX` returns `OutOfMemory`.
        // 2. Planning a small file with `scan_buffer_bytes = isize::MAX`
        //    allocates only the small probe window it actually needs and
        //    succeeds without touching the allocator's failure path.
        let mut lazy = LazyScanBuffer::new(isize::MAX as usize).unwrap();
        let error = lazy
            .ensure_slice_mut(isize::MAX as usize)
            .expect_err("unallocatable growth must return OutOfMemory");
        assert_eq!(error.kind(), io::ErrorKind::OutOfMemory);

        let content = b"a\nb\nc\nd\ne\nf\n";
        let source = DribbleSource {
            data: content.to_vec(),
            max_read: usize::MAX,
        };
        let actual = plan_partition_boundaries(&source, 2, b"\n", isize::MAX as usize).unwrap();
        let expected = scanner::find_partition_boundaries_pattern(content, 2, b"\n");
        assert_eq!(actual, expected);
    }

    #[test]
    fn scan_buffer_zero_matches_slice_oracle() {
        // Zero-size semantics are unchanged: the buffer is clamped up to
        // `max(delimiter.len(), 1)` and planning matches the reference.
        let content = b"a\r\nbb\r\nccc\r\ndddd\r\n";
        let source = DribbleSource {
            data: content.to_vec(),
            max_read: usize::MAX,
        };
        let actual = plan_partition_boundaries(&source, 3, b"\r\n", 0).unwrap();
        let expected = scanner::find_partition_boundaries_pattern(content, 3, b"\r\n");
        assert_eq!(actual, expected, "zero scan buffer changed semantics");
    }

    #[test]
    fn slice_backed_source_ignores_extreme_scan_buffer() {
        // Sources exposing a complete slice delegate to the slice scanner
        // before any scan buffer is allocated, so an extreme size is
        // harmless there (documents the reachability boundary: only
        // buffered backends allocate).
        let content = b"alpha\r\nbeta\r\ngamma\r\ndelta\r\nepsilon\r\n";
        let path = temp_file("extreme_scan_slice", content);
        let source = unsafe { MmapSource::open_path(&path).unwrap() };
        let actual = plan_partition_boundaries(&source, 3, b"\r\n", usize::MAX).unwrap();
        let expected = scanner::find_partition_boundaries_pattern(content, 3, b"\r\n");
        assert_eq!(actual, expected, "slice delegation changed semantics");
        cleanup(&path);
    }

    // ── pread refusal parity ──────────────────────────────────────────
    // PreadSource::open_path must enforce the same fail-closed
    // eligibility gate as the mmap-backed openers (see
    // test_probe_refuses_directory / test_probe_refuses_fifo in mmap.rs).
    // Without it, `--source pread` (and the stateless FFI planner in
    // Pread mode) accepts directories and hangs opening fifos.

    #[test]
    fn pread_open_path_refuses_directory() {
        let dir = std::env::temp_dir().join("mmap_chunker_source_test_pread_dir");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let err = PreadSource::open_path(&dir).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("not a regular file"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pread_plan_ranges_refuses_directory() {
        let dir = std::env::temp_dir().join("mmap_chunker_source_test_pread_plan_dir");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let options = PlannerOptions::new(SourceMode::Pread);
        let err = unsafe { plan_partition_ranges(&dir, 4, b"\n", &options) }.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("not a regular file"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn pread_open_path_refuses_fifo() {
        // Trip-wire mirrors mmap.rs: probe-first must reject the fifo;
        // open-first would block forever and hang the suite instead.
        let dir = std::env::temp_dir().join(format!(
            "mmap_chunker_source_test_pread_fifo_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fifo_path = dir.join("test.fifo");
        let mkfifo = std::process::Command::new("mkfifo")
            .arg(&fifo_path)
            .status();
        if !matches!(mkfifo, Ok(status) if status.success()) {
            eprintln!("SKIP pread fifo refusal test (mkfifo unavailable)");
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }

        let err = PreadSource::open_path(&fifo_path).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("not a regular file"));

        let options = PlannerOptions::new(SourceMode::Pread);
        let err = unsafe { plan_partition_ranges(&fifo_path, 4, b"\n", &options) }.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("not a regular file"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn coalesced_probe_uses_single_read_per_dense_target() {
        // Dense misaligned JSONL: previously each non-exact target issued two
        // `read_at` calls (1 byte for exact-target check + 4 KiB forward probe),
        // totaling 2*(N-1) reads. Coalescing both into one `[target-dlen..]`
        // read cuts `read_at` calls to <= (N-1).
        let line = b"{\"id\":42,\"status\":\"ok\",\"payload\":\"dense-jsonl-record-data\"}\n";
        let mut content = Vec::with_capacity(512 * 1024 + 64);
        while content.len() < 512 * 1024 {
            content.extend_from_slice(line);
        }
        content.extend_from_slice(&[b'x'; 19]);

        let parts = 32usize;
        let expected = scanner::find_partition_boundaries_pattern(&content, parts, b"\n");
        let source = CountingSource::new(&content, usize::MAX);
        let actual =
            plan_partition_boundaries(&source, parts, b"\n", DEFAULT_SCAN_BUFFER_BYTES).unwrap();
        assert_eq!(actual, expected);
        let (calls, _, _) = source.totals();
        assert!(
            calls <= (parts - 1) as u64,
            "expected <= {} read_at calls for {parts}-way dense plan, got {calls}",
            parts - 1
        );
    }
}
