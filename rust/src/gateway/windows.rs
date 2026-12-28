//! The real window of every model a profile serves. A coding tool sizes its session, and the point where
//! it compacts, from the window its catalog gives, so the gateway reports what the model really has.
//!
//! `context` is the whole window and `compact` is the window to compress at. `output` is the most the
//! model writes. A number that no list names stays unknown.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hyper::Method;
use hyper::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use serde_json::{Map, Value, json};

use super::request::value;
use crate::js;
use crate::net::Client;

const FRESH_MS: u64 = 60 * 60 * 1000;
const READ_TIMEOUT: Duration = Duration::from_secs(15);
/// A provider with no usable list costs one read in this time.
const RETRY: Duration = Duration::from_secs(300);

fn size(v: &Value) -> f64 {
    v.as_f64().filter(|n| *n > 0.0).map_or(0.0, f64::round)
}

fn first_size(sizes: &[&Value]) -> f64 {
    sizes.iter().map(|v| size(v)).find(|n| *n > 0.0).unwrap_or(0.0)
}

fn model_windows(m: &Value) -> Option<Value> {
    let top = &m["top_provider"];
    let context = first_size(&[&m["max_context_window"], &m["context_length"], &top["context_length"], &m["context_window"]]);
    let mut compact = first_size(&[&m["compact_window"], &m["compaction_threshold"]]);
    // A Codex-shaped list publishes the threshold as the smaller of its two windows.
    let window = size(&m["context_window"]);
    if compact == 0.0 && window < context {
        compact = window;
    }
    let output = first_size(&[&m["max_output_tokens"], &top["max_completion_tokens"]]);
    if context == 0.0 && compact == 0.0 && output == 0.0 {
        return None;
    }
    let mut out = json!({ "context": js::num(context), "compact": js::num(compact) });
    if output > 0.0 {
        out["output"] = js::num(output);
    }
    Some(out)
}

pub fn parse_list(list: &Value) -> Map<String, Value> {
    let entries = [&list["data"], list, &list["models"]].into_iter().find_map(Value::as_array);
    let mut out = Map::new();
    for m in entries.into_iter().flatten() {
        let id = js::to_string(js::first_truthy(m, &["id", "name"]));
        let id = id.strip_prefix("models/").unwrap_or(&id);
        if let (true, Some(windows)) = (m.is_object() && js::truthy(js::first_truthy(m, &["id", "name"])), model_windows(m)) {
            out.insert(id.to_owned(), windows);
        }
    }
    out
}

/// One address however it is spelled.
fn normalized(base: &str) -> String {
    let base = base.trim().trim_end_matches('/');
    let Some(host) = base.find("://").map(|i| i + 3) else { return base.to_owned() };
    let end = base[host..].find('/').map_or(base.len(), |i| host + i);
    format!("{}{}", base[..end].to_lowercase(), &base[end..])
}

pub fn cache_key(profile_key: &str, base: &str) -> String {
    format!("{}@{}", if profile_key.is_empty() { "profile" } else { profile_key }, normalized(base))
}

fn read_json(file: &Path) -> Value {
    std::fs::read(file).ok().and_then(|b| js::parse(&b).ok()).unwrap_or(Value::Null)
}

/// The windows the Codex CLI keeps for its signed-in account: they came from a provider, so they are
/// better than a template.
pub fn local_codex() -> Map<String, Value> {
    let home = std::env::var_os("CODEX_HOME").filter(|h| !h.is_empty()).map(PathBuf::from);
    let home = home.unwrap_or_else(|| std::env::home_dir().unwrap_or_default().join(".codex"));
    let cache = read_json(&home.join("models_cache.json"));
    let mut out = Map::new();
    for m in cache["models"].as_array().into_iter().flatten() {
        let context = first_size(&[&m["max_context_window"], &m["context_window"]]);
        let window = size(&m["context_window"]);
        if let (Some(id), true) = (js::non_empty(&m["slug"]), context > 0.0) {
            let compact = if window < context { window } else { 0.0 };
            out.insert(id, json!({ "context": js::num(context), "compact": js::num(compact) }));
        }
    }
    out
}

/// The cached lists of the profiles, in the file that the Node commands read too.
pub struct Windows {
    file: PathBuf,
    tried: Mutex<HashMap<String, Instant>>,
    running: Mutex<HashSet<String>>,
}

impl Windows {
    pub fn new(state: &Path) -> Self {
        Self { file: state.join("model-windows.json"), tried: Mutex::default(), running: Mutex::default() }
    }

    /// The entry, and whether it is fresh. One stamped after now came from a clock that moved back.
    fn entry(&self, key: &str) -> (Map<String, Value>, bool) {
        let cache = read_json(&self.file);
        let entry = &cache[key];
        let (at, now) = (entry["at"].as_f64().unwrap_or(0.0), js::now_ms() as f64);
        (entry["models"].as_object().cloned().unwrap_or_default(), at > 0.0 && at <= now && now - at < FRESH_MS as f64)
    }

    pub fn cached(&self, key: &str) -> Map<String, Value> {
        let (models, fresh) = self.entry(key);
        if fresh { models } else { Map::new() }
    }

    /// The windows of a profile, from its own list when the cache is not fresh. A failed read keeps the
    /// old answer: an old window sizes a session slightly wrong, an empty one gives it a false window.
    pub async fn resolve(&self, client: &Client, key: &str, base: &str, api_key: &str) -> Map<String, Value> {
        let (known, fresh) = self.entry(key);
        if fresh {
            return known;
        }
        let listed = fetch(client, base, api_key).await;
        if listed.is_empty() {
            return known;
        }
        // An output limit is not carried forward: the entry is stamped now, so this list must state it.
        let mut models: Map<String, Value> = known;
        for old in models.values_mut().filter_map(Value::as_object_mut) {
            old.remove("output");
        }
        for (id, windows) in listed {
            let merged = models.entry(id).or_insert_with(|| json!({}));
            if !merged.is_object() {
                *merged = json!({});
            }
            for (k, v) in windows.as_object().into_iter().flatten() {
                if size(v) > 0.0 || size(&merged[k.as_str()]) == 0.0 {
                    merged[k.as_str()] = v.clone();
                }
            }
        }
        // Read again before the write: another profile may have written while this list loaded.
        let mut cache = read_json(&self.file);
        if !cache.is_object() {
            cache = json!({});
        }
        cache[key] = json!({ "at": js::now_ms(), "baseURL": base, "models": models });
        let (temporary, text) = (self.file.with_extension(format!("json.{}.tmp", std::process::id())), js::to_json(&cache));
        if std::fs::write(&temporary, &text).and_then(|()| replace_file(&temporary, &self.file, text.as_bytes())).is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        models
    }

    /// Reads a list in the background: this request does not wait, the next one has the limits.
    pub fn refresh(self: &Arc<Self>, client: &Arc<Client>, key: String, base: String, api_key: String, debug: bool) {
        if self.tried.lock().unwrap().get(&key).is_some_and(|t| t.elapsed() < RETRY) || !self.running.lock().unwrap().insert(key.clone()) {
            return;
        }
        self.tried.lock().unwrap().insert(key.clone(), Instant::now());
        let (this, client) = (self.clone(), client.clone());
        tokio::spawn(async move {
            if this.resolve(&client, &key, &base, &api_key).await.is_empty() && debug {
                say!("[DEBUG] model list refresh for {key}: no limits read");
            }
            this.running.lock().unwrap().remove(&key);
        });
    }
}

/// Puts the finished file `temporary`, which holds `data`, in the place of `file`. Windows refuses the
/// rename while another process reads `file`; writing in place is allowed then. A crash in the middle of
/// that leaves invalid JSON, so this is for caches, whose readers drop such a file.
pub fn replace_file(temporary: &Path, file: &Path, data: &[u8]) -> std::io::Result<()> {
    std::fs::rename(temporary, file).or_else(|error| {
        if !cfg!(windows) {
            return Err(error);
        }
        std::fs::write(file, data)?;
        std::fs::remove_file(temporary)
    })
}

async fn fetch(client: &Client, base: &str, api_key: &str) -> Map<String, Value> {
    let base = base.trim_end_matches('/');
    let mut headers = HeaderMap::new();
    headers.insert("accept", HeaderValue::from_static("application/json"));
    if let (false, Ok(bearer), Ok(key)) = (api_key.is_empty(), value(&format!("Bearer {api_key}")), value(api_key)) {
        headers.insert(AUTHORIZATION, bearer);
        headers.insert("x-api-key", key);
    }
    let read = async {
        let answer = client.send(Method::GET, &format!("{base}/models"), headers, Default::default()).await.ok()?;
        if answer.ok() { answer.json().await.ok() } else { None }
    };
    tokio::time::timeout(READ_TIMEOUT, read).await.ok().flatten().map(|list| parse_list(&list)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_list_shape_gives_its_windows() {
        let list = parse_list(&json!({"data": [
            {"id": "a", "context_length": 200000, "compact_window": 150000, "max_output_tokens": 64000},
            {"id": "models/b", "max_context_window": 872000, "context_window": 272000},
            {"id": "c", "top_provider": {"context_length": 1000, "max_completion_tokens": 10}},
            {"id": "none"}, "text",
        ]}));
        assert_eq!(list["a"], json!({"context": 200000, "compact": 150000, "output": 64000}));
        assert_eq!(list["b"], json!({"context": 872000, "compact": 272000}));
        assert_eq!(list["c"], json!({"context": 1000, "compact": 0, "output": 10}));
        assert_eq!(list.len(), 3);
    }

    #[test]
    fn one_address_has_one_key() {
        assert_eq!(cache_key("p", "HTTPS://Api.Test/V1/"), "p@https://api.test/V1");
        assert_eq!(cache_key("", "x"), "profile@x");
    }
}
