//! One logged exchange, and the way of its answer to the client.

use std::sync::Arc;
use std::time::Instant;

use bytes::Bytes;
use serde_json::{Value, json};

use super::Gateway;
use super::contract::{self, Half, Tap};
use super::convert::UsageTap;
use super::reply::{Pipe, cut};
use crate::formats::render::Frame;
use crate::formats::upstream::Collector;
use crate::js;

/// Ends in the request log exactly once. A client that leaves drops the future that owns the turn, and
/// the drop writes the 499.
pub struct Turn {
    pub gateway: Arc<Gateway>,
    /// The fields of the log entry that are known at the start.
    pub entry: Value,
    /// What the upstream sent so far.
    pub answer: Collector,
    /// The token counts and the log preview of an answer that goes to the client as it comes.
    pub passed: Option<(UsageTap, String)>,
    /// When the request came.
    pub started: Instant,
    half: Option<(Half, Tap)>,
    pub streaming: bool,
    ended: bool,
}

pub fn usage(prompt: f64, completion: f64) -> Value {
    json!({ "prompt": js::num(prompt), "completion": js::num(completion) })
}

impl Turn {
    pub fn new(gateway: &Arc<Gateway>, entry: Value) -> Self {
        Self { gateway: gateway.clone(), entry, answer: Collector::default(), passed: None, started: Instant::now(), half: None, streaming: false, ended: false }
    }

    /// Copies this exchange for the contract lab.
    pub fn sample(&mut self, half: Half) {
        self.half = Some((half, Tap::default()));
    }

    pub fn tap(&mut self, data: &[u8]) {
        if let Some((_, tap)) = &mut self.half {
            tap.push(data);
        }
    }

    pub fn end(&mut self, extra: Value) {
        if std::mem::replace(&mut self.ended, true) {
            return;
        }
        let mut entry = std::mem::take(&mut self.entry);
        entry["duration"] = (self.started.elapsed().as_millis() as u64).into();
        entry["tokens"] = usage(0.0, 0.0);
        for (key, value) in extra.as_object().into_iter().flatten() {
            entry[key.as_str()] = value.clone();
        }
        self.gateway.log_request(entry);
    }

    /// The log fields of what went to the client so far.
    pub fn seen(&mut self) -> Value {
        match &mut self.passed {
            Some((tokens, preview)) => json!({ "tokens": tokens.end(), "responsePreview": preview }),
            None => json!({ "tokens": usage(self.answer.prompt, self.answer.completion()), "responsePreview": js::head16(&self.answer.text, 300) }),
        }
    }

    pub fn fail(&mut self, status: u16, error: &str) {
        self.end(json!({ "status": status, "error": js::head16(error, 300) }));
    }

    /// The client has a whole answer. Only then does its half go to intact: any other half would show as a
    /// loss that no converter made.
    pub fn succeed(&mut self, extra: Value) {
        if let Some((mut half, tap)) = self.half.take() {
            half.response = tap.text();
            self.gateway.lab.upload(half);
        }
        self.end(extra);
    }

    /// The log entry of an answer that came as events.
    pub fn stream_entry(&self, status: u16) -> Value {
        json!({
            "status": status, "stream": true, "tokens": usage(self.answer.prompt, self.answer.completion()),
            "thinkingChars": js::len16(&self.answer.thinking), "responsePreview": js::head16(&self.answer.text, 300),
        })
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        if self.ended {
            return;
        }
        let profile = js::text(&self.entry["profile"]).to_owned();
        self.gateway.debug(|| format!("[{profile}] Client connection closed before the answer ended; the upstream request ends too"));
        let mut entry = self.seen();
        entry["status"] = 499.into();
        entry["error"] = if self.streaming { "client disconnected mid-stream" } else { "client disconnected" }.into();
        self.end(entry);
    }
}

/// The client end of a stream: the body of an HTTP answer or a WebSocket. A slow client makes `send`
/// wait, so the gateway does not read the whole upstream answer into memory.
#[derive(Clone)]
pub struct Sink {
    pub pipe: Pipe,
    pub websocket: bool,
}

impl Sink {
    /// A client that left also ends the turn, which waits on `gone` next to its work.
    pub async fn send(&self, turn: &mut Turn, frames: &[Frame]) {
        if frames.is_empty() {
            return;
        }
        let mut out = Vec::new();
        for frame in frames {
            let sse = if self.websocket && turn.half.is_none() { String::new() } else { frame.to_sse() };
            turn.tap(sse.as_bytes());
            if self.websocket {
                write_ws_frame(&mut out, 1, js::to_json(&frame.data).as_bytes());
            } else {
                out.extend_from_slice(sse.as_bytes());
            }
        }
        self.bytes(out).await;
    }

    pub async fn bytes(&self, data: impl Into<Bytes>) {
        let _ = self.pipe.send(Ok(data.into())).await;
    }

    pub async fn cut(&self) {
        let _ = self.pipe.send(Err(cut())).await;
    }

    pub async fn gone(&self) {
        self.pipe.closed().await;
    }
}

pub fn write_ws_frame(out: &mut Vec<u8>, opcode: u8, payload: &[u8]) {
    out.push(0x80 | opcode);
    match payload.len() {
        n @ 0..=125 => out.push(n as u8),
        n @ 126..=65535 => {
            out.push(126);
            out.extend_from_slice(&(n as u16).to_be_bytes());
        }
        n => {
            out.push(127);
            out.extend_from_slice(&(n as u64).to_be_bytes());
        }
    }
    out.extend_from_slice(payload);
}

/// The half of a request, before its answer.
pub fn half(trace: String, request: &[u8], user_agent: &str, formats: (&'static str, &'static str), opener_key: &str) -> Half {
    Half {
        trace,
        request: contract::cap(request),
        response: String::new(),
        tool_version: contract::tool_version(user_agent),
        in_format: formats.0,
        out_format: formats.1,
        opener_key: opener_key.to_owned(),
    }
}
