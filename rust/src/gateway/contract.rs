//! The contract lab, gateway half: a sampled request carries a trace id to intact, and this side of the
//! exchange is uploaded after the answer. Nothing here delays, fails or changes the answer of a tool.

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use hyper::Method;
use hyper::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue};
use serde_json::{Map, Value, json};

use super::store::{ContractLab, Store, contract_lab};
use crate::js;
use crate::net::Client;

const POLICY_REFRESH_MS: u64 = 10 * 60 * 1000;
const MAX_QUEUE: usize = 32;
/// intact answers 413 to a larger side.
pub const MAX_HALF_BYTES: usize = 4 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

pub fn is_trace_id(id: &str) -> bool {
    (16..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// The text after the first slash of the User-Agent. intact answers 400 to anything but a version.
pub fn tool_version(user_agent: &str) -> String {
    let version = user_agent.split(' ').next().and_then(|first| first.split_once('/')).map_or("", |(_, v)| v);
    let core = version.find(['-', '+']).unwrap_or(version.len());
    let (numbers, suffix) = version.split_at(core);
    let is_number = |n: &str| (1..=5).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit());
    let is_suffix = suffix.is_empty() || (2..=33).contains(&suffix.len()) && suffix[1..].bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.');
    let is_version = numbers.split('.').count() == 3 && numbers.split('.').all(is_number) && is_suffix;
    if is_version { version.to_owned() } else { String::new() }
}

/// `1.2.3+20260102T030405Z`: the version of this program and the time of its file.
static SWITCHER_VERSION: LazyLock<String> = LazyLock::new(|| {
    let built = std::env::current_exe().and_then(std::fs::metadata).and_then(|m| m.modified()).ok();
    let secs = built.and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(js::now_ms() / 1000, |d| d.as_secs());
    let version = env!("CARGO_PKG_VERSION").split('-').next().unwrap_or_default();
    format!("{version}+{}", utc_stamp(secs))
});

fn utc_stamp(secs: u64) -> String {
    let (days, rest) = (secs / 86_400, secs % 86_400);
    // The calendar of 400 years, counted from 0000-03-01.
    let shifted = days + 719_468;
    let (era, day) = (shifted / 146_097, shifted % 146_097);
    let year = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    let march = (5 * day + 2) / 153;
    let (month, day) = (if march < 10 { march + 3 } else { march - 9 }, day - (153 * march + 2) / 5 + 1);
    let year = era * 400 + year + u64::from(month <= 2);
    format!("{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z", rest / 3600, rest / 60 % 60, rest % 60)
}

// ---------- the mask ----------
// A half leaves this machine, so every string becomes "x" of the same length, except the values that
// the reducer of intact reads. An allowlist: a new content field is masked by default.

static ENUM_KEYS: LazyLock<HashSet<&str>> =
    LazyLock::new(|| ["type", "role", "object", "finish_reason", "stop_reason", "status", "event", "model"].into());
/// The keys under these hold user data, so the keys are masked too.
static DATA_PARENTS: LazyLock<HashSet<&str>> =
    LazyLock::new(|| ["args", "arguments", "metadata", "client_metadata", "extra_body", "headers"].into());

fn is_name(text: &str, extra: &[u8]) -> bool {
    (1..=64).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_alphanumeric() || extra.contains(&b))
}

fn mask_text(text: &str) -> String {
    "x".repeat(text.len())
}

fn mask(value: &Value, key: &str, in_data: bool) -> Value {
    match value {
        Value::String(text) => {
            if !in_data && ENUM_KEYS.contains(key) && is_name(text, b"_.:/-") {
                return value.clone();
            }
            let t = text.trim_matches(js::is_space);
            let is_json = t.starts_with('{') && t.ends_with('}') || t.starts_with('[') && t.ends_with(']');
            let inner = if is_json { js::parse(t.as_bytes()).ok() } else { None };
            inner.map_or_else(|| mask_text(text), |v| js::to_json(&mask(&v, key, true))).into()
        }
        Value::Array(items) => items.iter().map(|v| mask(v, key, in_data)).collect(),
        Value::Object(fields) => {
            let masked = fields.iter().enumerate().map(|(i, (k, v))| {
                let data = in_data || DATA_PARENTS.contains(k.as_str()) || k == "input" && v.is_object();
                (if in_data { format!("k{i}") } else { k.clone() }, mask(v, k, data))
            });
            Value::Object(masked.collect::<Map<_, _>>())
        }
        other => other.clone(),
    }
}

/// Masks a request or a response body: JSON, SSE, or anything else as one text.
fn mask_half(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    if let Ok(v) = js::parse(text.as_bytes()) {
        return js::to_json(&mask(&v, "", false));
    }
    if !text.split('\n').any(|l| l.starts_with("data:")) {
        return mask_text(text);
    }
    let line = |line: &str| {
        if line.is_empty() || line.starts_with(':') {
            return line.to_owned();
        }
        if let Some(name) = line.strip_prefix("event:").map(str::trim) {
            return if is_name(name, b"_.:-") { line.to_owned() } else { format!("event: {}", mask_text(name)) };
        }
        let Some(data) = line.strip_prefix("data:").map(str::trim) else { return mask_text(line) };
        if data == "[DONE]" {
            return line.to_owned();
        }
        format!("data: {}", js::parse(data.as_bytes()).map_or_else(|_| mask_text(data), |v| js::to_json(&mask(&v, "", false))))
    };
    let lines = text.split('\n').map(|raw| raw.strip_suffix('\r').map_or_else(|| line(raw), |l| line(l) + "\r"));
    lines.collect::<Vec<_>>().join("\n")
}

// ---------- the lab ----------

/// Copies what the gateway writes to the client. A side over the limit is dropped whole, not cut.
#[derive(Default)]
pub struct Tap {
    bytes: Vec<u8>,
    over: bool,
}

impl Tap {
    pub fn push(&mut self, data: &[u8]) {
        self.over |= self.bytes.len() + data.len() > MAX_HALF_BYTES;
        if self.over {
            self.bytes = Vec::new();
        } else {
            self.bytes.extend_from_slice(data);
        }
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }
}

pub fn cap(bytes: &[u8]) -> String {
    if bytes.len() > MAX_HALF_BYTES { String::new() } else { String::from_utf8_lossy(bytes).into_owned() }
}

pub struct Half {
    pub trace: String,
    pub request: String,
    pub response: String,
    pub tool_version: String,
    pub in_format: &'static str,
    pub out_format: &'static str,
    /// intact takes a half only from the key that opened the trace.
    pub opener_key: String,
}

#[derive(Default)]
struct State {
    rates: Option<Value>,
    asked_at: Option<u64>,
    refreshing: bool,
    pumping: bool,
    queue: VecDeque<Half>,
}

pub struct Lab {
    store: Arc<Store>,
    client: Arc<Client>,
    state: Mutex<State>,
}

fn log(message: &str) {
    warn!("[llm-switcher:contract] {message}");
}

fn bearer(key: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    if let Ok(value) = super::request::value(&format!("Bearer {key}")) {
        headers.insert(AUTHORIZATION, value);
    }
    headers
}

impl Lab {
    pub fn new(store: Arc<Store>, client: Arc<Client>) -> Arc<Self> {
        Arc::new(Self { store, client, state: Mutex::default() })
    }

    fn active(&self) -> Option<ContractLab> {
        Some(contract_lab(self.store.load().as_deref())).filter(|lab| lab.enabled)
    }

    /// The trace id for a request, or `None` when it is not sampled. Never waits.
    pub fn trace_for(self: &Arc<Self>, model: &str) -> Option<String> {
        let lab = self.active()?;
        let rate = {
            let mut state = self.state.lock().unwrap();
            if !state.refreshing && state.asked_at.is_none_or(|at| js::now_ms().saturating_sub(at) >= POLICY_REFRESH_MS) {
                state.refreshing = true;
                tokio::spawn(self.clone().refresh(lab));
            }
            let rates = state.rates.as_ref()?;
            let rate = rates["models"].get(model).and_then(Value::as_f64).or_else(|| rates["default"].as_f64());
            rate.unwrap_or(0.0).clamp(0.0, 1.0)
        };
        let dice = f64::from(u32::from_str_radix(&js::random_hex(4), 16).unwrap_or(u32::MAX)) / 4_294_967_296.0;
        (dice < rate).then(|| js::random_hex(16))
    }

    async fn refresh(self: Arc<Self>, lab: ContractLab) {
        let call = async {
            let answer = self.client.send(Method::GET, &format!("{}/api/contracts/policy", lab.url), bearer(&lab.key), bytes::Bytes::new()).await?;
            if !answer.ok() {
                return Err(format!("HTTP {}", answer.status));
            }
            answer.json().await.and_then(|v| if v.is_object() { Ok(v) } else { Err("unreadable policy".into()) })
        };
        let rates = tokio::time::timeout(REQUEST_TIMEOUT, call).await.unwrap_or_else(|_| Err("timeout".into()));
        let mut state = self.state.lock().unwrap();
        // The rates that worked stay. With none, nothing is sampled until a refresh succeeds.
        match rates {
            Ok(rates) => state.rates = Some(rates),
            Err(err) => log(&format!("policy refresh failed: {err}")),
        }
        state.asked_at = Some(js::now_ms());
        state.refreshing = false;
    }

    /// Queues a half. It goes to intact after this call.
    pub fn upload(self: &Arc<Self>, half: Half) {
        if self.active().is_none() || !is_trace_id(&half.trace) {
            return;
        }
        let mut state = self.state.lock().unwrap();
        if state.queue.len() >= MAX_QUEUE {
            state.queue.pop_front();
        }
        state.queue.push_back(half);
        if !std::mem::replace(&mut state.pumping, true) {
            tokio::spawn(self.clone().pump());
        }
    }

    async fn pump(self: Arc<Self>) {
        loop {
            let half = {
                let mut state = self.state.lock().unwrap();
                let half = state.queue.pop_front();
                state.pumping = half.is_some();
                half
            };
            let Some(half) = half else { return };
            if let Some(lab) = self.active() {
                self.send(&lab, half).await;
            }
        }
    }

    async fn send(&self, lab: &ContractLab, mut half: Half) {
        // Up to 8 MB of text: the other streams must not wait for it.
        let (request, response) = (std::mem::take(&mut half.request), std::mem::take(&mut half.response));
        let Ok(mut body) = tokio::task::spawn_blocking(move || json!({ "toolRequest": mask_half(&request), "toolResponse": mask_half(&response) })).await else { return };
        if !half.tool_version.is_empty() {
            body["toolVersion"] = half.tool_version.into();
        }
        body["switcherVersion"] = SWITCHER_VERSION.as_str().into();
        body["converter"] = json!({ "inFormat": half.in_format, "outFormat": half.out_format });
        let mut headers = bearer(if half.opener_key.is_empty() { &lab.key } else { &half.opener_key });
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        let url = format!("{}/api/contracts/traces/{}/half", lab.url, half.trace);
        let call = async {
            let answer = self.client.post_json(&url, headers, &body).await?;
            let status = answer.status;
            answer.text().await;
            // 409: intact holds this half already.
            if (200..300).contains(&status) || status == 409 { Ok(()) } else { Err(format!("refused: HTTP {status}")) }
        };
        if let Err(err) = tokio::time::timeout(REQUEST_TIMEOUT, call).await.unwrap_or_else(|_| Err("failed: timeout".into())) {
            log(&format!("half upload {err}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_masks_everything_but_the_shape() {
        let body = r#"{"model":"m-1","messages":[{"role":"user","content":"hé"}],"metadata":{"user":"me"},"arguments":"{\"path\":\"/etc\"}"}"#;
        assert_eq!(mask_half(body), r#"{"model":"m-1","messages":[{"role":"user","content":"xxx"}],"metadata":{"k0":"xx"},"arguments":"{\"k0\":\"xxxx\"}"}"#);
        assert_eq!(mask_half("event: a\r\ndata: {\"type\":\"t\",\"text\":\"abc\"}\r\n\ndata: [DONE]\n"), "event: a\r\ndata: {\"type\":\"t\",\"text\":\"xxx\"}\r\n\ndata: [DONE]\n");
        assert_eq!(mask_half("secret"), "xxxxxx");
    }

    #[test]
    fn it_reads_versions_and_writes_times() {
        assert_eq!(tool_version("claude-cli/2.1.3 (external, cli)"), "2.1.3");
        assert_eq!(tool_version("codex_cli_rs/0.44.0-alpha.2 (x)"), "0.44.0-alpha.2");
        assert_eq!((tool_version("curl"), tool_version("a/1.2"), tool_version("a/1.2.3-")), (String::new(), String::new(), String::new()));
        assert_eq!(utc_stamp(0), "19700101T000000Z");
        assert_eq!(utc_stamp(1_709_210_096), "20240229T123456Z");
        assert_eq!(utc_stamp(1_798_761_599), "20261231T235959Z");
    }
}
