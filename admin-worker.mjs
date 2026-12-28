// The Node part of the Rust gateway. That gateway starts it when somebody uses the dashboard or the
// CLI, and stops it when nobody has for a while.
//
//   node admin-worker.mjs migrate            rewrites a config.json of an older release
//   node admin-worker.mjs serve --port N     answers /api/* and /_job/* for the gateway on port N
//
// serve prints {"port": P} first: its own loopback port. After an update it prints
// {"event":"restart"} when the program of the gateway is new, or else {"event":"reload"}.
import http from 'node:http';
import crypto from 'node:crypto';
import { serveAdmin, routeApi, startup, updateAtStart } from './admin.mjs';
import { checkVersionAndRefresh } from './catalog.mjs';
import { answerFailure, readJsonBody, sendJson } from './http-io.mjs';
import { STATE_DIR, getMigrationCollision, getMigrationError, loadConfig, readAdminToken, resolvePort } from './state.mjs';

const say = (event) => process.stdout.write(`${JSON.stringify(event)}\n`);

// loadConfig migrates the file that it reads.
function migrate() {
  loadConfig();
  const collision = getMigrationCollision();
  const problem = collision
    ? `Configuration migration collision: ${JSON.stringify(collision.clashingKeys)}. Fix config.json; it is not being rewritten.`
    : getMigrationError()?.message;
  if (problem) console.error(problem);
  process.exitCode = problem ? 1 : 0;
}

const jobs = {
  startup,
  autoupdate: async () => {
    const result = await updateAtStart();
    if (result?.updated && !result.restarts) say({ event: 'reload' });
    return { restarts: Boolean(result?.restarts) };
  },
  'tool-version': ({ tool, userAgent }) => checkVersionAndRefresh(tool, { 'user-agent': userAgent }, STATE_DIR)
};

function serve() {
  // reconcileBlindfold asks the gateway to run the interceptor in its own process.
  process.env.LLM_SWITCHER_EMBEDDED = '1';
  serveAdmin({ port: resolvePort(), updated: ({ restarts }) => say({ event: restarts ? 'restart' : 'reload' }) });
  const token = Buffer.from(readAdminToken());

  const route = async (req, res) => {
    const given = Buffer.from(String(req.headers['x-llm-switcher-token'] || ''));
    if (given.length !== token.length || !crypto.timingSafeEqual(given, token)) {
      req.resume();
      return sendJson(res, 401, { error: 'Unauthorized' });
    }
    const { pathname } = new URL(req.url, 'http://127.0.0.1');
    const job = pathname.startsWith('/_job/') && jobs[pathname.slice('/_job/'.length)];
    if (!job) return routeApi(req, res, req.method, pathname);
    return sendJson(res, 200, (await job(await readJsonBody(req))) || {});
  };
  const server = http.createServer((req, res) => {
    route(req, res).catch(err => answerFailure(res, err));
  });
  server.listen(0, '127.0.0.1', () => say({ port: server.address().port }));
  // The gateway holds the other end, so this process never outlives it.
  process.stdin.on('close', () => process.exit(0)).resume();
}

if (process.argv[2] === 'migrate') migrate();
else if (process.argv[2] === 'serve') serve();
else {
  console.error('usage: node admin-worker.mjs migrate | serve --port N');
  process.exitCode = 2;
}
