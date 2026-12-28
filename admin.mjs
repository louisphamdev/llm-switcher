// The admin API: everything under /api/ that reads or writes the configuration. proxy.mjs answers it in
// its own process. The Rust gateway runs admin-worker.mjs while somebody uses it, so this code, and
// state.mjs behind it, hold no memory there for the rest of the day.
import fs from 'node:fs';
import crypto from 'node:crypto';
import {
  OUT_FORMATS, emitUpstreamBody, createUpstreamNormalizer, createCollector, THINKING_MODES, VALID_EFFORTS
} from './formats.mjs';
import {
  TOOLS, configPath, loadConfig, getConfigLoadError, saveConfig, hasProfile, isValidProfileKey,
  getMigrationError, getMigrationCollision, getActiveMap, setTargetProfile, activateProfile, deactivateProfile,
  deactivateAll, deleteProfile, isProfileActive, profileAcceptsTarget, applyLaunchState, redactConfig,
  MASKED_KEY, isSafeModelName, reconcileBlindfold, checkBlindfoldTarget, STATE_DIR, readLaunchFlags
} from './state.mjs';
import { parseModelWindows } from './windows.mjs';
import { syncLocalCatalog, refreshCatalog } from './catalog.mjs';
import { checkForUpdate } from './version.mjs';
import { updateGateway } from './update.mjs';
import { idleCompactPolicy, validateIdleCompactPatch, IDLE_COMPACT_KEY } from './idlecompact.mjs';
import { GOAL_CHECK_KEY, goalCheckPolicy, validateGoalCheckPatch, redactGoalCheck } from './goalcheck.mjs';
import { testJevConnection, resolveJevTarget } from './goalcheck-call.mjs';
import { sendJson, sendSSE, readBody, readJsonBody } from './http-io.mjs';
import { resolveOutFormat, upstreamEndpoint, bifrostUAFor } from './upstream-request.mjs';

let PORT = 0;
let onUpdated = () => {};
let updateInProgress = false;

/** `port` is the port of the gateway. `updated` gets the result of an update that put new code on the disk. */
export function serveAdmin({ port, updated = () => {} }) {
  PORT = port;
  onUpdated = updated;
}

// loadConfig keeps serving the last good copy when config.json stops parsing. The admin API must
// not act on that copy: a save would replace the user's hand edit with stale data.
function requireConfig(res) {
  const cfg = loadConfig();
  const loadError = getConfigLoadError();
  if (cfg && loadError && fs.existsSync(configPath)) {
    sendJson(res, 409, { error: `config.json (${configPath}) does not parse: ${loadError.message}. Fix the file; the gateway does not overwrite it until it parses.` });
    return null;
  }
  if (!cfg) {
    sendJson(res, 500, { error: `Config not loaded (${configPath}): ${loadError?.message || 'missing file'}. Copy config.example.json to config.json.` });
  }
  return cfg;
}

// Config changes and interceptor reconciles run one at a time, from read to save. A change that
// waits for its interceptor check must not be saved by a concurrent one, and two must not both
// start an interceptor.
let adminChain = Promise.resolve();
export function serialized(fn) {
  const run = adminChain.then(fn);
  adminChain = run.catch(() => {});
  return run;
}
export const CONFIG_CHANGES = new Set(['/api/switch', '/api/toggle', '/api/save-profile', '/api/delete-profile', '/api/blindfold/sync']);

// Callers run it inside serialized().
export function reconcile(cfg) {
  return reconcileBlindfold(cfg, PORT).then(r => {
    if (!r.ok) console.error(`[llm-switcher:blindfold] ${r.error}`);
    else if (r.action === 'started') console.log('[llm-switcher:blindfold] interceptor started');
    return r;
  });
}

/** What a gateway does once it listens. */
export async function startup() {
  // A service start or a restart on a new port finds env-codex.* already pointing at the interceptor.
  const cfg = loadConfig();
  if (getMigrationCollision()) {
    console.error('[llm-switcher] Skipping reconcile: a configuration migration collision blocks writes.');
  } else if (cfg && !getConfigLoadError()) {
    await serialized(() => reconcile(cfg));
  }
  await refreshCatalog(STATE_DIR).catch(() => {});
}

/** --autoupdate is on the service command line: each logon starts the newest release. Gives the result
 * of the update, or null when it failed. */
export async function updateAtStart() {
  try {
    const r = await updateGateway({ logger: (msg) => console.log(`[llm-switcher:autoupdate] ${msg}`) });
    console.log(`[llm-switcher:autoupdate] ${r.reason}`);
    return r;
  } catch (err) {
    console.warn(`[llm-switcher:autoupdate] ${err.message} Starting the installed version.`);
    return null;
  }
}

// Returns what the caller must show: removed settings.json values, and a blindfold failure.
// `base` is the revision the change started from.
async function commit(cfg, base) {
  // Refuse before saving: a saved interceptor port that a squatter holds would route Codex through it.
  const problem = await checkBlindfoldTarget(cfg, PORT);
  if (problem) return { success: false, error: `Not saved: ${problem}` };
  // The admin lock covers this process only. The CLI can save config.json during the check above,
  // and a save now would overwrite it.
  const current = loadConfig();
  if (!current || configRevision(current) !== base) {
    return { success: false, status: 409, error: 'Not saved: config.json changed while this change was checked. Reload and try again.' };
  }
  saveConfig(cfg);
  const revision = configRevision(cfg);
  const st = applyLaunchState(cfg, PORT);
  const removed = st.settings?.removed || [];
  if (removed.length) console.log(`[llm-switcher] settings.json: removed switcher-written values: ${removed.join(', ')}`);
  const bf = await reconcile(cfg);
  return {
    revision,
    settingsRemoved: removed,
    ...(st.envWriteError ? { envWriteError: st.envWriteError } : {}),
    ...(bf.ok ? {} : { success: false, error: `Saved, but the blindfold interceptor is not in line: ${bf.error}` })
  };
}

const VALID_MODES = ['hybrid', 'convert', 'direct'];

const CONTROL_CHARS = /[\u0000-\u001f\u007f-\u009f]/;

function validateProfileInput(p) {
  if (!p || typeof p !== 'object' || Array.isArray(p)) return 'Profile must be an object';
  // These strings reach the terminal through `switch status`; a control character could rewrite it.
  for (const k of ['name', 'baseURL', 'optimizerURL']) {
    if (typeof p[k] === 'string' && CONTROL_CHARS.test(p[k])) return `${k} must not contain control characters`;
  }
  // R6 / R7(c): a profile declares exactly one tool. An old-format field must never be written back.
  if (p.inFormat !== undefined) return 'inFormat is not supported; use "tool": "claude", "codex" or "agy"';
  if (p.blindfold !== undefined) return 'blindfold per-profile setting is deprecated';
  if (p.blindfoldPort !== undefined) return 'blindfoldPort per-profile setting is deprecated';
  if (p.blindfoldHost !== undefined) return 'blindfoldHost per-profile setting is deprecated';
  if (p.blindfoldPrefix !== undefined) return 'blindfoldPrefix per-profile setting is deprecated';
  if (p.tool !== undefined && p.tool !== null && !TOOLS.includes(p.tool)) {
    return `Invalid tool "${p.tool}". Valid: ${TOOLS.join(', ')}`;
  }
  if (p.outFormat && !OUT_FORMATS.includes(p.outFormat)) return `Invalid outFormat "${p.outFormat}"`;
  if (p.mode && !VALID_MODES.includes(p.mode)) return `Invalid mode "${p.mode}"`;
  if (p.thinkingMode && !THINKING_MODES.includes(p.thinkingMode)) return `Invalid thinkingMode "${p.thinkingMode}"`;
  if (p.thinkingEffort && !VALID_EFFORTS.includes(p.thinkingEffort)) return `Invalid thinkingEffort "${p.thinkingEffort}"`;
  if (p.modelEfforts !== undefined) {
    if (!p.modelEfforts || typeof p.modelEfforts !== 'object' || Array.isArray(p.modelEfforts)) {
      return 'modelEfforts must be an object';
    }
    for (const [slot, eff] of Object.entries(p.modelEfforts)) {
      if (eff && !VALID_EFFORTS.includes(eff)) return `Invalid modelEfforts.${slot} value "${eff}"`;
    }
  }
  if (p.baseURL !== undefined) {
    try {
      const u = new URL(p.baseURL);
      if (!['http:', 'https:'].includes(u.protocol)) return 'baseURL must be http(s)';
    } catch {
      return `Invalid baseURL "${p.baseURL}"`;
    }
  }
  // Names the CLI receives end up on a command line. state.mjs drops an unsafe one
  // before the write; refusing it here says why instead of losing it in silence.
  if (p.publicModels !== undefined) {
    if (!Array.isArray(p.publicModels)) return 'publicModels must be an array';
    for (const name of p.publicModels) {
      if (name !== '' && !isSafeModelName(name)) return `Invalid publicModels entry "${name}"`;
    }
  }
  if (p.codexRoles !== undefined) {
    if (!p.codexRoles || typeof p.codexRoles !== 'object' || Array.isArray(p.codexRoles)) {
      return 'codexRoles must be an object';
    }
    for (const [slot, name] of Object.entries(p.codexRoles)) {
      if (name !== '' && !isSafeModelName(name)) return `Invalid codexRoles.${slot} value "${name}"`;
    }
  }
  return null;
}

// API keys are masked with MASKED_KEY in the UI; if the client sends back the masked value, reuse the stored real key.
// Only for the stored baseURL: otherwise the masked value would send the real key to any host the caller names.
const sameBaseURL = (a, b) => String(a || '').replace(/\/+$/, '') === String(b || '').replace(/\/+$/, '');
// endpoints override baseURL per format, so they are part of where the key goes.
const sameDestination = (a, b) => sameBaseURL(a.baseURL, b.baseURL) && JSON.stringify(a.endpoints || {}) === JSON.stringify(b.endpoints || {});

// Changes when config.json changes. The dashboard sends it back, so a change made from a stale
// page is refused instead of overwriting what another tab or the CLI saved.
function configRevision(cfg) {
  return crypto.createHash('sha256').update(JSON.stringify(cfg)).digest('hex').slice(0, 16);
}

function resolveApiKey(cfg, profileKey, apiKey, baseURL) {
  if (apiKey !== MASKED_KEY) return apiKey || '';
  if (!hasProfile(cfg, profileKey)) return '';
  const stored = cfg.profiles[profileKey];
  if (baseURL !== undefined && !sameBaseURL(baseURL, stored.baseURL)) return '';
  return stored.apiKey || '';
}

function upstreamTimeout(ms) {
  return AbortSignal.timeout(ms);
}

async function testUpstream(body, cfg) {
  const baseURL = String(body.baseURL || '').replace(/\/+$/, '');
  if (!baseURL) return { status: 400, json: { ok: false, error: 'Missing baseURL' } };
  const apiKey = resolveApiKey(cfg, body.key, body.apiKey, baseURL);
  const model = body.model || 'default';
  const profile = { baseURL, apiKey, mode: body.mode, outFormat: body.outFormat || undefined };
  // A Bifrost model answers only its own client: a plain test request would draw a fake 429.
  // The model lookup itself proves the key and the model, so it is the test.
  const lookupStart = Date.now();
  const bifrostUA = await bifrostUAFor(profile, model);
  if (bifrostUA) {
    return { status: 200, json: { ok: true, latency: Date.now() - lookupStart, outFormat: 'bifrost',
      sample: `Bifrost: the key works and ${model} is served. Only the real client (${bifrostUA}) can call it, so no test message was sent.` } };
  }
  const outFormat = resolveOutFormat(profile, model);
  const { url, headers } = upstreamEndpoint(profile, outFormat, model, false, null);
  const ir = { model, system: '', messages: [{ role: 'user', content: 'ping' }], tools: [], toolChoice: null, params: { maxTokens: 16, temperature: null, topP: null, topK: null, stop: [] }, thinking: { type: 'disabled' }, stream: false };
  const start = Date.now();
  const r = await fetch(url, { method: 'POST', headers, body: JSON.stringify(emitUpstreamBody(outFormat, ir, model)), signal: upstreamTimeout(30000) });
  const latency = Date.now() - start;
  if (!r.ok) return { status: 200, json: { ok: false, status: r.status, latency, outFormat, error: (await r.text()).slice(0, 2000) } };
  const data = await r.json().catch(() => ({}));
  const col = createCollector();
  col.add(createUpstreamNormalizer(outFormat)(data));
  const sample = col.text.join('') || col.think.join('') || '(ok, empty response)';
  return { status: 200, json: { ok: true, latency, outFormat, sample: sample.slice(0, 500) } };
}

async function fetchModels(body, cfg) {
  const baseURL = String(body.baseURL || '').replace(/\/+$/, '');
  if (!baseURL) return { status: 400, json: { ok: false, error: 'Missing baseURL' } };
  const apiKey = resolveApiKey(cfg, body.key, body.apiKey, baseURL);
  const headers = {};
  if (apiKey) {
    headers['Authorization'] = `Bearer ${apiKey}`;
    headers['x-api-key'] = apiKey;
  }
  const r = await fetch(`${baseURL}/models`, { headers, signal: upstreamTimeout(15000) });
  if (!r.ok) return { status: 200, json: { ok: false, status: r.status, error: (await r.text()).slice(0, 2000) } };
  const data = await r.json();
  const entries = Array.isArray(data.data) ? data.data : Array.isArray(data) ? data : Array.isArray(data.models) ? data.models : [];
  const idOf = m => String(typeof m === 'string' ? m : (m?.id || m?.name || '')).replace(/^models\//, '');
  const list = [...new Set(entries.map(idOf).filter(Boolean))].sort();
  const limits = {};
  for (const m of entries) {
    const l = modelLimits(m);
    if (l) limits[idOf(m)] = l;
  }
  return { status: 200, json: { ok: true, models: list, limits } };
}

// A listed model's token limits, as intact and OpenRouter write them. Null when the list gives none.
// The two windows come from windows.mjs, so /api/fetch-models and /v1/models cannot read a model
// differently.
function modelLimits(m) {
  if (!m || typeof m !== 'object') return null;
  const w = parseModelWindows(m);
  const n = v => (Number.isFinite(v) && v > 0 ? v : 0);
  const top = m.top_provider && typeof m.top_provider === 'object' ? m.top_provider : {};
  const out = {};
  const input = n(m.max_input_tokens);
  const output = n(m.max_output_tokens) || n(top.max_completion_tokens);
  if (w?.context) out.context = w.context;
  if (w?.compact) out.compact = w.compact;
  if (input) out.input = input;
  if (output) out.output = output;
  return Object.keys(out).length ? out : null;
}

export async function routeApi(req, res, method, pathname) {
  // GET /api/status
  if (method === 'GET' && pathname === '/api/status') {
    const cfg = requireConfig(res);
    if (!cfg) return;
    const activeProfiles = getActiveMap(cfg);
    return sendJson(res, 200, {
      port: PORT,
      activeProfile: cfg.activeProfile || null,
      activeProfiles,
      revision: configRevision(cfg),
      ...readLaunchFlags(),
      claudeBaseURL: activeProfiles.claude ? `http://127.0.0.1:${PORT} (injected via launcher)` : '(none / official)',
      config: redactConfig(cfg)
    });
  }

  if (method === 'GET' && pathname === '/api/version') {
    return sendJson(res, 200, await checkForUpdate({ stateDir: STATE_DIR }));
  }

  // GET /api/catalog (Dynamic Model Discovery)
  if (method === 'GET' && pathname === '/api/catalog') {
    return sendJson(res, 200, syncLocalCatalog(STATE_DIR));
  }

  // Idle compaction. The settings live under one key so the dashboard and `switch compact`
  // write the same place, and the same defaults, instead of two views that can disagree.
  if (method === 'GET' && pathname === '/api/idle-compact') {
    return sendJson(res, 200, { idleCompact: idleCompactPolicy(loadConfig()) });
  }
  if (method === 'POST' && pathname === '/api/idle-compact') {
    let patch;
    try {
      patch = JSON.parse((await readBody(req, 64 * 1024)).toString('utf8'));
    } catch (err) {
      return sendJson(res, err.status || 400, { error: err.message });
    }
    const invalid = validateIdleCompactPatch(patch);
    if (invalid) return sendJson(res, 400, { error: invalid });
    const cfg = loadConfig() || {};
    cfg[IDLE_COMPACT_KEY] = { ...(cfg[IDLE_COMPACT_KEY] || {}), ...patch };
    try {
      saveConfig(cfg);
    } catch (err) {
      return sendJson(res, 500, { error: err.message });
    }
    return sendJson(res, 200, { idleCompact: idleCompactPolicy(loadConfig()) });
  }

  // Goal Check
  if (method === 'GET' && pathname === '/api/goal-check') {
    const cfg = loadConfig() || {};
    const policy = goalCheckPolicy(cfg);
    const target = resolveJevTarget(policy, cfg.profiles || {});
    const configured = Boolean(target.url && (target.apiKey || policy.sourceProfile));
    return sendJson(res, 200, {
      goalCheck: redactGoalCheck(policy, MASKED_KEY),
      status: {
        enabled: policy.enabled,
        configured,
        model: policy.model,
        endpoint: target.url || '(none)'
      }
    });
  }
  if (method === 'POST' && pathname === '/api/goal-check') {
    let patch;
    try {
      patch = JSON.parse((await readBody(req, 64 * 1024)).toString('utf8'));
    } catch (err) {
      return sendJson(res, err.status || 400, { error: err.message });
    }
    const currentCfg = loadConfig() || {};
    const currentPolicy = goalCheckPolicy(currentCfg);
    const invalid = validateGoalCheckPatch(patch, currentPolicy);
    if (invalid) return sendJson(res, 400, { error: invalid });

    const currentStoredKey = (currentCfg[GOAL_CHECK_KEY]?.apiKey) || '';
    if (patch.apiKey === MASKED_KEY) {
      patch.apiKey = currentStoredKey;
    } else if (patch.apiKey === undefined && Object.hasOwn(currentCfg, GOAL_CHECK_KEY)) {
      patch.apiKey = currentStoredKey;
    }

    currentCfg[GOAL_CHECK_KEY] = { ...(currentCfg[GOAL_CHECK_KEY] || {}), ...patch };
    try {
      saveConfig(currentCfg);
    } catch (err) {
      return sendJson(res, 500, { error: err.message });
    }

    const updatedPolicy = goalCheckPolicy(loadConfig());
    const target = resolveJevTarget(updatedPolicy, (loadConfig() || {}).profiles || {});
    const configured = Boolean(target.url && (target.apiKey || updatedPolicy.sourceProfile));
    return sendJson(res, 200, {
      goalCheck: redactGoalCheck(updatedPolicy, MASKED_KEY),
      status: {
        enabled: updatedPolicy.enabled,
        configured,
        model: updatedPolicy.model,
        endpoint: target.url || '(none)'
      }
    });
  }
  if (method === 'POST' && pathname === '/api/goal-check/test') {
    let body;
    try {
      body = JSON.parse((await readBody(req, 64 * 1024)).toString('utf8'));
    } catch (err) {
      return sendJson(res, err.status || 400, { error: err.message });
    }
    const cfg = loadConfig() || {};
    const currentGC = cfg[GOAL_CHECK_KEY] || {};
    const currentStoredKey = currentGC.apiKey || '';
    const apiKey = body.apiKey === MASKED_KEY ? currentStoredKey : (body.apiKey ?? currentStoredKey);
    const baseURL = body.baseURL !== undefined ? body.baseURL : (currentGC.baseURL || '');
    const decisionEndpoint = body.decisionEndpoint !== undefined ? body.decisionEndpoint : (currentGC.decisionEndpoint || '');
    const model = body.model !== undefined ? body.model : (currentGC.model || 'typesafe/jev-latest');
    const sourceProfile = body.sourceProfile !== undefined ? body.sourceProfile : (currentGC.sourceProfile || '');

    const testRes = await testJevConnection({
      baseURL,
      decisionEndpoint,
      apiKey,
      model,
      sourceProfile,
      profiles: cfg.profiles || {},
      timeoutMs: body.timeoutMs || 8000
    });
    return sendJson(res, 200, testRes);
  }
  if (method !== 'POST') {
    req.resume();
    return sendJson(res, 404, { error: `Not found: ${method} ${pathname}` });
  }

  let body;
  try {
    body = await readJsonBody(req);
  } catch (err) {
    return sendJson(res, err.status || 400, { error: err.message });
  }

  // POST /api/catalog/refresh
  if (method === 'POST' && pathname === '/api/catalog/refresh') {
    const active = getActiveMap(requireConfig(res) || {});
    const cfg = requireConfig(res) || {};
    const claudeProfile = active.claude ? cfg.profiles?.[active.claude] : null;
    const codexProfile = active.codex ? cfg.profiles?.[active.codex] : null;
    const updated = await refreshCatalog(STATE_DIR, { claudeProfile, codexProfile });
    return sendJson(res, 200, { success: true, catalog: updated });
  }

  // POST /api/update: progress as SSE; after a successful update the gateway hands over to the new code.
  if (pathname === '/api/update') {
    if (updateInProgress) return sendJson(res, 409, { error: 'An update is already in progress' });
    updateInProgress = true;
    res.writeHead(200, { 'Content-Type': 'text/event-stream', 'Cache-Control': 'no-cache', 'X-Accel-Buffering': 'no' });
    let result = null;
    try {
      result = await updateGateway({ logger: (text) => sendSSE(res, 'log', { text }) });
      sendSSE(res, 'result', result);
    } catch (err) {
      sendSSE(res, 'error', { message: err.message });
    }
    res.end();
    if (result?.updated) {
      console.log(`[llm-switcher:update] v${result.from} -> v${result.to}.${result.restarts ? ' Handing over to the new code.' : ''}`);
      onUpdated(result);
    }
    if (!result?.restarts) updateInProgress = false;
    return;
  }

  if (CONFIG_CHANGES.has(pathname)) return serialized(() => routeConfigApi(res, method, pathname, body));
  return routeConfigApi(res, method, pathname, body);
}

async function routeConfigApi(res, method, pathname, body) {
  const loaded = requireConfig(res);
  if (!loaded) return;
  // A copy: a refused change must never reach the cached config that other requests read.
  const cfg = structuredClone(loaded);
  const baseRevision = configRevision(loaded);
  if (typeof body.revision === 'string' && body.revision !== baseRevision) {
    return sendJson(res, 409, { error: 'config.json changed since this page loaded it. The page reloads it now; check the change and try again.', revision: baseRevision });
  }

  // POST /api/switch  { target?, profile? | null, deactivate? }
  // R7: a migration collision means config.json is in a shape this build refuses to rewrite.
  // Every route that writes it answers the same way, and the bytes on disk stay as they are.
  if (getMigrationCollision() && ['/api/switch', '/api/toggle', '/api/save-profile', '/api/delete-profile'].includes(pathname)) {
    return sendJson(res, 409, { error: 'Migration collision', clashingKeys: getMigrationCollision().clashingKeys });
  }

  if (pathname === '/api/switch') {
    let err = null;
    if (body.deactivate) {
      // The dashboard sends `deactivate: true` with the key in `profile`; the CLI sends the key itself.
      const key = body.deactivate === true ? body.profile : body.deactivate;
      if (typeof key !== 'string' || !key) return sendJson(res, 400, { error: 'deactivate needs a profile key' });
      // A no-op must not answer success: the dashboard trusts `success` alone.
      if (!isProfileActive(cfg, key)) return sendJson(res, 404, { error: `Profile "${key}" is not active` });
      deactivateProfile(cfg, key);
    } else if (body.target) {
      err = setTargetProfile(cfg, body.target, body.profile || null);
    } else if (body.profile) {
      err = activateProfile(cfg, body.profile);
    } else {
      deactivateAll(cfg);
    }
    if (err) return sendJson(res, 400, { error: err });
    const applied = await commit(cfg, baseRevision);
    return sendJson(res, applied.status || (applied.success === false ? 502 : 200), { success: true, activeProfile: cfg.activeProfile, activeProfiles: cfg.activeProfiles, ...applied });
  }

  // POST /api/toggle  { target?, enabled }
  if (pathname === '/api/toggle') {
    const map = getActiveMap(cfg);
    let err = null;
    if (body.target) {
      if (!TOOLS.includes(body.target)) return sendJson(res, 400, { error: `Unknown target "${body.target}"` });
      let key = null;
      if (body.enabled) {
        const candidates = [map[body.target], cfg.activeProfile, ...Object.keys(cfg.profiles)];
        key = candidates.find(k => hasProfile(cfg, k) && profileAcceptsTarget(cfg.profiles[k], body.target)) || null;
        if (!key) return sendJson(res, 400, { error: `No profile accepts target "${body.target}"` });
      }
      err = setTargetProfile(cfg, body.target, key);
    } else if (body.enabled) {
      if (!Object.keys(cfg.profiles).length) return sendJson(res, 400, { error: 'No profiles configured' });
      // Each tool gets the profile that the `target` form would give it. Turning everything off and on
      // again must not leave a tool on the official endpoint when a profile can serve it.
      const preferred = cfg.activeProfile;
      for (const tool of TOOLS) {
        const key = [map[tool], preferred, ...Object.keys(cfg.profiles)].find(k => hasProfile(cfg, k) && profileAcceptsTarget(cfg.profiles[k], tool));
        if (key) err = err || setTargetProfile(cfg, tool, key);
      }
    } else {
      deactivateAll(cfg);
    }
    if (err) return sendJson(res, 400, { error: err });
    const applied = await commit(cfg, baseRevision);
    return sendJson(res, applied.status || (applied.success === false ? 502 : 200), { success: true, enabled: Boolean(body.enabled), activeProfiles: cfg.activeProfiles, ...applied });
  }

  // POST /api/save-profile  { key, profile }
  if (pathname === '/api/save-profile') {
    const { key, profile } = body;
    if (!isValidProfileKey(key)) {
      return sendJson(res, 400, { error: 'Invalid profile key: use 1-64 chars of letters, digits, ".", "_" or "-"' });
    }
    const invalid = validateProfileInput(profile);
    if (invalid) return sendJson(res, 400, { error: invalid });

    const existing = hasProfile(cfg, key) ? cfg.profiles[key] : {};
    // Merge so unmanaged UI fields are not lost (e.g. `endpoints`).
    const merged = { ...existing, ...profile };
    // A payload without apiKey, or with the mask, keeps the stored key, but only for the destination
    // it was stored with: otherwise one request could send the real key to any host.
    const keepsKey = !Object.hasOwn(profile, 'apiKey') || profile.apiKey === MASKED_KEY;
    if (keepsKey && existing.apiKey && !sameDestination(merged, existing)) {
      return sendJson(res, 400, { error: 'The stored API key is sent only to the baseURL and endpoints it was saved with. Enter the key again to use a new URL.' });
    }
    merged.apiKey = keepsKey ? (existing.apiKey || '') : String(profile.apiKey || '');
    for (const k of ['outFormat', 'optimizerURL', 'thinkingMode', 'thinkingEffort']) {
      if (Object.hasOwn(profile, k) && !profile[k]) delete merged[k];
    }
    if (Object.hasOwn(profile, 'modelEfforts')) {
      merged.modelEfforts = profile.modelEfforts || {};
    }
    // The merge above keeps a key the payload does not mention, so a retired one has to be dropped
    // here: the window comes from the model's own list now, and a flag left in config.json would
    // be read by nothing while still telling the next reader that the window is a choice.
    delete merged.model1M;
    cfg.profiles[key] = merged;

    // A target assigned to this profile whose new inFormat no longer supports it -> unassign that target.
    const map = getActiveMap(cfg);
    cfg.activeProfiles = map;
    let unassigned = false;
    for (const t of TOOLS) {
      if (map[t] === key && !profileAcceptsTarget(merged, t)) {
        map[t] = null;
        unassigned = true;
      }
    }

    // Profile is active (or was just unassigned from a target) -> refresh 1M flags / env files.
    let applied;
    try {
      applied = isProfileActive(cfg, key) || unassigned ? await commit(cfg, baseRevision) : (saveConfig(cfg), { revision: configRevision(cfg) });
    } catch (err) {
      // saveConfig refuses while a migration collision or migration error blocks writes (R7).
      if (getMigrationError() || getMigrationCollision()) {
        return sendJson(res, 409, { error: err.message });
      }
      throw err;
    }
    return sendJson(res, applied.status || (applied.success === false ? 502 : 200), { success: true, ...applied });
  }

  // POST /api/delete-profile  { key }
  if (pathname === '/api/delete-profile') {
    const err = deleteProfile(cfg, body.key);
    if (err) return sendJson(res, 404, { error: err });
    const applied = await commit(cfg, baseRevision);
    return sendJson(res, applied.status || (applied.success === false ? 502 : 200), { success: true, ...applied });
  }

  // POST /api/blindfold/sync — the CLI asks the owner to bring the interceptor in line with config.json.
  if (pathname === '/api/blindfold/sync') {
    const r = await reconcile(cfg);
    return sendJson(res, r.ok ? 200 : 500, r);
  }

  // POST /api/test-upstream
  if (pathname === '/api/test-upstream') {
    try {
      const r = await testUpstream(body, cfg);
      return sendJson(res, r.status, r.json);
    } catch (err) {
      return sendJson(res, 200, { ok: false, error: err.name === 'TimeoutError' ? 'Timed out waiting for upstream' : (err.cause?.message || err.message) });
    }
  }

  // POST /api/fetch-models
  if (pathname === '/api/fetch-models') {
    try {
      const r = await fetchModels(body, cfg);
      return sendJson(res, r.status, r.json);
    } catch (err) {
      return sendJson(res, 200, { ok: false, error: err.name === 'TimeoutError' ? 'Timed out waiting for upstream' : (err.cause?.message || err.message) });
    }
  }

  return sendJson(res, 404, { error: `Not found: ${method} ${pathname}` });
}
