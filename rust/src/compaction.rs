//! The compaction capsule: a summary that takes the place of a Codex history. It is not ciphertext of
//! OpenAI. intact reads and writes the same format.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};

use crate::formats::OutFormat;
use crate::formats::render::Frame;
use crate::formats::upstream::{Collector, Finish, Normalizer, split_think_tags};
use crate::js;

pub const PREFIX: &str = "llm-gateway-compact-v1:";
pub const INSTRUCTION: &str = "Summarize this conversation so it can replace the history. Keep the user task, decisions and reasons, changed files and commands, resolved errors and pending work. Write a complete, concise summary that a continuing agent can use without the original transcript.";
pub const MAX_SUMMARY: usize = 24 * 1024;

pub fn encode(summary: &str) -> String {
    format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(js::to_json(&json!({ "summary": summary }))))
}

pub fn decode(capsule: &str) -> Result<String, String> {
    let encoded = capsule
        .strip_prefix(PREFIX)
        .ok_or("Cannot convert native or legacy compaction state; resume through its original Responses provider.")?;
    let summary = URL_SAFE_NO_PAD.decode(encoded).ok().and_then(|bytes| js::parse(&bytes).ok()).and_then(|item| js::non_empty(&item["summary"]));
    summary.filter(|s| !s.trim().is_empty()).ok_or_else(|| "Invalid gateway compaction capsule; history was not forwarded.".into())
}

pub fn as_history(summary: &str) -> String {
    format!("Conversation summary from an earlier turn:\n{summary}")
}

/// Turns the capsules of an input into user messages, for an upstream that gets the request as it is.
pub fn expand(payload: &mut Value) -> Result<bool, String> {
    let mut changed = false;
    for item in payload.get_mut("input").and_then(Value::as_array_mut).into_iter().flatten() {
        let capsule = js::text(&item["encrypted_content"]);
        if item["type"] == "compaction" && capsule.starts_with(PREFIX) {
            let text = as_history(&decode(capsule)?);
            *item = json!({ "type": "message", "role": "user", "content": [{ "type": "input_text", "text": text }] });
            changed = true;
        }
    }
    Ok(changed)
}

/// Collects the summary that an upstream writes. An answer that is cut, or that calls a tool, is refused:
/// the history it would replace is gone afterwards.
pub struct Summary {
    format: OutFormat,
    normalizer: Normalizer,
    pub answer: Collector,
    stopped: bool,
}

impl Summary {
    pub fn new(format: OutFormat) -> Self {
        Self { format, normalizer: Normalizer::new(format), answer: Collector::default(), stopped: false }
    }

    pub fn add(&mut self, payload: &Value) -> Result<(), String> {
        let raw = if js::truthy(&payload["response"]) { &payload["response"] } else { payload };
        let each = |list: &str, key: &str| raw[list].as_array().into_iter().flatten().map(|c| c[key].clone()).collect::<Vec<_>>();
        let (reasons, accepted): (_, &[&str]) = match self.format {
            OutFormat::Chat => (each("choices", "finish_reason"), &["stop"]),
            OutFormat::Vertex => (each("candidates", "finishReason"), &["STOP"]),
            OutFormat::Anthropic => (vec![raw["stop_reason"].clone(), raw["delta"]["stop_reason"].clone()], &["end_turn", "stop_sequence"]),
        };
        if reasons.iter().any(|r| js::truthy(r) && !accepted.contains(&js::text(r))) {
            return Err("Upstream returned an incomplete compaction summary.".into());
        }
        self.stopped |= raw["type"] == "message_stop";
        let event = self.normalizer.read(payload);
        self.answer.add(&event);
        if let Some(error) = &self.answer.error {
            return Err(error.clone());
        }
        if self.answer.text.len() > MAX_SUMMARY {
            return Err("Compaction summary exceeds the 24 KiB limit.".into());
        }
        Ok(())
    }

    /// The end of a stream, as opposed to one whole answer.
    pub fn end(&self) -> Result<(), String> {
        if self.format == OutFormat::Anthropic && !self.stopped {
            return Err("Compaction stream ended before message_stop.".into());
        }
        Ok(())
    }

    /// The answer to a client that asked for a compaction.
    pub fn response(&self, model: &str) -> Result<Value, String> {
        let summary = split_think_tags(&self.answer.text).1;
        let summary = summary.trim_matches(js::is_space);
        if self.answer.finish != Some(Finish::Stop) || !self.answer.tools.is_empty() || summary.is_empty() {
            return Err("Compaction requires a complete text summary without tool calls; upstream returned incomplete or invalid output.".into());
        }
        if summary.len() > MAX_SUMMARY {
            return Err("Compaction summary exceeds the 24 KiB limit; history was not replaced.".into());
        }
        let item = json!({ "type": "compaction", "id": format!("cmp_{}", js::uuid()), "encrypted_content": encode(summary) });
        Ok(json!({ "id": format!("resp_{}", js::uuid()), "object": "response", "status": "completed", "model": model, "output": [item] }))
    }
}

/// The events of a stream that carries only the finished compaction.
pub fn frames(response: Value) -> [Frame; 3] {
    let mut started = response.clone();
    started["status"] = "in_progress".into();
    started["output"] = json!([]);
    let item = response["output"][0].clone();
    let frame = |event, data| Frame { event: Some(event), data };
    [
        frame("response.created", json!({ "type": "response.created", "sequence_number": 0, "response": started })),
        frame("response.output_item.done", json!({ "type": "response.output_item.done", "sequence_number": 1, "output_index": 0, "item": item })),
        frame("response.completed", json!({ "type": "response.completed", "sequence_number": 2, "response": response })),
    ]
}
