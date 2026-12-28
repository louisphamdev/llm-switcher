// supervise.mjs — the program of the Windows scheduled task. It runs proxy.mjs, starts it again when it
// dies, and keeps its output in proxy.log. launchd and systemd do both on their own. Task Scheduler
// cannot: conhost --headless exits with 0 whatever its child did, and a repeating trigger would undo
// `switch off`.
import fs from 'node:fs';
import path from 'node:path';
import { spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { ROOT_DIR, openLog as openLogFile, paths } from './state.mjs';
import { gatewayCommand, gatewayEnv } from './service.mjs';

const MIN_DELAY_MS = 1000;
const MAX_DELAY_MS = 10000;
const HEALTHY_MS = 60000;
const PARENT_POLL_MS = 500;

/** The wait before the next start, from the previous wait and how long the gateway ran. */
export function nextDelay(previous, ranMs) {
  if (!previous || ranMs >= HEALTHY_MS) return MIN_DELAY_MS;
  return Math.min(previous * 2, MAX_DELAY_MS);
}

/** An update can wait minutes for npm and git; a restart must not, so it runs the installed version. */
export const restartArgs = (args) => args.filter(a => a !== '--autoupdate');

/** Runs the gateway until stop() is called. `openLog` returns a new file descriptor for each start. */
export function superviseGateway({ command, args, openLog, delay = nextDelay }) {
  let child = null;
  let timer = null;
  let stopped = false;
  let wait = 0;

  // The gateway matters more than its log: a full disk or a locked file leaves only the log out.
  const withLog = (fn) => {
    let fd = null;
    try { fd = openLog(); } catch {}
    try { return fn(fd); } finally { if (fd !== null) try { fs.closeSync(fd); } catch {} }
  };
  const note = (text) => withLog((fd) => {
    if (fd !== null) try { fs.writeSync(fd, `[llm-switcher:service] ${new Date().toISOString()} ${text}\n`); } catch {}
  });

  const start = (startArgs) => {
    const startedAt = Date.now();
    let ended = false;
    const again = (what) => {
      if (ended || stopped) return;
      ended = true;
      wait = delay(wait, Date.now() - startedAt);
      note(`${what}. Starting it again in ${wait} ms.`);
      timer = setTimeout(() => start(restartArgs(args)), wait);
    };
    try {
      // No windowsHide: it would give the child a console of its own, outside the one the task ends.
      child = withLog((fd) => spawn(command, startArgs, { stdio: ['ignore', fd ?? 'ignore', fd ?? 'ignore'] }));
    } catch (err) {
      again(`could not start the gateway: ${err.message}`);
      return;
    }
    const { pid } = child;
    if (pid) note(`gateway pid ${pid} started`);
    child.on('error', (err) => { if (!pid) again(`could not start the gateway: ${err.message}`); });
    child.on('exit', (code, signal) => {
      again(`gateway pid ${pid} exited with ${signal ? `signal ${signal}` : `code ${code}`} after ${Math.round((Date.now() - startedAt) / 1000)} s`);
    });
  };

  start(args);
  return {
    stop() {
      stopped = true;
      clearTimeout(timer);
      child?.kill();
    }
  };
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const [program, ...args] = gatewayCommand(ROOT_DIR);
  Object.assign(process.env, gatewayEnv());
  const sup = superviseGateway({
    command: program,
    args: [...args, ...process.argv.slice(2)],
    openLog: () => openLogFile(paths.proxyLog)
  });
  const end = () => { sup.stop(); process.exit(0); };
  for (const signal of ['SIGINT', 'SIGTERM', 'SIGHUP', 'SIGBREAK']) {
    try { process.on(signal, end); } catch { /* not on this platform */ }
  }
  // `schtasks /End` ends conhost, our parent, and leaves this process alive. A supervisor that stayed
  // would start the gateway again after `switch off`.
  const parent = process.ppid;
  setInterval(() => {
    try { process.kill(parent, 0); } catch (err) { if (err.code === 'ESRCH') end(); }
  }, PARENT_POLL_MS);
}
