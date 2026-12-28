//! Which profile serves a request, which model it asks for, and where the request goes.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use hyper::Method;
use hyper::header::{ACCEPT_ENCODING, AUTHORIZATION, CONTENT_TYPE, HOST, HeaderMap, HeaderName, HeaderValue};
use serde_json::Value;

use super::store::{self, CODEX_SLOTS, model_for_slot};
use crate::formats::{ClientFormat, OutFormat};
use crate::js;
use crate::net::Client;

pub const PROBE_HEADER: &str = "x-intact-probe";
pub const TOKEN_HEADER: &str = "x-llm-switcher-token";

/// Client headers that stop here: credentials of the client, headers that control this gateway, and
/// where the client is. A client must never choose the id that joins two halves of a captured exchange.
const BLOCKED: &[&str] = &[
    "x-api-key", "x-goog-api-key", "x-goog-user-project", "x-profile", "x-llm-profile", "x-real-ip", "x-forwarded-for",
    "x-forwarded-host", "x-forwarded-proto", "x-forwarded-port", "x-intact-trace", PROBE_HEADER, TOKEN_HEADER,
];
pub const HOP_BY_HOP: &[&str] = &["content-length", "content-encoding", "transfer-encoding", "connection", "keep-alive"];

pub fn header<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or("")
}

/// A header value, without the space around it: a key from a file often ends with a line break.
pub fn value(text: &str) -> Result<HeaderValue, String> {
    HeaderValue::from_str(text.trim_matches([' ', '\t', '\r', '\n'])).map_err(|_| "the API key or a URL of the profile holds a character that a header cannot carry".into())
}

// ---------- the profile ----------

pub struct Chosen {
    pub key: String,
    pub profile: Value,
}

/// The name in the header or the query, which picks a profile for one request.
fn requested(headers: &HeaderMap, query: Option<&str>) -> Option<String> {
    let named = ["x-llm-profile", "x-profile"].iter().map(|h| header(headers, h)).find(|v| !v.is_empty());
    named.map(str::to_owned).or_else(|| {
        let query = query?;
        url::form_urlencoded::parse(query.as_bytes()).find(|(k, _)| k == "profile").map(|(_, v)| v.into_owned()).filter(|v| !v.is_empty())
    })
}

/// The profile of the tool that speaks this protocol. A tool that is off never falls through to the
/// profile of another tool: that one has another API key.
pub fn choose(config: &Value, format: Option<ClientFormat>, headers: &HeaderMap, query: Option<&str>) -> Result<Option<Chosen>, String> {
    let find = |key: &str| store::profile(config, key).map(|p| Chosen { key: key.to_owned(), profile: p.clone() });
    if let Some(name) = requested(headers, query) {
        return find(&name).map(Some).ok_or_else(|| format!("Profile \"{name}\" requested via x-llm-profile/?profile= does not exist"));
    }
    let key = match format {
        Some(ClientFormat::Anthropic) => store::active_map(config)["claude"].clone(),
        Some(ClientFormat::Responses) => store::active_map(config)["codex"].clone(),
        Some(ClientFormat::CodeAssist) => store::active_map(config)["agy"].clone(),
        None => config["activeProfile"].clone(),
    };
    Ok(find(js::text(&key)))
}

/// For a route that no single tool owns: /health and the model list.
pub fn choose_any(config: &Value, headers: &HeaderMap, query: Option<&str>) -> Option<Chosen> {
    let none = HeaderMap::new();
    choose(config, None, headers, query)
        .ok()
        .flatten()
        .or_else(|| choose(config, Some(ClientFormat::Responses), &none, None).ok().flatten())
        .or_else(|| choose(config, Some(ClientFormat::Anthropic), &none, None).ok().flatten())
}

// ---------- the model ----------

/// The name without the `[1m]` suffix that asks Claude Code for the long window.
fn clean(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut rest = name;
    while let Some(i) = rest.find('[') {
        out.push_str(&rest[..i]);
        rest = match rest.get(i..i + 4) {
            Some(tag) if tag.eq_ignore_ascii_case("[1m]") => &rest[i + 4..],
            _ => {
                out.push('[');
                &rest[i + 1..]
            }
        };
    }
    out.push_str(rest);
    out.trim_matches(js::is_space).to_owned()
}

/// An OpenAI name: `gpt`, `o3`, `codex` and what follows them.
fn is_openai_name(lower: &str) -> bool {
    let rest = lower.strip_prefix("gpt").or_else(|| lower.strip_prefix("codex")).or_else(|| {
        let rest = lower.strip_prefix('o')?;
        rest.starts_with(|c: char| c.is_ascii_digit()).then(|| &rest[1..])
    });
    rest.is_some_and(|r| r.is_empty() || r.starts_with(['-', '/']))
}

fn codex_role(lower: &str) -> &'static str {
    if lower.contains("terra") || lower.contains("review") {
        "review"
    } else if lower.contains("luna") || lower.contains("subagent") {
        "subagent"
    } else {
        "main"
    }
}

pub fn map_model(requested: &str, profile: &Value, format: ClientFormat) -> String {
    let or = |found: &str, other: &str| if found.is_empty() { other.to_owned() } else { found.to_owned() };
    if format == ClientFormat::CodeAssist {
        // agy picks a model per call. A '*' in the main slot stands for that pick.
        let slot = model_for_slot(profile, "main");
        return match (slot, slot.contains('*'), requested) {
            ("", ..) => requested.to_owned(),
            (_, false, _) => slot.to_owned(),
            (_, true, "") => String::new(),
            _ => slot.replacen('*', requested, 1),
        };
    }
    if requested.is_empty() {
        return store::primary_model(profile).to_owned();
    }
    let clean = clean(requested);
    // A name with a provider prefix is a choice of the client.
    if clean.contains('/') && !clean.starts_with("anthropic/") {
        return clean;
    }
    let lower = clean.to_lowercase();
    if format == ClientFormat::Responses {
        let alias = match lower.as_str() {
            "main" | "default" | "codex-main" | "codex-default" => Some("main"),
            "review" | "codex-review" => Some("review"),
            "subagent" | "codex-subagent" => Some("subagent"),
            _ => None,
        };
        // The official names carry the role. They come before the rule below: else review and subagent
        // traffic lands on the main slot.
        let role = alias.or_else(|| {
            CODEX_SLOTS.iter().copied().find(|slot| {
                let name = store::codex_public_model(profile, slot);
                !name.is_empty() && name.to_lowercase() == lower
            })
        });
        if let Some(role) = role {
            return or(model_for_slot(profile, role), &clean);
        }
        // A bare OpenAI name has no credentials behind a gateway, so it goes to a slot, not to a 404.
        if is_openai_name(&lower) {
            let role = codex_role(&lower);
            let own = if role == "main" { "" } else { model_for_slot(profile, role) };
            return or(own, &or(model_for_slot(profile, "main"), &clean));
        }
        return or(&clean, requested);
    }
    match ["fable", "opus", "haiku", "sonnet"].into_iter().find(|tier| lower.contains(tier)) {
        Some(tier) => or(model_for_slot(profile, tier), &clean),
        None => or(&clean, requested),
    }
}

pub fn slot_of(requested: &str, mapped: &str, profile: &Value, format: ClientFormat) -> String {
    let lower = clean(requested).to_lowercase();
    let named: &[&str] = match format {
        ClientFormat::CodeAssist => return "main".into(),
        ClientFormat::Responses => &["review", "subagent"],
        ClientFormat::Anthropic => &["fable", "opus", "haiku", "sonnet"],
    };
    if let Some(slot) = named.iter().find(|n| lower.contains(*n)) {
        return (*slot).into();
    }
    if format == ClientFormat::Responses {
        return "main".into();
    }
    let models = profile["defaultModels"].as_object().into_iter().flatten();
    let found = models.filter(|(_, m)| js::truthy(m)).find(|(_, m)| {
        let m = js::text(m);
        m == mapped || m == requested || m.to_lowercase() == lower
    });
    found.map_or_else(|| "default".into(), |(slot, _)| slot.clone())
}

/// The effort the profile sets for this slot or model.
pub fn effort<'a>(profile: &'a Value, slot: &str, mapped: &str) -> &'a str {
    let efforts = &profile["modelEfforts"];
    let own = [slot, mapped].into_iter().filter(|k| !k.is_empty()).map(|k| js::text(&efforts[k])).find(|e| !e.is_empty());
    own.or_else(|| Some(js::text(&profile["thinkingEffort"])).filter(|e| !e.is_empty())).unwrap_or("auto")
}

// ---------- the endpoint ----------

pub fn out_format(profile: &Value, mapped: &str) -> OutFormat {
    if let Some(format) = OutFormat::from_name(js::text(&profile["outFormat"])) {
        return format;
    }
    match js::text(&profile["mode"]) {
        "direct" => OutFormat::Anthropic,
        "convert" => OutFormat::Chat,
        _ if mapped.to_lowercase().starts_with("claude-") => OutFormat::Anthropic,
        _ => OutFormat::Chat,
    }
}

pub fn out_name(format: OutFormat) -> &'static str {
    match format {
        OutFormat::Chat => "openai-chat",
        OutFormat::Anthropic => "anthropic",
        OutFormat::Vertex => "vertex",
    }
}

fn base_url(profile: &Value) -> &str {
    js::text(&profile["baseURL"]).trim_end_matches('/')
}

/// `encodeURIComponent`.
fn encode(text: &str) -> String {
    text.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) { char::from(b).to_string() } else { format!("%{b:02X}") }).collect()
}

/// The upstream URL and headers. The key of the profile replaces the credentials of the client.
pub fn endpoint(profile: &Value, out: OutFormat, model: &str, stream: bool, client: &HeaderMap) -> Result<(String, HeaderMap), String> {
    let mut headers = HeaderMap::new();
    for (name, v) in client {
        let n = name.as_str();
        if (n.starts_with("x-") || n == "traceparent" || n == "tracestate") && !BLOCKED.contains(&n) {
            headers.append(name, v.clone());
        }
    }
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    let key = js::text(&profile["apiKey"]);
    let base = base_url(profile);
    let own = |format: OutFormat| js::non_empty(&profile["endpoints"][out_name(format)]);
    if out == OutFormat::Anthropic {
        headers.insert("x-api-key", value(key)?);
        let version = client.get("anthropic-version").cloned().unwrap_or(HeaderValue::from_static("2023-06-01"));
        headers.insert("anthropic-version", version);
        if let Some(beta) = client.get("anthropic-beta") {
            headers.insert("anthropic-beta", beta.clone());
        }
        return Ok((own(out).unwrap_or_else(|| format!("{base}/messages")), headers));
    }
    headers.insert(AUTHORIZATION, value(&format!("Bearer {key}"))?);
    if out == OutFormat::Chat {
        return Ok((own(out).unwrap_or_else(|| format!("{base}/chat/completions")), headers));
    }
    let action = if stream { "streamGenerateContent" } else { "generateContent" };
    let mut url = match own(out) {
        Some(url) => url.replacen("{model}", &encode(model), 1).replacen("{action}", action, 1),
        None => format!("{base}/models/{}:{action}", encode(model)),
    };
    if stream && !url.contains("?alt=sse") && !url.contains("&alt=sse") {
        url.push_str(if url.contains('?') { "&alt=sse" } else { "?alt=sse" });
    }
    Ok((url, headers))
}

/// A profile that names its own endpoints sends its requests past baseURL, so its key must not go there.
pub fn overrides_endpoints(profile: &Value) -> bool {
    profile["endpoints"].as_object().is_some_and(|e| e.values().any(js::truthy))
}

// ---------- Bifrost ----------

/// intact names, per model, the User-Agent of the provider's own client. A request of that client crosses
/// as it is: only the key changes.
pub struct Bifrost {
    known: Mutex<HashMap<String, (String, bool, Instant)>>,
    retry: Duration,
}

/// Codex names what started it in its User-Agent. Each of these is the same client.
const CODEX_AGENTS: [&str; 4] = ["codex_cli_rs/", "codex_exec/", "codex_vscode/", "codex_sdk_ts/"];

impl Bifrost {
    pub fn new() -> Self {
        let retry = std::env::var("LLM_SWITCHER_BIFROST_RETRY_MS").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(30_000);
        Self { known: Mutex::default(), retry: Duration::from_millis(retry) }
    }

    async fn agent(&self, client: &Client, profile: &Value, model: &str) -> String {
        let base = base_url(profile);
        if base.is_empty() || model.is_empty() {
            return String::new();
        }
        let key = format!("{base}\n{model}");
        let known = self.known.lock().unwrap().get(&key).cloned();
        if let Some((agent, _, until)) = &known
            && *until > Instant::now()
        {
            return agent.clone();
        }
        let path: Vec<String> = model.split('/').map(encode).collect();
        let ask = async {
            let mut headers = HeaderMap::new();
            headers.insert(AUTHORIZATION, value(&format!("Bearer {}", js::text(&profile["apiKey"])))?);
            let answer = client.send(Method::GET, &format!("{base}/models/{}", path.join("/")), headers, Default::default()).await?;
            // Only a 2xx is an answer. A 404 can be an older intact or a wrong baseURL.
            if answer.ok() { Ok(js::text(&answer.json().await?["bifrost_ua"]).to_owned()) } else { Err(format!("HTTP {}", answer.status)) }
        };
        let found = tokio::time::timeout(Duration::from_secs(3), ask).await.unwrap_or_else(|_| Err("no answer in 3 s".to_owned()));
        let (agent, failed) = match found {
            Ok(agent) => (agent, false),
            Err(failure) => {
                // One line for each streak of failures.
                if !known.is_some_and(|(_, failed, _)| failed) {
                    warn!("[llm-switcher] Bifrost lookup of \"{model}\" at {base} failed ({failure}); the convert route serves it, retry in {} ms", self.retry.as_millis());
                }
                (String::new(), true)
            }
        };
        let until = Instant::now() + if failed { self.retry } else { Duration::from_secs(600) };
        let mut known = self.known.lock().unwrap();
        // The client chooses the model names, so the list must not grow with them.
        if known.len() >= 256 {
            let now = Instant::now();
            known.retain(|_, (_, _, until)| *until > now);
        }
        if known.len() < 256 {
            known.insert(key, (agent.clone(), failed, until));
        }
        agent
    }

    pub async fn crosses(&self, client: &Client, headers: &HeaderMap, profile: &Value, model: &str) -> bool {
        let caller = header(headers, "user-agent");
        if caller.is_empty() {
            return false;
        }
        let agent = self.agent(client, profile, model).await;
        if CODEX_AGENTS.contains(&agent.as_str()) { CODEX_AGENTS.iter().any(|a| caller.starts_with(a)) } else { !agent.is_empty() && caller.starts_with(&agent) }
    }
}

pub fn bifrost_headers(client: &HeaderMap, profile: &Value) -> Result<HeaderMap, String> {
    let mut headers = HeaderMap::new();
    for (name, v) in client {
        let n = name.as_str();
        if !(BLOCKED.contains(&n) || HOP_BY_HOP.contains(&n) || name == HOST || name == AUTHORIZATION || name == ACCEPT_ENCODING) {
            headers.append(name, v.clone());
        }
    }
    headers.insert(HeaderName::from_static("x-api-key"), value(js::text(&profile["apiKey"]))?);
    Ok(headers)
}

pub fn with_query(url: &str, query: Option<&str>) -> String {
    match query {
        Some(q) => format!("{url}{}{q}", if url.contains('?') { '&' } else { '?' }),
        None => url.to_owned(),
    }
}

pub fn bifrost_url(profile: &Value, format: ClientFormat, query: Option<&str>, stream: bool) -> String {
    let base = base_url(profile);
    let url = match format {
        ClientFormat::Responses => format!("{base}/responses"),
        ClientFormat::CodeAssist => format!("{base}/v1internal:{}", if stream { "streamGenerateContent" } else { "generateContent" }),
        ClientFormat::Anthropic => js::non_empty(&profile["endpoints"]["anthropic"]).unwrap_or_else(|| format!("{base}/messages")),
    };
    with_query(&url, query)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_requested_name_finds_its_slot() {
        let p = json!({"tool": "claude", "defaultModels": {"opus": "o", "sonnet": "s", "haiku": "h", "fable": ""}});
        let map = |name| map_model(name, &p, ClientFormat::Anthropic);
        assert_eq!([map("claude-opus-5[1M]"), map("claude-fable-5"), map("ag/x"), map("anthropic/claude-haiku"), map(""), map("other")], ["o", "claude-fable-5", "ag/x", "h", "o", "other"]);
    }

    #[test]
    fn a_codex_name_finds_its_role() {
        let p = json!({"tool": "codex", "defaultModels": {"main": "m", "review": "r", "subagent": "s"}, "publicModels": ["gpt-5.6-sol", "gpt-5.6-terra", ""]});
        let map = |name| map_model(name, &p, ClientFormat::Responses);
        assert_eq!([map("codex-review"), map("GPT-5.6-Terra"), map("gpt-6-luna"), map("gpt-9"), map("o3-pro"), map("orion"), map("")], ["r", "r", "s", "m", "m", "orion", "m"]);
    }

    #[test]
    fn agy_keeps_its_pick_behind_a_star() {
        let with = |slot: &str, asked: &str| map_model(asked, &json!({"defaultModels": {"main": slot}}), ClientFormat::CodeAssist);
        assert_eq!([with("antigravity/*", "gemini-$&"), with("x", "y"), with("", "y"), with("a/*", "")], ["antigravity/gemini-$&", "x", "y", ""]);
    }

    #[test]
    fn a_vertex_url_asks_for_sse_once() {
        let p = json!({"baseURL": "https://v.test/", "apiKey": "k"});
        let url = |p: &Value, stream| endpoint(p, OutFormat::Vertex, "a/b", stream, &HeaderMap::new()).unwrap().0;
        assert_eq!(url(&p, true), "https://v.test/models/a%2Fb:streamGenerateContent?alt=sse");
        assert_eq!(url(&p, false), "https://v.test/models/a%2Fb:generateContent");
        let own = json!({"endpoints": {"vertex": "https://o.test/{model}:{action}?alt=sse&k=1"}});
        assert_eq!(url(&own, true), "https://o.test/a%2Fb:streamGenerateContent?alt=sse&k=1");
    }
}
