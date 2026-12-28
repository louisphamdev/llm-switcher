//! Upstream answer, streamed or whole, to one kind of event.

use std::collections::HashMap;

use serde_json::Value;

use super::ir::stringify_args;
use super::{OutFormat, signatures};
use crate::js::{self, first, first_truthy, non_empty, number, text, truthy};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Finish {
    Stop,
    Length,
    ToolCalls,
    ContentFilter,
}

impl Finish {
    /// A cut-off or blocked answer wins over its tool calls: half a call must not reach the client as whole.
    pub fn is_incomplete(self) -> bool {
        matches!(self, Self::Length | Self::ContentFilter)
    }

    /// `None` when the upstream gave up on a tool call. As a stop the client would see a silent, empty turn.
    fn from_upstream(reason: &str) -> Option<Self> {
        Some(match reason.to_lowercase().as_str() {
            "length" | "max_tokens" | "max_output_tokens" => Self::Length,
            "tool_calls" | "tool_call" | "function_call" | "function_calls" | "tool_use" => Self::ToolCalls,
            "content_filter" | "safety" | "refusal" | "recitation" | "language" | "blocklist" | "prohibited_content" | "spii" => Self::ContentFilter,
            "malformed_function_call" => return None,
            _ => Self::Stop,
        })
    }
}

/// `prompt` holds all input tokens, with the ones read from the cache.
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub struct Usage {
    pub prompt: f64,
    pub completion: f64,
    pub cached: f64,
    pub reasoning: f64,
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct ToolDelta {
    pub index: i64,
    pub id: Option<String>,
    pub name: Option<String>,
    pub args: String,
    pub signature: Option<String>,
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct Event {
    pub thinking: Vec<String>,
    pub text: Vec<String>,
    pub tools: Vec<ToolDelta>,
    pub finish: Option<Finish>,
    pub usage: Usage,
    pub signature: Option<String>,
    pub error: Option<String>,
}

const REASONING_KEYS: [&str; 10] = [
    "reasoning_content", "reasoning", "thinking", "thought", "thinking_content", "thinking_text", "reasoning_text", "chain_of_thought", "cot",
    "rationale",
];
const TEXT_KEYS: [&str; 9] = ["text", "answer", "output", "response", "completion", "generated_text", "result", "message_text", "reply"];

/// Gemini parts.
#[derive(Default)]
struct Parts {
    thinking: Vec<String>,
    text: Vec<String>,
    tools: Vec<ToolDelta>,
    signature: Option<String>,
}

fn split_parts(parts: &[Value]) -> Parts {
    let mut out = Parts::default();
    for p in parts {
        if p.is_string() {
            out.text.extend(non_empty(p));
            continue;
        }
        let signature = non_empty(first(p, &["thoughtSignature", "thought_signature"]));
        if let Some(t) = non_empty(&p["text"]) {
            if p["thought"] == true { out.thinking.push(t) } else { out.text.push(t) }
        }
        let call = first_truthy(p, &["functionCall", "function_call"]);
        if call.is_object() {
            let args = if call.get("args").is_some() { &call["args"] } else { &call["arguments"] };
            out.tools.push(ToolDelta {
                index: out.tools.len() as i64,
                id: non_empty(&p["id"]).or_else(|| non_empty(&call["id"])),
                name: non_empty(&call["name"]),
                args: stringify_args(args),
                signature,
            });
        } else if out.signature.is_none() {
            // Gemini 3 can put the signature on an empty text part of the last chunk.
            out.signature = signature;
        }
    }
    out
}

fn parts_of(node: &Value) -> Option<&[Value]> {
    let own = &node["parts"];
    if truthy(own) { own } else { &node["content"]["parts"] }.as_array().map(Vec::as_slice)
}

fn reasoning(node: &Value) -> Option<(String, Option<String>)> {
    let said = |v: &Value, keys: &[&str]| non_empty(if v.is_string() { v } else { first(v, keys) });
    let mut texts: Vec<String> = Vec::new();
    for key in REASONING_KEYS {
        match &node[key] {
            Value::Array(items) => texts.extend(items.iter().filter_map(|x| said(x, &["text", "content", "summary"]))),
            v => texts.extend(said(v, &["text", "content"])),
        }
        if !texts.is_empty() {
            break;
        }
    }
    let mut signature = None;
    if texts.is_empty() {
        for d in first_truthy(node, &["reasoning_details", "reasoningDetails"]).as_array().into_iter().flatten() {
            texts.extend(said(d, &["text", "content", "summary"]));
            signature = signature.or_else(|| non_empty(&d["signature"]));
        }
    }
    if let Some(parts) = parts_of(node).map(split_parts) {
        // The same thought can come in both places.
        if texts.is_empty() {
            texts = parts.thinking;
        }
        signature = signature.or(parts.signature);
    }
    let signature = signature.or_else(|| non_empty(first(node, &["thoughtSignature", "thought_signature", "signature"])));
    let all = texts.concat();
    (!all.is_empty()).then_some((all, signature))
}

fn answer_text(node: &Value) -> String {
    match &node["content"] {
        Value::Null => TEXT_KEYS.iter().find_map(|k| non_empty(&node[*k])).unwrap_or_default(),
        Value::Array(parts) => split_parts(parts).text.join("\n"),
        content @ Value::Object(_) => match content["parts"].as_array() {
            Some(parts) => split_parts(parts).text.concat(),
            None => text(&content["text"]).to_owned(),
        },
        scalar => js::to_string(scalar),
    }
}

fn tool_call(call: &Value, position: usize) -> Option<ToolDelta> {
    let function = &call["function"];
    let name = non_empty(&function["name"]).or_else(|| non_empty(&call["name"]));
    let args = match first(function, &["arguments", "args"]) {
        Value::Null => first(call, &["args", "arguments", "input"]),
        own => own,
    };
    // The chunks of a streamed call after the first one carry an index and arguments only.
    if name.is_none() && (args.is_null() || args == "") {
        return None;
    }
    // The first chunk of a streamed call has a name and no arguments yet. "{}" there would stand in front
    // of the pieces that follow. A call with an index is a stream chunk.
    let opening = args.is_null() && call["index"].is_number() && function.is_object();
    Some(ToolDelta {
        index: call["index"].as_f64().map_or(position as i64, |i| i as i64),
        id: non_empty(&call["id"]).or_else(|| non_empty(&function["id"])),
        name,
        args: if opening { String::new() } else { stringify_args(args) },
        signature: non_empty(&call["extra_content"]["google"]["thought_signature"]),
    })
}

fn tool_calls(node: &Value) -> Vec<ToolDelta> {
    for key in ["tool_calls", "toolCalls", "tools_called", "function_calls"] {
        if let Some(calls) = node[key].as_array().filter(|c| !c.is_empty()) {
            return calls.iter().enumerate().filter_map(|(i, c)| tool_call(c, i)).collect();
        }
    }
    let single = first_truthy(node, &["function_call", "functionCall"]);
    if single.is_object() {
        return tool_call(&serde_json::json!({ "function": single, "id": node["id"] }), 0).into_iter().collect();
    }
    parts_of(node).map(|p| split_parts(p).tools).unwrap_or_default().into_iter().filter(|t| t.name.is_some()).collect()
}

fn largest_first(values: &[&Value]) -> f64 {
    values.iter().map(|v| number(v)).find(|n| *n > 0.0).unwrap_or(0.0)
}

/// Each API puts the reasoning tokens in another place, and they are most of the cost of a thinking model.
fn chat_usage(u: &Value) -> Usage {
    let input = &u["prompt_tokens_details"];
    let own = &u["completion_tokens_details"];
    let output = if own.is_object() { own } else { &u["output_tokens_details"] };
    // Gemini counts the thoughts apart from the candidates. Every other API counts them in the output.
    let gemini = Value::from(number(&u["candidatesTokenCount"]) + number(&u["thoughtsTokenCount"]));
    Usage {
        prompt: largest_first(&[&u["prompt_tokens"], &u["input_tokens"], &u["promptTokenCount"], &u["inputTokens"]]),
        completion: largest_first(&[&u["completion_tokens"], &u["output_tokens"], &gemini, &u["outputTokens"]]),
        cached: largest_first(&[
            &input["cached_tokens"], &u["cached_tokens"], &u["cachedContentTokenCount"], &u["cached_content_token_count"], &u["cache_read_input_tokens"],
        ]),
        reasoning: largest_first(&[&output["reasoning_tokens"], &output["thinking_tokens"], &u["thoughtsTokenCount"], &u["reasoning_tokens"]]),
    }
}

fn anthropic_usage(u: &Value) -> Usage {
    let cached = number(&u["cache_read_input_tokens"]);
    Usage {
        prompt: number(&u["input_tokens"]) + cached + number(&u["cache_creation_input_tokens"]),
        completion: number(&u["output_tokens"]),
        cached,
        reasoning: number(first_truthy(&u["output_tokens_details"], &["thinking_tokens", "reasoning_tokens"])),
    }
}

fn error_of(answer: &Value) -> Option<String> {
    let error = &answer["error"];
    let explicit = answer["type"] == "error";
    if !explicit && (!(error.is_object() || error.is_array()) || truthy(&answer["choices"]) || truthy(&answer["candidates"])) {
        return None;
    }
    let message = &error["message"];
    Some(if truthy(message) { js::to_string(message) } else { js::to_json(if truthy(error) { error } else { answer }) })
}

fn anthropic_event(m: &Value) -> Event {
    let mut ev = Event::default();
    let index = m["index"].as_i64().unwrap_or(0);
    match text(&m["type"]) {
        "content_block_delta" => {
            let d = &m["delta"];
            match text(&d["type"]) {
                "thinking_delta" => ev.thinking.extend(non_empty(&d["thinking"])),
                "text_delta" => ev.text.extend(non_empty(&d["text"])),
                "signature_delta" => ev.signature = non_empty(&d["signature"]),
                "input_json_delta" => ev.tools.extend(non_empty(&d["partial_json"]).map(|args| ToolDelta { index, args, ..ToolDelta::default() })),
                _ => {}
            }
        }
        "content_block_start" => {
            let b = &m["content_block"];
            match text(&b["type"]) {
                "tool_use" => ev.tools.push(ToolDelta { index, id: non_empty(&b["id"]), name: non_empty(&b["name"]), ..ToolDelta::default() }),
                "thinking" => ev.thinking.extend(non_empty(&b["thinking"])),
                "text" => ev.text.extend(non_empty(&b["text"])),
                _ => {}
            }
        }
        "message_start" => ev.usage = anthropic_usage(&m["message"]["usage"]),
        "message_delta" => {
            ev.finish = non_empty(&m["delta"]["stop_reason"]).and_then(|r| Finish::from_upstream(&r));
            ev.usage = anthropic_usage(&m["usage"]);
        }
        "message" => {
            for b in m["content"].as_array().into_iter().flatten() {
                match text(&b["type"]) {
                    "thinking" => {
                        if let Some(t) = non_empty(&b["thinking"]) {
                            ev.thinking.push(t);
                            ev.signature = ev.signature.or_else(|| non_empty(&b["signature"]));
                        }
                    }
                    "text" => ev.text.extend(non_empty(&b["text"])),
                    "tool_use" => ev.tools.push(ToolDelta {
                        index: ev.tools.len() as i64,
                        id: non_empty(&b["id"]),
                        name: non_empty(&b["name"]),
                        args: stringify_args(&b["input"]),
                        signature: None,
                    }),
                    _ => {}
                }
            }
            ev.finish = non_empty(&m["stop_reason"]).and_then(|r| Finish::from_upstream(&r));
            ev.usage = anthropic_usage(&m["usage"]);
        }
        _ => {}
    }
    ev
}

fn choice_of(answer: &Value) -> &Value {
    ["choices", "candidates", "outputs", "results", "messages"]
        .iter()
        .map(|k| &answer[*k][0])
        .find(|c| c.is_object() || c.is_array())
        .unwrap_or(&Value::Null)
}

/// One OpenAI Chat or Vertex chunk, or a whole answer: both have one shape.
fn chat_event(answer: &Value, vertex: bool) -> Event {
    // The last chunk of OpenAI has the usage and no choice.
    let mut ev = Event { usage: chat_usage(first(answer, &["usage", "usageMetadata"])), ..Event::default() };
    let choice = choice_of(answer);
    let delta = first(choice, &["delta", "message"]);
    let node = if delta.is_object() {
        delta
    } else if !choice.is_null() {
        choice
    } else if vertex {
        answer
    } else {
        return ev;
    };
    if let Some((thinking, signature)) = reasoning(node) {
        ev.thinking.push(thinking);
        ev.signature = signature;
    }
    ev.text.extend(Some(answer_text(node)).filter(|t| !t.is_empty()));
    ev.tools = tool_calls(node);
    let reasons = [
        &choice["finish_reason"], &choice["finishReason"], &answer["finishReason"], &answer["finish_reason"], &answer["stop_reason"],
        &choice["stop_reason"],
    ];
    if let Some(reason) = reasons.into_iter().find(|r| !r.is_null()).and_then(non_empty) {
        ev.finish = Finish::from_upstream(&reason);
        if ev.finish.is_none() {
            ev.error = Some(format!("Upstream finished with {reason}"));
        }
    } else if answer["done"] == true || choice["done"] == true {
        ev.finish = Some(Finish::Stop);
    }
    ev
}

/// The state of one answer. It numbers the calls 0, 1, 2: Vertex sends whole calls without an index,
/// Anthropic counts all blocks, and some providers leave the index out and send ids that differ.
pub struct Normalizer {
    format: OutFormat,
    slots: HashMap<i64, (i64, Option<String>)>,
    next: i64,
}

impl Normalizer {
    pub fn new(format: OutFormat) -> Self {
        Self { format, slots: HashMap::new(), next: 0 }
    }

    pub fn read(&mut self, answer: &Value) -> Event {
        if !answer.is_object() {
            return Event::default();
        }
        if let Some(error) = error_of(answer) {
            return Event { error: Some(error), ..Event::default() };
        }
        let mut ev = match self.format {
            OutFormat::Anthropic => anthropic_event(answer),
            format => chat_event(answer, format == OutFormat::Vertex),
        };
        for call in &mut ev.tools {
            self.number(call);
        }
        ev
    }

    fn number(&mut self, call: &mut ToolDelta) {
        let signature = call.signature.as_deref().unwrap_or("");
        if self.format == OutFormat::Vertex {
            call.index = self.next;
            self.next += 1;
            // The client sends this id back, and the signature is found by it.
            let id = call.id.get_or_insert_with(|| format!("call_{}", js::random_id(24)));
            signatures::remember(id, signature);
            return;
        }
        let slot = self.slots.get(&call.index);
        if slot.is_none_or(|(_, id)| call.id.is_some() && id.is_some() && call.id != *id) {
            self.slots.insert(call.index, (self.next, call.id.clone()));
            call.index = self.next;
            self.next += 1;
            signatures::remember(call.id.as_deref().unwrap_or(""), signature);
        } else if let Some((index, id)) = self.slots.get_mut(&call.index) {
            if id.is_none() {
                id.clone_from(&call.id);
            }
            call.index = *index;
            signatures::remember(call.id.as_ref().or(id.as_ref()).map_or("", String::as_str), signature);
        }
    }
}

/// The whole answer of an upstream, and the token count of a stream.
#[derive(Default, Debug)]
pub struct Collector {
    pub thinking: String,
    pub text: String,
    pub tools: Vec<ToolDelta>,
    pub finish: Option<Finish>,
    pub signature: Option<String>,
    pub error: Option<String>,
    pub prompt: f64,
    pub cached: f64,
    pub reasoning: f64,
    completion_max: f64,
    completion_sum: f64,
    chars: usize,
}

impl Collector {
    pub fn add(&mut self, ev: &Event) {
        for t in &ev.thinking {
            self.thinking.push_str(t);
            self.chars += js::len16(t);
        }
        for t in &ev.text {
            self.text.push_str(t);
            self.chars += js::len16(t);
        }
        if self.signature.is_none() {
            self.signature.clone_from(&ev.signature);
        }
        for call in &ev.tools {
            let at = self.tools.iter().position(|t| t.index == call.index).unwrap_or_else(|| {
                self.tools.push(ToolDelta { index: call.index, ..ToolDelta::default() });
                self.tools.len() - 1
            });
            let own = &mut self.tools[at];
            own.id = own.id.take().or_else(|| call.id.clone());
            own.signature = own.signature.take().or_else(|| call.signature.clone());
            if own.name.as_deref().is_none_or(|n| n == "tool") && call.name.is_some() {
                own.name.clone_from(&call.name);
            }
            own.args.push_str(&call.args);
            self.chars += js::len16(&call.args);
        }
        self.finish = ev.finish.or(self.finish);
        if ev.error.is_some() {
            self.error.clone_from(&ev.error);
        }
        self.completion_max = self.completion_max.max(ev.usage.completion);
        self.completion_sum += ev.usage.completion;
        self.prompt = self.prompt.max(ev.usage.prompt);
        self.cached = self.cached.max(ev.usage.cached);
        self.reasoning = self.reasoning.max(ev.usage.reasoning);
    }

    /// Anthropic and Vertex repeat a running total and OpenAI sends one number at the end: the largest is
    /// the answer. Qwen and Zai on Cloudflare send 1 for each token, so a largest number far below the text
    /// that came is no total, and the sum is. Without any number: about 4 characters for each token.
    pub fn completion(&self) -> f64 {
        let estimate = self.chars.div_ceil(4) as f64;
        if self.completion_max <= 0.0 {
            estimate
        } else if self.completion_sum > self.completion_max && self.completion_max * 4.0 < estimate {
            self.completion_sum
        } else {
            self.completion_max
        }
    }
}

const THINK_TAGS: [&str; 4] = ["<think>", "</think>", "<thinking>", "</thinking>"];

/// Splits `<think>` text from the answer. Many open models write it so. A tag can come in two chunks.
#[derive(Default)]
pub struct ThinkSplitter {
    carry: String,
    thinking: bool,
}

impl ThinkSplitter {
    /// Calls `emit` with each piece and with whether the piece is thinking.
    pub fn push(&mut self, chunk: &str, mut emit: impl FnMut(bool, &str)) {
        let mut buffer = std::mem::take(&mut self.carry);
        buffer.push_str(chunk);
        if let Some(at) = buffer.rfind('<') {
            let tail = buffer[at..].to_lowercase();
            if THINK_TAGS.iter().any(|t| t.starts_with(&tail) && *t != tail) {
                self.carry = buffer.split_off(at);
            }
        }
        let mut rest = buffer.as_str();
        let mut from = 0;
        while let Some(at) = rest[from..].find('<').map(|i| i + from) {
            let Some(tag) = THINK_TAGS.iter().find(|t| rest[at..].get(..t.len()).is_some_and(|s| s.eq_ignore_ascii_case(t))) else {
                from = at + 1;
                continue;
            };
            if at > 0 {
                emit(self.thinking, &rest[..at]);
            }
            self.thinking = !tag.starts_with("</");
            rest = &rest[at + tag.len()..];
            from = 0;
        }
        if !rest.is_empty() {
            emit(self.thinking, rest);
        }
    }

    pub fn flush(&mut self, mut emit: impl FnMut(bool, &str)) {
        let carry = std::mem::take(&mut self.carry);
        if !carry.is_empty() {
            emit(self.thinking, &carry);
        }
    }
}

/// The thinking and the answer of a whole text.
pub fn split_think_tags(text: &str) -> (String, String) {
    let (mut thinking, mut answer) = (String::new(), String::new());
    let mut splitter = ThinkSplitter::default();
    let mut take = |is_thinking: bool, piece: &str| if is_thinking { thinking.push_str(piece) } else { answer.push_str(piece) };
    splitter.push(text, &mut take);
    splitter.flush(&mut take);
    (thinking, answer)
}
