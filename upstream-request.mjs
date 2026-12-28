// Where a request of a profile goes, and with which headers.
import { OUT_FORMATS } from './formats.mjs';
import { PROBE_HEADER } from './contract.mjs';

export function resolveOutFormat(profile, mappedModel) {
  if (profile.outFormat && OUT_FORMATS.includes(profile.outFormat)) return profile.outFormat;
  const mode = profile.mode || 'hybrid';
  if (mode === 'direct') return 'anthropic';
  if (mode === 'convert') return 'openai-chat';
  return String(mappedModel || '').toLowerCase().startsWith('claude-') ? 'anthropic' : 'openai-chat';
}

// Client headers that must NOT be forwarded upstream: client credentials (e.g. the Gemini SDK's x-goog-api-key
// would leak to a third-party upstream), switcher control headers, and hop-by-hop / network identity headers.
// x-intact-trace is on this list because a client must never choose the id that joins the two
// halves of a captured exchange. Only the contract lab of this gateway writes it.
export const BLOCKED_PASSTHROUGH = new Set([
  'x-api-key', 'x-goog-api-key', 'x-goog-user-project', 'x-profile', 'x-llm-profile',
  'x-real-ip', 'x-forwarded-for', 'x-forwarded-host', 'x-forwarded-proto', 'x-forwarded-port',
  'x-intact-trace', PROBE_HEADER, 'x-llm-switcher-token'
]);

export function upstreamEndpoint(profile, outFormat, model, stream, req) {
  const base = String(profile.baseURL || '').replace(/\/+$/, '');
  const ov = profile.endpoints || {};
  const key = profile.apiKey || '';
  const headers = { 'Content-Type': 'application/json' };

  // Safely pass through client headers from intermediate tools (x-request-id, traceparent, x-...)
  if (req?.headers) {
    for (const [k, v] of Object.entries(req.headers)) {
      const lk = k.toLowerCase();
      if ((lk.startsWith('x-') || lk === 'traceparent' || lk === 'tracestate') && !BLOCKED_PASSTHROUGH.has(lk)) {
        headers[lk] = v;
      }
    }
  }

  if (outFormat === 'anthropic') {
    headers['x-api-key'] = key;
    headers['anthropic-version'] = req?.headers?.['anthropic-version'] || '2023-06-01';
    if (req?.headers?.['anthropic-beta']) headers['anthropic-beta'] = req.headers['anthropic-beta'];
  } else {
    headers['authorization'] = `Bearer ${key}`;
  }

  if (outFormat === 'anthropic') {
    return { url: ov.anthropic || `${base}/messages`, headers };
  }
  if (outFormat === 'vertex') {
    const action = stream ? 'streamGenerateContent' : 'generateContent';
    const url = ov.vertex
      ? ov.vertex.replace('{model}', encodeURIComponent(model)).replace('{action}', action)
      : `${base}/models/${encodeURIComponent(model)}:${action}`;
    return { url: stream && !/[?&]alt=sse/.test(url) ? `${url}${url.includes('?') ? '&' : '?'}alt=sse` : url, headers };
  }
  return { url: ov['openai-chat'] || `${base}/chat/completions`, headers };
}

// Bifrost: intact names, per model, the User-Agent prefix of the provider's own client (bifrost_ua).
// When the caller is that client, the request crosses as it is: only the key changes.
const bifrostUACache = new Map();
// A failed lookup holds the convert route only this long, so a short intact outage does not pin it.
const BIFROST_RETRY_MS = (() => {
  const v = Number(process.env.LLM_SWITCHER_BIFROST_RETRY_MS);
  return Number.isFinite(v) && v >= 0 ? v : 30000;
})();
export async function bifrostUAFor(profile, model) {
  const base = String(profile.baseURL || '').replace(/\/+$/, '');
  if (!base || !model) return '';
  const key = `${base}\n${model}`;
  const hit = bifrostUACache.get(key);
  if (hit && hit.until > Date.now()) return hit.ua;
  let ua = '';
  let failure = '';
  try {
    const r = await fetch(`${base}/models/${model.split('/').map(encodeURIComponent).join('/')}`, {
      headers: { authorization: `Bearer ${profile.apiKey || ''}` }, signal: AbortSignal.timeout(3000)
    });
    // Only a 2xx is an answer. A 404 can be an intact older than 0.1.14 or a wrong baseURL.
    if (r.ok) ua = String((await r.json())?.bifrost_ua || '');
    else failure = `HTTP ${r.status}`;
  } catch (err) {
    failure = err.message;
  }
  // One line per failure streak, not one per retry.
  if (failure && !hit?.failed) console.warn(`[llm-switcher] Bifrost lookup of "${model}" at ${base} failed (${failure}); the convert route serves it, retry in ${BIFROST_RETRY_MS} ms`);
  bifrostUACache.set(key, { ua, failed: Boolean(failure), until: Date.now() + (failure ? BIFROST_RETRY_MS : 10 * 60 * 1000) });
  return ua;
}
