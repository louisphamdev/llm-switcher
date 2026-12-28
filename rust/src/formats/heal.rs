//! Repairs a history that an upstream would refuse.
//!
//! Compression tools and trimming break the pairs of calls and results. Every API here wants each result
//! right after the turn that made the call, and a result for each call.

use std::collections::{HashMap, HashSet, VecDeque};

use serde_json::{Value, json};

use super::ir::{Content, Message, Part, Role};
use super::parse::block_text;
use crate::js::{self, text};

const MISSING_RESULT: &str = "[Tool result unavailable: it was removed from the conversation history]";
/// What the gateway puts in place of a thinking signature it does not have.
pub const PLACEHOLDER_SIGNATURE: &str = "reasoning-sig";
/// Marks the signature of another provider, so it can go back to that provider later.
pub const FOREIGN_SIGNATURE: &str = "lsw1.";

/// A result without its call becomes user text, a call without its result gets a placeholder, and a
/// message between a call and its results (Codex puts notices there) moves after them.
pub fn heal_tool_pairs(messages: &[Message]) -> Vec<Message> {
    let mut h = Healer::default();
    for m in messages {
        match m.role {
            Role::Tool => h.result(m),
            Role::User if !h.open.is_empty() => h.held.push(m.clone()),
            _ => {
                h.flush();
                h.turn(m);
            }
        }
    }
    h.flush();
    h.out
}

#[derive(Default)]
struct Healer {
    out: Vec<Message>,
    /// The calls of the last assistant turn that have no result yet: id and name.
    open: Vec<(String, String)>,
    /// Ids given to calls that came with none, in order.
    unnamed: Vec<String>,
    orphans: Vec<Message>,
    held: Vec<Message>,
    made: usize,
}

impl Healer {
    fn turn(&mut self, m: &Message) {
        let mut m = m.clone();
        if m.role == Role::Assistant && !m.tool_calls.is_empty() {
            self.unnamed.clear();
            m.tool_calls.retain(|c| !c.name.is_empty());
            for c in &mut m.tool_calls {
                let id = c.id.get_or_insert_with(|| {
                    self.made += 1;
                    self.unnamed.push(format!("call_heal_{}", self.made - 1));
                    self.unnamed.last().unwrap().clone()
                });
                match self.open.iter_mut().find(|(open, _)| open == id) {
                    Some((_, name)) => name.clone_from(&c.name),
                    None => self.open.push((id.clone(), c.name.clone())),
                }
            }
        }
        self.out.push(m);
    }

    fn result(&mut self, m: &Message) {
        // A result without an id answers the next call that also had none.
        let is_open = |id: &&String| self.open.iter().any(|(open, _)| open == *id);
        let id = m.tool_call_id.as_ref().or_else(|| self.unnamed.iter().find(is_open));
        match self.open.iter().position(|(open, _)| Some(open) == id) {
            Some(at) => {
                let (id, name) = self.open.remove(at);
                self.out.push(Message { tool_call_id: Some(id), name: m.name.clone().or(Some(name)), ..m.clone() });
                if self.open.is_empty() {
                    self.flush();
                }
            }
            None if self.open.is_empty() => self.out.push(orphan(m)),
            None => self.orphans.push(m.clone()),
        }
    }

    fn flush(&mut self) {
        for (id, name) in self.open.drain(..) {
            self.out.push(Message { tool_call_id: Some(id), name: Some(name), ..Message::text(Role::Tool, MISSING_RESULT.into()) });
        }
        self.out.extend(self.orphans.drain(..).map(|m| orphan(&m)));
        self.out.append(&mut self.held);
    }
}

fn orphan(m: &Message) -> Message {
    let label = m.tool_call_id.as_ref().map(|id| format!(" ({id})")).unwrap_or_default();
    let body = format!("[Tool Result{label}]: {}", m.result_text());
    if m.images.is_empty() {
        return Message::text(Role::User, body);
    }
    let parts = std::iter::once(Part::Text(body)).chain(m.images.iter().cloned().map(Part::Image)).collect();
    Message { content: Some(Content::Parts(parts)), ..Message::default() }
}

/// Anthropic takes ids of letters, digits, `_` and `-` only (Kimi sends `functions.Read:0`). The same id
/// must give the same result each time, and the hash keeps `a.b` and `a:b` apart.
pub fn safe_tool_id(id: &str) -> String {
    if id.is_empty() {
        return format!("toolu_{}", js::random_id(24));
    }
    let safe = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    if id.chars().all(safe) {
        return id.to_owned();
    }
    let mut hash = 0x811c_9dc5_u32;
    let mut out = String::with_capacity(id.len() + 8);
    for c in id.chars() {
        for unit in c.encode_utf16(&mut [0; 2]) {
            hash = (hash ^ u32::from(*unit)).wrapping_mul(0x0100_0193);
            out.push(if safe(c) { c } else { '_' });
        }
    }
    format!("{out}_{}", base36(hash))
}

fn base36(mut n: u32) -> String {
    let mut digits = Vec::new();
    loop {
        digits.push(char::from_digit(n % 36, 36).unwrap());
        n /= 36;
        if n == 0 {
            return digits.iter().rev().collect();
        }
    }
}

fn blocks_of(content: &Value) -> Vec<&Value> {
    content.as_array().into_iter().flatten().filter(|b| js::truthy(b)).collect()
}

fn is(block: &Value, kind: &str) -> bool {
    text(&block["type"]) == kind
}

/// With thinking on, a turn that continues a tool loop must start with a thinking block.
pub fn ends_in_unsigned_tool_loop(messages: &[Value]) -> bool {
    let [.., assistant, user] = messages else { return false };
    let first = match &assistant["content"] {
        Value::String(s) => (!s.is_empty()).then_some("text"),
        blocks => blocks_of(blocks).first().map(|b| text(&b["type"])),
    };
    user["role"] == "user"
        && assistant["role"] == "assistant"
        && blocks_of(&user["content"]).iter().any(|b| is(b, "tool_result"))
        && first.is_some_and(|kind| kind != "thinking" && kind != "redacted_thinking")
}

/// Anthropic refuses a text block with nothing to read.
fn is_blank(block: &Value) -> bool {
    is(block, "text") && text(&block["text"]).trim().is_empty()
}

fn is_gateway_signature(signature: &Value) -> bool {
    !js::truthy(signature) || signature == PLACEHOLDER_SIGNATURE || text(signature).starts_with(FOREIGN_SIGNATURE)
}

fn into_blocks(content: Value) -> Vec<Value> {
    match content {
        Value::String(s) if !s.is_empty() => vec![json!({ "type": "text", "text": s })],
        Value::Array(blocks) => blocks.into_iter().filter(js::truthy).collect(),
        _ => Vec::new(),
    }
}

fn empty_turn() -> Value {
    json!({ "role": "user", "content": [{ "type": "text", "text": "(empty)" }] })
}

fn missing_result(id: &str) -> Value {
    json!({ "type": "tool_result", "tool_use_id": id, "content": MISSING_RESULT })
}

fn result_as_text(block: &Value) -> Value {
    let body = match &block["content"] {
        Value::String(s) => s.clone(),
        Value::Array(parts) => {
            let lines: Vec<String> = parts
                .iter()
                .map(|x| match text(&x["type"]) {
                    "text" => text(&x["text"]).to_owned(),
                    "image" => "[image omitted]".into(),
                    _ => block_text(x),
                })
                .collect();
            lines.join("\n")
        }
        other if js::truthy(other) => js::to_json(other),
        _ => String::new(),
    };
    let id = &block["tool_use_id"];
    let label = if js::truthy(id) { format!(" ({})", js::to_string(id)) } else { String::new() };
    json!({ "type": "text", "text": format!("[Tool Result{label}]: {body}") })
}

/// What [`heal_anthropic`] did. The notes are for the log.
#[derive(Default, Debug, PartialEq, Eq)]
pub struct Healed {
    pub changed: bool,
    pub notes: Vec<&'static str>,
}

impl Healed {
    fn note(&mut self, note: &'static str) {
        self.changed = true;
        if !self.notes.contains(&note) {
            self.notes.push(note);
        }
    }
}

/// The Anthropic to Anthropic route keeps the payload as it is, for the thinking signatures and
/// cache_control. This changes only what the API is sure to refuse.
pub fn heal_anthropic(payload: &mut Value) -> Healed {
    let mut healed = Healed::default();
    let Some(messages) = payload.get_mut("messages").and_then(Value::as_array_mut).map(std::mem::take) else { return healed };
    let messages = fold_system(messages, &mut healed);
    heal_system(payload, &mut healed);
    let mut messages = clean_turns(messages, &mut healed);
    rename_repeated_ids(&mut messages, &mut healed);
    let messages = pair_results(messages, &mut healed);
    let thinks = js::truthy(&payload["thinking"]["type"]) && payload["thinking"]["type"] != "disabled";
    if thinks && ends_in_unsigned_tool_loop(&messages) {
        payload.as_object_mut().unwrap().shift_remove("thinking");
        healed.note("disabled thinking: last assistant turn has no valid thinking block");
    }
    payload["messages"] = messages.into();
    healed
}

/// Messages has no system role. The text becomes a user turn in the same place, so it never passes an
/// assistant turn.
fn fold_system(messages: Vec<Value>, healed: &mut Healed) -> Vec<Value> {
    let mut out = Vec::with_capacity(messages.len());
    let (mut folded, mut dropped) = (false, false);
    for m in messages {
        match text(&m["role"]) {
            "system" => {
                let blocks = into_blocks(m["content"].clone());
                let kept: Vec<&str> = blocks.iter().filter(|b| is(b, "text") && !is_blank(b)).map(|b| text(&b["text"])).collect();
                dropped |= kept.is_empty() || kept.len() != blocks.len();
                if !kept.is_empty() {
                    folded = true;
                    out.push(json!({ "role": "user", "content": [{ "type": "text", "text": format!("[system] {}", kept.join("\n")) }] }));
                }
            }
            "user" | "assistant" => out.push(m),
            _ => healed.changed = true,
        }
    }
    if folded {
        healed.note("folded system messages into user turns");
    }
    if dropped {
        healed.note("dropped system content with no text");
    }
    out
}

fn heal_system(payload: &mut Value, healed: &mut Healed) {
    let Some(body) = payload.as_object_mut() else { return };
    let empty = match body.get_mut("system") {
        Some(Value::Array(blocks)) => {
            let before = blocks.len();
            blocks.retain(|b| !is_blank(b));
            if blocks.len() != before {
                healed.note("dropped empty text blocks");
            }
            blocks.is_empty()
        }
        Some(Value::String(s)) => s.trim().is_empty(),
        _ => false,
    };
    if empty {
        body.shift_remove("system");
        healed.changed = true;
    }
}

/// Drops thinking blocks that Anthropic did not sign and empty text, rewrites foreign tool ids, and merges
/// user turns, so a result in a later turn still finds its call.
fn clean_turns(messages: Vec<Value>, healed: &mut Healed) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::with_capacity(messages.len());
    let mut emptied_user = false;
    let ends_with_user = |out: &[Value]| out.last().is_some_and(|m| m["role"] == "user");
    for mut m in messages {
        let assistant = m["role"] == "assistant";
        if let Some(Value::Array(blocks)) = m.get_mut("content") {
            let before = blocks.len();
            if assistant {
                blocks.retain(|b| !(is(b, "thinking") && is_gateway_signature(&b["signature"])));
                if blocks.len() != before {
                    healed.note("stripped placeholder-signed thinking blocks");
                }
            }
            let before = blocks.len();
            blocks.retain(|b| !is_blank(b));
            if blocks.len() != before {
                healed.note("dropped empty text blocks");
            }
            for b in blocks {
                let key = if is(b, "tool_use") { "id" } else if is(b, "tool_result") { "tool_use_id" } else { continue };
                let id = text(&b[key]);
                if !id.is_empty() {
                    let safe = safe_tool_id(id);
                    if safe != id {
                        b[key] = safe.into();
                        healed.note("sanitized foreign tool ids");
                    }
                }
            }
        }
        let empty = match &m["content"] {
            Value::String(s) => s.trim().is_empty(),
            blocks => blocks_of(blocks).is_empty(),
        };
        if empty {
            // An emptied user turn still holds its place between two assistant turns, or at the end.
            healed.changed = true;
            emptied_user |= !assistant;
            continue;
        }
        if emptied_user && assistant && !ends_with_user(&out) {
            out.push(empty_turn());
        }
        emptied_user = false;
        if !assistant && ends_with_user(&out) {
            let last = out.last_mut().unwrap();
            let mut merged = into_blocks(last["content"].take());
            merged.extend(into_blocks(m["content"].take()));
            last["content"] = merged.into();
            healed.changed = true;
            continue;
        }
        out.push(m);
    }
    if emptied_user && !ends_with_user(&out) {
        out.push(empty_turn());
    }
    out
}

fn call_ids(message: &Value) -> Vec<String> {
    blocks_of(&message["content"]).into_iter().filter(|b| is(b, "tool_use")).filter_map(|b| js::non_empty(&b["id"])).collect()
}

/// Kimi uses an id again (`functions.Bash:0`), which Anthropic refuses. A later use gets a suffix, and so
/// does its result in the next turn.
fn rename_repeated_ids(messages: &mut [Value], healed: &mut Healed) {
    let mut all: HashSet<String> = messages.iter().flat_map(call_ids).collect();
    let mut used: HashSet<String> = HashSet::new();
    for i in 0..messages.len() {
        if messages[i]["role"] != "assistant" {
            continue;
        }
        let mut new_ids: HashMap<String, VecDeque<String>> = HashMap::new();
        let mut renamed = false;
        for b in messages[i].get_mut("content").and_then(Value::as_array_mut).into_iter().flatten().filter(|b| is(b, "tool_use")) {
            let Some(old) = js::non_empty(&b["id"]) else { continue };
            let mut id = old.clone();
            if used.contains(&id) {
                id = (2..).map(|n| format!("{old}_{n}")).find(|c| !all.contains(c)).unwrap();
                all.insert(id.clone());
                b["id"] = id.as_str().into();
                renamed = true;
            }
            used.insert(id.clone());
            new_ids.entry(old).or_default().push_back(id);
        }
        if !renamed {
            continue;
        }
        healed.note("deduplicated repeated tool_use ids");
        let next = messages.get_mut(i + 1).filter(|m| m["role"] == "user");
        for b in next.and_then(|m| m.get_mut("content")).and_then(Value::as_array_mut).into_iter().flatten().filter(|b| is(b, "tool_result")) {
            if let Some(id) = new_ids.get_mut(text(&b["tool_use_id"])).and_then(VecDeque::pop_front) {
                b["tool_use_id"] = id.into();
            }
        }
    }
}

/// Each result goes to the front of the turn after its call. A call without one gets a placeholder, and a
/// result without a call becomes text.
fn pair_results(messages: Vec<Value>, healed: &mut Healed) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::with_capacity(messages.len());
    let mut pending: Vec<String> = Vec::new();
    for mut m in messages {
        if m["role"] == "assistant" {
            if !pending.is_empty() {
                out.push(json!({ "role": "user", "content": pending.iter().map(|id| missing_result(id)).collect::<Vec<_>>() }));
                healed.note("added placeholder tool_result");
            }
            pending = call_ids(&m);
            out.push(m);
            continue;
        }
        let open = std::mem::take(&mut pending);
        if open.is_empty() && !blocks_of(&m["content"]).iter().any(|b| is(b, "tool_result")) {
            out.push(m);
            continue;
        }
        let blocks = into_blocks(m["content"].clone());
        let mut results: HashMap<String, Value> = HashMap::new();
        let mut order: Vec<Option<String>> = Vec::with_capacity(blocks.len());
        let mut rest = Vec::new();
        let mut converted = false;
        for b in blocks {
            let id = text(&b["tool_use_id"]).to_owned();
            if !is(&b, "tool_result") {
                order.push(None);
                rest.push(b);
            } else if open.contains(&id) && !results.contains_key(&id) {
                order.push(Some(id.clone()));
                results.insert(id, b);
            } else {
                healed.note("converted orphaned tool_result to text");
                converted = true;
                order.push(None);
                rest.push(result_as_text(&b));
            }
        }
        if open.iter().any(|id| !results.contains_key(id)) {
            healed.note("added placeholder tool_result");
        }
        let in_place = !converted && order.iter().take(open.len()).map(Option::as_ref).eq(open.iter().map(Some)) && order.len() == open.len() + rest.len();
        if !in_place {
            healed.note("normalized tool_result placement");
        }
        let mut content: Vec<Value> = open.iter().map(|id| results.remove(id).unwrap_or_else(|| missing_result(id))).collect();
        content.extend(rest);
        m["content"] = if content.is_empty() { empty_turn()["content"].take() } else { content.into() };
        out.push(m);
    }
    if !pending.is_empty() {
        out.push(json!({ "role": "user", "content": pending.iter().map(|id| missing_result(id)).collect::<Vec<_>>() }));
        healed.note("added placeholder tool_result");
    }
    out
}

/// The tokens of a request, for an upstream that cannot count them.
pub fn estimate_tokens(payload: &Value) -> usize {
    fn walk(v: &Value, chars: &mut usize, images: &mut usize) {
        match v {
            Value::String(s) => *chars += js::len16(s),
            Value::Array(items) => items.iter().for_each(|x| walk(x, chars, images)),
            Value::Object(_) if matches!(text(&v["type"]), "image" | "image_url" | "document") => *images += 1,
            Value::Object(o) => {
                o.iter().filter(|(k, _)| !matches!(k.as_str(), "data" | "cache_control")).for_each(|(_, x)| walk(x, chars, images));
            }
            _ => {}
        }
    }
    let (mut chars, mut images) = (0, 0);
    for key in ["system", "messages", "tools"] {
        walk(&payload[key], &mut chars, &mut images);
    }
    chars.div_ceil(4) + images * 1600
}
