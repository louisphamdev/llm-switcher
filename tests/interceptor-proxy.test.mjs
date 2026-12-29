// The interceptor on a network that lets only a proxy out: NODE_USE_ENV_PROXY=1 sends the requests for
// the real host through that proxy, and never the ones for the gateway on this machine.
import './own-certs.mjs';
import { test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import http from 'node:http';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import tls from 'node:tls';
import { spawn } from 'node:child_process';
import { INTERCEPTOR_ARGS, INTERCEPTOR_COMMAND } from './interceptor.mjs';
import { stopChild } from './helpers.mjs';

const listen = (server) => new Promise(r => server.listen(0, '127.0.0.1', () => r(server.address().port)));
const [major, minor] = process.versions.node.split('.').map(Number);
const supported = major > 24 || (major === 24 && minor >= 5) || (major === 22 && minor >= 21);
const skip = !process.env.LLM_SWITCHER_BLINDFOLD_BIN && !supported && 'this Node.js has no NODE_USE_ENV_PROXY';

// One GET inside the tunnel for api.anthropic.com. null while the interceptor does not listen yet.
function get(port, target) {
  return new Promise(resolve => {
    const req = http.request({ host: '127.0.0.1', port, method: 'CONNECT', path: 'api.anthropic.com:443', agent: false });
    req.on('error', () => resolve(null));
    req.on('connect', (_, socket) => {
      const inner = tls.connect({ socket, servername: 'api.anthropic.com', rejectUnauthorized: false }, () => {
        inner.write(`GET ${target} HTTP/1.1\r\nHost: api.anthropic.com\r\nConnection: close\r\n\r\n`);
      });
      let answer = '';
      inner.on('data', d => { answer += d; });
      inner.on('close', () => resolve(answer));
      inner.on('error', () => resolve(answer));
    });
    req.end();
  });
}

test('the interceptor asks the proxy for the real host, and reaches the gateway directly', { skip }, async (t) => {
  const asked = [];
  const proxy = http.createServer((req, res) => { asked.push(`plain ${req.url}`); res.end('from the proxy'); });
  proxy.on('connect', (req, socket) => { asked.push(req.url); socket.end('HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n'); });
  const gateway = http.createServer((req, res) => { req.resume(); res.end(`the gateway got ${req.url}`); });
  const url = `http://127.0.0.1:${await listen(proxy)}`;
  const gatewayPort = await listen(gateway);
  const free = net.createServer();
  const port = await listen(free);
  await new Promise(r => free.close(r));

  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'lsw-proxy-'));
  fs.writeFileSync(path.join(dir, 'config.json'), '{}');
  fs.writeFileSync(path.join(dir, 'admin.token'), 'x'.repeat(64), { mode: 0o600 });
  const args = ['--port', port, '--gateway-port', gatewayPort, '--active-tools', 'claude', '--config', path.join(dir, 'config.json'),
    '--certs', process.env.LLM_SWITCHER_BLINDFOLD_CERTS, '--token-file', path.join(dir, 'admin.token')].map(String);
  const child = spawn(INTERCEPTOR_COMMAND, [...INTERCEPTOR_ARGS, ...args], {
    env: { ...process.env, HTTP_PROXY: url, HTTPS_PROXY: url, http_proxy: url, https_proxy: url, NO_PROXY: '', no_proxy: '', NODE_USE_ENV_PROXY: '1' },
    stdio: 'ignore'
  });
  t.after(async () => {
    await stopChild(child);
    for (const server of [proxy, gateway]) { server.closeAllConnections?.(); server.close(); }
    fs.rmSync(dir, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 });
  });

  let answer = null;
  for (let i = 0; i < 100 && answer === null; i++) {
    answer = await get(port, '/v1/messages');
    if (answer === null) await new Promise(r => setTimeout(r, 50));
  }
  assert.match(answer, /the gateway got \/v1\/messages/);
  assert.deepEqual(asked, []);
  assert.match(await get(port, '/api/oauth/usage'), /^HTTP\/1\.1 502 /);
  assert.deepEqual(asked, ['api.anthropic.com:443']);
});
