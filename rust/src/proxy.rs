//! The proxy of a company network, under the same switch as in Node: NODE_USE_ENV_PROXY=1. Without the
//! switch the proxy variables do nothing: HTTPS_PROXY often names the interceptor of this very program.

use std::env::var;
use std::io::{Error, ErrorKind};

use base64::Engine;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use url::Url;

use crate::net::percent_decode;

const MAX_ANSWER: usize = 16 * 1024;

pub struct Proxy {
    http: Option<Url>,
    https: Option<Url>,
    everywhere: bool,
    /// A name covers its subdomains too. A port limits the entry to that port.
    direct: Vec<(String, Option<u16>)>,
}

impl Proxy {
    pub fn from_env() -> Result<Option<Self>, String> {
        let on = var("NODE_USE_ENV_PROXY").is_ok_and(|v| v == "1") || var("NODE_OPTIONS").is_ok_and(|v| v.split_whitespace().any(|o| o == "--use-env-proxy"));
        let read = |low: &str, up: &str| var(low).or_else(|_| var(up)).unwrap_or_default();
        if !on {
            return Ok(None);
        }
        Self::new(&read("http_proxy", "HTTP_PROXY"), &read("https_proxy", "HTTPS_PROXY"), &read("no_proxy", "NO_PROXY"))
    }

    fn new(http: &str, https: &str, direct: &str) -> Result<Option<Self>, String> {
        let http = address(http)?;
        let https = address(https)?.or_else(|| http.clone());
        if https.is_none() {
            return Ok(None);
        }
        let entries = direct.split([',', ' ', '\t']).filter(|e| !e.is_empty());
        let named = entries.map(|entry| {
            let (name, port) = match entry.rsplit_once(':').map(|(name, port)| (name, port.parse())) {
                Some((name, Ok(port))) if !name.is_empty() => (name, Some(port)),
                _ => (entry, None),
            };
            let name = name.strip_prefix('*').unwrap_or(name);
            (name.strip_prefix('.').unwrap_or(name).to_ascii_lowercase(), port)
        });
        // This program talks to its own admin process and often to a local upstream.
        let local = ["127.0.0.1", "localhost"].map(|name| (name.to_owned(), None));
        Ok(Some(Self { http, https, everywhere: direct.trim() == "*", direct: named.filter(|(name, _)| !name.is_empty()).chain(local).collect() }))
    }

    /// The proxy for this host, or `None` for a direct connection.
    pub fn route(&self, secure: bool, host: &str, port: u16) -> Option<&Url> {
        let host = host.to_ascii_lowercase();
        let covers = |(name, only): &(String, Option<u16>)| only.is_none_or(|p| p == port) && host.strip_suffix(name.as_str()).is_some_and(|left| left.is_empty() || left.ends_with('.'));
        let direct = self.everywhere || self.direct.iter().any(covers);
        if secure { self.https.as_ref() } else { self.http.as_ref() }.filter(|_| !direct)
    }
}

fn address(text: &str) -> Result<Option<Url>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let full = if text.contains("://") { text.to_owned() } else { format!("http://{text}") };
    // The message holds no address: it can carry a password.
    let url = Url::parse(&full).map_err(|e| format!("the proxy address of the environment is not valid: {e}"))?;
    match url.scheme() {
        "http" | "https" if url.has_host() => Ok(Some(url)),
        other => Err(format!("the proxy of the environment uses {other}://; only http:// and https:// work")),
    }
}

/// Asks the proxy for a way through to `host:port`. After that, the bytes belong to that host.
pub async fn tunnel<S>(stream: &mut S, proxy: &Url, host: &str, port: u16) -> std::io::Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + ?Sized,
{
    let host = if host.contains(':') { format!("[{host}]") } else { host.to_owned() };
    let mut head = format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\nProxy-Connection: keep-alive\r\n");
    if !proxy.username().is_empty() || proxy.password().is_some() {
        let pair = format!("{}:{}", percent_decode(proxy.username()), percent_decode(proxy.password().unwrap_or("")));
        head += &format!("Proxy-Authorization: Basic {}\r\n", base64::engine::general_purpose::STANDARD.encode(pair));
    }
    head += "\r\n";
    stream.write_all(head.as_bytes()).await?;
    stream.flush().await?;
    // One byte at a time: the next byte after the head can be the first of the host.
    let mut answer = Vec::new();
    while !answer.ends_with(b"\r\n\r\n") {
        if answer.len() >= MAX_ANSWER {
            return Err(Error::other("the proxy sent no end of its answer"));
        }
        answer.push(stream.read_u8().await.map_err(|e| Error::new(e.kind(), "the proxy closed the connection"))?);
    }
    let status = String::from_utf8_lossy(&answer).split(' ').nth(1).and_then(|s| s.get(..3)?.parse::<u16>().ok()).unwrap_or(0);
    if (200..300).contains(&status) { Ok(()) } else { Err(Error::new(ErrorKind::ConnectionRefused, format!("the proxy refused {host}:{port} with HTTP {status}"))) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_finds_its_proxy() {
        let host = |p: &Proxy, secure, host: &str, port| p.route(secure, host, port).map(|u| u.host_str().unwrap().to_owned());
        assert!(Proxy::new("", "", "").unwrap().is_none());
        let p = Proxy::new("http://one:1", "", "").unwrap().unwrap();
        assert_eq!(host(&p, false, "a.example", 80).as_deref(), Some("one"));
        assert_eq!(host(&p, true, "a.example", 443).as_deref(), Some("one"), "HTTPS takes the HTTP proxy when it has none");
        assert_eq!(host(&p, false, "127.0.0.1", 9), None);
        assert_eq!(host(&p, false, "LocalHost", 9), None);
        let p = Proxy::new("", "two:2", "").unwrap().unwrap();
        assert_eq!(host(&p, false, "a.example", 80), None);
        assert_eq!(host(&p, true, "a.example", 443).as_deref(), Some("two"));
        assert!(Proxy::new("socks5://x:1", "", "").is_err());
    }

    #[test]
    fn a_host_can_be_left_out() {
        let through = |list: &str, name: &str| Proxy::new("http://one:1", "", list).unwrap().unwrap().route(false, name, 80).is_some();
        for list in ["*", "a.example", ".example", "example", "*.example", "a.example:80", "b.x, a.example", "b.x a.example", "A.EXAMPLE"] {
            assert!(!through(list, "a.example"), "{list}");
        }
        for list in ["a.example:81", "ample", "b.a.example", ":80", "*."] {
            assert!(through(list, "a.example"), "{list}");
        }
    }
}
