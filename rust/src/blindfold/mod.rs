//! Makes Claude Code and Codex reach the gateway while they keep their official endpoint.
//!
//! Both honour HTTPS_PROXY, so they send `CONNECT host:443` here. For a host of the table in
//! `routes`, this module terminates TLS with a private leaf certificate, sends the API paths of an
//! active tool to the gateway and re-originates every other path to its own host. Any other host is
//! tunneled: the bytes pass and stay encrypted.

mod capture;
mod destination;
mod relay;
mod routes;

use std::collections::HashSet;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, RwLock};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Empty, Full};
use hyper::body::{Body, Frame, Incoming, SizeHint};
use hyper::header::{CONNECTION, CONTENT_TYPE, HOST, HeaderValue, UPGRADE};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode, Uri, Version};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use tokio_rustls::rustls::{ServerConfig, crypto};
use tokio_rustls::{TlsAcceptor, TlsConnector};

use self::capture::{Capture, Exchange, WsCapture};
use crate::args::{Args, parse_port};
use crate::config::derive_active_tools;
use crate::net::{self, MAX_HEADERS, client_tls, connect_any, serve_until};
use crate::proxy::Proxy;
use crate::wsframe::negotiates_deflate;

const IDLE: Duration = Duration::from_secs(120);
const HEADER_TIMEOUT: Duration = Duration::from_secs(60);

type AnyBody = BoxBody<Bytes, hyper::Error>;
type Answer = Response<AnyBody>;

trait Stream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Stream for T {}

/// What to run, and for which gateway.
#[derive(Default)]
pub struct Options {
    pub port: u16,
    pub gateway_host: String,
    pub gateway_port: u16,
    pub config: PathBuf,
    pub certs: PathBuf,
    pub token_file: PathBuf,
    /// The tools whose API paths go to the gateway, with commas between them.
    pub active_tools: String,
    /// The gateway runs it, so nobody may stop it with a signal.
    pub embedded: bool,
    pub verbose: bool,
    pub capture: Option<Arc<Capture>>,
    pub resolve: Vec<(String, SocketAddr)>,
}

/// An interceptor that listens. To drop it ends its connections too, as the end of a process would.
pub struct Running {
    accept: JoinHandle<()>,
    leaving: watch::Sender<bool>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

impl Running {
    /// Frees the port. Requests in progress and tunnels go on for as long as this value lives.
    pub async fn stop_listening(&mut self) {
        self.accept.abort();
        let _ = (&mut self.accept).await;
        self.leaving.send_replace(true);
    }
}

struct Interceptor {
    port: u16,
    embedded: bool,
    gateway: String,
    gateway_port: u16,
    config: PathBuf,
    token_file: PathBuf,
    verbose: bool,
    capture: Option<Arc<Capture>>,
    /// `--resolve host:port:address:port`, as in curl: where a re-originated request connects.
    resolve: Vec<(String, SocketAddr)>,
    active_tools: RwLock<Vec<String>>,
    refused: Mutex<HashSet<String>>,
    acceptor: TlsAcceptor,
    connector: TlsConnector,
    /// For the requests this process sends to their own host. A tunnel stays direct, as in Node.
    proxy: Option<Proxy>,
    /// True when the port is free again, and closed when the interceptor stops.
    leaving: watch::Receiver<bool>,
}

pub fn run(args: &Args) -> i32 {
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(r) => r,
        Err(err) => {
            warn!("[blindfold] cannot start: {err}");
            return 1;
        }
    };
    runtime.block_on(async {
        match serve(args).await {
            Ok(()) => 0,
            Err(message) => {
                warn!("[blindfold] {message}");
                1
            }
        }
    })
}

async fn serve(args: &Args) -> Result<(), String> {
    let options = Options {
        port: args.port("port", "LLM_SWITCHER_BLINDFOLD_PORT", 3457),
        gateway_host: args.get("gateway-host").unwrap_or("127.0.0.1").into(),
        gateway_port: args.port("gateway-port", "LLM_SWITCHER_PORT", 3456),
        config: args.get("config").unwrap_or("config.json").into(),
        certs: args.get("certs").unwrap_or("blindfold/certs").into(),
        token_file: args.get("token-file").unwrap_or("admin.token").into(),
        active_tools: args.get("active-tools").unwrap_or("").into(),
        embedded: false,
        verbose: args.has("verbose"),
        capture: args.get("capture").map(Capture::new),
        resolve: args.get("resolve").map(parse_resolve).transpose()?.into_iter().collect(),
    };
    let capture = options.capture.clone();
    let mut running = start(options).await?;
    match capture {
        None => drop((&mut running.accept).await),
        Some(capture) => {
            crate::stop_signal().await;
            capture.flush_open();
        }
    }
    Ok(())
}

pub async fn start(options: Options) -> Result<Running, String> {
    let (acceptor, connector) = tls(&options.certs)?;
    let mut active: Vec<String> = options.active_tools.split(',').map(|t| t.trim().to_owned()).filter(|t| !t.is_empty()).collect();
    active.sort();
    let (sender, leaving) = watch::channel(false);
    let this = Arc::new(Interceptor {
        port: options.port,
        embedded: options.embedded,
        gateway: format!("{}:{}", options.gateway_host, options.gateway_port),
        gateway_port: options.gateway_port,
        config: options.config,
        token_file: options.token_file,
        verbose: options.verbose,
        capture: options.capture,
        resolve: options.resolve,
        active_tools: RwLock::new(active),
        refused: Mutex::default(),
        acceptor,
        connector,
        proxy: Proxy::from_env()?,
        leaving,
    });
    let listener = TcpListener::bind(("127.0.0.1", this.port)).await.map_err(|e| format!("cannot listen on {}: {e}", this.port))?;
    say!("[blindfold] proxy on http://127.0.0.1:{}", this.port);
    say!("[blindfold] intercepts {}", routes::hosts().collect::<Vec<_>>().join(", "));
    let tools = this.tools().join(",");
    say!("[blindfold] api paths -> http://{} for {}", this.gateway, if tools.is_empty() { "no tool" } else { &tools });
    say!("[blindfold] every other path is re-originated to its own host; local destinations are refused");

    let accept = tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let _ = stream.set_nodelay(true);
                    this.spawn(this.clone().serve_proxy(stream));
                }
                // Out of file descriptors, for one: wait for some to close.
                Err(err) => {
                    warn!("[blindfold] proxy error: {err}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    });
    Ok(Running { accept, leaving: sender })
}

fn parse_resolve(value: &str) -> Result<(String, SocketAddr), String> {
    let bad = || format!("--resolve needs host:port:address:port, not {value}");
    let (host, rest) = value.split_once(':').ok_or_else(bad)?;
    let (_, address) = rest.split_once(':').ok_or_else(bad)?;
    Ok((host.to_owned(), address.parse().map_err(|_| bad())?))
}

fn tls(dir: &std::path::Path) -> Result<(TlsAcceptor, TlsConnector), String> {
    let unreadable = |e: String| {
        format!("cannot read the leaf certificate in {}: {e}\n[blindfold] run blindfold/make-certs.sh first", dir.display())
    };
    let chain = CertificateDer::pem_file_iter(dir.join("leaf.pem"))
        .and_then(|certs| certs.collect::<Result<Vec<_>, _>>())
        .map_err(|e| unreadable(e.to_string()))?;
    let key = PrivateKeyDer::from_pem_file(dir.join("leaf.key")).map_err(|e| unreadable(e.to_string()))?;
    let provider = Arc::new(crypto::aws_lc_rs::default_provider());
    let mut server = ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .map_err(|e| unreadable(e.to_string()))?;
    server.alpn_protocols = vec![b"http/1.1".to_vec()];

    Ok((TlsAcceptor::from(Arc::new(server)), client_tls()?))
}

fn full(body: impl Into<Bytes>) -> AnyBody {
    Full::new(body.into()).map_err(|never: Infallible| match never {}).boxed()
}

fn answer(status: u16, kind: &'static str, body: impl Into<Bytes>) -> Answer {
    let mut response = Response::new(full(body));
    *response.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    response.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static(kind));
    response
}

fn json_answer(status: u16, body: &Value) -> Answer {
    answer(status, "application/json", body.to_string())
}

/// An answer that ends the connection and carries no body.
fn closing(status: u16) -> Answer {
    let mut response = Response::new(Empty::new().map_err(|never: Infallible| match never {}).boxed());
    *response.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    response.headers_mut().insert(CONNECTION, HeaderValue::from_static("close"));
    response
}

fn http1() -> hyper::server::conn::http1::Builder {
    let mut builder = hyper::server::conn::http1::Builder::new();
    builder.timer(TokioTimer::new()).header_read_timeout(HEADER_TIMEOUT).preserve_header_case(true).max_headers(MAX_HEADERS);
    builder
}

fn split_target(target: &str) -> (&str, u16) {
    match target.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() && !port.contains(']') => (host, parse_port(port).unwrap_or(443)),
        _ => (target, 443),
    }
}

fn is_upgrade(request: &Request<Incoming>) -> bool {
    request.headers().contains_key(UPGRADE)
        && request.headers().get_all(CONNECTION).iter().any(|v| v.to_str().is_ok_and(|v| v.to_ascii_lowercase().contains("upgrade")))
}

enum Hop {
    Gateway(String),
    Origin,
}

impl Interceptor {
    fn tools(&self) -> Vec<String> {
        self.active_tools.read().unwrap().clone()
    }

    /// Runs a connection until it ends, or until the interceptor stops.
    fn spawn(&self, connection: impl Future<Output = ()> + Send + 'static) {
        let mut leaving = self.leaving.clone();
        tokio::spawn(async move {
            tokio::select! {
                // Only a closed channel ends this wait.
                _ = leaving.wait_for(|_| false) => {}
                () = connection => {}
            }
        });
    }

    fn log(&self, line: impl FnOnce() -> String) {
        if self.verbose {
            say!("[blindfold] {}", line());
        }
    }

    // ---------- the proxy port ----------

    async fn serve_proxy(self: Arc<Self>, stream: TcpStream) {
        let this = self.clone();
        let service = service_fn(move |request| {
            let this = this.clone();
            async move { Ok::<_, Infallible>(this.proxy_request(request).await) }
        });
        if let Err(err) = serve_until(http1().serve_connection(TokioIo::new(stream), service).with_upgrades(), self.leaving.clone()).await {
            self.log(|| format!("client error: {err}"));
        }
    }

    async fn proxy_request(self: Arc<Self>, request: Request<Incoming>) -> Answer {
        if request.method() == Method::CONNECT {
            return self.connect(request).await;
        }
        let url = url::Url::parse("http://blindfold.invalid").and_then(|base| base.join(&request.uri().to_string())).ok();
        if request.method() == Method::POST && url.as_ref().is_some_and(|u| u.path() == "/_control/active-tools") {
            return self.reload_tools(&request);
        }
        let challenge = url.and_then(|u| u.query_pairs().find(|(k, _)| k == "challenge").map(|(_, v)| v.into_owned()));
        match challenge.filter(|c| !c.is_empty()) {
            Some(nonce) => json_answer(200, &self.identity(&nonce)),
            None => answer(200, "text/plain", "llm-switcher blindfold proxy\n"),
        }
    }

    fn token(&self) -> String {
        std::fs::read_to_string(&self.token_file).map(|t| t.trim().to_owned()).unwrap_or_default()
    }

    /// Only a process that reads admin.token can answer HMAC(token, nonce). The fields and their
    /// order are those of `identityProof` in state.mjs.
    fn identity(&self, nonce: &str) -> Value {
        let (pid, tools, token) = (std::process::id(), self.tools().join(","), self.token());
        let mut proof = String::new();
        if !token.is_empty() {
            let message = format!("blindfold|{}|{pid}|{}|{tools}|{nonce}", self.port, self.gateway_port);
            let key = aws_lc_rs::hmac::Key::new(aws_lc_rs::hmac::HMAC_SHA256, token.as_bytes());
            proof = aws_lc_rs::hmac::sign(&key, message.as_bytes()).as_ref().iter().map(|b| format!("{b:02x}")).collect();
        }
        json!({
            "proxy": "llm-switcher-blindfold", "proof": proof, "role": "blindfold", "port": self.port, "pid": pid,
            "gatewayPort": self.gateway_port, "activeTools": tools, "embedded": self.embedded
        })
    }

    /// The request body is ignored on purpose: config.json is the one copy both ends agree on.
    fn reload_tools(&self, request: &Request<Incoming>) -> Answer {
        let token = self.token();
        let given = request.headers().get("x-llm-switcher-token").map(HeaderValue::as_bytes).unwrap_or_default();
        if token.is_empty() || aws_lc_rs::constant_time::verify_slices_are_equal(given, token.as_bytes()).is_err() {
            return json_answer(403, &json!({ "ok": false, "error": "forbidden" }));
        }
        let parsed = std::fs::read(&self.config)
            .map_err(|e| e.to_string())
            .and_then(|raw| serde_json::from_slice::<Value>(&raw).map_err(|e| e.to_string()));
        match parsed {
            Ok(config) => {
                let next = derive_active_tools(&config);
                self.log(|| format!("active tools -> {}", next.join(",")));
                self.active_tools.write().unwrap().clone_from(&next);
                json_answer(200, &json!({ "ok": true, "activeTools": next }))
            }
            // The set in memory stays: a config that cannot be read must not switch a tool off.
            Err(err) => json_answer(500, &json!({ "ok": false, "error": err })),
        }
    }

    async fn connect(self: Arc<Self>, request: Request<Incoming>) -> Answer {
        let target = request.uri().to_string();
        let (host, port) = split_target(&target);
        if routes::is_intercepted(host) {
            self.log(|| format!("intercept CONNECT {target}"));
            let host = routes::normalize_host(host);
            let this = self.clone();
            self.spawn(async move {
                if let Ok(upgraded) = hyper::upgrade::on(request).await {
                    this.serve_intercepted(TokioIo::new(upgraded), host).await;
                }
            });
            return Response::new(full(""));
        }
        let addresses = match destination::check(host, port).await {
            Ok(addresses) => addresses,
            Err(refusal) => {
                self.report_refusal(&target, &refusal.reason);
                return closing(refusal.status);
            }
        };
        self.log(|| format!("tunnel CONNECT {target} -> {}", addresses[0]));
        let Ok(upstream) = connect_any(&addresses, IDLE).await else { return closing(502) };
        self.spawn(async move {
            if let Ok(upgraded) = hyper::upgrade::on(request).await {
                relay::run(TokioIo::new(upgraded), upstream, Some(IDLE), None).await;
            }
        });
        Response::new(full(""))
    }

    /// Printed without --verbose, once per target: split DNS can resolve a public name to a private
    /// address, and the user must be able to see why it fails.
    fn report_refusal(&self, target: &str, reason: &str) {
        let mut seen = self.refused.lock().unwrap();
        if seen.len() <= 1000 && seen.insert(target.to_owned()) {
            warn!("[blindfold] refused CONNECT {target}: {reason}");
        }
    }

    // ---------- inside the terminated TLS session ----------

    async fn serve_intercepted(self: Arc<Self>, stream: impl Stream + 'static, host: String) {
        let tls = match tokio::time::timeout(IDLE, self.acceptor.accept(stream)).await {
            Ok(Ok(tls)) => tls,
            Ok(Err(err)) => return self.log(|| format!("tls client error: {err}")),
            Err(_) => return,
        };
        let this = self.clone();
        let service = service_fn(move |request| {
            let (this, host) = (this.clone(), host.clone());
            async move { Ok::<_, Infallible>(this.intercepted_request(request, &host).await) }
        });
        if let Err(err) = serve_until(http1().serve_connection(TokioIo::new(tls), service).with_upgrades(), self.leaving.clone()).await {
            self.log(|| format!("client error: {err}"));
        }
    }

    async fn intercepted_request(&self, request: Request<Incoming>, host: &str) -> Answer {
        if routes::misdirected(host, request.headers()) {
            return if is_upgrade(&request) { closing(421) } else { answer(421, "text/plain", "Misdirected Request") };
        }
        let target = request.uri().path_and_query().map_or("/", |p| p.as_str()).to_owned();
        let hop = match routes::gateway_path(host, &target, &self.active_tools.read().unwrap()) {
            Some(path) => Hop::Gateway(path),
            None => Hop::Origin,
        };
        let upgrade = is_upgrade(&request);
        let unreachable = match hop {
            Hop::Gateway(_) => "gateway",
            Hop::Origin => "upstream",
        };
        self.log(|| format!("{unreachable} {} {host}{target}", request.method()));
        match self.forward(request, host, &target, hop, upgrade).await {
            Ok(response) => response,
            Err(_) if upgrade => closing(502),
            Err(err) => {
                let text = format!("{unreachable} unreachable: {err}");
                if unreachable == "gateway" {
                    json_answer(502, &json!({ "error": { "message": text } }))
                } else {
                    answer(502, "text/plain", text)
                }
            }
        }
    }

    async fn open(&self, host: &str, hop: &Hop) -> std::io::Result<Box<dyn Stream>> {
        if let Hop::Gateway(_) = hop {
            let stream = TcpStream::connect(&self.gateway).await?;
            stream.set_nodelay(true)?;
            return Ok(Box::new(stream));
        }
        let Some((_, address)) = self.resolve.iter().find(|(h, _)| h == host) else {
            return Ok(Box::new(net::secure(self.proxy.as_ref(), &self.connector, host, 443, IDLE).await?));
        };
        let stream = connect_any(&[*address], IDLE).await?;
        let name = ServerName::try_from(host.to_owned()).map_err(std::io::Error::other)?;
        let shaken = tokio::time::timeout(IDLE, self.connector.connect(name, stream)).await;
        Ok(Box::new(shaken.map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "TLS handshake timed out"))??))
    }

    /// Dropping the answer drops this connection too, so an upstream never keeps streaming to a
    /// client that left. An upstream that fails mid-body cuts the client off the same way.
    async fn forward(
        &self,
        mut request: Request<Incoming>,
        host: &str,
        target: &str,
        hop: Hop,
        upgrade: bool,
    ) -> Result<Answer, Box<dyn std::error::Error + Send + Sync>> {
        let to_gateway = matches!(hop, Hop::Gateway(_));
        let method = request.method().to_string();
        let exchange = match &self.capture {
            Some(c) if !upgrade => Some(Exchange::new(c.clone(), &method, target, request.headers(), to_gateway)),
            _ => None,
        };
        let shown = self.capture.as_ref().map(|_| capture::redact(request.headers()));
        let client_side = upgrade.then(|| hyper::upgrade::on(&mut request));

        let stream = self.open(host, &hop).await?;
        *request.version_mut() = Version::HTTP_11;
        *request.uri_mut() = match &hop {
            Hop::Gateway(path) => path.parse::<Uri>()?,
            Hop::Origin => target.parse::<Uri>()?,
        };
        if to_gateway {
            routes::gateway_headers(request.headers_mut(), &self.gateway);
        } else {
            request.headers_mut().insert(HOST, HeaderValue::from_str(host)?);
        }

        let (mut sender, connection) =
            hyper::client::conn::http1::Builder::new().preserve_header_case(true).max_headers(MAX_HEADERS).handshake(TokioIo::new(stream)).await?;
        tokio::spawn(async move {
            let _ = connection.with_upgrades().await;
        });
        let request = request.map(|body| Tap { body, exchange: exchange.clone(), response: false });
        let mut response = sender.send_request(request).await?;

        if let Some(client_side) = client_side.filter(|_| response.status() == StatusCode::SWITCHING_PROTOCOLS) {
            let server_side = hyper::upgrade::on(&mut response);
            let inflate = response.headers().get("sec-websocket-extensions").and_then(|v| v.to_str().ok()).is_some_and(negotiates_deflate);
            let capture = self.capture.clone().map(|c| WsCapture::new(c, &method, target, shown.unwrap_or_default(), inflate));
            self.spawn(async move {
                if let (Ok(client), Ok(server)) = tokio::join!(client_side, server_side) {
                    relay::run(TokioIo::new(client), TokioIo::new(server), None, capture).await;
                }
            });
            return Ok(response.map(|_| full("")));
        }
        if let Some(e) = &exchange {
            e.lock().unwrap().answered(response.status().as_u16(), response.headers());
        }
        Ok(response.map(|body| Tap { body, exchange, response: true }.boxed()))
    }
}

/// A body that lets the capture see its bytes as they pass.
struct Tap {
    body: Incoming,
    exchange: Option<Arc<Mutex<Exchange>>>,
    response: bool,
}

impl Body for Tap {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, hyper::Error>>> {
        let polled = Pin::new(&mut self.body).poll_frame(cx);
        if let (Some(exchange), Poll::Ready(frame)) = (&self.exchange, &polled) {
            let mut exchange = exchange.lock().unwrap();
            match frame {
                Some(Ok(f)) => {
                    if let Some(data) = f.data_ref() {
                        if self.response { exchange.response_bytes(data) } else { exchange.request_bytes(data) }
                    }
                }
                None if self.response => exchange.finish(),
                _ => {}
            }
            // With a known length, hyper stops at the last byte and does not poll for the end.
            if self.response && self.body.is_end_stream() {
                exchange.finish();
            }
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        // The exchange of an answer without a body is finished here: nothing polls it.
        let end = self.body.is_end_stream();
        if let (true, true, Some(exchange)) = (end, self.response, &self.exchange) {
            exchange.lock().unwrap().finish();
        }
        end
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_connect_target_splits_at_its_port() {
        assert_eq!(split_target("chatgpt.com:443"), ("chatgpt.com", 443));
        assert_eq!(split_target("[::1]:22"), ("[::1]", 22));
        assert_eq!(split_target("[::1]"), ("[::1]", 443));
        assert_eq!(split_target("example.com"), ("example.com", 443));
        assert_eq!(split_target("example.com:99999"), ("example.com", 443));
    }
}
