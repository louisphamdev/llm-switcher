//! The admin API writes the configuration of Claude Code and Codex, and that code stays in Node. It runs
//! only while somebody uses the dashboard or the CLI, so it holds no memory for the rest of the day.

use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use http_body_util::BodyExt;
use hyper::{Request, Response};
use hyper::header::{HOST, HeaderValue};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::Notify;

use super::Program;
use super::reply::{Reply, cut, json_reply, piped};
use super::request::TOKEN_HEADER;
use super::store::Paths;
use crate::js;
use crate::net::{Body, Client, full};

const START_LIMIT: Duration = Duration::from_secs(20);
const MIGRATE_LIMIT: Duration = Duration::from_secs(60);

struct Running {
    child: Child,
    port: u16,
}

pub struct Worker {
    client: Arc<Client>,
    script: std::path::PathBuf,
    program: Arc<Program>,
    port: u16,
    token: String,
    idle: Duration,
    running: tokio::sync::Mutex<Option<Running>>,
    /// Open calls, and how many there were: the worker stops when both stay the same for `idle`.
    open: AtomicUsize,
    calls: AtomicU64,
    /// An update put a new program on the disk.
    pub restart: Notify,
}

fn node() -> std::ffi::OsString {
    std::env::var_os("LLM_SWITCHER_NODE").filter(|n| !n.is_empty()).unwrap_or_else(|| "node".into())
}

fn script(paths: &Paths) -> std::path::PathBuf {
    paths.root.join("admin-worker.mjs")
}

/// Rewrites a config of an older release, before the first request needs it.
pub fn migrate(paths: &Paths) -> Result<(), String> {
    let config = paths.config.display();
    let mut command = std::process::Command::new(node());
    command.arg(script(paths)).arg("migrate").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|e| format!("cannot run node to migrate {config}: {e}"))?;
    let end = Instant::now() + MIGRATE_LIMIT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < end => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("node did not migrate {config} in {} s", MIGRATE_LIMIT.as_secs()));
            }
        }
    };
    if status.success() {
        return Ok(());
    }
    let mut error = String::new();
    if let Some(mut stderr) = child.stderr.take() {
        let _ = std::io::Read::read_to_string(&mut stderr, &mut error);
    }
    let error = error.trim().to_owned();
    warn!("[llm-switcher:ERROR] {error}");
    Err(error)
}

/// One call in progress. The worker stops some time after the last one.
struct Open(Arc<Worker>);

impl Open {
    fn new(worker: &Arc<Worker>) -> Self {
        worker.open.fetch_add(1, Ordering::Relaxed);
        worker.calls.fetch_add(1, Ordering::Relaxed);
        Self(worker.clone())
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        let worker = self.0.clone();
        worker.open.fetch_sub(1, Ordering::Relaxed);
        let calls = worker.calls.load(Ordering::Relaxed);
        tokio::spawn(async move {
            tokio::time::sleep(worker.idle).await;
            let mut running = worker.running.lock().await;
            if worker.open.load(Ordering::Relaxed) == 0 && worker.calls.load(Ordering::Relaxed) == calls {
                stop(&mut running).await;
            }
        });
    }
}

async fn stop(running: &mut Option<Running>) {
    if let Some(mut worker) = running.take() {
        let _ = worker.child.kill().await;
    }
}

impl Worker {
    pub fn new(client: Arc<Client>, paths: &Paths, program: Arc<Program>, port: u16, token: &str) -> Arc<Self> {
        let idle = std::env::var("LLM_SWITCHER_ADMIN_IDLE_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(30_000);
        let (script, token, idle) = (script(paths), token.to_owned(), Duration::from_millis(idle));
        Arc::new(Self { client, script, program, port, token, idle, running: Default::default(), open: AtomicUsize::new(0), calls: AtomicU64::new(0), restart: Notify::new() })
    }

    /// The port of the worker, which starts when it does not run.
    async fn port(self: &Arc<Self>) -> Result<u16, String> {
        let mut running = self.running.lock().await;
        if let Some(worker) = running.as_mut()
            && matches!(worker.child.try_wait(), Ok(None))
        {
            return Ok(worker.port);
        }
        let mut command = Command::new(node());
        command.arg(&self.script).arg("serve").arg("--port").arg(self.port.to_string());
        // With these, an update can tell whether this process must start again.
        command.env("LLM_SWITCHER_PROGRAM", &self.program.path).env("LLM_SWITCHER_PROGRAM_STAMP", &self.program.stamp);
        // The worker lives as long as this pipe, also when this process is killed.
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).kill_on_drop(true);
        let mut child = command.spawn().map_err(|e| format!("cannot start node: {e}"))?;
        let mut lines = BufReader::new(child.stdout.take().expect("stdout is piped")).lines();
        let first = tokio::time::timeout(START_LIMIT, lines.next_line()).await;
        let first = first.ok().and_then(Result::ok).flatten().unwrap_or_default();
        let port = js::parse(first.as_bytes()).ok().and_then(|v| v["port"].as_u64()).and_then(|p| u16::try_from(p).ok());
        let port = port.ok_or("the admin process did not start; its error is in the log of the gateway")?;
        let this = Arc::downgrade(self);
        tokio::spawn(async move {
            while let Ok(Some(line)) = lines.next_line().await {
                match (line.as_str(), this.upgrade()) {
                    (r#"{"event":"restart"}"#, Some(this)) => this.restart.notify_one(),
                    (r#"{"event":"reload"}"#, Some(this)) => this.retire().await,
                    _ => say!("{line}"),
                }
            }
        });
        *running = Some(Running { child, port });
        Ok(port)
    }

    /// The next call starts a worker with the new code. The calls in progress get a moment to end.
    async fn retire(&self) {
        if let Some(old) = self.running.lock().await.take() {
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(5)).await;
                drop(old);
            });
        }
    }

    async fn send(self: &Arc<Self>, mut request: Request<Body>) -> Result<Response<Body>, String> {
        let open = Open::new(self);
        let port = self.port().await?;
        let path = request.uri().path_and_query().map_or("/", |p| p.as_str()).to_owned();
        *request.uri_mut() = format!("http://127.0.0.1:{port}{path}").parse().map_err(|_| "bad path")?;
        if let Ok(host) = HeaderValue::from_str(&format!("127.0.0.1:{port}")) {
            request.headers_mut().insert(HOST, host);
        }
        let (parts, mut answer) = self.client.pass(request).await?.into_parts();
        let (pipe, body) = piped();
        // It reads to the end also when the client left: a worker that stops in the middle of an update
        // leaves half of a version on the disk.
        tokio::spawn(async move {
            let _open = open;
            while let Some(frame) = answer.frame().await {
                match frame.map(hyper::body::Frame::into_data) {
                    Ok(Ok(data)) => drop(pipe.send(Ok(data)).await),
                    Ok(Err(_)) => {}
                    Err(_) => return drop(pipe.send(Err(cut())).await),
                }
            }
        });
        Ok(Response::from_parts(parts, body))
    }

    /// Passes one request of the admin API on.
    pub async fn call(self: &Arc<Self>, request: Request<Body>) -> Reply {
        let this = self.clone();
        // A task of its own, for the same reason: the client can leave before the answer starts.
        let sent = tokio::spawn(async move { this.send(request).await }).await;
        match sent.unwrap_or_else(|e| Err(e.to_string())) {
            Ok(mut response) => {
                for name in ["connection", "keep-alive", "transfer-encoding"] {
                    response.headers_mut().remove(name);
                }
                response
            }
            Err(error) => json_reply(502, &json!({ "error": format!("The admin process does not answer: {error}") })),
        }
    }

    /// Runs one job of the gateway in the worker and gives its answer, or null when it failed.
    pub async fn job(self: &Arc<Self>, job: &str, input: &Value) -> Value {
        let request = Request::post(format!("/_job/{job}")).header(TOKEN_HEADER, &self.token).body(full(js::to_json(input)));
        let answer = async {
            let response = self.send(request.map_err(|e| e.to_string())?).await?;
            let status = response.status();
            let body = response.into_body().collect().await.map_err(|e| e.to_string())?.to_bytes();
            if status.is_success() { js::parse(&body) } else { Err(format!("HTTP {status} {}", String::from_utf8_lossy(&body))) }
        };
        answer.await.unwrap_or_else(|error| {
            warn!("[llm-switcher:ERROR] {job}: {error}");
            Value::Null
        })
    }
}
