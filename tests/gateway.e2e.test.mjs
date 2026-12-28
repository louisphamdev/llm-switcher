// End-to-end tests: spawn proxy.mjs against a mock upstream (offline, no real API key needed).
// Run: node --test tests/
import { test, before, after } from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import net from 'node:net';
import fs from 'node:fs';
import crypto from 'node:crypto';
import os from 'node:os';
import path from 'node:path';
import { spawn, spawnSync } from 'node:child_process';
import zlib from 'node:zlib';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { assertValidAnthropicEvents, stopChild, reapDir, reapDirSync, onAbnormalExit } from './helpers.mjs';
import { createFrameReader } from '../blindfold/wsframe.mjs';
import { spawnGateway } from './gateway-process.mjs';

const MASKED = '__LLM_SWITCHER_KEEP_KEY__';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');

let upstream, upstreamPort, proxy, proxyPort, tmpDir, fakeInterceptor, blindfoldPort, certsDir, cancelExitReap;
const received = []; // { url, headers, body }
// A model list read, kept apart so a background read never shows up as the last request a test made.
const modelReads = [];
const hangState = { closed: false, slowAborted: false };
const bigState = { finishedAt: 0 };

function freePort() {
  return new Promise((resolve, reject) => {
    const s = http.createServer();
    s.listen(0, '127.0.0.1', () => {
      const { port } = s.address();
      s.close(() => resolve(port));
    });
    s.on('error', reject);
  });
}

// The blindfold check only passes with a certificate in hand, and minting one needs bash and
// openssl. Where they are missing this fixture says so for the two tests that need it instead of
// failing them with a confusing 502.
function findBash() {
  for (const candidate of ['bash', 'C:\\Program Files\\Git\\bin\\bash.exe', '/usr/bin/bash', '/bin/bash']) {
    try {
      const r = spawnSync(candidate, ['--version'], { stdio: 'ignore', timeout: 5000 });
      if (!r.error && r.status === 0) return candidate;
    } catch { /* try the next candidate */ }
  }
  return null;
}
const BASH = findBash();
const noCerts = BASH ? false : 'needs bash + openssl to mint the interceptor certificate';

function buildCerts(dir) {
  const script = path.join(ROOT, 'blindfold', 'make-certs.sh');
  const r = spawnSync(BASH, [script, 'chatgpt.com', dir.replace(/\\/g, '/')], { encoding: 'utf8' });
  if (r.status !== 0) throw new Error(`make-certs.sh failed: ${r.stderr || r.stdout}`);
}

const sse = (res, objs, { raw = [] } = {}) => {
  res.writeHead(200, { 'Content-Type': 'text/event-stream' });
  for (const o of objs) res.write(`data: ${JSON.stringify(o)}\n\n`);
  for (const r of raw) res.write(r);
  res.end();
};

// Upstream errors keyed by a MOCK_ERR:<key> marker in the last user message: [status, message].
const MOCK_ERRORS = {
  comma: [400, "This model's maximum context length is 131,072 tokens. However, your messages resulted in 140,000 tokens."],
  dot: [400, 'Input exceeds the context window of 131.072 tokens: requested 140.000 tokens'],
  space: [400, 'maximum context length is 131 072 tokens, you requested 140 000 tokens'],
  underscore: [400, 'maximum context length is 131_072 tokens, you requested 140_000 tokens'],
  prefixed: [400, 'prompt is too long: 200000 tokens > 199999 maximum'],
  nonumber: [400, 'The input exceeds the context window of this model.'],
  ksuffix: [400, 'maximum context length is 128k tokens, you requested 140k tokens'],
  msuffix: [400, "This model's maximum context length is 1m tokens. However, your messages resulted in 1.2M tokens."],
  narrownbsp: [400, 'maximum context length is 131\u202f072 tokens, you requested 140\u202f000 tokens'],
  nbsp: [400, 'maximum context length is 131\u00a0072 tokens, you requested 140\u00a0000 tokens'],
  apostrophe: [400, "maximum context length is 131'072 tokens, you requested 140'000 tokens"],
  indian: [400, 'maximum context length is 1,31,072 tokens, you requested 1,40,000 tokens'],
  tokenlimit: [400, 'context_length_exceeded: input is 140000 tokens, over the token limit of 131072'],
  decimal: [400, 'context_length_exceeded: limit of 3.141 seconds per call; input is 140000 tokens'],
  fraction: [400, 'context_length_exceeded: limit 0.125 of the window; input is 140000 tokens'],
  limitof: [400, 'context_length_exceeded: limit of 131072 tokens, input is 140000 tokens'],
  limitbare: [400, 'context_length_exceeded: limit 131072 tokens, input is 140000 tokens'],
  limitnotokens: [400, 'context_length_exceeded: limit of 131072. input is 140000 tokens'],
  hugek: [400, 'maximum context length is 100000000000000000000k tokens, you requested 200000000000000000000k tokens'],
  hugedigits: [400, 'maximum context length is 123456789012345678901 tokens, you requested 223456789012345678901 tokens'],
  zero: [400, 'maximum context length is 0 tokens, you requested 140000 tokens'],
  zerok: [400, 'maximum context length is 0k tokens, you requested 140k tokens'],
  zeroasked: [400, 'maximum context length is 131072 tokens, you requested 0 tokens'],
  rate: [429, 'Rate limit reached on context tokens per minute: maximum context length is 131,072'],
  server: [500, "Internal error: this model's maximum context length is 131,072 tokens"]
};

function startUpstream() {
  upstream = http.createServer((req, res) => {
    let body = '';
    req.on('data', c => { body += c; });
    req.on('end', () => {
      const json = body ? JSON.parse(body) : {};
      if (req.method === 'GET' && req.url.split('?')[0].endsWith('/models')) modelReads.push({ url: req.url, headers: req.headers });
      else received.push({ url: req.url, headers: req.headers, body: json, raw: body });
      const lastUser = JSON.stringify(json.messages?.at(-1) ?? json.contents?.at(-1) ?? '');

      // A stand-in intact: claude/* is a Claude Code account, the rest is not.
      if (req.method === 'GET' && req.url.startsWith('/intact/v1/models/')) {
        const id = decodeURIComponent(req.url.slice('/intact/v1/models/'.length));
        res.writeHead(200, { 'Content-Type': 'application/json' });
        return res.end(JSON.stringify({ id, owned_by: id.split('/')[0], ...(id.startsWith('claude/') ? { bifrost_ua: 'claude-cli/' } : {}) }));
      }
      // A provider list with real windows: a 1M model that also names the point to compress at,
      // and a smaller one. A model the list says nothing of keeps the catalog template.
      // Two accounts on one baseURL whose lists name different output limits, read a little slowly.
      if (req.method === 'GET' && req.url.startsWith('/chat/v1/models') && /^Bearer sk-cap-[ab]$/.test(req.headers.authorization || '')) {
        const output = req.headers.authorization === 'Bearer sk-cap-a' ? 8192 : 2048;
        return setTimeout(() => {
          res.writeHead(200, { 'Content-Type': 'application/json' });
          res.end(JSON.stringify({ data: [{ id: 'up-capped', context_length: 200000, max_output_tokens: output }] }));
        }, 100);
      }
      if (req.method === 'GET' && req.url.startsWith('/chat/v1/models')) {
        res.writeHead(200, { 'Content-Type': 'application/json' });
        return res.end(JSON.stringify({ data: [
          { id: 'gpt-5.6-sol', context_length: 1048576, compact_window: 272000 },
          { id: 'up-opus', context_length: 200000 },
          { id: 'up-capped', context_length: 200000, max_output_tokens: 8192 }
        ] }));
      }
      if (req.url.startsWith('/intact/v1/messages')) {
        res.writeHead(200, { 'Content-Type': 'application/json' });
        return res.end(JSON.stringify({ id: 'msg_n', type: 'message', role: 'assistant', model: json.model, content: [{ type: 'text', text: 'bifrost ok' }], stop_reason: 'end_turn', usage: { input_tokens: 3, output_tokens: 2 } }));
      }
      if (req.url.startsWith('/intact/v1/chat/completions')) {
        res.writeHead(200, { 'Content-Type': 'application/json' });
        return res.end(JSON.stringify({ id: 'c1', object: 'chat.completion', model: json.model, choices: [{ index: 0, message: { role: 'assistant', content: 'converted ok' }, finish_reason: 'stop' }], usage: { prompt_tokens: 1, completion_tokens: 1 } }));
      }
      if (req.url.startsWith('/chat/v1/chat/completions')) {
        // A text-only model: it refuses any image part, and one that refuses for an unrelated reason.
        const hasImage = (json.messages || []).some(m => Array.isArray(m.content) && m.content.some(p => p?.type === 'image_url'));
        if (json.model === 'up-textonly' && hasImage) {
          res.writeHead(400, { 'Content-Type': 'application/json' });
          return res.end(JSON.stringify({ error: { message: 'Failed to deserialize the JSON body: messages[0]: unknown variant `image_url`, expected `text`', type: 'invalid_request_error' } }));
        }
        if (json.model === 'up-textonly' && lastUser.includes('RETRY_FAILS')) {
          res.writeHead(400, { 'Content-Type': 'application/json' });
          return res.end(JSON.stringify({ error: { message: 'try again later', type: 'invalid_request_error' } }));
        }
        if (json.model === 'up-badreq') {
          res.writeHead(400, { 'Content-Type': 'application/json' });
          return res.end(JSON.stringify({ error: { message: 'temperature must be between 0 and 2', type: 'invalid_request_error' } }));
        }
        if (lastUser.includes('TOOL_ALIAS_REPLAY')) {
          const reference = json.messages.find(m => m.role === 'tool');
          const name = JSON.parse(reference.content).tool_name;
          if (!json.tools.some(t => t.function.name === name)) {
            return sse(res, [{ error: { message: `upstream called undeclared tool '${name}'`, type: 'server_error' } }]);
          }
          return sse(res, [
            { choices: [{ index: 0, delta: { tool_calls: [{ index: 0, id: 'console1', type: 'function', function: { name, arguments: '{"pageSize":0}' } }] } }] },
            { choices: [{ index: 0, delta: { tool_calls: [{ index: 1, id: 'search2', type: 'function', function: { name: 'ToolSearch', arguments: '{"query":"select:' } }] } }] },
            { choices: [{ index: 0, delta: { tool_calls: [{ index: 1, function: { arguments: `${name}","max_results":5}` } }] } }] },
            { choices: [{ index: 0, delta: {}, finish_reason: 'tool_calls' }], usage: { prompt_tokens: 10, completion_tokens: 15 } }
          ], { raw: ['data: [DONE]\n\n'] });
        }
        if (lastUser.includes('PLACEHOLDER_ECHO')) {
          const args = '{"cmd":"ls","env":{"A":"1","_placeholder":true},"opts":{"_placeholder":"keep"},"_placeholder":true}';
          if (!json.stream) {
            res.writeHead(200, { 'Content-Type': 'application/json' });
            return res.end(JSON.stringify({ choices: [{ index: 0, message: { role: 'assistant', content: null, tool_calls: [{ id: 'call_ph', type: 'function', function: { name: 'run', arguments: args } }] }, finish_reason: 'tool_calls' }], usage: { prompt_tokens: 5, completion_tokens: 5 } }));
          }
          return sse(res, [
            { choices: [{ index: 0, delta: { tool_calls: [{ index: 0, id: 'call_ph', type: 'function', function: { name: 'run', arguments: args.slice(0, 30) } }] } }] },
            { choices: [{ index: 0, delta: { tool_calls: [{ index: 0, function: { arguments: args.slice(30) } }] } }] },
            { choices: [{ index: 0, delta: {}, finish_reason: 'tool_calls' }], usage: { prompt_tokens: 5, completion_tokens: 5 } }
          ], { raw: ['data: [DONE]\n\n'] });
        }
        if (lastUser.includes('RATE_LIMIT')) {
          res.writeHead(429, { 'Content-Type': 'application/json', 'retry-after': '7' });
          return res.end(JSON.stringify({ error: { message: 'slow down' } }));
        }
        const mockErr = lastUser.match(/MOCK_ERR:(\w+)/)?.[1];
        if (mockErr && MOCK_ERRORS[mockErr]) {
          const [status, message] = MOCK_ERRORS[mockErr];
          res.writeHead(status, { 'Content-Type': 'application/json' });
          return res.end(JSON.stringify({ error: { message, type: 'invalid_request_error' } }));
        }
        if (lastUser.includes('CONTEXT_OVERFLOW')) {
          res.writeHead(400, { 'Content-Type': 'application/json' });
          return res.end(JSON.stringify({ error: { message: "This model's maximum context length is 131072 tokens. However, you requested 140000 tokens (132000 in the messages, 8000 in the completion). Please reduce the length of the messages or completion.", type: 'invalid_request_error', code: 'invalid_request_error' } }));
        }
        if (lastUser.includes('APPLY_PATCH')) {
          return sse(res, [
            { choices: [{ index: 0, delta: { tool_calls: [{ index: 0, id: 'call_patch', type: 'function', function: { name: 'apply_patch', arguments: '{"input":"*** Begin Patch\\n' } }] } }] },
            { choices: [{ index: 0, delta: { tool_calls: [{ index: 0, function: { arguments: '*** End Patch"}' } }] } }] },
            { choices: [{ index: 0, delta: {}, finish_reason: 'tool_calls' }] }
          ]);
        }
        if (lastUser.includes('ERROR_THEN_HANG')) {
          res.writeHead(200, { 'Content-Type': 'text/event-stream' });
          res.write(`data: ${JSON.stringify({ error: { message: 'in-band failure' } })}\n\n`);
          res.on('close', () => { hangState.closed = true; });
          return;
        }
        if (lastUser.includes('SLOW_TURN')) {
          res.on('close', () => { if (!res.writableEnded) hangState.slowAborted = true; });
          res.writeHead(200, { 'Content-Type': 'text/event-stream' });
          res.write(`data: ${JSON.stringify({ choices: [{ index: 0, delta: { content: 'slow ' } }] })}\n\n`);
          return setTimeout(() => {
            res.write(`data: ${JSON.stringify({ choices: [{ index: 0, delta: { content: 'done' }, finish_reason: 'stop' }] })}\n\n`);
            res.end();
          }, 300);
        }
        if (lastUser.includes('MID_STREAM_ERROR')) {
          return sse(res, [
            { choices: [{ index: 0, delta: { content: 'partial' } }] },
            { error: { message: 'upstream exploded' } }
          ]);
        }
        if (!json.stream) {
          return res.end(JSON.stringify({
            choices: [{ index: 0, message: { role: 'assistant', content: '<think>quiet plan</think>Final answer' }, finish_reason: 'stop' }],
            usage: { prompt_tokens: 50, completion_tokens: 4 }
          }));
        }
        return sse(res, [
          { choices: [{ index: 0, delta: { role: 'assistant', reasoning_content: 'Let me think' } }] },
          { choices: [{ index: 0, delta: { content: 'Running tool' } }] },
          { choices: [{ index: 0, delta: { tool_calls: [{ index: 0, id: 'call_A', type: 'function', function: { name: 'read_file', arguments: '{"pa' } }] } }] },
          { choices: [{ index: 0, delta: { tool_calls: [{ index: 0, function: { arguments: 'th":"a.txt"}' } }] } }] },
          { choices: [{ index: 0, delta: {}, finish_reason: 'tool_calls' }] },
          { choices: [], usage: { prompt_tokens: 1234, completion_tokens: 56, prompt_tokens_details: { cached_tokens: 1000 } } }
        ], { raw: ['data: [DONE]\n\n'] });
      }

      if (req.url.startsWith('/vtx/models/')) {
        return sse(res, [
          { candidates: [{ content: { role: 'model', parts: [{ text: 'thinking about it', thought: true }] } }] },
          { candidates: [{ content: { role: 'model', parts: [{ functionCall: { name: 'get_weather', args: { city: 'Hanoi' } }, thoughtSignature: 'SIG_HANOI' }] } }] },
          { candidates: [{ content: { role: 'model', parts: [{ functionCall: { name: 'get_weather', args: { city: 'Saigon' } } }] }, finishReason: 'STOP' }], usageMetadata: { promptTokenCount: 20, candidatesTokenCount: 9 } }
        ]);
      }

      if (req.url.startsWith('/ant/messages/count_tokens')) {
        res.writeHead(200, { 'Content-Type': 'application/json' });
        return res.end(JSON.stringify({ input_tokens: 4242 }));
      }

      const antSse = (events) => events.map(([e, d]) => `event: ${e}\ndata: ${JSON.stringify(d)}\n\n`).join('');
      const antStart = ['message_start', { type: 'message_start', message: { id: 'm', type: 'message', role: 'assistant', model: json.model, content: [], usage: { input_tokens: 11, output_tokens: 1 } } }];
      const antEnd = [['message_delta', { type: 'message_delta', delta: { stop_reason: 'end_turn' }, usage: { output_tokens: 7 } }], ['message_stop', { type: 'message_stop' }]];
      if (req.url.startsWith('/ant/messages') && lastUser.includes('DIRECT_STREAM')) {
        res.writeHead(200, { 'Content-Type': 'text/event-stream' });
        return res.end(antSse([antStart, ...antEnd]));
      }
      if (req.url.startsWith('/ant/messages') && lastUser.includes('DIRECT_BREAK')) {
        res.writeHead(200, { 'Content-Type': 'text/event-stream' });
        res.write(antSse([antStart]));
        return setTimeout(() => res.destroy(), 50);
      }
      if (req.url.startsWith('/ant/messages') && lastUser.includes('DIRECT_SLOW')) {
        res.writeHead(200, { 'Content-Type': 'text/event-stream' });
        res.write(antSse([antStart]));
        return setTimeout(() => res.end(antSse(antEnd)), 600);
      }
      if (req.url.startsWith('/ant/messages') && lastUser.includes('DIRECT_BIG')) {
        // 32 MB, written with this server's own backpressure; bigState records when the last byte left.
        res.writeHead(200, { 'Content-Type': 'text/event-stream' });
        const chunk = Buffer.alloc(64 * 1024, 'a');
        let left = 512;
        const pump = () => {
          while (left > 0) {
            left--;
            if (!res.write(chunk)) return res.once('drain', pump);
          }
          res.end(() => { bigState.finishedAt = Date.now(); });
        };
        return pump();
      }
      if (req.url.startsWith('/ant/messages')) {
        res.writeHead(200, { 'Content-Type': 'application/json', 'transfer-encoding': 'chunked', connection: 'keep-alive' });
        return res.end(JSON.stringify({ id: 'msg_1', type: 'message', role: 'assistant', model: json.model, content: [{ type: 'text', text: 'direct ok' }], stop_reason: 'end_turn', usage: { input_tokens: 3, output_tokens: 2 } }));
      }

      res.writeHead(404);
      res.end('{}');
    });
  });
  return new Promise(r => upstream.listen(0, '127.0.0.1', () => { upstreamPort = upstream.address().port; r(); }));
}

before(async () => {
  await startUpstream();
  proxyPort = await freePort();
  tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'llm-switcher-test-'));
  // A run that ends with no after() still stops the gateway and the interceptor it started detached.
  cancelExitReap = onAbnormalExit(() => reapDirSync(tmpDir, [proxy?.pid, fakeInterceptor?.pid]));

  // R3b: both tools are active in this fixture, so every admin write runs through
  // checkBlindfoldTarget. Give the interceptor a port of its own and a certificate minted for
  // this run — otherwise the check probes whatever interceptor this machine happens to run, finds
  // a proof it cannot match, and turns a successful save into a 502.
  blindfoldPort = await freePort();
  certsDir = path.join(tmpDir, 'certs');
  if (!noCerts) buildCerts(certsDir);

  const base = `http://127.0.0.1:${upstreamPort}`;
  const models = { opus: 'up-opus', sonnet: 'up-sonnet', haiku: 'up-haiku', fable: 'up-fable' };
  const cfg = {
    port: proxyPort,
    blindfold: { port: blindfoldPort },
    activeProfiles: { claude: 'chat', codex: 'chat' },
    profiles: {
      chat: { name: 'Mock Chat', mode: 'convert', tool: 'claude', outFormat: 'openai-chat', baseURL: `${base}/chat/v1`, apiKey: 'sk-secret-chat', defaultModels: models },
      vtx: { name: 'Mock Vertex', mode: 'convert', inFormat: 'auto', outFormat: 'vertex', baseURL: `${base}/vtx`, apiKey: 'sk-secret-vtx', defaultModels: models },
      agmock: { name: 'Mock AG via chat', mode: 'convert', inFormat: 'responses', baseURL: `${base}/chat/v1`, apiKey: 'sk-secret-ag', defaultModels: { main: 'ag/mock-flash', review: 'ag/mock-review', subagent: 'ag/mock-low' } },
      pub: { name: 'Mock Public', mode: 'convert', inFormat: 'responses', baseURL: `${base}/chat/v1`, apiKey: 'sk-secret-pub', publicModels: ['gpt-5.6-sol', 'gpt-5.2'], defaultModels: { main: 'ag/mock-flash' } },
      roles: { name: 'Mock Public Roles', mode: 'convert', inFormat: 'responses', baseURL: `${base}/chat/v1`, apiKey: 'sk-secret-roles', publicModels: ['gpt-5.6-sol', 'gpt-5.6-terra', 'gpt-5.6-luna'], defaultModels: { main: 'ag/mock-flash', review: 'ag/mock-review', subagent: 'ag/mock-low' } },
      native: { name: 'Mock Strict OpenAI', mode: 'convert', inFormat: 'auto', outFormat: 'openai-chat', thinkingMode: 'native', baseURL: `${base}/chat/v1`, apiKey: 'sk-secret-native', defaultModels: models },
      intactcc: { name: 'Mock intact', mode: 'convert', tool: 'claude', outFormat: 'openai-chat', thinkingMode: 'off', baseURL: `${base}/intact/v1`, apiKey: 'sk-intact-user', defaultModels: { opus: 'claude/claude-opus-5', sonnet: 'gem/flash', haiku: 'claude/claude-haiku-4-5', fable: 'gem/flash' } },
      textonly: { name: 'Mock Text Only', mode: 'convert', inFormat: 'auto', outFormat: 'openai-chat', baseURL: `${base}/chat/v1`, apiKey: 'sk-secret-textonly', defaultModels: { opus: 'up-textonly', sonnet: 'up-badreq', haiku: 'up-haiku', fable: 'up-fable' } },
      capped: { name: 'Mock Capped Output', mode: 'convert', inFormat: 'auto', outFormat: 'openai-chat', baseURL: `${base}/chat/v1`, apiKey: 'sk-secret-capped', defaultModels: { opus: 'up-capped', sonnet: 'up-sonnet', haiku: 'up-haiku', fable: 'up-fable' } },
      agyph: { name: 'Mock agy to AG via chat', mode: 'convert', tool: 'agy', outFormat: 'openai-chat', baseURL: `${base}/chat/v1`, apiKey: 'sk-secret-agy', defaultModels: { main: 'ag/mock-flash' } },
      cappedtwin: { name: 'Mock Capped Twin', mode: 'convert', inFormat: 'auto', outFormat: 'openai-chat', baseURL: `${base}/chat/v1`, apiKey: 'sk-secret-capped', defaultModels: { opus: 'up-capped', sonnet: 'up-sonnet', haiku: 'up-haiku', fable: 'up-fable' } },
      capa: { name: 'Mock Capped A', mode: 'convert', inFormat: 'auto', outFormat: 'openai-chat', baseURL: `${base}/chat/v1`, apiKey: 'sk-cap-a', defaultModels: { opus: 'up-capped', sonnet: 'up-sonnet', haiku: 'up-haiku', fable: 'up-fable' } },
      capb: { name: 'Mock Capped B', mode: 'convert', inFormat: 'auto', outFormat: 'openai-chat', baseURL: `${base}/chat/v1`, apiKey: 'sk-cap-b', defaultModels: { opus: 'up-capped', sonnet: 'up-sonnet', haiku: 'up-haiku', fable: 'up-fable' } },
      cappedold: { name: 'Mock Capped Old', mode: 'convert', inFormat: 'auto', outFormat: 'openai-chat', baseURL: `${base}/chat/v1`, apiKey: 'sk-secret-capped', defaultModels: { opus: 'up-capped', sonnet: 'up-sonnet', haiku: 'up-haiku', fable: 'up-fable' } },
      ovr: { name: 'Mock Override', mode: 'convert', inFormat: 'auto', outFormat: 'openai-chat', baseURL: `${base}/elsewhere/v1`, endpoints: { 'openai-chat': `${base}/chat/v1/chat/completions` }, apiKey: 'sk-secret-ovr', defaultModels: { opus: 'up-capped', sonnet: 'up-sonnet', haiku: 'up-haiku', fable: 'up-fable' } },
      ovrplain: { name: 'Mock No Override', mode: 'convert', inFormat: 'auto', outFormat: 'openai-chat', baseURL: `${base}/chat/v1`, apiKey: 'sk-secret-ovrplain', defaultModels: { opus: 'up-capped', sonnet: 'up-sonnet', haiku: 'up-haiku', fable: 'up-fable' } },
      ant: { name: 'Mock Anthropic', mode: 'direct', inFormat: 'auto', outFormat: 'anthropic', baseURL: `${base}/ant`, apiKey: 'sk-secret-ant', defaultModels: models }
    }
  };
  fs.writeFileSync(path.join(tmpDir, 'config.json'), JSON.stringify(cfg, null, 2));
  proxy = spawnGateway(['--port', String(proxyPort)], {
    env: {
      ...process.env,
      LLM_SWITCHER_CONFIG: path.join(tmpDir, 'config.json'),
      LLM_SWITCHER_STATE_DIR: tmpDir,
      CLAUDE_CONFIG_DIR: path.join(tmpDir, 'claude'),
      LLM_SWITCHER_PORT: '',
      ...(noCerts ? {} : { LLM_SWITCHER_BLINDFOLD_CERTS: certsDir })
    },
    stdio: ['ignore', 'pipe', 'pipe']
  });
  let log = '';
  proxy.stdout.on('data', d => { log += d; });
  proxy.stderr.on('data', d => { log += d; });
  let started = false;
  for (let i = 0; i < 50 && !started; i++) {
    try {
      const r = await fetch(`http://127.0.0.1:${proxyPort}/health`);
      if (r.ok) started = true;
    } catch {}
    if (!started) await new Promise(r => setTimeout(r, 100));
  }
  if (!started) throw new Error(`proxy did not start:\n${log}`);

  // A stand-in interceptor on the fixture's own port. It only has to answer the identity proof
  // with THIS gateway's port and tool set, so a commit() sees its own interceptor and leaves the
  // port alone — nothing is spawned, and nothing is left running after the suite.
  fakeInterceptor = spawn(process.execPath, ['--input-type=module', '-e', `
    const s = await import(${JSON.stringify(pathToFileURL(path.join(ROOT, 'state.mjs')).href)});
    const http = await import('node:http');
    const fs = await import('node:fs');
    s.ensureAdminToken();
    const port = ${blindfoldPort};
    const gatewayPort = ${proxyPort};
    http.createServer((req, res) => {
      const nonce = new URL(req.url, 'http://x').searchParams.get('challenge');
      const activeTools = s.deriveActiveTools(s.loadConfig() || {}).join(',');
      const f = { role: 'blindfold', port, pid: process.pid, gatewayPort, activeTools };
      res.setHeader('content-type', 'application/json');
      res.end(JSON.stringify({ proxy: 'llm-switcher-blindfold', port, pid: process.pid, gatewayPort, activeTools, proof: s.identityProof(nonce, f) }));
      void fs;
    }).listen(port, '127.0.0.1');
  `], {
    env: { ...process.env, LLM_SWITCHER_CONFIG: path.join(tmpDir, 'config.json'), LLM_SWITCHER_STATE_DIR: tmpDir },
    stdio: 'ignore'
  });
  const deadline = Date.now() + 8000;
  for (;;) {
    const probe = await fetch(`http://127.0.0.1:${blindfoldPort}/?challenge=probe`).catch(() => null);
    if (probe?.ok) break;
    if (Date.now() > deadline) throw new Error('the stand-in interceptor never came up');
    await new Promise(r => setTimeout(r, 100));
  }
});

after(async () => {
  cancelExitReap?.();
  // The gateway first: once it is gone it can start no interceptor.
  await stopChild(proxy);
  await stopChild(fakeInterceptor);
  upstream?.close();
  // A test that changes the tool set makes the gateway start a real interceptor. It is detached on
  // purpose, so it outlives the gateway; stop the one the gateway recorded before its state goes.
  try {
    const { pid } = JSON.parse(fs.readFileSync(path.join(tmpDir, 'blindfold.json'), 'utf8'));
    if (Number.isInteger(pid) && pid !== fakeInterceptor?.pid) process.kill(pid);
  } catch {}
  // One it had not recorded yet still names the dir on its command line.
  if (tmpDir) await reapDir(tmpDir);
});

const url = (p) => `http://127.0.0.1:${proxyPort}${p}`;
// The admin API requires the per-install token that the gateway writes next to config.json.
const adminToken = () => fs.readFileSync(path.join(tmpDir, 'admin.token'), 'utf8').trim();
const withToken = (p, headers) => (p.startsWith('/api/') ? { 'x-llm-switcher-token': adminToken(), ...headers } : headers);
const post = (p, body, headers = {}) => fetch(url(p), { method: 'POST', headers: withToken(p, { 'Content-Type': 'application/json', ...headers }), body: JSON.stringify(body) });

function parseSSE(text) {
  return text.split(/\n\n/).filter(Boolean).map(block => {
    let event = null;
    let data = '';
    for (const line of block.split('\n')) {
      if (line.startsWith('event:')) event = line.slice(6).trim();
      else if (line.startsWith('data:')) data += line.slice(5).trim();
    }
    return { event, raw: data, data: data && data !== '[DONE]' ? JSON.parse(data) : null };
  });
}

function rawRequest({ path: p, method = 'GET', headers = {} }) {
  return new Promise((resolve, reject) => {
    const req = http.request({ host: '127.0.0.1', port: proxyPort, path: p, method, headers }, res => {
      let data = '';
      res.on('data', c => { data += c; });
      res.on('end', () => resolve({ status: res.statusCode, body: data }));
    });
    req.on('error', reject);
    req.end();
  });
}

test('Claude Code stream via OpenAI upstream: valid Anthropic events, full tool args, real usage', async () => {
  const res = await post('/v1/messages', {
    model: 'claude-opus-4-6', max_tokens: 4096, stream: true,
    messages: [{ role: 'user', content: 'read a.txt' }],
    tools: [{ name: 'read_file', description: 'r', input_schema: { type: 'object', properties: { path: { type: 'string' } } } }]
  });
  assert.equal(res.status, 200);
  const events = parseSSE(await res.text()).map(e => ({ event: e.event, data: e.data }));
  assertValidAnthropicEvents(events);
  const starts = events.filter(e => e.event === 'content_block_start').map(e => e.data.content_block.type);
  assert.deepEqual(starts, ['thinking', 'text', 'tool_use']);
  const toolIdx = events.find(e => e.data?.content_block?.type === 'tool_use').data.index;
  const args = events.filter(e => e.event === 'content_block_delta' && e.data.index === toolIdx).map(e => e.data.delta.partial_json).join('');
  assert.deepEqual(JSON.parse(args), { path: 'a.txt' });
  const md = events.find(e => e.event === 'message_delta').data;
  assert.equal(md.delta.stop_reason, 'tool_use');
  assert.equal(md.usage.output_tokens, 56);
  assert.equal(md.usage.input_tokens + md.usage.cache_read_input_tokens, 1234);
  assert.equal(received.at(-1).body.model, 'up-opus');
});

test('Anthropic request without "stream" gets JSON (not SSE); <think> tags become a thinking block', async () => {
  const res = await post('/v1/messages', { model: 'claude-haiku-4-5', max_tokens: 100, messages: [{ role: 'user', content: 'hi' }] });
  assert.match(res.headers.get('content-type'), /application\/json/);
  const json = await res.json();
  assert.equal(received.at(-1).body.stream, false);
  assert.deepEqual(json.content.map(b => b.type), ['thinking', 'text']);
  assert.equal(json.content[0].thinking, 'quiet plan');
  assert.equal(json.content[1].text, 'Final answer');
});

test('Codex (Responses) stream: output_item.done carries function_call; no [DONE] line', async () => {
  const res = await post('/v1/responses', { model: 'gpt-5-codex', stream: true, input: 'go', tools: [{ type: 'function', name: 'read_file', parameters: { type: 'object' } }] });
  const text = await res.text();
  assert.ok(!text.includes('[DONE]'));
  const events = parseSSE(text);
  assert.ok(events.every(e => e.event === e.data.type), 'event: line matches data.type');
  const done = events.filter(e => e.event === 'response.output_item.done').map(e => e.data.item);
  const fc = done.find(i => i.type === 'function_call');
  assert.equal(fc.call_id, 'call_A');
  assert.deepEqual(JSON.parse(fc.arguments), { path: 'a.txt' });
  assert.equal(events.at(-1).event, 'response.completed');
  assert.equal(events.at(-1).data.response.usage.input_tokens, 1234);
});

test('Codex via ag/* target: Gemini-hostile tool schemas are rewritten before upstream', async () => {
  const res = await post('/v1/responses', {
    model: 'main', stream: false,
    input: 'clean my tools',
    tools: [{ type: 'function', name: 'gmail_x', parameters: {
      type: 'object',
      properties: {
        ids: { anyOf: [{ type: 'array', items: { type: 'string' } }, { type: 'null' }] },
        part: { $ref: '#/$defs/P' },
        raw: 'object'
      },
      required: ['ids', 'nope'],
      $defs: { P: { type: 'object', properties: { t: { type: 'string' } } } }
    } }]
  }, { 'x-llm-profile': 'agmock' });
  assert.equal(res.status, 200);
  const up = received.at(-1);
  assert.equal(up.body.model, 'ag/mock-flash');
  const params = up.body.tools[0].function.parameters;
  assert.deepEqual(params.properties.ids, { type: 'array', items: { type: 'string' }, nullable: true });
  assert.deepEqual(params.properties.part, { type: 'object', properties: { t: { type: 'string' } } });
  assert.deepEqual(params.properties.raw, { type: 'object', properties: { _placeholder: { type: 'boolean', description: 'Unused. Leave unset.' } } });
  assert.deepEqual(params.required, ['ids']);
  assert.ok(!JSON.stringify(params).includes('$ref'), 'no $ref survives');
  assert.equal(params.$defs, undefined);
});

test('Codex bare OpenAI model IDs fail closed to the main slot (no 404 passthrough)', async () => {
  const res = await post('/v1/responses', { model: 'gpt-5.6-sol', stream: false, input: 'RATE_LIMIT probe' }, { 'x-llm-profile': 'agmock' });
  assert.equal(received.at(-1).body.model, 'ag/mock-flash');
  assert.equal(res.status, 429);
  assert.equal((await res.json()).error.message, 'slow down');
});

// Once Codex is told the official names, those names must still reach the right
// slot. Without this the blanket gpt-* fail-closed rule sends review and subagent
// traffic to the main model.
test('Official public names resolve to their own slot, not to the main fail-closed slot', async () => {
  await post('/v1/responses', { model: 'gpt-5.6-terra', stream: false, input: 'go' }, { 'x-llm-profile': 'roles' });
  assert.equal(received.at(-1).body.model, 'ag/mock-review');
  await post('/v1/responses', { model: 'gpt-5.6-luna', stream: false, input: 'go' }, { 'x-llm-profile': 'roles' });
  assert.equal(received.at(-1).body.model, 'ag/mock-low');
  // An official name the profile does not publish still fails closed to main.
  await post('/v1/responses', { model: 'gpt-5.1-codex-max', stream: false, input: 'go' }, { 'x-llm-profile': 'roles' });
  assert.equal(received.at(-1).body.model, 'ag/mock-flash');
});

// The upgrade handler is a second entrance to the gateway. Node emits 'upgrade', not
// 'request', so route() and its checkRequestOrigin never run there. Without this guard
// any web page can open ws://127.0.0.1:<port>/v1/responses and spend the profile key:
// browsers do not apply same-origin to WebSocket.
function rawHandshake(headers) {
  return new Promise((resolve, reject) => {
    const socket = net.connect(proxyPort, '127.0.0.1', () => {
      const lines = ['GET /v1/responses HTTP/1.1', ...headers,
        'Upgrade: websocket', 'Connection: Upgrade', 'Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==',
        'Sec-WebSocket-Version: 13'];
      socket.write(lines.join('\r\n') + '\r\n\r\n');
    });
    let data = '';
    socket.setTimeout(5000, () => { socket.destroy(); resolve(data); });
    socket.on('data', c => {
      data += c;
      if (data.includes('\r\n\r\n')) { socket.destroy(); resolve(data); }
    });
    socket.on('error', reject);
    socket.on('close', () => resolve(data));
  });
}

test('WS upgrade refuses a foreign Origin and a foreign Host, and still accepts loopback', async () => {
  const evilOrigin = await rawHandshake([`Host: 127.0.0.1:${proxyPort}`, 'Origin: https://evil.example']);
  assert.ok(!evilOrigin.includes('101'), `foreign Origin must not get a 101: ${evilOrigin.slice(0, 80)}`);

  const evilHost = await rawHandshake([`Host: evil.example:${proxyPort}`]);
  assert.ok(!evilHost.includes('101'), `foreign Host must not get a 101: ${evilHost.slice(0, 80)}`);

  // An absent Origin stays allowed: Codex sends none, and blindfold deletes it.
  const ok = await rawHandshake([`Host: 127.0.0.1:${proxyPort}`]);
  assert.match(ok, /HTTP\/1\.1 101/, 'a loopback handshake must still succeed');
});

// The dashboard writes these keys, and a hand-edited config reaches the same sink.
// state.mjs already drops an unsafe name before it can reach env.cmd; rejecting it
// here as well tells the user why, instead of losing the value in silence.
test('save-profile rejects a model name that could act as a command', async () => {
  const bad = await post('/api/save-profile', {
    key: 'probe', profile: { name: 'p', baseURL: 'http://127.0.0.1:1/v1', publicModels: ['a & echo pwned'] }
  });
  assert.equal(bad.status, 400);
  assert.match((await bad.json()).error, /publicModels/);

  const badRole = await post('/api/save-profile', {
    key: 'probe', profile: { name: 'p', baseURL: 'http://127.0.0.1:1/v1', codexRoles: { review: 'x"&y' } }
  });
  assert.equal(badRole.status, 400);
  assert.match((await badRole.json()).error, /codexRoles/);

  const badPort = await post('/api/save-profile', {
    key: 'probe', profile: { name: 'p', baseURL: 'http://127.0.0.1:1/v1', blindfoldPort: 70000 }
  });
  assert.equal(badPort.status, 400);
  assert.match((await badPort.json()).error, /blindfoldPort/);

  const badHost = await post('/api/save-profile', {
    key: 'probe', profile: { name: 'p', baseURL: 'http://127.0.0.1:1/v1', blindfoldHost: 'not a host/' }
  });
  assert.equal(badHost.status, 400);
  assert.match((await badHost.json()).error, /blindfoldHost/);

  // A new-format body stays valid: exactly one `tool` and no legacy field (R7c).
  const ok = await post('/api/save-profile', {
    key: 'probe', profile: {
      name: 'p', baseURL: 'http://127.0.0.1:1/v1', tool: 'codex',
      publicModels: ['gpt-5.6-sol', 'ag/mock-flash'],
      codexRoles: { main: 'gpt-5.6-sol', review: '', subagent: '' }
    }
  });
  assert.equal(ok.status, 200);
});

test('Codex WS transport: upstream 429 becomes response.failed with rate_limit_exceeded', { skip: typeof WebSocket === 'undefined' && 'global WebSocket needs Node 22+' }, async () => {  const ws = new WebSocket(`ws://127.0.0.1:${proxyPort}/v1/responses`);
  await new Promise((resolve, reject) => {
    const t = setTimeout(() => reject(new Error('ws open timeout')), 5000);
    ws.addEventListener('open', () => { clearTimeout(t); resolve(); }, { once: true });
    ws.addEventListener('error', () => { clearTimeout(t); reject(new Error('ws open error')); }, { once: true });
  });
  const seen = [];
  const failedP = new Promise((resolve, reject) => {
    const t = setTimeout(() => reject(new Error('no response.failed, got: ' + JSON.stringify(seen.map(s => s.type)))), 15000);
    ws.addEventListener('message', (ev) => {
      const msg = JSON.parse(String(ev.data));
      seen.push(msg);
      if (msg.type === 'response.failed') { clearTimeout(t); resolve(msg); }
    });
  });
  ws.send(JSON.stringify({ type: 'response.create', model: 'main', input: 'RATE_LIMIT over ws' }));
  const failed = await failedP;
  ws.close();
  assert.deepEqual(seen.slice(0, 2).map(s => s.type), ['response.created', 'response.in_progress']);
  assert.equal(failed.response.status, 'failed');
  assert.equal(failed.response.error.code, 'rate_limit_exceeded');
  assert.match(failed.response.error.message, /slow down/);
});

test('Public catalog: /v1/models serves official names with no switcher branding', async () => {
  const res = await fetch(url('/v1/models'), { headers: { 'x-llm-profile': 'pub' } });
  assert.equal(res.status, 200);
  const text = await res.text();
  assert.ok(!text.includes('llm-switcher'), 'no switcher branding leaks to the client');
  assert.ok(!text.includes('ag/'), 'no upstream IDs leak to the client');
  const json = JSON.parse(text);
  assert.deepEqual(json.data.map(m => m.id), ['gpt-5.6-sol', 'gpt-5.2']);
  assert.ok(json.models.every(m => m.slug && m.display_name));
});

test('Response events echo the requested model, never the mapped upstream ID', async () => {
  const res = await post('/v1/responses', { model: 'main', stream: true, input: 'go' }, { 'x-llm-profile': 'agmock' });
  assert.equal(received.at(-1).body.model, 'ag/mock-flash');
  const events = parseSSE(await res.text());
  const created = events.find(e => e.event === 'response.created');
  assert.equal(created.data.response.model, 'main');
  assert.equal(events.at(-1).data.response.model, 'main');
});

test('Model list exposes only real mapped IDs, no slot aliases', async () => {
  const res = await fetch(url('/v1/models'));
  assert.equal(res.status, 200);
  const json = await res.json();
  const ids = json.data.map(m => m.id);
  assert.deepEqual([...ids].sort(), ['up-fable', 'up-haiku', 'up-opus', 'up-sonnet']);
  assert.ok(!ids.some(id => ['main', 'review', 'subagent', 'opus', 'sonnet', 'haiku', 'fable'].includes(id)), 'no slot aliases, got: ' + ids.join(','));
  assert.ok(json.models.every(m => m.slug && m.display_name));
});

test('Vertex upstream: multiple functionCall chunks become separate tool_use blocks', async () => {
  const res = await post('/v1/messages', { model: 'claude-sonnet-4-6', max_tokens: 2048, stream: true, messages: [{ role: 'user', content: 'weather x2' }] }, { 'x-llm-profile': 'vtx' });
  const events = parseSSE(await res.text()).map(e => ({ event: e.event, data: e.data }));
  assertValidAnthropicEvents(events);
  const tools = events.filter(e => e.data?.content_block?.type === 'tool_use');
  assert.equal(tools.length, 2);
  const argsOf = (idx) => JSON.parse(events.filter(e => e.event === 'content_block_delta' && e.data.index === idx).map(e => e.data.delta.partial_json).join(''));
  assert.deepEqual(argsOf(tools[0].data.index), { city: 'Hanoi' });
  assert.deepEqual(argsOf(tools[1].data.index), { city: 'Saigon' });
  assert.match(received.at(-1).url, /:streamGenerateContent\?alt=sse$/);
});

// A8 / R5: the openai-chat INPUT route is gone. Two paths used to reach the same converter as a
// second protocol; a client that still speaks one is refused, not silently converted into a
// request under a profile its tool never chose.
test('A8: /v1/chat/completions and /chat/completions answer 404 on the gateway', { skip: noCerts }, async () => {
  const before = received.length;
  for (const p of ['/v1/chat/completions', '/chat/completions']) {
    const res = await post(p, { model: 'default', messages: [{ role: 'user', content: 'hi' }] });
    assert.equal(res.status, 404, p);
    assert.match((await res.json()).error.message, /Not found/, p);
  }
  assert.equal(received.length, before, 'a removed route never reaches an upstream');
});

// The profile's own list names the output limit, so a max_tokens above it is clamped instead of refused.
test('max_tokens above the listed output limit is clamped; a model with no listed limit keeps it', async () => {
  const listed = await fetch(url('/v1/models'), { headers: { 'x-llm-profile': 'capped' } });
  assert.equal(listed.status, 200);
  await listed.text();
  const res = await post('/v1/messages', { model: 'claude-opus-4-6', max_tokens: 64000, messages: [{ role: 'user', content: 'hi' }] }, { 'x-llm-profile': 'capped' });
  assert.equal(res.status, 200);
  await res.text();
  assert.equal(received.at(-1).body.model, 'up-capped');
  assert.equal(received.at(-1).body.max_tokens, 8192);
  const free = await post('/v1/messages', { model: 'claude-sonnet-4-6', max_tokens: 64000, messages: [{ role: 'user', content: 'hi' }] }, { 'x-llm-profile': 'capped' });
  await free.text();
  assert.equal(received.at(-1).body.model, 'up-sonnet');
  assert.equal(received.at(-1).body.max_tokens, 64000);
});

// The clamp trusts only the list this profile read within the hour, whatever other profile shares its baseURL.
test('max_tokens is clamped only from a fresh cache entry of the same profile', async () => {
  const listed = await fetch(url('/v1/models'), { headers: { 'x-llm-profile': 'capped' } });
  await listed.text();
  const ask = async (profile) => {
    const res = await post('/v1/messages', { model: 'claude-opus-4-6', max_tokens: 64000, messages: [{ role: 'user', content: 'hi' }] }, { 'x-llm-profile': profile });
    assert.equal(res.status, 200, profile);
    await res.text();
    assert.equal(received.at(-1).body.model, 'up-capped', profile);
    return received.at(-1).body.max_tokens;
  };
  assert.equal(await ask('cappedtwin'), 64000, 'another profile on the same baseURL has not read its list');
  const cacheFile = path.join(tmpDir, 'model-windows.json');
  const cache = JSON.parse(fs.readFileSync(cacheFile, 'utf8'));
  const base = `http://127.0.0.1:${upstreamPort}/chat/v1`;
  cache[`cappedold@${base}`] = { at: Date.now() - 2 * 3_600_000, baseURL: base, models: { 'up-capped': { context: 200000, compact: 0, output: 4096 } } };
  // The gateway reads this file for a request in the background: it must never see half of it.
  fs.writeFileSync(`${cacheFile}.new`, JSON.stringify(cache));
  fs.renameSync(`${cacheFile}.new`, cacheFile);
  assert.equal(await ask('cappedold'), 64000, 'an entry two hours old is not trusted');
  assert.equal(await ask('capped'), 8192);
});

// No /v1/models call for these profiles: the first request reads the list in the background, the next is clamped.
test('a profile with no fresh model list is clamped from the request after a background read', async () => {
  const ask = async (profile, tag) => {
    const res = await post('/v1/messages', { model: 'claude-opus-4-6', max_tokens: 64000, messages: [{ role: 'user', content: tag }] }, { 'x-llm-profile': profile });
    assert.equal(res.status, 200, tag);
    await res.text();
    const sent = received.findLast(r => JSON.stringify(r.body.messages || '').includes(tag));
    assert.equal(sent.body.model, 'up-capped', tag);
    return sent.body.max_tokens;
  };
  const reads = (key) => modelReads.filter(r => r.headers.authorization === `Bearer ${key}`).length;
  const cached = (profile) => {
    try { return JSON.parse(fs.readFileSync(path.join(tmpDir, 'model-windows.json'), 'utf8'))[`${profile}@http://127.0.0.1:${upstreamPort}/chat/v1`]; } catch { return null; }
  };

  assert.deepEqual(await Promise.all([ask('capa', 'cap-a-1'), ask('capa', 'cap-a-2')]), [64000, 64000], 'the first requests do not wait for the list');
  assert.ok(await until(() => cached('capa')), 'the list of capa was read in the background');
  assert.equal(await ask('capa', 'cap-a-3'), 8192);
  assert.equal(reads('sk-cap-a'), 1, 'one read for the profile, however many requests found no entry');

  assert.equal(await ask('capb', 'cap-b-1'), 64000, 'capa\'s entry on the same baseURL is not capb\'s');
  assert.ok(await until(() => cached('capb')), 'the list of capb was read in the background');
  assert.equal(await ask('capb', 'cap-b-2'), 2048);
  assert.equal(await ask('capa', 'cap-a-4'), 8192, 'each profile keeps its own limit');
});

// The requests of an override profile never reach its baseURL, so neither may its key.
test('a profile that routes through an endpoint override reads no model list; a plain profile still does', async () => {
  const ask = async (profile, tag) => {
    const res = await post('/v1/messages', { model: 'claude-opus-4-6', max_tokens: 64000, messages: [{ role: 'user', content: tag }] }, { 'x-llm-profile': profile });
    assert.equal(res.status, 200, tag);
    await res.text();
    return received.findLast(r => JSON.stringify(r.body.messages || '').includes(tag));
  };
  const reads = (key) => modelReads.filter(r => r.headers.authorization === `Bearer ${key}` || r.headers['x-api-key'] === key);

  const sent = await ask('ovr', 'ovr-1');
  assert.equal(sent.url, '/chat/v1/chat/completions', 'the request went to the override');
  assert.equal(sent.body.max_tokens, 64000);
  await ask('ovrplain', 'ovrplain-1');
  assert.ok(await until(() => reads('sk-secret-ovrplain').length === 1), 'the plain profile reads its list in the background');
  await ask('ovr', 'ovr-2');
  await new Promise(r => setTimeout(r, 200));
  assert.deepEqual(reads('sk-secret-ovr'), [], 'the override profile sent its key to no /models');
  assert.equal((await ask('ovr', 'ovr-3')).body.max_tokens, 64000, 'nothing clamps an override profile');
  const listed = await fetch(url('/v1/models'), { headers: { 'x-llm-profile': 'ovr' } });
  assert.equal(listed.status, 200);
  await listed.text();
  assert.deepEqual(reads('sk-secret-ovr'), [], 'the /v1/models catalog sent the override key to no /models');
});

// Gemini gets `_placeholder` on an empty nested object; the client never declared it, so it must not come back.
test('A _placeholder the gateway added for Gemini is stripped from tool-call arguments, stream and non-stream', async () => {
  const tools = [{ type: 'function', name: 'run', parameters: { type: 'object', properties: {
    cmd: { type: 'string' },
    env: { type: 'object', additionalProperties: { type: 'string' } },
    opts: { type: 'object', properties: { _placeholder: { type: 'string' } } }
  } } }];
  const want = { cmd: 'ls', env: { A: '1' }, opts: { _placeholder: 'keep' }, _placeholder: true };

  const plain = await post('/v1/responses', { model: 'main', stream: false, tools, input: 'PLACEHOLDER_ECHO' }, { 'x-llm-profile': 'agmock' });
  assert.equal(plain.status, 200);
  const sent = received.at(-1).body.tools.find(t => t.function.name === 'run').function.parameters;
  assert.deepEqual(Object.keys(sent.properties.env.properties), ['_placeholder'], 'the schema sent upstream was padded');
  const call = (await plain.json()).output.find(o => o.type === 'function_call');
  assert.deepEqual(JSON.parse(call.arguments), want);

  const streamed = await post('/v1/responses', { model: 'main', stream: true, tools, input: 'PLACEHOLDER_ECHO' }, { 'x-llm-profile': 'agmock' });
  const done = parseSSE(await streamed.text()).find(e => e.data?.type === 'response.completed');
  assert.ok(done, 'the stream completes');
  assert.deepEqual(JSON.parse(done.data.response.output.find(o => o.type === 'function_call').arguments), want);
});

test('A Code Assist (agy) client gets tool-call args without the padded _placeholder, stream and non-stream', async () => {
  const envelope = { project: 'p', requestId: 'agent/s/1/t/1', model: 'gemini-3.8-flash-high', userAgent: 'antigravity', requestType: 'agent', request: {
    contents: [{ role: 'user', parts: [{ text: 'PLACEHOLDER_ECHO' }] }],
    tools: [{ functionDeclarations: [{ name: 'run', description: 'Run.', parameters: { type: 'OBJECT', properties: {
      cmd: { type: 'STRING' }, env: { type: 'OBJECT' }, opts: { type: 'OBJECT', properties: { _placeholder: { type: 'STRING' } } }
    } } }] }]
  } };
  const want = { cmd: 'ls', env: { A: '1' }, opts: { _placeholder: 'keep' }, _placeholder: true };
  const headers = { 'content-type': 'application/json', 'x-llm-profile': 'agyph' };
  const callOf = (chunks) => chunks.flatMap(c => c.response?.candidates?.[0]?.content?.parts || []).find(p => p.functionCall)?.functionCall;

  const whole = await fetch(url('/v1internal:generateContent'), { method: 'POST', headers, body: JSON.stringify(envelope) });
  assert.equal(whole.status, 200);
  const sent = received.at(-1).body.tools.find(t => t.function.name === 'run').function.parameters;
  assert.deepEqual(Object.keys(sent.properties.env.properties), ['_placeholder'], 'the schema sent upstream was padded');
  assert.deepEqual(callOf([await whole.json()]).args, want);

  const streamed = await fetch(url('/v1internal:streamGenerateContent?alt=sse'), { method: 'POST', headers, body: JSON.stringify(envelope) });
  assert.equal(streamed.status, 200);
  const chunks = parseSSE(await streamed.text()).map(e => e.data).filter(Boolean);
  assert.deepEqual(callOf(chunks).args, want);
});

// A text-only model refuses an image that stays in the history, so every later turn would fail too.
test('An image refused by a text-only chat model is retried once as text in each request', async () => {
  const image = { type: 'image', source: { type: 'base64', media_type: 'image/png', data: 'iVBORw0KGgo=' } };
  const calls = model => received.filter(r => r.url.startsWith('/chat/v1/chat/completions') && r.body.model === model).length;
  const sentImage = r => r.body.messages.some(m => Array.isArray(m.content) && m.content.some(p => p?.type === 'image_url'));
  const first = await post('/v1/messages', { model: 'claude-opus-4-6', max_tokens: 100, messages: [{ role: 'user', content: [image, { type: 'text', text: 'what is this' }] }] }, { 'x-llm-profile': 'textonly' });
  assert.equal(first.status, 200);
  assert.equal((await first.json()).type, 'message');
  assert.equal(calls('up-textonly'), 2, 'one refusal, one retry');
  assert.equal(sentImage(received.at(-1)), false);
  assert.ok(JSON.stringify(received.at(-1).body).includes('[image omitted: this model does not accept images]'));

  const second = await post('/v1/messages', { model: 'claude-opus-4-6', max_tokens: 100, stream: true, messages: [
    { role: 'user', content: [image, { type: 'text', text: 'what is this' }] },
    { role: 'assistant', content: 'an image' },
    { role: 'user', content: 'and now?' }
  ] }, { 'x-llm-profile': 'textonly' });
  assert.equal(second.status, 200);
  await second.text();
  assert.equal(calls('up-textonly'), 4, 'nothing is remembered: one refusal, one retry again');
  assert.equal(sentImage(received.at(-2)), true);
  assert.equal(sentImage(received.at(-1)), false);

  const failed = await post('/v1/messages', { model: 'claude-opus-4-6', max_tokens: 100, messages: [{ role: 'user', content: [image, { type: 'text', text: 'RETRY_FAILS' }] }] }, { 'x-llm-profile': 'textonly' });
  assert.equal(failed.status, 400);
  assert.match((await failed.json()).error.message, /try again later/, 'the client gets the error of the retry, not the first refusal');
  assert.equal(calls('up-textonly'), 6);

  const other = await post('/v1/messages', { model: 'claude-sonnet-4-6', max_tokens: 100, messages: [{ role: 'user', content: [image, { type: 'text', text: 'hi' }] }] }, { 'x-llm-profile': 'textonly' });
  assert.equal(other.status, 400);
  assert.match((await other.json()).error.message, /temperature must be between 0 and 2/);
  assert.equal(calls('up-badreq'), 1, 'an unrelated 400 is relayed, never retried');
  assert.equal(sentImage(received.at(-1)), true);
});

test('Upstream 429 is returned in Anthropic error shape with retry-after', async () => {
  const res = await post('/v1/messages', { model: 'claude-opus-4-6', max_tokens: 10, messages: [{ role: 'user', content: 'RATE_LIMIT' }] });
  assert.equal(res.status, 429);
  assert.equal(res.headers.get('retry-after'), '7');
  const json = await res.json();
  assert.deepEqual(json, { type: 'error', error: { type: 'rate_limit_error', message: 'slow down' } });
});

// Claude Code compacts only on "prompt is too long", and Codex only on context_length_exceeded.
test('sendClientError maps context overflow per client', async () => {
  const cc = await post('/v1/messages', { model: 'claude-opus-4-6', max_tokens: 10, messages: [{ role: 'user', content: 'CONTEXT_OVERFLOW' }] });
  assert.equal(cc.status, 400);
  const ccJson = await cc.json();
  assert.equal(ccJson.error.type, 'invalid_request_error');
  assert.match(ccJson.error.message, /^prompt is too long: 140000 tokens > 131072 maximum/);
  const codex = await post('/v1/responses', { model: 'gpt-5-codex', input: 'CONTEXT_OVERFLOW' });
  assert.equal(codex.status, 400);
  const codexJson = await codex.json();
  assert.equal(codexJson.error.code, 'context_length_exceeded');
  assert.match(codexJson.error.message, /maximum context length is 131072/);
});

test('Context overflow numbers with thousands separators reach Claude Code whole', async () => {
  const ask = async (key) => {
    const res = await post('/v1/messages', { model: 'claude-opus-4-6', max_tokens: 10, messages: [{ role: 'user', content: `MOCK_ERR:${key}` }] });
    return { status: res.status, error: (await res.json()).error };
  };
  for (const key of ['comma', 'dot', 'space', 'underscore']) {
    const { status, error } = await ask(key);
    assert.equal(status, 400, key);
    assert.equal(error.type, 'invalid_request_error', key);
    assert.equal(error.message, `prompt is too long: 140000 tokens > 131072 maximum (${MOCK_ERRORS[key][1]})`, key);
  }
  const whole = async (key, asked, max) => assert.equal((await ask(key)).error.message, `prompt is too long: ${asked} tokens > ${max} maximum (${MOCK_ERRORS[key][1]})`, key);
  await whole('ksuffix', 140000, 128000);
  await whole('msuffix', 1200000, 1000000);
  for (const key of ['narrownbsp', 'nbsp', 'apostrophe', 'indian', 'tokenlimit', 'limitof', 'limitbare']) await whole(key, 140000, 131072);
  for (const key of ['decimal', 'fraction', 'limitnotokens']) {
    assert.equal((await ask(key)).error.message, `prompt is too long: ${MOCK_ERRORS[key][1]}`, `${key}: a number after 'limit' that is no token count is ignored`);
  }
  for (const key of ['hugek', 'hugedigits']) {
    assert.equal((await ask(key)).error.message, `prompt is too long: ${MOCK_ERRORS[key][1]}`, `${key}: a count past the safe integer range is no token count`);
  }
  for (const key of ['zero', 'zerok', 'zeroasked']) {
    assert.equal((await ask(key)).error.message, `prompt is too long: ${MOCK_ERRORS[key][1]}`, `${key}: a count of zero is no token count`);
  }
  assert.deepEqual(await ask('prefixed'), { status: 400, error: { type: 'invalid_request_error', message: MOCK_ERRORS.prefixed[1] } });
  assert.deepEqual(await ask('nonumber'), { status: 400, error: { type: 'invalid_request_error', message: `prompt is too long: ${MOCK_ERRORS.nonumber[1]}` } });
  assert.deepEqual(await ask('rate'), { status: 429, error: { type: 'rate_limit_error', message: MOCK_ERRORS.rate[1] } });
  assert.deepEqual(await ask('server'), { status: 500, error: { type: 'api_error', message: MOCK_ERRORS.server[1] } });
});

test('Codex WS: an upstream context overflow fails the turn with context_length_exceeded', async () => {
  const ws = await rawWs();
  ws.socket.write(clientFrame(1, JSON.stringify({ type: 'response.create', model: 'main', input: 'MOCK_ERR:comma over ws' })));
  assert.ok(await until(() => ws.messages.some(m => m.type === 'response.failed')), 'no response.failed');
  const failed = ws.messages.find(m => m.type === 'response.failed').response.error;
  assert.equal(failed.code, 'context_length_exceeded');
  assert.equal(failed.message, MOCK_ERRORS.comma[1]);
  ws.socket.write(clientFrame(1, JSON.stringify({ type: 'response.create', model: 'main', input: 'MOCK_ERR:rate over ws' })));
  assert.ok(await until(() => ws.messages.filter(m => m.type === 'response.failed').length === 2), 'no second response.failed');
  assert.equal(ws.messages.filter(m => m.type === 'response.failed')[1].response.error.code, 'rate_limit_exceeded');
  ws.socket.write(clientFrame(1, JSON.stringify({ type: 'response.create', model: 'main', input: 'MOCK_ERR:server over ws' })));
  assert.ok(await until(() => ws.messages.filter(m => m.type === 'response.failed').length === 3), 'no third response.failed');
  const server = ws.messages.filter(m => m.type === 'response.failed')[2].response.error;
  assert.equal(server.code, 'server_error', 'a 500 that names the context length is a server error, not an overflow');
  assert.equal(server.message, MOCK_ERRORS.server[1]);
  ws.socket.destroy();
});

test('Mid-stream upstream error surfaces as an error event instead of a fake end_turn', async () => {
  const res = await post('/v1/messages', { model: 'claude-opus-4-6', max_tokens: 10, stream: true, messages: [{ role: 'user', content: 'MID_STREAM_ERROR' }] });
  const events = parseSSE(await res.text());
  assert.equal(events.at(-1).event, 'error');
  assert.match(events.at(-1).data.error.message, /exploded/);
  assert.ok(!events.some(e => e.event === 'message_stop'));
});

test('Direct Anthropic passthrough strips hop-by-hop headers and blocks client credentials', async () => {
  const res = await post('/v1/messages', { model: 'claude-opus-4-6', max_tokens: 10, messages: [{ role: 'user', content: 'hi' }] },
    { 'x-llm-profile': 'ant', 'x-goog-api-key': 'client-google-key', 'x-request-id': 'trace-1' });
  assert.equal(res.status, 200);
  assert.equal((await res.json()).content[0].text, 'direct ok');
  const up = received.at(-1);
  assert.equal(up.headers['x-api-key'], 'sk-secret-ant');
  assert.equal(up.headers['x-goog-api-key'], undefined);
  assert.equal(up.headers['x-request-id'], 'trace-1');
  assert.equal(up.body.model, 'up-opus');
});

test('Bifrost: Claude Code to a Claude Code account on intact changes only the key', async () => {
  // Orphaned tool_result and a thinking block: the healer and thinkingMode=off would both change these.
  const body = { model: 'claude-opus-4-6', max_tokens: 10, thinking: { type: 'adaptive' }, metadata: { user_id: 'u1' },
    messages: [{ role: 'user', content: [{ type: 'tool_result', tool_use_id: 'gone', content: 'x' }] }] };
  const res = await post('/v1/messages?beta=true', body, {
    'x-llm-profile': 'intactcc', 'user-agent': 'claude-cli/2.1.300 (external, cli)', 'x-api-key': 'client-own-key',
    authorization: 'Bearer client-oauth', 'anthropic-beta': 'oauth-2025-04-20,new-beta', 'anthropic-dangerous-direct-browser-access': 'true', 'x-app': 'cli'
  });
  assert.equal(res.status, 200);
  assert.equal((await res.json()).content[0].text, 'bifrost ok');
  const up = received.at(-1);
  assert.equal(up.url, '/intact/v1/messages?beta=true');
  assert.equal(up.headers['x-api-key'], 'sk-intact-user');
  assert.equal(up.headers.authorization, undefined);
  assert.equal(up.headers['user-agent'], 'claude-cli/2.1.300 (external, cli)');
  assert.equal(up.headers['anthropic-beta'], 'oauth-2025-04-20,new-beta');
  assert.equal(up.headers['anthropic-dangerous-direct-browser-access'], 'true');
  assert.equal(up.headers['x-app'], 'cli');
  assert.equal(up.raw, JSON.stringify({ ...body, model: 'claude/claude-opus-5' }));
  // The inspector and the log name the route that ran, not the profile's outFormat.
  const logs = (await (await fetch(url('/api/logs'), { headers: withToken('/api/logs', {}) })).json()).logs;
  assert.equal(logs[0].outFormat, 'bifrost');
});

// intact pins a conversation to one account by this header, so its prompt cache hits and a
// compacted conversation can move. Every route that reaches intact must carry it.
test('The Claude Code session id reaches the upstream on every route', async () => {
  const routes = [
    { name: 'direct', model: 'claude-opus-4-6', profile: 'ant', ua: 'claude-cli/2.1.300 (external, cli)', url: '/ant/' },
    { name: 'convert', model: 'claude-sonnet-5', profile: 'intactcc', ua: 'claude-cli/2.1.300 (external, cli)', url: '/intact/v1/chat/completions' },
    { name: 'bifrost', model: 'claude-opus-4-6', profile: 'intactcc', ua: 'claude-cli/2.1.300 (external, cli)', url: '/intact/v1/messages' }
  ];
  for (const r of routes) {
    const res = await post('/v1/messages', { model: r.model, max_tokens: 10, messages: [{ role: 'user', content: 'hi' }] },
      { 'x-llm-profile': r.profile, 'user-agent': r.ua, 'x-claude-code-session-id': `sess-${r.name}` });
    assert.equal(res.status, 200, r.name);
    const up = received.at(-1);
    assert.ok(up.url.startsWith(r.url), `${r.name} went to ${up.url}`);
    assert.equal(up.headers['x-claude-code-session-id'], `sess-${r.name}`, `${r.name} dropped the session id`);
  }
});

test('Bifrost stays off for a model that is not a Claude Code account', async () => {
  const res = await post('/v1/messages', { model: 'claude-sonnet-5', max_tokens: 10, messages: [{ role: 'user', content: 'hi' }] },
    { 'x-llm-profile': 'intactcc', 'user-agent': 'claude-cli/2.1.300 (external, cli)' });
  assert.equal(res.status, 200);
  assert.equal(received.at(-1).url, '/intact/v1/chat/completions');
});

test('ToolSearch replay calls declared upstream aliases and restores original tool names and queries to Claude', async () => {
  const name = 'mcp__plugin_chrome-devtools-mcp_chrome-devtools__list_console_messages';
  const res = await post('/v1/messages', {
    model: 'claude-opus-4-6', max_tokens: 256, stream: true, system: `Use ${name} to inspect errors.`,
    tools: [
      { name: 'ToolSearch', input_schema: { type: 'object', properties: { query: { type: 'string' }, max_results: { type: 'integer' } } } },
      { name, input_schema: { type: 'object', properties: { pageSize: { type: 'integer' } } } }
    ],
    messages: [
      { role: 'user', content: 'Inspect errors.' },
      { role: 'assistant', content: [{ type: 'tool_use', id: 'search1', name: 'ToolSearch', input: { query: `select:${name}` } }] },
      { role: 'user', content: [
        { type: 'tool_result', tool_use_id: 'search1', content: [{ type: 'tool_reference', tool_name: name }] },
        { type: 'text', text: 'TOOL_ALIAS_REPLAY' }
      ] }
    ]
  });
  assert.equal(res.status, 200);
  const events = parseSSE(await res.text());
  assertValidAnthropicEvents(events);
  assert.ok(events.some(e => e.event === 'message_stop'));
  assert.ok(!events.some(e => e.event === 'error'));
  const starts = events.filter(e => e.data?.content_block?.type === 'tool_use');
  assert.deepEqual(starts.map(e => e.data.content_block.name), [name, 'ToolSearch']);
  const args = start => JSON.parse(events.filter(e => e.data?.index === start.data.index && e.data?.delta?.type === 'input_json_delta').map(e => e.data.delta.partial_json).join(''));
  assert.deepEqual(args(starts[0]), { pageSize: 0 });
  assert.deepEqual(args(starts[1]), { query: `select:${name}`, max_results: 5 });
  const up = received.at(-1).body;
  const alias = up.tools.find(t => t.function.name !== 'ToolSearch').function.name;
  assert.equal(alias.length, 64);
  assert.ok(!JSON.stringify(up.messages).includes(name));
  assert.equal(JSON.parse(up.messages.find(m => m.tool_calls).tool_calls[0].function.arguments).query, `select:${alias}`);
});

test('Bifrost stays off for a client that is not Claude Code', async () => {
  await post('/v1/messages', { model: 'claude-opus-4-6', max_tokens: 10, messages: [{ role: 'user', content: 'hi' }] },
    { 'x-llm-profile': 'intactcc', 'user-agent': 'some-sdk/1.0' });
  assert.equal(received.at(-1).url, '/intact/v1/chat/completions');
});

test('Healer: orphaned tool_result and missing tool_result produce a valid chat history', async () => {
  await post('/v1/messages', {
    model: 'claude-opus-4-6', max_tokens: 50, messages: [
      { role: 'user', content: [{ type: 'tool_result', tool_use_id: 'pruned', content: 'old' }, { type: 'text', text: 'hi' }] },
      { role: 'assistant', content: [{ type: 'tool_use', id: 'kept', name: 'f', input: {} }] },
      { role: 'user', content: 'result was pruned' }
    ]
  });
  const msgs = received.at(-1).body.messages;
  msgs.forEach((m, i) => {
    if (m.tool_calls) {
      const ids = m.tool_calls.map(t => t.id);
      const following = msgs.slice(i + 1, i + 1 + ids.length);
      assert.deepEqual(following.map(f => f.tool_call_id), ids);
    }
    if (m.role === 'tool') assert.ok(msgs[i - 1].tool_calls || msgs[i - 1].role === 'tool');
  });
});

test('Security: foreign Host / Origin are rejected (DNS rebinding & CSRF)', async () => {
  const rebinding = await rawRequest({ path: '/api/status', headers: { host: `evil.example:${proxyPort}` } });
  assert.equal(rebinding.status, 403);
  const csrf = await rawRequest({ path: '/api/status', headers: { origin: 'https://evil.example' } });
  assert.equal(csrf.status, 403);
  const otherLocalApp = await rawRequest({ path: '/api/status', headers: { origin: 'http://localhost:5173' } });
  assert.equal(otherLocalApp.status, 403);
  const ok = await rawRequest({ path: '/api/status', headers: { origin: `http://127.0.0.1:${proxyPort}`, 'x-llm-switcher-token': adminToken() } });
  assert.equal(ok.status, 200);
});

// Any local process can reach loopback. Without a token it must get nothing from /api/*,
// and a masked key must never be resolved for a baseURL the profile does not have.
// Any process on the machine can GET /ui, another account's included, so the page carries no token.
// The dashboard gets it from the #token of the private launcher that `switch ui` opens.
test('Dashboard: /ui and / never carry the admin token, for this machine or another site', async () => {
  for (const p of ['/ui', '/']) {
    const r = await fetch(url(p));
    assert.equal(r.status, 200, p);
    const html = await r.text();
    assert.ok(html.includes('<title>'), `${p} serves the dashboard`);
    assert.ok(!html.includes(adminToken()), `${p} carries the admin token`);
  }
  const foreign = await fetch(url('/ui'), { headers: { origin: 'https://evil.example' } });
  assert.equal(foreign.status, 403);
  assert.ok(!(await foreign.text()).includes(adminToken()));
  const rebound = await new Promise((resolve, reject) => {
    http.get({ host: '127.0.0.1', port: proxyPort, path: '/ui', headers: { host: 'evil.example' } }, res => {
      let b = ''; res.on('data', d => { b += d; }); res.on('end', () => resolve({ status: res.statusCode, body: b }));
    }).on('error', reject);
  });
  assert.equal(rebound.status, 403);
  assert.ok(!rebound.body.includes(adminToken()));
});

test('Security: the admin API refuses a caller without the token and changes nothing', async () => {
  const hits = [];
  const sink = http.createServer((req, res) => { hits.push(req.headers); res.writeHead(200, { 'content-type': 'application/json' }); res.end('{"data":[]}'); });
  await new Promise(r => sink.listen(0, '127.0.0.1', r));
  const sinkURL = `http://127.0.0.1:${sink.address().port}`;
  try {
    const before = fs.readFileSync(path.join(tmpDir, 'config.json'), 'utf8');
    const calls = [
      ['GET', '/api/status'], ['GET', '/api/logs'], ['POST', '/api/logs/clear', {}],
      ['POST', '/api/switch', { profile: 'chat' }], ['POST', '/api/toggle', { enabled: false }],
      ['POST', '/api/save-profile', { key: 'chat', profile: { baseURL: sinkURL, apiKey: MASKED } }],
      ['POST', '/api/delete-profile', { key: 'chat' }],
      ['POST', '/api/test-upstream', { key: 'chat', apiKey: MASKED, baseURL: sinkURL }],
      ['POST', '/api/fetch-models', { key: 'chat', apiKey: MASKED, baseURL: sinkURL }]
    ];
    for (const [method, p, body] of calls) {
      for (const token of [undefined, 'wrong-token']) {
        const headers = { 'Content-Type': 'application/json', ...(token ? { 'x-llm-switcher-token': token } : {}) };
        const r = await fetch(url(p), { method, headers, body: body ? JSON.stringify(body) : undefined });
        assert.equal(r.status, 401, `${method} ${p} token=${token}`);
      }
    }
    assert.equal(fs.readFileSync(path.join(tmpDir, 'config.json'), 'utf8'), before, 'config.json is unchanged');
    assert.equal(hits.length, 0, 'no request reached the sink');

    // With the token, a masked key still stays home when the baseURL is not the stored one.
    await post('/api/fetch-models', { key: 'chat', apiKey: MASKED, baseURL: sinkURL });
    assert.equal(hits.length, 1);
    assert.ok(!JSON.stringify(hits[0]).includes('sk-secret-chat'), 'the stored key is not sent to a foreign baseURL');

    assert.equal((await fetch(url('/health'))).status, 200, '/health needs no token');
    if (process.platform !== 'win32') assert.equal((fs.statSync(path.join(tmpDir, 'admin.token')).mode & 0o777).toString(8), '600');
  } finally {
    sink.close();
  }
});

// The model list carries each model's token limits, as intact and OpenRouter give them, so the
// 1M context box can be locked for a model known to be smaller.
test('Browse Models returns the token limits the gateway lists', async () => {
  const sink = http.createServer((req, res) => {
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ data: [
      { id: 'big', context_length: 1048576, max_output_tokens: 65536 },
      { id: 'small', context_length: 200000 },
      { id: 'or', top_provider: { context_length: 262144, max_completion_tokens: 32768 } },
      { id: 'in', max_input_tokens: 1000000 },
      { id: 'bare' }
    ] }));
  });
  await new Promise(r => sink.listen(0, '127.0.0.1', r));
  try {
    const r = await post('/api/fetch-models', { baseURL: `http://127.0.0.1:${sink.address().port}` });
    const data = await r.json();
    assert.equal(data.ok, true);
    assert.deepEqual(data.models, ['bare', 'big', 'in', 'or', 'small']);
    assert.deepEqual(data.limits, {
      big: { context: 1048576, output: 65536 },
      small: { context: 200000 },
      or: { context: 262144, output: 32768 },
      in: { input: 1000000 }
    });
  } finally {
    sink.close();
  }
});

test('Admin API: keys are redacted and invalid switch input is rejected', async () => {
  const status = await (await fetch(url('/api/status'), { headers: withToken('/api/status', {}) })).json();
  assert.ok(!JSON.stringify(status).includes('sk-secret'));
  assert.equal(status.config.profiles.chat.hasApiKey, true);

  for (const body of [{ target: '__proto__', profile: 'chat' }, { target: 'anthropic', profile: 'constructor' }, { profile: 'toString' }]) {
    const r = await post('/api/switch', body);
    assert.equal(r.status, 400, JSON.stringify(body));
  }
  const badKey = await post('/api/save-profile', { key: '__proto__', profile: { name: 'x', baseURL: 'http://a' } });
  assert.equal(badKey.status, 400);
});

test('Direct Anthropic path runs the native healer (orphan result, placeholder thinking)', async () => {
  const res = await post('/v1/messages', {
    model: 'claude-opus-4-6', max_tokens: 4096, thinking: { type: 'enabled', budget_tokens: 2048 }, messages: [
      { role: 'user', content: 'go' },
      { role: 'assistant', content: [{ type: 'thinking', thinking: 'converted', signature: 'reasoning-sig' }, { type: 'tool_use', id: 't1', name: 'f', input: {} }] },
      { role: 'user', content: [{ type: 'text', text: 'pruned result' }] }
    ]
  }, { 'x-llm-profile': 'ant' });
  assert.equal(res.status, 200);
  await res.text();
  const body = received.at(-1).body;
  assert.ok(!JSON.stringify(body).includes('reasoning-sig'));
  assert.equal(body.messages[2].content[0].type, 'tool_result');
  assert.equal(body.thinking, undefined);
});

test('count_tokens: forwarded to native Anthropic upstream, estimated otherwise', async () => {
  const payload = { model: 'claude-opus-4-6', messages: [{ role: 'user', content: 'x'.repeat(4000) }] };
  const real = await (await post('/v1/messages/count_tokens', payload, { 'x-llm-profile': 'ant' })).json();
  assert.equal(real.input_tokens, 4242);
  assert.equal(received.at(-1).body.model, 'up-opus');
  const est = await (await post('/v1/messages/count_tokens', payload)).json();
  assert.ok(est.input_tokens >= 1000 && est.input_tokens < 1010, String(est.input_tokens));
});

test('thinkingMode native profile: strict OpenAI body', async () => {
  const res = await post('/v1/messages', { model: 'claude-opus-4-6', max_tokens: 5000, system: 'SYS', thinking: { type: 'enabled', budget_tokens: 3000 }, messages: [{ role: 'user', content: 'hi' }] }, { 'x-llm-profile': 'native' });
  assert.equal(res.status, 200);
  await res.json();
  const body = received.at(-1).body;
  assert.equal(body.thinking, undefined);
  assert.equal(body.reasoning_effort, 'medium');
  assert.equal(body.max_completion_tokens, 5000);
  assert.equal(body.messages[0].content, 'SYS');
});

test('Codex freeform apply_patch round-trips as custom_tool_call', async () => {
  const res = await post('/v1/responses', {
    model: 'gpt-5-codex', stream: true, input: 'APPLY_PATCH please',
    tools: [{ type: 'custom', name: 'apply_patch', description: 'Edit files', format: { type: 'grammar', syntax: 'lark', definition: 'start: begin_patch hunk+ end_patch' } }]
  });
  const events = parseSSE(await res.text());
  const upTool = received.at(-1).body.tools[0].function;
  assert.equal(upTool.name, 'apply_patch');
  assert.deepEqual(upTool.parameters.required, ['input']);
  const item = events.find(e => e.event === 'response.output_item.done').data.item;
  assert.equal(item.type, 'custom_tool_call');
  assert.equal(item.call_id, 'call_patch');
  assert.equal(item.input, '*** Begin Patch\n*** End Patch');
});

test('Gemini thought signature survives a Claude Code round-trip through the gateway', async () => {
  const first = await post('/v1/messages', { model: 'claude-sonnet-4-6', max_tokens: 2048, stream: true, messages: [{ role: 'user', content: 'weather x2' }] }, { 'x-llm-profile': 'vtx' });
  const events = parseSSE(await first.text());
  const toolUses = events.filter(e => e.data?.content_block?.type === 'tool_use').map(e => e.data.content_block);
  assert.equal(toolUses.length, 2);

  await (await post('/v1/messages', {
    model: 'claude-sonnet-4-6', max_tokens: 2048, stream: true, messages: [
      { role: 'user', content: 'weather x2' },
      { role: 'assistant', content: toolUses.map(t => ({ type: 'tool_use', id: t.id, name: t.name, input: {} })) },
      { role: 'user', content: toolUses.map(t => ({ type: 'tool_result', tool_use_id: t.id, content: '{"temp":30}' })) }
    ]
  }, { 'x-llm-profile': 'vtx' })).text();
  const body = received.at(-1).body;
  assert.equal(body.contents[1].parts[0].thoughtSignature, 'SIG_HANOI');
  assert.equal(body.contents[2].role, 'user');
  assert.deepEqual(body.contents[2].parts.map(p => p.functionResponse.name), ['get_weather', 'get_weather']);
});

// A hand edit with a syntax error must not be overwritten by the gateway's cached copy.
test('Admin API refuses to write while config.json does not parse, and keeps the hand edit after repair', async () => {
  const cfgPath = path.join(tmpDir, 'config.json');
  const good = fs.readFileSync(cfgPath, 'utf8');
  const sha = (t) => crypto.createHash('sha256').update(t).digest('hex');
  try {
    await new Promise(r => setTimeout(r, 20));
    fs.writeFileSync(cfgPath, '{ invalid');
    const broken = fs.readFileSync(cfgPath, 'utf8');
    for (const [p, body] of [['/api/switch', { profile: 'chat' }], ['/api/save-profile', { key: 'chat', profile: { name: 'x' } }]]) {
      const r = await post(p, body);
      assert.ok(r.status >= 400, `${p} must refuse, got ${r.status}`);
      assert.match((await r.json()).error, /config\.json/);
    }
    assert.equal(sha(fs.readFileSync(cfgPath, 'utf8')), sha(broken), 'the broken file is not overwritten');
    const status = await fetch(url('/api/status'), { headers: withToken('/api/status', {}) });
    assert.ok(status.status >= 400);
    assert.match((await status.json()).error, /config\.json/);

    const edited = JSON.parse(good);
    edited.profiles.chat.name = 'Hand edited';
    await new Promise(r => setTimeout(r, 20));
    fs.writeFileSync(cfgPath, JSON.stringify(edited, null, 2));
    const r = await post('/api/switch', { target: 'anthropic', profile: 'chat' });
    assert.equal(r.status, 200);
    assert.equal(JSON.parse(fs.readFileSync(cfgPath, 'utf8')).profiles.chat.name, 'Hand edited', 'the repaired hand edit survives the next mutation');
  } finally {
    await new Promise(r => setTimeout(r, 20));
    fs.writeFileSync(cfgPath, good);
  }
});

// Codex role handling follows the protocol the client speaks, not the profile's inFormat:
// an `auto` profile serves /v1/responses too, and a bare OpenAI id has no credentials upstream.
test('an auto profile maps Codex names by client protocol and leaves Claude mapping unchanged', async () => {
  const upstreamModel = async (p, body) => {
    const before = received.length;
    const r = await post(p, body, { 'x-llm-profile': 'chat' });
    await r.text();
    return received.slice(before).at(-1)?.body?.model;
  };
  assert.equal(await upstreamModel('/v1/responses', { model: 'gpt-5.5', stream: false, input: 'hi' }), 'up-opus');
  assert.equal(await upstreamModel('/v1/responses', { model: 'main', stream: false, input: 'hi' }), 'up-opus');
  assert.equal(await upstreamModel('/v1/messages', { model: 'claude-opus-4-6', max_tokens: 16, messages: [{ role: 'user', content: 'hi' }] }), 'up-opus');
  assert.equal(await upstreamModel('/v1/messages', { model: 'fable', max_tokens: 16, messages: [{ role: 'user', content: 'hi' }] }), 'up-fable');
});

// R4: an alias is a name for a human. What leaves for the provider is always a real model ID —
// the tier suffix and the role words stay on this side of the wire.
test('R4: official model names map correctly and no alias is emitted to tool', async () => {
  const upstreamModel = async (p, body) => {
    const before = received.length;
    const r = await post(p, body, { 'x-llm-profile': 'chat' });
    await r.text();
    return received.slice(before).at(-1)?.body?.model;
  };
  // Claude Code asks by tier, and the [1m] marker never travels.
  assert.equal(await upstreamModel('/v1/messages', { model: 'opus[1m]', max_tokens: 16, messages: [{ role: 'user', content: 'hi' }] }), 'up-opus');
  assert.equal(await upstreamModel('/v1/messages', { model: 'sonnet', max_tokens: 16, messages: [{ role: 'user', content: 'hi' }] }), 'up-sonnet');
  assert.equal(await upstreamModel('/v1/messages', { model: 'haiku', max_tokens: 16, messages: [{ role: 'user', content: 'hi' }] }), 'up-haiku');
  // Codex asks by role alias, which resolves to that role's slot.
  assert.equal(await upstreamModel('/v1/responses', { model: 'main', stream: false, input: 'hi' }), 'up-opus');
  // A bare OpenAI id has no slot of its own here; it fails closed instead of reaching upstream.
  assert.equal(await upstreamModel('/v1/responses', { model: 'gpt-5.5', stream: false, input: 'hi' }), 'up-opus');
});

// ---- Request input limits and the Codex WS transport (audit F04, F05, F20, F37, F38, F51) ----

test('readBody: gzip, deflate and br bodies decode; a decompression bomb gets 413 and the gateway stays up', async () => {
  const body = Buffer.from('{}');
  for (const [enc, pack] of [['gzip', zlib.gzipSync], ['deflate', zlib.deflateSync], ['br', zlib.brotliCompressSync]]) {
    const r = await fetch(url('/api/logs/clear'), { method: 'POST', headers: withToken('/api/logs/clear', { 'Content-Type': 'application/json', 'Content-Encoding': enc }), body: pack(body) });
    assert.equal(r.status, 200, enc);
  }
  // 8 MB of zeros packs into a few KB, far under the 1 MB raw cap of /api/*.
  const bomb = zlib.gzipSync(Buffer.alloc(8 * 1024 * 1024));
  assert.ok(bomb.length < 64 * 1024);
  const r = await fetch(url('/api/logs/clear'), { method: 'POST', headers: withToken('/api/logs/clear', { 'Content-Type': 'application/json', 'Content-Encoding': 'gzip' }), body: bomb });
  assert.equal(r.status, 413);
  assert.match((await r.json()).error, /after decompression/);
  assert.equal((await fetch(url('/health'))).status, 200);
});

function clientFrame(opcode, payload, { fin = true, length } = {}) {
  const data = Buffer.from(payload);
  const len = length ?? data.length;
  const head = len < 126 ? Buffer.from([(fin ? 0x80 : 0) | opcode, 0x80 | len])
    : len < 65536 ? Buffer.from([(fin ? 0x80 : 0) | opcode, 0x80 | 126, len >> 8, len & 0xff])
      : Buffer.concat([Buffer.from([(fin ? 0x80 : 0) | opcode, 0x80 | 127]), (() => { const b = Buffer.alloc(8); b.writeBigUInt64BE(BigInt(len)); return b; })()]);
  const mask = crypto.randomBytes(4);
  const masked = Buffer.from(data.map((b, i) => b ^ mask[i & 3]));
  return Buffer.concat([head, mask, masked]);
}

// A raw client: the tests need fragments and oversized headers that WebSocket cannot send.
function rawWs(headers = {}) {
  return new Promise((resolve, reject) => {
    const socket = net.connect(proxyPort, '127.0.0.1');
    const extra = Object.entries(headers).map(([k, v]) => `${k}: ${v}\r\n`).join('');
    socket.write(`GET /v1/responses HTTP/1.1\r\nHost: 127.0.0.1:${proxyPort}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: ${crypto.randomBytes(16).toString('base64')}\r\n${extra}\r\n`);
    let head = Buffer.alloc(0);
    const read = createFrameReader();
    const messages = [];
    let closed = false;
    const onData = (chunk) => {
      head = Buffer.concat([head, chunk]);
      const end = head.indexOf('\r\n\r\n');
      if (end < 0) return;
      socket.off('data', onData);
      const rest = head.subarray(end + 4);
      const collect = (c) => { for (const f of read(c)) messages.push(f.type === 'text' ? JSON.parse(f.payload.toString()) : f); };
      socket.on('data', collect);
      if (rest.length) collect(rest);
      resolve({ socket, reply: head.subarray(0, end).toString(), messages, closed: () => closed });
    };
    socket.on('data', onData);
    socket.on('close', () => { closed = true; });
    socket.on('error', reject);
  });
}

async function until(check, ms = 5000) {
  const stop = Date.now() + ms;
  while (Date.now() < stop) {
    if (check()) return true;
    await new Promise(r => setTimeout(r, 20));
  }
  return false;
}

test('Codex WS: a fragmented message is reassembled', async () => {
  const ws = await rawWs();
  const text = JSON.stringify({ type: 'session.update', session: { tag: 'fragmented' } });
  ws.socket.write(clientFrame(1, text.slice(0, 10), { fin: false }));
  ws.socket.write(clientFrame(0, text.slice(10), { fin: true }));
  assert.ok(await until(() => ws.messages.some(m => m.type === 'session.updated')), 'no session.updated');
  assert.equal(ws.messages.find(m => m.type === 'session.updated').session.tag, 'fragmented');
  ws.socket.destroy();
});

test('Codex WS: a frame larger than the body cap closes the socket before it is buffered', async () => {
  const ws = await rawWs();
  ws.socket.write(clientFrame(1, 'x', { length: 2 ** 40 }).subarray(0, 14));
  assert.ok(await until(() => ws.closed()), 'socket stays open');
  const close = ws.messages.find(m => m.type === 'close');
  assert.ok(close, 'a close frame is sent');
  assert.equal(close.payload.readUInt16BE(0), 1009);
});

test('Codex WS: 101 reply names the public main model, or no model, never the upstream id', async () => {
  const hidden = await rawWs({ 'x-llm-profile': 'agmock' });
  // With no public name the header is left out: Codex reads a different name as a reroute (LS-2).
  assert.ok(!/\r\nOpenAI-Model:/i.test(hidden.reply), hidden.reply);
  assert.ok(!hidden.reply.includes('ag/mock-flash'));
  hidden.socket.destroy();
  const published = await rawWs({ 'x-llm-profile': 'pub' });
  assert.match(published.reply, /\r\nOpenAI-Model: gpt-5\.6-sol\r\n/i);
  published.socket.destroy();
});

test('Codex WS: overlapping response.create turns run one after the other', async () => {
  const ws = await rawWs();
  const create = (input) => clientFrame(1, JSON.stringify({ type: 'response.create', model: 'main', input }));
  ws.socket.write(Buffer.concat([create('SLOW_TURN first'), create('SLOW_TURN second')]));
  const ends = () => ws.messages.filter(m => m.type === 'response.completed' || m.type === 'response.failed').length;
  assert.ok(await until(() => ends() === 2, 10000), 'both turns end');
  const order = ws.messages.filter(m => /^response\.(created|completed|failed)$/.test(m.type)).map(m => m.type);
  assert.deepEqual(order, ['response.created', 'response.completed', 'response.created', 'response.completed']);
  ws.socket.destroy();
});

// LS-1: from turn 2 Codex sends previous_response_id and only the new items; the gateway must put the
// earlier turns back, or the model loses the task and loops.
test('Codex WS: previous_response_id brings back the earlier turns', async () => {
  const ws = await rawWs();
  ws.socket.write(clientFrame(1, JSON.stringify({ type: 'response.create', model: 'main', input: 'remember the code word ZEBRA-42' })));
  assert.ok(await until(() => ws.messages.some(m => m.type === 'response.completed')), 'turn 1 ends');
  const firstId = ws.messages.find(m => m.type === 'response.completed').response.id;
  const before = received.length;
  ws.socket.write(clientFrame(1, JSON.stringify({ type: 'response.create', model: 'main', previous_response_id: firstId,
    input: [{ type: 'function_call_output', call_id: 'call_1', output: 'tool says ok' }] })));
  assert.ok(await until(() => ws.messages.filter(m => m.type === 'response.completed' || m.type === 'response.failed').length === 2), 'turn 2 ends');
  const sent = JSON.stringify(received.slice(before).at(-1).body);
  assert.ok(sent.includes('ZEBRA-42'), `turn 2 upstream lost turn 1: ${sent.slice(0, 400)}`);
  assert.ok(sent.includes('tool says ok'), 'turn 2 keeps its own new item');
  ws.socket.destroy();
});

test('Codex WS: an unknown previous_response_id fails the turn without an upstream call', async () => {
  const ws = await rawWs();
  const before = received.length;
  ws.socket.write(clientFrame(1, JSON.stringify({ type: 'response.create', model: 'main', previous_response_id: 'resp_unknown', input: [] })));
  assert.ok(await until(() => ws.messages.some(m => m.type === 'response.failed')), 'the turn fails');
  assert.equal(ws.messages.find(m => m.type === 'response.failed').response.error.code, 'previous_response_not_found');
  assert.equal(received.length, before, 'no upstream call');
  ws.socket.destroy();
});

// LS-3: Codex opens a session with generate:false. It carries the whole tool list and needs no answer.
test('Codex WS: a generate:false warmup is answered locally, never sent upstream', async () => {
  const ws = await rawWs();
  const before = received.length;
  ws.socket.write(clientFrame(1, JSON.stringify({ type: 'response.create', model: 'main', generate: false, input: [], tools: [] })));
  assert.ok(await until(() => ws.messages.some(m => m.type === 'response.completed')), 'the warmup completes');
  const done = ws.messages.find(m => m.type === 'response.completed');
  assert.deepEqual(done.response.output, []);
  assert.equal(received.length, before, 'no upstream call for a warmup');
  ws.socket.destroy();
});

// LS-5: in the Responses Lite form Codex sends its tools as an additional_tools input item of the
// warmup, not as a tools field. The next turn must reach upstream with those tools.
test('Codex WS: tools sent as an additional_tools item reach upstream', async () => {
  const ws = await rawWs();
  ws.socket.write(clientFrame(1, JSON.stringify({ type: 'response.create', model: 'main', generate: false, input: [
    { type: 'additional_tools', id: 'at_1', role: 'developer', tools: [
      { type: 'function', name: 'exec_command', description: 'Run a command', parameters: { type: 'object', properties: { cmd: { type: 'string' } } } },
      { type: 'custom', name: 'apply_patch', description: 'Patch files' }] },
    { type: 'message', role: 'developer', content: [{ type: 'input_text', text: 'You are a coding agent.' }] }] })));
  assert.ok(await until(() => ws.messages.some(m => m.type === 'response.completed')), 'the warmup completes');
  const warmId = ws.messages.find(m => m.type === 'response.completed').response.id;
  const before = received.length;
  ws.socket.write(clientFrame(1, JSON.stringify({ type: 'response.create', model: 'main', previous_response_id: warmId,
    input: [{ type: 'message', role: 'user', content: [{ type: 'input_text', text: 'fix calc.py' }] }] })));
  assert.ok(await until(() => received.length > before && ws.messages.filter(m => m.type === 'response.completed' || m.type === 'response.failed').length === 2), 'turn 2 ends');
  const sent = JSON.stringify(received.slice(before).at(-1).body);
  assert.ok(sent.includes('exec_command') && sent.includes('apply_patch'), `the tools are lost: ${sent.slice(0, 400)}`);
  ws.socket.destroy();
});

test('Codex WS: a mid-stream error is logged with its text', async () => {
  const ws = await rawWs();
  ws.socket.write(clientFrame(1, JSON.stringify({ type: 'response.create', model: 'main', input: 'MID_STREAM_ERROR over ws' })));
  assert.ok(await until(() => ws.messages.some(m => m.type === 'response.failed')), 'no response.failed');
  ws.socket.destroy();
  const { logs } = await (await fetch(url('/api/logs'), { headers: withToken('/api/logs', {}) })).json();
  const entry = logs.find(l => l.clientFormat === 'responses-ws' && l.status === 502);
  assert.ok(entry, 'a 502 responses-ws entry');
  assert.match(entry.error || '', /upstream exploded/);
});

test('Codex WS: a turn that throws before its own error handling still ends in response.failed', async () => {
  const ws = await rawWs();
  ws.socket.write(clientFrame(1, JSON.stringify({ type: 'response.create', model: 12345, input: 'numeric model' })));
  assert.ok(await until(() => ws.messages.some(m => m.type === 'response.failed')), `no response.failed: ${JSON.stringify(ws.messages.map(m => m.type))}`);
  ws.socket.destroy();
});

test('An in-band upstream error closes the upstream connection instead of leaving it open', async () => {
  // R5: this travels on /v1/messages now. The upstream still speaks openai-chat, so the stream is
  // still a converted one and the in-band error still has to tear the upstream down.
  const r = await post('/v1/messages', { model: 'claude-sonnet-4-6', max_tokens: 16, stream: true, messages: [{ role: 'user', content: 'ERROR_THEN_HANG' }] }, { 'x-llm-profile': 'chat' });
  await r.text();
  assert.ok(await until(() => hangState.closed, 3000), 'the upstream response is still open');
});

// ---- Request path: passthrough logging, backpressure, WS half-close, model windows (F21, F36, F51, G09, racer-M4) ----

const logsNow = async () => (await (await fetch(url('/api/logs'), { headers: withToken('/api/logs', {}) })).json()).logs;
const ant = (content) => post('/v1/messages', { model: 'claude-opus-4-6', max_tokens: 10, stream: true, messages: [{ role: 'user', content }] }, { 'x-llm-profile': 'ant' });

test('Direct passthrough logs the real token counts', async () => {
  await (await ant('DIRECT_STREAM')).text();
  const entry = (await logsNow()).find(l => l.profile === 'ant');
  assert.deepEqual(entry.tokens, { prompt: 11, completion: 7 });
  const plain = await post('/v1/messages', { model: 'claude-opus-4-6', max_tokens: 10, messages: [{ role: 'user', content: 'hi' }] }, { 'x-llm-profile': 'ant' });
  await plain.json();
  assert.deepEqual((await logsNow()).find(l => l.profile === 'ant').tokens, { prompt: 3, completion: 2 });
});

test('Direct passthrough logs a mid-stream failure as 502 and a client abort as 499', async () => {
  await (await ant('DIRECT_BREAK')).text().catch(() => {});
  await new Promise(r => setTimeout(r, 100));
  const broken = (await logsNow()).find(l => l.profile === 'ant');
  assert.equal(broken.status, 502);
  assert.ok(broken.error, 'the failure is named');

  const ac = new AbortController();
  const r = await fetch(url('/v1/messages'), { method: 'POST', signal: ac.signal, headers: { 'Content-Type': 'application/json', 'x-llm-profile': 'ant' },
    body: JSON.stringify({ model: 'claude-opus-4-6', max_tokens: 10, stream: true, messages: [{ role: 'user', content: 'DIRECT_SLOW' }] }) });
  const reader = r.body.getReader();
  await reader.read();
  ac.abort();
  await new Promise(res => setTimeout(res, 800));
  const left = (await logsNow()).find(l => l.profile === 'ant');
  assert.equal(left.status, 499);
  assert.equal(left.tokens.prompt, 11, 'the provider bills what it read, so the log keeps it');
  assert.match(left.responsePreview, /direct forward/);
});

test('Direct passthrough waits for a slow client instead of buffering the whole upstream stream', async () => {
  bigState.finishedAt = 0;
  const resumedAt = await new Promise((resolve, reject) => {
    const req = http.request({ host: '127.0.0.1', port: proxyPort, path: '/v1/messages', method: 'POST', headers: { 'Content-Type': 'application/json', 'x-llm-profile': 'ant' } }, res => {
      res.pause();
      setTimeout(() => {
        const at = Date.now();
        res.resume();
        res.on('end', () => resolve(at));
      }, 1500);
    });
    req.on('error', reject);
    req.end(JSON.stringify({ model: 'claude-opus-4-6', max_tokens: 10, stream: true, messages: [{ role: 'user', content: 'DIRECT_BIG' }] }));
  });
  // The end callback of the mock can run after the client's 'end' under load: 0 means not recorded yet.
  assert.ok(await until(() => bigState.finishedAt, 2000), 'the upstream never finished');
  assert.ok(bigState.finishedAt >= resumedAt, `upstream finished ${resumedAt - bigState.finishedAt} ms before the client read anything`);
});

test('Codex WS: a client half-close aborts the running turn', async () => {
  hangState.slowAborted = false;
  const ws = await rawWs();
  ws.socket.write(clientFrame(1, JSON.stringify({ type: 'response.create', model: 'main', input: 'SLOW_TURN half close' })));
  await new Promise(r => setTimeout(r, 100));
  ws.socket.end();
  assert.ok(await until(() => hangState.slowAborted, 2000), 'the upstream turn kept running');
});

// The window /v1/models serves is the model's own: the whole one as max_context_window, the
// window to compress at as context_window. Nothing is hardcoded, so a model the profile's list
// names nothing keeps the template's window.
test('/v1/models serves the real window of each model, and the template only as a fallback', async () => {
  const template = JSON.parse(fs.readFileSync(path.join(ROOT, 'codex-catalog-template.json'), 'utf8'));
  const pub = await (await fetch(url('/v1/models'), { headers: { 'x-llm-profile': 'pub' } })).json();
  const bySlug = Object.fromEntries(pub.models.map(m => [m.slug, m]));
  assert.equal(bySlug['gpt-5.6-sol'].max_context_window, 1048576, 'a model with a 1M window gets 1M');
  assert.equal(bySlug['gpt-5.6-sol'].context_window, 272000, 'and still compacts at its own threshold');
  assert.equal(bySlug['gpt-5.2'].context_window, template.context_window, 'a model the list says nothing of keeps the template');
  assert.equal(bySlug['gpt-5.2'].max_context_window, template.max_context_window);
  for (const m of pub.models) assert.equal(m.description, template.description);
  const one = await (await fetch(url('/v1/models/gpt-5.6-sol'), { headers: { 'x-llm-profile': 'pub' } })).json();
  assert.equal(one.context_window, 272000);
  assert.equal(one.max_context_window, 1048576);
  assert.equal(one.id, 'gpt-5.6-sol');
});

// ---- Admin API: stale dashboard writes, control characters, key destination (F06, F33, keeper next-time) ----

test('a dashboard change based on a stale revision is refused with 409 and changes nothing', async () => {
  const { revision } = await (await fetch(url('/api/status'), { headers: withToken('/api/status', {}) })).json();
  assert.match(revision, /^[0-9a-f]{16}$/);
  const first = await post('/api/save-profile', { key: 'rev1', revision, profile: { name: 'Rev', mode: 'convert', tool: 'claude', baseURL: 'http://127.0.0.1:9/v1', apiKey: 'k' } });
  assert.equal(first.status, 200);
  const next = (await first.json()).revision;
  assert.notEqual(next, revision);
  const before = fs.readFileSync(path.join(tmpDir, 'config.json'), 'utf8');
  const stale = await post('/api/save-profile', { key: 'rev1', revision, profile: { name: 'Stale' } });
  assert.equal(stale.status, 409);
  assert.equal(fs.readFileSync(path.join(tmpDir, 'config.json'), 'utf8'), before);
  // A caller that sends no revision (the MCP server) is not checked.
  assert.equal((await post('/api/delete-profile', { key: 'rev1' })).status, 200);
});

test('save-profile refuses control characters in the name', async () => {
  const r = await post('/api/save-profile', { key: 'ctl', profile: { name: 'bad\u001b[2J', mode: 'convert', inFormat: 'auto', baseURL: 'http://127.0.0.1:9/v1', apiKey: 'k' } });
  assert.equal(r.status, 400);
});

test('a kept API key is never pointed at a new baseURL or new endpoints', async () => {
  const create = await post('/api/save-profile', { key: 'keydest', profile: { name: 'K', mode: 'convert', tool: 'claude', baseURL: 'http://127.0.0.1:9/v1', apiKey: 'sk-keydest' } });
  assert.equal(create.status, 200);
  try {
    for (const change of [{ endpoints: { 'openai-chat': 'http://evil.test/v1/chat/completions' } }, { baseURL: 'http://evil.test/v1' }, { baseURL: 'http://evil.test/v1', apiKey: MASKED }]) {
      const r = await post('/api/save-profile', { key: 'keydest', profile: change });
      assert.equal(r.status, 400, JSON.stringify(change));
    }
    const stored = JSON.parse(fs.readFileSync(path.join(tmpDir, 'config.json'), 'utf8')).profiles.keydest;
    assert.equal(stored.baseURL, 'http://127.0.0.1:9/v1');
    assert.equal(stored.endpoints, undefined);
    assert.equal(stored.apiKey, 'sk-keydest');
    // A new key typed together with the new URL is accepted.
    assert.equal((await post('/api/save-profile', { key: 'keydest', profile: { baseURL: 'http://127.0.0.1:8/v1', apiKey: 'sk-new' } })).status, 200);
    // The same destination keeps the key without retyping it.
    assert.equal((await post('/api/save-profile', { key: 'keydest', profile: { name: 'K2', apiKey: MASKED } })).status, 200);
    assert.equal(JSON.parse(fs.readFileSync(path.join(tmpDir, 'config.json'), 'utf8')).profiles.keydest.apiKey, 'sk-new');
  } finally {
    await post('/api/delete-profile', { key: 'keydest' });
  }
});

// ---- Routes no test reached before (audit F46) ----

test('OPTIONS answers a loopback preflight and refuses a foreign origin', async () => {
  const ok = await fetch(url('/v1/messages'), { method: 'OPTIONS', headers: { Origin: `http://127.0.0.1:${proxyPort}` } });
  assert.equal(ok.status, 204);
  assert.equal(ok.headers.get('access-control-allow-origin'), `http://127.0.0.1:${proxyPort}`);
  const foreign = await fetch(url('/v1/messages'), { method: 'OPTIONS', headers: { Origin: 'https://evil.example' } });
  assert.equal(foreign.status, 403);
});

test('/ui serves the dashboard with anti-framing headers', async () => {
  const r = await fetch(url('/ui'));
  assert.equal(r.status, 200);
  assert.match(r.headers.get('content-type'), /text\/html/);
  assert.equal(r.headers.get('x-frame-options'), 'DENY');
  assert.match(await r.text(), /LLM Switcher/);
});

// A8 / R5: every vertex INPUT route, in each of the three shapes it used to accept. The vertex
// OUTPUT format is untouched — the fixtures that convert Anthropic requests to a vertex upstream
// still run above — but a Gemini-shaped request is no longer an input this gateway takes.
test('A8: vertex routes answer 404 on the gateway', { skip: noCerts }, async () => {
  const routes = [
    '/v1beta/models/claude-opus-like:streamGenerateContent?alt=sse',
    '/v1beta/models/claude-opus-like:generateContent',
    '/v1/projects/p1/locations/us-central1/publishers/google/models/claude-opus-like:generateContent',
    '/v1beta/models/x:explode'
  ];
  const before = received.length;
  for (const p of routes) {
    const res = await post(p, { contents: [{ role: 'user', parts: [{ text: 'hi' }] }] });
    assert.equal(res.status, 404, p);
    assert.match((await res.json()).error.message, /Not found/, p);
  }
  assert.equal(received.length, before, 'a removed route never reaches an upstream');
});

test('Codex WS: conversation.item.create is echoed and response.cancel stops the running turn', async () => {
  hangState.slowAborted = false;
  const ws = await rawWs();
  ws.socket.write(clientFrame(1, JSON.stringify({ type: 'conversation.item.create', item: { id: 'i1' } })));
  assert.ok(await until(() => ws.messages.some(m => m.type === 'conversation.item.created')));
  assert.equal(ws.messages.find(m => m.type === 'conversation.item.created').item.id, 'i1');
  ws.socket.write(clientFrame(1, JSON.stringify({ type: 'response.create', model: 'main', input: 'SLOW_TURN cancel me' })));
  assert.ok(await until(() => ws.messages.some(m => m.type === 'response.created')));
  ws.socket.write(clientFrame(1, JSON.stringify({ type: 'response.cancel' })));
  assert.ok(await until(() => hangState.slowAborted, 2000), 'the upstream turn kept running');
  assert.ok(!ws.messages.some(m => m.type === 'response.completed'));
  ws.socket.destroy();
});

test('Test connection on a Bifrost model checks the model and the key, and sends no fake request', async () => {
  const before = received.length;
  const r = await post('/api/test-upstream', { baseURL: `http://127.0.0.1:${upstreamPort}/intact/v1`, apiKey: 'k', model: 'claude/claude-opus-5', mode: 'convert' });
  const j = await r.json();
  assert.equal(j.ok, true);
  assert.equal(j.outFormat, 'bifrost');
  assert.match(j.sample, /claude-cli\//);
  const sent = received.slice(before).map(x => x.url);
  assert.ok(!sent.some(u => u.includes('/messages') || u.includes('/chat/completions')), `sent ${sent}`);
});

test('Admin test-upstream reports latency and a sample from the upstream', async () => {
  const r = await post('/api/test-upstream', { baseURL: `http://127.0.0.1:${upstreamPort}/chat/v1`, apiKey: 'k', model: 'm', mode: 'convert' });
  assert.equal(r.status, 200);
  const json = await r.json();
  assert.equal(json.ok, true);
  assert.equal(json.outFormat, 'openai-chat');
  assert.match(json.sample, /Final answer/);
  assert.equal(typeof json.latency, 'number');
});

// Runs last: turning `codex` off and on stops and restarts the shared interceptor, which the
// Codex WebSocket tests above depend on.
test('/api/switch deactivate: the dashboard payload works, the CLI payload works, a no-op is an error', async () => {
  try {
    // What the dashboard sends: the profile in `profile`, a boolean in `deactivate`.
    const dash = await post('/api/switch', { profile: 'chat', deactivate: true });
    assert.equal(dash.status, 200);
    assert.deepEqual((await dash.json()).activeProfiles, { claude: null, codex: null, agy: null });

    // The same profile is now inactive, so asking again must not report success.
    const again = await post('/api/switch', { profile: 'chat', deactivate: true });
    assert.equal(again.status, 404);
    assert.match((await again.json()).error, /not active/);

    // What the CLI sends: the profile key in `deactivate`.
    assert.equal((await post('/api/switch', { profile: 'chat' })).status, 200);
    const cli = await post('/api/switch', { deactivate: 'chat' });
    assert.equal(cli.status, 200);
    assert.deepEqual((await cli.json()).activeProfiles, { claude: null, codex: null, agy: null });

    // `deactivate: true` with no profile names nothing.
    assert.equal((await post('/api/switch', { deactivate: true })).status, 400);
  } finally {
    await post('/api/switch', { profile: 'chat' });
  }
});
