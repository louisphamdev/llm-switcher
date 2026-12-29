// A gateway keeps every open session, so nothing on its disk or in one request may stop it.
import './own-certs.mjs';
import { test, after } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import http from 'node:http';
import https from 'node:https';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { runsRust, spawnGateway } from './gateway-process.mjs';
import { stopChild, pidsNaming, reapDir, reapDirSync, onAbnormalExit } from './helpers.mjs';
import { openResponsesWs } from './ws-client.mjs';

const POSIX = process.platform !== 'win32';
const CERTS = process.env.LLM_SWITCHER_BLINDFOLD_CERTS;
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

async function fixture(t, { files = {}, env = {}, answer = null } = {}) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'llmsw-robust-'));
  made.push(dir);
  const seen = [];
  const upstream = http.createServer((req, res) => {
    let raw = '';
    req.on('data', c => { raw += c; });
    req.on('end', () => {
      seen.push({ url: req.url, headers: req.headers, body: raw ? JSON.parse(raw) : null });
      if (answer && req.method === 'POST') return answer(req, res);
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
  return { port, dir, cfgPath, config, child, seen, ask, at, log: () => log };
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

test('a schema and a tool result with 500 levels reach the upstream whole', async (t) => {
  const f = await fixture(t);
  let input_schema = { type: 'string' }, content = 'x';
  for (let i = 0; i < 250; i++) input_schema = { type: 'object', properties: { a: input_schema } };
  for (let i = 0; i < 250; i++) content = [{ type: 'tool_result', tool_use_id: 'a', content }];
  const r = await f.ask({ tools: [{ name: 't', description: 'd', input_schema }], messages: [{ role: 'user', content }] });
  assert.equal(r.status, 200, await r.text());
  const sent = JSON.stringify(f.seen.find(s => s.url.endsWith('/chat/completions')).body.tools[0].function.parameters);
  assert.equal(sent.split('"properties"').length - 1, 250);
});

// A deeper body than the stack can hold would end the whole process, not this one request.
test('a body with 100,000 levels does not stop the gateway', async (t) => {
  const f = await fixture(t);
  const r = await fetch(f.at('/v1/messages'), { method: 'POST', headers: { 'content-type': 'application/json' },
    body: `{"model":"claude-opus-4-6","messages":[{"role":"user","content":${'['.repeat(100_000)}${']'.repeat(100_000)}}]}` });
  await r.text();
  assert.equal((await f.ask({})).status, 200);
  assert.equal(f.child.exitCode, null);
});

test('an upstream that switches protocols is an error for the client', async (t) => {
  const f = await fixture(t, { answer: req => req.socket.end('HTTP/1.1 101 Switching Protocols\r\nUpgrade: x\r\nConnection: Upgrade\r\n\r\n') });
  const r = await f.ask({});
  assert.equal(r.status, 502, await r.text());
});

test('a WebSocket message of any JSON type does not stop the gateway', async (t) => {
  const f = await fixture(t);
  const ws = await openResponsesWs(f.port);
  t.after(ws.close);
  for (const message of [null, 5, 'x', [], { type: 5 }, { type: 'session.update' }]) ws.send(message);
  await until(() => ws.messages.some(m => m.type === 'session.updated'));
  assert.equal((await f.ask({})).status, 200);
});

test('a request with 500 headers is served', async (t) => {
  const f = await fixture(t);
  const headers = Object.fromEntries(Array.from({ length: 500 }, (_, i) => [`x-h${i}`, 'v']));
  const r = await fetch(f.at('/health'), { headers });
  assert.equal(r.status, 200);
});

test('a config of an older release that appears while the gateway runs does not stop its requests', { skip: !runsRust && 'the Node gateway migrates in its own process' }, async (t) => {
  const bin = fs.mkdtempSync(path.join(os.tmpdir(), 'llmsw-node-'));
  made.push(bin);
  const slowNode = path.join(bin, 'node');
  fs.writeFileSync(slowNode, `#!/bin/sh\n[ "$2" = migrate ] && sleep 3\nexec '${process.execPath}' "$@"\n`, { mode: 0o755 });
  // Windows cannot start a shell script as a program: there, the migration runs at its own speed.
  const f = await fixture(t, { env: POSIX ? { LLM_SWITCHER_NODE: slowNode } : {} });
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

// A proxy that sends every request to one local port and records what it was asked for. For an http://
// upstream, Node 22 and 24 and the Rust gateway open a tunnel with CONNECT, and Node 26 sends the whole URL.
async function connectProxy(t, port) {
  const asked = [];
  const proxy = http.createServer((req, res) => {
    if (!req.url.startsWith('http://')) { asked.push(`plain ${req.url}`); res.writeHead(500).end(); return; }
    const target = new URL(req.url);
    const { 'proxy-authorization': auth, 'proxy-connection': _, ...headers } = req.headers;
    asked.push(`${target.hostname}:${target.port || 80} ${auth}`);
    const up = http.request({ host: '127.0.0.1', port: port(), method: req.method, path: target.pathname + target.search, headers, agent: false }, (ur) => { res.writeHead(ur.statusCode, ur.headers); ur.pipe(res); });
    up.on('error', () => { if (res.headersSent) res.destroy(); else res.writeHead(502).end(); });
    res.on('close', () => up.destroy());
    req.pipe(up);
  });
  proxy.on('connect', (req, client, head) => {
    asked.push(`${req.url} ${req.headers['proxy-authorization']}`);
    const up = net.connect(port(), '127.0.0.1', () => { client.write('HTTP/1.1 200 Connection Established\r\n\r\n'); if (head.length) up.write(head); up.pipe(client).pipe(up); });
    client.on('error', () => up.destroy());
    up.on('error', () => client.end('HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n'));
  });
  const at = await listen(proxy);
  t.after(() => { proxy.closeAllConnections?.(); proxy.close(); });
  const url = `http://us%40er:pa%3Ass@127.0.0.1:${at}`;
  // The start of a gateway reads the official model lists through the proxy too.
  const upstreamCalls = () => asked.filter(a => !/^api\.(anthropic|openai)\.com:443 /.test(a));
  return { asked, upstreamCalls, env: { HTTP_PROXY: url, HTTPS_PROXY: url, http_proxy: url, https_proxy: url, NO_PROXY: '', no_proxy: '' } };
}
const [major, minor] = process.versions.node.split('.').map(Number);
const noProxySupport = !runsRust && !(major > 24 || (major === 24 && minor >= 5) || (major === 22 && minor >= 21)) && 'this Node.js has no NODE_USE_ENV_PROXY';
const toUpstream = (f, baseURL) => {
  f.config.profiles.p.baseURL = baseURL;
  fs.writeFileSync(`${f.cfgPath}.new`, JSON.stringify(f.config), { mode: 0o600 });
  fs.renameSync(`${f.cfgPath}.new`, f.cfgPath);
};

test('NODE_USE_ENV_PROXY sends the calls to an upstream through the proxy, but not the local ones', { skip: noProxySupport }, async (t) => {
  let port = 0;
  const proxy = await connectProxy(t, () => port);
  const f = await fixture(t, { env: { ...proxy.env, NODE_USE_ENV_PROXY: '1' } });
  port = Number(new URL(f.config.profiles.p.baseURL).port);
  assert.equal((await f.ask({})).status, 200);
  assert.deepEqual(proxy.upstreamCalls(), [], 'a local upstream is reached directly');
  // The admin API too: with the Rust gateway it runs in a process of its own.
  const token = fs.readFileSync(path.join(f.dir, 'admin.token'), 'utf8').trim();
  const models = (baseURL) => fetch(f.at('/api/fetch-models'), { method: 'POST', headers: { 'content-type': 'application/json', 'x-llm-switcher-token': token }, body: JSON.stringify({ baseURL, apiKey: 'k' }) }).then(r => r.json());
  assert.deepEqual((await models(f.config.profiles.p.baseURL)).models, ['m']);
  assert.deepEqual(proxy.upstreamCalls(), []);

  f.seen.length = 0;
  toUpstream(f, 'http://upstream.invalid/v1');
  assert.equal((await f.ask({})).status, 200, f.log());
  assert.ok(f.seen.some(s => s.url === '/v1/chat/completions'));
  const basic = `Basic ${Buffer.from('us@er:pa:ss').toString('base64')}`;
  const calls = proxy.upstreamCalls();
  assert.ok(calls.length > 0 && calls.every(a => a === `upstream.invalid:80 ${basic}`), calls.join());
  assert.equal(f.seen.some(s => s.headers['proxy-authorization']), false, 'the upstream never gets the password of the proxy');
  assert.deepEqual((await models('http://upstream.invalid/v1')).models, ['m']);
});

test('an HTTPS upstream works through the proxy, and a proxy that refuses is an error for the client', { skip: noProxySupport }, async (t) => {
  let port = 0;
  const proxy = await connectProxy(t, () => port);
  const f = await fixture(t, { env: { ...proxy.env, NODE_USE_ENV_PROXY: '1', NODE_EXTRA_CA_CERTS: path.join(CERTS, 'ca.pem') } });
  const secure = https.createServer({ key: fs.readFileSync(path.join(CERTS, 'leaf.key')), cert: fs.readFileSync(path.join(CERTS, 'leaf.pem')) }, (req, res) => {
    req.resume();
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ choices: [{ index: 0, message: { role: 'assistant', content: 'over TLS' }, finish_reason: 'stop' }] }));
  });
  port = await listen(secure);
  t.after(() => { secure.closeAllConnections?.(); secure.close(); });
  toUpstream(f, 'https://chatgpt.com/v1');
  const answer = await f.ask({});
  assert.equal(answer.status, 200, f.log());
  assert.equal((await answer.json()).content[0].text, 'over TLS');
  assert.match(proxy.upstreamCalls().join(), /^chatgpt\.com:443 Basic /);
  port = 9;   // nothing listens there, so the proxy answers 502
  toUpstream(f, 'https://other.invalid/v1');
  assert.equal((await f.ask({})).status, 502);
});

test('without NODE_USE_ENV_PROXY the proxy variables do nothing', async (t) => {
  const proxy = await connectProxy(t, () => 9);
  const f = await fixture(t, { env: { ...proxy.env, NODE_USE_ENV_PROXY: '', NODE_OPTIONS: '' } });
  toUpstream(f, 'http://upstream.invalid/v1');
  assert.equal((await f.ask({})).status, 502);
  assert.deepEqual(proxy.asked, []);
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
