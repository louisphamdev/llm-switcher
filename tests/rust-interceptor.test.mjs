// The gateway starts the interceptor binary that LLM_SWITCHER_BLINDFOLD_BIN names, and the Node one
// when that path is gone.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const BIN = process.env.LLM_SWITCHER_BLINDFOLD_BIN;
const skip = process.platform !== 'linux' ? 'reads /proc' : !BIN && 'LLM_SWITCHER_BLINDFOLD_BIN is not set';
const freePort = () => new Promise(r => { const s = net.createServer().listen(0, '127.0.0.1', () => { const { port } = s.address(); s.close(() => r(port)); }); });

async function interceptorStartedWith(binary) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'llmsw-rust-'));
  const [port, bfPort] = [await freePort(), await freePort()];
  const config = path.join(dir, 'config.json');
  fs.writeFileSync(config, JSON.stringify({
    port, blindfold: { port: bfPort }, activeProfiles: { claude: 'p', codex: null },
    profiles: { p: { name: 'P', tool: 'claude', mode: 'convert', baseURL: 'http://127.0.0.1:9/v1', apiKey: 'k', defaultModels: { opus: 'o' } } }
  }), { mode: 0o600 });
  const gateway = spawn(process.execPath, [path.join(ROOT, 'proxy.mjs'), '--port', String(port)], {
    stdio: 'ignore',
    env: { ...process.env, HOME: dir, LLM_SWITCHER_CONFIG: config, LLM_SWITCHER_STATE_DIR: dir, LLM_SWITCHER_BLINDFOLD_CERTS: path.join(dir, 'certs'), CLAUDE_CONFIG_DIR: path.join(dir, 'claude'), LLM_SWITCHER_PORT: '', PORT: '', LLM_SWITCHER_BLINDFOLD_BIN: binary }
  });
  let answer = null;
  try {
    for (let i = 0; i < 100 && !answer; i++) {
      await new Promise(r => setTimeout(r, 100));
      answer = await fetch(`http://127.0.0.1:${bfPort}/?challenge=x`).then(r => r.json()).catch(() => null);
    }
    assert.ok(answer, 'no interceptor came up');
    return { exe: fs.readlinkSync(`/proc/${answer.pid}/exe`), tools: answer.activeTools };
  } finally {
    if (answer) try { process.kill(answer.pid, 'SIGKILL'); } catch {}
    gateway.kill('SIGKILL');
    fs.rmSync(dir, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 });
  }
}

test('the gateway starts the named binary as its interceptor', { skip }, async () => {
  const { exe, tools } = await interceptorStartedWith(BIN);
  assert.equal(exe, fs.realpathSync(BIN));
  assert.equal(tools, 'claude');
});

test('a named binary that is gone falls back to the Node interceptor', { skip }, async () => {
  const { exe } = await interceptorStartedWith('/nonexistent/llm-switcher');
  assert.equal(exe, fs.realpathSync(process.execPath));
});
