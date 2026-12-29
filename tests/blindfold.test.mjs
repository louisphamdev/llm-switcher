// Tests for blindfold/blindfold.mjs — the routing decision of a TLS-intercepting proxy.
//
// Real-world failure (2026-09-20, adversarial review): the first version decided with a
// bare `startsWith(API_PREFIX)` on the raw request target. Node does not normalize a
// request target, but the gateway does (`new URL(...).pathname`). So
// `/backend-api/codex/%2e%2e/api/logs` passed the prefix test, was forwarded as
// `/v1/%2e%2e/api/logs`, and the gateway resolved it to `/api/logs`. The forwarded
// headers also forge a loopback Host, which satisfies the admin API's only guard.
// One request through the proxy could read the provider API key.

import test from 'node:test';
import assert from 'node:assert/strict';
import zlib from 'node:zlib';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { execFileSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import http from 'node:http';
import net from 'node:net';
import {
  isGatewayPath, toGatewayPath, isInterceptedHost, isLocalAddress, checkDestination,
  API_PREFIX, GATEWAY_PREFIX, redactHeaders, captureName, decodeBody, writeCaptureFile,
  relayToGateway, relayUpgradeToGateway
} from '../blindfold/blindfold.mjs';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');

test('a dot-segment escape never reaches the gateway', () => {
  for (const attack of [
    '/backend-api/codex/%2e%2e/api/logs',
    '/backend-api/codex/../api/logs',
    '/backend-api/codex/%2E%2E/%2e%2e/api/fetch-models',
    '/backend-api/codex/a/../../api/save-profile'
  ]) {
    assert.equal(isGatewayPath(attack), false, `must not route: ${attack}`);
  }
});

test('a path that only shares the prefix string is passed through', () => {
  assert.equal(isGatewayPath('/backend-api/codex-usage'), false);
  assert.equal(isGatewayPath('/backend-api/codexfoo'), false);
  assert.equal(isGatewayPath('/backend-api/codex_settings'), false);
});

test('a real Codex API path is routed, and its query string survives', () => {
  assert.equal(isGatewayPath('/backend-api/codex/responses'), true);
  assert.equal(isGatewayPath(API_PREFIX), true);
  assert.equal(toGatewayPath('/backend-api/codex/x?y=1&z=2'), `${GATEWAY_PREFIX}/x?y=1&z=2`);
  assert.equal(toGatewayPath('/backend-api/codex/responses'), `${GATEWAY_PREFIX}/responses`);
});

// A CONNECT to any host outside the table must be tunneled, not intercepted: the process then
// only copies bytes and never holds that host's plaintext. The table of R3 names exactly three
// hosts, and it is an exact lookup — a name that merely ends in one of them is not in it.
test('the host table names exactly three hosts; every other public host is tunneled', () => {
  for (const host of ['api.anthropic.com', 'api.openai.com', 'chatgpt.com']) {
    assert.equal(isInterceptedHost(host), true, `must intercept ${host}`);
    assert.equal(isInterceptedHost(host.toUpperCase()), true, 'DNS case never matters');
  }
  for (const other of ['auth.openai.com', 'api.chatgpt.com', 'openai.com', 'example.com',
    'chatgpt.com.evil.test', 'anthropic.com']) {
    assert.equal(isInterceptedHost(other), false, `must not intercept ${other}`);
  }
});

// The listener is a proxy on loopback, so every local process can ask it for a
// destination. A local destination would turn it into a way to reach a service that
// listens only on this machine. The test runs on the resolved address, never on a spelling.
test('a local or private address is refused', () => {
  for (const local of [
    '127.0.0.1', '127.255.0.9', '0.0.0.0', '::1', '::', '::ffff:127.0.0.1', '::ffff:10.1.2.3',
    '10.0.0.5', '192.168.1.10', '172.16.0.1', '172.31.255.254', '169.254.169.254', 'fe80::1', 'fd00::1', 'not-an-address', ''
  ]) {
    assert.equal(isLocalAddress(local), true, `must refuse ${local || '(empty)'}`);
  }
  // Shared address space (cloud metadata at 100.100.100.200, CGNAT, Tailscale), benchmark and IETF blocks,
  // and IPv4 that NAT64 or 6to4 carries inside an IPv6 address.
  for (const local of ['100.100.100.200', '100.64.0.1', '198.18.0.1', '192.0.0.8', '64:ff9b::a9fe:a9fe', '64:ff9b::10.0.0.5', '2002:7f00:1::1', '2002:c0a8:0101::']) {
    assert.equal(isLocalAddress(local), true, `must refuse ${local}`);
  }
  // A public address that only looks similar stays allowed, also inside NAT64 and 6to4.
  for (const publicHost of ['172.32.0.1', '11.0.0.1', '193.168.1.10', '8.8.8.8', '2606:4700::1111', '64:ff9b::808:808', '2002:0808:0808::1', '100.128.0.1']) {
    assert.equal(isLocalAddress(publicHost), false, `must not refuse ${publicHost}`);
  }
});

test('checkDestination refuses a name when any answer is local, and returns the checked address', async () => {
  const lookupOf = (answers) => async () => answers.map(address => ({ address, family: address.includes(':') ? 6 : 4 }));
  assert.deepEqual(await checkDestination('api.example.test', { lookup: lookupOf(['93.184.216.34']) }), { address: '93.184.216.34' });
  assert.match((await checkDestination('rebind.example.test', { lookup: lookupOf(['93.184.216.34', '127.0.0.1']) })).refused, /local address 127\.0\.0\.1/);
  assert.match((await checkDestination('[::1]', { lookup: lookupOf(['::1']) })).refused, /local/);
  assert.match((await checkDestination('', {})).refused, /no host/);
  const failed = await checkDestination('nx.example.test', { lookup: async () => { throw Object.assign(new Error('x'), { code: 'ENOTFOUND' }); } });
  assert.equal(failed.status, 502);
  // Real resolver, numeric spellings: no network needed.
  for (const spelling of ['2130706433', '0x7f000001', '0', '127.1', 'localhost']) {
    assert.ok((await checkDestination(spelling)).refused, `must refuse ${spelling}`);
  }
});

test('a malformed target is refused rather than guessed', () => {
  for (const bad of ['', null, undefined, 'http://evil.example/backend-api/codex/responses']) {
    assert.equal(isGatewayPath(bad), false, `must not route: ${String(bad)}`);
  }
});

// A capture records what a real client sends, so it must never record how that
// client authenticates. The header name stays so the request shape is still
// readable; only the value goes.
test('capture redaction removes credential values and keeps everything else', () => {
  const out = redactHeaders({
    'Authorization': 'Bearer secret-token',
    'COOKIE': 'session=abc',
    'X-Api-Key': 'sk-123',
    'proxy-authorization': 'Basic zzz',
    'Content-Type': 'application/json',
    'user-agent': 'codex_cli_rs/0.154.0'
  });
  assert.equal(out['Authorization'], '<redacted>');
  assert.equal(out['COOKIE'], '<redacted>', 'matching must be case-insensitive');
  assert.equal(out['X-Api-Key'], '<redacted>');
  assert.equal(out['proxy-authorization'], '<redacted>');
  assert.equal(out['Content-Type'], 'application/json');
  assert.equal(out['user-agent'], 'codex_cli_rs/0.154.0');
  assert.ok(Object.keys(out).includes('Authorization'), 'the header name must survive');
});

// Real-world failure (2026-09-20): a capture of Claude Code recorded 647 bytes of
// gzip for a response that carried a full SSE stream. The client sends
// "accept-encoding: gzip", so reading the wire bytes as UTF-8 stores noise. The
// capture looked like an empty response and the defect was invisible until the
// file was parsed.
test('a compressed response body is decoded for the capture', () => {
  const sse = 'event: message_start\ndata: {"type":"message_start"}\n\n';
  assert.equal(decodeBody(zlib.gzipSync(Buffer.from(sse)), 'gzip'), sse);
  assert.equal(decodeBody(zlib.gzipSync(Buffer.from(sse)), 'GZIP'), sse, 'must be case-insensitive');
  assert.equal(decodeBody(zlib.brotliCompressSync(Buffer.from(sse)), 'br'), sse);
  assert.equal(decodeBody(zlib.deflateSync(Buffer.from(sse)), 'deflate'), sse);
  if (typeof zlib.zstdCompressSync === 'function') assert.equal(decodeBody(zlib.zstdCompressSync(Buffer.from(sse)), 'zstd'), sse);
});

test('an unencoded body is passed through untouched', () => {
  const plain = '{"ok":true}';
  assert.equal(decodeBody(Buffer.from(plain), undefined), plain);
  assert.equal(decodeBody(Buffer.from(plain), 'identity'), plain);
  assert.equal(decodeBody(Buffer.from(plain), ''), plain);
});

// A truncated stream is normal: the client can abort mid-answer. The capture must
// still be written, and it must not store bytes that read like a provider reply.
test('a body that cannot be decoded reports the reason instead of storing noise', () => {
  const broken = zlib.gzipSync(Buffer.from('hello')).subarray(0, 8);
  const out = decodeBody(broken, 'gzip');
  assert.match(out, /^\[capture: cannot decode gzip body of 8 bytes: /);
});

test('capture filenames carry no path separator', () => {
  const n = captureName('post', '/backend-api/codex/responses?stream=true', 1700000000000);
  assert.ok(!/[\\/]/.test(n), `unsafe filename: ${n}`);
  assert.match(n, /^1700000000000-POST-/);
  assert.ok(!n.includes('?'), 'the query string must not reach the filename');
  assert.match(captureName('GET', '/'), /-root\.json$/);
});

// A capture holds full prompts and answers. It must stay private to the owner, and it must
// never be written into a directory that another account created first.
test('captures are written 0600 inside a 0700 directory, never into a foreign directory', { skip: process.platform === 'win32' && 'posix modes' }, () => {
  const base = fs.mkdtempSync(path.join(os.tmpdir(), 'llmsw-cap-'));
  try {
    const dir = path.join(base, 'captures');
    assert.equal(writeCaptureFile(dir, 'a.json', { ok: true }), true);
    assert.equal((fs.statSync(dir).mode & 0o777).toString(8), '700');
    assert.equal((fs.statSync(path.join(dir, 'a.json')).mode & 0o777).toString(8), '600');

    // A symlink planted at the capture path must not redirect captures or re-mode its target.
    const target = path.join(base, 'target');
    fs.mkdirSync(target, { mode: 0o755 });
    fs.chmodSync(target, 0o755);
    fs.symlinkSync(target, path.join(base, 'linked'));
    assert.equal(writeCaptureFile(path.join(base, 'linked'), 'c.json', { ok: true }), false);
    assert.equal((fs.statSync(target).mode & 0o777).toString(8), '755', 'the symlink target keeps its mode');
    assert.deepEqual(fs.readdirSync(target), []);

    const foreign = path.join(base, 'foreign');
    fs.mkdirSync(foreign, { mode: 0o777 });
    const otherUid = (process.getuid?.() ?? 0) + 4242;
    assert.equal(writeCaptureFile(foreign, 'b.json', { ok: true }, { uid: otherUid }), false);
    assert.deepEqual(fs.readdirSync(foreign), [], 'nothing is written into a directory owned by another uid');
  } finally {
    fs.rmSync(base, { recursive: true, force: true });
  }
});

// make-certs.sh writes the CA key. With a directory in /tmp (the documented recipe) another
// account can create it first or plant symlinks, so the script must refuse a directory it
// does not own and must write every file private.
test('make-certs.sh writes private files and refuses a directory it does not own', { skip: (process.platform === 'win32' || !fs.existsSync('/usr/bin/openssl')) && 'posix + openssl' }, () => {
  const base = fs.mkdtempSync(path.join(os.tmpdir(), 'llmsw-certs-'));
  const script = path.join(ROOT, 'blindfold', 'make-certs.sh');
  try {
    const out = path.join(base, 'certs');
    execFileSync('bash', [script, 'example.test', out], { stdio: 'ignore' });
    assert.equal((fs.statSync(out).mode & 0o777).toString(8), '700');
    for (const f of ['ca.key', 'leaf.key', 'ca.pem', 'leaf.pem']) {
      assert.equal((fs.statSync(path.join(out, f)).mode & 0o777).toString(8), '600', f);
    }
    // A failed rebuild (here: no openssl on PATH) must leave the working set untouched.
    const caBefore = fs.readFileSync(path.join(out, 'ca.pem'));
    const bin = fs.mkdtempSync(path.join(base, 'bin-'));
    for (const tool of ['mkdir', 'stat', 'id', 'chmod', 'rm', 'cat', 'dirname', 'mv', 'mktemp']) {
      const real = execFileSync('bash', ['-c', `command -v ${tool}`], { encoding: 'utf8' }).trim();
      fs.symlinkSync(real, path.join(bin, tool));
    }
    let rebuildFailed = false;
    try { execFileSync('/bin/bash', [script, 'example.test', out], { stdio: 'ignore', env: { ...process.env, PATH: bin } }); } catch { rebuildFailed = true; }
    fs.rmSync(bin, { recursive: true, force: true });
    assert.ok(rebuildFailed, 'the rebuild fails without openssl');
    assert.deepEqual(fs.readFileSync(path.join(out, 'ca.pem')), caBefore, 'the previous CA survives a failed rebuild');
    assert.ok(fs.existsSync(path.join(out, 'leaf.key')), 'the previous leaf key survives');
    assert.deepEqual(fs.readdirSync(out).filter(f => f.startsWith('.build')), [], 'no build directory is left behind');

    // /usr/share/doc exists and belongs to root: the script must stop before writing.
    const rootOwned = '/usr/share/doc';
    let failed = false;
    try { execFileSync('bash', [script, 'example.test', rootOwned], { stdio: 'ignore' }); } catch { failed = true; }
    assert.ok(failed, 'a directory owned by another account is refused with a non-zero exit');
    assert.ok(!fs.existsSync(path.join(rootOwned, 'ca.key')));
  } finally {
    fs.rmSync(base, { recursive: true, force: true });
  }
});

// ---- relay behaviour, through the real handlers against a stub gateway ----

const CREDENTIALS = {
  authorization: 'Bearer chatgpt-oauth', 'proxy-authorization': 'Basic x', cookie: 'sid=1',
  'chatgpt-account-id': 'acct-1', 'openai-organization': 'org-1'
};

function listen(server) {
  return new Promise(r => server.listen(0, '127.0.0.1', () => r(server.address().port)));
}

// The gateway port is plain HTTP on loopback. Codex's ChatGPT credentials must never travel
// there: the gateway does not read them, and another account can hold a freed port.
test('the gateway relay strips Codex credentials and keeps tracing headers', async () => {
  const seen = [];
  const stub = http.createServer((req, res) => { seen.push(req.headers); res.end('ok'); });
  stub.on('upgrade', (req, socket) => { seen.push(req.headers); socket.end('HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n'); });
  const stubPort = await listen(stub);
  const front = http.createServer((req, res) => relayToGateway(req, res, { host: '127.0.0.1', port: stubPort }));
  front.on('upgrade', (req, socket, head) => relayUpgradeToGateway(req, socket, head, { host: '127.0.0.1', port: stubPort }));
  const frontPort = await listen(front);
  try {
    const r = await fetch(`http://127.0.0.1:${frontPort}${API_PREFIX}/responses`, { headers: { ...CREDENTIALS, 'x-request-id': 'trace-1' } });
    assert.equal(await r.text(), 'ok');
    await new Promise((resolve, reject) => {
      const s = net.connect(frontPort, '127.0.0.1', () => {
        const extra = Object.entries(CREDENTIALS).map(([k, v]) => `${k}: ${v}`).join('\r\n');
        s.write(`GET ${API_PREFIX}/responses HTTP/1.1\r\nHost: chatgpt.com\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\nx-request-id: trace-2\r\n${extra}\r\n\r\n`);
      });
      s.on('data', () => { s.destroy(); resolve(); });
      s.on('error', reject);
    });
    assert.equal(seen.length, 2);
    for (const h of seen) {
      for (const name of Object.keys(CREDENTIALS)) assert.equal(h[name], undefined, `${name} must not reach the gateway`);
      assert.match(h['x-request-id'], /^trace-/);
    }
  } finally {
    front.close(); stub.close();
  }
});

test('a client that asks to close its connection does not break the next request to the gateway', async () => {
  const seen = [];
  const stub = http.createServer((req, res) => { seen.push(req.headers.connection); req.resume(); req.on('end', () => res.end('ok')); });
  const stubPort = await listen(stub);
  const front = http.createServer((req, res) => relayToGateway(req, res, { host: '127.0.0.1', port: stubPort }));
  const frontPort = await listen(front);
  const ask = () => new Promise((resolve, reject) => {
    const started = Date.now();
    const s = net.connect(frontPort, '127.0.0.1', () => s.write(`POST ${API_PREFIX}/responses HTTP/1.1\r\nHost: chatgpt.com\r\nConnection: close\r\nContent-Length: 2\r\n\r\n{}`));
    let text = '';
    s.on('data', d => { text += d; });
    s.on('end', () => resolve({ status: text.split('\r\n')[0], ms: Date.now() - started }));
    s.on('error', reject);
  });
  try {
    for (let i = 0; i < 4; i++) {
      const { status, ms } = await ask();
      assert.equal(status, 'HTTP/1.1 200 OK');
      assert.ok(ms < 2000, `the connection closed after ${ms} ms`);
    }
    assert.ok(!seen.includes('close'), 'the header of one connection must not reach another');
  } finally {
    front.close(); stub.close(); stub.closeAllConnections?.();
  }
});

test('the gateway relay ends the client response when the gateway dies mid-body', async () => {
  const stub = http.createServer((req, res) => { res.writeHead(200, { 'content-type': 'text/event-stream' }); res.write('data: partial\n\n'); setTimeout(() => res.socket.destroy(), 50); });
  const stubPort = await listen(stub);
  const front = http.createServer((req, res) => relayToGateway(req, res, { host: '127.0.0.1', port: stubPort }));
  const frontPort = await listen(front);
  try {
    const outcome = await new Promise(resolve => {
      const timer = setTimeout(() => resolve('hung'), 2000);
      http.get({ host: '127.0.0.1', port: frontPort, path: `${API_PREFIX}/responses` }, (res) => {
        res.on('data', () => {});
        res.on('close', () => { clearTimeout(timer); resolve('ended'); });
      }).on('error', () => { clearTimeout(timer); resolve('ended'); });
    });
    assert.equal(outcome, 'ended');
  } finally {
    front.close(); stub.close();
  }
});

test('the gateway relay closes the upstream request when the client aborts', async () => {
  let upstreamClosed;
  const closed = new Promise(r => { upstreamClosed = r; });
  const stub = http.createServer((req, res) => { res.writeHead(200); res.write('start'); req.socket.on('close', upstreamClosed); });
  const stubPort = await listen(stub);
  const front = http.createServer((req, res) => relayToGateway(req, res, { host: '127.0.0.1', port: stubPort }));
  const frontPort = await listen(front);
  try {
    const client = http.get({ host: '127.0.0.1', port: frontPort, path: `${API_PREFIX}/responses` }, (res) => {
      res.once('data', () => client.destroy());
    });
    client.on('error', () => {});
    const result = await Promise.race([closed.then(() => 'closed'), new Promise(r => setTimeout(() => r('still open'), 2000))]);
    assert.equal(result, 'closed');
  } finally {
    front.close(); stub.close();
  }
});
