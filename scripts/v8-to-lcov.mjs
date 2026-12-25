#!/usr/bin/env node
/**
 * v8-to-lcov.mjs — Convert Node's built-in V8 coverage output (NODE_V8_COVERAGE
 * directory) into lcov format for Codecov.
 *
 * No dependencies: reads the raw JSON dumps Node writes under NODE_V8_COVERAGE,
 * maps byte offsets back to line numbers using each source file, and emits one
 * lcov record per shipped browser-client source. Line-level granularity is
 * approximate (V8 reports function ranges, not lines); Codecov accepts this —
 * it's the same tradeoff nyc's "none" reporter mode makes.
 *
 * Scope: only web/ ES modules are reported. Excluded: tests/ and *.test.mjs
 * (coverage of the tests themselves is noise), scripts/ (repo utility tooling,
 * not shipped code), web/sw.js (PWA glue with no testable logic), and
 * node_modules.
 *
 * Merge semantics: each Node test file emits its own dump; the same module can
 * appear in several dumps with different hit counts. Lines are max-merged
 * across all dumps, so a line executed in any run is covered. Lines that no
 * dump ever executed stay out of the report (lcov treats missing DA lines as
 * non-executable rather than uncovered — conservative, never overstates).
 *
 * Usage: node scripts/v8-to-lcov.mjs <v8-coverage-dir> [repo-root] > coverage.info
 */

import { readFileSync, readdirSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const [covDirArg, repoRootArg] = process.argv.slice(2);
if (!covDirArg) {
  console.error('usage: v8-to-lcov.mjs <v8-coverage-dir> [repo-root]');
  process.exit(2);
}
const covDir = resolve(covDirArg);
const repoRoot = resolve(repoRootArg ?? join(fileURLToPath(import.meta.url), '../..'));

// Shipped browser-client sources only. sw.js is excluded: 4 lines of PWA glue,
// never imported by the Node test run.
const EXCLUDED = new Set(['web/sw.js']);

function isProjectFile(absPath) {
  const rel = absPath.slice(repoRoot.length + 1);
  if (rel.includes('node_modules')) return false;
  if (!rel.startsWith('web/') || !rel.endsWith('.mjs')) return false;
  return !EXCLUDED.has(rel);
}

/** Cached source text + line-start byte offsets per file. */
const sources = new Map(); // filePath -> { text, starts }

function loadSource(filePath) {
  if (sources.has(filePath)) return sources.get(filePath);
  let text;
  try {
    text = readFileSync(filePath, 'utf8');
  } catch {
    return null; // source unavailable — skip record
  }
  const starts = [0];
  for (let i = 0; i < text.length; i++) {
    if (text[i] === '\n') starts.push(i + 1);
  }
  const src = { text, starts };
  sources.set(filePath, src);
  return src;
}

function offsetToLine(starts, offset) {
  // Binary search: largest line-start <= offset.
  let lo = 0, hi = starts.length - 1;
  while (lo < hi) {
    const mid = (lo + hi + 1) >> 1;
    if (starts[mid] <= offset) lo = mid; else hi = mid - 1;
  }
  return lo + 1; // 1-based
}

/** Byte offset of the first non-whitespace character on a line, or null. */
function firstNonWs(src, from, to) {
  for (let i = from; i < to; i++) {
    const c = src.text[i];
    if (c !== ' ' && c !== '\t' && c !== '\r' && c !== '\n') return i;
  }
  return null;
}

// Merge every dump: filePath -> Map<line, maxHits>.
const merged = new Map();
for (const file of readdirSync(covDir)) {
  if (!file.endsWith('.json')) continue;
  let dump;
  try {
    dump = JSON.parse(readFileSync(join(covDir, file), 'utf8'));
  } catch {
    continue; // partial write — ignore
  }
  for (const result of dump.result ?? []) {
    let url;
    try {
      url = new URL(result.url);
    } catch {
      continue;
    }
    if (url.protocol !== 'file:') continue;
    const filePath = fileURLToPath(url.href);
    if (!isProjectFile(filePath)) continue;
    const src = loadSource(filePath);
    if (!src) continue;

    let lines = merged.get(filePath);
    if (!lines) { lines = new Map(); merged.set(filePath, lines); }
    const lineCount = src.starts.length;
    for (const fn of result.functions ?? []) {
      for (const range of fn.ranges ?? []) {
        // Mark every code-bearing line inside the range with this range's hit
        // count; max-merge across ranges/dumps so any executed overlap wins.
        const from = offsetToLine(src.starts, range.startOffset);
        const to = offsetToLine(src.starts, Math.max(range.startOffset, range.endOffset - 1));
        for (let ln = from; ln <= to && ln <= lineCount; ln++) {
          const lineStart = src.starts[ln - 1];
          const lineEnd = ln < lineCount ? src.starts[ln] : src.text.length;
          const codeStart = firstNonWs(src, lineStart, lineEnd);
          if (codeStart === null) continue;                // blank line
          if (codeStart >= range.endOffset) continue;      // line begins after the range
          lines.set(ln, Math.max(lines.get(ln) ?? 0, range.count));
        }
      }
    }
  }
}

const records = [];
for (const [filePath, lines] of [...merged.entries()].sort()) {
  if (lines.size === 0) continue;
  const rec = ['TN:', `SF:${filePath}`];
  let lh = 0;
  const sorted = [...lines.entries()].sort((a, b) => a[0] - b[0]);
  for (const [ln, count] of sorted) {
    rec.push(`DA:${ln},${count}`);
    if (count > 0) lh++;
  }
  rec.push(`LF:${sorted.length}`, `LH:${lh}`, 'end_of_record');
  records.push(rec.join('\n'));
}

console.log(records.join('\n'));
