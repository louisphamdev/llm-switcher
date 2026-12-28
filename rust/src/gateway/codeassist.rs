//! The Antigravity CLI (agy) sends every Code Assist call here. Its agent turns go through its profile.
//! Every other call stays on the Google account of the person, exactly as without the switcher.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::header::{CONTENT_LENGTH, HOST, HeaderValue, TRANSFER_ENCODING};
use hyper::http::request::Parts;
use hyper::{Method, Request, Response, Uri};

use super::Gateway;
use super::convert::{self, Call};
use super::reply::{MAX_BODY, Reply, client_error, cut, piped, read_body};
use super::request::{self, PROBE_HEADER, TOKEN_HEADER};
use crate::formats::ClientFormat::CodeAssist;
use crate::js;
use crate::net::{Body, full};

pub struct Google {
    base: String,
    /// The time an answer may send nothing. A checkpoint can think for a while.
    idle: Duration,
}

impl Google {
    pub fn from_env() -> Self {
        let base = std::env::var("LLM_SWITCHER_CODE_ASSIST_URL").ok().filter(|u| !u.is_empty());
        let base = base.unwrap_or_else(|| "https://daily-cloudcode-pa.googleapis.com".into()).trim_end_matches('/').to_owned();
        let idle = std::env::var("LLM_SWITCHER_CODE_ASSIST_TIMEOUT_MS").ok().and_then(|v| v.trim().parse::<f64>().ok());
        let idle = idle.filter(|ms| (1000.0..=2_147_483_647.0).contains(ms)).unwrap_or(300_000.0);
        Self { base, idle: Duration::from_millis(idle as u64) }
    }
}

pub async fn route(gateway: &Arc<Gateway>, parts: Parts, body: Incoming, action: &str) -> Reply {
    if parts.method != Method::POST || !matches!(action, "streamGenerateContent" | "generateContent") {
        return pass(gateway, parts, body.map_err(std::io::Error::other).boxed()).await;
    }
    let body = match read_body(body, &parts.headers, MAX_BODY).await {
        Ok(body) => body,
        Err(refused) => return client_error(CodeAssist, refused.status, &refused.message),
    };
    // Without a config the gateway cannot know whether agy is routed, and it must not guess Google.
    let Some(config) = gateway.store.load() else {
        return client_error(CodeAssist, 503, &format!("The gateway has no readable config ({}).", gateway.store.paths.config.display()));
    };
    match request::choose(&config, Some(CodeAssist), &parts.headers, parts.uri.query()) {
        Err(error) => return client_error(CodeAssist, 400, &error),
        Ok(None) => return pass_read(gateway, parts, body).await,
        Ok(Some(_)) => {}
    }
    match js::parse(&body) {
        Err(error) => client_error(CodeAssist, 400, &format!("Cannot parse the Code Assist request: {error}")),
        Ok(envelope) if envelope["requestType"] != "agent" => pass_read(gateway, parts, body).await,
        Ok(_) => {
            let call = Call { query: parts.uri.query().map(str::to_owned), headers: parts.headers, streams: action == "streamGenerateContent" };
            convert::handle(gateway, CodeAssist, call, body).await
        }
    }
}

/// A body that was read is decoded, so its length and encoding are new.
async fn pass_read(gateway: &Gateway, mut parts: Parts, body: Bytes) -> Reply {
    parts.headers.remove(TRANSFER_ENCODING);
    parts.headers.remove("content-encoding");
    parts.headers.insert(CONTENT_LENGTH, HeaderValue::from(body.len()));
    pass(gateway, parts, full(body)).await
}

/// The one place where a credential of the client leaves this gateway on purpose: the Google token goes
/// back to Google. The bytes pass unread.
async fn pass(gateway: &Gateway, mut parts: Parts, body: Body) -> Reply {
    let google = &gateway.google;
    let path = parts.uri.path_and_query().map_or("/", |p| p.as_str());
    let Ok(target) = format!("{}{path}", google.base).parse::<Uri>() else { return client_error(CodeAssist, 502, "Cannot reach Code Assist: bad URL") };
    // Everything else, x-goog-* too, is meant for Google.
    let own = |name: &str| {
        matches!(name, "connection" | "keep-alive" | "proxy-connection" | "x-profile" | "x-llm-profile" | "x-intact-trace" | "proxy-authorization" | "x-real-ip")
            || name == TOKEN_HEADER
            || name == PROBE_HEADER
            || name == HOST
            || name.starts_with("x-forwarded-")
    };
    let names: Vec<_> = parts.headers.keys().filter(|n| own(n.as_str())).cloned().collect();
    for name in names {
        parts.headers.remove(name);
    }
    let mut upstream = Request::new(body);
    *upstream.method_mut() = parts.method;
    *upstream.uri_mut() = target;
    *upstream.headers_mut() = parts.headers;
    let late = || format!("Code Assist did not answer within {} ms", google.idle.as_millis());
    let response = match tokio::time::timeout(google.idle, gateway.client.pass(upstream)).await {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => return client_error(CodeAssist, 502, &format!("Cannot reach Code Assist: {error}")),
        Err(_) => return client_error(CodeAssist, 504, &late()),
    };
    let (mut head, mut body) = response.into_parts();
    for name in ["connection", "keep-alive", "transfer-encoding"] {
        head.headers.remove(name);
    }
    let (pipe, out) = piped();
    let idle = google.idle;
    tokio::spawn(async move {
        loop {
            let frame = tokio::select! {
                () = pipe.closed() => return,
                frame = tokio::time::timeout(idle, body.frame()) => frame,
            };
            let chunk = match frame {
                Ok(None) => return,
                Ok(Some(Ok(frame))) => match frame.into_data() {
                    Ok(data) => Ok(data),
                    Err(_) => continue,
                },
                // Half an answer must not look whole.
                Ok(Some(Err(_))) | Err(_) => Err(cut()),
            };
            let last = chunk.is_err();
            if pipe.send(chunk).await.is_err() || last {
                return;
            }
        }
    });
    head.version = hyper::Version::HTTP_11;
    Response::from_parts(head, out)
}
