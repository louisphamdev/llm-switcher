//! The HTTP server of the gateway: who may ask, and which code answers.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::{Duration, Instant};

use hyper::body::Incoming;
use hyper::header::{CACHE_CONTROL, HeaderMap, HeaderValue, ORIGIN};
use hyper::http::request::Parts;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde_json::{Map, Value, json};
use tokio::net::TcpStream;
use tokio::sync::watch;

use super::convert::{self, Call};
use super::reply::{MAX_API_BODY, MAX_BODY, Reply, answer, client_error, discard, json_reply, read_body};
use super::request::{self, TOKEN_HEADER, header, out_format, out_name};
use super::{Gateway, codeassist, store, websocket, windows};
use crate::formats::ClientFormat;
use crate::js;
use crate::net::{full, serve_until};

pub async fn serve(gateway: Arc<Gateway>, stream: TcpStream, leaving: watch::Receiver<bool>) {
    let _ = stream.set_nodelay(true);
    let service = service_fn(move |request| {
        let gateway = gateway.clone();
        async move { Ok::<_, Infallible>(route(&gateway, request).await) }
    });
    let mut http = hyper::server::conn::http1::Builder::new();
    http.timer(TokioTimer::new()).header_read_timeout(Duration::from_secs(60)).max_headers(200);
    // An error here is a client that left or sent no HTTP. The turn that it cut is in the request log.
    let _ = serve_until(http.serve_connection(TokioIo::new(stream), service).with_upgrades(), leaving).await;
}

fn is_loopback(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "[::1]" | "::1")
}

/// Refuses DNS rebinding (another Host that points at 127.0.0.1) and requests of other sites (another
/// Origin). Without it any visited page could spend the API key of a profile. Codex sends no Origin.
fn refuse_origin(headers: &HeaderMap, port: u16) -> Option<&'static str> {
    let host = header(headers, "host").trim().to_ascii_lowercase();
    let name = match host.find(']') {
        Some(end) if host.starts_with('[') => &host[..=end],
        _ => host.rsplit_once(':').filter(|(_, p)| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())).map_or(host.as_str(), |(h, _)| h),
    };
    if !host.is_empty() && !is_loopback(name) {
        return Some("Forbidden: untrusted Host header");
    }
    let origin = headers.get(ORIGIN)?;
    let Some(origin) = origin.to_str().ok().and_then(|o| url::Url::parse(o).ok()) else { return Some("Forbidden: invalid origin") };
    let own = origin.host_str().is_some_and(is_loopback) && origin.port_or_known_default() == Some(port);
    (!own).then_some("Forbidden: untrusted origin")
}

fn is_upgrade(headers: &HeaderMap) -> bool {
    header(headers, "upgrade").eq_ignore_ascii_case("websocket") && header(headers, "connection").to_ascii_lowercase().contains("upgrade")
}

/// A base URL that ends with a slash gives `//v1/messages`.
fn one_slash(path: &str) -> &str {
    &path[path.bytes().take_while(|b| *b == b'/').count().saturating_sub(1)..]
}

async fn route(gateway: &Arc<Gateway>, mut request: Request<Incoming>) -> Reply {
    if is_upgrade(request.headers()) {
        return upgrade(gateway, &mut request);
    }
    let (parts, body) = request.into_parts();
    let path = one_slash(parts.uri.path()).to_owned();
    if let Some(error) = refuse_origin(&parts.headers, gateway.port) {
        discard(body);
        return json_reply(403, &json!({ "error": error }));
    }
    let gets = parts.method == Method::GET;
    let posts = parts.method == Method::POST;
    let versionless = path.strip_prefix("/v1").filter(|p| p.starts_with('/')).unwrap_or(&path);
    match versionless {
        _ if parts.method == Method::OPTIONS => preflight(&parts.headers, gateway.port),
        "/" | "/ui" if gets && let Ok(page) = std::fs::read(gateway.store.paths.root.join("ui.html")) => dashboard(page),
        "/health" if gets => json_reply(200, &gateway.health(&parts)),
        "/models" if gets => gateway.models(&parts).await,
        _ if gets && path.starts_with("/icons/") => icon(gateway, &path),
        _ if gets && versionless.len() > "/models/".len() && versionless.starts_with("/models/") => {
            let id = percent_decode(&versionless["/models/".len()..]);
            let (_, windows) = gateway.served_models(&parts).await;
            let mut entry = gateway.codex_entry(&id, windows.get(&id));
            entry["id"] = id.into();
            json_reply(200, &entry)
        }
        "/api/logs" | "/api/goal-check/logs" | "/api/logs/clear" if gateway.is_admin(&parts.headers) => logs(gateway, parts, body, &path).await,
        _ if path.starts_with("/api/") => {
            if gateway.is_admin(&parts.headers) {
                let body = http_body_util::BodyExt::boxed(http_body_util::BodyExt::map_err(body, std::io::Error::other));
                return gateway.worker.call(Request::from_parts(parts, body)).await;
            }
            discard(body);
            json_reply(401, &json!({ "error": "Unauthorized: send the x-llm-switcher-token header. Open the dashboard with `switch ui`." }))
        }
        "/_control/interceptor" if posts && gateway.is_admin(&parts.headers) => match read_body(body, &parts.headers, MAX_API_BODY).await {
            Ok(body) => json_reply(200, &gateway.set_interceptor(&js::parse(&body).unwrap_or_default()).await),
            Err(refused) => json_reply(refused.status, &json!({ "ok": false, "error": refused.message })),
        },
        "/messages/count_tokens" if posts => match read_body(body, &parts.headers, MAX_BODY).await {
            Ok(body) => convert::count_tokens(gateway, call(parts), body).await,
            Err(refused) => json_reply(refused.status, &json!({ "error": { "message": format!("Gateway error: {}", refused.message) } })),
        },
        _ if path.starts_with("/v1internal:") => codeassist::route(gateway, parts, body, &path["/v1internal:".len()..]).await,
        // Codex asks for its model data and for earlier answers here. This gateway keeps none.
        "/responses" if gets => json_reply(200, &json!({ "object": "list", "data": [] })),
        _ if gets && versionless.starts_with("/responses/") => {
            let message = "Response not found. This gateway is stateless and does not persist responses.";
            json_reply(404, &json!({ "error": { "message": message, "type": "not_found_error", "code": "404" } }))
        }
        "/messages" if posts => model_request(gateway, ClientFormat::Anthropic, parts, body).await,
        "/responses" if posts => model_request(gateway, ClientFormat::Responses, parts, body).await,
        _ => {
            discard(body);
            json_reply(404, &json!({ "error": { "message": format!("Not found: {} {path}", parts.method) } }))
        }
    }
}

fn call(parts: Parts) -> Call {
    Call { query: parts.uri.query().map(str::to_owned), headers: parts.headers, streams: false }
}

async fn model_request(gateway: &Arc<Gateway>, format: ClientFormat, parts: Parts, body: Incoming) -> Reply {
    gateway.see_tool(if format == ClientFormat::Anthropic { "claude" } else { "codex" }, &parts.headers);
    match read_body(body, &parts.headers, MAX_BODY).await {
        Ok(body) => convert::handle(gateway, format, call(parts), body).await,
        Err(refused) => client_error(format, refused.status, &refused.message),
    }
}

/// The Codex transport. The guard is the same: a browser sends an Origin with a WebSocket too.
fn upgrade(gateway: &Arc<Gateway>, request: &mut Request<Incoming>) -> Reply {
    let refuse = |status, message: String| {
        let mut reply = json_reply(status, &json!({ "error": { "message": message } }));
        reply.headers_mut().insert("connection", HeaderValue::from_static("close"));
        reply
    };
    if let Some(error) = refuse_origin(request.headers(), gateway.port) {
        return refuse(403, error.into());
    }
    let path = one_slash(request.uri().path());
    if path != "/v1/responses" && path != "/responses" {
        return refuse(404, format!("Not found: {} {path}", request.method()));
    }
    if header(request.headers(), "sec-websocket-key").is_empty() {
        return refuse(400, "The WebSocket handshake has no Sec-WebSocket-Key".into());
    }
    gateway.see_tool("codex", request.headers());
    let (headers, query) = (request.headers().clone(), request.uri().query().map(str::to_owned));
    let reply = websocket::handshake(gateway, &headers, query.as_deref());
    let (upgraded, gateway) = (hyper::upgrade::on(request), gateway.clone());
    tokio::spawn(async move {
        if let Ok(upgraded) = upgraded.await {
            websocket::serve(gateway, upgraded, headers, query).await;
        }
    });
    reply
}

/// The origin passed the guard, so it is the dashboard itself.
fn preflight(headers: &HeaderMap, port: u16) -> Reply {
    let mut reply = Response::new(full(""));
    *reply.status_mut() = StatusCode::NO_CONTENT;
    let origin = headers.get(ORIGIN).cloned().or_else(|| HeaderValue::from_str(&format!("http://127.0.0.1:{port}")).ok());
    let out = reply.headers_mut();
    if let Some(origin) = origin {
        out.insert("access-control-allow-origin", origin);
    }
    out.insert("access-control-allow-methods", HeaderValue::from_static("GET, POST, OPTIONS"));
    out.insert("access-control-allow-headers", HeaderValue::from_static("Content-Type, Authorization, x-llm-switcher-token"));
    reply
}

/// The page holds no token: any process of this machine can ask for it.
fn dashboard(page: Vec<u8>) -> Reply {
    let mut reply = answer(200, "text/html; charset=utf-8", page);
    let out = reply.headers_mut();
    out.insert(CACHE_CONTROL, HeaderValue::from_static("no-cache, no-store, must-revalidate"));
    out.insert("x-frame-options", HeaderValue::from_static("DENY"));
    out.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    reply
}

fn icon(gateway: &Gateway, path: &str) -> Reply {
    let name = path.rsplit('/').next().unwrap_or("");
    let lower = name.to_ascii_lowercase();
    let kind = match () {
        () if lower.ends_with(".svg") => Some("image/svg+xml"),
        () if lower.ends_with(".png") => Some("image/png"),
        () => None,
    };
    // One plain file name: no folder, no way up.
    let plain = name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    let file = kind.filter(|_| plain).and_then(|kind| Some((kind, std::fs::read(gateway.store.paths.root.join("icons").join(name)).ok()?)));
    let Some((kind, bytes)) = file else { return answer(404, "text/plain", "Icon not found") };
    let mut reply = answer(200, kind, bytes);
    reply.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("public, max-age=604800, immutable"));
    reply
}

/// The logs are in the memory of this process, so no other process can answer for them.
async fn logs(gateway: &Gateway, parts: Parts, body: Incoming, path: &str) -> Reply {
    let list = |log: &super::Log| json_reply(200, &json!({ "logs": log.lock().unwrap().iter().rev().collect::<Vec<_>>() }));
    match (&parts.method, path) {
        (&Method::GET, "/api/logs") => list(&gateway.requests),
        (&Method::GET, "/api/goal-check/logs") => list(&gateway.goals),
        (&Method::POST, "/api/logs/clear") => {
            let body = match read_body(body, &parts.headers, MAX_API_BODY).await {
                Ok(body) => body,
                Err(refused) => return json_reply(refused.status, &json!({ "error": refused.message })),
            };
            let read = if body.is_empty() { Ok(json!({})) } else { js::parse(&body) };
            match read.and_then(|v| if v.is_object() { Ok(()) } else { Err("JSON body must be an object".into()) }) {
                Ok(()) => {
                    gateway.requests.lock().unwrap().clear();
                    json_reply(200, &json!({ "success": true }))
                }
                Err(error) => json_reply(400, &json!({ "error": format!("Invalid JSON body: {error}") })),
            }
        }
        _ => {
            discard(body);
            json_reply(404, &json!({ "error": { "message": format!("Not found: {} {path}", parts.method) } }))
        }
    }
}

fn percent_decode(text: &str) -> String {
    let (bytes, mut out, mut i) = (text.as_bytes(), Vec::with_capacity(text.len()), 0);
    while i < bytes.len() {
        let hex = bytes.get(i + 1..i + 3).filter(|_| bytes[i] == b'%').and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok());
        out.push(hex.unwrap_or(bytes[i]));
        i += if hex.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

impl Gateway {
    pub fn is_admin(&self, headers: &HeaderMap) -> bool {
        let given = headers.get(TOKEN_HEADER).map(HeaderValue::as_bytes).unwrap_or_default();
        aws_lc_rs::constant_time::verify_slices_are_equal(given, self.admin_token.as_bytes()).is_ok()
    }

    fn health(&self, parts: &Parts) -> Value {
        let config = self.store.load();
        let known = config.as_deref().unwrap_or(&Value::Null);
        let chosen = request::choose_any(known, &parts.headers, parts.uri.query());
        let profile = chosen.as_ref().map(|c| &c.profile);
        let text = |key: &str, default: &str| profile.and_then(|p| js::non_empty(&p[key])).unwrap_or_else(|| default.into());
        let mut out = json!({ "status": "ok", "proxy": "llm-switcher" });
        // A nonce lets the CLI tell this gateway from a process that replays an old answer.
        let query = parts.uri.query().unwrap_or("");
        let challenge = url::form_urlencoded::parse(query.as_bytes()).find(|(k, v)| k == "challenge" && !v.is_empty());
        if let Some((_, nonce)) = challenge {
            let (pid, port) = (std::process::id(), self.port);
            out["pid"] = pid.into();
            out["proof"] = store::hmac_hex(&self.admin_token, &format!("gateway|{port}|{pid}|||{nonce}")).into();
            // The proof that the agy relay takes. Its key is on no page and in no answer.
            let secret = store::read_secret(&self.store.paths.gateway_secret());
            out["relayProof"] = secret.map_or(String::new(), |s| store::hmac_hex(&s, &format!("relay|{port}|{pid}|{nonce}"))).into();
        }
        let rest = json!({
            "port": self.port, "configLoaded": config.is_some(), "activeProfile": chosen.as_ref().map_or("(none)", |c| &c.key),
            "activeProfiles": config.as_deref().map_or_else(|| json!({}), store::active_map), "mode": text("mode", "hybrid"),
            "inFormat": text("inFormat", "auto"), "outFormat": profile.map_or("none", |p| out_name(out_format(p, ""))), "upstream": text("baseURL", "(none)"),
        });
        for (key, value) in rest.as_object().into_iter().flatten() {
            out[key.as_str()] = value.clone();
        }
        out
    }

    /// The names that the model list serves, and the real window of each. An official name when the profile
    /// has them, or else the upstream names. A slot name is never in the list.
    async fn served_models(&self, parts: &Parts) -> (Vec<String>, Map<String, Value>) {
        let config = self.store.load().unwrap_or_default();
        let Some(chosen) = request::choose_any(&config, &parts.headers, parts.uri.query()) else { return Default::default() };
        let profile = &chosen.profile;
        let base = js::text(&profile["baseURL"]);
        let mut known = Map::new();
        if !base.is_empty() {
            if !request::overrides_endpoints(profile) {
                known = self.windows.resolve(&self.client, &windows::cache_key(&chosen.key, base), base, js::text(&profile["apiKey"])).await;
            }
            if known.is_empty() {
                known = windows::local_codex();
            }
        }
        let public = profile["publicModels"].as_array().filter(|p| !p.is_empty());
        let named: Vec<&Value> = match public {
            Some(public) => public.iter().collect(),
            None => profile["defaultModels"].as_object().into_iter().flat_map(Map::values).collect(),
        };
        let mut ids: Vec<String> = Vec::new();
        for id in named.into_iter().filter_map(js::non_empty) {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        (ids, known)
    }

    /// One entry of the Codex catalog. The window comes from the model, never from a setting.
    fn codex_entry(&self, name: &str, window: Option<&Value>) -> Value {
        let template = std::fs::read(self.store.paths.root.join("codex-catalog-template.json")).ok().and_then(|t| js::parse(&t).ok());
        let mut entry = template.filter(Value::is_object).unwrap_or_else(|| json!({}));
        // The code mode of the template sends the tools in a form for the tools of OpenAI only.
        entry.as_object_mut().map(|e| e.shift_remove("tool_mode"));
        entry["use_responses_lite"] = false.into();
        entry["slug"] = name.into();
        entry["display_name"] = name.into();
        let size = |key: &str| window.map_or(0.0, |w| js::number(&w[key]));
        let (context, compact) = (size("context"), size("compact"));
        if context > 0.0 {
            entry["max_context_window"] = js::num(context);
            entry["context_window"] = js::num(if compact > 0.0 && compact < context { compact } else { context });
        }
        entry["object"] = "model".into();
        entry["created"] = (js::now_ms() / 1000).into();
        entry["owned_by"] = "system".into();
        entry
    }

    async fn models(self: &Arc<Self>, parts: &Parts) -> Reply {
        self.see_tool(if parts.headers.contains_key("anthropic-version") { "claude" } else { "codex" }, &parts.headers);
        let (ids, windows) = self.served_models(parts).await;
        let created = js::now_ms() / 1000;
        let models = ids.iter().map(|id| {
            let mut entry = self.codex_entry(id, windows.get(id));
            entry["id"] = id.as_str().into();
            entry
        });
        let models: Vec<Value> = models.collect();
        let data: Vec<Value> = ids.iter().map(|id| json!({ "id": id, "object": "model", "created": created, "owned_by": "system" })).collect();
        json_reply(200, &json!({ "object": "list", "data": data, "models": models }))
    }

    /// A new version of a tool can bring new models, so its catalog is read again. The version is recorded
    /// only by a refresh that worked; one that failed is tried again after a while.
    fn see_tool(self: &Arc<Self>, tool: &'static str, headers: &HeaderMap) {
        const RETRY: Duration = Duration::from_secs(600);
        let agent = header(headers, "user-agent");
        let Some((name, version)) = agent.split(' ').next().and_then(|first| first.split_once('/')) else { return };
        let name = name.to_ascii_lowercase();
        if !(name.contains("claude") || name.contains("codex")) || !version.starts_with(|c: char| c.is_ascii_digit()) {
            return;
        }
        let key = (tool, version.to_owned());
        let mut seen = self.tools_seen.lock().unwrap();
        if seen.get(&key).is_some_and(|at| at.is_none_or(|at| at.elapsed() < RETRY)) {
            return;
        }
        // The caller writes its own version: without a limit, it could start one job after the other.
        if seen.len() >= 16 {
            seen.retain(|_, at| at.is_some_and(|at| at.elapsed() < RETRY));
            if seen.len() >= 16 {
                return;
            }
        }
        let cache = std::fs::read(self.store.paths.state.join("catalog-cache.json")).ok().and_then(|b| js::parse(&b).ok()).unwrap_or_default();
        let current = cache[tool]["lastSeenVersion"] == version;
        seen.insert(key, (!current).then(Instant::now));
        drop(seen);
        if !current {
            let (this, input) = (self.clone(), json!({ "tool": tool, "userAgent": agent }));
            tokio::spawn(async move {
                let _one = this.catalog.lock().await;
                this.worker.job("tool-version", &input).await;
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_this_machine_may_ask() {
        let refused = |host: &str, origin: Option<&str>| {
            let mut headers = HeaderMap::new();
            headers.insert("host", host.parse().unwrap());
            if let Some(origin) = origin {
                headers.insert(ORIGIN, origin.parse().unwrap());
            }
            refuse_origin(&headers, 3456).is_some()
        };
        for host in ["127.0.0.1:3456", "localhost", "[::1]:3456", "LOCALHOST:80", ""] {
            assert!(!refused(host, None), "{host}");
        }
        assert!(refused("evil.test:3456", None) && refused("127.0.0.1.evil.test", None) && refused("[::2]:3456", None));
        assert!(!refused("127.0.0.1:3456", Some("http://localhost:3456")));
        for origin in ["http://localhost:3457", "https://evil.test", "null", "http://127.0.0.1", ""] {
            assert!(refused("127.0.0.1:3456", Some(origin)), "{origin}");
        }
    }

    #[test]
    fn a_path_starts_with_one_slash() {
        assert_eq!(["/v1/messages", "//v1/messages", "///", "/", ""].map(one_slash), ["/v1/messages", "/v1/messages", "/", "/", ""]);
    }

    #[test]
    fn it_decodes_a_model_name() {
        assert_eq!([percent_decode("ag%2Fgemini"), percent_decode("a%zz%4"), percent_decode("%C3%A9")], ["ag/gemini", "a%zz%4", "é"]);
    }
}
