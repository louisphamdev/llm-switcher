// The real window of every model a profile serves.
//
// A coding tool sizes a session, and its auto-compact point, from the window its own catalog
// gives it. So the gateway reports what the model really has instead of a number someone picked
// in a checkbox. Two numbers come out of a provider's list:
//
//   context  the whole window the model accepts
//   compact  the window to compress at, which a Codex model publishes as `context_window`
//            next to `max_context_window` (272K against 872K)
//
// A model whose list gives only one window has no compact window, and a provider that lists no
// limits at all leaves both unknown: the caller then falls back to its own template rather than
// inventing a number.
import fs from 'node:fs';
import path from 'node:path';
import os from 'node:os';

const ONE_HOUR_MS = 60 * 60 * 1000;
const DEFAULT_TTL_MS = ONE_HOUR_MS;
const FETCH_TIMEOUT_MS = 15000;
const REFRESH_RETRY_MS = 5 * 60 * 1000;

const n = v => (Number.isFinite(v) && v > 0 ? Math.round(v) : 0);

// An entry stamped after `now` came from a clock that moved back or a hand edit: stale, not fresh forever.
const isFresh = (entry, now, ttlMs) => Number.isFinite(entry?.at) && entry.at > 0 && entry.at <= now && now - entry.at < ttlMs;

// One entry of a provider's list -> the two windows, plus `output` (the most the model writes)
// when the list names it; null when it names none.
export function parseModelWindows(m) {
  if (!m || typeof m !== 'object') return null;
  const top = m.top_provider && typeof m.top_provider === 'object' ? m.top_provider : {};
  const context = n(m.max_context_window) || n(m.context_length) || n(top.context_length) || n(m.context_window);
  // intact serves the threshold under its own name; a Codex-shaped list carries it as the
  // smaller of the two windows it publishes.
  const compact = n(m.compact_window) || n(m.compaction_threshold)
    || (context && n(m.context_window) && n(m.context_window) < context ? n(m.context_window) : 0);
  const output = n(m.max_output_tokens) || n(top.max_completion_tokens);
  if (!context && !compact && !output) return null;
  return output ? { context, compact, output } : { context, compact };
}

// The list as it names the models, so a caller can look one up by the id a profile maps.
export function parseModelList(data) {
  const entries = Array.isArray(data?.data) ? data.data
    : Array.isArray(data) ? data
    : Array.isArray(data?.models) ? data.models
    : [];
  const out = {};
  for (const m of entries) {
    const id = String(typeof m === 'string' ? m : (m?.id || m?.name || '')).replace(/^models\//, '');
    if (!id) continue;
    const w = parseModelWindows(m);
    if (w) out[id] = w;
  }
  return out;
}

/**
 * Reads a provider's model list for its windows. Returns {} on any failure: a profile whose
 * upstream cannot be reached keeps the last answer, never a wrong window.
 */
export async function fetchProfileWindows(baseURL, apiKey, { timeoutMs = FETCH_TIMEOUT_MS } = {}) {
  const base = String(baseURL || '').replace(/\/+$/, '');
  if (!base) return {};
  try {
    const headers = { accept: 'application/json' };
    if (apiKey) {
      headers.authorization = `Bearer ${apiKey}`;
      headers['x-api-key'] = apiKey;
    }
    const res = await fetch(`${base}/models`, { headers, signal: AbortSignal.timeout(timeoutMs) });
    if (!res.ok) return {};
    return parseModelList(await res.json());
  } catch {
    return {};
  }
}

/**
 * The windows of a profile's models, from the cache when it is fresh and from the profile's own
 * list when it is not. A failed read keeps the stale answer, because an old window only sizes a
 * session slightly wrong, while an empty one would hand the tool a template window it may not
 * have. Never throws.
 */
export async function resolveProfileWindows(stateDir, cacheKey, baseURL, apiKey, { ttlMs = DEFAULT_TTL_MS, now = Date.now() } = {}) {
  const cache = readWindowsCache(stateDir);
  const entry = cache[cacheKey] || {};
  if (isFresh(entry, now, ttlMs)) return entry.models || {};
  const listed = await fetchProfileWindows(baseURL, apiKey);
  if (Object.keys(listed).length) {
    // Merged per model and per number: a list that names only an output limit keeps the cached windows.
    // An output limit is never carried forward: the entry is stamped now, so it must be one this list states.
    const models = {};
    for (const [id, w] of Object.entries(entry.models || {})) {
      const { output: _output, ...windows } = w && typeof w === 'object' ? w : {};
      models[id] = windows;
    }
    for (const [id, w] of Object.entries(listed)) {
      const merged = { ...(models[id] || {}) };
      for (const [k, v] of Object.entries(w)) if (v > 0 || !(merged[k] > 0)) merged[k] = v;
      models[id] = merged;
    }
    // Read again just before the write: another profile's refresh may have written while this list loaded.
    const latest = readWindowsCache(stateDir);
    latest[cacheKey] = { at: now, baseURL, models };
    writeWindowsCache(stateDir, latest);
    return models;
  }
  return entry.models || {};
}

/**
 * Reads a profile's list in the background, so a request that found no fresh entry is clamped from
 * the next request on. One read per cache key at a time, and none again within retryMs of the last,
 * so a provider with no usable list costs one read per interval. Returns the read, which never rejects, or null.
 */
export function createWindowsRefresher(stateDir, { retryMs = REFRESH_RETRY_MS, debug = () => {} } = {}) {
  const running = new Map();
  const lastTry = new Map();
  // The caller does not await the read, so a logger that throws must not turn it into a rejection.
  const log = (msg) => { try { debug(msg); } catch {} };
  return function refresh(cacheKey, baseURL, apiKey) {
    if (running.has(cacheKey)) return running.get(cacheKey);
    if (Date.now() - (lastTry.get(cacheKey) ?? -Infinity) < retryMs) return null;
    lastTry.set(cacheKey, Date.now());
    const read = resolveProfileWindows(stateDir, cacheKey, baseURL, apiKey)
      .then(() => {
        if (!Object.keys(cachedProfileWindows(stateDir, cacheKey)).length) log(`model list refresh for ${cacheKey}: no limits read`);
      })
      .catch(err => log(`model list refresh for ${cacheKey} failed: ${err?.message}`))
      .finally(() => running.delete(cacheKey));
    running.set(cacheKey, read);
    return read;
  };
}

// One address however it is spelled: scheme and host are case-blind, and a trailing slash adds nothing.
export function normalizeBaseURL(baseURL) {
  return String(baseURL || '').trim().replace(/\/+$/, '').replace(/^[a-z][a-z0-9+.-]*:\/\/[^/]*/i, m => m.toLowerCase());
}

export function windowsCacheKey(profileKey, baseURL) {
  return `${profileKey || 'profile'}@${normalizeBaseURL(baseURL)}`;
}

// The cached windows of one profile while they are fresh, without reading the list again.
export function cachedProfileWindows(stateDir, cacheKey, { ttlMs = DEFAULT_TTL_MS, now = Date.now() } = {}) {
  const entry = readWindowsCache(stateDir)[cacheKey];
  return isFresh(entry, now, ttlMs) ? entry.models || {} : {};
}

export function windowsCachePath(stateDir) {
  return path.join(stateDir, 'model-windows.json');
}

export function readWindowsCache(stateDir) {
  try {
    const d = JSON.parse(fs.readFileSync(windowsCachePath(stateDir), 'utf8'));
    return d && typeof d === 'object' && !Array.isArray(d) ? d : {};
  } catch {
    return {};
  }
}

/**
 * Puts the finished file `tmp`, which holds `data`, in the place of `file`. Windows refuses the rename
 * while another process reads `file`; writing in place is allowed then. A crash in the middle of that
 * leaves invalid JSON, so this is for caches, whose readers drop such a file.
 */
export function replaceFile(tmp, file, data) {
  try { fs.renameSync(tmp, file); } catch (err) {
    if (!['EPERM', 'EACCES', 'EBUSY'].includes(err.code)) throw err;
    fs.writeFileSync(file, data, { mode: fs.statSync(tmp).mode });
    fs.unlinkSync(tmp);
  }
}

export function writeWindowsCache(stateDir, cache) {
  const p = windowsCachePath(stateDir);
  const tmp = `${p}.${process.pid}.tmp`;
  try {
    const text = JSON.stringify(cache);
    fs.writeFileSync(tmp, text, 'utf8');
    replaceFile(tmp, p, text);
    return true;
  } catch {
    try { fs.rmSync(tmp, { force: true }); } catch {}
    return false;
  }
}

/**
 * The windows the Codex CLI itself cached for its signed-in account. It is the fallback for a
 * profile that lists no limits: those numbers came from the provider the CLI uses, so they are
 * better than the template and never a guess. Returns {} when the tool keeps no list.
 */
export function readLocalCodexWindows(sources = {}) {
  const codexHome = sources.codexHome || process.env.CODEX_HOME || path.join(os.homedir(), '.codex');
  try {
    const d = JSON.parse(fs.readFileSync(path.join(codexHome, 'models_cache.json'), 'utf8'));
    const models = Array.isArray(d?.models) ? d.models : [];
    const out = {};
    for (const m of models) {
      const id = m && typeof m.slug === 'string' ? m.slug : '';
      const context = n(m?.max_context_window) || n(m?.context_window);
      const compact = context && n(m.context_window) < context ? n(m.context_window) : 0;
      if (id && context) out[id] = { context, compact };
    }
    return out;
  } catch {
    return {};
  }
}
