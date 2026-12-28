//! Client request to IR.

use std::collections::{HashMap, HashSet, VecDeque};

use serde_json::{Value, json};

use super::effort;
use super::ir::{Content, Ir, Message, Part, ResponseFormat, ResultPart, Role, Thinking, ThinkingKind, Tool, ToolCall, ToolChoice, ToolKind, ToolMeta, parse_args};
use super::{ClientFormat, schema, signatures};
use crate::compaction;
use crate::js::{self, first, first_truthy, non_empty, text, truthy};
use crate::toolvocab::sanitize_tool_name;

/// `allow_opaque_compaction`: note a compaction item of OpenAI in the IR; without it such an item is an error.
pub fn parse(format: ClientFormat, payload: &Value, allow_opaque_compaction: bool) -> Result<Ir, String> {
    match format {
        ClientFormat::Anthropic => anthropic(payload),
        ClientFormat::Responses => responses(payload, allow_opaque_compaction),
        ClientFormat::CodeAssist => Ok(code_assist(payload)),
    }
}

fn items(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}

fn join_blocks(a: &str, b: &str) -> String {
    if a.is_empty() { b.to_owned() } else { format!("{a}\n\n{b}") }
}

fn join_lines<'a>(lines: impl IntoIterator<Item = &'a str>) -> String {
    lines.into_iter().collect::<Vec<_>>().join("\n")
}

/// Text parts alone are one text; an image keeps the parts apart.
fn content_of(parts: Vec<Part>) -> Content {
    let texts: Option<Vec<&str>> = parts.iter().map(|p| if let Part::Text(t) = p { Some(t.as_str()) } else { None }).collect();
    match texts {
        Some(texts) => Content::Text(texts.join("\n")),
        None => Content::Parts(parts),
    }
}

fn response_format(f: &Value) -> Option<ResponseFormat> {
    match text(&f["type"]) {
        "json_object" => Some(ResponseFormat::JsonObject),
        "json_schema" if f["schema"].is_object() || f["schema"].is_array() => {
            Some(ResponseFormat::JsonSchema { name: non_empty(&f["name"]), schema: f["schema"].clone(), strict: f["strict"].as_bool() })
        }
        "json_schema" => Some(ResponseFormat::JsonObject),
        _ => None,
    }
}

/// Anthropic refuses an empty stop string, and no upstream can match one.
fn stop_list(stop: &Value) -> Vec<String> {
    items(stop).iter().filter_map(non_empty).collect()
}

fn no_reasoning(effort: &Value) -> bool {
    text(effort).eq_ignore_ascii_case("none")
}

/// A file carries its bytes as base64, which would cost millions of tokens as text, so its name goes in.
/// `None` for a block that is no file.
fn media_placeholder(block: &Value) -> Option<String> {
    let source = &block["source"];
    let kind = text(&block["type"]);
    let named = |label: &str, name: &Value| if truthy(name) { format!("[{label}: {}]", js::to_string(name)) } else { format!("[{label}]") };
    if source["type"] == "base64" || block["file_data"].is_string() {
        return Some(match kind {
            "input_file" => {
                let name = first_truthy(block, &["filename", "file_id"]);
                format!("[file: {}]", if truthy(name) { js::to_string(name) } else { "attachment".into() })
            }
            "document" => named("document", &block["title"]),
            "" => "[attachment]".into(),
            other => format!("[{other}]"),
        });
    }
    match (kind, text(&source["type"])) {
        // The content itself goes on, as text that the model can read.
        ("document", "text") if source["data"].is_string() => return Some(text(&source["data"]).to_owned()),
        ("document", "content") => match &source["content"] {
            Value::String(s) => return Some(s.clone()),
            Value::Array(blocks) => {
                let lines = blocks.iter().map(|c| match text(&c["type"]) {
                    "text" => text(&c["text"]),
                    "image" => "[image omitted]",
                    _ => "",
                });
                return Some(join_lines(lines.filter(|l| !l.is_empty())));
            }
            _ => {}
        },
        ("document", "url") if truthy(&source["url"]) => return Some(named("document", &source["url"])),
        ("input_file", _) if truthy(&block["file_url"]) => return Some(named("file", &block["file_url"])),
        _ => {}
    }
    None
}

/// A block that is neither text nor an image, as text for the model.
pub fn block_text(block: &Value) -> String {
    media_placeholder(block).unwrap_or_else(|| js::to_json(block))
}

fn anthropic_image(source: &Value) -> Option<String> {
    match text(&source["type"]) {
        "base64" => {
            let mime = non_empty(&source["media_type"]).unwrap_or_else(|| "image/jpeg".into());
            Some(format!("data:{mime};base64,{}", text(&source["data"])))
        }
        "url" => non_empty(&source["url"]),
        _ => None,
    }
}

/// Anthropic names its server tools by a dated type. The date moves and the list grows, so the shape
/// decides: a client tool has an input_schema, and "custom" is the only type it can have.
fn is_provider_run(tool: &Value) -> bool {
    let kind = text(&tool["type"]);
    !kind.is_empty() && kind != "custom" && !tool["input_schema"].is_object()
}

fn anthropic(payload: &Value) -> Result<Ir, String> {
    let mut ir = Ir { model: text(&payload["model"]).into(), stream: payload["stream"] == true, ..Ir::default() };
    ir.system = match &payload["system"] {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => {
            let texts = blocks.iter().map(|b| if b.is_string() { text(b) } else { text(first_truthy(b, &["text", "content"])) });
            texts.filter(|t| !t.is_empty()).collect::<Vec<_>>().join("\n\n")
        }
        _ => String::new(),
    };
    for m in items(&payload["messages"]) {
        // Messages has no system role, and the upstream would read such a turn as user text.
        if matches!(text(&m["role"]), "system" | "developer") {
            let system = match &m["content"] {
                Value::String(s) => s.clone(),
                blocks => join_lines(items(blocks).iter().filter(|p| p["type"] == "text").map(|p| text(&p["text"]))),
            };
            if !system.trim().is_empty() {
                ir.system = join_blocks(&ir.system, &system);
            }
            continue;
        }
        let role = if m["role"] == "assistant" { Role::Assistant } else { Role::User };
        match &m["content"] {
            Value::String(s) => ir.messages.push(Message::text(role, s.clone())),
            Value::Array(blocks) => anthropic_turn(&mut ir, role, blocks)?,
            // A compression tool can leave an object here.
            other if truthy(other) => {
                let scalar = if other.is_object() { String::new() } else { js::to_string(other) };
                ir.messages.push(Message::text(role, scalar));
            }
            _ => {}
        }
    }
    for t in items(&payload["tools"]) {
        if let Some(name) = non_empty(&t["name"]) {
            let parameters = if truthy(&t["input_schema"]) { schema::sanitize(&t["input_schema"]) } else { schema::sanitize(&json!({})) };
            ir.tools.push(Tool {
                name,
                description: text(&t["description"]).into(),
                parameters,
                strict: t["strict"].as_bool(),
                provider_run: is_provider_run(t),
            });
        }
    }
    let choice = &payload["tool_choice"];
    ir.tool_choice = match text(&choice["type"]) {
        "auto" => Some(ToolChoice::Auto),
        "any" => Some(ToolChoice::Required),
        "none" => Some(ToolChoice::None),
        "tool" => non_empty(&choice["name"]).map(ToolChoice::Named),
        _ => None,
    };
    ir.params.no_parallel_calls = choice["disable_parallel_tool_use"] == true;
    ir.params.max_tokens = payload["max_tokens"].as_f64();
    ir.params.temperature = payload["temperature"].as_f64();
    ir.params.top_p = payload["top_p"].as_f64();
    ir.params.top_k = payload["top_k"].as_f64();
    ir.params.stop = stop_list(&payload["stop_sequences"]);
    ir.thinking = anthropic_thinking(&payload["thinking"], &payload["output_config"]["effort"]);
    let format = &payload["output_config"]["format"];
    ir.response_format = response_format(if truthy(format) { format } else { &payload["output_format"] });
    Ok(ir)
}

fn anthropic_turn(ir: &mut Ir, role: Role, blocks: &[Value]) -> Result<(), String> {
    let mut parts = Vec::new();
    let mut turn = Message { role, ..Message::default() };
    for b in blocks {
        match text(&b["type"]) {
            "text" => parts.extend(non_empty(&b["text"]).map(Part::Text)),
            "thinking" => turn.reasoning.push_str(text(&b["thinking"])),
            "image" => parts.extend(anthropic_image(&b["source"]).map(Part::Image)),
            "tool_use" => turn.tool_calls.push(ToolCall {
                id: non_empty(&b["id"]),
                name: text(&b["name"]).into(),
                args: if b["input"].is_null() { json!({}) } else { b["input"].clone() },
                signature: None,
            }),
            "tool_result" => ir.messages.push(anthropic_result(b)?),
            _ => {}
        }
    }
    if role != Role::Assistant {
        turn.reasoning.clear();
    }
    if !parts.is_empty() {
        turn.content = Some(content_of(parts));
    }
    if turn.content.is_some() || !turn.tool_calls.is_empty() {
        ir.messages.push(turn);
    }
    Ok(())
}

fn anthropic_result(block: &Value) -> Result<Message, String> {
    let mut result = Message { role: Role::Tool, tool_call_id: non_empty(&block["tool_use_id"]), is_error: truthy(&block["is_error"]), ..Message::default() };
    let mut parts = Vec::new();
    let mut body = match &block["content"] {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => {
            for c in blocks {
                let line = match text(&c["type"]) {
                    _ if c.is_string() => text(c).to_owned(),
                    "text" => text(&c["text"]).to_owned(),
                    "image" => {
                        result.images.push(anthropic_image(&c["source"]).ok_or("Unsupported image in tool result")?);
                        continue;
                    }
                    "tool_reference" if c["tool_name"].is_string() => {
                        parts.push(ResultPart::ToolReference(c.clone()));
                        continue;
                    }
                    _ => block_text(c),
                };
                if !line.is_empty() {
                    parts.push(ResultPart::Text(line));
                }
            }
            result_text(&parts, |c| c.clone())
        }
        other if truthy(other) => js::to_json(other),
        _ => String::new(),
    };
    if result.is_error {
        body = mark_error(body);
    }
    if body.is_empty() {
        body = "(empty tool output)".into();
    }
    result.content = Some(Content::Text(body));
    if parts.iter().any(|p| matches!(p, ResultPart::ToolReference(_))) {
        result.result_parts = parts;
    }
    Ok(result)
}

/// The lines of a tool result, with each tool reference as `rename` returns it.
pub fn result_text(parts: &[ResultPart], rename: impl Fn(&Value) -> Value) -> String {
    let lines: Vec<String> = parts
        .iter()
        .map(|p| match p {
            ResultPart::Text(t) => t.clone(),
            ResultPart::ToolReference(c) => js::to_json(&rename(c)),
        })
        .collect();
    lines.join("\n")
}

pub fn mark_error(body: String) -> String {
    if body.to_lowercase().starts_with("error") { body } else { format!("[Tool Error] {body}") }
}

/// A client can ask for depth with `output_config.effort` and no `thinking` object. That is a request
/// for thinking too.
fn anthropic_thinking(thinking: &Value, effort: &Value) -> Option<Thinking> {
    if !thinking.is_object() {
        let level = non_empty(effort)?;
        let kind = if no_reasoning(effort) { return Some(Thinking::new(ThinkingKind::Disabled)) } else { ThinkingKind::Enabled };
        return Some(Thinking { effort: Some(level), ..Thinking::new(kind) });
    }
    let kind = match text(&thinking["type"]) {
        "disabled" => return Some(Thinking::new(ThinkingKind::Disabled)),
        "adaptive" => ThinkingKind::Adaptive,
        _ => ThinkingKind::Enabled,
    };
    let budget = Some(js::number(first(thinking, &["budget_tokens", "budget"]))).filter(|b| *b > 0.0);
    let own = &thinking["effort"];
    Some(Thinking { kind, budget, effort: non_empty(if truthy(own) { own } else { effort }) })
}

fn responses_thinking(r: &Value) -> Option<Thinking> {
    if !r.is_object() {
        return None;
    }
    if r["exclude"] == true || r["enabled"] == false || no_reasoning(&r["effort"]) {
        return Some(Thinking::new(ThinkingKind::Disabled));
    }
    let budget = if truthy(&r["max_tokens"]) { effort::clamp_budget(js::number(&r["max_tokens"])) } else { effort::to_budget(text(&r["effort"])) };
    Some(Thinking { kind: ThinkingKind::Enabled, budget: Some(budget), effort: non_empty(&r["effort"]) })
}

// Codex declares a tool as function, custom (freeform text, such as apply_patch), namespace (a group of
// those), local_shell, or a hosted one. An upstream that is not OpenAI knows functions only: a custom tool
// becomes a function with one `input` string, a namespace becomes part of the name, and a hosted tool,
// which OpenAI runs, cannot go on.

fn custom_parameters() -> Value {
    json!({
        "type": "object",
        "properties": { "input": { "type": "string", "description": "The raw freeform tool input (not JSON-encoded)." } },
        "required": ["input"],
        "additionalProperties": false
    })
}

fn local_shell_parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "command": { "type": "array", "items": { "type": "string" }, "description": "Command and arguments, e.g. [\"bash\", \"-lc\", \"ls -la\"]." },
            "workdir": { "type": "string", "description": "Working directory for the command." },
            "timeout_ms": { "type": "number", "description": "Timeout in milliseconds." }
        },
        "required": ["command"]
    })
}

fn codex_name(namespace: &str, name: &str) -> String {
    match (namespace, name) {
        ("", "") => String::new(),
        ("", name) => sanitize_tool_name(name, true),
        _ => sanitize_tool_name(&format!("{namespace}__{name}"), true),
    }
}

fn custom_description(t: &Value) -> String {
    let own = text(&t["description"]);
    let mut d = join_blocks(own, "This is a FREEFORM tool: pass the raw input text in the \"input\" string argument, exactly as the tool expects it (do not wrap it in JSON).");
    let format = &t["format"];
    if format["type"] == "grammar" && truthy(&format["definition"]) {
        d += &format!("\nThe input must match this {} grammar:\n{}", text(&format["syntax"]), text(&format["definition"]));
    }
    d
}

fn codex_output_text(output: &Value) -> String {
    match output {
        Value::String(s) => s.clone(),
        Value::Array(parts) => {
            let lines: Vec<String> = parts
                .iter()
                .map(|x| match (x, &x["text"]) {
                    (Value::String(s), _) | (_, Value::String(s)) => s.clone(),
                    _ if x["type"] == "input_image" => "[image]".into(),
                    _ => block_text(x),
                })
                .collect();
            lines.join("\n")
        }
        Value::Null => String::new(),
        other => js::to_json(other),
    }
}

fn image_url(p: &Value) -> Option<String> {
    non_empty(&p["image_url"]).or_else(|| non_empty(&p["image_url"]["url"]))
}

fn codex_parts(content: &Value) -> Vec<Part> {
    match content {
        Value::String(s) if !s.is_empty() => vec![Part::Text(s.clone())],
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| {
                if p.is_string() {
                    return non_empty(p).map(Part::Text);
                }
                let image = (p["type"] == "input_image").then(|| image_url(p).or_else(|| non_empty(&p["url"]))).flatten();
                image.map(Part::Image).or_else(|| non_empty(&p["text"]).map(Part::Text))
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// The turns of a Responses input. A reasoning item comes before the assistant output it belongs to; a
/// user message or a compaction item ends that turn, and what is still pending came from an aborted one.
#[derive(Default)]
struct Turns {
    messages: Vec<Message>,
    reasoning: String,
}

impl Turns {
    fn push_text(&mut self, role: Role, text: String) {
        if text.is_empty() {
            return;
        }
        match self.messages.last_mut() {
            Some(Message { role: r, content: Some(Content::Text(last)), tool_calls, .. }) if *r == role && tool_calls.is_empty() => {
                last.push('\n');
                last.push_str(&text);
            }
            _ => self.messages.push(Message::text(role, text)),
        }
    }

    fn take_reasoning(&mut self) {
        if let Some(m) = self.messages.last_mut().filter(|m| m.role == Role::Assistant && !self.reasoning.is_empty()) {
            if !m.reasoning.is_empty() {
                m.reasoning.push('\n');
            }
            m.reasoning.push_str(&std::mem::take(&mut self.reasoning));
        }
    }

    /// Parallel calls come as items in a row. They are one turn, or the upstream finds a call without its answer.
    fn push_call(&mut self, item: &Value, name: String, args: Value) {
        let call = ToolCall { id: non_empty(first_truthy(item, &["call_id", "id"])), name, args, signature: None };
        match self.messages.last_mut().filter(|m| m.role == Role::Assistant) {
            Some(last) => last.tool_calls.push(call),
            None => self.messages.push(Message { role: Role::Assistant, tool_calls: vec![call], ..Message::default() }),
        }
        self.take_reasoning();
    }
}

fn responses(payload: &Value, allow_opaque_compaction: bool) -> Result<Ir, String> {
    let mut ir = Ir { model: text(&payload["model"]).into(), system: text(&payload["instructions"]).into(), stream: payload["stream"] == true, ..Ir::default() };
    let mut turns = Turns::default();
    // Responses Lite sends the tools as an input item.
    let mut tools: Vec<&Value> = items(&payload["tools"]).iter().collect();
    let input = items(&payload["input"]);
    if let Some(prompt) = non_empty(&payload["input"]) {
        turns.messages.push(Message::text(Role::User, prompt));
    }
    for (i, item) in input.iter().enumerate() {
        if item.is_string() {
            turns.reasoning.clear();
            turns.push_text(Role::User, text(item).into());
            continue;
        }
        let kind = text(&item["type"]);
        match kind {
            "message" => codex_message(&mut ir, &mut turns, item),
            "" if truthy(&item["role"]) => codex_message(&mut ir, &mut turns, item),
            "reasoning" => {
                let summary = join_lines(items(&item["summary"]).iter().map(|x| text(&x["text"])).filter(|t| !t.is_empty()));
                if !summary.is_empty() {
                    turns.reasoning = join_lines([turns.reasoning.as_str(), &summary].into_iter().filter(|t| !t.is_empty()));
                }
            }
            "function_call" => turns.push_call(item, codex_name(text(&item["namespace"]), text(&item["name"])), parse_args(&item["arguments"])),
            "custom_tool_call" => {
                turns.push_call(item, codex_name(text(&item["namespace"]), text(&item["name"])), json!({ "input": codex_output_text(&item["input"]) }));
            }
            "local_shell_call" => {
                let action = &item["action"];
                let mut args = json!({ "command": if truthy(&action["command"]) { action["command"].clone() } else { json!([]) } });
                for (key, value) in [("workdir", &action["working_directory"]), ("timeout_ms", &action["timeout_ms"])] {
                    if !value.is_null() {
                        args[key] = value.clone();
                    }
                }
                turns.push_call(item, "local_shell".into(), args);
            }
            "function_call_output" | "custom_tool_call_output" | "local_shell_call_output" => turns.messages.push(Message {
                role: Role::Tool,
                tool_call_id: non_empty(first_truthy(item, &["call_id", "id"])),
                content: Some(Content::Text(codex_output_text(&item["output"]))),
                images: items(&item["output"]).iter().filter(|x| x["type"] == "input_image").filter_map(image_url).collect(),
                ..Message::default()
            }),
            "additional_tools" => tools.extend(items(&item["tools"])),
            "compaction" => {
                turns.reasoning.clear();
                let capsule = text(&item["encrypted_content"]);
                if allow_opaque_compaction && !capsule.starts_with(compaction::PREFIX) {
                    ir.opaque_compaction = true;
                } else {
                    turns.push_text(Role::User, compaction::as_history(&compaction::decode(capsule)?));
                }
            }
            "compaction_trigger" => {
                if i + 1 != input.len() {
                    return Err("compaction_trigger must be the last input item".into());
                }
                ir.compaction = true;
                turns.push_text(Role::User, compaction::INSTRUCTION.into());
            }
            _ => {}
        }
    }
    ir.messages = turns.messages;
    for t in tools {
        add_codex_tool(&mut ir, t, "");
    }
    codex_tool_choice(&mut ir, &payload["tool_choice"])?;
    ir.params.max_tokens = payload["max_output_tokens"].as_f64();
    ir.params.temperature = payload["temperature"].as_f64();
    ir.params.top_p = payload["top_p"].as_f64();
    ir.params.no_parallel_calls = payload["parallel_tool_calls"] == false;
    ir.thinking = responses_thinking(&payload["reasoning"]);
    ir.response_format = response_format(&payload["text"]["format"]);
    // The tools stay declared: Anthropic refuses tool_use history without them.
    if ir.compaction {
        ir.tool_choice = (!ir.tools.is_empty()).then_some(ToolChoice::None);
        ir.response_format = None;
    }
    Ok(ir)
}

fn codex_message(ir: &mut Ir, turns: &mut Turns, item: &Value) {
    let parts = codex_parts(&item["content"]);
    if matches!(text(&item["role"]), "system" | "developer") {
        let system = join_lines(parts.iter().filter_map(|p| if let Part::Text(t) = p { Some(t.as_str()) } else { None }));
        if !system.is_empty() {
            ir.system = join_blocks(&ir.system, &system);
        }
        return;
    }
    let role = if item["role"] == "assistant" { Role::Assistant } else { Role::User };
    if role == Role::User {
        turns.reasoning.clear();
    }
    match content_of(parts) {
        Content::Text(t) => turns.push_text(role, t),
        content => turns.messages.push(Message { role, content: Some(content), ..Message::default() }),
    }
    if role == Role::Assistant {
        turns.take_reasoning();
    }
}

fn add_codex_tool(ir: &mut Ir, t: &Value, namespace: &str) {
    let own = text(&t["name"]);
    let (kind, name, tool) = match text(&t["type"]) {
        "namespace" => {
            items(&t["tools"]).iter().for_each(|inner| add_codex_tool(ir, inner, own));
            return;
        }
        "local_shell" => {
            let description = "Run a shell command on the user's machine and return its output.".into();
            (ToolKind::LocalShell, "local_shell".to_owned(), Tool { description, parameters: local_shell_parameters(), ..Tool::default() })
        }
        "function" if !own.is_empty() => {
            let parameters = if truthy(&t["parameters"]) { schema::sanitize(&t["parameters"]) } else { schema::sanitize(&json!({})) };
            let tool = Tool { description: text(&t["description"]).into(), parameters, strict: t["strict"].as_bool(), ..Tool::default() };
            (ToolKind::Function, codex_name(namespace, own), tool)
        }
        "custom" if !own.is_empty() => {
            (ToolKind::Custom, codex_name(namespace, own), Tool { description: custom_description(t), parameters: custom_parameters(), ..Tool::default() })
        }
        _ => return,
    };
    // A tool in `tools` and in an additional_tools item goes once: an upstream refuses two of one name.
    if ir.tool_meta.contains_key(&name) {
        return;
    }
    let declared = if kind == ToolKind::LocalShell { "local_shell" } else { own };
    let namespace = Some(namespace).filter(|n| !n.is_empty() && kind != ToolKind::LocalShell).map(str::to_owned);
    ir.tool_meta.insert(name.clone(), ToolMeta { kind, name: declared.into(), namespace });
    ir.tools.push(Tool { name, ..tool });
}

fn plain_choice(name: &str) -> Option<ToolChoice> {
    Some(match name {
        "none" => ToolChoice::None,
        "auto" => ToolChoice::Auto,
        "required" => ToolChoice::Required,
        _ => return None,
    })
}

fn codex_tool_choice(ir: &mut Ir, choice: &Value) -> Result<(), String> {
    let hosted = |label: &str| Err(format!("Unsupported forced hosted tool_choice: {label} is not forwarded by this gateway."));
    if let Some(name) = choice.as_str() {
        ir.tool_choice = plain_choice(name);
        return if ir.tool_choice.is_none() { hosted(name) } else { Ok(()) };
    }
    let kind = text(&choice["type"]);
    let name_of = |t: &Value| codex_name(text(&t["namespace"]), text(&t["name"]));
    match kind {
        "function" | "custom" if truthy(&choice["name"]) => ir.tool_choice = Some(ToolChoice::Named(name_of(choice))),
        "allowed_tools" => {
            let allowed: HashSet<String> = items(&choice["tools"])
                .iter()
                // local_shell has no name, and it is a declared tool all the same.
                .map(|t| if t["type"] == "local_shell" { "local_shell".into() } else if truthy(&t["name"]) { name_of(t) } else { String::new() })
                .collect();
            ir.tools.retain(|t| allowed.contains(&t.name));
            let required = choice["mode"] == "required";
            if ir.tools.is_empty() {
                // A forced call of a tool that is not declared fails upstream, so it fails here.
                return if required { hosted("allowed_tools") } else { Ok(()) };
            }
            ir.tool_choice = Some(if required { ToolChoice::Required } else { ToolChoice::Auto });
        }
        _ => {
            ir.tool_choice = plain_choice(kind);
            if ir.tool_choice.is_none() && choice.is_object() {
                return hosted(if kind.is_empty() { "hosted tool" } else { kind });
            }
        }
    }
    Ok(())
}

/// The CLI wraps a Gemini request in an envelope. It gives a tool result back in a turn of either role,
/// so a result finds its call by id, not by position.
fn code_assist(envelope: &Value) -> Ir {
    let request = &envelope["request"];
    let mut ir = Ir { model: text(&envelope["model"]).into(), ..Ir::default() };
    let system = items(&request["systemInstruction"]["parts"]).iter().map(|p| text(&p["text"])).filter(|t| !t.is_empty());
    ir.system = system.collect::<Vec<_>>().join("\n\n");

    // A call without an id gets one from its name, and a result without an id takes the oldest open call
    // of that name.
    let mut open: HashMap<String, VecDeque<String>> = HashMap::new();
    let (mut calls, mut orphans) = (0, 0);
    for c in items(&request["contents"]) {
        let mut turn = Message::default();
        let mut said = String::new();
        for p in items(&c["parts"]) {
            if p["thought"] != true {
                said.push_str(text(&p["text"]));
            }
            let call = &p["functionCall"];
            if truthy(call) {
                let name = text(&call["name"]).to_owned();
                let id = non_empty(&call["id"]).unwrap_or_else(|| {
                    calls += 1;
                    format!("call_agy_{}_{name}", calls - 1)
                });
                open.entry(name.clone()).or_default().push_back(id.clone());
                let signature = non_empty(&p["thoughtSignature"]);
                signatures::remember(&id, signature.as_deref().unwrap_or(""));
                let args = if call["args"].is_null() { json!({}) } else { call["args"].clone() };
                turn.tool_calls.push(ToolCall { id: Some(id), name, args, signature });
            }
            let response = &p["functionResponse"];
            if truthy(response) {
                let name = non_empty(&response["name"]);
                let queue = open.entry(name.clone().unwrap_or_default()).or_default();
                let id = match non_empty(&response["id"]) {
                    Some(id) => {
                        if let Some(at) = queue.iter().position(|q| *q == id) {
                            queue.remove(at);
                        }
                        id
                    }
                    None => queue.pop_front().unwrap_or_else(|| {
                        orphans += 1;
                        format!("call_agy_orphan_{}_{}", orphans - 1, name.as_deref().unwrap_or(""))
                    }),
                };
                let output = match &response["response"]["output"] {
                    Value::Null => &response["response"],
                    output => output,
                };
                let body = match output {
                    Value::String(s) => s.clone(),
                    Value::Null => "\"\"".into(),
                    other => js::to_json(other),
                };
                ir.messages.push(Message { tool_call_id: Some(id), name, ..Message::text(Role::Tool, body) });
            }
        }
        if !said.is_empty() {
            turn.content = Some(Content::Text(said));
        }
        if c["role"] == "model" {
            turn.role = Role::Assistant;
        } else {
            turn.tool_calls.clear();
        }
        if turn.content.is_some() || !turn.tool_calls.is_empty() {
            ir.messages.push(turn);
        }
    }
    for f in items(&request["tools"]).iter().flat_map(|t| items(&t["functionDeclarations"])) {
        if let Some(name) = non_empty(&f["name"]) {
            let own = if truthy(&f["parameters"]) { f["parameters"].clone() } else { json!({}) };
            ir.tools.push(Tool { name, description: text(&f["description"]).into(), parameters: schema::sanitize(&schema::lower_types(&own)), ..Tool::default() });
        }
    }
    let config = &request["generationConfig"];
    ir.params.max_tokens = config["maxOutputTokens"].as_f64();
    ir.params.temperature = config["temperature"].as_f64();
    ir.params.top_p = config["topP"].as_f64();
    ir.params.stop = stop_list(&config["stopSequences"]);
    let thinking = &config["thinkingConfig"];
    let enabled = |budget: f64, effort: Option<String>| Some(Thinking { kind: ThinkingKind::Enabled, budget: Some(budget), effort });
    ir.thinking = match (thinking["thinkingBudget"].as_f64(), non_empty(&thinking["thinkingLevel"])) {
        (Some(0.0), _) => Some(Thinking::new(ThinkingKind::Disabled)),
        (Some(budget), _) if budget > 0.0 => enabled(effort::clamp_budget(budget), None),
        (_, Some(level)) => enabled(effort::to_budget(&level), Some(level.to_lowercase())),
        _ if truthy(&thinking["includeThoughts"]) => enabled(2048.0, None),
        _ => None,
    };
    ir
}
