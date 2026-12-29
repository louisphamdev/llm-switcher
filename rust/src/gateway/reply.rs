//! What the server reads from a client and writes back: bodies, JSON answers and the error shape of
//! each client.

use std::io::Read;
use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::body::{Frame, Incoming};
use hyper::header::{CACHE_CONTROL, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use hyper::{Response, StatusCode};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::formats::ClientFormat;
use crate::js;
use crate::net::{Body, full};

pub const MAX_BODY: usize = 50 * 1024 * 1024;
pub const MAX_API_BODY: usize = 1024 * 1024;

pub type Reply = Response<Body>;
pub type Pipe = mpsc::Sender<std::io::Result<Bytes>>;

/// A body that another task writes. The channel is short, so a slow client slows the upstream down. An
/// error in it cuts the connection: a cut answer must not look whole.
struct Piped(mpsc::Receiver<std::io::Result<Bytes>>);

impl hyper::body::Body for Piped {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        self.0.poll_recv(cx).map(|next| next.map(|chunk| chunk.map(Frame::data)))
    }
}

pub fn piped() -> (Pipe, Body) {
    let (sender, receiver) = mpsc::channel(8);
    (sender, Piped(receiver).boxed())
}

pub fn cut() -> std::io::Error {
    std::io::Error::other("the answer was cut")
}

pub fn status(code: u16) -> StatusCode {
    StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_GATEWAY)
}

pub fn answer(code: u16, kind: &'static str, body: impl Into<Bytes>) -> Reply {
    let mut reply = Response::new(full(body));
    *reply.status_mut() = status(code);
    reply.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static(kind));
    reply
}

pub fn json_reply(code: u16, body: &Value) -> Reply {
    answer(code, "application/json", js::to_json(body))
}

/// The head of an event stream.
pub fn events(body: Body) -> Reply {
    let mut reply = Response::new(body);
    let headers = reply.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/event-stream; charset=utf-8"));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert(HeaderName::from_static("x-accel-buffering"), HeaderValue::from_static("no"));
    reply
}

// ---------- the request body ----------

pub struct Refused {
    pub status: u16,
    pub message: String,
}

fn refused(status: u16, message: impl Into<String>) -> Refused {
    Refused { status, message: message.into() }
}

/// Reads the rest of a body that nothing needs, so the client gets the answer and not a closed connection.
pub fn discard(mut body: Incoming) {
    tokio::spawn(async move { while let Some(Ok(_)) = body.frame().await {} });
}

pub async fn read_body(mut body: Incoming, headers: &HeaderMap, limit: usize) -> Result<Bytes, Refused> {
    let mut all = Vec::new();
    while let Some(frame) = body.frame().await {
        let Ok(data) = frame.map_err(|e| refused(400, e.to_string()))?.into_data() else { continue };
        if all.len() + data.len() > limit {
            discard(body);
            return Err(refused(413, format!("Payload Too Large (max {}MB)", limit / 1024 / 1024)));
        }
        all.extend_from_slice(&data);
    }
    decode(all, headers.get("content-encoding").and_then(|e| e.to_str().ok()).unwrap_or(""), limit)
}

/// A few KB of gzip can expand to gigabytes, so the limit holds for the expanded body too.
fn decode(raw: Vec<u8>, encoding: &str, limit: usize) -> Result<Bytes, Refused> {
    let encoding = encoding.trim().to_ascii_lowercase();
    let known = ["gzip", "deflate", "br", "zstd"].into_iter().find(|e| *e == encoding);
    // Some clients compress without a header.
    let kind = known.or(match raw.as_slice() {
        [0x28, 0xb5, 0x2f, 0xfd, ..] => Some("zstd"),
        [0x1f, 0x8b, ..] => Some("gzip"),
        _ => None,
    });
    let Some(kind) = kind else { return Ok(raw.into()) };
    let mut out = Vec::new();
    let mut read = |reader: &mut dyn Read| reader.take(limit as u64 + 1).read_to_end(&mut out);
    let input = raw.as_slice();
    let done = match kind {
        "gzip" => read(&mut flate2::read::MultiGzDecoder::new(input)),
        "deflate" => read(&mut flate2::read::ZlibDecoder::new(input)),
        "br" => read(&mut brotli::Decompressor::new(input, 4096)),
        _ => ruzstd::decoding::StreamingDecoder::new(input).map_err(std::io::Error::other).and_then(|mut d| read(&mut d)),
    };
    done.map_err(|e| refused(400, e.to_string()))?;
    if out.len() > limit {
        return Err(refused(413, format!("Payload Too Large after decompression (max {}MB)", limit / 1024 / 1024)));
    }
    Ok(out.into())
}

// ---------- the error of each client ----------

fn anthropic_type(status: u16) -> &'static str {
    match status {
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        413 => "request_too_large",
        429 => "rate_limit_error",
        529 => "overloaded_error",
        500.. => "api_error",
        _ => "invalid_request_error",
    }
}

fn google_status(status: u16) -> &'static str {
    match status {
        400 => "INVALID_ARGUMENT",
        401 => "UNAUTHENTICATED",
        403 => "PERMISSION_DENIED",
        404 => "NOT_FOUND",
        429 => "RESOURCE_EXHAUSTED",
        503 => "UNAVAILABLE",
        500.. => "INTERNAL",
        _ => "FAILED_PRECONDITION",
    }
}

/// Each SDK reads errors in its own shape. Claude Code decides a retry from the type and `retry-after`.
pub fn client_error(format: ClientFormat, code: u16, message: &str) -> Reply {
    let overflow = is_context_overflow(code, message);
    let body = match format {
        ClientFormat::Anthropic if overflow => {
            json!({ "type": "error", "error": { "type": "invalid_request_error", "message": prompt_too_long(message) } })
        }
        ClientFormat::Anthropic => json!({ "type": "error", "error": { "type": anthropic_type(code), "message": message } }),
        ClientFormat::CodeAssist => json!({ "error": { "code": code, "message": message, "status": google_status(code) } }),
        ClientFormat::Responses => {
            let kind = if code >= 500 { "server_error" } else { "invalid_request_error" };
            let id = if overflow { "context_length_exceeded".to_owned() } else { code.to_string() };
            json!({ "error": { "message": message, "type": kind, "code": id } })
        }
    };
    json_reply(code, &body)
}

/// The code of `response.failed`: Codex retries a rate limit and gives up on a bad request.
pub fn responses_code(status: u16, message: &str) -> &'static str {
    match status {
        _ if is_context_overflow(status, message) => "context_length_exceeded",
        429 => "rate_limit_exceeded",
        401 => "authentication_error",
        403 => "permission_denied",
        404 => "not_found_error",
        400 => "invalid_request_error",
        _ => "server_error",
    }
}

/// The message inside the error body of an upstream, or the body itself.
pub fn upstream_message(text: &str) -> String {
    let Ok(body) = js::parse(text.as_bytes()) else { return text.to_owned() };
    let error = if body.is_array() { &body[0]["error"] } else { &body["error"] };
    if let Some(message) = error.as_str() {
        return message.to_owned();
    }
    let message = [&error["message"], &body["message"]].into_iter().find(|m| js::truthy(m));
    match message {
        None => text.to_owned(),
        Some(Value::String(message)) => message.clone(),
        Some(other) => js::to_json(other),
    }
}

// ---------- a prompt that is too long ----------

/// A chat upstream names an overflow its own way. A 429 about tokens for each minute is a rate limit.
fn is_context_overflow(status: u16, message: &str) -> bool {
    if status == 429 || status >= 500 {
        return false;
    }
    let text = message.to_ascii_lowercase().replace('_', " ");
    let exceeds_window = || {
        text.match_indices("exceed").any(|(i, word)| {
            let rest = &text[i + word.len()..];
            let Some(rest) = rest.strip_prefix('s').unwrap_or(rest).strip_prefix(" the ") else { return false };
            ["", "model ", "models ", "model's "].iter().any(|m| rest.strip_prefix(m).is_some_and(|r| r.starts_with("context window")))
        })
    };
    ["maximum context length", "context length exceeded", "prompt is too long"].iter().any(|p| text.contains(p)) || exceeds_window()
}

/// Claude Code compacts on "prompt is too long: N tokens > M maximum".
fn prompt_too_long(message: &str) -> String {
    let text = message.to_ascii_lowercase();
    if text.starts_with("prompt is too long") {
        return message.to_owned();
    }
    match (asked_tokens(&text), maximum_tokens(&text)) {
        (Some(asked), Some(max)) => format!("prompt is too long: {asked} tokens > {max} maximum ({message})"),
        _ => format!("prompt is too long: {message}"),
    }
}

/// The text after one of the words, and after one of the short words that can follow.
fn after<'a>(text: &'a str, words: &[&str], fillers: &[&str]) -> Option<&'a str> {
    let rest = words.iter().find_map(|w| text.strip_prefix(w))?;
    Some(fillers.iter().find_map(|f| rest.strip_prefix(f)).unwrap_or(rest))
}

fn starts(text: &str) -> impl Iterator<Item = &str> {
    text.char_indices().map(|(i, _)| &text[i..])
}

fn maximum_tokens(text: &str) -> Option<u64> {
    let named = ["maximum context length ", "context window ", "token limit ", "tokens limit "];
    starts(text).find_map(|t| {
        let direct = after(t, &named, &["is ", "of "]).and_then(|rest| Some(count(rest)?.0));
        // A bare "limit" can be a rate or a time, so it counts only when "tokens" follows the number.
        direct.or_else(|| {
            let (n, rest) = count(after(t, &["limit "], &["is ", "of "])?)?;
            let rest = rest.strip_prefix(' ').unwrap_or(rest).strip_prefix("token")?;
            let rest = rest.strip_prefix('s').unwrap_or(rest);
            (!rest.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')).then_some(n)
        })
    })
}

fn asked_tokens(text: &str) -> Option<u64> {
    let words = ["requested ", "resulted in ", "prompt is ", "prompt has ", "prompt contains ", "input is ", "input has "];
    starts(text).find_map(|t| Some(count(after(t, &words, &["about "])?)?.0))
}

/// A token count at the start of the text, and what follows it. Its digits can be in groups (131,072 or
/// 131.072 or 1,31,072) and it can end in k or m. A dot before exactly three digits reads as a group, so
/// 3.141 is 3141. Another number with decimals and no k or m is no token count.
fn count(text: &str) -> Option<(u64, &str)> {
    let digits = |t: &str| t.bytes().take_while(u8::is_ascii_digit).count();
    let whole = digits(text);
    if whole == 0 {
        return None;
    }
    let rest = &text[whole..];
    let decimals = rest.strip_prefix('.').map_or(0, digits);
    for end in [whole + 1 + decimals, whole].into_iter().filter(|end| *end == whole || decimals > 0) {
        let unit = text[end..].chars().next().and_then(|c| match c {
            'k' => Some(1e3),
            'm' => Some(1e6),
            _ => None,
        });
        if let Some(unit) = unit.filter(|_| !text[end + 1..].starts_with(|c: char| c.is_ascii_lowercase())) {
            let n = (text[..end].parse::<f64>().ok()? * unit).round();
            return (1.0..=9_007_199_254_740_991.0).contains(&n).then(|| (n as u64, &text[end + 1..]));
        }
    }
    let ends_here = |t: &str| digits(t.strip_prefix(['.', ',']).unwrap_or(t)) == 0;
    let number = |end: usize| {
        let n: u64 = text[..end].chars().filter(char::is_ascii_digit).collect::<String>().parse().ok()?;
        (n > 0 && n <= 9_007_199_254_740_991).then(|| (n, &text[end..]))
    };
    let mut ends = Vec::new();
    if !text.starts_with('0') && whole <= 2 {
        // 1,31,072: groups of two, then one of three.
        let mut at = whole;
        while text[at..].starts_with(',') && digits(&text[at + 1..]) == 2 {
            at += 3;
        }
        if at > whole && text[at..].starts_with(',') && digits(&text[at + 1..]) == 3 {
            ends.push(at + 4);
        }
    }
    if !text.starts_with('0') && whole <= 3 {
        let mut at = whole;
        let mut groups = Vec::new();
        while let Some(rest) = text[at..].strip_prefix([',', '.', ' ', '_', '\'', '\u{a0}', '\u{202f}']).filter(|r| digits(r) >= 3) {
            at = text.len() - rest.len() + 3;
            groups.push(at);
        }
        ends.extend(groups.into_iter().rev());
    }
    ends.push(whole);
    number(ends.into_iter().find(|end| ends_here(&text[*end..]))?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_count_can_have_groups() {
        let n = |t: &str| count(t).map(|(n, _)| n);
        for (text, expected) in [
            ("131072 tokens", 131_072), ("131,072 t", 131_072), ("131.072", 131_072), ("131 072 tokens", 131_072), ("131'072", 131_072),
            ("1,31,072 tokens", 131_072), ("131\u{202f}072", 131_072), ("128k tokens", 128_000), ("1.5m", 1_500_000), ("8 192 2000", 8192),
            ("200000. Then", 200_000), ("1,048,576", 1_048_576), ("3.141", 3141),
        ] {
            assert_eq!(n(text), Some(expected), "{text}");
        }
        for text in ["0.125 s", "3.14", "abc", "0", "1,234,5678"] {
            assert_eq!(n(text), None, "{text}");
        }
    }

    #[test]
    fn an_overflow_reads_as_claude_code_expects_it() {
        let message = "This model's maximum context length is 131,072 tokens. However, you requested 140000 tokens";
        assert_eq!(prompt_too_long(message), format!("prompt is too long: 140000 tokens > 131072 maximum ({message})"));
        assert!(is_context_overflow(400, message) && !is_context_overflow(429, message) && !is_context_overflow(500, message));
        assert!(is_context_overflow(400, "Input exceeds the model's context window"));
        assert!(is_context_overflow(413, "context_length_exceeded"));
        assert_eq!(maximum_tokens("the limit is 60 requests; limit of 8192 tokens"), Some(8192));
        assert_eq!(prompt_too_long("Prompt is too long: 5"), "Prompt is too long: 5");
    }

    #[test]
    fn a_small_body_cannot_expand_past_the_limit() {
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        std::io::Write::write_all(&mut gzip, &[b'a'; 5000]).unwrap();
        let packed = gzip.finish().unwrap();
        assert_eq!(decode(packed.clone(), "", 5000).ok().unwrap().len(), 5000);
        assert_eq!(decode(packed, "gzip", 4999).err().unwrap().status, 413);
        assert_eq!(decode(b"{}".to_vec(), "gzip", 10).err().unwrap().status, 400);
        assert_eq!(decode(b"{}".to_vec(), "identity", 10).ok().unwrap(), "{}");
    }

    #[test]
    fn an_upstream_error_gives_its_message() {
        assert_eq!(upstream_message(r#"[{"error":{"message":"a"}}]"#), "a");
        assert_eq!(upstream_message(r#"{"error":"b"}"#), "b");
        assert_eq!(upstream_message(r#"{"message":"c"}"#), "c");
        assert_eq!(upstream_message("<html>"), "<html>");
        assert_eq!(upstream_message(r#"{"error":{"message":{"detail":"d"}}}"#), r#"{"detail":"d"}"#);
    }
}
