//! Events to the answer of the client, streamed or whole.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

use super::ClientFormat;
use super::emit::signature_of;
use super::heal::{FOREIGN_SIGNATURE, PLACEHOLDER_SIGNATURE, safe_tool_id};
use super::ir::{ToolKind, ToolMeta, parse_args};
use super::upstream::{Collector, Event, Finish, ThinkSplitter, ToolDelta, split_think_tags};
use crate::js::{self, num, random_id};
use crate::toolvocab::ToolVocab;

/// One server-sent event. Vertex and Code Assist events have no name.
#[derive(Debug)]
pub struct Frame {
    pub event: Option<&'static str>,
    pub data: Value,
}

impl Frame {
    pub fn to_sse(&self) -> String {
        let data = js::to_json(&self.data);
        self.event.map_or_else(|| format!("data: {data}\n\n"), |event| format!("event: {event}\ndata: {data}\n\n"))
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub prompt: f64,
    pub completion: f64,
    pub cached: f64,
    pub reasoning: f64,
    pub has_tools: bool,
}

impl From<&Collector> for Stats {
    fn from(c: &Collector) -> Self {
        Self { prompt: c.prompt, completion: c.completion(), cached: c.cached, reasoning: c.reasoning, has_tools: !c.tools.is_empty() }
    }
}

/// What the request said about its tools.
#[derive(Default)]
pub struct Tools {
    pub vocab: ToolVocab,
    pub meta: HashMap<String, ToolMeta>,
}

/// Writes the answer of one request. [`Stream::frames`] takes the frames written so far.
pub struct Stream {
    writer: Writer,
    splitter: ThinkSplitter,
    tools: Tools,
    frames: Vec<Frame>,
}

enum Writer {
    Anthropic(AnthropicStream),
    Responses(ResponsesStream),
    CodeAssist(CodeAssistStream),
}

impl Stream {
    pub fn new(format: ClientFormat, model: &str, tools: Tools) -> Self {
        let writer = match format {
            ClientFormat::Anthropic => Writer::Anthropic(AnthropicStream::new(model)),
            ClientFormat::Responses => Writer::Responses(ResponsesStream::new(model)),
            ClientFormat::CodeAssist => Writer::CodeAssist(CodeAssistStream::new(model)),
        };
        Self { writer, splitter: ThinkSplitter::default(), tools, frames: Vec::new() }
    }

    pub fn frames(&mut self) -> Vec<Frame> {
        std::mem::take(&mut self.frames)
    }

    pub fn start(&mut self) {
        match &mut self.writer {
            Writer::Anthropic(w) => w.start(&mut self.frames),
            Writer::Responses(w) => w.start(&mut self.frames),
            Writer::CodeAssist(_) => {}
        }
    }

    pub fn event(&mut self, ev: &Event) {
        let signature = ev.signature.as_deref();
        for t in &ev.thinking {
            self.piece(true, t, signature);
        }
        if let Writer::Anthropic(w) = &mut self.writer
            && signature.is_some()
        {
            w.signature = ev.signature.clone();
        }
        for t in &ev.text {
            self.split(|splitter, emit| splitter.push(t, emit));
        }
        if !ev.tools.is_empty() {
            self.split(|splitter, emit| splitter.flush(emit));
        }
        for call in &ev.tools {
            match &mut self.writer {
                Writer::Anthropic(w) => w.tool(&mut self.frames, call, &self.tools.vocab),
                Writer::Responses(w) => w.tool(&mut self.frames, call, &self.tools),
                Writer::CodeAssist(w) => w.tool(call),
            }
        }
    }

    fn split(&mut self, run: impl FnOnce(&mut ThinkSplitter, &mut dyn FnMut(bool, &str))) {
        let mut splitter = std::mem::take(&mut self.splitter);
        run(&mut splitter, &mut |thinking, piece| self.piece(thinking, piece, None));
        self.splitter = splitter;
    }

    fn piece(&mut self, thinking: bool, piece: &str, signature: Option<&str>) {
        match &mut self.writer {
            Writer::Anthropic(w) => {
                if let Some(s) = signature {
                    w.signature = Some(s.to_owned());
                }
                w.delta(&mut self.frames, thinking, piece, &self.tools.vocab);
            }
            Writer::Responses(w) if thinking => w.think(&mut self.frames, piece, &self.tools),
            Writer::Responses(w) => w.text(&mut self.frames, piece, &self.tools),
            Writer::CodeAssist(w) => {
                let mut part = json!({ "text": piece });
                if thinking {
                    part["thought"] = true.into();
                    if let Some(s) = signature {
                        part["thoughtSignature"] = s.into();
                    }
                }
                w.send(&mut self.frames, vec![part], None);
            }
        }
    }

    /// Text that waits for the rest of a `<think>` tag goes out before either end.
    pub fn finish(&mut self, finish: Option<Finish>, stats: &Stats) {
        self.split(|splitter, emit| splitter.flush(emit));
        match &mut self.writer {
            Writer::Anthropic(w) => w.finish(&mut self.frames, finish, stats, &self.tools.vocab),
            Writer::Responses(w) => w.finish(&mut self.frames, finish, stats, &self.tools),
            Writer::CodeAssist(w) => w.finish(&mut self.frames, finish, stats, &self.tools.vocab),
        }
    }

    /// `code` is for Responses clients only.
    pub fn error(&mut self, message: &str, code: Option<&str>) {
        self.split(|splitter, emit| splitter.flush(emit));
        let message = if message.is_empty() { "Upstream stream error" } else { message };
        match &mut self.writer {
            Writer::Anthropic(w) => w.error(&mut self.frames, message, &self.tools.vocab),
            Writer::Responses(w) => {
                let error = json!({ "error": { "code": code.unwrap_or("server_error"), "message": message } });
                let response = w.snapshot("failed", error);
                w.send(&mut self.frames, "response.failed", json!({ "response": response }));
            }
            // Code Assist sends an error without its envelope.
            Writer::CodeAssist(_) => {
                self.frames.push(Frame { event: None, data: json!({ "error": { "code": 500, "message": message, "status": "INTERNAL" } }) });
            }
        }
    }
}

/// The whole answer of a request that did not ask for a stream.
pub fn message(format: ClientFormat, model: &str, answer: &Collector, tools: &Tools) -> Value {
    let (more_thinking, text) = split_think_tags(&answer.text);
    let thinking = format!("{}{more_thinking}", answer.thinking);
    let mut calls: Vec<&ToolDelta> = answer.tools.iter().collect();
    calls.sort_by_key(|c| c.index);
    let whole = Whole { model, thinking, text, calls, answer, stats: answer.into(), tools };
    match format {
        ClientFormat::Anthropic => whole.anthropic(),
        ClientFormat::Responses => whole.responses(),
        ClientFormat::CodeAssist => whole.code_assist(),
    }
}

struct Whole<'a> {
    model: &'a str,
    thinking: String,
    text: String,
    calls: Vec<&'a ToolDelta>,
    answer: &'a Collector,
    stats: Stats,
    tools: &'a Tools,
}

fn repaired(call: &ToolDelta, vocab: &ToolVocab) -> (String, String) {
    let name = call.name.as_deref().unwrap_or("");
    let args = if call.args.is_empty() { "{}" } else { &call.args };
    (vocab.name(name), vocab.args(name, args))
}

fn or_tool(name: &str) -> &str {
    if name.is_empty() { "tool" } else { name }
}

impl Whole<'_> {
    fn anthropic(&self) -> Value {
        let mut content = Vec::new();
        if !self.thinking.is_empty() {
            content.push(json!({ "type": "thinking", "thinking": self.thinking, "signature": client_signature(self.answer.signature.as_deref()) }));
        }
        if !self.text.is_empty() {
            content.push(json!({ "type": "text", "text": self.text }));
        }
        for call in &self.calls {
            let (name, args) = repaired(call, &self.tools.vocab);
            let id = safe_tool_id(call.id.as_deref().unwrap_or(""));
            content.push(json!({ "type": "tool_use", "id": id, "name": name, "input": parse_args(&args.into()) }));
        }
        if content.is_empty() {
            content.push(json!({ "type": "text", "text": "" }));
        }
        json!({
            "id": format!("msg_{}_{}", js::now_ms(), random_id(6)),
            "type": "message", "role": "assistant", "model": self.model, "content": content,
            "stop_reason": stop_reason(self.answer.finish, !self.calls.is_empty()),
            "stop_sequence": null,
            "usage": anthropic_usage(&self.stats),
        })
    }

    fn responses(&self) -> Value {
        let mut output = Vec::new();
        if !self.thinking.is_empty() {
            output.push(json!({ "id": format!("rs_{}", random_id(24)), "type": "reasoning", "summary": [{ "type": "summary_text", "text": self.thinking }] }));
        }
        let message = |text: &str| {
            json!({
                "id": format!("msg_{}", random_id(24)), "type": "message", "status": "completed", "role": "assistant",
                "content": [{ "type": "output_text", "text": text, "annotations": [] }],
            })
        };
        if !self.text.is_empty() || self.calls.is_empty() {
            output.push(message(&self.text));
        }
        let incomplete = self.answer.finish.is_some_and(Finish::is_incomplete);
        for call in &self.calls {
            let (name, args) = repaired(call, &self.tools.vocab);
            // Codex runs each call it gets, so half a call stays here.
            if incomplete && !is_json(&args) {
                continue;
            }
            let call_id = call.id.clone().unwrap_or_else(|| format!("call_{}", random_id(24)));
            output.push(codex_item(self.tools.meta.get(&name), None, &call_id, &name, Some(&args)));
        }
        if output.is_empty() {
            output.push(message(""));
        }
        json!({
            "id": format!("resp_{}{}", js::now_ms(), random_id(8)), "object": "response", "created_at": js::now_ms() / 1000, "model": self.model,
            "status": if incomplete { "incomplete" } else { "completed" },
            "incomplete_details": incomplete_details(self.answer.finish),
            "output": output,
            "output_text": self.text,
            "usage": responses_usage(&self.stats),
        })
    }

    fn code_assist(&self) -> Value {
        let mut parts = Vec::new();
        if !self.thinking.is_empty() {
            let mut part = json!({ "text": self.thinking, "thought": true });
            if let Some(s) = &self.answer.signature {
                part["thoughtSignature"] = s.as_str().into();
            }
            parts.push(part);
        }
        if !self.text.is_empty() {
            parts.push(json!({ "text": self.text }));
        }
        for call in &self.calls {
            let name = call.name.as_deref().unwrap_or("");
            parts.push(gemini_call(call, or_tool(name), &self.tools.vocab.args(name, &call.args)));
        }
        if parts.is_empty() {
            parts.push(json!({ "text": "" }));
        }
        let stream = CodeAssistStream::new(self.model);
        stream.envelope(json!({
            "candidates": [{ "content": { "role": "model", "parts": parts }, "finishReason": gemini_finish(self.answer.finish), "index": 0 }],
            "usageMetadata": gemini_usage(&self.stats),
            "modelVersion": self.model,
        }))
    }
}

fn is_json(args: &str) -> bool {
    args.is_empty() || js::parse(args.as_bytes()).is_ok()
}

// --- Anthropic ---

fn client_signature(signature: Option<&str>) -> String {
    signature.map_or_else(|| PLACEHOLDER_SIGNATURE.into(), |s| format!("{FOREIGN_SIGNATURE}{s}"))
}

fn stop_reason(finish: Option<Finish>, has_tools: bool) -> &'static str {
    match finish {
        Some(Finish::Length) => "max_tokens",
        Some(Finish::ContentFilter) => "refusal",
        Some(Finish::ToolCalls) => "tool_use",
        _ if has_tools => "tool_use",
        _ => "end_turn",
    }
}

fn anthropic_usage(stats: &Stats) -> Value {
    let cached = stats.cached.min(stats.prompt);
    json!({
        "input_tokens": num(stats.prompt - cached), "output_tokens": num(stats.completion),
        "cache_creation_input_tokens": 0, "cache_read_input_tokens": num(cached),
    })
}

struct AnthropicTool {
    key: i64,
    index: usize,
    name: String,
    closed: bool,
    /// The arguments of a renamed call wait here: a key can change only once the whole object exists.
    buffer: String,
    held: bool,
}

/// The blocks go out one after the other. No delta goes to a closed block, and no index comes twice.
struct AnthropicStream {
    model: String,
    next: usize,
    /// The open text or thinking block: whether it is thinking, and its index.
    open: Option<(bool, usize)>,
    tools: Vec<AnthropicTool>,
    signature: Option<String>,
}

impl AnthropicStream {
    fn new(model: &str) -> Self {
        Self { model: model.into(), next: 0, open: None, tools: Vec::new(), signature: None }
    }

    fn send(out: &mut Vec<Frame>, event: &'static str, mut data: Value) {
        data["type"] = event.into();
        out.push(Frame { event: Some(event), data });
    }

    fn send_delta(out: &mut Vec<Frame>, index: usize, delta: Value) {
        Self::send(out, "content_block_delta", json!({ "type": "", "index": index, "delta": delta }));
    }

    fn start_block(&mut self, out: &mut Vec<Frame>, block: Value) -> usize {
        self.next += 1;
        Self::send(out, "content_block_start", json!({ "type": "", "index": self.next - 1, "content_block": block }));
        self.next - 1
    }

    fn start(&mut self, out: &mut Vec<Frame>) {
        let message = json!({
            "id": format!("msg_{}_{}", js::now_ms(), random_id(6)), "type": "message", "role": "assistant", "model": self.model, "content": [],
            "stop_reason": null, "stop_sequence": null, "usage": anthropic_usage(&Stats::default()),
        });
        Self::send(out, "message_start", json!({ "type": "", "message": message }));
        Self::send(out, "ping", json!({ "type": "" }));
    }

    fn close_open(&mut self, out: &mut Vec<Frame>) {
        let Some((thinking, index)) = self.open.take() else { return };
        if thinking {
            Self::send_delta(out, index, json!({ "type": "signature_delta", "signature": client_signature(self.signature.as_deref()) }));
        }
        Self::send(out, "content_block_stop", json!({ "type": "", "index": index }));
    }

    fn close_tools(&mut self, out: &mut Vec<Frame>, vocab: &ToolVocab) {
        for t in self.tools.iter_mut().filter(|t| !t.closed) {
            t.closed = true;
            if !t.buffer.is_empty() {
                let args = vocab.args(&t.name, &std::mem::take(&mut t.buffer));
                Self::send_delta(out, t.index, json!({ "type": "input_json_delta", "partial_json": args }));
            }
            Self::send(out, "content_block_stop", json!({ "type": "", "index": t.index }));
        }
    }

    fn delta(&mut self, out: &mut Vec<Frame>, thinking: bool, piece: &str, vocab: &ToolVocab) {
        if piece.is_empty() {
            return;
        }
        let (block, kind, key) = if thinking { ("thinking", "thinking_delta", "thinking") } else { ("text", "text_delta", "text") };
        let index = match self.open {
            Some((open, index)) if open == thinking => index,
            _ => {
                self.close_open(out);
                self.close_tools(out, vocab);
                let index = self.start_block(out, json!({ "type": block, key: "" }));
                self.open = Some((thinking, index));
                index
            }
        };
        Self::send_delta(out, index, json!({ "type": kind, key: piece }));
    }

    fn tool(&mut self, out: &mut Vec<Frame>, call: &ToolDelta, vocab: &ToolVocab) {
        let at = self.tools.iter().position(|t| t.key == call.index).unwrap_or_else(|| {
            self.close_open(out);
            let upstream = call.name.as_deref().unwrap_or("");
            let name = vocab.name(upstream);
            // A shortened name keeps the schema of the client, so its arguments need no repair.
            let held = (name != upstream && !vocab.is_shortened(upstream)) || vocab.needs_args_rewrite(upstream);
            let name = or_tool(&name).to_owned();
            let id = safe_tool_id(call.id.as_deref().unwrap_or(""));
            let index = self.start_block(out, json!({ "type": "tool_use", "id": id, "name": name, "input": {} }));
            self.tools.push(AnthropicTool { key: call.index, index, name, closed: false, buffer: String::new(), held });
            self.tools.len() - 1
        });
        let t = &mut self.tools[at];
        if call.args.is_empty() {
            return;
        }
        let mut args = call.args.clone();
        if t.held {
            t.buffer.push_str(&args);
            if !t.buffer.trim_end().ends_with('}') {
                return;
            }
            args = vocab.args(&t.name, &t.buffer);
            if args == t.buffer {
                return;
            }
            t.held = false;
            t.buffer.clear();
        }
        Self::send_delta(out, t.index, json!({ "type": "input_json_delta", "partial_json": args }));
    }

    fn finish(&mut self, out: &mut Vec<Frame>, finish: Option<Finish>, stats: &Stats, vocab: &ToolVocab) {
        self.close_open(out);
        self.close_tools(out, vocab);
        let reason = stop_reason(finish, stats.has_tools || !self.tools.is_empty());
        let delta = json!({ "stop_reason": reason, "stop_sequence": null });
        Self::send(out, "message_delta", json!({ "type": "", "delta": delta, "usage": anthropic_usage(stats) }));
        Self::send(out, "message_stop", json!({ "type": "" }));
    }

    fn error(&mut self, out: &mut Vec<Frame>, message: &str, vocab: &ToolVocab) {
        self.close_open(out);
        self.close_tools(out, vocab);
        Self::send(out, "error", json!({ "type": "", "error": { "type": "api_error", "message": message } }));
    }
}

// --- OpenAI Responses (Codex) ---

fn responses_usage(stats: &Stats) -> Value {
    json!({
        "input_tokens": num(stats.prompt),
        "input_tokens_details": { "cached_tokens": num(stats.cached) },
        "output_tokens": num(stats.completion),
        "output_tokens_details": { "reasoning_tokens": num(stats.reasoning) },
        "total_tokens": num(stats.prompt + stats.completion),
    })
}

fn incomplete_details(finish: Option<Finish>) -> Value {
    match finish {
        Some(Finish::ContentFilter) => json!({ "reason": "content_filter" }),
        Some(Finish::Length) => json!({ "reason": "max_output_tokens" }),
        _ => Value::Null,
    }
}

/// Models often put a real newline inside a JSON string.
fn parse_args_lenient(args: &str) -> Value {
    let first = parse_args(&args.into());
    if first.as_object().is_none_or(|o| o.len() != 1 || !o.contains_key("raw")) {
        return first;
    }
    let mut escaped = String::with_capacity(args.len());
    for c in args.chars() {
        if c < ' ' {
            escaped.push_str(js::to_json(&c.to_string().into()).trim_matches('"'));
        } else {
            escaped.push(c);
        }
    }
    js::parse(escaped.as_bytes()).unwrap_or(first)
}

/// The item of one call in the form that Codex declared its tool. Without `args` the call has only begun.
fn codex_item(meta: Option<&ToolMeta>, id: Option<&str>, call_id: &str, name: &str, args: Option<&str>) -> Value {
    let status = if args.is_some() { "completed" } else { "in_progress" };
    let kind = meta.map_or(ToolKind::Function, |m| m.kind);
    let id = |prefix: &str| id.map_or_else(|| format!("{prefix}_{}", random_id(24)), str::to_owned);
    let mut item = Map::new();
    match kind {
        ToolKind::LocalShell => {
            let a = parse_args_lenient(args.unwrap_or(""));
            let command = match &a["command"] {
                Value::Array(words) => words.iter().map(js::to_string).collect(),
                line if js::truthy(line) => vec!["bash".into(), "-lc".into(), js::to_string(line)],
                _ => Vec::new(),
            };
            return json!({
                "id": id("lsh"), "type": "local_shell_call", "status": status, "call_id": call_id,
                "action": { "type": "exec", "command": command, "timeout_ms": a["timeout_ms"], "working_directory": a["workdir"], "env": null, "user": null },
            });
        }
        ToolKind::Custom => {
            item.insert("id".into(), id("ctc").into());
            item.insert("type".into(), "custom_tool_call".into());
        }
        ToolKind::Function => {
            item.insert("id".into(), id("fc").into());
            item.insert("type".into(), "function_call".into());
        }
    }
    item.insert("status".into(), status.into());
    item.insert("call_id".into(), call_id.into());
    item.insert("name".into(), meta.map_or(or_tool(name), |m| &m.name).into());
    if let Some(namespace) = meta.and_then(|m| m.namespace.as_deref()) {
        item.insert("namespace".into(), namespace.into());
    }
    let args = args.unwrap_or("");
    if kind == ToolKind::Custom {
        let a = parse_args_lenient(args);
        let input = [&a["input"], &a["raw"]].into_iter().find_map(Value::as_str).unwrap_or(args);
        item.insert("input".into(), input.into());
    } else {
        item.insert("arguments".into(), if args.is_empty() && status == "completed" { "{}" } else { args }.into());
    }
    item.into()
}

struct CodexText {
    id: String,
    index: usize,
    text: String,
}

struct CodexTool {
    key: i64,
    id: String,
    call_id: String,
    index: usize,
    name: String,
    args: String,
    done: bool,
}

/// Codex builds its history and runs its tools from `response.output_item.done`, so each item goes through
/// added, delta and done.
struct ResponsesStream {
    model: String,
    id: String,
    created: u64,
    sequence: u64,
    next: usize,
    /// The finished items by output index.
    output: Vec<Value>,
    reasoning: Option<CodexText>,
    message: Option<CodexText>,
    tools: Vec<CodexTool>,
}

impl ResponsesStream {
    fn new(model: &str) -> Self {
        Self {
            model: model.into(),
            id: format!("resp_{}{}", js::now_ms(), random_id(8)),
            created: js::now_ms() / 1000,
            sequence: 0,
            next: 0,
            output: Vec::new(),
            reasoning: None,
            message: None,
            tools: Vec::new(),
        }
    }

    fn send(&mut self, out: &mut Vec<Frame>, event: &'static str, fields: Value) {
        let mut data = Map::from_iter([("type".to_owned(), Value::from(event))]);
        data.extend(if let Value::Object(fields) = fields { fields } else { Map::new() });
        data.insert("sequence_number".into(), self.sequence.into());
        self.sequence += 1;
        out.push(Frame { event: Some(event), data: data.into() });
    }

    fn snapshot(&self, status: &str, extra: Value) -> Value {
        let done: Vec<&Value> = self.output.iter().filter(|i| !i.is_null()).collect();
        let mut response = json!({
            "id": self.id, "object": "response", "created_at": self.created, "model": self.model, "status": status,
            "output": done, "parallel_tool_calls": true, "tool_choice": "auto", "tools": [],
        });
        if let (Some(r), Value::Object(extra)) = (response.as_object_mut(), extra) {
            r.extend(extra);
        }
        response
    }

    fn start(&mut self, out: &mut Vec<Frame>) {
        for event in ["response.created", "response.in_progress"] {
            let response = self.snapshot("in_progress", Value::Null);
            self.send(out, event, json!({ "response": response }));
        }
    }

    fn add_index(&mut self) -> usize {
        self.next += 1;
        self.output.resize(self.next, Value::Null);
        self.next - 1
    }

    fn finish_item(&mut self, out: &mut Vec<Frame>, index: usize, item: Value) {
        self.output[index] = item.clone();
        self.send(out, "response.output_item.done", json!({ "output_index": index, "item": item }));
    }

    fn close_reasoning(&mut self, out: &mut Vec<Frame>) {
        let Some(CodexText { id, index, text }) = self.reasoning.take() else { return };
        let part = json!({ "type": "summary_text", "text": text });
        self.send(out, "response.reasoning_summary_text.done", json!({ "item_id": id, "output_index": index, "summary_index": 0, "text": text }));
        self.send(out, "response.reasoning_summary_part.done", json!({ "item_id": id, "output_index": index, "summary_index": 0, "part": part }));
        self.finish_item(out, index, json!({ "id": id, "type": "reasoning", "summary": [part] }));
    }

    fn close_message(&mut self, out: &mut Vec<Frame>) {
        let Some(CodexText { id, index, text }) = self.message.take() else { return };
        let part = json!({ "type": "output_text", "text": text, "annotations": [] });
        self.send(out, "response.output_text.done", json!({ "item_id": id, "output_index": index, "content_index": 0, "text": text }));
        self.send(out, "response.content_part.done", json!({ "item_id": id, "output_index": index, "content_index": 0, "part": part }));
        self.finish_item(out, index, json!({ "id": id, "type": "message", "status": "completed", "role": "assistant", "content": [part] }));
    }

    fn close_tools(&mut self, out: &mut Vec<Frame>, tools: &Tools) {
        for i in 0..self.tools.len() {
            let t = &mut self.tools[i];
            if std::mem::replace(&mut t.done, true) {
                continue;
            }
            // An empty custom call keeps its empty input; the item gives a function call "{}".
            let args = if t.args.is_empty() { String::new() } else { tools.vocab.args(&t.name, &t.args) };
            let item = codex_item(tools.meta.get(&t.name), Some(&t.id), &t.call_id, &t.name, Some(&args));
            let (id, index) = (t.id.clone(), t.index);
            if item["type"] == "function_call" {
                let arguments = &item["arguments"];
                self.send(out, "response.function_call_arguments.done", json!({ "item_id": id, "output_index": index, "arguments": arguments }));
            }
            self.finish_item(out, index, item);
        }
    }

    fn think(&mut self, out: &mut Vec<Frame>, piece: &str, tools: &Tools) {
        if piece.is_empty() {
            return;
        }
        if self.reasoning.is_none() {
            self.close_message(out);
            self.close_tools(out, tools);
            let (id, index) = (format!("rs_{}", random_id(24)), self.add_index());
            self.send(out, "response.output_item.added", json!({ "output_index": index, "item": { "id": id, "type": "reasoning", "summary": [] } }));
            let part = json!({ "type": "summary_text", "text": "" });
            self.send(out, "response.reasoning_summary_part.added", json!({ "item_id": id, "output_index": index, "summary_index": 0, "part": part }));
            self.reasoning = Some(CodexText { id, index, text: String::new() });
        }
        let r = self.reasoning.as_mut().unwrap();
        r.text.push_str(piece);
        let fields = json!({ "item_id": r.id, "output_index": r.index, "summary_index": 0, "delta": piece });
        self.send(out, "response.reasoning_summary_text.delta", fields);
    }

    fn text(&mut self, out: &mut Vec<Frame>, piece: &str, tools: &Tools) {
        if piece.is_empty() {
            return;
        }
        if self.message.is_none() {
            self.close_reasoning(out);
            self.close_tools(out, tools);
            let (id, index) = (format!("msg_{}", random_id(24)), self.add_index());
            let item = json!({ "id": id, "type": "message", "status": "in_progress", "role": "assistant", "content": [] });
            self.send(out, "response.output_item.added", json!({ "output_index": index, "item": item }));
            let part = json!({ "type": "output_text", "text": "", "annotations": [] });
            self.send(out, "response.content_part.added", json!({ "item_id": id, "output_index": index, "content_index": 0, "part": part }));
            self.message = Some(CodexText { id, index, text: String::new() });
        }
        let m = self.message.as_mut().unwrap();
        m.text.push_str(piece);
        let fields = json!({ "item_id": m.id, "output_index": m.index, "content_index": 0, "delta": piece });
        self.send(out, "response.output_text.delta", fields);
    }

    /// The arguments go out with the finished item, which is what Codex runs. A key that the model misspelt
    /// is known only once the whole object exists.
    fn tool(&mut self, out: &mut Vec<Frame>, call: &ToolDelta, tools: &Tools) {
        let at = self.tools.iter().position(|t| t.key == call.index).unwrap_or_else(|| {
            self.close_reasoning(out);
            self.close_message(out);
            let upstream = call.name.as_deref().unwrap_or("");
            let name = tools.vocab.name(upstream);
            let kind = tools.meta.get(&name).or_else(|| tools.meta.get(upstream)).map_or(ToolKind::Function, |m| m.kind);
            let prefix = match kind {
                ToolKind::Custom => "ctc",
                ToolKind::LocalShell => "lsh",
                ToolKind::Function => "fc",
            };
            let id = format!("{prefix}_{}", random_id(24));
            let call_id = call.id.clone().unwrap_or_else(|| format!("call_{}", random_id(24)));
            let index = self.add_index();
            if kind != ToolKind::LocalShell {
                let item = codex_item(tools.meta.get(&name), Some(&id), &call_id, &name, None);
                self.send(out, "response.output_item.added", json!({ "output_index": index, "item": item }));
            }
            self.tools.push(CodexTool { key: call.index, id, call_id, index, name, args: String::new(), done: false });
            self.tools.len() - 1
        });
        let t = &mut self.tools[at];
        if t.name.is_empty() {
            t.name = call.name.clone().unwrap_or_default();
        }
        if !t.done {
            t.args.push_str(&call.args);
        }
    }

    fn finish(&mut self, out: &mut Vec<Frame>, finish: Option<Finish>, stats: &Stats, tools: &Tools) {
        self.close_reasoning(out);
        self.close_message(out);
        let incomplete = finish.is_some_and(Finish::is_incomplete);
        if incomplete {
            // A done item would run the call. A cut call gets none.
            self.tools.iter_mut().filter(|t| !is_json(&t.args)).for_each(|t| t.done = true);
        }
        self.close_tools(out, tools);
        let extra = json!({ "incomplete_details": incomplete_details(finish), "usage": responses_usage(stats) });
        let response = self.snapshot(if incomplete { "incomplete" } else { "completed" }, extra);
        self.send(out, "response.completed", json!({ "response": response }));
    }
}

// --- Code Assist (Antigravity CLI): Gemini chunks in an envelope, with call ids ---

fn gemini_finish(finish: Option<Finish>) -> &'static str {
    match finish {
        Some(Finish::Length) => "MAX_TOKENS",
        Some(Finish::ContentFilter) => "SAFETY",
        _ => "STOP",
    }
}

fn gemini_usage(stats: &Stats) -> Value {
    let thoughts = stats.reasoning.min(stats.completion);
    let mut usage = json!({ "promptTokenCount": num(stats.prompt), "candidatesTokenCount": num(stats.completion - thoughts) });
    if thoughts > 0.0 {
        usage["thoughtsTokenCount"] = num(thoughts);
    }
    usage["totalTokenCount"] = num(stats.prompt + stats.completion);
    if stats.cached > 0.0 {
        usage["cachedContentTokenCount"] = num(stats.cached);
    }
    usage
}

fn gemini_call(call: &ToolDelta, name: &str, args: &str) -> Value {
    let mut function = Map::new();
    if let Some(id) = &call.id {
        function.insert("id".into(), id.as_str().into());
    }
    function.insert("name".into(), name.into());
    function.insert("args".into(), parse_args(&args.into()));
    let mut part = json!({ "functionCall": function });
    if let Some(signature) = signature_of(call.signature.as_ref(), call.id.as_ref()) {
        part["thoughtSignature"] = signature.into();
    }
    part
}

struct CodeAssistStream {
    model: String,
    trace: String,
    /// Gemini sends whole calls only, so the pieces wait for the end.
    tools: Vec<ToolDelta>,
}

impl CodeAssistStream {
    fn new(model: &str) -> Self {
        Self { model: model.into(), trace: js::random_hex(8), tools: Vec::new() }
    }

    fn envelope(&self, mut response: Value) -> Value {
        response["responseId"] = format!("agy-{}", self.trace).into();
        json!({ "response": response, "traceId": self.trace })
    }

    fn send(&self, out: &mut Vec<Frame>, parts: Vec<Value>, end: Option<(Option<Finish>, &Stats)>) {
        let mut candidate = json!({ "content": { "role": "model", "parts": parts } });
        let mut data = Map::new();
        if let Some((finish, _)) = end {
            candidate["finishReason"] = gemini_finish(finish).into();
        }
        candidate["index"] = 0.into();
        data.insert("candidates".into(), json!([candidate]));
        if let Some((_, stats)) = end {
            data.insert("usageMetadata".into(), gemini_usage(stats));
        }
        data.insert("modelVersion".into(), self.model.as_str().into());
        out.push(Frame { event: None, data: self.envelope(data.into()) });
    }

    fn tool(&mut self, call: &ToolDelta) {
        let Some(own) = self.tools.iter_mut().find(|t| t.index == call.index) else {
            self.tools.push(call.clone());
            return;
        };
        own.id = own.id.take().or_else(|| call.id.clone());
        own.signature = own.signature.take().or_else(|| call.signature.clone());
        own.name = own.name.take().or_else(|| call.name.clone());
        own.args.push_str(&call.args);
    }

    fn finish(&mut self, out: &mut Vec<Frame>, finish: Option<Finish>, stats: &Stats, vocab: &ToolVocab) {
        let call = |t: &ToolDelta| {
            let name = t.name.as_deref()?;
            let args = if t.args.is_empty() { "{}" } else { &t.args };
            Some(gemini_call(t, name, &vocab.args(name, args)))
        };
        let parts = self.tools.iter().filter_map(call).collect();
        self.send(out, parts, Some((finish, stats)));
    }
}

/// Removes the padding keys and keeps the names of the client: see [`ToolVocab`].
pub fn tools_of(ir: &super::ir::Ir, out: super::OutFormat, padded: Vec<(String, Value)>) -> Tools {
    let names: Vec<String> = ir.tool_names().into_iter().map(str::to_owned).collect();
    let vocab = ToolVocab::new(&ir.tools, out != super::OutFormat::Vertex, &names).with_padding(padded);
    Tools { vocab, meta: ir.tool_meta.clone() }
}
