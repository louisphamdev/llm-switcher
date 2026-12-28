// Unit tests for service.mjs: the text of each OS service definition, and how the CLI reads the
// port back (audit N-5, LC-2, LC-3). Windows itself is not available here; these tests pin what
// the XML says, not how Task Scheduler runs it.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { execFileSync } from 'node:child_process';
import {
  gatewayEnv, systemdUnit, launchdPlist, scheduledTaskXml, portFromServiceText, autoupdateFromServiceText, decodeConsoleText, serviceEnv, writeServiceFile,
  serviceRunsAtNormalPriority, serviceRestartsGateway, stableNodeBin
} from '../service.mjs';

const HAS_XMLLINT = (() => { try { execFileSync('xmllint', ['--version'], { stdio: 'ignore' }); return true; } catch { return false; } })();

test('serviceEnv passes only the variables that change where the gateway reads and writes', () => {
  const env = serviceEnv({ CLAUDE_CONFIG_DIR: '/c', LLM_SWITCHER_CONFIG: '/cfg.json', LLM_SWITCHER_BLINDFOLD_CERTS: '', HOME: '/h', PATH: '/bin' });
  assert.deepEqual(env, [['CLAUDE_CONFIG_DIR', '/c'], ['LLM_SWITCHER_CONFIG', '/cfg.json']]);
  // The data folder override must reach the service too, or it reads another config.json.
  assert.deepEqual(serviceEnv({ LLM_SWITCHER_HOME: '/data' }), [['LLM_SWITCHER_HOME', '/data']]);
});

// The PATH of a service has no nvm or Homebrew folder, and the Rust gateway starts Node for the admin API.
test('the service of the Rust gateway names its Node', () => {
  const unit = systemdUnit({ command: ['/x/bin/llm-switcher', 'gateway'], port: 1, env: Object.entries(gatewayEnv('/nvm/node')) });
  assert.match(unit, /^Environment="LLM_SWITCHER_NODE=\/nvm\/node"$/m);
});

test('systemd unit quotes the command and carries the environment', () => {
  const text = systemdUnit({ command: ['/opt/node dir/node', '/srv/llm switcher/proxy.mjs'], port: 4000, env: [['CLAUDE_CONFIG_DIR', '/home/a b/.claude']] });
  assert.match(text, /^ExecStart="\/opt\/node dir\/node" "\/srv\/llm switcher\/proxy.mjs" --port 4000$/m);
  assert.match(text, /^Environment="CLAUDE_CONFIG_DIR=\/home\/a b\/.claude"$/m);
  assert.equal(portFromServiceText(text), 4000);
});

const plist = () => launchdPlist({ command: ['/n', '/a&b/proxy.mjs'], port: 4001, logPath: '/l<og>', env: [['CLAUDE_CONFIG_DIR', '/x&y']] });
const taskXml = () => scheduledTaskXml({ nodeBin: 'C:\\Program Files\\nodejs\\node.exe', script: 'C:\\Users\\A & B\\llm-switcher\\proxy.mjs', port: 4002, userId: 'PC\\a&b', systemRoot: 'C:\\Windows' });

test('the plist and the task XML are well-formed', { skip: !HAS_XMLLINT && 'needs xmllint' }, () => {
  execFileSync('xmllint', ['--noout', '-'], { input: plist() });
  execFileSync('xmllint', ['--noout', '-'], { input: taskXml().replace('encoding="UTF-16"', 'encoding="UTF-8"') });
});

test('launchd plist escapes values and carries the environment', () => {
  const text = plist();
  assert.match(text, /<key>EnvironmentVariables<\/key>\s*<dict>\s*<key>CLAUDE_CONFIG_DIR<\/key>\s*<string>\/x&amp;y<\/string>/);
  assert.equal(portFromServiceText(text), 4001);
});

test('Windows task XML keeps the command and its arguments apart and has no run-time limit', () => {
  const xml = taskXml();
  // node.exe is a console program: started directly at logon it opens a terminal window, and closing
  // that window stops the gateway. conhost --headless gives it a console that nobody sees.
  assert.match(xml, /<Command>C:\\Windows\\System32\\conhost.exe<\/Command>/);
  assert.match(xml, /<Arguments>--headless &quot;C:\\Program Files\\nodejs\\node.exe&quot; &quot;C:\\Users\\A &amp; B\\llm-switcher\\proxy.mjs&quot; --port 4002<\/Arguments>/);
  assert.match(xml, /<ExecutionTimeLimit>PT0S<\/ExecutionTimeLimit>/);
  assert.match(xml, /<LogonTrigger>\s*<Enabled>true<\/Enabled>\s*<UserId>PC\\a&amp;b<\/UserId>/);
  assert.equal(portFromServiceText(xml), 4002);
});

test('the port is read back from UTF-16 console output, as schtasks /Query /XML prints it', () => {
  const xml = scheduledTaskXml({ nodeBin: 'node.exe', script: 'proxy.mjs', port: 4567, userId: 'u' });
  assert.equal(portFromServiceText(decodeConsoleText(Buffer.concat([Buffer.from([0xff, 0xfe]), Buffer.from(xml, 'utf16le')]))), 4567);
  assert.equal(portFromServiceText(decodeConsoleText(Buffer.from(xml, 'utf16le'))), 4567);
  assert.equal(portFromServiceText(decodeConsoleText(Buffer.from(xml, 'utf8'))), 4567);
  assert.equal(portFromServiceText('no port here'), null);
});

test('autoupdate flag is placed into task XML, systemd unit, and launchd plist', () => {
  const xml = scheduledTaskXml({ nodeBin: 'node.exe', script: 'proxy.mjs', port: 3456, userId: 'u', autoupdate: true });
  assert.match(xml, /<Arguments>--headless &quot;node\.exe&quot; &quot;proxy\.mjs&quot; --port 3456 --autoupdate<\/Arguments>/);
  assert.equal(portFromServiceText(xml), 3456);

  const unit = systemdUnit({ command: ['/usr/bin/node', '/opt/proxy.mjs'], port: 3456, autoupdate: true });
  assert.match(unit, /ExecStart="\/usr\/bin\/node" "\/opt\/proxy\.mjs" --port 3456 --autoupdate/);
  assert.equal(portFromServiceText(unit), 3456);

  const plistText = launchdPlist({ command: ['/node', '/proxy.mjs'], port: 3456, logPath: '/log', autoupdate: true });
  assert.match(plistText, /<string>--autoupdate<\/string>/);
  assert.equal(portFromServiceText(plistText), 3456);
});

// `switch port` rewrites the service. It must keep the choice that `service install --no-autoupdate` made.
test('the autoupdate flag is read back from each service definition', () => {
  for (const autoupdate of [true, false]) {
    const texts = [
      scheduledTaskXml({ nodeBin: 'node.exe', script: 'proxy.mjs', port: 3456, userId: 'u', autoupdate }),
      systemdUnit({ command: ['/usr/bin/node', '/opt/proxy.mjs'], port: 3456, autoupdate }),
      launchdPlist({ command: ['/node', '/proxy.mjs'], port: 3456, logPath: '/log', autoupdate })
    ];
    for (const text of texts) assert.equal(autoupdateFromServiceText(text), autoupdate);
  }
});

test('writeServiceFile keeps a hand-edited definition as .bak before it replaces it', (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'llmsw-svc-'));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const file = path.join(dir, 'sub', 'llm-switcher.service');
  assert.equal(writeServiceFile(file, 'one'), null, 'a new file needs no backup');
  assert.equal(writeServiceFile(file, 'one'), null, 'the same content needs no backup');
  fs.writeFileSync(file, 'hand edit');
  assert.equal(writeServiceFile(file, 'two'), `${file}.bak`);
  assert.equal(fs.readFileSync(`${file}.bak`, 'utf8'), 'hand edit');
  assert.equal(fs.readFileSync(file, 'utf8'), 'two');
});

// Every client goes through the gateway, so a throttled gateway stalls all of them when the CPU is busy.
// launchd throttles CPU and I/O of a job with no ProcessType; Task Scheduler defaults to priority 7
// (below-normal CPU, low I/O and low memory priority).
test('the launchd job and the scheduled task run the gateway at normal priority', () => {
  assert.match(plist(), /<key>ProcessType<\/key>\s*<string>Interactive<\/string>/);
  assert.match(taskXml(), /<Settings>[\s\S]*<Priority>4<\/Priority>[\s\S]*<\/Settings>/);
  for (const text of [plist(), taskXml(), systemdUnit({ command: ['/n', '/p'], port: 1 })]) {
    assert.equal(serviceRunsAtNormalPriority(text), true);
  }
});

// `switch doctor` tells a person with a service from an older release to install it again.
test('a definition from an older release is reported as throttled', () => {
  const oldPlist = plist().replace(/\s*<key>ProcessType<\/key>\s*<string>Interactive<\/string>/, '');
  const oldTask = taskXml().replace(/\s*<Priority>4<\/Priority>/, '');
  assert.equal(serviceRunsAtNormalPriority(oldPlist), false);
  assert.equal(serviceRunsAtNormalPriority(oldTask), false);
  assert.equal(serviceRunsAtNormalPriority(taskXml().replace('<Priority>4</Priority>', '<Priority>7</Priority>')), false);
  assert.equal(serviceRunsAtNormalPriority(plist().replace('<string>Interactive</string>', '<string>Background</string>')), false);
});

// process.execPath of a Homebrew node is its Cellar path, which `brew upgrade node` deletes. The
// service then fails to start at the next logon. The formula's opt link stays.
test('a Homebrew node is written as its stable opt link, not the versioned Cellar path', () => {
  const cellar = '/opt/homebrew/Cellar/node/25.1.0/bin/node';
  const links = { '/opt/homebrew/opt/node/bin/node': cellar, '/opt/homebrew/bin/node': cellar };
  const realpath = (p) => { if (p in links) return links[p]; if (p === cellar) return cellar; throw new Error('ENOENT'); };
  assert.equal(stableNodeBin(cellar, realpath), '/opt/homebrew/opt/node/bin/node');
  // A versioned formula keeps its own link: node@22 must not become whatever `node` is.
  const v22 = '/usr/local/Cellar/node@22/22.11.0/bin/node';
  const rp22 = (p) => ({ [v22]: v22, '/usr/local/opt/node@22/bin/node': v22, '/usr/local/bin/node': '/elsewhere/node' })[p] ?? (() => { throw new Error('ENOENT'); })();
  assert.equal(stableNodeBin(v22, rp22), '/usr/local/opt/node@22/bin/node');
  // A link that points at another node is not used; neither is a path outside a Cellar.
  const other = (p) => (p === cellar ? cellar : '/opt/homebrew/Cellar/node/26.0.0/bin/node');
  assert.equal(stableNodeBin(cellar, other), cellar);
  assert.equal(stableNodeBin('/usr/local/bin/node', realpath), '/usr/local/bin/node');
  assert.equal(stableNodeBin('C:\\Program Files\\nodejs\\node.exe', realpath), 'C:\\Program Files\\nodejs\\node.exe');
});

// launchd has KeepAlive and systemd has Restart=always. A task has neither, so it must run supervise.mjs.
test('a task that runs the gateway without a supervisor is reported', () => {
  const task = (script) => scheduledTaskXml({ nodeBin: 'node.exe', script, port: 3456, userId: 'u', autoupdate: true });
  assert.equal(serviceRestartsGateway(task('C:\\llm-switcher\\proxy.mjs')), false);
  assert.equal(serviceRestartsGateway(task('C:\\llm-switcher\\supervise.mjs')), true);
  assert.equal(portFromServiceText(task('C:\\llm-switcher\\supervise.mjs')), 3456);
  assert.equal(serviceRestartsGateway(plist()), true);
  assert.equal(serviceRestartsGateway(systemdUnit({ command: ['/n', '/p'], port: 1 })), true);
});
