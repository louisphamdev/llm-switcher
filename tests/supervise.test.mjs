// supervise.mjs keeps the gateway up where the OS service manager cannot: a Windows task has no KeepAlive,
// and conhost --headless reports exit code 0 for every child, so Task Scheduler never sees a failure.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import http from 'node:http';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { superviseGateway, nextDelay, restartArgs } from '../supervise.mjs';
import { openLog } from '../state.mjs';
import { reapDir } from './helpers.mjs';

const ROOT = path.join(path.dirname(fileURLToPath(import.meta.url)), '..');
const sleep = (ms) => new Promise(r => setTimeout(r, ms));

async function until(check, what, ms = 15000) {
  const end = Date.now() + ms;
  for (;;) {
    const value = await check();
    if (value) return value;
    if (Date.now() > end) assert.fail(`timed out: ${what}`);
    await sleep(50);
  }
}

// `stop` runs before the folder goes: the pids to stop are in its log.
function fixture(t, stop = () => {}) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'llmsw-sup-'));
  t.after(async () => { stop(); await reapDir(dir); });
  const logFile = path.join(dir, 'proxy.log');
  const read = () => { try { return fs.readFileSync(logFile, 'utf8'); } catch { return ''; } };
  return { dir, logFile, read };
}

test('the delay doubles while the gateway keeps dying and starts over after a healthy run', () => {
  assert.equal(nextDelay(0, 500), 1000);
  assert.equal(nextDelay(1000, 500), 2000);
  assert.equal(nextDelay(8000, 500), 10000);
  assert.equal(nextDelay(10000, 500), 10000);
  assert.equal(nextDelay(10000, 60000), 1000);
});

// An update can wait for npm and git. A restart after a crash must not.
test('a restart runs the installed version without the update step', () => {
  assert.deepEqual(restartArgs(['proxy.mjs', '--port', '3456', '--autoupdate']), ['proxy.mjs', '--port', '3456']);
});

test('a gateway that dies is started again, and the log says how it died', async (t) => {
  const { dir, logFile, read } = fixture(t);
  const script = path.join(dir, 'child.mjs');
  fs.writeFileSync(script, `console.error('args ' + process.argv.slice(2).join(' ')); process.exit(7);`);
  const sup = superviseGateway({ command: process.execPath, args: [script, '--port', '1', '--autoupdate'], openLog: () => openLog(logFile), delay: () => 20 });
  t.after(() => sup.stop());
  await until(() => (read().match(/args --port 1$/gm) || []).length >= 2, 'two restarts');
  assert.equal((read().match(/args --port 1 --autoupdate$/gm) || []).length, 1, 'only the first start updates');
  assert.match(read(), /^\[llm-switcher:service\] \S+Z gateway pid \d+ exited with code 7 after \d+ s\. Starting it again in 20 ms\.$/m);
});

test('a start that fails is tried again', async (t) => {
  const { dir, logFile, read } = fixture(t);
  const sup = superviseGateway({ command: path.join(dir, 'no-such-node'), args: ['x'], openLog: () => openLog(logFile), delay: () => 20 });
  t.after(() => sup.stop());
  await until(() => (read().match(/could not start the gateway: .*ENOENT/g) || []).length >= 2, 'two failed starts');
});

// A full disk or a locked file must not take the gateway down with it.
test('a log that cannot be opened does not stop the gateway', async (t) => {
  const { dir } = fixture(t);
  const mark = path.join(dir, 'ran');
  const script = path.join(dir, 'child.mjs');
  fs.writeFileSync(script, `import fs from 'node:fs'; fs.appendFileSync(${JSON.stringify(mark)}, 'x');`);
  const sup = superviseGateway({ command: process.execPath, args: [script], openLog: () => { throw new Error('ENOSPC'); }, delay: () => 20 });
  t.after(() => sup.stop());
  await until(() => fs.existsSync(mark) && fs.readFileSync(mark, 'utf8').length >= 2, 'two runs without a log');
});

test('stop ends the gateway and does not start it again', async (t) => {
  const { dir, logFile, read } = fixture(t);
  const script = path.join(dir, 'child.mjs');
  fs.writeFileSync(script, `console.log('up ' + process.pid); setInterval(() => {}, 1000);`);
  const sup = superviseGateway({ command: process.execPath, args: [script], openLog: () => openLog(logFile), delay: () => 20 });
  const pid = Number(await until(() => /up (\d+)/.exec(read())?.[1], 'the child'));
  sup.stop();
  await until(() => { try { process.kill(pid, 0); return false; } catch { return true; } }, 'the child to end');
  await sleep(200);
  assert.equal((read().match(/^up /gm) || []).length, 1);
});

const freePort = () => new Promise((resolve) => {
  const s = net.createServer().listen(0, '127.0.0.1', () => { const { port } = s.address(); s.close(() => resolve(port)); });
});
const health = (port) => new Promise((resolve) => {
  http.get({ host: '127.0.0.1', port, path: '/health', timeout: 1000 }, (res) => { res.resume(); resolve(res.statusCode === 200); })
    .on('error', () => resolve(false)).on('timeout', function () { this.destroy(); });
});

// A real supervise.mjs on a free port with its own data folder. `launch` starts it and returns its pid.
async function realGateway(t, launch) {
  let sup = null;
  const pids = () => [...read().matchAll(/gateway pid (\d+) started/g)].map(m => Number(m[1]));
  const { dir, read } = fixture(t, () => { for (const pid of [sup, ...pids()]) try { process.kill(pid, 'SIGKILL'); } catch { /* gone */ } });
  const port = await freePort();
  fs.writeFileSync(path.join(dir, 'config.json'), JSON.stringify({ port, active: {}, profiles: {} }));
  const env = { ...process.env, LLM_SWITCHER_HOME: dir, LLM_SWITCHER_STATE_DIR: dir, LLM_SWITCHER_CONFIG: path.join(dir, 'config.json'), CLAUDE_CONFIG_DIR: path.join(dir, 'claude'), LLM_SWITCHER_REGISTRY_URL: 'http://127.0.0.1:9/' };
  sup = await launch([path.join(ROOT, 'supervise.mjs'), '--port', String(port)], env);
  await until(() => health(port), 'the first gateway');
  return { port, pids, sup };
}
const alive = (pid) => { try { process.kill(pid, 0); return true; } catch { return false; } };

test('supervise.mjs brings the real gateway back on its port after a kill', { timeout: 60000 }, async (t) => {
  const { port, pids } = await realGateway(t, (args, env) => spawn(process.execPath, args, { env, stdio: 'ignore', windowsHide: true }).pid);
  process.kill(pids()[0], 'SIGKILL');
  await until(() => pids().length === 2, 'a second gateway');
  await until(() => health(port), 'the second gateway');
  assert.notEqual(pids()[1], pids()[0]);
});

// `schtasks /End` ends only conhost, the parent of supervise.mjs. A supervisor that outlived it would undo `switch off`.
test('supervise.mjs and its gateway end when the parent of supervise.mjs ends', { timeout: 60000 }, async (t) => {
  let host;
  const { port, pids, sup } = await realGateway(t, async (args, env) => {
    const code = `const c = require('child_process').spawn(process.execPath, ${JSON.stringify(args)}, { detached: true, stdio: 'ignore', windowsHide: true }); console.log(c.pid); setInterval(() => {}, 1000);`;
    host = spawn(process.execPath, ['-e', code], { env, stdio: ['ignore', 'pipe', 'ignore'], windowsHide: true });
    return Number(await new Promise(r => host.stdout.once('data', r)));
  });
  host.kill('SIGKILL');
  await until(() => !alive(sup), 'the supervisor to end', 5000);
  await until(() => !alive(pids()[0]), 'the gateway to end', 5000);
  assert.equal(await health(port), false);
  assert.equal(pids().length, 1);
});
