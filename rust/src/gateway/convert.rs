//! The pipeline of a model request: client format -> IR -> upstream format, and the answer back. Two
//! routes skip the IR: Bifrost, and Anthropic to Anthropic.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use hyper::header::{CONTENT_ENCODING, HeaderMap, HeaderName, HeaderValue};
use hyper::{Method, Response};
use serde_json::{Map, Value, json};

use super::reply::{self, Refused, Reply, client_error, events, json_reply, piped, upstream_message};
use super::request::{self, Chosen, HOP_BY_HOP, PROBE_HEADER, header, map_model, out_format, out_name};
use super::turn::{self, Sink, Turn, usage};
use super::{Gateway, contract, goalcheck, idle};
use crate::compaction;
use crate::formats::emit::{self, ThinkingMode};
use crate::formats::heal::{estimate_tokens, heal_anthropic};
use crate::formats::ir::{Content, Ir, Part, Role};
use crate::formats::render::{self, Stats, Stream, Tools, tools_of};
use crate::formats::schema::{padded_tools, to_gemini};
use crate::formats::upstream::{Collector, Normalizer};
use crate::formats::{ClientFormat, OutFormat, is_antigravity, parse};
use crate::net::Answer;
use crate::{js, sse};

/// A request without its body.
pub struct Call {
    pub headers: HeaderMap,
    pub query: Option<String>,
    /// Code Assist asks for a stream in the path.
    pub streams: bool,
}

impl Call {
    fn agent(&self) -> &str {
        header(&self.headers, "user-agent")
    }
}

pub fn format_name(format: ClientFormat) -> &'static str {
    match format {
        ClientFormat::Anthropic => "anthropic",
        ClientFormat::Responses => "responses",
        ClientFormat::CodeAssist => "codeassist",
    }
}

pub fn preview(ir: &Ir) -> String {
    let Some(last) = ir.messages.iter().rev().find(|m| m.role == Role::User) else { return String::new() };
    let text = match &last.content {
        Some(Content::Text(text)) => js::head16(text, 300).to_owned(),
        Some(Content::Parts(parts)) => parts.iter().map(|p| if let Part::Text(t) = p { t } else { "[image_url]" }).collect::<Vec<_>>().join(" "),
        None => String::new(),
    };
    js::head16(&text, 300).to_owned()
}

/// Removes keywords that an upstream refuses, and turns a property that is only the name of its type
/// into a schema.
fn clean_schema(value: &Value) -> Value {
    if let Some(items) = value.as_array() {
        return items.iter().map(clean_schema).collect();
    }
    let Some(fields) = value.as_object() else { return value.clone() };
    let mut out = Map::new();
    for (key, v) in fields.iter().filter(|(k, _)| !matches!(k.as_str(), "encrypted" | "$schema" | "cache_control")) {
        let cleaned = match (key.as_str(), v) {
            ("properties", Value::Object(properties)) => {
                let property = |p: &Value| match p.as_str() {
                    Some("object") => json!({ "type": "object", "properties": {} }),
                    Some(kind) => json!({ "type": kind }),
                    None => clean_schema(p),
                };
                Value::Object(properties.iter().map(|(k, p)| (k.clone(), property(p))).collect())
            }
            _ => clean_schema(v),
        };
        out.insert(key.clone(), cleaned);
    }
    let has = |out: &Map<String, Value>, key: &str| out.get(key).is_some_and(js::truthy);
    if !has(&out, "type") && has(&out, "properties") {
        out.insert("type".into(), "object".into());
    }
    if out.get("type").is_some_and(|t| t == "object") && !has(&out, "properties") {
        out.insert("properties".into(), json!({}));
    }
    out.into()
}

/// An upstream request that is ready to go, and what its answer needs later.
pub struct Prepared {
    pub url: String,
    pub headers: HeaderMap,
    pub body: Value,
    pub tools: Tools,
}

/// Why an upstream gave no answer to use.
pub enum Failed {
    Network(String),
    Status { status: u16, text: String, headers: HeaderMap },
}

impl Gateway {
    pub fn not_loaded(&self) -> String {
        let error = self.store.error().unwrap_or_else(|| "missing file".into());
        format!("LLM Switcher config not loaded ({}): {error}", self.store.paths.config.display())
    }

    /// The output limit that the list of the provider names for this model. This request never waits for
    /// the list: without a fresh one it is read in the background.
    fn output_limit(&self, chosen: &Chosen, model: &str) -> Option<f64> {
        let profile = &chosen.profile;
        let base = js::text(&profile["baseURL"]);
        if base.is_empty() || model.is_empty() || request::overrides_endpoints(profile) {
            return None;
        }
        let key = super::windows::cache_key(&chosen.key, base);
        let models = self.windows.cached(&key);
        if models.is_empty() {
            self.windows.refresh(&self.client, key, base.to_owned(), js::text(&profile["apiKey"]).to_owned(), self.debugs());
        }
        models.get(model).map(|m| js::number(&m["output"])).filter(|n| *n > 0.0)
    }

    /// The names of the tools tell whether a call to an "undeclared tool" is a mistake of the model.
    pub fn debug_request(&self, tag: &str, format: ClientFormat, out: OutFormat, prepared: &Prepared) {
        self.debug(|| {
            let Prepared { url, body, .. } = prepared;
            let name = |t: &Value| [&t["function"]["name"], &t["name"], &t["type"]].into_iter().find(|n| !n.is_null()).cloned().unwrap_or_default();
            let tools: Value = body["tools"].as_array().into_iter().flatten().map(name).collect();
            format!(
                "[{tag}] {} -> {} {url} :: {}\n[DEBUG] [{tag}] tools declared upstream: {tools} tool_choice: {}",
                format_name(format), out_name(out), js::head16(&js::to_json(body), 500), body["tool_choice"]
            )
        });
    }

    /// `slot` picks the effort of the profile.
    pub fn prepare(&self, chosen: &Chosen, out: OutFormat, ir: &Ir, model: &str, headers: &HeaderMap, slot: &str) -> Result<Prepared, String> {
        let profile = &chosen.profile;
        let options = emit::Options {
            thinking_mode: ThinkingMode::from_name(js::text(&profile["thinkingMode"])),
            thinking_effort: request::effort(profile, slot, model).to_owned(),
            replay_reasoning: profile["replayReasoning"] == true,
            max_output_tokens: self.output_limit(chosen, model),
        };
        let mut body = emit::upstream_body(out, ir, model, &options)?;
        let to_google = out == OutFormat::Vertex || out == OutFormat::Chat && is_antigravity(model);
        if body["tools"].is_array() {
            let mut tools = clean_schema(&body["tools"]);
            // A chat gateway hands these to Gemini, which takes only a part of JSON Schema.
            for tool in tools.as_array_mut().into_iter().flatten().filter(|t| to_google && out == OutFormat::Chat && t["type"] == "function" && t["function"].is_object()) {
                let parameters = &tool["function"]["parameters"];
                tool["function"]["parameters"] = to_gemini(&if js::truthy(parameters) { parameters.clone() } else { json!({ "type": "object", "properties": {} }) });
            }
            body["tools"] = tools;
        }
        let padded = if to_google { padded_tools(&body) } else { Vec::new() };
        let (url, headers) = request::endpoint(profile, out, model, ir.stream, headers)?;
        Ok(Prepared { url, headers, body, tools: tools_of(ir, out, padded) })
    }

    pub async fn post(&self, url: &str, headers: HeaderMap, body: Bytes) -> Result<Answer, Failed> {
        let answer = self.client.send(Method::POST, url, headers, body).await.map_err(Failed::Network)?;
        if answer.ok() {
            return Ok(answer);
        }
        let (status, headers) = (answer.status, answer.headers.clone());
        Err(Failed::Status { status, text: answer.text().await, headers })
    }

    /// Sends a converted request. A chat 400 that says the model takes no images is tried once more with a
    /// text for each image. No byte went to the client yet, and nothing is remembered about the model.
    pub async fn ask(&self, prepared: Prepared, chosen: &Chosen, model: &str) -> Result<(Answer, Tools), Failed> {
        let Prepared { url, headers, mut body, tools } = prepared;
        let has_image = |body: &Value| {
            let messages = body["messages"].as_array().into_iter().flatten();
            messages.flat_map(|m| m["content"].as_array().into_iter().flatten()).any(|p| p["type"] == "image_url")
        };
        let bytes: Bytes = js::to_json(&body).into();
        if !has_image(&body) {
            drop(body);
            return Ok((self.post(&url, headers, bytes).await?, tools));
        }
        match self.post(&url, headers.clone(), bytes).await {
            Err(Failed::Status { status: 400, text, .. }) if emit::refuses_images(&text) => {
                let images = emit::omit_images(&mut body);
                warn!("[{}] {model} refused {images} image(s); retrying this request as text", chosen.key);
                Ok((self.post(&url, headers, js::to_json(&body).into()).await?, tools))
            }
            answer => Ok((answer?, tools)),
        }
    }

    /// The trace id of a sampled request. `switch contract-probe` names its own: only a process that can
    /// read admin.token is believed.
    pub fn trace(&self, format: ClientFormat, headers: &HeaderMap, model: &str) -> Option<String> {
        if format == ClientFormat::CodeAssist {
            return None;
        }
        let probe = Some(header(headers, PROBE_HEADER)).filter(|id| contract::is_trace_id(id) && self.is_admin(headers));
        probe.map(str::to_owned).or_else(|| self.lab.trace_for(model))
    }
}

fn set_trace(headers: &mut HeaderMap, trace: Option<&String>) {
    if let Some(value) = trace.and_then(|t| HeaderValue::from_str(t).ok()) {
        headers.insert(HeaderName::from_static("x-intact-trace"), value);
    }
}

/// Copies the retry advice of an upstream to the client.
fn with_retry(mut reply: Reply, upstream: &HeaderMap) -> Reply {
    for name in ["retry-after", "retry-after-ms", "x-should-retry"] {
        if let Some(value) = upstream.get(name).filter(|v| !v.is_empty()) {
            reply.headers_mut().insert(HeaderName::from_static(name), value.clone());
        }
    }
    reply
}

pub async fn handle(gateway: &Arc<Gateway>, format: ClientFormat, call: Call, body: Bytes) -> Reply {
    match serve(gateway, format, call, body).await {
        Ok(reply) => reply,
        Err(Refused { status, message }) => client_error(format, status, &message),
    }
}

fn refuse(status: u16, message: impl Into<String>) -> Refused {
    Refused { status, message: message.into() }
}

/// No model means the main one of the profile. Another type is a mistake of the client.
pub fn check_model(payload: &Value) -> Result<(), &'static str> {
    if payload["model"].is_null() || payload["model"].is_string() { Ok(()) } else { Err("model must be a string") }
}

async fn serve(gateway: &Arc<Gateway>, format: ClientFormat, call: Call, body: Bytes) -> Result<Reply, Refused> {
    let name = format_name(format);
    let config = gateway.store.load().ok_or_else(|| refuse(500, gateway.not_loaded()))?;
    let chosen = request::choose(&config, Some(format), &call.headers, call.query.as_deref()).map_err(|e| refuse(400, e))?;
    let chosen = chosen.ok_or_else(|| {
        refuse(503, format!("Proxy is currently OFF for {name}. Set an active profile for this target in Web UI or via switch command."))
    })?;
    let mut payload = js::parse(&body).map_err(|_| refuse(400, "Invalid JSON body"))?;
    if !payload.is_object() {
        return Err(refuse(400, format!("Cannot parse {name} request: the body is not an object")));
    }
    check_model(&payload).map_err(|e| refuse(400, e))?;
    // Claude Code keeps a thread on the server when it can. On this error it sends the whole history.
    if format == ClientFormat::Anthropic && js::truthy(&payload["thread"]) {
        let error = json!({ "type": "invalid_request_error", "message": "Message threads (tether) are not supported by this upstream gateway.", "error_code": "thread_unsupported_request" });
        return Ok(json_reply(400, &json!({ "type": "error", "error": error })));
    }
    let wanted = js::non_empty(&chosen.profile["inFormat"]).unwrap_or_else(|| "auto".into());
    if wanted != "auto" && wanted != name {
        return Err(refuse(400, format!("Profile \"{}\" expects \"{wanted}\" input, got \"{name}\"", chosen.key)));
    }
    let read = |payload: &Value| {
        let mut ir = parse::parse(format, payload, true)?;
        ir.stream = if format == ClientFormat::CodeAssist { call.streams } else { ir.stream };
        Ok::<_, String>(ir)
    };
    let started = std::time::Instant::now();
    let mut ir = read(&payload).map_err(|e| refuse(400, format!("Cannot parse {name} request: {e}")))?;

    let evaluator = goalcheck::evaluator(format, &payload);
    let policy = goalcheck::policy(Some(&config));
    if policy.enabled && !matches!(evaluator, goalcheck::Evaluator::No) {
        return Ok(gateway.check_goal(&call, &chosen, payload, &ir, evaluator, &policy).await);
    }

    // The Anthropic route forwards the payload itself, so a compaction changes the payload and not the IR.
    let mut original = Some(body);
    if let Some((key, compacted)) = gateway.compact_idle(format, &call, &payload, &ir, &chosen, &config) {
        match read(&compacted) {
            Ok(shorter) => (payload, ir, original) = (compacted, shorter, None),
            Err(_) => {
                gateway.idle.remove(&key);
                warn!("[llm-switcher] idle compact: cache-reparse-failed; forwarding original request");
            }
        }
    }

    let asked = ir.model.clone();
    let model = map_model(&asked, &chosen.profile, format);
    if format == ClientFormat::CodeAssist && model.is_empty() {
        return Err(refuse(400, "The request names no model, and the main slot of the agy profile needs one (*)."));
    }
    let bifrost = gateway.bifrost.crosses(&gateway.client, &call.headers, &chosen.profile, &model).await;
    let out = out_format(&chosen.profile, &model);
    let route = if bifrost { "bifrost" } else { out_name(out) };
    let title = js::non_empty(&chosen.profile["name"]).unwrap_or_else(|| chosen.key.clone());
    say!("[llm-switcher] {name} -> {route} \"{asked}\" -> \"{model}\" [{title}]");

    let entry = json!({ "clientFormat": name, "outFormat": route, "profile": chosen.key, "model": model, "stream": ir.stream, "requestPreview": preview(&ir) });
    let mut turn = Turn::new(gateway, entry);
    turn.started = started;
    let trace = gateway.trace(format, &call.headers, &model);
    if let Some(trace) = &trace {
        // Bifrost converts nothing.
        let formats = (name, if bifrost { name } else { out_name(out) });
        let sent = original.clone().unwrap_or_else(|| js::to_json(&payload).into());
        turn.sample(turn::half(trace.clone(), &sent, call.agent(), formats, js::text(&chosen.profile["apiKey"])));
    }

    if bifrost {
        // The provider's own client reaches its own account through intact: only the key changes.
        let target = request::bifrost_headers(&call.headers, &chosen.profile).map(|h| (request::bifrost_url(&chosen.profile, format, call.query.as_deref(), call.streams), h));
        let expanded = if format == ClientFormat::Responses { compaction::expand(&mut payload) } else { Ok(false) };
        let ready = target.and_then(|t| if expanded? { Ok((t, None)) } else { Ok((t, original)) });
        let forward = Forward { format, trace: trace.as_ref(), model: &model, title: "Bifrost forward", preview: "(bifrost)", heals: None };
        return Ok(forward_as_is(turn, payload, ready, forward).await);
    }
    if format == ClientFormat::Anthropic && out == OutFormat::Anthropic {
        let ready = request::endpoint(&chosen.profile, out, &model, ir.stream, &call.headers).map(|target| (target, original));
        let forward = Forward { format, trace: trace.as_ref(), model: &model, title: "Direct forward", preview: "(direct forward)", heals: Some(&chosen.profile) };
        return Ok(forward_as_is(turn, payload, ready, forward).await);
    }
    // The IR holds all that the conversion needs, and a long history is many megabytes.
    drop((payload, original));
    Ok(convert(turn, format, &call, &chosen, ir, &asked, &model, out, trace).await)
}

struct Forward<'a> {
    format: ClientFormat,
    trace: Option<&'a String>,
    model: &'a str,
    title: &'static str,
    preview: &'static str,
    /// The profile, when the payload may be repaired.
    heals: Option<&'a Value>,
}

type Target = ((String, HeaderMap), Option<Bytes>);

/// Sends the payload in the format of the client. The bytes of the client go as they came, except when
/// something in them had to change.
async fn forward_as_is(mut turn: Turn, mut payload: Value, ready: Result<Target, String>, forward: Forward<'_>) -> Reply {
    let failed = |mut turn: Turn, error: &str| {
        warn!("[{}] {} error: {error}", js::text(&turn.entry["profile"]), forward.title);
        turn.fail(502, error);
        client_error(forward.format, 502, &format!("{} error: {error}", forward.title))
    };
    let ((url, mut headers), mut original) = match ready {
        Ok(ready) => ready,
        Err(error) => return failed(turn, &error),
    };
    if !forward.model.is_empty() && payload["model"] != forward.model {
        payload["model"] = forward.model.into();
        original = None;
    }
    let mut preview = forward.preview.to_owned();
    turn.gateway.debug(|| format!("{} to {url}", forward.title));
    if let Some(profile) = forward.heals {
        let healed = heal_anthropic(&mut payload);
        if healed.changed {
            original = None;
        }
        if !healed.notes.is_empty() {
            preview = format!("(direct forward, healed: {})", healed.notes.join("; "));
            turn.gateway.debug(|| format!("Healer (direct): {}", healed.notes.join("; ")));
        }
        if profile["thinkingMode"] == "off" && js::truthy(&payload["thinking"]) {
            payload.as_object_mut().map(|p| p.shift_remove("thinking"));
            original = None;
        }
    }
    let body = original.unwrap_or_else(|| js::to_json(&payload).into());
    drop(payload);
    set_trace(&mut headers, forward.trace);
    let mut answer = match turn.gateway.client.send(Method::POST, &url, headers, body).await {
        Ok(answer) => answer,
        Err(error) => return failed(turn, &error),
    };

    let (pipe, body) = piped();
    let mut reply = Response::new(body);
    *reply.status_mut() = reply::status(answer.status);
    for (name, value) in &answer.headers {
        if !HOP_BY_HOP.contains(&name.as_str()) && name != CONTENT_ENCODING {
            reply.headers_mut().append(name, value.clone());
        }
    }
    turn.streaming = true;
    turn.passed = Some((UsageTap::default(), preview));
    let sink = Sink { pipe, websocket: false };
    let watcher = sink.clone();
    let relay = async move {
        let (status, ok) = (answer.status, answer.ok());
        let mut error = Vec::new();
        loop {
            match answer.chunk().await {
                Ok(Some(chunk)) => {
                    if !ok && error.len() < 1200 {
                        error.extend_from_slice(&chunk);
                    }
                    if let Some((tokens, _)) = &mut turn.passed {
                        tokens.push(&chunk);
                    }
                    turn.tap(&chunk);
                    sink.bytes(chunk).await;
                }
                Ok(None) => break,
                // The status is sent already, so only the log can say that the stream broke.
                Err(err) => {
                    warn!("[DirectForward] Stream error: {err}");
                    sink.cut().await;
                    let mut entry = turn.seen();
                    (entry["status"], entry["error"]) = (502.into(), format!("stream interrupted: {err}").into());
                    return turn.end(entry);
                }
            }
        }
        let mut entry = turn.seen();
        entry["status"] = status.into();
        if ok {
            return turn.succeed(entry);
        }
        if !error.is_empty() {
            entry["error"] = js::head16(&String::from_utf8_lossy(&error), 300).into();
        }
        turn.end(entry);
    };
    spawn_for(relay, watcher);
    reply
}

/// Runs the writer of an answer until it ends or the client leaves.
fn spawn_for(work: impl Future<Output = ()> + Send + 'static, client: Sink) {
    tokio::spawn(async move { tokio::select! { () = work => {}, () = client.gone() => {} } });
}

/// Reads the token counts out of bytes that pass: the usage events of a stream, or the usage of a body.
#[derive(Default)]
pub struct UsageTap {
    line: Vec<u8>,
    seen: usize,
    prompt: f64,
    completion: f64,
}

impl UsageTap {
    const LIMIT: usize = 4 * 1024 * 1024;

    fn push(&mut self, chunk: &[u8]) {
        if self.seen > Self::LIMIT {
            return;
        }
        self.seen += chunk.len();
        let mut rest = chunk;
        while let Some(end) = rest.iter().position(|b| *b == b'\n') {
            self.line.extend_from_slice(&rest[..end]);
            rest = &rest[end + 1..];
            // A JSON body can have many lines.
            if self.line.starts_with(b"{") {
                self.line.push(b'\n');
            } else {
                self.read_line();
            }
        }
        self.line.extend_from_slice(rest);
    }

    fn read_line(&mut self) {
        let line = std::mem::take(&mut self.line);
        let Some(data) = std::str::from_utf8(&line).ok().and_then(|l| l.strip_prefix("data:")) else { return };
        if data.contains("\"usage") {
            self.take(js::parse(data.trim().as_bytes()));
        }
    }

    fn take(&mut self, data: Result<Value, String>) {
        let Ok(data) = data else { return };
        let response = &data["response"];
        let places = [&data["message"]["usage"], &data["usage"], &response["usage"], &response["usageMetadata"], &data["usageMetadata"]];
        let Some(usage) = places.into_iter().find(|u| u.is_object()) else { return };
        let n = |key: &str| usage[key].as_f64();
        let or_zero = |key: &str| n(key).unwrap_or(0.0);
        if let Some(input) = n("input_tokens") {
            self.prompt = input + or_zero("cache_read_input_tokens") + or_zero("cache_creation_input_tokens");
        }
        self.completion = n("output_tokens").unwrap_or(self.completion);
        // Gemini counts the thoughts apart, and bills them as output.
        self.prompt = n("promptTokenCount").unwrap_or(self.prompt);
        self.completion = n("candidatesTokenCount").map_or(self.completion, |c| c + or_zero("thoughtsTokenCount"));
    }

    pub fn end(&mut self) -> Value {
        if self.line.trim_ascii_start().starts_with(b"{") {
            let body = std::mem::take(&mut self.line);
            self.take(js::parse(&body));
        } else {
            self.read_line();
        }
        usage(self.prompt, self.completion)
    }
}

/// The error of an upstream, with what the user can do about it.
fn explain(status: u16, text: &str, model: &str, profile: &str) -> String {
    let message = Some(upstream_message(text)).filter(|m| !m.is_empty()).unwrap_or_else(|| format!("Upstream HTTP {status}"));
    let names_model = || [text, &message].iter().any(|t| t.to_lowercase().contains("model"));
    match status {
        404 if names_model() => format!("Model '{model}' is not available or has been deprecated on profile '{profile}' (HTTP 404: {message}). Open 'switch ui' to reconfigure your model."),
        401 | 403 => format!("API key for profile '{profile}' was rejected (HTTP {status}: {message}). Check credentials in 'switch ui'."),
        _ => message,
    }
}

#[allow(clippy::too_many_arguments)]
async fn convert(mut turn: Turn, format: ClientFormat, call: &Call, chosen: &Chosen, ir: Ir, asked: &str, model: &str, out: OutFormat, trace: Option<String>) -> Reply {
    if ir.opaque_compaction {
        turn.fail(400, "unsupported compaction state");
        return client_error(format, 400, "Cannot convert native or legacy compaction state; resume through its original Responses provider.");
    }
    let gateway = turn.gateway.clone();
    let slot = request::slot_of(asked, model, &chosen.profile, format);
    let mut prepared = match gateway.prepare(chosen, out, &ir, model, &call.headers, &slot) {
        Ok(prepared) => prepared,
        Err(error) => {
            turn.fail(500, &error);
            return client_error(format, 500, &format!("Gateway error: {error}"));
        }
    };
    set_trace(&mut prepared.headers, trace.as_ref());
    let (streams, compacts) = (ir.stream, ir.compaction);
    drop(ir);
    gateway.debug_request(&chosen.key, format, out, &prepared);

    let (mut answer, tools) = match gateway.ask(prepared, chosen, model).await {
        Ok(answer) => answer,
        Err(Failed::Network(error)) => {
            warn!("[{}] Network error: {error}", chosen.key);
            turn.fail(502, &error);
            return client_error(format, 502, &format!("Failed to connect to upstream: {error}"));
        }
        Err(Failed::Status { status, text, headers }) => {
            warn!("[{}] Error HTTP {status}: {}", chosen.key, js::head16(&text, 500));
            turn.fail(status, &text);
            return with_retry(client_error(format, status, &explain(status, &text, model, &chosen.key)), &headers);
        }
    };
    let shown = if asked.is_empty() { model } else { asked }.to_owned();

    if compacts {
        let summary = collect_summary(answer, out, streams).await.and_then(|s| s.response(&shown).map(|r| (r, s)));
        let (response, summary) = match summary {
            Ok(done) => done,
            Err(error) => {
                turn.fail(502, &error);
                return client_error(format, 502, &error);
            }
        };
        let entry = json!({ "status": 200, "responsePreview": "(compaction)", "tokens": usage(summary.answer.prompt, summary.answer.completion()) });
        let body = if streams { compaction::frames(response).iter().map(render::Frame::to_sse).collect() } else { js::to_json(&response) };
        turn.tap(body.as_bytes());
        turn.succeed(entry);
        return if streams { events(crate::net::full(body)) } else { reply::answer(200, "application/json", body) };
    }

    let mut normalizer = Normalizer::new(out);
    if !streams {
        let json = match answer.json().await {
            Ok(json) => json,
            Err(error) => {
                turn.fail(502, &error);
                return client_error(format, 502, &format!("Upstream returned non-JSON: {error}"));
            }
        };
        turn.answer.add(&normalizer.read(&json));
        if let Some(error) = turn.answer.error.clone() {
            turn.fail(502, &error);
            return client_error(format, 502, &format!("Upstream error: {error}"));
        }
        let body = js::to_json(&render::message(format, &shown, &turn.answer, &tools));
        let mut entry = turn.stream_entry(200);
        entry.as_object_mut().map(|e| e.shift_remove("stream"));
        let (thinking, text) = crate::formats::upstream::split_think_tags(&turn.answer.text);
        entry["thinkingChars"] = (js::len16(&turn.answer.thinking) + js::len16(&thinking)).into();
        entry["responsePreview"] = js::head16(&text, 300).into();
        turn.tap(body.as_bytes());
        turn.succeed(entry);
        return reply::answer(200, "application/json", body);
    }

    let (pipe, body) = piped();
    let sink = Sink { pipe, websocket: false };
    let watcher = sink.clone();
    let reply = events(body);
    turn.streaming = true;
    let profile = chosen.key.clone();
    let work = async move {
        let mut stream = Stream::new(format, &shown, tools);
        let error = pump(&mut answer, &mut normalizer, &mut turn, &mut stream, &sink, &profile).await;
        finish(turn, stream, &sink, error).await;
    };
    spawn_for(work, watcher);
    reply
}

/// Feeds the upstream events to the client until the stream ends or fails. Gives the error.
pub async fn pump(answer: &mut Answer, normalizer: &mut Normalizer, turn: &mut Turn, stream: &mut Stream, sink: &Sink, tag: &str) -> Option<String> {
    answer.as_events();
    stream.start();
    sink.send(turn, &stream.frames()).await;
    let (mut reader, mut payloads, mut any) = (sse::Reader::default(), Vec::new(), false);
    loop {
        let (read, last) = match answer.chunk().await {
            Ok(Some(chunk)) => (reader.feed(&chunk, &mut payloads), false),
            Ok(None) => (reader.end(&mut payloads), true),
            Err(error) => (Err(error), true),
        };
        for payload in payloads.drain(..) {
            any = true;
            let event = normalizer.read(&payload);
            turn.answer.add(&event);
            if event.error.is_some() {
                sink.send(turn, &stream.frames()).await;
                return event.error;
            }
            stream.event(&event);
        }
        sink.send(turn, &stream.frames()).await;
        if let Err(error) = read {
            warn!("[{tag}] Stream error: {error}");
            return Some(if error.is_empty() { "stream interrupted".into() } else { error });
        }
        if last {
            break;
        }
    }
    if !any {
        return Some("Upstream returned an empty stream".into());
    }
    // A clean close with no finish reason is a cut: shown as done, it hands the client half a tool call.
    (turn.answer.finish.is_none() && !reader.done).then(|| "Upstream stream ended before a finish reason".into())
}

/// Writes the end of a stream. An error is named, so the client can retry a cut answer. Gives the last frames.
pub async fn finish(mut turn: Turn, mut stream: Stream, sink: &Sink, error: Option<String>) -> Vec<render::Frame> {
    match &error {
        Some(error) => stream.error(error, None),
        None => stream.finish(turn.answer.finish, &Stats::from(&turn.answer)),
    }
    let frames = stream.frames();
    sink.send(&mut turn, &frames).await;
    match error {
        Some(error) => {
            let mut entry = turn.stream_entry(502);
            entry["error"] = js::head16(&error, 300).into();
            turn.end(entry);
        }
        None => turn.succeed(turn.stream_entry(200)),
    }
    frames
}

pub async fn collect_summary(answer: Answer, out: OutFormat, streams: bool) -> Result<compaction::Summary, String> {
    let mut summary = compaction::Summary::new(out);
    if streams {
        each_payload(answer, |payload| summary.add(payload)).await?;
        summary.end()?;
    } else {
        summary.add(&answer.json().await?)?;
    }
    Ok(summary)
}

async fn each_payload(mut answer: Answer, mut take: impl FnMut(&Value) -> Result<(), String>) -> Result<(), String> {
    let (mut reader, mut payloads) = (sse::Reader::default(), Vec::new());
    answer.as_events();
    loop {
        let chunk = answer.chunk().await?;
        let read = match &chunk {
            Some(chunk) => reader.feed(chunk, &mut payloads),
            None => reader.end(&mut payloads),
        };
        payloads.drain(..).try_for_each(|p| take(&p))?;
        read?;
        if chunk.is_none() {
            return Ok(());
        }
    }
}

// ---------- goal check ----------

impl Gateway {
    async fn check_goal(self: &Arc<Self>, call: &Call, chosen: &Chosen, payload: Value, ir: &Ir, evaluator: goalcheck::Evaluator, policy: &goalcheck::Policy) -> Reply {
        let format = ClientFormat::Anthropic;
        let model = map_model(&ir.model, &chosen.profile, format);
        let entry = json!({ "clientFormat": "anthropic", "outFormat": "goal-check", "profile": chosen.key, "model": model, "stream": ir.stream, "requestPreview": preview(ir) });
        let mut turn = Turn::new(self, entry);
        let session = idle::conversation_key(format, &call.headers, &payload);
        let started = std::time::Instant::now();
        let (decision, condition, native, scores) = match evaluator {
            goalcheck::Evaluator::Condition(condition) => {
                let config = self.store.load();
                let profiles = config.as_ref().map_or(&Value::Null, |c| &c["profiles"]);
                let ask_native = async { self.ask_evaluator(call, chosen, payload.clone(), ir, &model).await.unwrap_or_else(goalcheck::Native::Malformed) };
                // Each half has the limit of its own: one that hangs must not hide the answer of the other.
                let late = || format!("Request timed out after {}ms", policy.total_timeout.as_millis());
                let ask_jev = goalcheck::ask_jev(&self.client, policy, profiles, &payload, &condition);
                let (native, jev) = tokio::join!(tokio::time::timeout(policy.total_timeout, ask_native), tokio::time::timeout(policy.total_timeout, ask_jev));
                let native = native.unwrap_or_else(|_| goalcheck::Native::Malformed(late()));
                let jev = jev.unwrap_or_else(|_| goalcheck::Jev::Failed(late()));
                (goalcheck::combine(&native, &jev, policy), condition, native.to_json(), jev.scores())
            }
            goalcheck::Evaluator::Unsupported(reason) => {
                let decision = goalcheck::Decision::refused(format!("Unsupported evaluator format: {reason}"), "Unsupported evaluator");
                (decision, String::new(), Value::Null, Value::Null)
            }
            goalcheck::Evaluator::No => unreachable!("only an evaluator request comes here"),
        };
        let latency = started.elapsed().as_millis() as u64;
        say!("[llm-switcher:goal-check] session={} native={} verdict={} ({latency}ms)", js::head16(&session, 16), native["ok"], decision.kind);
        self.log_goal(json!({
            "sessionId": session, "condition": js::head16(&condition, 300), "nativeVerdict": native, "jevScores": scores, "verdict": decision.ok,
            "verdictType": decision.kind, "reason": decision.reason, "latencyMs": latency,
        }));
        let (message, frames) = goalcheck::answer(&decision, &model);
        turn.end(json!({ "status": 200, "responsePreview": format!("[goal-check:{}] {}", decision.kind, js::head16(&decision.reason, 100)) }));
        if ir.stream { events(crate::net::full(frames.iter().map(render::Frame::to_sse).collect::<String>())) } else { json_reply(200, &message) }
    }

    /// Asks the evaluator as an ordinary request, on the route that the request would take.
    async fn ask_evaluator(&self, call: &Call, chosen: &Chosen, mut payload: Value, ir: &Ir, model: &str) -> Result<goalcheck::Native, String> {
        let (format, profile) = (ClientFormat::Anthropic, &chosen.profile);
        let out = out_format(profile, model);
        let bifrost = self.bifrost.crosses(&self.client, &call.headers, profile, model).await;
        payload["model"] = model.into();
        let sent = if bifrost {
            let url = request::bifrost_url(profile, format, call.query.as_deref(), false);
            self.post(&url, request::bifrost_headers(&call.headers, profile)?, js::to_json(&payload).into()).await
        } else if out == OutFormat::Anthropic {
            let (url, headers) = request::endpoint(profile, out, model, ir.stream, &call.headers)?;
            heal_anthropic(&mut payload);
            if profile["thinkingMode"] == "off" {
                payload.as_object_mut().map(|p| p.shift_remove("thinking"));
            }
            self.post(&url, headers, js::to_json(&payload).into()).await
        } else {
            let slot = request::slot_of(&ir.model, model, profile, format);
            self.ask(self.prepare(chosen, out, ir, model, &call.headers, &slot)?, chosen, model).await.map(|(answer, _)| answer)
        };
        let answer = sent.map_err(|failed| match failed {
            Failed::Network(error) => error,
            Failed::Status { status, text, .. } => format!("Upstream HTTP {status}: {}", js::head16(&text, 150)),
        })?;
        let (mut normalizer, mut collected) = (Normalizer::new(out), Collector::default());
        let mut take = |payload: &Value| {
            let event = normalizer.read(payload);
            collected.add(&event);
            event.error.map_or(Ok(()), Err)
        };
        if answer.header("content-type").contains("application/json") {
            take(&answer.json().await?)?;
        } else {
            each_payload(answer, take).await?;
        }
        Ok(goalcheck::Native::parse(&collected.text))
    }
}

// ---------- idle compaction ----------

impl Gateway {
    /// The payload with a shorter history, and the key of its record. `None` leaves the request as it is.
    fn compact_idle(self: &Arc<Self>, format: ClientFormat, call: &Call, payload: &Value, ir: &Ir, chosen: &Chosen, config: &Value) -> Option<(String, Value)> {
        let policy = idle::policy(Some(config));
        let field = match format {
            ClientFormat::Anthropic if policy.enabled => "messages",
            ClientFormat::Responses if policy.enabled && policy.codex => "input",
            _ => return None,
        };
        let history = payload[field].as_array()?;
        // An opening prompt that many sessions share proves no identity: without one, nothing changes.
        let key = idle::cache_key(format, &call.headers, payload, &chosen.key, &chosen.profile, &policy)?;
        let visit = self.idle.visit(&key, history, &policy);
        let rewrite = |messages: Vec<Value>| {
            let mut next = payload.clone();
            next[field] = messages.into();
            (key.clone(), next)
        };
        // One prefix serves a whole window. A later pause can compact a longer one.
        let due = idle::is_due(&visit, payload, &policy);
        let compacted = if due { idle::compact(history, format, &policy).filter(|c| c.prefix > visit.prefix) } else { None };
        let Some(compacted) = compacted else { return visit.history.map(rewrite) };
        let generation = self.idle.create(&key, history, &compacted, &policy)?;
        let short = key[..12].to_owned();
        let next = compacted.history(history);
        let bytes = |list: &[Value]| list.iter().map(|v| js::to_json(v).len() + 1).sum::<usize>() + 1;
        let how = if policy.model.is_empty() { "deterministic prefix cached; no model called" } else { "configured summary requested" };
        say!("[llm-switcher] idle compact {short} [{}]: {} -> {} bytes; {how}", chosen.key, bytes(history), bytes(&next));
        if !policy.model.is_empty() {
            self.summarize(format, call, payload, field, chosen, &policy, key.clone(), generation, compacted, ir);
        }
        Some(rewrite(next))
    }

    /// Asks a model for a better replacement. It serves the next request, not this one.
    #[allow(clippy::too_many_arguments)]
    fn summarize(self: &Arc<Self>, format: ClientFormat, call: &Call, payload: &Value, field: &str, chosen: &Chosen, policy: &idle::Policy, key: String, generation: String, compacted: idle::Compacted, ir: &Ir) {
        let short = key[..12].to_owned();
        let mut prefix = payload.clone();
        if let Some(items) = prefix[field].as_array_mut() {
            items.truncate(compacted.prefix);
        }
        let Some(mut request) = parse::parse(format, &prefix, true).ok().and_then(|p| idle::summary_request(&p, policy)) else { return };
        request.system.clone_from(&ir.system);
        let model = map_model(&policy.model, &chosen.profile, format);
        let out = out_format(&chosen.profile, &model);
        let prepared = self.prepare(chosen, out, &request, &model, &call.headers, "");
        // What the key was made of, without the history.
        prefix[field] = Value::Null;
        let (this, headers, policy, chosen) = (self.clone(), call.headers.clone(), policy.clone(), Chosen { key: chosen.key.clone(), profile: chosen.profile.clone() });
        tokio::spawn(async move {
            let ask = async {
                let (answer, _) = this.ask(prepared?, &chosen, &model).await.map_err(|failed| match failed {
                    Failed::Network(_) => "summary-network-failed".to_owned(),
                    Failed::Status { status, .. } => format!("summary-upstream-refused ({status})"),
                })?;
                let text = idle::summary_text(&answer.json().await?, &policy);
                if text.is_empty() { Err("summary-empty".to_owned()) } else { Ok(text) }
            };
            let summary = match tokio::time::timeout(Duration::from_secs(30), ask).await.unwrap_or_else(|_| Err("summary-timeout".into())) {
                Ok(summary) => summary,
                Err(code) => return warn!("[llm-switcher] idle compact {short}: {code}"),
            };
            let config = this.store.load();
            let live = idle::policy(config.as_deref());
            let profile = config.as_ref().map_or(&Value::Null, |c| &c["profiles"][&chosen.key]);
            if live != policy || idle::cache_key(format, &headers, &prefix, &chosen.key, profile, &live).as_ref() != Some(&key) {
                return say!("[llm-switcher] idle compact {short}: summary discarded after configuration change");
            }
            let stored = this.idle.upgrade(&key, &generation, compacted.with_summary(&summary), &policy);
            say!("[llm-switcher] idle compact {short}: summary {}", if stored { "cached" } else { "discarded after a newer generation or history change" });
        });
    }
}

// ---------- count_tokens ----------

/// Claude Code measures its context with this call. An Anthropic upstream gives the real count; for any
/// other one it is an estimate.
pub async fn count_tokens(gateway: &Arc<Gateway>, call: Call, body: Bytes) -> Reply {
    let Some(payload) = js::parse(&body).ok().filter(Value::is_object) else { return client_error(ClientFormat::Anthropic, 400, "Invalid JSON body") };
    let config = gateway.store.load().unwrap_or_default();
    let chosen = request::choose(&config, Some(ClientFormat::Anthropic), &call.headers, call.query.as_deref()).ok().flatten();
    let counted = match chosen {
        Some(chosen) => tokio::time::timeout(Duration::from_secs(15), count_upstream(gateway, &call, &chosen.profile, &payload)).await.ok().flatten(),
        None => None,
    };
    let tokens = counted.unwrap_or_else(|| estimate_tokens(&payload).into());
    json_reply(200, &json!({ "input_tokens": tokens }))
}

async fn count_upstream(gateway: &Gateway, call: &Call, profile: &Value, payload: &Value) -> Option<Value> {
    let model = map_model(js::text(&payload["model"]), profile, ClientFormat::Anthropic);
    let bifrost = gateway.bifrost.crosses(&gateway.client, &call.headers, profile, &model).await;
    if !bifrost && out_format(profile, &model) != OutFormat::Anthropic {
        return None;
    }
    let (messages, mut headers) = request::endpoint(profile, OutFormat::Anthropic, &model, false, &call.headers).ok()?;
    let mut url = js::non_empty(&profile["endpoints"]["countTokens"]).unwrap_or_else(|| match messages.strip_suffix("/messages") {
        Some(base) => format!("{base}/messages/count_tokens"),
        None => messages,
    });
    let mut body = payload.clone();
    body["model"] = model.into();
    if bifrost {
        url = request::with_query(&url, call.query.as_deref());
        headers = request::bifrost_headers(&call.headers, profile).ok()?;
    } else {
        heal_anthropic(&mut body);
    }
    let answer = gateway.post(&url, headers, js::to_json(&body).into()).await.map_err(|failed| {
        let what = match failed {
            Failed::Network(error) => error,
            Failed::Status { status, .. } => format!("HTTP {status}"),
        };
        gateway.debug(|| format!("count_tokens upstream failed, using an estimate: {what}"));
    });
    let count = answer.ok()?.json().await.ok()?;
    Some(count["input_tokens"].clone()).filter(Value::is_number)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_property_that_is_a_type_name_becomes_a_schema() {
        let cleaned = clean_schema(&json!([{"cache_control": {}, "input_schema": {"$schema": "x", "properties": {"a": "object", "b": "string", "c": {"type": "object"}}}}]));
        let expected = r#"[{"input_schema":{"properties":{"a":{"type":"object","properties":{}},"b":{"type":"string"},"c":{"type":"object","properties":{}}},"type":"object"}}]"#;
        assert_eq!(js::to_json(&cleaned), expected);
    }

    #[test]
    fn it_reads_the_usage_of_a_stream_and_of_a_body() {
        let mut stream = UsageTap::default();
        for part in ["event: message_start\ndata: {\"message\":{\"usage\":{\"input_tokens\":5,\"cache_read_", "input_tokens\":7}}}\r\n\ndata: {\"usage\":{\"output_tokens\":9}}"] {
            stream.push(part.as_bytes());
        }
        assert_eq!(stream.end(), usage(12.0, 9.0));
        let mut body = UsageTap::default();
        body.push(b"{\n \"usageMetadata\": {\"promptTokenCount\": 3,\n");
        body.push(b" \"candidatesTokenCount\": 4, \"thoughtsTokenCount\": 2}}\n");
        assert_eq!(body.end(), usage(3.0, 6.0));
    }
}
