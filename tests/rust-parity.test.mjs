// Gives the same inputs to the Node functions and to their Rust ports, and compares every result.
// Build the other side first: cargo build --example parity. Without it the tests are skipped.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import * as tv from '../toolvocab.mjs';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const BIN = process.env.LLM_SWITCHER_PARITY_BIN || path.join(ROOT, 'rust', 'target', 'debug', 'examples', 'parity');
const skip = !fs.existsSync(BIN) && 'the Rust example "parity" is not built';

// Seeded, so a failure repeats.
function rng(seed) {
  let s = seed >>> 0;
  const next = () => { s = (s + 0x6d2b79f5) >>> 0; let t = Math.imul(s ^ (s >>> 15), 1 | s); t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t; return ((t ^ (t >>> 14)) >>> 0) / 4294967296; };
  return { next, int: n => Math.floor(next() * n), pick: a => a[Math.floor(next() * a.length)], chance: p => next() < p };
}

function compare(cases, node) {
  const input = cases.map(c => JSON.stringify(c)).join('\n') + '\n';
  const r = spawnSync(BIN, { input, encoding: 'utf8', maxBuffer: 1 << 30 });
  assert.equal(r.status, 0, r.stderr);
  const lines = r.stdout.trimEnd().split('\n');
  assert.equal(lines.length, cases.length);
  let changed = 0;
  cases.forEach((c, i) => {
    const want = JSON.parse(JSON.stringify(node[c.fn](...c.args)));
    assert.deepEqual(JSON.parse(lines[i]), want, `${c.fn}(${JSON.stringify(c.args).slice(0, 1500)})`);
    if (JSON.stringify(want) !== JSON.stringify(c.args[0])) changed++;
  });
  return changed;
}

const NAMES = ['Bash', 'PowerShell', 'Read', 'read', 'Write', 'Edit', 'MultiEdit', 'Glob', 'Grep', 'ToolSearch', 'TodoWrite', 'TaskList', 'WebFetch', 'WebSearch',
  'shell', 'exec_command', 'apply_patch', 'update_plan', 'read_file', 'list_dir', 'str_replace_editor', 'run_shell_command', 'readFile2Go', 'open-url', 'tool', 'Agent', 'Monitor',
  'mcp__github__create_issue', 'mcp__github__read_file', 'mcp__a__b___c', 'mcp__Upper__x', 'a__b__', 'my.dotted.name', 'my_dotted_name', '9lives', 'đọc_file', 'x😀y', '',
  `mcp__a_very_long_server_name__${'segment_'.repeat(8)}one`, `mcp__a_very_long_server_name__${'segment_'.repeat(8)}two`, `mcp__plugin_context7_context7__${'q'.repeat(50)}-docs`];
const KEYS = ['file_path', 'filePath', 'file-path', 'path', 'command', 'cmd', 'cd', 'query', 'pattern', 'patch', 'password', 'pwd', 'dir', 'dir_path', 'limit', 'offset', 'url', '_', 'timeout_ms', 'timeout'];

test('toolvocab: names, aliases and mentions', { skip }, () => {
  const r = rng(1);
  const word = () => r.chance(0.7) ? r.pick(NAMES) : Array.from({ length: r.int(90) }, () => r.pick([...'abzAZ09_-. é😀'])).join('');
  const cases = [];
  for (let i = 0; i < 3000; i++) {
    const options = { allowHyphens: r.chance(0.5) };
    const names = Array.from({ length: 1 + r.int(7) }, word);
    cases.push({ fn: 'sanitizeToolName', args: [word(), options] }, { fn: 'tokenize', args: [word()] }, { fn: 'nameMap', args: [names, options] });
    const ir = { tools: names.slice(0, 2).map(name => ({ name })), messages: [{ role: 'assistant', toolCalls: names.slice(2, 4).map(name => ({ name })) }, { role: 'tool', name: names[4] }], toolChoice: names[5] ? { name: names[5] } : 'auto' };
    cases.push({ fn: 'nameMapForIR', args: [ir, options, names] });
    const pairs = [...new Set(names)].map(n => [n, tv.sanitizeToolName(n, options)]);
    const text = Array.from({ length: r.int(14) }, () => r.pick([word(), word(), ' ', ', ', '-', '_', '(', '`', 'and', '.'])).join('');
    cases.push({ fn: 'mentions', args: [text, pairs] });
  }
  compare(cases, {
    sanitizeToolName: tv.sanitizeToolName,
    tokenize: tv.tokenize,
    nameMap: (names, o) => { const m = tv.createToolNameMap(names, o); return names.map(n => m.name(n)); },
    nameMapForIR: (ir, o, names) => { const m = tv.toolNameMapForIR(ir, o); return names.map(n => m.name(n)); },
    mentions: (text, pairs) => tv.rewriteToolNameMentions(text, new Map(pairs))
  });
});

test('toolvocab: a tool call comes back in the declared vocabulary', { skip }, () => {
  const r = rng(2);
  const value = () => r.pick(['text', '', 5, 0, true, null, ['a'], { b: 1 }, 'use Read or mcp__github__create_issue']);
  const object = () => Object.fromEntries(Array.from({ length: r.int(5) }, () => [r.pick(KEYS), value()]));
  const cases = [];
  for (let i = 0; i < 12000; i++) {
    const tools = Array.from({ length: r.int(7) }, () => ({
      name: r.pick(NAMES), ...(r.chance(0.1) ? { side: 'provider' } : {}),
      ...(r.chance(0.9) ? { parameters: { type: 'object', properties: Object.fromEntries(Array.from({ length: r.int(5) }, () => [r.pick(KEYS), { type: 'string' }])) } } : {})
    }));
    const options = { allowHyphens: r.chance(0.5), names: r.chance(0.3) ? [r.pick(NAMES), r.pick(NAMES)] : [] };
    const upstream = r.chance(0.5) || !tools.length ? r.pick(NAMES) : tv.sanitizeToolName(r.pick(tools).name, options);
    const args = r.chance(0.1) ? r.pick(['', '{"a":', '[]', '"x"', 'null', '5']) : JSON.stringify(object());
    cases.push({ fn: 'repair', args: [tools, options, upstream, args] });
  }
  let renamed = 0;
  compare(cases, {
    repair: (tools, o, name, args) => {
      const v = tv.createToolVocab(tools, o);
      const fixed = v.repair(name, args);
      if (fixed.renamed || fixed.args !== args) renamed++;
      return [fixed.name, fixed.args, v.isShortened(name), v.needsArgsRewrite(name)];
    }
  });
  assert.ok(renamed > 500, `only ${renamed} cases changed something: the inputs prove nothing`);
});
