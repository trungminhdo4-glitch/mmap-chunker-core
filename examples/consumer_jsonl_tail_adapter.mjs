// consumer_jsonl_tail_adapter.mjs — 0-dependency Node.js consumer adapter for `mmap-chunker tail`
// with automatic graceful fallback to bounded reverse `pread`.
//
// Drop-in compatible with `school/tool-efficiency/efficiency.mjs` (`sliceJsonlTailFile`) and
// `agent-workspace` JSONL ledgers (`evidence-runs.jsonl`, `audit-*.jsonl`).
//
// Usage:
//   import { sliceJsonlTailWithMmapChunker } from './consumer_jsonl_tail_adapter.mjs';
//   const res = sliceJsonlTailWithMmapChunker('evidence-runs.jsonl', { maxRecords: 20, maxBytes: 32768 });
//
// CLI:
//   node examples/consumer_jsonl_tail_adapter.mjs --file <path> [--records 20] [--max-bytes 32768] [--force-fallback]

import { execFileSync } from 'node:child_process';
import { closeSync, existsSync, fstatSync, openSync, readSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(__dirname, '..');

export function resolveMmapChunkerBinary(explicitPath) {
  if (explicitPath === null) return null;
  if (typeof explicitPath === 'string' && explicitPath.length > 0) {
    return explicitPath;
  }
  if (process.env.MMAP_CHUNKER_BIN) {
    return process.env.MMAP_CHUNKER_BIN;
  }
  const exe = process.platform === 'win32' ? 'mmap-chunker.exe' : 'mmap-chunker';
  const releaseBin = path.join(REPO_ROOT, 'target', 'release', exe);
  if (existsSync(releaseBin)) return releaseBin;
  const debugBin = path.join(REPO_ROOT, 'target', 'debug', exe);
  if (existsSync(debugBin)) return debugBin;
  return null;
}

function readExactWindow(fd, offset, length) {
  const buf = Buffer.allocUnsafe(length);
  let filled = 0;
  while (filled < length) {
    const n = readSync(fd, buf, filled, length - filled, offset + filled);
    if (n === 0) break;
    filled += n;
  }
  return buf.subarray(0, filled);
}

function decodeRangesFromFd(fd, ranges) {
  if (ranges.length === 0) {
    return { bytesRead: 0, startOffset: null, endOffset: null, records: [] };
  }
  const startOffset = ranges[0][0];
  const endOffset = ranges[ranges.length - 1][1];
  const windowBuf = readExactWindow(fd, startOffset, endOffset - startOffset);
  const records = [];
  for (const [s, e] of ranges) {
    const rawLine = windowBuf.subarray(s - startOffset, e - startOffset).toString('utf8').trim();
    if (!rawLine) continue;
    records.push({
      startOffset: s,
      endOffset: e,
      data: JSON.parse(rawLine),
    });
  }
  return {
    bytesRead: windowBuf.length,
    startOffset,
    endOffset,
    records,
  };
}

function planTailRangesWithBinary(binPath, filePath, { maxRecords, maxBytes, source }) {
  const args = ['tail', '--source', source];
  if (maxRecords !== null) args.push('--records', String(maxRecords));
  if (maxBytes !== null) args.push('--max-bytes', String(maxBytes));
  args.push('--', filePath);

  const stdout = execFileSync(binPath, args, {
    encoding: 'utf8',
    windowsHide: true,
    maxBuffer: 16 * 1024 * 1024,
  });

  const ranges = [];
  for (const line of stdout.split(/\r?\n/)) {
    if (!line.trim()) continue;
    const parts = line.split('\t');
    if (parts.length < 4) {
      throw new Error(`unexpected mmap-chunker tail row: ${line}`);
    }
    const start = Number(parts[1]);
    const end = Number(parts[2]);
    if (!Number.isSafeInteger(start) || !Number.isSafeInteger(end) || end < start) {
      throw new Error(`invalid byte range in mmap-chunker tail row: ${line}`);
    }
    ranges.push([start, end]);
  }
  return ranges;
}

// Pure-JS bounded reverse `pread` fallback with single-window probe reuse.
export function sliceJsonlTailFallback(filePath, { maxRecords = 20, maxBytes = 32768, probeBytes = 4096 } = {}) {
  const fd = openSync(filePath, 'r');
  try {
    const fileBytes = fstatSync(fd).size;
    if (fileBytes === 0 || maxRecords === 0 || maxBytes === 0) {
      return {
        engine: 'js-pread-fallback',
        fileBytes,
        bytesRead: 0,
        startOffset: fileBytes,
        endOffset: fileBytes,
        records: [],
      };
    }

    let bytesRead = 0;
    let cacheStart = 0;
    let cacheBuf = Buffer.alloc(0);

    const readSlice = (offset, length) => {
      const buf = readExactWindow(fd, offset, length);
      bytesRead += buf.length;
      return buf;
    };

    const revRanges = [];
    let recordEnd = fileBytes;
    let usedBytes = 0;

    while (recordEnd > 0) {
      if (maxRecords !== null && revRanges.length >= maxRecords) break;
      const remBytes = maxBytes !== null ? maxBytes - usedBytes : null;
      if (remBytes !== null && remBytes <= 0) break;

      const minStart = remBytes !== null ? Math.max(0, recordEnd - remBytes) : 0;
      let searchLimit = recordEnd;
      if (recordEnd === fileBytes) {
        const lastByte = readSlice(recordEnd - 1, 1);
        cacheStart = recordEnd - 1;
        cacheBuf = lastByte;
        if (lastByte.length === 1 && lastByte[0] === 0x0a) searchLimit = recordEnd - 1;
      } else {
        searchLimit = recordEnd - 1;
      }
      if (searchLimit < minStart) break;

      const floor = Math.max(0, minStart - 1);
      let windowEnd = searchLimit;
      let foundPos = -1;

      // Reuse cached probe window if it covers the top of [floor, searchLimit).
      const cacheEnd = cacheStart + cacheBuf.length;
      if (cacheBuf.length > 0 && searchLimit >= cacheStart && searchLimit <= cacheEnd) {
        const lo = Math.max(floor, cacheStart);
        if (searchLimit > lo) {
          const slice = cacheBuf.subarray(lo - cacheStart, searchLimit - cacheStart);
          const rel = slice.lastIndexOf(0x0a);
          if (rel !== -1) {
            foundPos = lo + rel;
          }
        }
        if (foundPos === -1 && lo > floor) {
          windowEnd = Math.min(searchLimit, cacheStart);
        } else {
          windowEnd = floor;
        }
      }

      let stepProbe = Math.max(64, probeBytes);
      while (foundPos === -1 && windowEnd > floor) {
        const want = Math.min(stepProbe, windowEnd - floor);
        const windowStart = windowEnd - want;
        const chunk = readSlice(windowStart, want);
        cacheStart = windowStart;
        cacheBuf = chunk;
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
      if (remBytes !== null && recLen > remBytes) break;

      revRanges.push([recStart, recordEnd]);
      usedBytes += recLen;
      recordEnd = recStart;
    }

    revRanges.reverse();
    if (revRanges.length === 0) {
      return {
        engine: 'js-pread-fallback',
        fileBytes,
        bytesRead,
        startOffset: fileBytes,
        endOffset: fileBytes,
        records: [],
      };
    }

    const decoded = decodeRangesFromFd(fd, revRanges);
    return {
      engine: 'js-pread-fallback',
      fileBytes,
      bytesRead: bytesRead + decoded.bytesRead,
      startOffset: decoded.startOffset,
      endOffset: decoded.endOffset,
      records: decoded.records,
    };
  } finally {
    closeSync(fd);
  }
}

export function sliceJsonlTailWithMmapChunker(
  filePath,
  { maxRecords = 20, maxBytes = 32768, binPath = undefined, source = 'pread' } = {},
) {
  if (maxRecords !== null && (!Number.isInteger(maxRecords) || maxRecords < 0)) {
    throw new RangeError('maxRecords must be a non-negative integer or null');
  }
  if (maxBytes !== null && (!Number.isInteger(maxBytes) || maxBytes < 0)) {
    throw new RangeError('maxBytes must be a non-negative integer or null');
  }
  if (maxRecords === null && maxBytes === null) {
    throw new RangeError('at least one of maxRecords or maxBytes must be set');
  }

  const resolvedBin = resolveMmapChunkerBinary(binPath);
  if (maxRecords === 0 || maxBytes === 0) {
    const fd = openSync(filePath, 'r');
    try {
      const fileBytes = fstatSync(fd).size;
      return {
        engine: resolvedBin ? 'mmap-chunker' : 'js-pread-fallback',
        fileBytes,
        bytesRead: 0,
        startOffset: fileBytes,
        endOffset: fileBytes,
        records: [],
        fallbackReason: resolvedBin ? null : 'binary-not-configured',
      };
    } finally {
      closeSync(fd);
    }
  }

  if (resolvedBin) {
    try {
      const ranges = planTailRangesWithBinary(resolvedBin, filePath, {
        maxRecords,
        maxBytes,
        source,
      });
      const fd = openSync(filePath, 'r');
      try {
        const fileBytes = fstatSync(fd).size;
        if (ranges.length === 0) {
          return {
            engine: 'mmap-chunker',
            fileBytes,
            bytesRead: 0,
            startOffset: fileBytes,
            endOffset: fileBytes,
            records: [],
            fallbackReason: null,
          };
        }
        const decoded = decodeRangesFromFd(fd, ranges);
        return {
          engine: 'mmap-chunker',
          fileBytes,
          bytesRead: decoded.bytesRead,
          startOffset: decoded.startOffset,
          endOffset: decoded.endOffset,
          records: decoded.records,
          fallbackReason: null,
        };
      } finally {
        closeSync(fd);
      }
    } catch (err) {
      const fallback = sliceJsonlTailFallback(filePath, { maxRecords, maxBytes });
      return {
        ...fallback,
        fallbackReason: err instanceof Error ? err.message : String(err),
      };
    }
  }

  const fallback = sliceJsonlTailFallback(filePath, { maxRecords, maxBytes });
  return {
    ...fallback,
    fallbackReason: 'binary-unavailable',
  };
}

function main(argv) {
  let filePath = null;
  let maxRecords = 20;
  let maxBytes = 32768;
  let forceFallback = false;
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg === '--file') filePath = argv[++i];
    else if (arg === '--records') maxRecords = Number(argv[++i]);
    else if (arg === '--max-bytes') maxBytes = Number(argv[++i]);
    else if (arg === '--force-fallback') forceFallback = true;
  }
  if (!filePath) {
    console.error('Usage: node consumer_jsonl_tail_adapter.mjs --file <path> [--records K] [--max-bytes B] [--force-fallback]');
    process.exit(2);
  }
  const result = sliceJsonlTailWithMmapChunker(filePath, {
    maxRecords,
    maxBytes,
    binPath: forceFallback ? null : undefined,
  });
  console.log(
    JSON.stringify(
      {
        engine: result.engine,
        fallbackReason: result.fallbackReason,
        fileBytes: result.fileBytes,
        bytesRead: result.bytesRead,
        startOffset: result.startOffset,
        endOffset: result.endOffset,
        recordCount: result.records.length,
      },
      null,
      2,
    ),
  );
}

if (process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href) {
  main(process.argv.slice(2));
}
