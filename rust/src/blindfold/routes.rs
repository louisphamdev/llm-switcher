//! Which requests belong to the gateway. Every decision uses the normalized path: the gateway
//! resolves `/backend-api/codex/%2e%2e/api/logs` to `/api/logs`, so a test on the raw target would
//! hand its admin API to any client.

use hyper::header::{HOST, HeaderMap, HeaderValue, ORIGIN};
use url::Url;

struct Route {
    host: &'static str,
    tool: &'static str,
    prefixes: &'static [&'static str],
    /// Replaces the matched prefix on the gateway side.
    rewrite: Option<&'static str>,
}

/// A host outside this table is tunneled and never terminated.
const ROUTES: [Route; 3] = [
    Route { host: "api.anthropic.com", tool: "claude", prefixes: &["/v1/messages"], rewrite: None },
    Route { host: "api.openai.com", tool: "codex", prefixes: &["/v1/responses", "/v1/models"], rewrite: None },
    Route { host: "chatgpt.com", tool: "codex", prefixes: &["/backend-api/codex"], rewrite: Some("/v1") },
];

/// The credentials of the client. The gateway has its own keys, so these stay on this side.
const STRIPPED: [&str; 6] =
    ["authorization", "proxy-authorization", "cookie", "chatgpt-account-id", "openai-organization", "x-api-key"];

pub fn hosts() -> impl Iterator<Item = &'static str> {
    ROUTES.iter().map(|r| r.host)
}

pub fn normalize_host(value: &str) -> String {
    let host = value.trim().to_ascii_lowercase();
    host.strip_suffix(":443").map(str::to_owned).unwrap_or(host)
}

pub fn is_intercepted(host: &str) -> bool {
    let host = normalize_host(host);
    hosts().any(|h| h == host)
}

/// One tunnel carries one host. A Host header with another name asks for a second origin over the
/// same certificate.
pub fn misdirected(tunnel_host: &str, headers: &HeaderMap) -> bool {
    let named = headers.get(HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
    normalize_host(named) != normalize_host(tunnel_host)
}

/// The path on the gateway, or `None` when the request goes to its own host.
pub fn gateway_path(tunnel_host: &str, target: &str, active_tools: &[String]) -> Option<String> {
    let host = normalize_host(tunnel_host);
    let route = ROUTES.iter().find(|r| r.host == host)?;
    if !active_tools.iter().any(|t| t == route.tool) || !target.starts_with('/') {
        return None;
    }
    let url = Url::parse("http://blindfold.invalid").ok()?.join(target).ok()?;
    let path = url.path();
    let prefix = route.prefixes.iter().find(|p| path.strip_prefix(**p).is_some_and(|rest| rest.is_empty() || rest.starts_with('/')))?;
    let mut out = match route.rewrite {
        Some(to) => format!("{to}{}", &path[prefix.len()..]),
        None => path.to_owned(),
    };
    if let Some(query) = url.query().filter(|q| !q.is_empty()) {
        out.push('?');
        out.push_str(query);
    }
    Some(out)
}

/// The gateway answers only to a loopback Host, and Origin would fail the same check.
pub fn gateway_headers(headers: &mut HeaderMap, authority: &str) {
    headers.remove(ORIGIN);
    for name in STRIPPED {
        headers.remove(name);
    }
    if let Ok(value) = HeaderValue::from_str(authority) {
        headers.insert(HOST, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(host: &str, target: &str, tools: &str) -> Option<String> {
        gateway_path(host, target, &tools.split(',').map(String::from).collect::<Vec<_>>())
    }
    const BOTH: &str = "claude,codex";

    #[test]
    fn whole_segments_of_the_right_host_reach_the_gateway() {
        for (host, target, want) in [
            ("api.anthropic.com", "/v1/messages?beta=true", Some("/v1/messages?beta=true")),
            ("api.anthropic.com", "/v1/messages/stream", Some("/v1/messages/stream")),
            ("api.anthropic.com", "/v1/models", None),
            ("api.openai.com", "/v1/responses", Some("/v1/responses")),
            ("api.openai.com", "/v1/models/gpt-5", Some("/v1/models/gpt-5")),
            ("api.openai.com", "/v1/responses_compact", None),
            ("api.openai.com", "/v1/responsesfoo", None),
            ("chatgpt.com", "/backend-api/codex", Some("/v1")),
            ("chatgpt.com", "/backend-api/codex/x?y=1&z=2", Some("/v1/x?y=1&z=2")),
            ("chatgpt.com", "/api/oauth/token", None),
            ("chatgpt.com", "/backend-api/codex-usage", None),
            ("API.Anthropic.com:443", "/v1/messages", Some("/v1/messages")),
            ("example.com", "/v1/messages", None),
            ("chatgpt.com.evil.test", "/backend-api/codex/x", None),
        ] {
            assert_eq!(path(host, target, BOTH).as_deref(), want, "{host}{target}");
        }
    }

    #[test]
    fn a_tool_that_is_off_keeps_its_own_host() {
        assert_eq!(path("api.anthropic.com", "/v1/messages", "codex"), None);
        assert_eq!(path("api.openai.com", "/v1/responses", "claude"), None);
        assert_eq!(path("chatgpt.com", "/backend-api/codex/x", ""), None);
    }

    #[test]
    fn a_dot_segment_escape_or_a_malformed_target_is_not_routed() {
        for (host, target) in [
            ("chatgpt.com", "/backend-api/codex/%2e%2e/api/logs"),
            ("chatgpt.com", "/backend-api/codex/../api/logs"),
            ("chatgpt.com", "/backend-api/codex/%2E%2E/%2e%2e/api/fetch-models"),
            ("chatgpt.com", "/backend-api/codex/a/../../api/save-profile"),
            ("api.anthropic.com", "/v1/messages/%2e%2e/../admin/token"),
            ("api.openai.com", "/v1/responses/%2E%2E/api/logs"),
            ("chatgpt.com", ""),
            ("chatgpt.com", "http://evil.example/backend-api/codex/responses"),
        ] {
            assert_eq!(path(host, target, BOTH), None, "{host}{target}");
        }
    }

    #[test]
    fn a_host_header_must_name_the_tunnel() {
        let with = |v: &str| HeaderMap::from_iter([(HOST, HeaderValue::from_str(v).unwrap())]);
        assert!(misdirected("api.anthropic.com", &with("evil.com")));
        assert!(misdirected("chatgpt.com", &with("api.openai.com")));
        assert!(misdirected("chatgpt.com", &HeaderMap::new()));
        assert!(!misdirected("api.anthropic.com", &with("API.ANTHROPIC.COM:443")));
    }

    #[test]
    fn the_gateway_never_sees_a_client_credential() {
        let mut h = HeaderMap::new();
        for name in STRIPPED {
            h.insert(name, HeaderValue::from_static("secret"));
        }
        h.insert("origin", HeaderValue::from_static("https://chatgpt.com"));
        h.insert("x-request-id", HeaderValue::from_static("trace"));
        gateway_headers(&mut h, "127.0.0.1:3456");
        assert_eq!(h.len(), 2, "{h:?}");
        assert_eq!(h["host"], "127.0.0.1:3456");
        assert_eq!(h["x-request-id"], "trace");
    }
}
