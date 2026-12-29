//! Outgoing connections: TCP over every address of a host, TLS, and one pooled HTTP client.

use std::future::Future;
use std::io::{Error, ErrorKind, Write};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::header::{ACCEPT, ACCEPT_LANGUAGE, CONTENT_ENCODING, HeaderMap, HeaderName, HeaderValue, LOCATION, USER_AGENT};
use hyper::server::conn::http1;
use hyper::service::HttpService;
use hyper::{Method, Request, Response, Uri};
use hyper_util::client::legacy;
use hyper_util::client::legacy::connect::{Connected, Connection};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, ServerName};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio_rustls::rustls::{ClientConfig, RootCertStore, crypto};
use tokio_rustls::{TlsConnector, client::TlsStream};

use crate::js;
use crate::proxy::{self, Proxy};

/// Serves one connection until it ends. When `leaving` turns true, the request in progress is the last one,
/// and an idle connection closes at once.
pub async fn serve_until<I, S, B>(connection: http1::UpgradeableConnection<I, S>, mut leaving: watch::Receiver<bool>) -> hyper::Result<()>
where
    I: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
    S: HttpService<Incoming, ResBody = B>,
    S::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    B: hyper::body::Body + 'static,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let mut connection = std::pin::pin!(connection);
    tokio::select! {
        ended = connection.as_mut() => return ended,
        _ = leaving.wait_for(|leaving| *leaving) => {}
    }
    connection.as_mut().graceful_shutdown();
    connection.await
}

pub type Body = BoxBody<Bytes, Error>;

pub fn full(bytes: impl Into<Bytes>) -> Body {
    Full::new(bytes.into()).map_err(|never| match never {}).boxed()
}

/// The limit of Node, which hyper would set to 100.
pub const MAX_HEADERS: usize = 2000;
/// The head start of an address before the next one is tried too: a dead IPv6 route must not delay IPv4.
const HEAD_START: Duration = Duration::from_millis(250);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// The time an upstream may take to send its first header.
const HEADERS_TIMEOUT: Duration = Duration::from_secs(300);
/// Short: many servers close an idle connection after 5 s, and a POST on a closed one fails.
const POOL_IDLE: Duration = Duration::from_secs(4);

async fn connect(address: SocketAddr, limit: Duration) -> std::io::Result<TcpStream> {
    match tokio::time::timeout(limit, TcpStream::connect(address)).await {
        Ok(Ok(stream)) => {
            let _ = stream.set_nodelay(true);
            Ok(stream)
        }
        Ok(Err(err)) if err.kind() == ErrorKind::ConnectionRefused => Err(Error::new(err.kind(), format!("connect ECONNREFUSED {address}"))),
        Ok(Err(err)) => Err(Error::new(err.kind(), format!("connect {address}: {err}"))),
        Err(_) => Err(Error::new(ErrorKind::TimedOut, format!("connect ETIMEDOUT {address}"))),
    }
}

/// The first address that answers. Each one gets the whole `limit`.
pub async fn connect_any(addresses: &[SocketAddr], limit: Duration) -> std::io::Result<TcpStream> {
    let mut left = addresses.iter().copied();
    let mut attempts = tokio::task::JoinSet::new();
    let mut last = Error::new(ErrorKind::NotFound, "no address");
    loop {
        let next = left.next();
        if let Some(address) = next {
            attempts.spawn(connect(address, limit));
        }
        tokio::select! {
            ended = attempts.join_next() => match ended {
                Some(Ok(Ok(stream))) => return Ok(stream),
                Some(Ok(Err(error))) => last = error,
                Some(Err(error)) => last = Error::other(error),
                None => return Err(last),
            },
            () = tokio::time::sleep(HEAD_START), if left.len() > 0 => {}
        }
    }
}

/// The public roots, plus the file under which a company CA is already installed for Node.
pub fn client_tls() -> Result<TlsConnector, String> {
    let mut roots = RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
    if let Some(file) = std::env::var_os("NODE_EXTRA_CA_CERTS").filter(|f| !f.is_empty()) {
        match CertificateDer::pem_file_iter(&file) {
            Ok(certs) => {
                roots.add_parsable_certificates(certs.flatten());
            }
            Err(err) => warn!("[llm-switcher] ignoring NODE_EXTRA_CA_CERTS: {err}"),
        }
    }
    let mut config = ClientConfig::builder_with_provider(Arc::new(crypto::aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(TlsConnector::from(Arc::new(config)))
}

pub fn percent_decode(text: &str) -> String {
    let (bytes, mut out, mut i) = (text.as_bytes(), Vec::with_capacity(text.len()), 0);
    while i < bytes.len() {
        let hex = bytes.get(i + 1..i + 3).filter(|_| bytes[i] == b'%').and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok());
        out.push(hex.unwrap_or(bytes[i]));
        i += if hex.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub trait Io: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Io for T {}
/// A connection to a host: direct, or through a proxy.
pub type Wire = Box<dyn Io>;

async fn shake<S: Io>(tls: &TlsConnector, host: &str, stream: S, limit: Duration) -> std::io::Result<TlsStream<S>> {
    let name = ServerName::try_from(host.to_owned()).map_err(Error::other)?;
    let shaken = tokio::time::timeout(limit, tls.connect(name, stream)).await;
    shaken.map_err(|_| Error::new(ErrorKind::TimedOut, "TLS handshake timed out"))?
}

async fn direct(host: &str, port: u16, limit: Duration) -> std::io::Result<TcpStream> {
    let found = tokio::net::lookup_host((host, port)).await;
    let addresses: Vec<SocketAddr> = found.map_err(|e| Error::new(e.kind(), format!("getaddrinfo {host}: {e}")))?.collect();
    connect_any(&addresses, limit).await
}

/// Opens the way to a host and stops before its TLS. `limit` holds for each step.
async fn wire(proxy: Option<&Proxy>, tls: &TlsConnector, secure: bool, host: &str, port: u16, limit: Duration) -> std::io::Result<Wire> {
    let Some(via) = proxy.and_then(|p| p.route(secure, host, port)) else { return Ok(Box::new(direct(host, port, limit).await?)) };
    let name = via.host_str().unwrap_or("").trim_matches(['[', ']']);
    let stream = direct(name, via.port_or_known_default().unwrap_or(80), limit).await?;
    let mut stream: Wire = if via.scheme() == "https" { Box::new(shake(tls, name, stream, limit).await?) } else { Box::new(stream) };
    let asked = tokio::time::timeout(limit, proxy::tunnel(&mut stream, via, host, port)).await;
    asked.map_err(|_| Error::new(ErrorKind::TimedOut, "the proxy did not answer"))??;
    Ok(stream)
}

/// The TLS connection to a host, through the proxy when the environment asks for one.
pub async fn secure(proxy: Option<&Proxy>, tls: &TlsConnector, host: &str, port: u16, limit: Duration) -> std::io::Result<TlsStream<Wire>> {
    shake(tls, host, wire(proxy, tls, true, host, port, limit).await?, limit).await
}

#[derive(Clone)]
struct Connector {
    tls: TlsConnector,
    proxy: Option<Arc<Proxy>>,
}

enum Upstream {
    Plain(TokioIo<Wire>),
    Tls(Box<TokioIo<TlsStream<Wire>>>),
}

impl tower_service::Service<Uri> for Connector {
    type Response = Upstream;
    type Error = Error;
    type Future = Pin<Box<dyn Future<Output = Result<Upstream, Error>> + Send>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        let Self { tls, proxy } = self.clone();
        Box::pin(async move {
            let host = uri.host().unwrap_or("").trim_matches(['[', ']']);
            let proxy = proxy.as_deref();
            if uri.scheme_str() == Some("https") {
                let stream = secure(proxy, &tls, host, uri.port_u16().unwrap_or(443), CONNECT_TIMEOUT).await?;
                return Ok(Upstream::Tls(Box::new(TokioIo::new(stream))));
            }
            Ok(Upstream::Plain(TokioIo::new(wire(proxy, &tls, false, host, uri.port_u16().unwrap_or(80), CONNECT_TIMEOUT).await?)))
        })
    }
}

impl Connection for Upstream {
    fn connected(&self) -> Connected {
        Connected::new()
    }
}

macro_rules! each {
    ($self:ident, $s:ident => $call:expr) => {
        match $self.get_mut() {
            Upstream::Plain($s) => $call,
            Upstream::Tls($s) => $call,
        }
    };
}

impl hyper::rt::Read for Upstream {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: hyper::rt::ReadBufCursor<'_>) -> Poll<std::io::Result<()>> {
        each!(self, s => Pin::new(s).poll_read(cx, buf))
    }
}

impl hyper::rt::Write for Upstream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        each!(self, s => Pin::new(s).poll_write(cx, buf))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        each!(self, s => Pin::new(s).poll_flush(cx))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        each!(self, s => Pin::new(s).poll_shutdown(cx))
    }
}

/// The innermost reason of an error: the outer ones only say "client error".
pub fn reason(err: &dyn std::error::Error) -> String {
    let mut err = err;
    while let Some(source) = err.source() {
        err = source;
    }
    err.to_string()
}

/// No request here asks for another protocol, so a 101 must not reach the client as an answer.
fn plain(response: Response<Incoming>) -> Result<Response<Incoming>, String> {
    if response.status().is_informational() { Err(format!("the upstream answered HTTP {}", response.status().as_u16())) } else { Ok(response) }
}

pub struct Client {
    http: legacy::Client<Connector, Body>,
    /// The setting for event streams.
    idle: Duration,
}

impl Client {
    pub fn new() -> Result<Self, String> {
        let http = legacy::Client::builder(TokioExecutor::new())
            .pool_idle_timeout(POOL_IDLE)
            .pool_timer(TokioTimer::new())
            .http1_max_headers(MAX_HEADERS)
            .build(Connector { tls: client_tls()?, proxy: Proxy::from_env()?.map(Arc::new) });
        let idle = crate::sse::idle_ms(std::env::var("LLM_SWITCHER_UPSTREAM_IDLE_MS").ok().as_deref());
        Ok(Self { http, idle: Duration::from_millis(idle) })
    }

    /// One request, with the headers `fetch` of Node adds. An upstream can know its clients by them.
    /// A 307 or 308 is followed; another redirect is the answer.
    pub async fn send(&self, method: Method, url: &str, mut headers: HeaderMap, body: Bytes) -> Result<Answer, String> {
        for (name, value) in [(ACCEPT, "*/*"), (ACCEPT_LANGUAGE, "*"), (HeaderName::from_static("sec-fetch-mode"), "cors"), (USER_AGENT, "node")] {
            headers.entry(name).or_insert(HeaderValue::from_static(value));
        }
        let mut target = url::Url::parse(url).map_err(|e| format!("Failed to parse URL from {url}: {e}"))?;
        for _ in 0..5 {
            let mut request = Request::builder().method(method.clone()).uri(target.as_str()).body(full(body.clone())).map_err(|e| e.to_string())?;
            *request.headers_mut() = headers.clone();
            let sent = tokio::time::timeout(HEADERS_TIMEOUT, self.http.request(request)).await;
            let response = plain(sent.map_err(|_| "the upstream sent no headers for 300s".to_owned())?.map_err(|e| reason(&e))?)?;
            let (parts, body) = response.into_parts();
            let next = parts.headers.get(LOCATION).and_then(|l| l.to_str().ok()).and_then(|l| target.join(l).ok());
            if let (307 | 308, Some(next)) = (parts.status.as_u16(), next) {
                if next.origin() != target.origin() {
                    for secret in ["authorization", "x-api-key", "cookie"] {
                        headers.remove(secret);
                    }
                }
                target = next;
                continue;
            }
            let encoding = parts.headers.get(CONTENT_ENCODING).and_then(|e| e.to_str().ok()).unwrap_or("").trim().to_ascii_lowercase();
            let idle = Duration::from_millis(crate::sse::DEFAULT_IDLE_MS);
            return Ok(Answer { status: parts.status.as_u16(), headers: parts.headers, body, inflate: Inflate::new(&encoding), idle, event_idle: self.idle });
        }
        Err("too many redirects".into())
    }

    /// Sends a request as it is, and gives the answer as it comes: nothing is added, followed or decoded.
    pub async fn pass(&self, request: Request<Body>) -> Result<Response<Incoming>, String> {
        self.http.request(request).await.map_err(|e| reason(&e)).and_then(plain)
    }

    pub async fn post_json(&self, url: &str, headers: HeaderMap, body: &Value) -> Result<Answer, String> {
        self.send(Method::POST, url, headers, js::to_json(body).into()).await
    }
}

enum Inflate {
    None,
    Gzip(flate2::write::MultiGzDecoder<Vec<u8>>),
    Deflate(flate2::write::ZlibDecoder<Vec<u8>>),
    Brotli(Box<brotli::DecompressorWriter<Vec<u8>>>),
}

impl Inflate {
    fn new(encoding: &str) -> Self {
        match encoding {
            "gzip" | "x-gzip" => Self::Gzip(flate2::write::MultiGzDecoder::new(Vec::new())),
            "deflate" => Self::Deflate(flate2::write::ZlibDecoder::new(Vec::new())),
            "br" => Self::Brotli(Box::new(brotli::DecompressorWriter::new(Vec::new(), 4096))),
            _ => Self::None,
        }
    }

    fn feed(&mut self, data: Bytes) -> std::io::Result<Bytes> {
        macro_rules! through {
            ($d:expr) => {{
                $d.write_all(&data)?;
                $d.flush()?;
                Ok(std::mem::take($d.get_mut()).into())
            }};
        }
        match self {
            Self::None => Ok(data),
            Self::Gzip(d) => through!(d),
            Self::Deflate(d) => through!(d),
            Self::Brotli(d) => through!(d),
        }
    }
}

/// An answer of an upstream. Dropping it closes the connection, so the upstream stops to write.
pub struct Answer {
    pub status: u16,
    pub headers: HeaderMap,
    body: Incoming,
    inflate: Inflate,
    idle: Duration,
    event_idle: Duration,
}

/// The most that the gateway holds of an answer that it must read whole.
const MAX_ANSWER: usize = 256 * 1024 * 1024;
const MAX_ERROR_TEXT: usize = 1024 * 1024;

impl Answer {
    /// The body is a stream of events that this gateway reads: LLM_SWITCHER_UPSTREAM_IDLE_MS holds for it.
    pub fn as_events(&mut self) {
        self.idle = self.event_idle;
    }

    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn header(&self, name: &str) -> &str {
        self.headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or("")
    }

    /// The next bytes, or `None` at a clean end. An upstream that sends nothing for too long is an error.
    pub async fn chunk(&mut self) -> Result<Option<Bytes>, String> {
        loop {
            let frame = tokio::time::timeout(self.idle, self.body.frame()).await;
            let Some(frame) = frame.map_err(|_| format!("upstream stream sent nothing for {}s", (self.idle.as_millis() as f64 / 1000.0).round()))? else {
                return Ok(None);
            };
            let Ok(data) = frame.map_err(|e| reason(&e))?.into_data() else { continue };
            let data = self.inflate.feed(data).map_err(|e| e.to_string())?;
            if !data.is_empty() {
                return Ok(Some(data));
            }
        }
    }

    pub async fn bytes(mut self) -> Result<Vec<u8>, String> {
        let mut all = Vec::new();
        while let Some(chunk) = self.chunk().await? {
            if all.len() + chunk.len() > MAX_ANSWER {
                return Err(format!("the answer is larger than {} MB", MAX_ANSWER >> 20));
            }
            all.extend_from_slice(&chunk);
        }
        Ok(all)
    }

    /// What came of the body, as text. For the message of an error answer.
    pub async fn text(mut self) -> String {
        let mut all = Vec::new();
        while let (true, Ok(Some(chunk))) = (all.len() < MAX_ERROR_TEXT, self.chunk().await) {
            all.extend_from_slice(&chunk);
        }
        String::from_utf8_lossy(&all).into_owned()
    }

    pub async fn json(self) -> Result<Value, String> {
        js::parse(&self.bytes().await?)
    }
}
