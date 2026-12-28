// How the gateway and its admin worker read a request body and write an answer.
import zlib from 'node:zlib';
import { promisify } from 'node:util';

export const MAX_BODY_SIZE = 50 * 1024 * 1024; // 50MB
export const MAX_API_BODY_SIZE = 1024 * 1024;  // 1MB for /api/*

export function sendJson(res, status, obj, headers = {}) {
  if (res.headersSent) {
    try { res.end(); } catch {}
    return;
  }
  res.writeHead(status, { 'Content-Type': 'application/json', ...headers });
  res.end(JSON.stringify(obj));
}

/** The answer to a request whose handler threw. */
export function answerFailure(res, err) {
  console.error('[llm-switcher] Unhandled request error:', err);
  if (!res.headersSent) sendJson(res, err.status || 500, { error: { message: `Gateway error: ${err.message}` } });
  else try { res.end(); } catch {}
}

export function sendSSE(res, event, data) {
  // event=null -> raw `data:` line (OpenAI Chat / Vertex clients).
  if (event) res.write(`event: ${event}\ndata: ${JSON.stringify(data)}\n\n`);
  else res.write(`data: ${JSON.stringify(data)}\n\n`);
}

export function readBody(req, limit) {
  return new Promise((resolve, reject) => {
    let size = 0;
    let tooLarge = false;
    const chunks = [];
    req.on('data', chunk => {
      if (tooLarge) return;
      size += chunk.length;
      if (size > limit) {
        tooLarge = true;
        const err = new Error(`Payload Too Large (max ${Math.round(limit / 1024 / 1024)}MB)`);
        err.status = 413;
        reject(err);
        req.resume();
        return;
      }
      chunks.push(chunk);
    });
    req.on('end', () => {
      if (tooLarge) return;
      decodeBody(Buffer.concat(chunks), req.headers['content-encoding'], limit).then(resolve, reject);
    });
    req.on('error', err => {
      err.status = 400;
      reject(err);
    });
  });
}

const INFLATERS = {
  gzip: promisify(zlib.gunzip),
  deflate: promisify(zlib.inflate),
  br: promisify(zlib.brotliDecompress),
  ...(typeof zlib.zstdDecompress === 'function' ? { zstd: promisify(zlib.zstdDecompress) } : {})
};

// Decompression runs off the event loop and stops at the raw-body limit: a few KB of gzip can
// expand to gigabytes.
export async function decodeBody(raw, contentEncoding, limit) {
  let encoding = String(contentEncoding || '').toLowerCase().trim();
  if (!['gzip', 'deflate', 'br', 'zstd'].includes(encoding)) {
    // Magic bytes: some clients compress without saying so.
    if (raw.length >= 4 && raw[0] === 0x28 && raw[1] === 0xb5 && raw[2] === 0x2f && raw[3] === 0xfd && INFLATERS.zstd) encoding = 'zstd';
    else if (raw.length >= 2 && raw[0] === 0x1f && raw[1] === 0x8b) encoding = 'gzip';
    else return raw;
  }
  const inflate = INFLATERS[encoding];
  if (!inflate) throw Object.assign(new Error('zstd decompression not supported in this Node.js version'), { status: 415 });
  try {
    return await inflate(raw, { maxOutputLength: limit });
  } catch (err) {
    if (err.code === 'ERR_BUFFER_TOO_LARGE') {
      throw Object.assign(new Error(`Payload Too Large after decompression (max ${Math.round(limit / 1024 / 1024)}MB)`), { status: 413 });
    }
    err.status = 400;
    throw err;
  }
}

export async function readJsonBody(req, limit = MAX_API_BODY_SIZE) {
  const buf = await readBody(req, limit);
  try {
    const v = JSON.parse(buf.toString('utf8') || '{}');
    if (!v || typeof v !== 'object' || Array.isArray(v)) throw new Error('JSON body must be an object');
    return v;
  } catch (e) {
    const err = new Error(`Invalid JSON body: ${e.message}`);
    err.status = 400;
    throw err;
  }
}
