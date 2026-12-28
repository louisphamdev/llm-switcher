// The protocol conversion of the Rust build against the Node build: request, whole answer and stream.
import { beforeEach, test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { ROOT, compare, rng, skip } from './parity.mjs';
import * as compaction from '../compaction.mjs';
import { readUpstreamPayloads } from '../upstream-stream.mjs';

// Each comparison starts a new Rust process, with an empty store of Gemini signatures. A new copy of
// the Node module does the same.
let f = await import('../formats.mjs'), copies = 0;
beforeEach(async () => { f = await import(`../formats.mjs?copy=${++copies}`); });

// These two steps of buildUpstreamRequest are private to the gateway, and importing it starts a server.
const proxySource = fs.readFileSync(path.join(ROOT, 'proxy.mjs'), 'utf8');
const pick = name => proxySource.match(new RegExp(`\\nfunction ${name}\\([\\s\\S]*?\\n}\\n`))[0];
const { cleanSchemaDeep, geminiSafeTools } = new Function('toGeminiSchema',
  `${pick('cleanSchemaDeep')}${pick('geminiSafeTools')}return { cleanSchemaDeep, geminiSafeTools };`)(f.toGeminiSchema);

const tidy = text => text
  .replace(/\b(msg|resp|rs|fc|ctc|lsh|call|toolu|tsc|cmp|agy)([_-])[A-Za-z0-9_-]{8,}/g, '$1$2*')
  .replace(/"traceId":"[^"]*"/g, '"traceId":"*"').replace(/"created_at":\d+/g, '"created_at":0')
  .replace(/(earlier tool output )[0-9a-f]{16}/g, '$1*').replace(/"createTime":"[^"]*"/g, '"createTime":"*"');

const CLIENTS = ['anthropic', 'responses', 'codeassist'];
const OUTS = ['openai-chat', 'anthropic', 'vertex'];
const TEXTS = ['hello', '', ' ', 'Use Read and mcp__github__create_issue now', '<think>a plan</think>answer', '<thi', 'nk>x</think>', 'tiếng Việt 😀', 'line\nline', '"quoted"', '<system-reminder>x</system-reminder>'];
const TOOLS = ['Bash', 'Read', 'mcp__github__create_issue', 'mcp__a__b___c', 'apply_patch', `mcp__long__${'part_'.repeat(14)}end`, 'ToolSearch', 'my.dotted.name'];
const PNG = 'iVBORw0KGgo=';

const SCHEMAS = [
  { type: 'object', properties: { file_path: { type: 'string' }, limit: { type: 'integer', minimum: 1 } }, required: ['file_path'], additionalProperties: false },
  { type: 'object', properties: {} }, {}, { type: 'object' }, { $schema: 'x', type: 'object', properties: { a: 'object', b: 'string' } },
  { type: 'object', properties: { a: { anyOf: [{ type: 'string' }, { type: 'null' }] }, b: { type: ['number', 'null'] }, c: { enum: ['x', 1, null] } } },
  { type: 'object', $defs: { N: { type: 'object', properties: { v: { type: 'string' }, next: { $ref: '#/$defs/N' } } } }, properties: { n: { $ref: '#/$defs/N' }, m: { $ref: '#/$defs/Missing' } } },
  { type: 'object', properties: { list: { type: 'array', items: {} }, any: { type: 'array' }, deep: { type: 'object', properties: { x: { const: 5 } } } }, required: ['list', 'gone'] },
  { oneOf: [{ type: 'object', properties: { p: { type: 'string', format: 'uri', pattern: '^a' } } }, { type: 'object', properties: { q: { type: 'boolean', default: false } } }] },
  { allOf: [{ properties: { p: { type: 'string' } } }, { required: ['p'] }] }
];

function requests(r) {
  const text = () => r.pick(TEXTS);
  const maybe = (p, o) => r.chance(p) ? o() : {};
  const input = () => r.pick([{ file_path: '/a' }, {}, { command: 'ls', limit: 5 }, { a: null, list: [1, 2.5] }]);
  const id = () => r.pick(['toolu_1', 'call_2', 'bad id!', 'toolu_3', 'call_4', '']);
  const effort = () => r.pick(['none', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max', 'odd']);
  const anthropicBlock = role => r.pick([
    () => ({ type: 'text', text: text(), ...maybe(0.1, () => ({ cache_control: { type: 'ephemeral' } })) }),
    () => ({ type: 'text', text: text() }),
    () => role === 'assistant' ? { type: 'tool_use', id: id(), name: r.pick(TOOLS), input: input() }
      : { type: 'tool_result', tool_use_id: id(), content: r.pick([() => text(), () => [{ type: 'text', text: text() }, { type: 'image', source: { type: 'base64', media_type: 'image/png', data: PNG } }], () => undefined, () => [{ type: 'tool_reference', tool_name: r.pick(TOOLS) }]])(), ...maybe(0.2, () => ({ is_error: true })) },
    () => role === 'assistant' ? { type: 'thinking', thinking: text(), signature: r.pick(['', 'sig', 'lsw1.abc']) } : { type: 'image', source: r.pick([{ type: 'base64', media_type: 'image/png', data: PNG }, { type: 'url', url: 'https://e.x/a.png' }]) },
    () => role === 'assistant' ? { type: 'redacted_thinking', data: 'zz' } : { type: 'document', source: { type: 'text', media_type: 'text/plain', data: 'doc' }, title: 'T' }
  ])();
  const anthropic = () => ({
    model: 'claude-x', max_tokens: r.pick([1024, 64000, 1]), stream: r.chance(0.5),
    ...maybe(0.6, () => ({ system: r.pick([text(), [{ type: 'text', text: 'x-anthropic-billing-header: cch=1;\nYou are' }, { type: 'text', text: text() }]]) })),
    messages: Array.from({ length: 1 + r.int(6) }, () => { const role = r.pick(['user', 'assistant', 'user', 'assistant', 'system']); return { role, content: r.chance(0.3) ? text() : Array.from({ length: r.int(4) }, () => anthropicBlock(role)) }; }),
    ...maybe(0.7, () => ({ tools: Array.from({ length: r.int(4) }, () => r.chance(0.1) ? { type: 'web_search_20250305', name: 'web_search' } : { name: r.pick(TOOLS), description: text(), input_schema: r.pick(SCHEMAS) }) })),
    ...maybe(0.4, () => ({ tool_choice: r.pick([{ type: 'auto' }, { type: 'any' }, { type: 'none' }, { type: 'tool', name: r.pick(TOOLS) }, { type: 'auto', disable_parallel_tool_use: true }]) })),
    ...maybe(0.5, () => ({ thinking: r.pick([{ type: 'enabled', budget_tokens: r.pick([1024, 8000, 50000]) }, { type: 'disabled' }, { type: 'adaptive' }]) })),
    ...maybe(0.3, () => ({ output_config: { effort: effort() } })), ...maybe(0.3, () => ({ temperature: 0.5, top_p: 0.9 })), ...maybe(0.2, () => ({ stop_sequences: ['END', ''] }))
  });
  const responsesItem = () => r.pick([
    () => ({ type: 'message', role: r.pick(['user', 'assistant', 'developer', 'system']), content: r.chance(0.3) ? text() : [{ type: r.pick(['input_text', 'output_text']), text: text() }, ...(r.chance(0.2) ? [{ type: 'input_image', image_url: `data:image/png;base64,${PNG}` }] : [])] }),
    () => ({ role: 'user', content: text() }),
    () => ({ type: 'function_call', call_id: id(), name: r.pick(TOOLS), arguments: r.pick([JSON.stringify(input()), '', '{"a":']), ...maybe(0.2, () => ({ namespace: 'mcp__srv' })) }),
    () => ({ type: 'function_call_output', call_id: id(), output: r.pick([text(), [{ type: 'input_text', text: text() }], { content: 'x', success: false }]) }),
    () => ({ type: 'custom_tool_call', call_id: id(), name: 'apply_patch', input: '*** Begin Patch' }),
    () => ({ type: 'custom_tool_call_output', call_id: id(), output: text() }),
    () => ({ type: 'reasoning', summary: [{ type: 'summary_text', text: text() }], ...maybe(0.3, () => ({ encrypted_content: 'enc' })) }),
    () => ({ type: 'local_shell_call', call_id: id(), action: { type: 'exec', command: ['ls', '-la'] } }),
    () => ({ type: 'compaction', encrypted_content: compaction.encodeCompaction('earlier work') })
  ])();
  const responses = () => ({
    model: 'codex-x', stream: r.chance(0.5), input: r.chance(0.1) ? text() : Array.from({ length: 1 + r.int(8) }, responsesItem),
    ...maybe(0.6, () => ({ instructions: text() })),
    ...maybe(0.7, () => ({ tools: Array.from({ length: r.int(4) }, () => r.pick([
      () => ({ type: 'function', name: r.pick(TOOLS), description: text(), parameters: r.pick(SCHEMAS), strict: r.chance(0.5) }),
      () => ({ type: 'custom', name: 'apply_patch', description: 'patch', format: { type: 'grammar' } }),
      () => ({ type: 'local_shell' }), () => ({ type: 'web_search' }),
      () => ({ type: 'namespace', name: 'mcp__srv', tools: [{ type: 'function', name: 'one', parameters: r.pick(SCHEMAS) }] })
    ])()) })),
    ...maybe(0.3, () => ({ tool_choice: r.pick(['auto', 'none', 'required', { type: 'function', name: r.pick(TOOLS) }]) })),
    ...maybe(0.5, () => ({ reasoning: r.pick([{ effort: effort() }, { effort: effort(), summary: 'auto' }, {}]) })),
    ...maybe(0.3, () => ({ max_output_tokens: 5000 })), ...maybe(0.2, () => ({ parallel_tool_calls: r.chance(0.5) })),
    ...maybe(0.2, () => ({ text: { format: r.pick([{ type: 'json_object' }, { type: 'json_schema', name: 'n', schema: SCHEMAS[0], strict: true }, { type: 'text' }]), verbosity: 'low' } })),
    ...maybe(0.2, () => ({ temperature: 1, top_p: 0.5 }))
  });
  const part = role => r.pick([
    () => ({ text: text() }), () => ({ text: text(), thought: true, ...maybe(0.4, () => ({ thoughtSignature: 'ts' })) }),
    () => role === 'model' ? { functionCall: { name: r.pick(TOOLS), args: input(), ...maybe(0.5, () => ({ id: id() })) }, ...maybe(0.4, () => ({ thoughtSignature: 'ts2' })) } : { functionResponse: { name: r.pick(TOOLS), response: r.pick([{ output: text() }, { error: 'bad' }, { result: 5 }, {}]), ...maybe(0.5, () => ({ id: id() })) } },
    () => ({ inlineData: { mimeType: 'image/png', data: PNG } })
  ])();
  const codeassist = () => ({
    model: 'gemini-x', project: 'p', request: {
      contents: Array.from({ length: 1 + r.int(6) }, () => { const role = r.pick(['user', 'model']); return { role, parts: Array.from({ length: 1 + r.int(3) }, () => part(role)) }; }),
      ...maybe(0.5, () => ({ systemInstruction: { parts: [{ text: text() }, { text: text() }] } })),
      ...maybe(0.6, () => ({ tools: [{ functionDeclarations: Array.from({ length: 1 + r.int(3) }, () => ({ name: r.pick(TOOLS), description: text(), [r.pick(['parameters', 'parametersJsonSchema'])]: r.pick(SCHEMAS) })) }] })),
      ...maybe(0.3, () => ({ toolConfig: { functionCallingConfig: { mode: r.pick(['AUTO', 'ANY', 'NONE']), ...maybe(0.3, () => ({ allowedFunctionNames: [r.pick(TOOLS)] })) } } })),
      ...maybe(0.5, () => ({ generationConfig: { maxOutputTokens: 9000, temperature: 0.2, topP: 1, stopSequences: ['S'], ...maybe(0.6, () => ({ thinkingConfig: r.pick([{ thinkingBudget: 0 }, { thinkingBudget: 9000, includeThoughts: true }, { thinkingLevel: 'HIGH' }, { thinkingBudget: -1 }]) })), ...maybe(0.2, () => ({ responseMimeType: 'application/json' })) } }))
    }
  });
  return { anthropic, responses, codeassist };
}

function build(client, out, payload, model, opts) {
  const ir = f.parseToIR(client, payload);
  const body = f.emitUpstreamBody(out, ir, model, opts);
  const ag = out === 'openai-chat' && f.isAntigravityModel(model);
  if (Array.isArray(body?.tools)) { body.tools = cleanSchemaDeep(body.tools); if (ag) body.tools = geminiSafeTools(body.tools); }
  f.recordGeminiPadding(ir, body, out === 'vertex' || ag);
  return { ir, body };
}
const guarded = run => (...args) => { try { return run(...args); } catch (e) { return { error: e.message }; } };

const optionsOf = r => ({
  thinkingMode: r.pick([undefined, 'auto', 'off', 'native', 'effort', 'budget', 'odd']), thinkingEffort: r.pick(['', '', 'low', 'high', 'max', 'xhigh']),
  replayReasoning: r.chance(0.3), maxOutputTokens: r.pick([0, 0, 2000, 32000])
});
const modelOf = r => r.pick(['some-model', 'ag/gemini-3-pro', 'claude-opus-5', 'gpt-6', 'qwen3-max', 'deepseek-v4', 'gemini-2.5-flash']);

test('formats: a request becomes the same upstream body', { skip }, () => {
  const r = rng(11), make = requests(r), cases = [];
  for (let i = 0; i < 9000; i++) {
    const client = CLIENTS[i % 3];
    cases.push({ fn: 'convert', args: [client, r.pick(OUTS), make[client](), modelOf(r), optionsOf(r)] });
  }
  compare(cases, { convert: guarded((...a) => build(...a).body) }, tidy);
});

test('formats: the native Anthropic path heals a history the same way', { skip }, () => {
  const r = rng(12), make = requests(r), cases = [];
  for (let i = 0; i < 6000; i++) {
    const body = make.anthropic();
    cases.push({ fn: 'heal', args: [body] }, { fn: 'estimate', args: [body] });
  }
  compare(cases, {
    heal: body => { const h = f.healAnthropicPayload(body); return [h.payload, h.changed, h.notes]; },
    estimate: body => f.estimateTokens(body)
  }, tidy);
});

test('formats: Gemini schemas and image refusals', { skip }, () => {
  const r = rng(13), make = requests(r), cases = SCHEMAS.map(s => ({ fn: 'gemini', args: [s] }));
  const messages = ['this model does not support image input', 'No endpoints found that support image input', 'image_url is not supported', 'context too long', 'Invalid image', 'text only model', ''];
  for (let i = 0; i < 1500; i++) {
    cases.push({ fn: 'images', args: [r.pick(messages), build('anthropic', 'openai-chat', make.anthropic(), 'm', {}).body] });
  }
  compare(cases, { gemini: s => f.toGeminiSchema(s), images: (text, body) => [f.refusesImageInput(text), f.omitChatImages(body), body] }, tidy);
});

// What an upstream sends: the events of one stream, and the same as one whole answer.
function answers(r) {
  const text = () => r.pick(TEXTS);
  const args = () => r.pick(['{"file_path":"/a"}', '{}', '', '{"path":"/x","cmd":"ls"}', '{"file_pa']);
  const usage = () => ({ prompt_tokens: r.int(5000), completion_tokens: r.pick([0, 1, r.int(900)]), ...(r.chance(0.3) ? { prompt_tokens_details: { cached_tokens: r.int(50) }, completion_tokens_details: { reasoning_tokens: 7 } } : {}) });
  const chat = () => {
    const events = [];
    for (let i = r.int(7); i > 0; i--) events.push(r.pick([
      () => ({ choices: [{ index: 0, delta: { content: text() } }] }), () => ({ choices: [{ index: 0, delta: { reasoning_content: text() } }] }),
      () => ({ choices: [{ index: 0, delta: { reasoning: text(), content: null } }] }), () => ({ choices: [] }),
      () => ({ choices: [{ index: 0, delta: { tool_calls: [{ index: r.int(3), ...(r.chance(0.6) ? { id: `c${r.int(3)}`, type: 'function' } : {}), function: { ...(r.chance(0.7) ? { name: r.pick(TOOLS) } : {}), arguments: args() } }] } }] }),
      () => ({ choices: [{ index: 0, delta: {} }], usage: usage() })
    ])());
    if (r.chance(0.85)) events.push({ choices: [{ index: 0, delta: {}, finish_reason: r.pick(['stop', 'tool_calls', 'length', 'content_filter', 'malformed_function_call', 'odd']) }], ...(r.chance(0.6) ? { usage: usage() } : {}) });
    if (r.chance(0.06)) events.push({ error: r.pick([{ message: 'broke', code: 500 }, 'plain']) });
    if (r.chance(0.6)) events.push('[DONE]');
    return events;
  };
  const anthropic = () => {
    const events = [{ type: 'message_start', message: { id: 'msg_1', usage: { input_tokens: r.int(900), cache_read_input_tokens: r.int(90), output_tokens: 1 } } }];
    for (let i = 0, n = r.int(4); i < n; i++) {
      const kind = r.pick(['text', 'thinking', 'tool_use']);
      events.push({ type: 'content_block_start', index: i, content_block: kind === 'tool_use' ? { type: kind, id: `toolu_${i}`, name: r.pick(TOOLS), input: {} } : kind === 'text' ? { type: kind, text: '' } : { type: kind, thinking: '' } });
      for (let k = r.int(3); k > 0; k--) events.push({ type: 'content_block_delta', index: i, delta: kind === 'tool_use' ? { type: 'input_json_delta', partial_json: args() } : kind === 'text' ? { type: 'text_delta', text: text() } : { type: 'thinking_delta', thinking: text() } });
      if (kind === 'thinking' && r.chance(0.7)) events.push({ type: 'content_block_delta', index: i, delta: { type: 'signature_delta', signature: 'sig9' } });
      events.push({ type: 'content_block_stop', index: i });
    }
    if (r.chance(0.05)) events.push({ type: 'error', error: { type: 'overloaded_error', message: 'busy' } });
    if (r.chance(0.9)) events.push({ type: 'message_delta', delta: { stop_reason: r.pick(['end_turn', 'tool_use', 'max_tokens', 'refusal', 'stop_sequence', 'pause_turn']) }, usage: { output_tokens: r.int(500) } }, { type: 'message_stop' });
    return events;
  };
  const vertex = () => {
    const wrap = r.chance(0.5) ? e => ({ response: e, traceId: 't' }) : e => e;
    const events = [];
    for (let i = r.int(5); i > 0; i--) events.push(wrap({ candidates: [{ content: { role: 'model', parts: Array.from({ length: 1 + r.int(2) }, () => r.pick([
      () => ({ text: text() }), () => ({ text: text(), thought: true, ...(r.chance(0.4) ? { thoughtSignature: 'tsig' } : {}) }),
      () => ({ functionCall: { name: r.pick(TOOLS), args: r.pick([{ file_path: '/a' }, {}, { reason: 'x', _placeholder: true }]), ...(r.chance(0.4) ? { id: `v${r.int(9)}` } : {}) }, ...(r.chance(0.4) ? { thoughtSignature: 'tsig2' } : {}) })
    ])()) } }], ...(r.chance(0.5) ? { usageMetadata: { promptTokenCount: r.int(900), candidatesTokenCount: r.int(300), thoughtsTokenCount: r.int(30), cachedContentTokenCount: r.int(20) } } : {}) }));
    if (r.chance(0.9)) events.push(wrap({ candidates: [{ content: { parts: [] }, finishReason: r.pick(['STOP', 'MAX_TOKENS', 'SAFETY', 'MALFORMED_FUNCTION_CALL']) }], usageMetadata: { promptTokenCount: 5, candidatesTokenCount: 9 } }));
    return events;
  };
  return { 'openai-chat': chat, anthropic, vertex };
}

// The bytes of the stream, cut anywhere: a real socket does not respect lines or characters.
function wire(r, out, events) {
  const eol = r.chance(0.2) ? '\r\n' : '\n', bare = out === 'vertex' && r.chance(0.2);
  let text = r.chance(0.2) ? `: comment${eol}${eol}` : '';
  for (const e of events) {
    const data = typeof e === 'string' ? e : JSON.stringify(e);
    text += bare ? data + eol : `${out === 'anthropic' ? `event: ${e.type}${eol}` : ''}data:${r.chance(0.9) ? ' ' : ''}${data}${eol}${eol}`;
  }
  if (r.chance(0.1)) text = text.trimEnd();
  if (r.chance(0.03)) text += 'data: {broken\n\n';
  const bytes = Buffer.from(text), chunks = [];
  for (let at = 0; at < bytes.length;) { const n = 1 + r.int(r.chance(0.3) ? 9 : 400); chunks.push(bytes.subarray(at, at + n).toString('hex')); at += n; }
  return chunks;
}
const upstream = chunks => ({ body: new ReadableStream({ start(c) { for (const x of chunks) c.enqueue(Buffer.from(x, 'hex')); c.close(); } }) });

function renderer(client, model, opts) {
  const frames = [];
  const emit = (event, data) => frames.push(client === 'codeassist' ? [null, data] : [event, data]);
  const make = { anthropic: f.createAnthropicStream, responses: f.createResponsesStream, codeassist: f.createCodeAssistStream }[client];
  return { frames, r: make(emit, model, opts) };
}

async function nodeStream(client, out, request, model, chunks) {
  const { ir } = build(client, out, request, model, {});
  const { frames, r } = renderer(client, model, { toolMeta: ir.toolMeta, vocab: f.toolVocabForIR(ir, out) });
  const col = f.createCollector(), normalize = f.createUpstreamNormalizer(out), framing = {};
  const splitter = f.createThinkTagSplitter(t => r.think(t), t => r.text(t));
  let error = null, events = 0;
  r.start();
  try { // The loop of pumpStream.
    for await (const parsed of readUpstreamPayloads(upstream(chunks), framing)) {
      events++;
      const ev = normalize(parsed); col.add(ev);
      if (ev.error) { error = ev.error; break; }
      for (const t of ev.think) r.think(t.text, t.sig);
      if (ev.sig) r.think('', ev.sig);
      for (const t of ev.text) splitter.push(t);
      if (ev.tools.length) { splitter.flush(); for (const tc of ev.tools) r.tool(tc); }
    }
    if (!error && events === 0) error = 'Upstream returned an empty stream';
    else if (!error && col.finish == null && !framing.done) error = 'Upstream stream ended before a finish reason';
  } catch { error = 'stream interrupted'; }
  splitter.flush();
  if (error) r.error(error);
  else r.finish(col.finish, { prompt: col.prompt, completion: col.completion(), cached: col.cached, reasoning: col.reasoning, hasTools: col.tools.size > 0 });
  return frames;
}

test('formats: a stream reaches the client as the same events', { skip }, async () => {
  const r = rng(14), make = requests(r), answer = answers(r), cases = [], want = [];
  while (cases.length < 6000) {
    const client = CLIENTS[cases.length % 3], out = r.pick(OUTS), request = make[client](), model = modelOf(r);
    try { build(client, out, structuredClone(request), model, {}); } catch (e) {
      // Refused, but both builds have now read the tool signatures in it.
      want.push({ error: e.message }); cases.push({ fn: 'convert', args: [client, out, request, model, {}] });
      continue;
    }
    const args = [client, out, request, model, wire(r, out, answer[out]())];
    want.push(await nodeStream(...structuredClone(args)));
    cases.push({ fn: 'stream', args });
  }
  let at = 0;
  const next = () => want[at++];
  compare(cases, { stream: next, convert: next }, tidy);
});

test('formats: a whole answer reaches the client as the same message', { skip }, () => {
  const r = rng(15), make = requests(r), answer = answers(r), cases = [];
  const whole = {
    'openai-chat': () => ({ choices: [{ message: { role: 'assistant', content: r.pick([...TEXTS, null]), ...(r.chance(0.4) ? { reasoning_content: r.pick(TEXTS) } : {}), ...(r.chance(0.5) ? { tool_calls: Array.from({ length: 1 + r.int(2) }, (_, i) => ({ id: `c${i}`, type: 'function', function: { name: r.pick(TOOLS), arguments: r.pick(['{"path":"/a"}', '{}', { cmd: 'ls' }]) } })) } : {}) }, finish_reason: r.pick(['stop', 'tool_calls', 'length', 'content_filter']) }], usage: { prompt_tokens: 9, completion_tokens: r.int(99) } }),
    anthropic: () => ({ type: 'message', content: Array.from({ length: r.int(4) }, (_, i) => r.pick([{ type: 'text', text: r.pick(TEXTS) }, { type: 'thinking', thinking: r.pick(TEXTS), signature: 's' }, { type: 'tool_use', id: `toolu_${i}`, name: r.pick(TOOLS), input: { file_path: '/a' } }])), stop_reason: r.pick(['end_turn', 'tool_use', 'max_tokens', 'refusal']), usage: { input_tokens: 4, output_tokens: r.int(99) } }),
    vertex: () => answer.vertex().at(-1) ?? { candidates: [] }
  };
  while (cases.length < 4500) {
    const client = CLIENTS[cases.length % 3], out = r.pick(OUTS), request = make[client](), model = modelOf(r);
    cases.push({ fn: 'answer', args: [client, out, request, model, whole[out]()] });
  }
  compare(cases, {
    answer: guarded((client, out, request, model, json) => {
      const { ir } = build(client, out, request, model, {});
      const col = f.createCollector(); col.add(f.createUpstreamNormalizer(out)(json));
      if (col.error) return { error: String(col.error) };
      const split = f.splitThinkTags(col.text.join(''));
      const make = { anthropic: f.buildAnthropicMessage, responses: f.buildResponsesMessage, codeassist: f.buildCodeAssistMessage }[client];
      return make({ model, think: [...col.think, split.think].filter(Boolean), text: [split.text], tools: [...col.tools.values()].sort((a, b) => a.index - b.index), toolMeta: ir.toolMeta,
        finish: col.finish, prompt: col.prompt, completion: col.completion(), cached: col.cached, reasoning: col.reasoning, sig: col.sig, vocab: f.toolVocabForIR(ir, out) });
    })
  }, tidy);
});

// A summary as an upstream writes it, sometimes above the limit.
function summary(r, out) {
  const pieces = Array.from({ length: 1 + r.int(4) }, () => r.chance(0.03) ? 'é'.repeat(13000) : r.pick(TEXTS));
  return {
    'openai-chat': () => [...pieces.map(content => ({ choices: [{ index: 0, delta: { content } }] })), { choices: [{ index: 0, delta: {}, finish_reason: 'stop' }] }, '[DONE]'],
    anthropic: () => [...pieces.map(text => ({ type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text } })), { type: 'message_delta', delta: { stop_reason: 'end_turn' } }, ...(r.chance(0.8) ? [{ type: 'message_stop' }] : [])],
    vertex: () => [...pieces.map(text => ({ candidates: [{ content: { parts: [{ text }] } }] })), { candidates: [{ finishReason: 'STOP' }] }]
  }[out]();
}

test('compaction: summary, refusals and capsules', { skip }, async () => {
  const r = rng(16), answer = answers(r), cases = [], want = [];
  for (let i = 0; i < 3000; i++) {
    const out = r.pick(OUTS), chunks = wire(r, out, r.chance(0.5) ? summary(r, out) : answer[out]());
    const col = f.createCollector();
    let result;
    try {
      await compaction.collectCompaction(upstream(chunks), out, true, f.createUpstreamNormalizer(out), col);
      const response = compaction.compactionResponse(col, 'm', t => f.splitThinkTags(t).text), frames = [];
      compaction.emitCompaction(response, (event, data) => frames.push([event, data]));
      result = frames;
    } catch (e) { result = { error: /JSON/.test(e.message) ? 'JSON' : e.message }; }
    want.push(result);
    cases.push({ fn: 'compact', args: [out, chunks] });
  }
  assert.ok(want.filter(w => Array.isArray(w)).length > 200, 'too few summaries were accepted to prove anything');
  const capsules = [compaction.encodeCompaction('kept'), 'native', `${compaction.COMPACTION_PREFIX}!!`, `${compaction.COMPACTION_PREFIX}e30`, compaction.COMPACTION_PREFIX, compaction.encodeCompaction(' ')];
  for (const c of capsules) cases.push({ fn: 'expand', args: [{ input: [{ type: 'compaction', encrypted_content: c }, { role: 'user', content: 'x' }] }] });
  let at = 0;
  compare(cases, { compact: () => want[at++], expand: guarded(p => compaction.expandGatewayCompactions(p)) }, tidy);
});
