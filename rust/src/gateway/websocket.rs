//! The WebSocket transport of Codex. Turns run one at a time: two at once would mix their events.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use hyper::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderValue, UPGRADE};
use hyper::upgrade::Upgraded;
use hyper::{Method, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, watch};

use super::Gateway;
use super::convert::{Failed, check_model, collect_summary, finish, preview, pump};
use super::reply::{MAX_BODY, Pipe, Reply, responses_code, upstream_message};
use super::request::{self, Chosen, header, map_model, out_format, out_name};
use super::store::{codex_public_model, is_safe_model_name};
use super::turn::{self, Sink, Turn, usage, write_ws_frame};
use crate::formats::render::{Frame, Stats, Stream, Tools};
use crate::formats::upstream::{Finish, Normalizer};
use crate::formats::{ClientFormat, parse};
use crate::net::full;
use crate::wsframe::FrameReader;
use crate::{compaction, js, sse};

/// Codex sends only the new items of a turn and names the turn before; the gateway keeps the rest.
const HISTORY: usize = 8;
/// The output items that are valid input of the next turn.
const REPLAYED: [&str; 5] = ["message", "function_call", "custom_tool_call", "local_shell_call", "compaction"];

/// The answer to the handshake. Its model name is the official one, never the upstream name.
pub fn handshake(gateway: &Gateway, headers: &HeaderMap, query: Option<&str>) -> Reply {
    let accept = format!("{}258EAFA5-E914-47DA-95CA-C5AB0DC85B11", header(headers, "sec-websocket-key"));
    let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA1_FOR_LEGACY_USE_ONLY, accept.as_bytes());
    let accept = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, digest);
    let mut reply = Response::new(full(""));
    *reply.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
    let out = reply.headers_mut();
    out.insert(UPGRADE, HeaderValue::from_static("websocket"));
    out.insert("connection", HeaderValue::from_static("Upgrade"));
    out.insert("x-reasoning-included", HeaderValue::from_static("true"));
    out.insert("x-codex-turn-state", HeaderValue::from_static("ready"));
    if let Ok(value) = HeaderValue::from_str(&accept) {
        out.insert("sec-websocket-accept", value);
    }
    let config = gateway.store.load().unwrap_or_default();
    let chosen = request::choose(&config, Some(ClientFormat::Responses), headers, query).ok().flatten();
    // Codex compares the header with the model it asked for, so without an official name there is none.
    let name = chosen.map(|c| codex_public_model(&c.profile, "main").to_owned()).filter(|n| is_safe_model_name(n));
    if let Some(value) = name.and_then(|n| HeaderValue::from_str(&n).ok()) {
        out.insert("openai-model", value);
    }
    reply
}

/// Eight answers of a long session share its items: a copy for each would hold hundreds of megabytes.
type Items = Vec<Arc<Value>>;
type History = Mutex<VecDeque<(String, Items)>>;
/// The turns that may wait. Each can be as large as a whole request.
const WAITING: usize = 32;

struct Session {
    gateway: Arc<Gateway>,
    headers: HeaderMap,
    query: Option<String>,
    sink: Sink,
    history: History,
}

fn close_frame(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    write_ws_frame(&mut out, 8, payload);
    out
}

pub async fn serve(gateway: Arc<Gateway>, upgraded: Upgraded, headers: HeaderMap, query: Option<String>) {
    let (mut reader, mut writer) = tokio::io::split(TokioIo::new(upgraded));
    let (pipe, mut outgoing): (Pipe, _) = mpsc::channel(8);
    let sink = Sink { pipe, websocket: true };
    // An error in the channel is the end of the connection, after what was sent before it.
    let write = tokio::spawn(async move {
        while let Some(Ok(bytes)) = outgoing.recv().await {
            if writer.write_all(&bytes).await.is_err() || writer.flush().await.is_err() {
                break;
            }
        }
        let _ = writer.shutdown().await;
    });

    // Each turn remembers how many cancels came before it: one cancel stops the running turn and every
    // turn that waits.
    let (cancel, cancelled) = watch::channel(0u64);
    let (turns, mut waiting) = mpsc::channel::<(Value, u64)>(WAITING);
    let session = Arc::new(Session { gateway, headers, query, sink: sink.clone(), history: Mutex::default() });
    let runner = tokio::spawn(async move {
        while let Some((message, born)) = waiting.recv().await {
            let mut cancelled = cancelled.clone();
            tokio::select! {
                biased;
                _ = cancelled.wait_for(|now| *now != born) => {}
                () = session.sink.gone() => {}
                () = session.turn(message) => {}
            }
        }
    });

    let mut frames = FrameReader::new(false, MAX_BODY as u64);
    let mut buffer = vec![0; 16 * 1024];
    'read: while let Ok(n @ 1..) = reader.read(&mut buffer).await {
        for frame in frames.push(&buffer[..n]) {
            match frame.kind.as_str() {
                "error" => {
                    // 1009: the message is too big. The reader stopped, so the connection cannot go on.
                    let code: u16 = if frame.reason.is_some_and(|r| r.contains("exceeds")) { 1009 } else { 1002 };
                    sink.bytes(close_frame(&code.to_be_bytes())).await;
                    break 'read;
                }
                "close" => {
                    sink.bytes(close_frame(&[])).await;
                    break 'read;
                }
                "ping" => {
                    let mut pong = Vec::new();
                    write_ws_frame(&mut pong, 10, &frame.payload);
                    sink.bytes(pong).await;
                }
                "text" => {
                    let message = match js::parse(&frame.payload) {
                        Ok(message) => message,
                        Err(error) => {
                            warn!("[llm-switcher:ws] Bad WS message JSON: {error}");
                            continue;
                        }
                    };
                    let or_empty = |v: &Value| if js::truthy(v) { v.clone() } else { json!({}) };
                    let echo = match js::text(&message["type"]) {
                        "response.create" => {
                            let born = *cancel.borrow();
                            if turns.try_send((message, born)).is_err() {
                                // 1013: try again later.
                                sink.bytes(close_frame(&1013u16.to_be_bytes())).await;
                                break 'read;
                            }
                            continue;
                        }
                        "response.cancel" => {
                            cancel.send_modify(|n| *n += 1);
                            continue;
                        }
                        "session.update" => json!({ "type": "session.updated", "session": or_empty(&message["session"]) }),
                        "conversation.item.create" => json!({ "type": "conversation.item.created", "item": or_empty(&message["item"]) }),
                        _ => continue,
                    };
                    let mut out = Vec::new();
                    write_ws_frame(&mut out, 1, js::to_json(&echo).as_bytes());
                    sink.bytes(out).await;
                }
                _ => {}
            }
        }
    }
    cancel.send_modify(|n| *n += 1);
    drop(turns);
    let _ = runner.await;
    sink.cut().await;
    let _ = write.await;
}

fn input_items(input: Value) -> Items {
    let items = match input {
        Value::String(text) if !text.is_empty() => vec![json!({ "type": "message", "role": "user", "content": [{ "type": "input_text", "text": text }] })],
        Value::Array(items) => items,
        _ => Vec::new(),
    };
    items.into_iter().map(Arc::new).collect()
}

impl Session {
    /// Codex ends a turn only on a terminal event, so a failure sends the whole sequence.
    async fn failed(&self, model: &str, message: &str, code: &str) {
        let mut stream = Stream::new(ClientFormat::Responses, if model.is_empty() { "main" } else { model }, Tools::default());
        stream.start();
        stream.error(message, Some(code));
        self.send(&stream.frames()).await;
    }

    async fn send(&self, frames: &[Frame]) {
        let mut out = Vec::new();
        for frame in frames {
            write_ws_frame(&mut out, 1, js::to_json(&frame.data).as_bytes());
        }
        self.sink.bytes(out).await;
    }

    fn remember(&self, response: &Value, output: &Value, mut input: Items) {
        let Some(id) = js::non_empty(&response["id"]) else { return };
        input.extend(output.as_array().into_iter().flatten().filter(|i| REPLAYED.contains(&js::text(&i["type"]))).cloned().map(Arc::new));
        let mut history = self.history.lock().unwrap();
        history.retain(|(known, _)| *known != id);
        history.push_back((id, input));
        while history.len() > HISTORY {
            history.pop_front();
        }
    }

    fn remember_from(&self, frames: &[Frame], input: Items) {
        if let Some(done) = frames.iter().find(|f| f.event == Some("response.completed")) {
            let response = &done.data["response"];
            self.remember(response, &response["output"], input);
        }
    }

    async fn turn(&self, mut payload: Value) {
        let model = js::text(&payload["model"]).to_owned();
        if let Err(error) = check_model(&payload) {
            return self.failed(&model, error, "invalid_request_error").await;
        }
        let Some(config) = self.gateway.store.load() else {
            return self.failed(&model, &self.gateway.not_loaded(), "server_error").await;
        };
        let chosen = match request::choose(&config, Some(ClientFormat::Responses), &self.headers, self.query.as_deref()) {
            Ok(Some(chosen)) => chosen,
            Ok(None) => return self.failed(&model, "Proxy is currently OFF for responses.", "server_error").await,
            Err(error) => return self.failed(&model, &error, "server_error").await,
        };
        let mut input = input_items(payload["input"].take());
        if js::truthy(&payload["previous_response_id"]) {
            let id = js::to_string(&payload["previous_response_id"]);
            let earlier = self.history.lock().unwrap().iter().find(|(known, _)| *known == id).map(|(_, items)| items.clone());
            let Some(mut earlier) = earlier else {
                let message = format!("Previous response {} is not known on this connection.", js::head16(&id, 80));
                return self.failed(&model, &message, "previous_response_not_found").await;
            };
            earlier.append(&mut input);
            input = earlier;
        }
        if payload["generate"] == false {
            return self.warm_up(&model, input).await;
        }
        if let Some(fields) = payload.as_object_mut() {
            fields.shift_remove("previous_response_id");
        }
        payload["input"] = input.iter().map(|item| Value::clone(item)).collect();

        let mapped = map_model(&model, &chosen.profile, ClientFormat::Responses);
        if self.gateway.bifrost.crosses(&self.gateway.client, &self.headers, &chosen.profile, &mapped).await {
            return self.cross(&chosen, payload, input, &mapped).await;
        }
        self.convert(&chosen, payload, input, &model, &mapped).await;
    }

    /// A `generate: false` frame hands over the tools of the session. It needs no model.
    async fn warm_up(&self, model: &str, input: Items) {
        let mut stream = Stream::new(ClientFormat::Responses, if model.is_empty() { "main" } else { model }, Tools::default());
        stream.start();
        stream.finish(Some(Finish::Stop), &Stats::default());
        let frames = stream.frames();
        self.remember_from(&frames, input);
        self.send(&frames).await;
    }

    async fn convert(&self, chosen: &Chosen, payload: Value, input: Items, asked: &str, model: &str) {
        let (gateway, format) = (&self.gateway, ClientFormat::Responses);
        let mut ir = match parse::parse(format, &payload, false) {
            Ok(ir) => ir,
            Err(error) => return self.failed(asked, &format!("Cannot parse responses request: {error}"), "invalid_request_error").await,
        };
        ir.stream = true;
        let out = out_format(&chosen.profile, model);
        let title = js::non_empty(&chosen.profile["name"]).unwrap_or_else(|| chosen.key.clone());
        say!("[llm-switcher:ws] responses -> {} \"{asked}\" -> \"{model}\" [{title}]", out_name(out));
        let entry = json!({ "clientFormat": "responses-ws", "outFormat": out_name(out), "profile": chosen.key, "model": model, "stream": true, "requestPreview": preview(&ir) });
        let mut turn = Turn::new(gateway, entry);

        let slot = request::slot_of(asked, model, &chosen.profile, format);
        let mut prepared = match gateway.prepare(chosen, out, &ir, model, &self.headers, &slot) {
            Ok(prepared) => prepared,
            Err(error) => {
                turn.fail(500, &error);
                return self.failed(asked, &error, "server_error").await;
            }
        };
        if let Some(trace) = gateway.lab.trace_for(model) {
            if let Ok(value) = HeaderValue::from_str(&trace) {
                prepared.headers.insert("x-intact-trace", value);
            }
            let agent = header(&self.headers, "user-agent");
            turn.sample(turn::half(trace, js::to_json(&payload).as_bytes(), agent, ("responses", out_name(out)), js::text(&chosen.profile["apiKey"])));
        }
        let compacts = ir.compaction;
        drop((ir, payload));
        gateway.debug_request(&format!("{}:ws", chosen.key), format, out, &prepared);

        let (mut answer, tools) = match gateway.ask(prepared, chosen, model).await {
            Ok(answer) => answer,
            Err(Failed::Network(error)) => {
                warn!("[{}:ws] Network error: {error}", chosen.key);
                turn.fail(502, &error);
                return self.failed(model, &format!("Failed to connect to upstream: {error}"), "server_error").await;
            }
            Err(Failed::Status { status, text, .. }) => {
                warn!("[{}:ws] Error HTTP {status}: {}", chosen.key, js::head16(&text, 500));
                turn.fail(status, &text);
                let message = Some(upstream_message(&text)).filter(|m| !m.is_empty()).unwrap_or_else(|| format!("Upstream HTTP {status}"));
                return self.failed(model, &message, responses_code(status, &message)).await;
            }
        };
        turn.streaming = true;
        let shown = if asked.is_empty() { model } else { asked };
        if compacts {
            let summary = collect_summary(answer, out, true).await.and_then(|s| s.response(shown).map(|r| (r, s)));
            let (response, summary) = match summary {
                Ok(done) => done,
                Err(error) => {
                    turn.fail(502, &error);
                    return self.failed(model, &error, "server_error").await;
                }
            };
            self.remember(&response, &response["output"], Vec::new());
            self.sink.send(&mut turn, &compaction::frames(response)).await;
            return turn.succeed(json!({ "status": 200, "responsePreview": "(compaction)", "tokens": usage(summary.answer.prompt, summary.answer.completion()) }));
        }
        let mut stream = Stream::new(format, shown, tools);
        let error = pump(&mut answer, &mut Normalizer::new(out), &mut turn, &mut stream, &self.sink, &format!("{}:ws", chosen.key)).await;
        let frames = finish(turn, stream, &self.sink, error).await;
        self.remember_from(&frames, input);
    }

    /// intact speaks HTTP and keeps no state of a socket, so the turn is one request with the whole
    /// conversation, and each event goes back unchanged.
    async fn cross(&self, chosen: &Chosen, mut payload: Value, input: Items, model: &str) {
        let entry = json!({ "clientFormat": "responses-ws", "outFormat": "bifrost", "profile": chosen.key, "model": model, "stream": true, "requestPreview": "(bifrost)" });
        let mut turn = Turn::new(&self.gateway, entry);
        let headers = compaction::expand(&mut payload).and_then(|_| request::bifrost_headers(&self.headers, &chosen.profile));
        let mut headers = match headers {
            Ok(headers) => headers,
            Err(error) => {
                turn.fail(500, &error);
                return self.failed(model, &error, "server_error").await;
            }
        };
        let names: Vec<_> = headers.keys().filter(|n| **n == UPGRADE || n.as_str().starts_with("sec-websocket-")).cloned().collect();
        for name in names {
            headers.remove(name);
        }
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
        if let Some(fields) = payload.as_object_mut() {
            fields.shift_remove("type");
        }
        payload["model"] = model.into();
        payload["stream"] = true.into();
        let url = request::bifrost_url(&chosen.profile, ClientFormat::Responses, self.query.as_deref(), true);
        let sent = self.gateway.client.send(Method::POST, &url, headers, js::to_json(&payload).into()).await;
        drop(payload);
        let mut answer = match sent {
            Ok(answer) => answer,
            Err(error) => {
                turn.fail(502, &error);
                return self.failed(model, &format!("Bifrost forward error: {error}"), "server_error").await;
            }
        };
        if !answer.ok() {
            let status = answer.status;
            let text = answer.text().await;
            turn.fail(status, &text);
            let message = Some(upstream_message(&text)).filter(|m| !m.is_empty()).unwrap_or_else(|| format!("Upstream HTTP {status}"));
            return self.failed(model, &message, responses_code(status, &message)).await;
        }
        turn.streaming = true;

        // With store:false the response at the end has no output; its items came as events before.
        let (mut items, mut completed, mut ended) = (Vec::new(), false, None);
        let (mut reader, mut events) = (sse::Reader::default(), Vec::new());
        let error = loop {
            let (read, last) = match answer.chunk().await {
                Ok(Some(chunk)) => (reader.feed(&chunk, &mut events), false),
                Ok(None) => (reader.end(&mut events), true),
                Err(error) => (Err(error), true),
            };
            let mut out = Vec::new();
            for event in events.drain(..) {
                write_ws_frame(&mut out, 1, js::to_json(&event).as_bytes());
                match js::text(&event["type"]) {
                    "response.output_item.done" if js::truthy(&event["item"]) => items.push(event["item"].clone()),
                    kind @ ("response.completed" | "response.incomplete" | "response.failed") => {
                        (completed, ended) = (kind == "response.completed", Some(event["response"].clone()));
                    }
                    _ => {}
                }
            }
            if !out.is_empty() {
                self.sink.bytes(out).await;
            }
            if last || read.is_err() {
                break read.err().map(|e| format!("stream interrupted: {e}"));
            }
        };
        let error = error.or_else(|| ended.is_none().then(|| "the Bifrost stream ended before response.completed".into()));
        if let (None, Some(error)) = (&ended, &error) {
            self.failed(model, error, "server_error").await;
        }
        let mut entry = json!({ "status": if error.is_some() { 502 } else { 200 } });
        if let Some(response) = ended {
            entry["tokens"] = usage(js::number(&response["usage"]["input_tokens"]).max(0.0), js::number(&response["usage"]["output_tokens"]).max(0.0));
            if completed {
                let output = response["output"].as_array().filter(|o| !o.is_empty()).cloned().unwrap_or(items);
                self.remember(&response, &output.into(), input);
            }
        }
        if let Some(error) = error {
            entry["error"] = error.into();
        }
        turn.end(entry);
    }
}
