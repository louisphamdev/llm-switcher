// The text of each OS service definition that `switch service install` writes, and how the CLI
// reads the port back. Pure functions, apart from writeServiceFile, so each one is testable here.
import fs from 'node:fs';
import path from 'node:path';

// A service does not inherit the installing shell. Without these it would read another config.json
// or clean another settings.json than the shell that installed it.
const SERVICE_ENV_KEYS = ['LLM_SWITCHER_HOME', 'CLAUDE_CONFIG_DIR', 'LLM_SWITCHER_CONFIG', 'LLM_SWITCHER_STATE_DIR', 'LLM_SWITCHER_BLINDFOLD_CERTS'];

export function serviceEnv(env = process.env) {
  return SERVICE_ENV_KEYS.filter(k => env[k]).map(k => [k, env[k]]);
}

/** The command line of the gateway of the installation in `root`, without its port: the Rust build that
 * LLM_SWITCHER_GATEWAY_BIN names or that is in bin/, or else proxy.mjs. */
export function gatewayCommand(root, node = process.execPath) {
  const installed = path.join(root, 'bin', process.platform === 'win32' ? 'llm-switcher.exe' : 'llm-switcher');
  const binary = process.env.LLM_SWITCHER_GATEWAY_BIN || (fs.existsSync(installed) && installed);
  return binary ? [binary, 'gateway', '--root', root] : [node, path.join(root, 'proxy.mjs')];
}

/** The Rust build starts Node for the admin API. A service can have a PATH without it. */
export function gatewayEnv(node = process.execPath) {
  return { LLM_SWITCHER_NODE: process.env.LLM_SWITCHER_NODE || node };
}

const xmlEscape = (s) => String(s).replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/"/g, '&quot;');
const systemdQuote = (s) => `"${String(s).replace(/(["\\])/g, '\\$1')}"`;

// `command` is the program and its first arguments.
export function systemdUnit({ command, port, env = [], autoupdate = false }) {
  return `[Unit]
Description=LLM Switcher Local Gateway
After=network.target

[Service]
ExecStart=${command.map(systemdQuote).join(' ')} --port ${port}${autoupdate ? ' --autoupdate' : ''}
${env.map(([k, v]) => `Environment=${systemdQuote(`${k}=${v}`)}\n`).join('')}Restart=always

[Install]
WantedBy=default.target
`;
}

// Every client waits on the gateway, so it must not be throttled when the CPU is busy. launchd throttles
// the CPU and I/O of a job with no ProcessType; Interactive removes those limits, as for an app.
export function launchdPlist({ command, port, logPath, env = [], autoupdate = false }) {
  const envBlock = env.length
    ? `  <key>EnvironmentVariables</key>
  <dict>
${env.map(([k, v]) => `    <key>${xmlEscape(k)}</key>\n    <string>${xmlEscape(v)}</string>`).join('\n')}
  </dict>
`
    : '';
  return `<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>com.llmswitcher.gateway</string>
  <key>ProgramArguments</key>
  <array>
${command.map(word => `    <string>${xmlEscape(word)}</string>`).join('\n')}
    <string>--port</string>
    <string>${port}</string>
${autoupdate ? '    <string>--autoupdate</string>\n' : ''}  </array>
${envBlock}  <key>StandardOutPath</key>
  <string>${xmlEscape(logPath)}</string>
  <key>StandardErrorPath</key>
  <string>${xmlEscape(logPath)}</string>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>ProcessType</key>
  <string>Interactive</string>
</dict>
</plist>
`;
}

// Task Scheduler reads the command and its arguments from two elements, so no path goes through
// the quoting rules of a /TR command line. A task made with /TR also stops after 72 hours by
// default; PT0S removes that limit.
// node.exe is a console program: started directly at logon it opens a terminal window, and closing that
// window stops the gateway. conhost --headless gives it a console that nobody sees.
// The default task priority 7 is below-normal CPU with low I/O and memory priority; 4 is normal.
export function scheduledTaskXml({ nodeBin, script, port, userId, autoupdate = false, systemRoot = process.env.SystemRoot || 'C:\\Windows' }) {
  const conhost = path.win32.join(systemRoot, 'System32', 'conhost.exe');
  const args = `--headless "${nodeBin}" "${script}" --port ${port}${autoupdate ? ' --autoupdate' : ''}`;
  return `<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>LLM Switcher Local Gateway</Description>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
      <UserId>${xmlEscape(userId)}</UserId>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>${xmlEscape(userId)}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>4</Priority>
    <Enabled>true</Enabled>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>${xmlEscape(conhost)}</Command>
      <Arguments>${xmlEscape(args)}</Arguments>
    </Exec>
  </Actions>
</Task>
`;
}

// schtasks prints /Query /XML as UTF-16 when its output is a pipe.
export function decodeConsoleText(buf) {
  if (buf.length >= 2 && buf[0] === 0xff && buf[1] === 0xfe) return buf.subarray(2).toString('utf16le');
  if (buf.length >= 2 && buf[1] === 0x00) return buf.toString('utf16le');
  return buf.toString('utf8');
}

/** The port on a service definition's command line, or null. */
export function portFromServiceText(text) {
  const flat = String(text).replace(/<\/?string>\s*/g, ' ');
  const n = parseInt(/--port\s+(\d+)/.exec(flat)?.[1], 10);
  return Number.isInteger(n) && n > 0 && n <= 65535 ? n : null;
}

export function autoupdateFromServiceText(text) {
  return /--autoupdate\b/.test(String(text));
}

// process.execPath of a Homebrew node is the versioned Cellar path, which `brew upgrade` deletes, and the
// service then no longer starts. The formula's opt link survives upgrades and keeps the same formula.
/** The node path a service definition should name: the opt link when it resolves to the same binary. */
export function stableNodeBin(nodeBin, realpath = fs.realpathSync) {
  const m = /^(.*)\/Cellar\/([^/]+)\/[^/]+\/bin\/node$/.exec(String(nodeBin));
  if (!m) return nodeBin;
  const link = `${m[1]}/opt/${m[2]}/bin/node`;
  try {
    return realpath(link) === realpath(nodeBin) ? link : nodeBin;
  } catch {
    return nodeBin;
  }
}

// A launchd job with no ProcessType gets its CPU and I/O throttled, and a scheduled task defaults to
// priority 7 (below-normal CPU, low I/O and memory priority). systemd starts a unit unthrottled.
/** Whether a service definition lets the gateway run at normal priority. */
export function serviceRunsAtNormalPriority(text) {
  const t = String(text);
  if (t.includes('<plist')) return /<key>ProcessType<\/key>\s*<string>Interactive<\/string>/.test(t);
  if (t.includes('<Task')) {
    const p = parseInt(/<Priority>(\d+)<\/Priority>/.exec(t)?.[1], 10);
    return Number.isInteger(p) && p <= 6;
  }
  return true;
}

/** Whether the OS, or supervise.mjs inside a Windows task, starts a gateway that died again. */
export function serviceRestartsGateway(text) {
  const t = String(text);
  return !t.includes('<Task') || /supervise\.mjs/.test(t);
}

/** Writes a service definition. Returns the backup path when it replaced different content. */
export function writeServiceFile(file, content) {
  fs.mkdirSync(path.dirname(file), { recursive: true });
  let backup = null;
  try {
    if (fs.readFileSync(file, 'utf8') !== content) {
      backup = `${file}.bak`;
      fs.copyFileSync(file, backup);
    }
  } catch (err) {
    if (err.code !== 'ENOENT') throw err;
  }
  fs.writeFileSync(file, content, 'utf8');
  return backup;
}
