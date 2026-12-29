// Gives the same inputs to the Node functions and to their Rust ports, and compares every result.
// Build the other side first: cargo build --example parity. Without it the tests are skipped.
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

export const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const BIN = process.env.LLM_SWITCHER_PARITY_BIN || path.join(ROOT, 'rust', 'target', 'debug', 'examples', process.platform === 'win32' ? 'parity.exe' : 'parity');
export const skip = !fs.existsSync(BIN) && 'the Rust example "parity" is not built';

// Seeded, so a failure repeats.
export function rng(seed) {
  let s = seed >>> 0;
  const next = () => { s = (s + 0x6d2b79f5) >>> 0; let t = Math.imul(s ^ (s >>> 15), 1 | s); t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t; return ((t ^ (t >>> 14)) >>> 0) / 4294967296; };
  return { next, int: n => Math.floor(next() * n), pick: a => a[Math.floor(next() * a.length)], chance: p => next() < p };
}

// `tidy` hides what is random in both builds.
export function compare(cases, node, tidy = text => text) {
  const input = cases.map(c => JSON.stringify(c)).join('\n') + '\n';
  const r = spawnSync(BIN, { input, encoding: 'utf8', maxBuffer: 1 << 30 });
  assert.equal(r.status, 0, r.stderr);
  const lines = r.stdout.trimEnd().split('\n');
  assert.equal(lines.length, cases.length);
  let changed = 0;
  const bad = [];
  cases.forEach((c, i) => {
    const want = JSON.parse(tidy(JSON.stringify(node[c.fn](...structuredClone(c.args)))));
    const at = difference(want, JSON.parse(tidy(lines[i])));
    if (at) bad.push(`${at}\n    ${c.fn}(${JSON.stringify(c.args).slice(0, 1500)})`);
    if (JSON.stringify(want) !== JSON.stringify(c.args[0])) changed++;
  });
  // One line for each kind of difference: many cases usually fail for one reason.
  const kinds = new Map(bad.map(b => [b.split('\n')[0].replace(/\[\d+\]/g, '[]').slice(0, 120), b]));
  assert.equal(bad.length, 0, `${bad.length} of ${cases.length} cases differ:\n${[...kinds.values()].slice(0, 12).join('\n')}`);
  return changed;
}

// The path and the two values of the first place where the results differ.
function difference(node, rust, at = '$') {
  const plain = v => v !== null && typeof v === 'object';
  if (plain(node) && plain(rust) && Array.isArray(node) === Array.isArray(rust)) {
    for (const k of new Set([...Object.keys(node), ...Object.keys(rust)])) {
      const found = difference(node[k], rust[k], Array.isArray(node) ? `${at}[${k}]` : `${at}.${k}`);
      if (found) return found;
    }
    return null;
  }
  return Object.is(node, rust) ? null : `${at}: Node ${JSON.stringify(node)?.slice(0, 200)}, Rust ${JSON.stringify(rust)?.slice(0, 200)}`;
}
