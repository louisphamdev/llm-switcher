// Tests for process identity and the blindfold interceptor lifecycle (switch.mjs, proxy.mjs, state.mjs).
//
// Audit 2026-09-23: the CLI trusted any TCP accept on the interceptor port and any /health body on the
// gateway port, `switch on` saved config.json before it refused, and only the CLI ever started the
// interceptor, so the dashboard, `switch port` and a service start left HTTPS_PROXY pointing at nothing.

import test, { after } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import net from 'node:net';
import http from 'node:http';
import path from 'node:path';
import crypto from 'node:crypto';
import { spawn, execFile, execFileSync } from 'node:child_process';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { runsRust, spawnGateway } from './gateway-process.mjs';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const POSIX = process.platform !== 'win32';
const HAS_OPENSSL = POSIX && fs.existsSync('/usr/bin/openssl');

// switch.mjs writes the launcher files into the repository root; keep whatever was there.
// One file per tool now (env-claude.*, env-codex.*), plus the stub env.sh/env.cmd and the
// recorded gateway port. The 1M flags and model-catalog.json are gone (R2, R9).
const LAUNCH_FILES = ['active.flag', 'gateway.port', 'env.sh', 'env.cmd', 'env-claude.sh', 'env-claude.cmd', 'env-codex.sh', 'env-codex.cmd', 'model-catalog.json'];
// Every child runs with LLM_SWITCHER_STATE_DIR = ws.dir, so the launch files of the checkout stay untouched.
function snapshotLaunchFiles(dir) {
  return Object.fromEntries(LAUNCH_FILES.map(f => {
    const p = path.join(dir, f);
    return [f, fs.existsSync(p) ? fs.readFileSync(p, 'utf8') : null];
  }));
}
function restoreLaunchFiles(snap, dir) {
  for (const [f, content] of Object.entries(snap)) {
    const p = path.join(dir, f);
    if (content === null) fs.rmSync(p, { force: true });
    else fs.writeFileSync(p, content);
  }
}

const freePort = () => new Promise(r => {
  const s = net.createServer().listen(0, '127.0.0.1', () => { const { port } = s.address(); s.close(() => r(port)); });
});

// Every temp directory goes once more after the file, so a setup that fails early leaves none behind.
const made = [];
after(() => { for (const d of made) fs.rmSync(d, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 }); });
function makeWorkspace({ certs = false } = {}) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'llmsw-life-'));
  made.push(dir);
  const certDir = path.join(dir, 'certs');
  if (certs) execFileSync('bash', [path.join(ROOT, 'blindfold', 'make-certs.sh'), 'chatgpt.com', certDir], { stdio: 'ignore' });
  return { dir, certDir, cfgPath: path.join(dir, 'config.json'), claudeDir: path.join(dir, 'claude') };
}

function envFor(ws) {
  // HOME: `switch on` installs shims under the home directory; a test must never rewrite the real ones.
  return { ...process.env, HOME: path.join(ws.dir, 'home'), USERPROFILE: path.join(ws.dir, 'home'), LLM_SWITCHER_CONFIG: ws.cfgPath, LLM_SWITCHER_STATE_DIR: ws.dir, LLM_SWITCHER_BLINDFOLD_CERTS: ws.certDir, CLAUDE_CONFIG_DIR: ws.claudeDir, LLM_SWITCHER_PORT: '', PORT: '' };
}

// The 1.2 schema: one pointer per tool and one interceptor port for the whole config. A file in the
// older schema is migrated on load, which rewrites it and breaks every "changes nothing" assertion.
function writeConfig(ws, gwPort, bfPort, activeCodex = null) {
  fs.writeFileSync(ws.cfgPath, JSON.stringify({
    port: gwPort,
    blindfold: { port: bfPort },
    activeProfiles: { claude: null, codex: activeCodex },
    profiles: {
      plain: { name: 'Plain', mode: 'convert', tool: 'claude', baseURL: 'http://127.0.0.1:9/v1', apiKey: 'k', defaultModels: { opus: 'o' } },
      bf: { name: 'Blindfold', mode: 'convert', tool: 'codex', baseURL: 'http://127.0.0.1:9/v1', apiKey: 'k', defaultModels: { main: 'm' } }
    }
  }, null, 2), { mode: 0o600 });
}

// Children run asynchronously: the replay and squatter servers live in this process, and a
// synchronous exec would block them, so a probe would time out and read 'foreign' for the wrong reason.
function probe(ws, expr) {
  return new Promise((resolve, reject) => {
    execFile(process.execPath, ['--input-type=module', '-e',
      `const s = await import(${JSON.stringify(pathToFileURL(path.join(ROOT, 'state.mjs')).href)}); console.log(JSON.stringify(await (${expr})));`
    ], { env: envFor(ws), encoding: 'utf8' }, (err, stdout) => (err ? reject(err) : resolve(JSON.parse(stdout.trim()))));
  });
}

function runSwitch(ws, args) {
  return new Promise(resolve => {
    execFile(process.execPath, [path.join(ROOT, 'switch.mjs'), ...args], { env: envFor(ws), encoding: 'utf8', timeout: 30000 },
      (err, stdout, stderr) => resolve({ status: err ? (typeof err.code === 'number' ? err.code : 1) : 0, stdout, stderr }));
  });
}

async function startGateway(ws, gwPort) {
  const child = spawnGateway(['--port', String(gwPort)], { env: envFor(ws), stdio: 'ignore' });
  for (let i = 0; i < 50; i++) {
    try { if ((await fetch(`http://127.0.0.1:${gwPort}/health`)).ok) return child; } catch {}
    await new Promise(r => setTimeout(r, 100));
  }
  throw new Error('gateway did not start');
}

const token = (ws) => fs.readFileSync(path.join(ws.dir, 'admin.token'), 'utf8').trim();
const api = (ws, gwPort, p, body) => fetch(`http://127.0.0.1:${gwPort}${p}`, {
  method: 'POST', headers: { 'Content-Type': 'application/json', 'x-llm-switcher-token': token(ws) }, body: JSON.stringify(body)
}).then(r => r.json());

async function waitFor(fn, ms = 6000) {
  const end = Date.now() + ms;
  let last;
  while (Date.now() < end) {
    last = await fn();
    if (last) return last;
    await new Promise(r => setTimeout(r, 200));
  }
  return last;
}

test('the gateway proves its identity to a fresh challenge; a replayed /health is foreign', { skip: !POSIX && 'posix' }, async () => {
  const ws = makeWorkspace();
  const gwPort = await freePort();
  writeConfig(ws, gwPort, await freePort());
  const gw = await startGateway(ws, gwPort);
  const replay = http.createServer((req, res) => res.end(JSON.stringify({ status: 'ok', proxy: 'llm-switcher', proof: 'recorded' })));
  const replayPort = await new Promise(r => replay.listen(0, '127.0.0.1', () => r(replay.address().port)));
  try {
    const body = await (await fetch(`http://127.0.0.1:${gwPort}/health?challenge=abc`)).json();
    // The proof binds the role, the port it answers on and its pid, so it cannot be relayed or edited.
    assert.equal(body.port, gwPort);
    assert.equal(body.proof, crypto.createHmac('sha256', token(ws)).update(['gateway', gwPort, body.pid, '', '', 'abc'].join('|')).digest('hex'));
    assert.equal(await probe(ws, `s.probeGateway(${gwPort})`), 'ours');
    assert.equal(await probe(ws, `s.probeGateway(${replayPort})`), 'foreign');
    assert.equal(await probe(ws, `s.probeGateway(${await freePort()})`), 'free');

    // A squatter that relays the fresh challenge to the real gateway, or edits the pid it returns.
    const relay = http.createServer(async (req, res) => {
      const real = await (await fetch(`http://127.0.0.1:${gwPort}${req.url}`)).json();
      res.end(JSON.stringify(req.headers['x-tamper'] ? { ...real, pid: 1 } : real));
    });
    const relayPort = await new Promise(r => relay.listen(0, '127.0.0.1', () => r(relay.address().port)));
    const tamper = http.createServer(async (req, res) => {
      const real = await (await fetch(`http://127.0.0.1:${gwPort}${req.url}`)).json();
      res.end(JSON.stringify({ ...real, port: tamperPort, pid: 1 }));
    });
    const tamperPort = await new Promise(r => tamper.listen(0, '127.0.0.1', () => r(tamper.address().port)));
    try {
      assert.equal(await probe(ws, `s.probeGateway(${relayPort})`), 'foreign', 'a relayed proof names another port');
      assert.equal(await probe(ws, `s.probeGateway(${tamperPort})`), 'foreign', 'an edited port or pid breaks the proof');
    } finally {
      relay.close(); tamper.close();
    }
  } finally {
    gw.kill(); replay.close(); fs.rmSync(ws.dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 });
  }
});

test('switch on refuses a foreign gateway port and changes nothing', { skip: !POSIX && 'posix' }, async () => {
  const ws = makeWorkspace();
  const gwPort = await freePort();
  writeConfig(ws, gwPort, await freePort());
  const replay = http.createServer((req, res) => res.end(JSON.stringify({ status: 'ok', proxy: 'llm-switcher' })));
  await new Promise(r => replay.listen(gwPort, '127.0.0.1', r));
  const before = fs.readFileSync(ws.cfgPath);
  const launch = snapshotLaunchFiles(ws.dir);
  try {
    const r = await runSwitch(ws, ['on', 'plain']);
    assert.notEqual(r.status, 0);
    assert.match(r.stderr, /held by another process/);
    assert.deepEqual(fs.readFileSync(ws.cfgPath), before);
    assert.deepEqual(snapshotLaunchFiles(ws.dir), launch, 'no launcher file changed');
  } finally {
    replay.close(); restoreLaunchFiles(launch, ws.dir); fs.rmSync(ws.dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 });
  }
});

// A missing or outdated certificate set is built before anything else is checked, so turning a
// Codex profile on never stops at the certificates. A squatter on the interceptor port keeps the
// switch refused here, which shows the build ran first and that nothing else changed.
test('switch codex <blindfold profile> builds missing certificates and a missing leaf.key, and refuses a foreign interceptor port, changing nothing else', { skip: !HAS_OPENSSL && 'posix + openssl' }, async () => {
  const cases = [];
  const squatter = net.createServer(s => s.end('HTTP/1.1 200 OK\r\n\r\nnot the switcher'));
  const bfPort = await new Promise(r => squatter.listen(0, '127.0.0.1', () => r(squatter.address().port)));
  try {
    // 1. no certificates at all
    const a = makeWorkspace(); cases.push(a);
    // 2. leaf.key missing
    const b = makeWorkspace({ certs: true }); cases.push(b);
    fs.rmSync(path.join(b.certDir, 'leaf.key'));
    const caBefore = fs.readFileSync(path.join(b.certDir, 'ca.pem'), 'utf8');
    // 3. valid certificates
    const c = makeWorkspace({ certs: true }); cases.push(c);
    for (const ws of cases) writeConfig(ws, await freePort(), bfPort);
    for (const ws of cases) {
      const before = fs.readFileSync(ws.cfgPath);
      const launch = snapshotLaunchFiles(ws.dir);
      const r = await runSwitch(ws, ['codex', 'bf']);
      assert.notEqual(r.status, 0, r.stdout);
      assert.match(r.stderr, /held by another process/);
      assert.doesNotMatch(r.stderr, /missing/);
      assert.equal(await probe(ws, `s.blindfoldPreflight({ ca: ${JSON.stringify(path.join(ws.certDir, 'ca.pem'))} })`), null, 'the certificates are usable now');
      assert.deepEqual(fs.readFileSync(ws.cfgPath), before, 'config.json is byte-identical');
      assert.ok(!fs.existsSync(path.join(ws.dir, 'blindfold.json')));
      assert.deepEqual(snapshotLaunchFiles(ws.dir), launch, 'no launcher file changed');
    }
    assert.equal(fs.readFileSync(path.join(b.certDir, 'ca.pem'), 'utf8'), caBefore, 'a working CA is kept: Codex already trusts it');
  } finally {
    squatter.close();
    for (const ws of cases) fs.rmSync(ws.dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 });
  }
});

test('the gateway check builds a missing certificate set instead of refusing the change', { skip: !POSIX && 'posix' }, async () => {
  const ws = makeWorkspace();
  try {
    writeConfig(ws, await freePort(), await freePort(), 'bf');
    assert.equal(await probe(ws, `s.checkBlindfoldTarget(s.loadConfig(), s.loadConfig().port)`), null);
    for (const f of ['ca.pem', 'ca.key', 'leaf.pem', 'leaf.key']) assert.ok(fs.existsSync(path.join(ws.certDir, f)), f);
  } finally {
    fs.rmSync(ws.dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 });
  }
});

test('the gateway owns the interceptor: dashboard changes, a lost interceptor and a gateway restart are reconciled', { skip: !HAS_OPENSSL && 'posix + openssl' }, async () => {
  const ws = makeWorkspace({ certs: true });
  const gwPort = await freePort();
  const bfPort = await freePort();
  writeConfig(ws, gwPort, bfPort);
  const launch = snapshotLaunchFiles(ws.dir);
  let gw = await startGateway(ws, gwPort);
  const bfState = () => probe(ws, `s.probeBlindfold(${bfPort})`);
  try {
    // 1. the dashboard turns Codex on
    const on = await api(ws, gwPort, '/api/switch', { target: 'codex', profile: 'bf' });
    assert.equal(on.success, true, JSON.stringify(on));
    let st = await waitFor(async () => { const s = await bfState(); return s.state === 'ours' && s; });
    assert.equal(st.gatewayPort, gwPort);
    assert.equal(st.activeTools, 'codex');

    // 2. the dashboard turns Claude on as well: the running interceptor takes the new tool set in place
    const both = await api(ws, gwPort, '/api/switch', { target: 'claude', profile: 'plain' });
    assert.notEqual(both.success, false, JSON.stringify(both));
    st = await waitFor(async () => { const s = await bfState(); return s.activeTools === 'claude,codex' && s; });
    assert.equal(st.activeTools, 'claude,codex');
    await api(ws, gwPort, '/api/switch', { target: 'claude', profile: null });
    st = await waitFor(async () => { const s = await bfState(); return s.activeTools === 'codex' && s; });
    assert.equal(st.activeTools, 'codex');

    // 3. the interceptor dies; a sync brings it back. The Rust gateway runs it in its own process.
    assert.equal(st.embedded, runsRust);
    assert.equal(st.pid === gw.pid, runsRust);
    if (!runsRust) {
      process.kill(st.pid, 'SIGTERM');
      await waitFor(async () => (await bfState()).state === 'free');
    }
    const sync = await api(ws, gwPort, '/api/blindfold/sync', {});
    assert.equal(sync.ok, true, JSON.stringify(sync));
    assert.equal((await bfState()).state, 'ours');

    // 4. reboot case: interceptor and gateway gone, the gateway starts again on its own
    if (!runsRust) process.kill((await bfState()).pid, 'SIGTERM');
    gw.kill();
    await waitFor(async () => (await bfState()).state === 'free');
    gw = await startGateway(ws, gwPort);
    st = await waitFor(async () => { const s = await bfState(); return s.state === 'ours' && s; });
    assert.equal(st.gatewayPort, gwPort, 'the gateway starts the interceptor at boot');

    // 5. config.json names an interceptor port that a foreign process holds: a dashboard change fails
    const squatter = net.createServer(s => s.end());
    const squatPort = await new Promise(r => squatter.listen(0, '127.0.0.1', () => r(squatter.address().port)));
    const good = fs.readFileSync(ws.cfgPath);
    try {
      fs.writeFileSync(ws.cfgPath, JSON.stringify({ ...JSON.parse(good), blindfold: { port: squatPort } }, null, 2), { mode: 0o600 });
      const edited = fs.readFileSync(ws.cfgPath);
      const badRes = await fetch(`http://127.0.0.1:${gwPort}/api/save-profile`, {
        method: 'POST', headers: { 'Content-Type': 'application/json', 'x-llm-switcher-token': token(ws) },
        body: JSON.stringify({ key: 'bf', profile: { name: 'Renamed' } })
      });
      assert.equal(badRes.status, 502, 'a failure is not answered with 200');
      const bad = await badRes.json();
      assert.equal(bad.success, false);
      assert.match(bad.error, /held by another process/);
      assert.deepEqual(fs.readFileSync(ws.cfgPath), edited, 'a refused change is not saved');
      assert.equal((await bfState()).state, 'ours', 'the working interceptor stays up');
    } finally {
      squatter.close();
      fs.writeFileSync(ws.cfgPath, good, { mode: 0o600 });
    }

    // 6. turning the Codex target off stops the interceptor
    await api(ws, gwPort, '/api/switch', { target: 'codex', profile: null });
    assert.equal(await waitFor(async () => (await bfState()).state === 'free'), true);
  } finally {
    try { const s = await bfState(); if (s.state === 'ours') process.kill(s.pid, 'SIGTERM'); } catch {}
    gw.kill();
    restoreLaunchFiles(launch, ws.dir);
    fs.rmSync(ws.dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 });
  }
});

// Two admin changes must not interleave while one waits for its interceptor check (audit J1).
test('concurrent admin changes: a refused change never reaches disk, and no accepted change is lost', { skip: !HAS_OPENSSL && 'posix + openssl' }, async () => {
  const ws = makeWorkspace({ certs: true });
  const gwPort = await freePort();
  let bfPort;
  // A squatter that accepts and never answers keeps the identity probe waiting.
  const silent = net.createServer(() => {});
  const silentPort = await new Promise(r => silent.listen(0, '127.0.0.1', () => r(silent.address().port)));
  writeConfig(ws, gwPort, silentPort);
  const launch = snapshotLaunchFiles(ws.dir);
  const gw = await startGateway(ws, gwPort);
  try {
    const post = (p, body) => fetch(`http://127.0.0.1:${gwPort}${p}`, {
      method: 'POST', headers: { 'Content-Type': 'application/json', 'x-llm-switcher-token': token(ws) }, body: JSON.stringify(body)
    });
    // Turning Codex on waits for the silent port and is refused; the rename that arrives meanwhile is kept.
    const refused = post('/api/switch', { target: 'codex', profile: 'bf' });
    await new Promise(r => setTimeout(r, 300));
    const other = post('/api/save-profile', { key: 'plain', profile: { name: 'Renamed' } });
    const [a, b] = await Promise.all([refused, other]);
    assert.equal(a.status, 502);
    assert.equal(b.status, 200);
    let onDisk = JSON.parse(fs.readFileSync(ws.cfgPath, 'utf8'));
    assert.equal(onDisk.activeProfiles.codex, null, 'the refused switch is not saved by the other request');
    assert.equal(onDisk.profiles.plain.name, 'Renamed');

    // A usable interceptor port, and Codex on, for the second half. Other test files run at the
    // same time and can bind a port between freePort() and the gateway's check; the gateway then
    // rightly refuses it, so a refusal for a taken port picks another one.
    let on;
    for (let attempt = 0; attempt < 3; attempt++) {
      bfPort = await freePort();
      onDisk.blindfold = { port: bfPort };
      fs.writeFileSync(ws.cfgPath, JSON.stringify(onDisk, null, 2), { mode: 0o600 });
      on = await post('/api/switch', { target: 'codex', profile: 'bf' });
      if (on.status === 200) break;
      const why = await on.clone().text();
      if (!/held by another process|does not answer/.test(why)) break;
      onDisk = JSON.parse(fs.readFileSync(ws.cfgPath, 'utf8'));
    }
    assert.equal(on.status, 200, await on.text());
    await waitFor(async () => (await probe(ws, `s.probeBlindfold(${bfPort})`)).state === 'ours');
    const postProfile = (body) => post('/api/save-profile', body);

    // Two accepted changes to the active profile: the one that saves last keeps the other.
    const [c, d] = await Promise.all([
      postProfile({ key: 'bf', profile: { name: 'First' } }),
      postProfile({ key: 'bf', profile: { defaultModels: { main: 'm2' } } })
    ]);
    assert.equal(c.status, 200);
    assert.equal(d.status, 200);
    const both = JSON.parse(fs.readFileSync(ws.cfgPath, 'utf8')).profiles.bf;
    assert.equal(both.name, 'First', 'no accepted change is lost');
    assert.equal(both.defaultModels.main, 'm2');
  } finally {
    silent.close();
    try { const st = await probe(ws, `s.probeBlindfold(${bfPort})`); if (st.state === 'ours') process.kill(st.pid, 'SIGTERM'); } catch {}
    gw.kill();
    restoreLaunchFiles(launch, ws.dir);
    fs.rmSync(ws.dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 });
  }
});

// An interceptor that proves its identity but ignores SIGTERM. Reconcile used to report success and
// forget it (follow-up breaker-2).
test('reconcile reports an interceptor that does not stop instead of calling it done', { skip: !POSIX && 'posix' }, async () => {
  const ws = makeWorkspace();
  const gwPort = await freePort();
  const bfPort = await freePort();
  writeConfig(ws, gwPort, bfPort);
  const fake = spawn(process.execPath, ['--input-type=module', '-e', `
    const s = await import(${JSON.stringify(pathToFileURL(path.join(ROOT, 'state.mjs')).href)});
    const http = await import('node:http');
    s.ensureAdminToken();
    process.on('SIGTERM', () => {});
    const port = ${bfPort};
    http.createServer((req, res) => {
      const nonce = new URL(req.url, 'http://x').searchParams.get('challenge');
      // R3: the proof signs the active tool set, not a host and a prefix.
      const activeTools = s.deriveActiveTools(s.loadConfig()).join(',');
      const f = { role: 'blindfold', port, pid: process.pid, gatewayPort: ${gwPort}, activeTools };
      res.end(JSON.stringify({ proxy: 'llm-switcher-blindfold', port, pid: process.pid, gatewayPort: f.gatewayPort, activeTools: f.activeTools, proof: s.identityProof(nonce, f) }));
    }).listen(port, '127.0.0.1');
  `], { env: envFor(ws), stdio: 'ignore' });
  try {
    await waitFor(async () => (await probe(ws, `s.probeBlindfold(${bfPort})`)).state === 'ours');
    fs.writeFileSync(path.join(ws.dir, 'blindfold.json'), JSON.stringify({ pid: fake.pid, port: bfPort, gatewayPort: gwPort, activeTools: '' }));
    const r = await probe(ws, `s.reconcileBlindfold(s.loadConfig(), ${gwPort})`);
    assert.equal(r.ok, false, JSON.stringify(r));
    assert.match(r.error, /did not stop/);
    assert.ok(fs.existsSync(path.join(ws.dir, 'blindfold.json')), 'the record stays while the interceptor runs');
  } finally {
    fake.kill('SIGKILL');
    fs.rmSync(ws.dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 });
  }
});

// While a dashboard change waits for its interceptor check, the CLI can save config.json. The gateway
// must not then save over it (follow-up RACER-3).
test('a dashboard change never overwrites a config.json that another process saved during its check', { skip: !HAS_OPENSSL && 'posix + openssl' }, async () => {
  const ws = makeWorkspace({ certs: true });
  const gwPort = await freePort();
  const bfPort = await freePort();
  writeConfig(ws, gwPort, bfPort, 'bf');
  // A genuine-looking interceptor that answers each probe after 1 s.
  const fake = spawn(process.execPath, ['--input-type=module', '-e', `
    const s = await import(${JSON.stringify(pathToFileURL(path.join(ROOT, 'state.mjs')).href)});
    const http = await import('node:http');
    s.ensureAdminToken();
    const port = ${bfPort};
    http.createServer((req, res) => setTimeout(() => {
      const nonce = new URL(req.url, 'http://x').searchParams.get('challenge');
      // R3: the proof signs the active tool set, not a host and a prefix.
      const activeTools = s.deriveActiveTools(s.loadConfig()).join(',');
      const f = { role: 'blindfold', port, pid: process.pid, gatewayPort: ${gwPort}, activeTools };
      res.end(JSON.stringify({ proxy: 'llm-switcher-blindfold', port, pid: process.pid, gatewayPort: f.gatewayPort, activeTools: f.activeTools, embedded: ${runsRust}, proof: s.identityProof(nonce, f) }));
    }, 1000)).listen(port, '127.0.0.1');
  `], { env: envFor(ws), stdio: 'ignore' });
  let gw;
  try {
    await waitFor(async () => (await probe(ws, `s.probeBlindfold(${bfPort})`)).state === 'ours', 10000);
    gw = await startGateway(ws, gwPort);
    await new Promise(r => setTimeout(r, 3000));   // the startup reconcile (two 1 s probes) keeps the fake
    const pending = fetch(`http://127.0.0.1:${gwPort}/api/save-profile`, {
      method: 'POST', headers: { 'Content-Type': 'application/json', 'x-llm-switcher-token': token(ws) },
      body: JSON.stringify({ key: 'bf', profile: { name: 'From the dashboard' } })
    });
    await new Promise(r => setTimeout(r, 300));
    const cli = JSON.parse(fs.readFileSync(ws.cfgPath, 'utf8'));
    cli.profiles.plain.name = 'Saved by the CLI';
    fs.writeFileSync(`${ws.cfgPath}.cli`, JSON.stringify(cli, null, 2));
    fs.renameSync(`${ws.cfgPath}.cli`, ws.cfgPath);
    const r = await pending;
    assert.equal(r.status, 409, await r.text());
    const onDisk = JSON.parse(fs.readFileSync(ws.cfgPath, 'utf8'));
    assert.equal(onDisk.profiles.plain.name, 'Saved by the CLI');
    assert.equal(onDisk.profiles.bf.name, 'Blindfold');
  } finally {
    gw?.kill();
    fake.kill('SIGKILL');
    fs.rmSync(ws.dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 });
  }
});

// An interceptor that comes up after the 5 s wait was neither recorded nor stopped, so it ran on with
// nothing able to find it (follow-up racer, next-time note).
test('reconcile stops an interceptor that comes up too late instead of leaving it unrecorded', { skip: runsRust ? 'the Rust gateway starts no process' : !HAS_OPENSSL && 'posix + openssl' }, async () => {
  const ws = makeWorkspace({ certs: true });
  const gwPort = await freePort();
  const bfPort = await freePort();
  writeConfig(ws, gwPort, bfPort, 'bf');
  const slow = `--import=data:text/javascript,${encodeURIComponent("if ((process.argv[1] || '').endsWith('blindfold.mjs')) { const end = Date.now() + 7000; while (Date.now() < end) {} }")}`;
  // The binary build reads no NODE_OPTIONS, so a script delays it. Its exec keeps the pid that the gateway stops.
  const binary = process.env.LLM_SWITCHER_BLINDFOLD_BIN;
  const slowBinary = path.join(ws.dir, 'slow-interceptor');
  if (binary) fs.writeFileSync(slowBinary, `#!/bin/sh\nsleep 7\nexec '${binary}' "$@"\n`, { mode: 0o755 });
  const gw = spawnGateway(['--port', String(gwPort)], { env: { ...envFor(ws), NODE_OPTIONS: slow, LLM_SWITCHER_BLINDFOLD_BIN: binary ? slowBinary : '' }, stdio: 'ignore' });
  try {
    await new Promise(r => setTimeout(r, 13000));
    const state = await probe(ws, `s.probeBlindfold(${bfPort})`);
    assert.equal(state.state, 'free', 'no interceptor runs unrecorded on the port');
  } finally {
    gw.kill();
    try {
      const st = await probe(ws, `s.probeBlindfold(${bfPort})`);
      if (st.state === 'ours') process.kill(st.pid, 'SIGKILL');
    } catch {}
    fs.rmSync(ws.dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 });
  }
});
