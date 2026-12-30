// test_consumer_jsonl_tail_adapter.mjs — 0-dependency smoke & parity test for consumer_jsonl_tail_adapter.mjs
import assert from 'node:assert/strict';
import { existsSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { pathToFileURL } from 'node:url';

import {
  resolveMmapChunkerBinary,
  sliceJsonlTailFallback,
  sliceJsonlTailWithMmapChunker,
} from './consumer_jsonl_tail_adapter.mjs';

test('mmap-chunker binary is resolved and returns exact parity with JS fallback on edge cases', () => {
  const bin = resolveMmapChunkerBinary();
  assert.ok(bin && existsSync(bin), `expected mmap-chunker binary to exist, got ${bin}`);

  const tmp = mkdtempSync(path.join(os.tmpdir(), 'mmap-consumer-test-'));
  try {
    // 1. Standard UTF-8 multi-byte + variable-length JSONL
    const utf8Path = path.join(tmp, 'utf8.jsonl');
    const lines = [];
    for (let i = 0; i < 400; i++) {
      lines.push(JSON.stringify({ seq: i, label: `μs-✓-${i}`, pad: 'a'.repeat((i * 19) % 180) }));
    }
    writeFileSync(utf8Path, lines.join('\n') + '\n', 'utf8');

    for (const opts of [
      { maxRecords: 5, maxBytes: 4096 },
      { maxRecords: 50, maxBytes: 8192 },
      { maxRecords: 200, maxBytes: 2048 },
      { maxRecords: 10, maxBytes: null },
      { maxRecords: null, maxBytes: 4096 },
    ]) {
      const nativeRes = sliceJsonlTailWithMmapChunker(utf8Path, opts);
      const fallbackRes = sliceJsonlTailFallback(utf8Path, opts);
      assert.equal(nativeRes.engine, 'mmap-chunker');
      assert.equal(nativeRes.fallbackReason, null);
      assert.equal(nativeRes.startOffset, fallbackRes.startOffset);
      assert.equal(nativeRes.endOffset, fallbackRes.endOffset);
      assert.deepEqual(nativeRes.records, fallbackRes.records);
      assert.ok(nativeRes.records.length > 0);
    }

    // 2. No trailing newline + CRLF
    const crlfPath = path.join(tmp, 'crlf-no-eof-nl.jsonl');
    writeFileSync(
      crlfPath,
      '{"id":1,"msg":"first"}\r\n{"id":2,"msg":"second"}\r\n{"id":3,"msg":"no-nl"}',
      'utf8',
    );
    const crlfNative = sliceJsonlTailWithMmapChunker(crlfPath, { maxRecords: 2, maxBytes: 4096 });
    const crlfFallback = sliceJsonlTailFallback(crlfPath, { maxRecords: 2, maxBytes: 4096 });
    assert.equal(crlfNative.engine, 'mmap-chunker');
    assert.deepEqual(crlfNative.records, crlfFallback.records);
    assert.deepEqual(
      crlfNative.records.map((r) => r.data.id),
      [2, 3],
    );

    // 3. Oversized last record > maxBytes must return 0 records (never tear a record)
    const bigPath = path.join(tmp, 'oversized.jsonl');
    writeFileSync(bigPath, `{"seq":0,"blob":"${'z'.repeat(2048)}"}\n`, 'utf8');
    const bigNative = sliceJsonlTailWithMmapChunker(bigPath, { maxRecords: 5, maxBytes: 128 });
    const bigFallback = sliceJsonlTailFallback(bigPath, { maxRecords: 5, maxBytes: 128 });
    assert.equal(bigNative.engine, 'mmap-chunker');
    assert.equal(bigNative.records.length, 0);
    assert.deepEqual(bigNative.records, bigFallback.records);

    // 4. Empty file
    const emptyPath = path.join(tmp, 'empty.jsonl');
    writeFileSync(emptyPath, '', 'utf8');
    const emptyNative = sliceJsonlTailWithMmapChunker(emptyPath, { maxRecords: 5, maxBytes: 1024 });
    assert.equal(emptyNative.engine, 'mmap-chunker');
    assert.equal(emptyNative.fileBytes, 0);
    assert.equal(emptyNative.records.length, 0);
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
});

test('graceful fallback triggers transparently when binary is missing or fails', () => {
  const tmp = mkdtempSync(path.join(os.tmpdir(), 'mmap-consumer-fb-'));
  try {
    const file = path.join(tmp, 'events.jsonl');
    writeFileSync(
      file,
      '{"seq":1,"ok":true}\n{"seq":2,"ok":true}\n{"seq":3,"ok":true}\n',
      'utf8',
    );
    const nativeRes = sliceJsonlTailWithMmapChunker(file, { maxRecords: 2, maxBytes: 4096 });
    const missingRes = sliceJsonlTailWithMmapChunker(file, {
      maxRecords: 2,
      maxBytes: 4096,
      binPath: path.join(tmp, 'does-not-exist-mmap-chunker.exe'),
    });
    const disabledRes = sliceJsonlTailWithMmapChunker(file, {
      maxRecords: 2,
      maxBytes: 4096,
      binPath: null,
    });

    assert.equal(nativeRes.engine, 'mmap-chunker');
    assert.equal(missingRes.engine, 'js-pread-fallback');
    assert.ok(missingRes.fallbackReason && missingRes.fallbackReason.length > 0);
    assert.equal(disabledRes.engine, 'js-pread-fallback');
    assert.equal(disabledRes.fallbackReason, 'binary-unavailable');
    assert.deepEqual(missingRes.records, nativeRes.records);
    assert.deepEqual(disabledRes.records, nativeRes.records);
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
});

test('native and fallback return the expected tail of a generated JSONL ledger', () => {
  const tmp = mkdtempSync(path.join(os.tmpdir(), 'mmap-consumer-ledger-'));
  try {
    const file = path.join(tmp, 'ledger.jsonl');
    const records = Array.from({ length: 200 }, (_, seq) => ({ seq, event: 'Prüfung' }));
    writeFileSync(file, records.map((record) => JSON.stringify(record)).join('\n') + '\n');
    const options = { maxRecords: 20, maxBytes: 32768 };
    const native = sliceJsonlTailWithMmapChunker(file, options);
    const fallback = sliceJsonlTailFallback(file, options);
    assert.equal(native.engine, 'mmap-chunker');
    assert.equal(native.fallbackReason, null);
    assert.deepEqual(native.records.map((record) => record.data), records.slice(-20));
    assert.equal(native.startOffset, fallback.startOffset);
    assert.equal(native.endOffset, fallback.endOffset);
    assert.deepEqual(native.records, fallback.records);
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
});

test('leading-dash filename works natively via -- end-of-options without fallback', () => {
  const tmp = mkdtempSync(path.join(os.tmpdir(), 'mmap-consumer-dash-'));
  const prevCwd = process.cwd();
  try {
    const dashName = '-leading-dash-ledger.jsonl';
    const fullPath = path.join(tmp, dashName);
    writeFileSync(
      fullPath,
      '{"seq":1,"tag":"a"}\n{"seq":2,"tag":"b"}\n{"seq":3,"tag":"c"}\n',
      'utf8',
    );
    process.chdir(tmp);
    const native = sliceJsonlTailWithMmapChunker(dashName, { maxRecords: 2, maxBytes: 4096 });
    const fallback = sliceJsonlTailFallback(dashName, { maxRecords: 2, maxBytes: 4096 });
    assert.equal(native.engine, 'mmap-chunker');
    assert.equal(native.fallbackReason, null);
    assert.deepEqual(native.records, fallback.records);
    assert.deepEqual(
      native.records.map((r) => r.data.seq),
      [2, 3],
    );
  } finally {
    process.chdir(prevCwd);
    rmSync(tmp, { recursive: true, force: true });
  }
});
