// A gateway keeps every open session, so nothing on its disk or in one request may stop it.
import { test, after } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import http from 'node:http';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { runsRust, spawnGateway } from './gateway-process.mjs';
import { stopChild, pidsNaming, reapDir, reapDirSync, onAbnormalExit } from './helpers.mjs';

const POSIX = process.platform !== 'win32';
const made = [];
after(() => { for (const d of made) fs.rmSync(d, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 }); });

const listen = (server) => new Promise(r => server.listen(0, '127.0.0.1', () => r(server.address().port)));
const freePort = async () => {
  const s = net.createServer();
  const port = await listen(s);
  await new Promise(r => s.close(r));
  return port;
};
async function until(check, ms = 10000) {
  for (const end = Date.now() + ms; Date.now() < end; await new Promise(r => setTimeout(r, 50))) {
    const v = await check();
    if (v) return v;
  }
  throw new Error('timed out');
}

async function fixture(t, { files = {}, env = {} } = {}) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'llmsw-robust-'));
  made.push(dir);
  const seen = [];
  const upstream = http.createServer((req, res) => {
    let raw = '';
    req.on('data', c => { raw += c; });
    req.on('end', () => {
      seen.push({ url: req.url, headers: req.headers, body: raw ? JSON.parse(raw) : null });
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify(req.method === 'GET'
        ? { data: [{ id: 'm', context_length: 200000, max_output_tokens: 1000 }] }
        : { choices: [{ index: 0, message: { role: 'assistant', content: 'ok' }, finish_reason: 'stop' }], usage: { prompt_tokens: 1, completion_tokens: 1 } }));
    });
  });
  const baseURL = `http://127.0.0.1:${await listen(upstream)}/v1`;
  const port = await freePort();
  const cfgPath = path.join(dir, 'config.json');
  const config = {
    port, blindfold: { port: await freePort() }, activeProfiles: { claude: 'p', codex: null },
    // A key that somebody pasted into the file with its line break.
    profiles: { p: { name: 'P', mode: 'convert', tool: 'claude', outFormat: 'openai-chat', baseURL, apiKey: 'sk-key\n', defaultModels: { opus: 'm', sonnet: 'ag/m' } } }
  };
  fs.writeFileSync(cfgPath, JSON.stringify(config), { mode: 0o600 });
  for (const [name, content] of Object.entries(files)) fs.writeFileSync(path.join(dir, name), typeof content === 'function' ? content(baseURL) : content);
  let log = '';
  const child = spawnGateway(['--port', String(port)], {
    env: { ...process.env, HOME: dir, USERPROFILE: dir, LLM_SWITCHER_CONFIG: cfgPath, LLM_SWITCHER_STATE_DIR: dir, CLAUDE_CONFIG_DIR: path.join(dir, 'claude'), LLM_SWITCHER_PORT: '', PORT: '', ...env },
    stdio: ['ignore', 'pipe', 'pipe']
  });
  child.stdout.on('data', d => { log += d; });
  child.stderr.on('data', d => { log += d; });
  // The Node gateway starts its interceptor detached, so it lives on when the gateway stops.
  const cancelExitReap = onAbnormalExit(() => reapDirSync(dir, [child.pid]));
  t.after(async () => {
    await stopChild(child);
    upstream.closeAllConnections?.();
    upstream.close();
    await reapDir(dir);
    cancelExitReap();
  });
  const at = (p) => `http://127.0.0.1:${port}${p}`;
  await until(async () => (await fetch(at('/health')).catch(() => null))?.ok);
  const ask = (body, p = '/v1/messages') => fetch(at(p), { method: 'POST', headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ model: 'claude-opus-4-6', max_tokens: 100, messages: [{ role: 'user', content: 'hi' }], ...body }) });
  return { dir, cfgPath, config, child, seen, ask, at, log: () => log };
}

test('a key with a line break and a base URL with a slash too many still work', async (t) => {
  const f = await fixture(t);
  const r = await f.ask({}, '//v1/messages');
  assert.equal(r.status, 200, await r.text());
  assert.equal(f.seen.find(s => s.url.endsWith('/chat/completions')).headers.authorization, 'Bearer sk-key');
});

test('a damaged model-windows.json is repaired and does not stop the gateway', async (t) => {
  const old = Date.now() - 2 * 3_600_000;
  const f = await fixture(t, { files: { 'model-windows.json': (base) => JSON.stringify({ [`p@${base}`]: { at: old, baseURL: base, models: { m: 5, n: 'x' } } }) } });
  await (await f.ask({})).text();
  const m = await until(() => {
    try { return Object.values(JSON.parse(fs.readFileSync(path.join(f.dir, 'model-windows.json'), 'utf8')))[0].models.m?.output && Object.values(JSON.parse(fs.readFileSync(path.join(f.dir, 'model-windows.json'), 'utf8')))[0].models.m; } catch { return null; }
  });
  assert.equal(m.output, 1000);
  assert.equal((await f.ask({})).status, 200);
});

// Written out in full, this schema has about ten million nodes, or a depth of 50,000.
test('a tool schema whose definitions name each other does not stop the gateway', async (t) => {
  const f = await fixture(t);
  const wide = { $ref: '#/$defs/N', $defs: { N: { type: 'object', properties: Object.fromEntries(Array.from({ length: 10 }, (_, i) => [`p${i}`, { $ref: '#/$defs/N' }])) } } };
  const deep = { $ref: '#/$defs/0', $defs: Object.fromEntries(Array.from({ length: 50_000 }, (_, i) => [i, { $ref: `#/$defs/${i + 1}` }])) };
  for (const input_schema of [wide, deep]) {
    const r = await f.ask({ model: 'claude-sonnet-4-6', tools: [{ name: 't', description: 'd', input_schema }] });
    assert.equal(r.status, 200, await r.text());
  }
  assert.equal(f.child.exitCode, null);
});

test('a config of an older release that appears while the gateway runs does not stop its requests', { skip: !runsRust ? 'the Node gateway migrates in its own process' : !POSIX && 'posix' }, async (t) => {
  const bin = fs.mkdtempSync(path.join(os.tmpdir(), 'llmsw-node-'));
  made.push(bin);
  const slowNode = path.join(bin, 'node');
  fs.writeFileSync(slowNode, `#!/bin/sh\n[ "$2" = migrate ] && sleep 3\nexec '${process.execPath}' "$@"\n`, { mode: 0o755 });
  const f = await fixture(t, { env: { LLM_SWITCHER_NODE: slowNode } });
  // The admin worker can migrate the file first, and then the slow Node still sleeps when the gateway stops.
  t.after(() => reapDir(bin));
  const { activeProfiles, ...older } = f.config;
  fs.writeFileSync(`${f.cfgPath}.new`, JSON.stringify({ ...older, activeProfile: 'p' }), { mode: 0o600 });
  fs.renameSync(`${f.cfgPath}.new`, f.cfgPath);
  for (let i = 0; i < 3; i++) {
    const started = Date.now();
    assert.equal((await f.ask({})).status, 200);
    assert.ok(Date.now() - started < 1500, 'a request does not wait for Node');
  }
  const migrated = await until(() => { const c = JSON.parse(fs.readFileSync(f.cfgPath, 'utf8')); return !('activeProfile' in c) && c; });
  assert.equal(migrated.activeProfiles.claude, 'p');
  assert.equal((await f.ask({})).status, 200);
});

test('a token file that every user can read is closed at the start', { skip: !POSIX && 'posix' }, async (t) => {
  const f = await fixture(t, { files: { 'admin.token': 'a'.repeat(64) } });
  assert.equal(fs.statSync(path.join(f.dir, 'admin.token')).mode & 0o777, 0o600);
});

test('a log that nobody reads does not stop the gateway', { skip: !POSIX && 'posix' }, async (t) => {
  const f = await fixture(t);
  f.child.stdout.destroy();
  f.child.stderr.destroy();
  for (let i = 0; i < 3; i++) assert.equal((await f.ask({})).status, 200);
});

test('no process of these tests is left', () => {
  assert.deepEqual(made.flatMap(pidsNaming), []);
});
